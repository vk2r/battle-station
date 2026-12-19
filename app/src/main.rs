//! BattleStation engine: stream hardware and local-LLM usage as one JSON line per interval.
//!
//! Runtimes are identified by executable path and systemd cgroup, not by process
//! name: LM Studio's engine is also called `llama-server`.
//!
//! - llama.cpp router: llama-server.service (or any other llama-server), plus the
//!   one-shot llama.cpp tools (llama-tts, llama-cli, ...) that load a
//!   model for a single run, e.g. Simple Reader's Qwen voices
//! - Ollama: ollama serve / ollama runner
//! - LM Studio: the lm-studio daemon and its bundled engines (~/.lmstudio)
//! - vLLM: `vllm serve` / vllm.entrypoints and its VLLM::* engine processes
//! - Seppia: `seppia serve` (one model per process)
//! - Unsloth: Unsloth Studio (`unsloth studio` / `unsloth run`) and the llama-server it runs
//! - Basalt: the Basalt server (serve.server with a `basalt` engine)
//! - Strata: the Strata server (serve.server, `strata_control.runtime`, or the `strata` engine;
//!   never /usr/bin/strata, the unrelated GTK file manager)
//!
//! GPU metrics and per-process GPU memory come from all-smi, so the monitor
//! shows which runtime actually holds VRAM on NVIDIA, AMD and Intel GPUs.
//! Model details come from the runtimes' local HTTP APIs, which are only queried
//! while the runtime is running (no API call ever starts a service).

mod gpu;
mod http;
mod hybrid;
mod presets;
mod procs;
mod proxy;
mod runtimes;
mod units;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use gpu::Gpu;
use hybrid::Saved;
use procs::{clean, read, trusted};
use runtimes::Runtimes;

const RUNTIMES: [(&str, &str); 8] = [
    ("llamacpp", "Llama.cpp"),
    ("ollama", "Ollama"),
    ("lmstudio", "LM Studio"),
    ("vllm", "vLLM"),
    ("seppia", "Seppia"),
    ("unsloth", "Unsloth"),
    ("basalt", "Basalt"),
    ("strata", "Strata"),
];
const HALF_GIB: u64 = 512 << 20;
// /proc reports CPU time in USER_HZ, which Linux fixes at 100 for user space.
const CLOCK_TICKS: f64 = 100.0;

struct Engine {
    gpu: Gpu,
    runtimes: Runtimes,
    /// Hybrid-graphics laptop.
    hybrid: bool,
    /// BatteryProxy on: engines are validated once and kept in a state file, not rescanned; the
    /// panel's Refresh checks them again.
    cached: bool,
    saved: Option<Saved>,
    /// BatteryProxy on (Settings): the runtimes are read through its ports, not their own.
    proxy_ports: Option<BTreeMap<&'static str, u16>>,
    /// The idle timeout picked in the panel's settings, on top of every runtime's `[idle] after`.
    proxy_idle: Option<Duration>,
    cpus: f64,
    last_cpu: Option<(u64, u64)>,
    last_ticks: HashMap<String, u64>,
    last_time: Option<Instant>,
}

/// What a starting engine does to BatteryProxy.
#[derive(Debug, PartialEq)]
enum ProxyAction {
    Start,
    Stop,
    Leave,
}

/// A one-shot read (`--once`) never touches BatteryProxy; the widget's long run follows the setting.
fn proxy_action(battery_proxy: bool, once: bool) -> ProxyAction {
    match (once, battery_proxy) {
        (true, _) => ProxyAction::Leave,
        (false, true) => ProxyAction::Start,
        (false, false) => ProxyAction::Stop,
    }
}

impl Engine {
    fn new(preferred_gpu: Option<String>, battery_proxy: bool, idle_secs: Option<u64>, once: bool) -> Self {
        let proxy_idle = idle_secs.map(Duration::from_secs);
        // BatteryProxy outlives the engine: started while the setting is on, stopped when it is off.
        match proxy_action(battery_proxy, once) {
            ProxyAction::Start => proxy::ensure_running(proxy_idle),
            ProxyAction::Stop => proxy::stop_running(),
            ProxyAction::Leave => {}
        }
        let proxy_ports = battery_proxy.then(|| hybrid::proxy_ports(&hybrid::config_dir(), &hybrid::user_dir()));
        let mut runtimes = Runtimes::new();
        if let Some(ports) = &proxy_ports {
            runtimes.ports.extend(ports.iter().map(|(id, port)| (*id, *port)));
        }
        Engine {
            gpu: Gpu::new(preferred_gpu.as_deref()),
            runtimes,
            hybrid: hybrid::is_hybrid(),
            cached: battery_proxy,
            saved: None,
            proxy_ports,
            proxy_idle,
            cpus: std::thread::available_parallelism().map_or(1, |cpus| cpus.get()) as f64,
            last_cpu: None,
            last_ticks: HashMap::new(),
            last_time: None,
        }
    }

    /// Check the engines now and keep the result (BatteryProxy only).
    fn validate(&mut self) {
        let saved = hybrid::validate(&Runtimes::scan(), &hybrid::config_dir(), &hybrid::user_dir());
        // A state file that cannot be written still serves this session.
        let _ = hybrid::save(&hybrid::state_file(), &saved);
        self.saved = Some(saved);
    }

    /// BatteryProxy ports of the runtimes that are installed and configured, for Refresh.
    fn wake_targets(&self) -> Vec<(&'static str, u16)> {
        let Some(ports) = &self.proxy_ports else { return Vec::new() };
        let available = hybrid::validate(&Runtimes::scan(), &hybrid::config_dir(), &hybrid::user_dir()).available();
        ports
            .iter()
            .filter(|(id, _)| available.get(*id).copied().unwrap_or(false))
            .map(|(id, port)| (*id, *port))
            .collect()
    }

    /// Installed engines: the saved check with BatteryProxy (validated when there is none), the
    /// periodic scan otherwise.
    fn installed(&mut self) -> HashMap<&'static str, bool> {
        if !self.cached {
            return self.runtimes.installed(30).clone();
        }
        if self.saved.is_none() {
            self.saved = hybrid::load(&hybrid::state_file());
        }
        if self.saved.is_none() {
            self.validate();
        }
        self.saved.as_ref().map(Saved::available).unwrap_or_default()
    }

    fn system_stats(&mut self) -> Value {
        let stat = read("/proc/stat");
        let fields: Vec<u64> = stat
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .skip(1)
            .filter_map(|value| value.parse().ok())
            .collect();
        let mut cpu = Value::Null;
        if fields.len() >= 8 {
            let (idle, total) = (fields[3] + fields[4], fields[..8].iter().sum::<u64>());
            if let Some((last_idle, last_total)) = self.last_cpu {
                let span = total.saturating_sub(last_total).max(1) as f64;
                let busy = total.saturating_sub(last_total) as f64 - idle.saturating_sub(last_idle) as f64;
                cpu = json!(round1(100.0 * busy / span));
            }
            self.last_cpu = Some((idle, total));
        }
        let mut info = HashMap::new();
        for line in read("/proc/meminfo").lines() {
            if let Some((key, rest)) = line.split_once(':') {
                let kib = rest.split_whitespace().next().and_then(|value| value.parse::<u64>().ok()).unwrap_or(0);
                info.insert(key.to_string(), kib * 1024);
            }
        }
        let total = info.get("MemTotal").copied().unwrap_or(0);
        let used = total.saturating_sub(info.get("MemAvailable").copied().unwrap_or(0));
        // Logical CPUs online: the "cpuN" rows after the aggregate "cpu" row.
        let cores = stat.lines().skip(1).filter(|line| line.starts_with("cpu")).count();
        json!({"cpu": cpu, "cores": cores, "mem_used": used, "mem_total": total})
    }

    /// CPU ticks `pid` used since the last snapshot (0 on the first), remembering the new count.
    fn tick_delta(&mut self, pid: &str, elapsed: Option<f64>) -> u64 {
        let current = procs::ticks(pid);
        let used = match (elapsed, self.last_ticks.get(pid)) {
            (Some(_), Some(last)) => current.saturating_sub(*last),
            _ => 0,
        };
        self.last_ticks.insert(pid.to_string(), current);
        used
    }

    fn snapshot(&mut self) -> Value {
        // Another widget's engine (BatteryProxy off there) stops the shared proxy when it starts:
        // with it gone every proxy port is dead and the cards lose their data. Start it again.
        if self.proxy_ports.is_some() {
            proxy::ensure_running(self.proxy_idle);
        }
        self.gpu.refresh();
        let now = Instant::now();
        let elapsed = self.last_time.map(|last| now.duration_since(last).as_secs_f64());
        self.last_time = Some(now);
        let groups = procs::process_table();
        if let Some(vllm) = groups.get("vllm").filter(|_| self.proxy_ports.is_none()) {
            let port = runtimes::vllm_port(vllm);
            self.runtimes.ports.insert("vllm", port);
        }
        if let Some(seppia) = groups.get("seppia").filter(|_| self.proxy_ports.is_none()) {
            self.runtimes.ports.insert("seppia", runtimes::seppia_port(seppia));
        }
        if let Some(unsloth) = groups.get("unsloth").filter(|_| self.proxy_ports.is_none()) {
            self.runtimes.ports.insert("unsloth", runtimes::unsloth_port(unsloth));
        }
        if let Some(basalt) = groups.get("basalt").filter(|_| self.proxy_ports.is_none()) {
            self.runtimes.ports.insert("basalt", runtimes::basalt_port(basalt));
        }
        if let Some(strata) = groups.get("strata").filter(|_| self.proxy_ports.is_none()) {
            self.runtimes.ports.insert("strata", runtimes::strata_port(strata));
        }
        let mut clients = if groups.is_empty() { HashMap::new() } else { procs::clients_by_port(&self.runtimes.ports) };
        for label in procs::tool_clients(groups.get("llamacpp").map_or(&[], Vec::as_slice)) {
            let labels = clients.entry("llamacpp").or_default();
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        let gpu_vram = self.gpu.process_vram();
        let installed = self.installed();
        let mut seen = HashSet::new();
        let mut runtimes = Vec::new();
        // BatteryProxy on: the process on each proxy port, whose usage the cards show.
        // One process may serve every port: its CPU ticks are read once per snapshot.
        let proxies = match &self.proxy_ports {
            Some(ports) => procs::listeners_by_port(ports),
            None => HashMap::new(),
        };
        let mut proxy_ticks: HashMap<String, u64> = HashMap::new();
        for pid in proxies.values() {
            if !proxy_ticks.contains_key(pid) {
                let used = self.tick_delta(pid, elapsed);
                proxy_ticks.insert(pid.clone(), used);
                seen.insert(pid.clone());
            }
        }
        for (runtime, name) in RUNTIMES {
            let processes = groups.get(runtime).map_or(&[][..], Vec::as_slice);
            let (mut ticks, mut pss, mut vram, mut spilled) = (0u64, 0u64, 0u64, 0u64);
            for process in processes {
                seen.insert(process.pid.clone());
                ticks += self.tick_delta(&process.pid, elapsed);
                pss += procs::pss(&process.pid);
                vram += gpu_vram.get(&process.pid).copied().unwrap_or(0);
                spilled += self.gpu.spilled(&process.pid);
            }
            let proxy = self.proxy_ports.is_some().then(|| {
                let pid = proxies.get(runtime).map(String::as_str).unwrap_or_default();
                let ticks = proxy_ticks.get(pid).copied().unwrap_or(0);
                json!({
                    "running": !pid.is_empty(),
                    "cpu": elapsed.map(|elapsed| round1(100.0 * ticks as f64 / CLOCK_TICKS / elapsed / self.cpus)),
                    "memory": if pid.is_empty() { 0 } else { procs::pss(pid) },
                    "vram": gpu_vram.get(pid).copied().unwrap_or(0),
                })
            });
            // Down, with BatteryProxy ready to start it on the next model call.
            let asleep = processes.is_empty()
                && proxies.contains_key(runtime)
                && self.proxy_ports.as_ref().and_then(|ports| ports.get(runtime)).is_some_and(|port| {
                    http::json(*port, "/battlestation/status").is_some_and(|status| status["asleep"] == true)
                });
            let cpu = elapsed.map(|elapsed| round1(100.0 * ticks as f64 / CLOCK_TICKS / elapsed / self.cpus));
            let models = self.runtimes.models(runtime, processes);
            runtimes.push(json!({
                "id": runtime, "name": name, "running": !processes.is_empty(), "asleep": asleep,
                "installed": !processes.is_empty() || installed.get(runtime).copied().unwrap_or(true),
                "processes": processes.len(), "cpu": cpu,
                "memory": pss, "vram": vram, "models": models,
                // Asked for VRAM but evicted to system RAM: the GPU is overcommitted.
                "spilled": spilled,
                // Where the panel reads it: BatteryProxy's port, or the runtime's own.
                "port": self.runtimes.ports.get(runtime),
                "proxied": self.proxy_ports.as_ref().is_some_and(|ports| ports.contains_key(runtime)),
                // BatteryProxy's own usage, shown on the card instead of the runtime's.
                "proxy": proxy,
                "clients": clients.get(runtime).cloned().unwrap_or_default(),
            }));
        }
        self.last_ticks.retain(|pid, _| seen.contains(pid));

        let gpu = self.gpu.stats();
        let vram_used = gpu.as_ref().and_then(|gpu| gpu["vram_used"].as_u64()).unwrap_or(0);
        let gpu_busy = gpu.as_ref().and_then(|gpu| gpu["busy"].as_f64()).unwrap_or(0.0);
        // "sleeping" (llama.cpp router idle-unload) keeps the model listed but frees the GPU.
        let mut loaded: Vec<&Value> = runtimes
            .iter()
            .filter(|runtime| {
                let models = runtime["models"].as_array().map_or(&[][..], Vec::as_slice);
                models.iter().any(|model| matches!(model["state"].as_str(), Some("loaded" | "loading")))
                    || runtime["vram"].as_u64().unwrap_or(0) > HALF_GIB
            })
            .collect();
        let mut llm_vram: u64 = runtimes.iter().map(|runtime| runtime["vram"].as_u64().unwrap_or(0)).sum();
        if vram_used > 0 {
            llm_vram = llm_vram.min(vram_used); // never claim more than the GPU reports
        }
        loaded.sort_by_key(|runtime| std::cmp::Reverse(runtime["vram"].as_u64().unwrap_or(0)));
        let primary = loaded.first().map_or(Value::Null, |runtime| primary(runtime));
        let active = !loaded.is_empty();
        json!({
            "time": SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs()),
            "gpu": gpu,
            // Every GPU on this machine, for the panel's settings selector.
            "gpus": self.gpu.list(),
            "system": self.system_stats(),
            "active": active,
            "hybrid": self.hybrid,
            // Runtimes kept in the state file (BatteryProxy on), and when they were last validated
            // (Unix time): the panel shows Refresh.
            "cached": self.cached,
            "validated": self.saved.as_ref().filter(|_| self.cached).map(|saved| saved.validated),
            "llm_vram": llm_vram,
            "llm_spilled": runtimes.iter().map(|runtime| runtime["spilled"].as_u64().unwrap_or(0)).sum::<u64>(),
            // Everything else on the GPU: desktop compositor, shell, browser, driver.
            "other_vram": vram_used.saturating_sub(llm_vram),
            "other_apps": other_apps(&gpu_vram, &seen),
            // Generating: what the runtime says (llama.cpp slots, vLLM requests); for
            // runtimes that do not say, a resident model while the GPU is working.
            "busy": active && primary["generating"].as_bool().unwrap_or(gpu_busy >= 20.0),
            "primary": primary,
            "runtimes": runtimes,
        })
    }
}

/// How long Refresh waits for one runtime: past the longest `start_timeout_ms` shipped.
const REFRESH_WAIT: Duration = Duration::from_secs(310);

/// Refresh with BatteryProxy: ask each runtime's proxy, in parallel, to wake it and read its
/// lists (`POST /battlestation/refresh`), then ask the engine loop to validate again.
fn wake_runtimes(targets: Vec<(&'static str, u16)>, done: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let waiting: Vec<_> = targets
            .into_iter()
            .map(|(_, port)| std::thread::spawn(move || http::post_wait(port, "/battlestation/refresh", REFRESH_WAIT)))
            .collect();
        for thread in waiting {
            let _ = thread.join();
        }
        let _ = done.send("validate".into());
    });
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Non-LLM programs holding VRAM (desktop, browser, ...), the five largest by name.
fn other_apps(gpu_vram: &HashMap<String, u64>, llm_pids: &HashSet<String>) -> Value {
    let mut usage: Vec<(String, u64)> = Vec::new();
    for (pid, vram) in gpu_vram {
        if *vram < (16 << 20) || llm_pids.contains(pid) || !trusted(pid) {
            continue;
        }
        let name = Some(clean(&procs::comm(pid), 40)).filter(|name| !name.is_empty()).unwrap_or_else(|| pid.clone());
        match usage.iter_mut().find(|(known, _)| *known == name) {
            Some((_, total)) => *total += vram,
            None => usage.push((name, *vram)),
        }
    }
    usage.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    usage.into_iter().take(5).map(|(name, vram)| json!({"name": name, "vram": vram})).collect()
}

fn primary(runtime: &Value) -> Value {
    let models = runtime["models"].as_array().map_or(&[][..], Vec::as_slice);
    let model = models.iter().find(|model| model["state"] != "sleeping").cloned().unwrap_or(json!({}));
    let mut out = json!({"runtime": runtime["name"], "model": model.get("name").cloned().unwrap_or(json!(""))});
    for key in ["context", "context_used", "context_memory", "output_used", "output_limit", "generating", "speed"] {
        out[key] = model.get(key).cloned().unwrap_or(Value::Null);
    }
    out
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("proxy") => return proxy::main(),
        Some("restore") => return proxy::restore_main(),
        Some("detach") => {
            std::process::exit(if proxy::detach_main(std::env::args().nth(2).as_deref()) { 0 } else { 1 });
        }
        _ => {}
    }
    let mut once = false;
    let mut preferred_gpu = None;
    let mut battery_proxy = false;
    let mut idle_timeout = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--once" => once = true,
            // The GPU the panel picked in its settings; an unknown id falls back to auto.
            "--gpu" => preferred_gpu = args.next(),
            // BatteryProxy is on in the panel's settings.
            "--battery-proxy" => battery_proxy = true,
            // The idle timeout picked in the panel's settings, in seconds; on top of every
            // runtime's `[idle] after`. An unreadable value leaves the toml values alone.
            "--idle-timeout" => idle_timeout = args.next().and_then(|value| value.parse::<u64>().ok()),
            _ => {}
        }
    }
    let interval = std::env::var("LLM_USAGE_INTERVAL").ok().and_then(|value| value.parse::<f64>().ok()).unwrap_or(2.0);
    let interval = Duration::from_secs_f64(interval.max(0.2));
    // A panic inside a snapshot is reported as an error line, not on stderr.
    std::panic::set_hook(Box::new(|_| {}));
    let mut engine = Engine::new(preferred_gpu, battery_proxy, idle_timeout, once);
    let _ = catch_unwind(AssertUnwindSafe(|| engine.snapshot())); // prime CPU counters
    std::thread::sleep(if once { Duration::from_millis(500) } else { interval.min(Duration::from_secs(1)) });
    let stdout = std::io::stdout();
    // The panel's Refresh button writes a line on stdin. The sender stays here so the receiver
    // never disconnects: when the panel closes stdin the loop just keeps its normal pace.
    let (commands, requests) = mpsc::channel::<String>();
    if !once && engine.cached {
        let commands = commands.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                if commands.send(line).is_err() {
                    return;
                }
            }
        });
    }
    loop {
        let line = match catch_unwind(AssertUnwindSafe(|| engine.snapshot())) {
            Ok(snapshot) => snapshot.to_string(),
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|text| text.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "engine error".into());
                // keep streaming; the bar shows stale data otherwise
                json!({"error": message.chars().take(200).collect::<String>()}).to_string()
            }
        };
        let mut out = stdout.lock();
        if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
            return; // the widget went away
        }
        drop(out);
        if once {
            return;
        }
        // A Refresh request cuts the wait short. With BatteryProxy it first has every installed
        // runtime read for real (waking the sleeping ones) in the background, so snapshots keep
        // flowing; "validate" then comes back through the channel and shows the new check.
        let mut pending: Vec<String> = requests.recv_timeout(interval).into_iter().collect();
        pending.extend(requests.try_iter());
        for request in pending {
            match request.trim() {
                "refresh" => match engine.wake_targets() {
                    targets if targets.is_empty() => engine.validate(),
                    targets => wake_runtimes(targets, commands.clone()),
                },
                "validate" => engine.validate(),
                // A timeout picked in Settings while running: BatteryProxy takes it without a restart.
                command if command.starts_with("idle ") => {
                    if let Ok(secs) = command["idle ".len()..].trim().parse::<u64>() {
                        engine.proxy_idle = Some(Duration::from_secs(secs));
                        proxy::set_idle(engine.proxy_idle);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod proxy_action_tests {
    use super::*;

    #[test]
    fn once_never_touches_battery_proxy() {
        assert_eq!(proxy_action(false, true), ProxyAction::Leave);
        assert_eq!(proxy_action(true, true), ProxyAction::Leave);
    }

    #[test]
    fn the_widget_follows_the_setting() {
        assert_eq!(proxy_action(true, false), ProxyAction::Start);
        assert_eq!(proxy_action(false, false), ProxyAction::Stop);
    }
}
