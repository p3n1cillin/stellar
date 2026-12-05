//! The control loop. Runs on its own thread so cooling keeps working whether
//! or not the dashboard is open.

use crate::config::{FanMode, Profile, Settings, Store};
use crate::cooling::{Decision, Outputs, Sensor, cpu_temperature, gpu_temperature};
use crate::tuning::{AutoTune, Progress};
use crate::hardware::{Host, Snapshot, competing_gpu_writer, competing_writer, system_scan};
use crate::lighting::{DeviceInfo, Lighting};
use chrono::Timelike;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const HISTORY: usize = 600; // 10 minutes at 1 Hz
/// A device update or scheduling delay this long (ms) is worth a notice.
const SLOW_MS: f64 = 2000.0;

pub enum Cmd {
    Save(Settings),
    ApplyProfile(String),
    SaveProfile(String),
    DeleteProfile(String),
    /// Measure one fan and store its calibration and limits.
    TuneFan(String),
    /// Measure fans and apply tuned curves: the chosen headers, or every
    /// header that doesn't look like a pump.
    AutoTune(Option<Vec<String>>),
    /// Restart the hardware host (e.g. after installing the PawnIO driver).
    RestartHardware,
    CancelTuning,
    /// Rebuild tuned curves from stored measurements (no sweep), e.g. after
    /// changing the CPU cooler type.
    RebuildCurves(crate::config::CpuCooler),
    SetLighting(bool),
    ReconnectLighting,
    /// Store a device's configured built-in effect in its own memory.
    SaveToDevice(String),
    Quit,
}

#[derive(Default)]
pub struct Shared {
    pub settings: Settings,
    pub generation: u64,
    pub snapshot: Snapshot,
    pub decisions: HashMap<String, Decision>,
    pub history: VecDeque<(Option<f64>, Option<f64>)>,
    pub cooling_status: String,
    pub cooling_ok: bool,
    pub lighting_status: String,
    pub lighting_ok: bool,
    pub devices: Vec<DeviceInfo>,
    pub profiles: Vec<String>,
    pub tuning: Option<Progress>,
    pub notices: VecDeque<String>,
    pub warning: Option<String>,
    pub competing: Option<&'static str>,
    pub gpu_competing: Option<&'static str>,
    /// PawnIO driver present (needed for motherboard fans and CPU temperatures).
    pub pawnio: bool,
    pub openrgb_installed: bool,
    pub auto_profile: Option<String>,
    pub emergency: bool,
    pub stopped: bool,
}

impl Shared {
    pub fn notice(&mut self, msg: impl Into<String>) {
        let m = format!("{} · {}", chrono::Local::now().format("%H:%M:%S"), msg.into());
        crate::log(&m);
        self.notices.push_front(m);
        self.notices.truncate(50);
    }
    pub fn sensor(&self, id: &str) -> Option<&Sensor> {
        self.snapshot.sensors.iter().find(|s| s.id == id)
    }
}

pub type State = Arc<Mutex<Shared>>;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[derive(Default)]
struct TickTiming {
    longest: Option<(&'static str, Duration)>,
}

impl TickTiming {
    fn record(&mut self, phase: &'static str, started: Instant) {
        let elapsed = started.elapsed();
        if self.longest.is_none_or(|(_, longest)| elapsed > longest) {
            self.longest = Some((phase, elapsed));
        }
    }
}

struct Engine {
    /// Last time a slow-hardware notice was shown, per device.
    slow_noticed: HashMap<String, Instant>,
    last_status_file: Option<Instant>,
    gpu_competing: Option<&'static str>,
    /// When the hardware host first answered; sensors need a moment to populate.
    first_read: Option<Instant>,
    state: State,
    store: Store,
    settings: Settings,
    host: Host,
    outputs: Outputs,
    lighting: Lighting,
    competing: Option<&'static str>,
    last_competing_check: Option<Instant>,
    last_auto_check: Instant,
    tuning: Option<AutoTune>,
    temps: HashMap<String, f64>,
    was_emergency: bool,
    repaint: Box<dyn Fn() + Send>,
}

pub fn spawn(state: State, rx: Receiver<Cmd>, repaint: Box<dyn Fn() + Send>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("stellar-engine".into())
        .spawn(move || {
            crate::platform::raise_thread_priority();
            let mut store = Store::default_location();
            let settings = store.load();
            {
                let mut s = state.lock().unwrap();
                s.settings = settings.clone();
                s.generation += 1;
                s.profiles = store.profile_names();
                if let Some(w) = store.warning.take() {
                    s.notice(w.clone());
                    s.warning = Some(w);
                }
                s.cooling_status = "Starting hardware host…".into();
            }
            let mut e = Engine {
                state,
                store,
                settings,
                host: Host::new(),
                outputs: Outputs::default(),
                lighting: Lighting::new(),
                competing: None,
                last_competing_check: None,
                last_auto_check: Instant::now(),
                first_read: None,
                gpu_competing: None,
                last_status_file: None,
                slow_noticed: HashMap::new(),
                tuning: None,
                temps: HashMap::new(),
                was_emergency: false,
                repaint,
            };
            e.run(rx);
        })
        .expect("engine thread")
}

impl Engine {
    fn run(&mut self, rx: Receiver<Cmd>) {
        let start = Instant::now();
        let mut last_hw: Option<Instant> = None;
        let mut timing = TickTiming::default();
        loop {
            let mut quit = false;
            let commands_started = Instant::now();
            while let Ok(cmd) = rx.try_recv() {
                if matches!(cmd, Cmd::Quit) {
                    quit = true;
                } else {
                    self.command(cmd);
                }
            }
            if quit {
                break;
            }
            timing.record("processing commands", commands_started);
            let tick_started = Instant::now();
            let gap = last_hw.map(|t| tick_started.duration_since(t));
            if gap.is_none_or(|d| d >= Duration::from_secs(1)) {
                let slowest = timing.longest.take();
                if let Some(gap) = gap.filter(|d| *d > Duration::from_secs(10))
                    && self.outputs.policy.has_history()
                {
                    // Forget smoothing history after a gap so stale anchors
                    // never hold a low speed.
                    self.outputs.policy.reset();
                    let detail = slowest.map_or_else(String::new, |(phase, elapsed)| {
                        format!(", longest measured phase: {phase} took {:.1}s", elapsed.as_secs_f64())
                    });
                    self.state.lock().unwrap().notice(format!(
                        "Cooling policy restarted after a {:.1}s gap{detail}", gap.as_secs_f64()
                    ));
                }
                last_hw = Some(Instant::now());
                self.hardware_tick(&mut timing);
                if self.last_auto_check.elapsed() >= Duration::from_secs(3) {
                    self.last_auto_check = Instant::now();
                    let automation_started = Instant::now();
                    self.automation();
                    timing.record("checking profile automation", automation_started);
                }
                let repaint_started = Instant::now();
                (self.repaint)();
                timing.record("requesting a dashboard repaint", repaint_started);
            }
            let lighting_started = Instant::now();
            let minute = { let n = chrono::Local::now(); n.hour() * 60 + n.minute() };
            let quiet = self.settings.lighting.quiet_hours.is_some_and(|q| q.contains(minute));
            if self.settings.lighting.managed {
                self.lighting.tick(&self.settings.lighting, start.elapsed().as_secs_f64(), &self.temps, quiet);
            } else if self.lighting.active() {
                // Control was switched off: let go of devices, the lock and our server.
                self.lighting.shutdown();
                self.lighting = Lighting::new();
            }
            {
                let mut s = self.state.lock().unwrap();
                if s.lighting_status != self.lighting.status || s.lighting_ok != self.lighting.ok {
                    s.lighting_status = self.lighting.status.clone();
                    s.lighting_ok = self.lighting.ok;
                    s.devices = self.lighting.devices();
                }
            }
            timing.record("updating lighting and its dashboard state", lighting_started);
            let animated = self.settings.lighting.on
                && (self.settings.lighting.effect.animated()
                    || self.settings.lighting.devices.values().any(|d| d.effect.as_ref().is_some_and(|e| e.animated())));
            let sleep_started = Instant::now();
            std::thread::sleep(Duration::from_millis(if self.lighting.ok && animated { 33 } else { 100 }));
            timing.record("waiting for the next iteration", sleep_started);
        }
        let mut errors = vec![];
        self.outputs.release_all(&mut self.host, &mut errors);
        for e in errors {
            crate::log(&e);
        }
        self.host.shutdown();
        self.lighting.shutdown();
        let mut s = self.state.lock().unwrap();
        s.stopped = true;
        crate::log("Engine stopped; fans returned to firmware control");
    }

    fn publish_settings(&mut self) {
        let mut s = self.state.lock().unwrap();
        s.settings = self.settings.clone();
        s.generation += 1;
        s.profiles = self.store.profile_names();
        if let Some(w) = self.store.warning.take() {
            s.notice(w);
        }
    }

    fn commit(&mut self, new: Settings) -> anyhow::Result<()> {
        self.store.save(&new)?;
        self.settings = new;
        self.publish_settings();
        Ok(())
    }

    fn apply_profile(&mut self, name: &str) -> anyhow::Result<()> {
        let p = self.store.load_profile(name)?;
        let mut new = self.settings.clone();
        new.curves = p.curves;
        new.fans = p.fans;
        new.lighting = p.lighting;
        new.active_profile = Some(name.to_string());
        self.commit(new)
    }

    fn command(&mut self, cmd: Cmd) {
        let result: anyhow::Result<Option<String>> = (|| {
            Ok(match cmd {
                Cmd::Save(new) => {
                    self.commit(new)?;
                    Some("Settings saved".into())
                }
                Cmd::ApplyProfile(name) => {
                    self.apply_profile(&name)?;
                    self.state.lock().unwrap().auto_profile = None;
                    Some(format!("Profile '{name}' applied"))
                }
                Cmd::SaveProfile(name) => {
                    let p = Profile { curves: self.settings.curves.clone(), fans: self.settings.fans.clone(), lighting: self.settings.lighting.clone() };
                    self.store.save_profile(&name, &p)?;
                    let mut new = self.settings.clone();
                    new.active_profile = Some(name.clone());
                    self.commit(new)?;
                    Some(format!("Profile '{name}' saved"))
                }
                Cmd::DeleteProfile(name) => {
                    self.store.delete_profile(&name)?;
                    let mut new = self.settings.clone();
                    if new.active_profile.as_deref() == Some(&name) {
                        new.active_profile = None;
                    }
                    if new.fallback_profile.as_deref() == Some(&name) {
                        new.fallback_profile = None;
                    }
                    new.automation.retain(|a| a.profile != name);
                    self.commit(new)?;
                    Some(format!("Profile '{name}' deleted"))
                }
                Cmd::SetLighting(on) => {
                    let mut new = self.settings.clone();
                    new.lighting.on = on;
                    if on {
                        new.lighting.managed = true;
                    }
                    self.commit(new)?;
                    None
                }
                Cmd::SaveToDevice(device) => {
                    self.lighting.save_onboard(&self.settings.lighting, &device)?;
                    Some(format!("Saved to {device} — it keeps this effect even without Stellar"))
                }
                Cmd::ReconnectLighting => {
                    self.lighting.reconnect();
                    Some("Reconnecting lighting".into())
                }
                Cmd::TuneFan(control) => self.start_tuning(Some(vec![control]), false)?,
                Cmd::AutoTune(only) => self.start_tuning(only, true)?,
                Cmd::RestartHardware => {
                    self.outputs.release_all(&mut self.host, &mut vec![]);
                    self.host.shutdown();
                    self.first_read = None;
                    Some("Hardware monitoring restarted".into())
                }
                Cmd::RebuildCurves(cooler) => {
                    if self.tuning.is_some() {
                        anyhow::bail!("Wait for auto-tune to finish");
                    }
                    let mut base = self.settings.clone();
                    base.cpu_cooler = cooler;
                    let measured = crate::tuning::stored(&base);
                    if measured.is_empty() {
                        anyhow::bail!("No measurements yet — run Auto-tune first");
                    }
                    let backup = Profile { curves: self.settings.curves.clone(), fans: self.settings.fans.clone(), lighting: self.settings.lighting.clone() };
                    self.store.save_profile("Before auto-tune", &backup)?;
                    let sensors = self.state.lock().unwrap().snapshot.sensors.clone();
                    let (mut new, _) = crate::tuning::build(&base, &measured, &sensors, true);
                    new.active_profile = None;
                    self.commit(new)?;
                    self.outputs.policy.reset();
                    Some(format!("Tuned curves rebuilt for {} cooling", if cooler == crate::config::CpuCooler::Aio { "AIO" } else { "air" }))
                }
                Cmd::CancelTuning => {
                    self.stop_tuning("Auto-tune cancelled; fans returned to normal control");
                    None
                }
                Cmd::Quit => None,
            })
        })();
        let mut s = self.state.lock().unwrap();
        match result {
            Ok(Some(msg)) => s.notice(msg),
            Ok(None) => {}
            Err(e) => s.notice(format!("⚠ {e:#}")),
        }
    }

    fn start_tuning(&mut self, only: Option<Vec<String>>, apply: bool) -> anyhow::Result<Option<String>> {
        if self.tuning.is_some() {
            anyhow::bail!("Auto-tune is already running");
        }
        if let Some(c) = self.competing {
            anyhow::bail!("{c} is running; quit it before tuning fans");
        }
        let sensors = self.state.lock().unwrap().snapshot.sensors.clone();
        let mut targets = crate::tuning::targets(&sensors, &self.settings, only.as_deref());
        if self.gpu_competing.is_some() {
            targets.retain(|t| !t.control.starts_with("/gpu-"));
        }
        if targets.is_empty() {
            anyhow::bail!("No fan outputs with RPM sensors were found");
        }
        let n = targets.len();
        self.tuning = Some(AutoTune::new(targets, apply));
        Ok(Some(format!("Auto-tune started for {n} fan header{} — about {} minutes. Fans will speed up, slow down and briefly stop.", if n == 1 { "" } else { "s" }, (n * 75).div_ceil(60))))
    }

    fn stop_tuning(&mut self, why: &str) {
        if self.tuning.take().is_some() {
            self.outputs.overrides.clear();
            self.outputs.policy.reset();
            let mut s = self.state.lock().unwrap();
            s.tuning = None;
            s.notice(why);
        }
    }

    fn tuning_tick(&mut self, sensors: &HashMap<String, Sensor>, decisions: &HashMap<String, Decision>, snapshot: &[Sensor]) {
        let Some(t) = &mut self.tuning else { return };
        // Never sweep a fan down while anything is hot or a safeguard fired.
        let hot = [cpu_temperature(snapshot), gpu_temperature(snapshot, None)]
            .into_iter()
            .flatten()
            .filter_map(|s| s.value)
            .any(|v| v >= crate::tuning::ABORT_TEMP);
        let tripped = t.current_control().is_some_and(|c| decisions.get(c).is_some_and(|d| d.emergency));
        if hot || tripped {
            self.stop_tuning("⚠ Auto-tune stopped: temperatures too high. Fans returned to normal control.");
            return;
        }
        match t.tick(sensors) {
            crate::tuning::Step::Hold(control, pct) => {
                self.outputs.overrides.clear();
                self.outputs.overrides.insert(control, pct);
                let p = t.progress();
                self.state.lock().unwrap().tuning = p;
            }
            crate::tuning::Step::Done(measured) => {
                let apply = t.apply_curves;
                self.tuning = None;
                self.outputs.overrides.clear();
                self.outputs.policy.reset();
                self.state.lock().unwrap().tuning = None;
                if apply {
                    let backup = Profile { curves: self.settings.curves.clone(), fans: self.settings.fans.clone(), lighting: self.settings.lighting.clone() };
                    if let Err(e) = self.store.save_profile("Before auto-tune", &backup) {
                        self.state.lock().unwrap().notice(format!("⚠ Could not back up settings: {e}"));
                    }
                }
                let (new, notes) = crate::tuning::build(&self.settings, &measured, snapshot, apply);
                for n in &notes {
                    self.state.lock().unwrap().notice(n.clone());
                }
                let mut new = new;
                if apply {
                    new.active_profile = None;
                }
                match self.commit(new) {
                    Ok(()) => self.state.lock().unwrap().notice(if apply {
                        "Auto-tune complete — tuned curves are active (previous setup saved as profile 'Before auto-tune')"
                    } else {
                        "Calibration saved"
                    }),
                    Err(e) => self.state.lock().unwrap().notice(format!("⚠ Tuning results could not be saved: {e:#}")),
                }
            }
        }
    }

    fn hardware_tick(&mut self, timing: &mut TickTiming) {
        if self.last_competing_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.last_competing_check = Some(Instant::now());
            let scan_started = Instant::now();
            let scan = system_scan();
            timing.record("reading the system scan", scan_started);
            self.competing = competing_writer(&scan.programs);
            self.gpu_competing = competing_gpu_writer(&scan.programs);
            let (pawnio, openrgb) = (scan.pawnio, scan.openrgb);
            let publish_started = Instant::now();
            let mut s = self.state.lock().unwrap();
            s.pawnio = pawnio;
            s.openrgb_installed = openrgb;
            s.gpu_competing = self.gpu_competing;
            timing.record("publishing dependency status", publish_started);
        }
        // A GPU tool such as MSI Afterburner owns the graphics card's fans:
        // leave those on firmware/that tool, keep controlling everything else.
        let rules: Vec<crate::config::FanRule> = self
            .settings
            .fans
            .iter()
            .map(|r| {
                let mut r = r.clone();
                if self.gpu_competing.is_some() && r.control_id.starts_with("/gpu-") {
                    r.mode = FanMode::Firmware;
                }
                r
            })
            .collect();
        let mut errors = vec![];
        let read_started = Instant::now();
        let (snapshot, read_error) = match self.host.read() {
            Ok(s) => (s, None),
            Err(e) => (Snapshot::default(), Some(e.to_string())),
        };
        timing.record("reading hardware sensors", read_started);
        // A sample can be taken while the request is in flight. Timestamp
        // after the reply so those readings never appear to come from
        // the future.
        let now = now_ms();
        let sensors: HashMap<String, Sensor> = snapshot.sensors.iter().map(|s| (s.id.clone(), s.clone())).collect();
        self.temps = snapshot
            .sensors
            .iter()
            .filter(|s| s.kind == "Temperature")
            .filter_map(|s| Some((s.id.clone(), s.value?)))
            .collect();
        if snapshot.initializing {
            self.first_read = None;
            self.outputs.policy.reset();
        } else if read_error.is_none() && self.first_read.is_none() {
            self.first_read = Some(Instant::now());
        }
        // Right after start-up LibreHardwareMonitor's first readings can be
        // empty. Rather than treat that as a failed sensor (100% blast), leave
        // fans on firmware control for up to 15 s until every watched sensor
        // reports. After that, missing sensors trigger the failsafe as usual.
        let warming = snapshot.initializing
            || (read_error.is_none()
                && self.first_read.is_some_and(|t| t.elapsed() < Duration::from_secs(15))
                && rules.iter().filter(|r| r.mode != FanMode::Firmware).any(|r| {
                    (snapshot.pending_samples && !snapshot.controls.contains_key(&r.control_id))
                        || r.watched(&self.settings.curves).into_iter().any(|id| !self.temps.contains_key(&id))
                }));
        let control_started = Instant::now();
        let applied = if warming {
            Ok(HashMap::new())
        } else if read_error.is_some() {
            // Without telemetry nothing is written; the host's watchdog has
            // already returned outputs to firmware if it is unresponsive.
            Err(anyhow::anyhow!(read_error.clone().unwrap()))
        } else {
            self.outputs.apply(&rules, &self.settings.curves, &sensors, &mut self.host, snapshot.admin, self.competing, now, &mut errors)
        };
        timing.record("applying fan control", control_started);
        let (decisions, status, ok) = match applied {
            Ok(d) => {
                let active = self.settings.fans.iter().filter(|r| r.mode != FanMode::Firmware).count();
                let status = if warming {
                    "Starting — waiting for sensors".to_string()
                } else if active == 0 {
                    "All fans on firmware control".to_string()
                } else {
                    format!("Controlling {active} fan{}", if active == 1 { "" } else { "s" })
                };
                (d, status, true)
            }
            Err(e) => {
                if self.tuning.is_some() {
                    self.stop_tuning("⚠ Auto-tune stopped: fan outputs became unavailable");
                }
                (HashMap::new(), e.to_string(), false)
            }
        };
        let tuning_started = Instant::now();
        self.tuning_tick(&sensors, &decisions, &snapshot.sensors);
        timing.record("updating fan tuning", tuning_started);
        let emergency = decisions.values().any(|d| d.emergency);
        let cpu = cpu_temperature(&snapshot.sensors).and_then(|s| s.value);
        let gpu = gpu_temperature(&snapshot.sensors, None).and_then(|s| s.value);

        let publish_started = Instant::now();
        let mut s = self.state.lock().unwrap();
        if emergency && !self.was_emergency {
            let why: Vec<String> = decisions
                .iter()
                .filter(|(_, d)| d.emergency)
                .map(|(id, d)| format!("{}: {}", self.settings.rule(id).map(|r| r.name.as_str()).unwrap_or(id), d.reason))
                .collect();
            s.notice(format!("⚠ {}", why.join("; ")));
        }
        self.was_emergency = emergency;
        // Explain the cause when readings arrive late, at most once a minute per device.
        for (device, &(update, late)) in &snapshot.worst {
            let what = if late >= SLOW_MS {
                format!("Hardware readings delayed {:.1} s: the PC was too busy to run Stellar's hardware helper", late / 1000.0)
            } else if update >= SLOW_MS {
                format!("{device} took {:.1} s to answer; its readings were late", update / 1000.0)
            } else {
                continue;
            };
            let key = if late >= SLOW_MS { "(delayed)".to_string() } else { device.clone() };
            if self.slow_noticed.get(&key).is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                self.slow_noticed.insert(key, Instant::now());
                s.notice(format!("⚠ {what}"));
            }
        }
        for e in errors.iter().chain(snapshot.errors.iter()) {
            s.notice(format!("⚠ {e}"));
        }
        s.emergency = emergency;
        s.history.push_back((cpu, gpu));
        while s.history.len() > HISTORY {
            s.history.pop_front();
        }
        timing.record("publishing cooling status", publish_started);
        // Live status file for diagnostics (readable without elevation).
        if self.last_status_file.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            let status_started = Instant::now();
            self.last_status_file = Some(Instant::now());
            let fans: Vec<serde_json::Value> = snapshot
                .sensors
                .iter()
                .filter(|x| x.kind == "Control" && x.can_control)
                .map(|o| {
                    let rule = self.settings.rule(&o.id);
                    let rpm_id = rule.and_then(|r| r.rpm_sensor_id.clone()).unwrap_or_else(|| crate::cooling::paired_rpm(&o.id));
                    let d = decisions.get(&o.id);
                    serde_json::json!({
                        "id": o.id, "name": rule.map(|r| r.name.clone()).unwrap_or(o.name.clone()),
                        "duty": o.value, "rpm": snapshot.sensors.iter().find(|x| x.id == rpm_id).and_then(|x| x.value),
                        "mode": rule.map(|r| format!("{:?}", r.mode)).unwrap_or("Unmanaged".into()),
                        "target": d.and_then(|d| d.percent), "reason": d.map(|d| d.reason.clone()), "emergency": d.is_some_and(|d| d.emergency),
                    })
                })
                .collect();
            let temps: Vec<serde_json::Value> = snapshot
                .sensors
                .iter()
                .filter(|x| x.kind == "Temperature")
                .map(|x| serde_json::json!({"id": x.id, "hardware": x.hardware, "name": x.name, "value": x.value}))
                .collect();
            let doc = serde_json::json!({
                "time": chrono::Local::now().to_rfc3339(), "status": status, "cpu": cpu, "gpu": gpu,
                "fans": fans, "temperatures": temps, "lighting": self.lighting.status, "update_ms": snapshot.timings, "worst_ms": snapshot.worst,
            });
            if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
                let _ = crate::config::atomic_write(&self.store.dir.join("status.json"), &bytes);
            }
            timing.record("writing status.json", status_started);
        }
        s.snapshot = snapshot;
        s.decisions = decisions;
        s.cooling_status = status;
        s.cooling_ok = ok;
        s.competing = self.competing;
    }

    fn automation(&mut self) {
        if self.settings.automation.is_empty() {
            return;
        }
        let scan = system_scan();
        let matched = self
            .settings
            .automation
            .iter()
            .find(|a| scan.programs.contains(a.process.trim().to_lowercase().trim_end_matches(".exe")))
            .map(|a| a.profile.clone());
        let current = self.state.lock().unwrap().auto_profile.clone();
        if matched == current {
            return;
        }
        let target = matched.clone().or_else(|| self.settings.fallback_profile.clone());
        if let Some(name) = target {
            match self.apply_profile(&name) {
                Ok(()) => self.state.lock().unwrap().notice(format!("Automation switched to '{name}'")),
                Err(e) => self.state.lock().unwrap().notice(format!("⚠ Automation: {e}")),
            }
        }
        self.state.lock().unwrap().auto_profile = matched;
    }
}

pub fn channel() -> (Sender<Cmd>, Receiver<Cmd>) {
    std::sync::mpsc::channel()
}
