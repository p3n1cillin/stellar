// stellar-hw: line-delimited JSON hardware host for Stellar.
//
// Requests on stdin, one JSON object per line:
//   {"cmd":"read"}                         -> sensors, controls, admin flag, errors
//   {"cmd":"set","id":"...","percent":55}  -> software duty cycle
//   {"cmd":"release","id":"..."}           -> return one output to firmware
//   {"cmd":"release_all"} / {"cmd":"quit"}
//
// Every top-level device (CPU, motherboard, each GPU, each drive...) is sampled
// on its own thread, and "read" returns the latest samples immediately, even
// while the host is discovering devices. A slow
// device (a drive answering SMART queries, a busy SMBus) therefore only delays
// its own readings: it can never hold up the CPU temperature or the reply.
// Each reading carries the time it was actually taken, so a device that
// stops answering is reported as stale rather than masked.
//
// Safety: every output this process has touched is returned to firmware
// control when stdin closes (Stellar exited or crashed), on "quit", on process
// exit, and when no request arrives for WatchdogSeconds (Stellar hung).
using System.Diagnostics;
using System.Security.Principal;
using System.Text.Json;
using System.Text.Json.Nodes;
using LibreHardwareMonitor.Hardware;

const int WatchdogSeconds = 10;
const int SampleMs = 1000;
var computer = new Computer
{
    IsCpuEnabled = true, IsGpuEnabled = true, IsMotherboardEnabled = true,
    IsControllerEnabled = true, IsMemoryEnabled = false, IsStorageEnabled = true,
};
var gate = new object();
var samplers = new List<Sampler>();
var touched = new HashSet<string>();
var lastRequest = DateTime.UtcNow;
var admin = new WindowsPrincipal(WindowsIdentity.GetCurrent()).IsInRole(WindowsBuiltInRole.Administrator);
var stdout = Console.Out;
// Fan safety depends on fresh readings: a game keeping every core busy must
// not delay them. The host needs ~0.1 s of CPU per second, so this is cheap.
try { Process.GetCurrentProcess().PriorityClass = ProcessPriorityClass.High; }
catch (Exception e) { Console.Error.WriteLine($"priority: {e.Message}"); }
var opening = Task.Run(computer.Open);
var closed = 0;

// The output with this id and the device lock that guards it, from the latest samples.
(IControl, Sampler)? Control(string id)
{
    lock (samplers)
        foreach (var s in samplers)
            if (s.Latest?.Controls.TryGetValue(id, out var c) == true) return (c, s);
    return null;
}

void ReleaseAll()
{
    lock (gate)
    {
        foreach (var id in touched.ToArray())
        {
            try { if (Control(id) is ({ } c, { } s)) lock (s.Lock) c.SetDefault(); }
            catch (Exception e) { Console.Error.WriteLine($"release {id}: {e.Message}"); }
        }
        touched.Clear();
    }
}

void Close()
{
    ReleaseAll();
    // No outputs can have been claimed while Open is running. Let the process
    // exit without racing discovery or waiting for a driver blocked in Open.
    if (opening.IsCompleted && Interlocked.Exchange(ref closed, 1) == 0)
    {
        try { computer.Close(); }
        catch (Exception e) { Console.Error.WriteLine($"close hardware: {e.Message}"); }
    }
}

AppDomain.CurrentDomain.ProcessExit += (_, _) => Close();

void EnsureSamplers()
{
    lock (samplers)
        foreach (var hw in computer.Hardware)
            if (!samplers.Any(s => s.Hardware == hw))
                samplers.Add(new Sampler(hw, SampleMs));
}
var watchdog = new Thread(() =>
{
    while (true)
    {
        Thread.Sleep(1000);
        bool stale;
        lock (gate) stale = touched.Count > 0 && DateTime.UtcNow - lastRequest > TimeSpan.FromSeconds(WatchdogSeconds);
        if (stale) { Console.Error.WriteLine("watchdog: controller silent, returning outputs to firmware"); ReleaseAll(); }
    }
}) { IsBackground = true };
watchdog.Start();

JsonObject Read()
{
    if (opening.IsFaulted) throw new InvalidOperationException($"Discovering hardware: {opening.Exception!.GetBaseException().Message}");
    var initializing = !opening.IsCompletedSuccessfully;
    if (!initializing) EnsureSamplers();
    Sampler[] all;
    lock (samplers) all = samplers.ToArray();

    var sensors = new JsonArray();
    var outs = new JsonObject();
    var errors = new JsonArray();
    var timings = new JsonObject();
    var worst = new JsonObject();
    var pendingSamples = false;
    foreach (var s in all)
    {
        timings[s.Hardware.Name] = Interlocked.Read(ref s.LastUpdateMs);
        // Slowest update and longest scheduling delay since the previous read:
        // a slow device shows in the first, a starved process in the second.
        worst[s.Hardware.Name] = new JsonArray(Interlocked.Exchange(ref s.MaxUpdateMs, 0), Interlocked.Exchange(ref s.MaxLateMs, 0));
        if (s.Latest is not { } r)
        {
            pendingSamples = true;
            continue;
        }
        if (r.Error is { } err) errors.Add(err);
        foreach (var x in r.Sensors)
            sensors.Add(new JsonObject
            {
                ["id"] = x.Id, ["hardware"] = x.Hardware, ["hardware_type"] = x.HardwareType,
                ["name"] = x.Name, ["kind"] = x.Kind, ["value"] = x.Value,
                ["updated_ms"] = x.UpdatedMs, ["can_control"] = x.CanControl,
            });
        foreach (var (id, c) in r.Controls)
            outs[id] = new JsonObject
            {
                ["min"] = c.MinSoftwareValue, ["max"] = c.MaxSoftwareValue,
                ["software"] = c.ControlMode == ControlMode.Software,
            };
    }
    return new JsonObject
    {
        ["ok"] = true, ["admin"] = admin, ["initializing"] = initializing, ["pending_samples"] = pendingSamples,
        ["sensors"] = sensors, ["controls"] = outs,
        ["errors"] = errors, ["timings"] = timings, ["worst"] = worst,
    };
}

void Reply(JsonObject o) { lock (stdout) { stdout.WriteLine(o.ToJsonString()); stdout.Flush(); } }

string? line;
while ((line = Console.In.ReadLine()) is not null)
{
    if (string.IsNullOrWhiteSpace(line)) continue;
    try
    {
        var req = JsonNode.Parse(line)!.AsObject();
        var cmd = (string?)req["cmd"];
        lock (gate)
        {
            lastRequest = DateTime.UtcNow;
            switch (cmd)
            {
                case "read": Reply(Read()); break;
                case "ping": Reply(new JsonObject { ["ok"] = true }); break;
                case "set":
                {
                    var id = (string)req["id"]!;
                    var pct = (double)req["percent"]!;
                    if (Control(id) is not ({ } c, { } s)) throw new InvalidOperationException($"Unknown output {id}");
                    if (!double.IsFinite(pct)) throw new ArgumentException("percent must be finite");
                    pct = Math.Clamp(pct, c.MinSoftwareValue, c.MaxSoftwareValue);
                    touched.Add(id); // claim before writing so a failed write still gets released
                    lock (s.Lock) c.SetSoftware((float)pct);
                    Reply(new JsonObject { ["ok"] = true });
                    break;
                }
                case "release":
                {
                    var id = (string)req["id"]!;
                    if (Control(id) is ({ } c, { } s)) lock (s.Lock) c.SetDefault();
                    touched.Remove(id);
                    Reply(new JsonObject { ["ok"] = true });
                    break;
                }
                case "release_all": ReleaseAll(); Reply(new JsonObject { ["ok"] = true }); break;
                case "quit": ReleaseAll(); Reply(new JsonObject { ["ok"] = true }); goto done;
                default: throw new ArgumentException($"Unknown command {cmd}");
            }
        }
    }
    catch (Exception e) { Reply(new JsonObject { ["ok"] = false, ["error"] = e.Message }); }
}
done:
Close();

record Row(string Id, string Hardware, string HardwareType, string Name, string Kind, double? Value, long UpdatedMs, bool CanControl);
record Sample(Row[] Sensors, Dictionary<string, IControl> Controls, string? Error);

/// Samples one top-level device (and its sub-devices) on a background thread.
sealed class Sampler
{
    public readonly IHardware Hardware;
    /// Held while the device is updated or one of its outputs is written.
    public readonly object Lock = new();
    public volatile Sample? Latest;
    public long LastUpdateMs, MaxUpdateMs, MaxLateMs;

    public Sampler(IHardware hardware, int intervalMs)
    {
        Hardware = hardware;
        new Thread(() =>
        {
            while (true)
            {
                var sw = Stopwatch.StartNew();
                try { Latest = Take(); }
                catch (Exception e) { Latest = new Sample([], new(), $"{hardware.Name}: {e.Message}"); }
                var took = sw.ElapsedMilliseconds;
                Interlocked.Exchange(ref LastUpdateMs, took);
                Raise(ref MaxUpdateMs, took);
                var wait = Math.Max(100, intervalMs - (int)took);
                sw.Restart();
                Thread.Sleep(wait);
                Raise(ref MaxLateMs, Math.Max(0, sw.ElapsedMilliseconds - wait));
            }
        }) { IsBackground = true, Name = $"sample {hardware.Name}" }.Start();
    }

    static void Raise(ref long max, long value)
    {
        long seen;
        while (value > (seen = Interlocked.Read(ref max)) && Interlocked.CompareExchange(ref max, value, seen) != seen) { }
    }

    Sample Take()
    {
        var rows = new List<Row>();
        var controls = new Dictionary<string, IControl>();
        string? error = null;
        void Visit(IHardware hw)
        {
            try
            {
                lock (Lock)
                {
                    hw.Update();
                    // Stamp after the update: this is when the values were measured.
                    var now = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
                    foreach (var s in hw.Sensors)
                    {
                        if (s.SensorType is not (SensorType.Temperature or SensorType.Fan or SensorType.Control
                            or SensorType.Load or SensorType.Power or SensorType.Clock)) continue;
                        double? value = s.Value;
                        if (value is { } v && !double.IsFinite(v)) value = null;
                        if (s.SensorType == SensorType.Temperature && value <= 0) value = null;
                        var id = s.Identifier.ToString();
                        rows.Add(new Row(id, hw.Name, hw.HardwareType.ToString(), s.Name, s.SensorType.ToString(), value, now, s.Control is not null));
                        if (s.Control is { } c) controls[id] = c;
                    }
                }
            }
            catch (Exception e) { error ??= $"{hw.Name}: {e.Message}"; }
            foreach (var sub in hw.SubHardware) Visit(sub);
        }
        Visit(Hardware);
        return new Sample([.. rows], controls, error);
    }
}
