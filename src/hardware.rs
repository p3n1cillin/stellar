//! Client for `stellar-hw`, the LibreHardwareMonitor host process.
//!
//! The host returns every output it touched to firmware control when this
//! process exits, crashes (stdin closes) or stops talking for 10 seconds.

use crate::cooling::{OutputBus, Sensor};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Deserialize, Clone, Copy, Debug)]
pub struct ControlRange {
    pub min: f64,
    pub max: f64,
}

#[derive(Deserialize, Default, Clone, Debug)]
pub struct Snapshot {
    pub admin: bool,
    #[serde(default)]
    pub initializing: bool,
    #[serde(default)]
    pub pending_samples: bool,
    pub sensors: Vec<Sensor>,
    pub controls: HashMap<String, ControlRange>,
    #[serde(default)]
    pub errors: Vec<String>,
    /// How long each device's last update took, in ms (diagnostics).
    #[serde(default)]
    pub timings: HashMap<String, f64>,
    /// Per device since the previous read: slowest update and longest
    /// scheduling delay, in ms. A delay means the host itself was starved.
    #[serde(default)]
    pub worst: HashMap<String, (f64, f64)>,
}

pub struct Host {
    child: Option<(Child, ChildStdin, BufReader<ChildStdout>)>,
    controls: HashMap<String, ControlRange>,
}

pub fn host_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("STELLAR_HW").map(PathBuf::from).filter(|p| p.exists()) {
        return Some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("hw").join("stellar-hw.exe"), dir.join("hwhost").join("stellar-hw.exe"), dir.join("../hwhost/stellar-hw.exe")]
        .into_iter()
        .find(|p| p.exists())
}

impl Host {
    pub fn new() -> Self {
        Self { child: None, controls: HashMap::new() }
    }

    fn ensure(&mut self) -> Result<()> {
        if let Some((c, _, _)) = &mut self.child
            && c.try_wait().ok().flatten().is_none()
        {
            return Ok(());
        }
        self.child = None;
        let path = host_path().ok_or_else(|| anyhow!("Hardware host (hw\\stellar-hw.exe) is missing next to Stellar"))?;
        let mut cmd = Command::new(&path);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().with_context(|| format!("Starting {}", path.display()))?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?);
        self.child = Some((child, stdin, stdout));
        Ok(())
    }

    fn call(&mut self, req: Value) -> Result<Value> {
        self.ensure()?;
        let (_, stdin, stdout) = self.child.as_mut().expect("ensured");
        let r = (|| -> Result<Value> {
            writeln!(stdin, "{req}")?;
            stdin.flush()?;
            let mut line = String::new();
            if stdout.read_line(&mut line)? == 0 {
                bail!("Hardware host exited");
            }
            let v: Value = serde_json::from_str(&line)?;
            if v["ok"] != Value::Bool(true) {
                bail!("{}", v["error"].as_str().unwrap_or("hardware host error"));
            }
            Ok(v)
        })();
        if let Err(e) = &r
            && (e.to_string().contains("exited") || e.downcast_ref::<std::io::Error>().is_some())
        {
            self.kill();
        }
        r
    }

    pub fn read(&mut self) -> Result<Snapshot> {
        let v = self.call(json!({"cmd": "read"}))?;
        let snap: Snapshot = serde_json::from_value(v)?;
        self.controls = snap.controls.clone();
        Ok(snap)
    }

    pub fn shutdown(&mut self) {
        if self.child.is_some() {
            let _ = self.call(json!({"cmd": "quit"}));
        }
        if let Some((mut c, stdin, _)) = self.child.take() {
            drop(stdin);
            for _ in 0..30 {
                if c.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let _ = c.kill();
        }
    }

    fn kill(&mut self) {
        // Closing stdin makes the host release outputs before exiting.
        if let Some((mut c, stdin, _)) = self.child.take() {
            drop(stdin);
            std::thread::sleep(std::time::Duration::from_millis(500));
            let _ = c.kill();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl OutputBus for Host {
    fn range(&self, id: &str) -> Option<(f64, f64)> {
        self.controls.get(id).map(|c| (c.min, c.max))
    }
    fn set(&mut self, id: &str, percent: f64) -> Result<()> {
        self.call(json!({"cmd": "set", "id": id, "percent": percent})).map(|_| ())
    }
    fn release(&mut self, id: &str) -> Result<()> {
        self.call(json!({"cmd": "release", "id": id})).map(|_| ())
    }
}

/// What the background system scan last saw.
#[derive(Default)]
pub struct SystemScan {
    /// Lower-case names of running programs, without `.exe`.
    pub programs: HashSet<String>,
    pub pawnio: bool,
    pub openrgb: bool,
}

/// The latest system scan. Listing processes and querying services can take
/// seconds on a busy PC, so a background thread does it and the control loop
/// only ever reads the cached result. The first call waits for the first scan,
/// so nothing is decided before it is known which programs are running.
pub fn system_scan() -> Arc<SystemScan> {
    static LATEST: OnceLock<Arc<Mutex<Arc<SystemScan>>>> = OnceLock::new();
    let latest = LATEST.get_or_init(|| {
        let mut sys = sysinfo::System::new().ok();
        let first = scan(&mut sys);
        let shared = Arc::new(Mutex::new(Arc::new(first)));
        let writer = shared.clone();
        let _ = std::thread::Builder::new().name("stellar-scan".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let next = Arc::new(scan(&mut sys));
                *writer.lock().unwrap() = next;
            }
        });
        shared
    });
    latest.lock().unwrap().clone()
}

fn scan(sys: &mut Option<sysinfo::System>) -> SystemScan {
    let programs = sys
        .as_mut()
        .map(|sys| {
            // Names only: refreshing CPU, memory or paths opens every process.
            sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, sysinfo::ProcessRefreshKind::nothing());
            sys.processes().values().map(|p| p.name().to_string_lossy().to_lowercase().trim_end_matches(".exe").to_string()).collect()
        })
        .unwrap_or_default();
    SystemScan { programs, pawnio: crate::install::pawnio_installed(), openrgb: crate::install::openrgb_installed() }
}

/// Another program that writes fan duty cycles, if one is running.
pub fn competing_writer(procs: &HashSet<String>) -> Option<&'static str> {
    let running = |n: &str| procs.contains(&n.to_lowercase());
    // Programs that write motherboard fan duty cycles.
    [("FanControl", "Fan Control"), ("CoolingLighting", "Cooling & Lighting"), ("ArgusMonitor", "Argus Monitor"), ("speedfan", "SpeedFan")]
        .into_iter()
        .find(|(p, _)| running(p))
        .map(|(_, name)| name)
}

/// Programs that write graphics card fan speeds.
pub fn competing_gpu_writer(procs: &HashSet<String>) -> Option<&'static str> {
    procs.contains("msiafterburner").then_some("MSI Afterburner")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_scan_is_cached() {
        let first = system_scan();
        assert!(!first.programs.is_empty(), "the scan lists running programs");
        assert!(first.programs.iter().all(|p| *p == p.to_lowercase() && !p.ends_with(".exe")));
        let t = std::time::Instant::now();
        let _ = system_scan();
        assert!(t.elapsed() < Duration::from_millis(50), "later calls read the cache");
    }
}
