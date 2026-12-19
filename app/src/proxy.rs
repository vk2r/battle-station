//! BatteryProxy: one listener per runtime, in front of the runtime's official port.
//!
//! It exists for monitoring. On a hybrid laptop only model calls, and the usage data of a model
//! that already holds the GPU, may reach the runtime; everything else the widget asks is answered
//! here, so the dGPU can stay suspended. A runtime is started on the first model call and stopped
//! or unloaded after `[idle] after` without calls. Design: development/proxy.md.
//!
//! `engine proxy` runs it. The widget's engine starts it while BatteryProxy is on in Settings and
//! stops it when it is off; it outlives the engine, so restarting the panel keeps the runtimes up.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::presets::Presets;
use crate::{http, hybrid, procs, units};

const HEAD_LIMIT: usize = 64 << 10;
const BODY_LIMIT: usize = 512 << 20;
/// A client has this long to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

static STOP: AtomicBool = AtomicBool::new(false);
/// Settings turned BatteryProxy off (SIGUSR1): the user services it took go back as they were. A plain
/// SIGTERM (the bar restarting, another widget's engine) leaves them taken, for the next BatteryProxy.
static RESTORE: AtomicBool = AtomicBool::new(false);

/// A start request for the spawner thread, with where to send the child.
type Spawn = (Command, mpsc::Sender<std::io::Result<Child>>);

/// The thread that starts runtimes. PR_SET_PDEATHSIG fires when the *thread* that forked the
/// child ends, so children must come from one that lives as long as BatteryProxy, never from
/// a connection's thread.
static SPAWNER: OnceLock<Mutex<mpsc::Sender<Spawn>>> = OnceLock::new();

fn start(command: Command) -> std::io::Result<Child> {
    let spawner = SPAWNER.get_or_init(|| {
        let (requests, incoming) = mpsc::channel::<Spawn>();
        std::thread::spawn(move || {
            for (mut command, reply) in incoming {
                let _ = reply.send(command.spawn());
            }
        });
        Mutex::new(requests)
    });
    let (reply, answer) = mpsc::channel();
    let sent = spawner.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).send((command, reply));
    sent.map_err(|_| std::io::Error::other("spawner gone"))?;
    answer.recv().map_err(|_| std::io::Error::other("spawner gone"))?
}

// --- Configuration -----------------------------------------------------------------

#[derive(Debug, Default)]
struct Lifecycle {
    /// child | daemon | systemd-user | external
    mode: String,
    unit: String,
    start: Vec<Vec<String>>,
    stop: Vec<Vec<String>>,
    start_timeout: Duration,
    stop_timeout: Duration,
    stop_on_exit: bool,
    /// A user service BatteryProxy took over (see `units`): `mode` and `unit` come from it.
    taken: bool,
}

#[derive(Debug, Default)]
struct Config {
    id: String,
    host: String,
    port: u16,
    upstream: u16,
    probe: String,
    command: Vec<String>,
    /// `[engine] presets`: one model per section, picked by each call's "model" (Seppia).
    presets: Option<PathBuf>,
    /// `[engine] required_args`, resolved: the plugin adds nothing else.
    args: Vec<String>,
    wake_methods: Vec<String>,
    wake_paths: Vec<String>,
    unknown_wakes: bool,
    unload_paths: Vec<String>,
    unload_bodies: Vec<String>,
    quiet_paths: Vec<String>,
    needs_engine: Vec<String>,
    synthesize: HashMap<String, Value>,
    /// `[quiet] remember`: GETs whose last answer is kept for when the runtime is down.
    remember: Vec<String>,
    block_paths: Vec<String>,
    lifecycle: Lifecycle,
    idle_after: Option<Duration>,
    idle_action: String,
    /// `[engine] auto_switch` (Unsloth): turn on Studio's Model auto-switch once it is ready.
    auto_switch: bool,
    /// The top-level `api_key` of the runtime's toml (Unsloth's owner key); never logged.
    api_key: Option<String>,
}

fn value<'a>(table: &'a toml::Table, key: &str) -> Option<&'a toml::Value> {
    let mut parts = key.split('.');
    let mut value = table.get(parts.next()?)?;
    for part in parts {
        value = value.get(part)?;
    }
    Some(value)
}

fn text(table: &toml::Table, key: &str) -> String {
    value(table, key).and_then(toml::Value::as_str).unwrap_or_default().to_string()
}

fn strings(table: &toml::Table, key: &str) -> Vec<String> {
    value(table, key)
        .and_then(toml::Value::as_array)
        .map(|items| items.iter().filter_map(toml::Value::as_str).map(String::from).collect())
        .unwrap_or_default()
}

fn millis(table: &toml::Table, key: &str, default: u64) -> Duration {
    let ms = value(table, key).and_then(toml::Value::as_integer).and_then(|ms| u64::try_from(ms).ok());
    Duration::from_millis(ms.unwrap_or(default))
}

fn port(table: &toml::Table, key: &str) -> Option<u16> {
    u16::try_from(value(table, key)?.as_integer()?).ok()
}

/// "90s", "500ms", "5m", "1h"; a bare number is seconds.
fn duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let split = text.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(text.len());
    let number: u64 = text[..split].parse().ok()?;
    match &text[split..] {
        "ms" => Some(Duration::from_millis(number)),
        "" | "s" => Some(Duration::from_secs(number)),
        "m" => Some(Duration::from_secs(number * 60)),
        "h" => Some(Duration::from_secs(number * 3600)),
        _ => None,
    }
}

/// `~/` at the start of an argument is the user's home, as a shell would expand it.
fn expand(arg: String) -> String {
    match arg.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
        None => arg,
    }
}

impl Config {
    fn parse(table: &toml::Table) -> Option<Config> {
        let commands = |key: &str| -> Vec<Vec<String>> {
            value(table, key)
                .and_then(toml::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(toml::Value::as_array)
                        .map(|command| command.iter().filter_map(toml::Value::as_str).map(String::from).collect())
                        .collect()
                })
                .unwrap_or_default()
        };
        let synthesize = value(table, "quiet.synthesize")
            .and_then(toml::Value::as_table)
            .map(|answers| {
                answers
                    .iter()
                    .filter_map(|(path, answer)| Some((path.clone(), serde_json::to_value(answer).ok()?)))
                    .collect()
            })
            .unwrap_or_default();
        let lifecycle = Lifecycle {
            mode: text(table, "lifecycle.mode"),
            unit: text(table, "lifecycle.unit"),
            start: commands("lifecycle.start"),
            stop: commands("lifecycle.stop"),
            start_timeout: millis(table, "lifecycle.start_timeout_ms", 60_000),
            stop_timeout: millis(table, "lifecycle.stop_timeout_ms", 10_000),
            stop_on_exit: text(table, "lifecycle.on_proxy_exit") == "stop",
            taken: false,
        };
        let idle_after = value(table, "idle.after").and_then(toml::Value::as_str).and_then(duration);
        Some(Config {
            id: text(table, "id"),
            host: Some(text(table, "proxy.host")).filter(|host| !host.is_empty()).unwrap_or("127.0.0.1".into()),
            port: port(table, "proxy.port")?,
            upstream: port(table, "upstream.port")?,
            probe: text(table, "upstream.probe"),
            command: strings(table, "engine.command"),
            presets: Some(text(table, "engine.presets")).filter(|path| !path.is_empty()).map(|path| expand(path).into()),
            args: hybrid::engine_args(&[], table).into_iter().map(expand).collect(),
            wake_methods: strings(table, "wake.methods"),
            wake_paths: strings(table, "wake.paths"),
            unknown_wakes: text(table, "wake.unknown") == "wake",
            unload_paths: strings(table, "wake.unload_paths"),
            unload_bodies: strings(table, "wake.unload_bodies"),
            quiet_paths: strings(table, "quiet.paths"),
            needs_engine: strings(table, "quiet.needs_engine"),
            synthesize,
            remember: strings(table, "quiet.remember"),
            block_paths: strings(table, "block.paths"),
            lifecycle,
            idle_after,
            auto_switch: value(table, "engine.auto_switch").and_then(toml::Value::as_bool).unwrap_or(false),
            api_key: Some(text(table, "api_key")).filter(|key| !key.is_empty()),
            idle_action: Some(text(table, "idle.action"))
                .filter(|action| !action.is_empty())
                .unwrap_or("nothing".into()),
        })
    }
}

// --- Routing -----------------------------------------------------------------------

/// `/api/v0/models/{model}` matches any path under `/api/v0/models/` (model ids contain "/").
fn matches(pattern: &str, path: &str) -> bool {
    match pattern.split_once('{') {
        Some((prefix, _)) => path.len() > prefix.len() && path.starts_with(prefix),
        None => pattern == path,
    }
}

fn listed(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| matches(pattern, path))
}

/// An Ollama-style unload: `keep_alive` 0 and nothing to generate.
fn unloads(body: &[u8]) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(body) else { return false };
    let zero = match &body["keep_alive"] {
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => matches!(text.trim(), "0" | "0s" | "0m" | "0h"),
        _ => false,
    };
    let empty = |key: &str| match &body[key] {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    };
    zero && empty("prompt") && empty("messages")
}

#[derive(Debug, PartialEq)]
enum Route {
    /// Never forwarded.
    Block,
    /// Frees the model: forwarded only if the runtime is up, and not counted as use.
    Unload,
    /// Monitoring: forwarded while the runtime is up, answered here otherwise; never wakes it.
    Quiet,
    /// Monitoring that only the runtime can answer: forwarded while it is up, refused otherwise.
    NeedsEngine,
    /// A model call: starts the runtime, then forwards.
    Wake,
}

fn route(config: &Config, method: &str, path: &str, websocket: bool, body: &[u8]) -> Route {
    if listed(&config.block_paths, path) {
        return Route::Block;
    }
    if listed(&config.unload_paths, path) || (method == "POST" && listed(&config.unload_bodies, path) && unloads(body))
    {
        return Route::Unload;
    }
    if listed(&config.quiet_paths, path) {
        return Route::Quiet;
    }
    if listed(&config.needs_engine, path) {
        return Route::NeedsEngine;
    }
    if listed(&config.wake_paths, path) {
        let method = if websocket { "WS" } else { method };
        return if config.wake_methods.iter().any(|allowed| allowed == method) {
            Route::Wake
        } else {
            Route::NeedsEngine
        };
    }
    if config.unknown_wakes { Route::Wake } else { Route::NeedsEngine }
}

// --- HTTP --------------------------------------------------------------------------

struct Request {
    method: String,
    /// Path and query, as the client sent them.
    target: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    websocket: bool,
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
}

fn read_line(reader: &mut impl BufRead, budget: &mut usize) -> std::io::Result<String> {
    let mut line = Vec::new();
    reader.by_ref().take(*budget as u64 + 1).read_until(b'\n', &mut line)?;
    if line.len() > *budget || !line.ends_with(b"\n") {
        return Err(std::io::Error::other("request head too large or cut"));
    }
    *budget -= line.len();
    Ok(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string())
}

fn read_request(reader: &mut impl BufRead) -> std::io::Result<Request> {
    let mut budget = HEAD_LIMIT;
    let first = read_line(reader, &mut budget)?;
    let mut parts = first.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(std::io::Error::other("bad request line"));
    };
    let mut headers = Vec::new();
    loop {
        let line = read_line(reader, &mut budget)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let mut body = Vec::new();
    let chunked =
        header(&headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if chunked {
        loop {
            let mut budget = HEAD_LIMIT;
            let size = read_line(reader, &mut budget)?;
            let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| std::io::Error::other("bad chunk"))?;
            if size == 0 {
                while !read_line(reader, &mut budget)?.is_empty() {}
                break;
            }
            if body.len() + size > BODY_LIMIT {
                return Err(std::io::Error::other("body too large"));
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..])?;
            read_line(reader, &mut budget)?;
        }
    } else if let Some(length) = header(&headers, "content-length") {
        let length: usize = length.parse().map_err(|_| std::io::Error::other("bad length"))?;
        if length > BODY_LIMIT {
            return Err(std::io::Error::other("body too large"));
        }
        body.resize(length, 0);
        reader.read_exact(&mut body)?;
    }
    let websocket = header(&headers, "upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let path = target.split(['?', '#']).next().unwrap_or("/").to_string();
    Ok(Request { method: method.to_string(), target: target.to_string(), path, headers, body, websocket })
}

fn respond(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Service Unavailable",
    };
    let (kind, body) = match body {
        Value::String(text) => ("text/plain; charset=utf-8", text.clone()),
        other => ("application/json", other.to_string()),
    };
    let reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

/// A remembered answer, as the runtime sent its body.
fn respond_bytes(stream: &mut TcpStream, body: &[u8]) {
    let kind = if body.starts_with(b"{") || body.starts_with(b"[") { "application/json" } else { "text/plain" };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
}

fn error(stream: &mut TcpStream, status: u16, message: &str) {
    respond(stream, status, &json!({"error": {"message": message, "type": "battery_proxy"}}));
}

/// Send the request to the runtime and stream its answer back, untouched: SSE and chunked
/// replies arrive as they are produced. A WebSocket upgrade is spliced both ways.
fn forward(client: &mut TcpStream, upstream_port: u16, request: &Request) -> std::io::Result<()> {
    let mut upstream = TcpStream::connect(("127.0.0.1", upstream_port))?;
    let mut head = format!("{} {} HTTP/1.1\r\n", request.method, request.target);
    for (name, value) in &request.headers {
        let hop =
            ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "content-length", "te", "upgrade"];
        if !hop.iter().any(|hop| name.eq_ignore_ascii_case(hop)) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if request.websocket {
        head.push_str("Connection: Upgrade\r\nUpgrade: websocket\r\n");
    } else {
        head.push_str("Connection: close\r\n");
    }
    if !request.body.is_empty() || matches!(request.method.as_str(), "POST" | "PUT" | "PATCH") {
        head.push_str(&format!("Content-Length: {}\r\n", request.body.len()));
    }
    head.push_str("\r\n");
    upstream.write_all(head.as_bytes())?;
    upstream.write_all(&request.body)?;
    client.set_read_timeout(None)?;
    if request.websocket {
        let (mut from_client, mut to_upstream) = (client.try_clone()?, upstream.try_clone()?);
        let pump = std::thread::spawn(move || {
            let _ = std::io::copy(&mut from_client, &mut to_upstream);
            let _ = to_upstream.shutdown(Shutdown::Write);
        });
        let _ = std::io::copy(&mut upstream, client);
        let _ = client.shutdown(Shutdown::Both);
        let _ = pump.join();
        return Ok(());
    }
    std::io::copy(&mut upstream, client)?;
    Ok(())
}

// --- Runtime state and lifecycle ---------------------------------------------------

struct State {
    inflight: u32,
    last_use: Instant,
    /// The idle action already ran since the last call.
    idled: bool,
    /// The runtime had work (was up) at the last idle check or call; a runtime found up when it was
    /// not starts its idle timer then, not at its last call (or at BatteryProxy's own start).
    up_seen: bool,
    /// The runtime BatteryProxy started itself (`lifecycle.mode = "child"`).
    child: Option<Child>,
    /// Last answer to each `[quiet] remember` path, by path and query.
    remembered: HashMap<String, Vec<u8>>,
    /// The `remember` paths were fetched since the runtime last came up.
    primed: bool,
    /// The preset the child runs (`[engine] presets`).
    loaded: Option<String>,
    /// Model calls being forwarded right now (a model switch waits for them).
    active: u32,
    /// Auto-switch: when it was last tried and whether Studio took it. Cleared when Studio stops.
    switch: Option<(Instant, bool)>,
}

struct Runtime {
    config: Config,
    state: Mutex<State>,
    /// One start at a time: calls that arrive while it starts wait for the same start.
    starting: Mutex<()>,
    /// Where `remembered` is kept between runs.
    cache: Option<PathBuf>,
}

/// `remembered-<id>.json` next to `units.json`: path and query to body text.
fn cache_path(id: &str) -> PathBuf {
    hybrid::state_file().with_file_name(format!("remembered-{id}.json"))
}

fn load_cache(path: &Path) -> HashMap<String, Vec<u8>> {
    let Ok(text) = std::fs::read_to_string(path) else { return HashMap::new() };
    let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&text) else { return HashMap::new() };
    entries.into_iter().filter_map(|(target, body)| Some((target, body.as_str()?.as_bytes().to_vec()))).collect()
}

fn log(id: &str, message: &str) {
    eprintln!("[{}] {id}: {message}", humantime());
}

fn humantime() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_secs());
    let day = secs % 86_400;
    format!("{:02}:{:02}:{:02}Z", day / 3600, day % 3600 / 60, day % 60)
}

fn run(command: &[String], timeout: Duration) -> bool {
    let Some((program, args)) = command.split_first() else { return false };
    crate::runtimes::run_status(Command::new(program).args(args), timeout)
}

impl Runtime {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn up(&self) -> bool {
        http::port_open(self.config.upstream)
    }

    /// Ready for model calls: `/health`-style probes must answer 2xx, the rest need the port.
    fn ready(&self) -> bool {
        if self.config.probe.starts_with('/') {
            http::get(self.config.upstream, &self.config.probe).is_some()
        } else {
            self.up()
        }
    }

    fn begin(&self) {
        let mut state = self.state();
        state.inflight += 1;
        state.idled = false;
        state.up_seen = true;
        state.last_use = Instant::now();
    }

    fn end(&self) {
        let mut state = self.state();
        state.inflight = state.inflight.saturating_sub(1);
        state.last_use = Instant::now();
    }

    fn ensure_up(&self) -> Result<(), String> {
        self.ensure_up_with(self.preset_for(b"").ok().flatten())
    }

    /// The presets file, read now (an edit applies to the next start); `None` without one.
    fn presets(&self) -> Option<Presets> {
        let path = self.config.presets.as_ref()?;
        match std::fs::read_to_string(path) {
            Ok(text) => Some(Presets::parse(&text)),
            Err(error) => {
                log(&self.config.id, &format!("presets {}: {error}", path.display()));
                None
            }
        }
    }

    /// The preset a model call runs on, with its engine arguments: the section its "model"
    /// names, or the file's `default =` when it names none. A call with no known model (and no
    /// default) loads nothing: `Err` with the message for the client. `Ok(None)` without presets
    /// (or in a mode where BatteryProxy does not start the runtime itself).
    fn preset_for(&self, body: &[u8]) -> Result<Option<(String, Vec<String>)>, String> {
        if self.config.lifecycle.mode != "child" {
            return Ok(None);
        }
        let Some(presets) = self.presets() else { return Ok(None) };
        let asked = serde_json::from_slice::<Value>(body).ok().and_then(|body| body["model"].as_str().map(String::from));
        let found = match asked.as_deref().filter(|asked| !asked.trim().is_empty()) {
            Some(asked) => presets.find(asked),
            None => presets.default_name(),
        };
        let Some(name) = found.map(String::from) else {
            let available = presets.names.join(", ");
            return Err(match asked {
                Some(asked) if !asked.trim().is_empty() => format!("model '{asked}' not found; available: {available}"),
                _ => format!("no model given; available: {available}"),
            });
        };
        match presets.args(&name) {
            Some(args) => Ok(Some((name, args))),
            None => Err(format!("preset '{name}' has no model = in {}", self.config.id)),
        }
    }

    /// Start the runtime unless it is ready. With a preset, a child running another model
    /// finishes the calls it is answering and is restarted with this one.
    fn ensure_up_with(&self, preset: Option<(String, Vec<String>)>) -> Result<(), String> {
        let _start = self.starting.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((name, _)) = &preset {
            let (running, loaded) = {
                let state = self.state();
                (state.child.is_some(), state.loaded.clone())
            };
            if running && loaded.as_deref() != Some(name.as_str()) {
                log(&self.config.id, &format!("model {} -> {name}", loaded.unwrap_or_default()));
                let deadline = Instant::now() + self.config.lifecycle.start_timeout;
                while self.state().active > 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(250));
                }
                self.stop();
            }
        }
        if self.ready() {
            self.after_ready();
            return Ok(());
        }
        let lifecycle = &self.config.lifecycle;
        log(&self.config.id, &format!("starting ({})", lifecycle.mode));
        match lifecycle.mode.as_str() {
            "child" => {
                // A child of ours that is not ready after its own start is broken: replace it.
                if self.state().child.is_some() {
                    self.stop();
                }
                self.spawn(preset)?
            }
            "daemon" => {
                for command in &lifecycle.start {
                    run(command, lifecycle.start_timeout);
                }
            }
            "systemd-user" => {
                run(
                    &["systemctl".into(), "--user".into(), "start".into(), lifecycle.unit.clone()],
                    lifecycle.start_timeout,
                );
            }
            _ => {} // external: the user's service; wait for it
        }
        let deadline = Instant::now() + lifecycle.start_timeout;
        while Instant::now() < deadline {
            if self.ready() {
                log(&self.config.id, "ready");
                self.after_ready();
                return Ok(());
            }
            if let Some(child) = self.state().child.as_mut()
                && !matches!(child.try_wait(), Ok(None))
            {
                return Err(format!("{} exited while starting", self.config.id));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err(format!("{} did not become ready in {} s", self.config.id, lifecycle.start_timeout.as_secs()))
    }

    /// With the runtime ready and before the call is forwarded: Unsloth's Model auto-switch.
    fn after_ready(&self) {
        if self.config.id == "unsloth" && self.config.auto_switch {
            self.enable_auto_switch(crate::runtimes::studio_key(self.config.api_key.as_deref()));
        }
    }

    /// Ask Studio to turn on Model auto-switch with the owner `key`. It never blocks the start: with
    /// no key, or when Studio refuses, one log line and the call goes on (Studio answers it as it
    /// would without the setting). Done once per Studio run; a failure is tried again after 30 s.
    fn enable_auto_switch(&self, key: Option<String>) {
        let retry = Duration::from_secs(30);
        match self.state().switch {
            Some((_, true)) => return,
            Some((at, false)) if at.elapsed() < retry => return,
            _ => {}
        }
        let id = &self.config.id;
        let done = match key {
            Some(key) => {
                let done = crate::runtimes::enable_auto_switch(self.config.upstream, &key);
                log(id, if done { "model auto-switch on" } else { "model auto-switch: Studio did not take it" });
                done
            }
            None => {
                log(id, "model auto-switch off: no Studio API key (api_key in unsloth.toml or UNSLOTH_STUDIO_AUTH_TOKEN)");
                false
            }
        };
        self.state().switch = Some((Instant::now(), done));
    }

    /// `[engine] command` plus `required_args`, in its own process group so stopping it takes
    /// its workers along; it dies with BatteryProxy.
    fn spawn(&self, preset: Option<(String, Vec<String>)>) -> Result<(), String> {
        let Some((program, base)) = self.config.command.split_first() else {
            return Err(format!("{}: [engine] command is empty", self.config.id));
        };
        let (loaded, args) = match preset {
            Some((name, args)) => {
                log(&self.config.id, &format!("model {name}"));
                (Some(name), hybrid::apply_required(&args, self.config.args.clone()))
            }
            None => (None, self.config.args.clone()),
        };
        let mut command = Command::new(program);
        command.args(base).args(&args).stdin(Stdio::null()).process_group(0);
        // SAFETY: prctl is async-signal-safe and touches only the new process.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = start(command).map_err(|error| format!("{program}: {error}"))?;
        let mut state = self.state();
        state.child = Some(child);
        state.loaded = loaded;
        Ok(())
    }

    fn stop(&self) {
        let lifecycle = &self.config.lifecycle;
        match lifecycle.mode.as_str() {
            "child" => {
                let Some(mut child) = self.state().child.take() else { return };
                self.state().loaded = None;
                self.state().switch = None;
                let group = -(child.id() as i32);
                // SAFETY: plain kill(2) on the child's own process group.
                unsafe { libc::kill(group, libc::SIGTERM) };
                let deadline = Instant::now() + lifecycle.stop_timeout;
                while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(100));
                }
                // SAFETY: as above.
                unsafe { libc::kill(group, libc::SIGKILL) };
                let _ = child.wait();
            }
            "daemon" => {
                for command in &lifecycle.stop {
                    run(command, lifecycle.stop_timeout);
                }
            }
            "systemd-user" => {
                run(
                    &["systemctl".into(), "--user".into(), "stop".into(), lifecycle.unit.clone()],
                    lifecycle.stop_timeout,
                );
            }
            _ => return, // external: never stopped here
        }
        if self.up() {
            log(&self.config.id, "warning: still listening after stop");
        } else {
            log(&self.config.id, "stopped");
        }
    }

    /// Free the GPU but keep the runtime: Ollama unloads each model in `/api/ps`, LM Studio
    /// unloads everything through its CLI.
    fn unload(&self) {
        match self.config.id.as_str() {
            "ollama" => {
                let loaded = http::json(self.config.upstream, "/api/ps");
                for model in loaded.as_ref().and_then(|ps| ps["models"].as_array()).into_iter().flatten() {
                    if let Some(name) = model["name"].as_str() {
                        http::post_json(
                            self.config.upstream,
                            "/api/generate",
                            &json!({"model": name, "keep_alive": 0}),
                        );
                    }
                }
            }
            "lmstudio" => {
                let lms = self.config.command.first().cloned().unwrap_or("lms".into());
                run(&[lms, "unload".into(), "--all".into()], self.config.lifecycle.stop_timeout);
            }
            "basalt" | "strata" => {
                let loaded = http::json(self.config.upstream, "/models");
                for row in loaded.as_ref().and_then(|models| models["data"].as_array()).into_iter().flatten() {
                    let state = row["status"]["value"].as_str().unwrap_or("loaded");
                    if !matches!(state, "loaded" | "loading" | "sleeping") {
                        continue;
                    }
                    if let Some(id) = row["id"].as_str() {
                        http::post_json(self.config.upstream, "/models/unload", &json!({"model": id}));
                    }
                }
            }
            _ => return,
        }
        log(&self.config.id, "unloaded");
    }

    /// Run `[idle] action` once the runtime has gone `[idle] after` without calls.
    fn check_idle(&self) {
        let Some(after) = idle_override().or(self.config.idle_after) else { return };
        let action = self.config.idle_action.as_str();
        // Idled, or never seen up, yet the runtime is up without a call through here (someone started
        // it directly): count the idle time from now and stop it like any other idle runtime.
        let has_work = self.has_work(action);
        let was_up = std::mem::replace(&mut self.state().up_seen, has_work);
        if action == "stop" && has_work && self.state().inflight == 0 && (self.state().idled || !was_up) {
            log(&self.config.id, "running without a call through BatteryProxy: idle timer restarted");
            let mut state = self.state();
            state.idled = false;
            state.last_use = Instant::now();
        }
        {
            let state = self.state();
            if state.idled || state.inflight > 0 || state.last_use.elapsed() < after {
                return;
            }
        }
        if has_work {
            log(&self.config.id, &format!("idle for {} s: {action}", after.as_secs()));
            self.release(action);
        }
        self.state().idled = true;
    }

    /// A taken unit someone enabled again (an updater, say) is disabled again.
    fn keep_taken(&self) {
        let lifecycle = &self.config.lifecycle;
        if lifecycle.taken && units::keep_disabled(&lifecycle.unit) {
            log(&self.config.id, &format!("{} was enabled again: disabled", lifecycle.unit));
        }
    }

    /// Whether `action` would free anything: in `child` mode only what BatteryProxy started.
    fn has_work(&self, action: &str) -> bool {
        match (action, self.config.lifecycle.mode.as_str()) {
            ("stop", "child") => self.state().child.is_some(),
            ("stop", "external") | ("nothing", _) => false,
            _ => self.up(),
        }
    }

    fn release(&self, action: &str) {
        if action == "stop" && self.config.id == "lmstudio" {
            self.unload();
        }
        match action {
            "stop" => self.stop(),
            "unload" => self.unload(),
            _ => {}
        }
    }

    /// What Detach (`POST /battlestation/detach`) does now: the `[idle]` action, or else
    /// unloading where the runtime can unload (Ollama, LM Studio); nothing when the
    /// runtime is down or not BatteryProxy's to stop.
    fn detach_action(&self) -> Option<&str> {
        let configured = self.config.idle_action.as_str();
        if self.has_work(configured) {
            Some(configured)
        } else {
            (matches!(self.config.id.as_str(), "ollama" | "lmstudio" | "basalt" | "strata") && self.up())
                .then_some("unload")
        }
    }

    /// `GET /battlestation/status`: what the panel shows for a runtime with no process.
    fn status(&self) -> Value {
        let lifecycle = &self.config.lifecycle;
        let wakes = match lifecycle.mode.as_str() {
            "child" => !self.config.command.is_empty(),
            "daemon" => !lifecycle.start.is_empty(),
            "systemd-user" => !lifecycle.unit.is_empty(),
            _ => false,
        };
        let up = self.up();
        let state = self.state();
        json!({
            "id": self.config.id,
            "up": up,
            // Down, and the next model call starts it: asleep, not stopped.
            "asleep": !up && wakes,
            "idled": state.idled,
            "inflight": state.inflight,
            "started": state.child.is_some(),
            "loaded": state.loaded.clone().filter(|_| state.child.is_some()),
        })
    }

    /// BatteryProxy's own routes, under `/battlestation/`.
    fn control(&self, stream: &mut TcpStream, method: &str, name: &str) {
        match (method, name) {
            ("GET", "status") => respond(stream, 200, &self.status()),
            ("POST", "detach") => {
                let action = self.detach_action().map(String::from);
                // Stopping may take `stop_timeout`: the answer goes first.
                respond(stream, 200, &json!({"freeing": action.is_some()}));
                let _ = stream.shutdown(Shutdown::Both);
                if let Some(action) = action {
                    log(&self.config.id, &format!("detach: {action}"));
                    self.release(&action);
                }
                self.state().idled = true;
            }
            ("POST", "refresh") => {
                // The panel's Refresh: wake the runtime, read its lists for real and, when it
                // was asleep and nothing else is using it, put it back to sleep right away.
                // Nothing to read (no `[quiet] remember`, e.g. Seppia, whose models are its
                // presets): never woken, a model load just to stop it again helps nobody.
                if self.config.remember.is_empty() {
                    return respond(stream, 200, &json!({"refreshed": 0, "slept": false}));
                }
                let was_up = self.up();
                self.begin();
                match self.ensure_up() {
                    Ok(()) => {
                        let fetched = self.fill();
                        let slept = !was_up && self.sleep_after_refresh();
                        respond(stream, 200, &json!({"refreshed": fetched, "slept": slept}));
                    }
                    Err(message) => {
                        log(&self.config.id, &message);
                        error(stream, 503, &message);
                    }
                }
                self.end();
            }
            _ => error(stream, 404, "unknown BatteryProxy route"),
        }
    }

    /// After a Refresh that woke the runtime: the `[idle]` action now instead of after the idle
    /// time, unless another call is using it. True when it was put back to sleep.
    fn sleep_after_refresh(&self) -> bool {
        let action = self.config.idle_action.clone();
        if self.state().inflight > 1 || !self.has_work(&action) {
            return false;
        }
        log(&self.config.id, &format!("refreshed: {action}"));
        self.release(&action);
        self.state().idled = true;
        true
    }

    /// Fetch every `remember` path from the runtime and keep the answers; how many arrived.
    fn fill(&self) -> usize {
        let mut fetched = 0;
        for path in self.config.remember.iter().filter(|path| !path.contains('{')) {
            if let Some(body) = http::get(self.config.upstream, path) {
                self.keep(path, body);
                fetched += 1;
            }
        }
        fetched
    }

    /// A `[quiet] remember` GET while the runtime is up: fetched whole, kept, and passed on.
    fn remember(&self, stream: &mut TcpStream, target: &str) -> bool {
        let Some(body) = http::get(self.config.upstream, target) else { return false };
        respond_bytes(stream, &body);
        self.keep(target, body);
        true
    }

    /// Keep an answer in memory and on disk (only when it changed).
    fn keep(&self, target: &str, body: Vec<u8>) {
        let snapshot = {
            let mut state = self.state();
            if state.remembered.get(target) == Some(&body) {
                return;
            }
            state.remembered.insert(target.to_string(), body);
            state
                .remembered
                .iter()
                .filter_map(|(target, body)| Some((target.clone(), Value::from(std::str::from_utf8(body).ok()?))))
                .collect::<serde_json::Map<_, _>>()
        };
        let Some(path) = &self.cache else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temp = path.with_extension("json.tmp");
        if std::fs::write(&temp, Value::Object(snapshot).to_string()).is_ok() {
            let _ = std::fs::rename(&temp, path);
        }
    }

    /// Once the runtime is ready (woken, or running already), fetch every `remember` path
    /// in the background so the lists exist before a client asks for them while it sleeps.
    fn prime(self: &Arc<Self>) {
        if !self.ready() {
            let mut state = self.state();
            state.primed = false;
            state.switch = None;
            return;
        }
        if std::mem::replace(&mut self.state().primed, true) {
            return;
        }
        let runtime = Arc::clone(self);
        std::thread::spawn(move || {
            runtime.fill();
        });
    }

    fn handle(&self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
        let Ok(reader) = stream.try_clone() else { return };
        let mut reader = BufReader::new(reader);
        let request = match read_request(&mut reader) {
            Ok(request) => request,
            Err(_) => return error(&mut stream, 400, "bad request"),
        };
        let config = &self.config;
        if let Some(name) = request.path.strip_prefix("/battlestation/") {
            return self.control(&mut stream, &request.method, name);
        }
        // One model per process: the models are the presets, listed here whether it runs or not.
        if request.method == "GET"
            && matches!(request.path.as_str(), "/v1/models" | "/models")
            && let Some(presets) = self.presets()
        {
            let loaded = {
                let state = self.state();
                state.loaded.clone().filter(|_| state.child.is_some())
            };
            return respond(&mut stream, 200, &presets.listing(&config.id, loaded.as_deref()));
        }
        let result = match route(config, &request.method, &request.path, request.websocket, &request.body) {
            Route::Block => return error(&mut stream, 403, "blocked by BatteryProxy"),
            Route::Unload if !self.up() => return respond(&mut stream, 200, &json!({"status": "nothing loaded"})),
            Route::Quiet if !self.up() => {
                // What the runtime last said wins; the synthesized answer is for before the first.
                let remembered = self.state().remembered.get(&request.target).cloned();
                return match (remembered, config.synthesize.get(&request.path)) {
                    (Some(body), _) => respond_bytes(&mut stream, &body),
                    (None, Some(answer)) => respond(&mut stream, 200, answer),
                    (None, None) => error(&mut stream, 503, "runtime asleep (BatteryProxy)"),
                };
            }
            Route::Quiet
                if request.method == "GET"
                    && listed(&config.remember, &request.path)
                    && self.remember(&mut stream, &request.target) =>
            {
                Ok(())
            }
            Route::NeedsEngine if !self.up() => return error(&mut stream, 503, "runtime asleep (BatteryProxy)"),
            Route::Unload | Route::Quiet | Route::NeedsEngine => forward(&mut stream, config.upstream, &request),
            Route::Wake => {
                let preset = match self.preset_for(&request.body) {
                    Ok(preset) => preset,
                    Err(message) => {
                        log(&config.id, &message);
                        return error(&mut stream, 400, &message);
                    }
                };
                self.begin();
                let result = match self.ensure_up_with(preset) {
                    Ok(()) => {
                        self.state().active += 1;
                        let result = forward(&mut stream, config.upstream, &request);
                        let mut state = self.state();
                        state.active = state.active.saturating_sub(1);
                        result
                    }
                    Err(message) => {
                        log(&config.id, &message);
                        error(&mut stream, 503, &message);
                        Ok(())
                    }
                };
                self.end();
                result
            }
        };
        if let Err(error) = result {
            // The client went away mid-stream, or the runtime closed: nothing to answer.
            let _ = error;
        }
    }
}

// --- Process -----------------------------------------------------------------------

/// `$XDG_RUNTIME_DIR/battlestation/proxy.pid`: one BatteryProxy per user.
fn pid_file() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|path| PathBuf::from(path).is_absolute())
        .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().into_owned());
    PathBuf::from(base).join("battlestation/proxy.pid")
}

/// `$XDG_STATE_HOME/battlestation/proxy.idle` (beside the state file): the idle timeout picked in
/// Settings, in seconds, written by the engine. BatteryProxy reads it every two seconds and applies
/// it on top of every runtime's `[idle] after`, without restarting; no file means the toml values.
fn idle_file() -> PathBuf {
    hybrid::state_file().with_file_name("proxy.idle")
}

/// The idle timeout in `idle_file`, if it names one.
fn read_idle() -> Option<Duration> {
    let secs = std::fs::read_to_string(idle_file()).ok()?.trim().parse::<u64>().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// The idle timeout BatteryProxy applies now, in seconds; 0 for the toml values.
static IDLE_SECS: AtomicU64 = AtomicU64::new(0);

fn idle_override() -> Option<Duration> {
    Some(IDLE_SECS.load(Ordering::SeqCst)).filter(|secs| *secs > 0).map(Duration::from_secs)
}

/// Take the timeout in `idle_file`, logging a change.
fn reload_idle() {
    let secs = read_idle().map_or(0, |after| after.as_secs());
    if IDLE_SECS.swap(secs, Ordering::SeqCst) != secs {
        let shown = if secs > 0 { format!("{secs} s") } else { "the runtimes' own".into() };
        log("proxy", &format!("idle timeout: {shown}"));
    }
}

/// Hand BatteryProxy the idle timeout picked in Settings (`None`: the toml values). It takes it
/// within two seconds; the file is only written when it changes.
pub fn set_idle(idle: Option<Duration>) {
    let path = idle_file();
    match idle {
        Some(after) if read_idle() != Some(after) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, after.as_secs().to_string());
        }
        None if path.exists() => {
            let _ = std::fs::remove_file(&path);
        }
        _ => {}
    }
}

/// The pid of a live `engine proxy`, if the pid file names one.
fn running() -> Option<i32> {
    let pid = std::fs::read_to_string(pid_file()).ok()?.trim().parse::<i32>().ok()?;
    let argv = procs::argv(&pid.to_string());
    let is_proxy = argv.get(1).is_some_and(|arg| arg == "proxy")
        && argv.first().is_some_and(|exe| exe.rsplit('/').next() == Some("engine"));
    (is_proxy && procs::trusted(&pid.to_string())).then_some(pid)
}

/// Start BatteryProxy unless it already runs: detached, in its own process group, logging to
/// `$XDG_STATE_HOME/battlestation/proxy.log`. `idle` is the timeout picked in Settings: a running
/// proxy takes a new one without restarting.
pub fn ensure_running(idle: Option<Duration>) {
    set_idle(idle);
    if running().is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let log = hybrid::state_file().with_file_name("proxy.log");
    if let Some(parent) = log.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stderr = std::fs::File::create(&log).map(Stdio::from).unwrap_or(Stdio::null());
    let mut command = Command::new(exe);
    command.arg("proxy").stdin(Stdio::null()).stdout(Stdio::null()).stderr(stderr).process_group(0);
    if let Ok(mut child) = command.spawn() {
        // Reaped here while the engine lives; afterwards init adopts it.
        std::thread::spawn(move || child.wait());
    }
}

/// Stop BatteryProxy (Settings turned it off): it stops the runtimes it started and puts back the user
/// services it took. Without a BatteryProxy to do it, the saved state is restored here.
pub fn stop_running() {
    if let Some(pid) = running() {
        // SAFETY: plain kill(2) on a pid just checked to be our own `engine proxy`.
        unsafe { libc::kill(pid, libc::SIGUSR1) };
    } else {
        units::restore_all(&units::state_path());
    }
}

/// `engine restore`: put the user services BatteryProxy took back as they were, by hand.
pub fn restore_main() {
    if let Some(pid) = running() {
        // SAFETY: as in stop_running.
        unsafe { libc::kill(pid, libc::SIGUSR1) };
    } else {
        units::restore_all(&units::state_path());
    }
}

/// `engine detach [runtime]`: Detach through BatteryProxy, so it knows the runtime was freed
/// on purpose. True (exit 0) when BatteryProxy is freeing something; otherwise (or when it is off)
/// free-gpu.sh then frees whatever BatteryProxy did not start.
pub fn detach_main(only: Option<&str>) -> bool {
    if running().is_none() {
        return false;
    }
    let ports = hybrid::proxy_ports(&hybrid::config_dir(), &hybrid::user_dir());
    let mut freeing = false;
    for (id, port) in ports.iter().filter(|(id, _)| only.is_none_or(|only| only == **id)) {
        let answer = http::post_json(*port, "/battlestation/detach", &json!({}));
        if answer.as_ref().is_some_and(|answer| answer["freeing"] == true) {
            println!("{id}");
            freeing = true;
        }
    }
    freeing
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_restore(_: libc::c_int) {
    RESTORE.store(true, Ordering::SeqCst);
    STOP.store(true, Ordering::SeqCst);
}

/// A runtime whose upstream a user service keeps running becomes `systemd-user` with that unit,
/// unless the user's own file picked another mode. A unit taken before (BatteryProxy restarted) is
/// kept; one whose runtime no longer qualifies goes back.
fn adopt(id: &'static str, config: &mut Config, saved: &mut units::Units, path: &std::path::Path) {
    // With presets BatteryProxy picks the model, which a user service cannot do: never taken.
    if config.lifecycle.mode != "child" || config.presets.is_some() {
        if let Some(taken) = saved.remove(id) {
            units::put_back(&taken);
            units::save(path, saved);
        }
        return;
    }
    let unit = match saved.get(id) {
        Some(taken) => {
            units::keep(taken);
            Some(taken.unit.clone())
        }
        None => units::take(id, config.upstream, saved, path),
    };
    if let Some(unit) = unit {
        log(id, &format!("takes over {unit} (user service): started on a model call, stopped when idle"));
        config.lifecycle.mode = "systemd-user".into();
        config.lifecycle.unit = unit;
        config.lifecycle.taken = true;
    }
}

/// `engine proxy`: listen on every runtime's `[proxy]` port until SIGTERM.
pub fn main() {
    if let Some(pid) = running() {
        eprintln!("BatteryProxy already runs (pid {pid})");
        return;
    }
    let pid_path = pid_file();
    if let Some(parent) = pid_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&pid_path, std::process::id().to_string());
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, on_restore as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    // The idle timeout picked in Settings, on top of every runtime's `[idle] after`; checked again
    // every two seconds below.
    reload_idle();
    let (defaults, user) = (hybrid::config_dir(), hybrid::user_dir());
    let units_path = units::state_path();
    let mut saved = units::load(&units_path);
    let mut runtimes = Vec::new();
    for (id, _) in crate::RUNTIMES {
        let Some(mut config) = hybrid::config(&defaults, &user, id).as_ref().and_then(Config::parse) else {
            log(id, "no valid configuration, skipped");
            continue;
        };
        // A proxy being replaced may still hold the port for a moment while it exits.
        let mut bound = TcpListener::bind((config.host.as_str(), config.port));
        for _ in 0..30 {
            if !matches!(&bound, Err(error) if error.kind() == std::io::ErrorKind::AddrInUse) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            bound = TcpListener::bind((config.host.as_str(), config.port));
        }
        let listener = match bound {
            Ok(listener) => listener,
            Err(error) => {
                log(id, &format!("cannot listen on {}:{}: {error}", config.host, config.port));
                continue;
            }
        };
        log(id, &format!("listening on {}:{} -> {}", config.host, config.port, config.upstream));
        adopt(id, &mut config, &mut saved, &units_path);
        let cache = cache_path(id);
        let state = State {
            inflight: 0,
            last_use: Instant::now(),
            idled: false,
            up_seen: false,
            child: None,
            remembered: load_cache(&cache),
            primed: false,
            loaded: None,
            active: 0,
            switch: None,
        };
        let runtime =
            Arc::new(Runtime { config, state: Mutex::new(state), starting: Mutex::new(()), cache: Some(cache) });
        let accepting = Arc::clone(&runtime);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let runtime = Arc::clone(&accepting);
                std::thread::spawn(move || runtime.handle(stream));
            }
        });
        runtimes.push(runtime);
    }
    let mut ticks = 0u32;
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(250));
        ticks += 1;
        if ticks.is_multiple_of(8) {
            reload_idle();
            for runtime in &runtimes {
                runtime.check_idle();
                runtime.prime();
            }
        }
        if ticks.is_multiple_of(20) {
            for runtime in &runtimes {
                runtime.keep_taken();
            }
        }
    }
    for runtime in &runtimes {
        // A taken unit stays as it is: the next BatteryProxy picks it up, or Settings puts it back.
        if runtime.config.lifecycle.stop_on_exit && !runtime.config.lifecycle.taken {
            runtime.stop();
        }
    }
    if RESTORE.load(Ordering::SeqCst) {
        units::restore_all(&units_path);
    }
    if std::fs::read_to_string(&pid_path).is_ok_and(|pid| pid.trim() == std::process::id().to_string()) {
        let _ = std::fs::remove_file(&pid_path);
    }
    log("proxy", "exit");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn shipped(id: &str) -> Config {
        let defaults = Path::new(env!("CARGO_MANIFEST_DIR")).join("runtimes");
        let table = hybrid::config(&defaults, Path::new("/nonexistent"), id).unwrap();
        Config::parse(&table).unwrap()
    }

    #[test]
    fn shipped_configs_parse() {
        let llama = shipped("llamacpp");
        assert_eq!((llama.port, llama.upstream), (9080, 8080));
        assert_eq!(llama.args, ["--metrics", "--slots", "--port", "8080"]);
        assert_eq!(llama.idle_after, Some(Duration::from_secs(90)));
        assert!(llama.lifecycle.stop_on_exit);
        let vllm = shipped("vllm");
        assert!(vllm.args[1].ends_with("/vllm/config.yaml") && !vllm.args[1].starts_with('~'));
        assert_eq!(shipped("lmstudio").lifecycle.start.len(), 2);
        assert_eq!(shipped("ollama").synthesize["/api/ps"], json!({"models": []}));
        assert_eq!(shipped("vllm").remember, ["/version", "/v1/models"]);
        let seppia = shipped("seppia");
        assert_eq!((seppia.port, seppia.upstream), (9003, 8003));
        assert!(seppia.presets.as_ref().is_some_and(|path| path.ends_with("seppia/seppia.ini") && path.is_absolute()));
        assert_eq!(route(&seppia, "POST", "/v1/messages", false, b""), Route::Wake);
        assert_eq!(route(&seppia, "GET", "/v1/stats", false, b""), Route::Quiet);
        let basalt = shipped("basalt");
        assert_eq!((basalt.port, basalt.upstream), (9081, 8080));
        assert_eq!(basalt.idle_action, "unload");
        let strata = shipped("strata");
        assert_eq!((strata.port, strata.upstream), (9082, 8080));
        assert_eq!(strata.idle_action, "unload");
        let unsloth = shipped("unsloth");
        assert_eq!((unsloth.port, unsloth.upstream), (9004, 8888));
        assert_eq!(unsloth.args, ["-H", "127.0.0.1", "-p", "8888", "--api-only", "--disable-tools"]);
        assert!(unsloth.auto_switch && unsloth.api_key.is_none());
        assert!(!shipped("llamacpp").auto_switch);
        assert!(unsloth.remember.is_empty()); // BatteryProxy reads without a key and Studio answers 401
        assert_eq!(unsloth.synthesize["/v1/models"], json!({"object": "list", "data": []}));
        assert_eq!(route(&unsloth, "POST", "/v1/chat/completions", false, b""), Route::Wake);
        assert_eq!(route(&unsloth, "POST", "/api/inference/load", false, b""), Route::Wake);
        assert_eq!(route(&unsloth, "POST", "/api/inference/unload", false, b""), Route::Unload);
        assert_eq!(route(&unsloth, "GET", "/api/liveness", false, b""), Route::Quiet);
        assert_eq!(route(&unsloth, "GET", "/api/inference/status", false, b""), Route::Quiet);
        assert_eq!(route(&unsloth, "GET", "/slots", false, b""), Route::Quiet);
        assert_eq!(route(&unsloth, "POST", "/tokenize", false, b""), Route::NeedsEngine);
    }

    #[test]
    fn routes() {
        let llama = shipped("llamacpp");
        assert_eq!(route(&llama, "GET", "/metrics", false, b""), Route::Quiet);
        assert_eq!(route(&llama, "POST", "/v1/chat/completions", false, b""), Route::Wake);
        assert_eq!(route(&llama, "GET", "/v1/realtime", true, b""), Route::Wake);
        assert_eq!(route(&llama, "GET", "/v1/chat/completions", false, b""), Route::NeedsEngine);
        assert_eq!(route(&llama, "POST", "/models/unload", false, b""), Route::Unload);
        assert_eq!(route(&llama, "GET", "/something-new", false, b""), Route::Wake);
        let vllm = shipped("vllm");
        assert_eq!(route(&vllm, "POST", "/sleep", false, b""), Route::Block);
        assert_eq!(route(&vllm, "POST", "/tokenize", false, b""), Route::NeedsEngine);
        let lmstudio = shipped("lmstudio");
        assert_eq!(route(&lmstudio, "GET", "/api/v0/models/qwen/qwen3-8b", false, b""), Route::Quiet);
        assert_eq!(route(&lmstudio, "GET", "/api/v0/models/", false, b""), Route::Wake);
        let ollama = shipped("ollama");
        assert_eq!(route(&ollama, "POST", "/api/generate", false, br#"{"model":"q","keep_alive":0}"#), Route::Unload);
        assert_eq!(route(&ollama, "POST", "/api/generate", false, br#"{"model":"q","prompt":"hi"}"#), Route::Wake);
        assert_eq!(route(&ollama, "POST", "/api/show", false, b""), Route::Quiet);
    }

    #[test]
    fn durations() {
        assert_eq!(duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(duration("soon"), None);
    }

    #[test]
    fn reads_plain_and_chunked_requests() {
        let raw = b"POST /v1/chat/completions?x=1 HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\n{}";
        let request = read_request(&mut &raw[..]).unwrap();
        assert_eq!(
            (request.path.as_str(), request.target.as_str()),
            ("/v1/chat/completions", "/v1/chat/completions?x=1")
        );
        assert_eq!(request.body, b"{}");
        let raw = b"POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        assert_eq!(read_request(&mut &raw[..]).unwrap().body, b"{}");
        let raw = b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        assert!(read_request(&mut &raw[..]).unwrap().websocket);
    }

    #[test]
    fn stops_a_runtime_started_outside_after_idling() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = shipped("llamacpp");
        config.upstream = listener.local_addr().unwrap().port();
        config.idle_after = Some(Duration::from_millis(50));
        config.idle_action = "stop".into();
        config.lifecycle.mode = "daemon".into();
        let marker = std::env::temp_dir().join(format!("bp-idle-{}", std::process::id()));
        config.lifecycle.stop = vec![vec!["touch".into(), marker.display().to_string()]];
        let state = State {
            inflight: 0,
            last_use: Instant::now(),
            idled: true,
            up_seen: false,
            child: None,
            remembered: HashMap::new(),
            primed: false,
            loaded: None,
            active: 0,
            switch: None,
        };
        let runtime = Runtime { config, state: Mutex::new(state), starting: Mutex::new(()), cache: None };
        // Idled while down, then started outside: the timer restarts and it is not stopped yet.
        runtime.check_idle();
        assert!(!runtime.state().idled && !marker.exists());
        std::thread::sleep(Duration::from_millis(80));
        runtime.check_idle();
        assert!(marker.exists() && runtime.state().idled);
        let _ = std::fs::remove_file(&marker);
    }
    #[test]
    fn a_runtime_found_up_gets_a_full_idle_time_even_with_an_old_last_use() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = shipped("llamacpp");
        config.upstream = listener.local_addr().unwrap().port();
        config.idle_after = Some(Duration::from_millis(300));
        config.idle_action = "stop".into();
        config.lifecycle.mode = "daemon".into();
        let marker = std::env::temp_dir().join(format!("bp-idle-fresh-{}", std::process::id()));
        config.lifecycle.stop = vec![vec!["touch".into(), marker.display().to_string()]];
        // BatteryProxy started a while ago (`last_use` old) and was never idled: the runtime comes up
        // outside now, so the idle time counts from here, not from BatteryProxy's start.
        let state = State {
            inflight: 0,
            last_use: Instant::now() - Duration::from_secs(5),
            idled: false,
            up_seen: false,
            child: None,
            remembered: HashMap::new(),
            primed: false,
            loaded: None,
            active: 0,
            switch: None,
        };
        let runtime = Runtime { config, state: Mutex::new(state), starting: Mutex::new(()), cache: None };
        runtime.check_idle();
        assert!(!marker.exists() && !runtime.state().idled);
        runtime.check_idle();
        assert!(!marker.exists());
        std::thread::sleep(Duration::from_millis(350));
        runtime.check_idle();
        assert!(marker.exists() && runtime.state().idled);
        let _ = std::fs::remove_file(&marker);
    }

    /// A runtime that answers every GET with `body`, on a free port.
    fn fake_upstream(body: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 2048];
                let _ = stream.read(&mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    /// A port nothing listens on, and that no other test can be handed. Dropping a bound
    /// listener frees its number for any parallel `bind(0)`, which then answers for a runtime
    /// that must stay asleep. A held client socket keeps its local port taken (std sets no
    /// SO_REUSEADDR on it, so the kernel will not give that number to anyone else) while
    /// connecting to the number is refused once the listener is gone.
    fn dead_port() -> u16 {
        static HELD: Mutex<Vec<TcpStream>> = Mutex::new(Vec::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let port = client.local_addr().unwrap().port();
        HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(client);
        port
    }

    fn sleeping(id: &str, cache: Option<PathBuf>) -> Arc<Runtime> {
        let mut config = shipped(id);
        config.upstream = dead_port();
        let state = State {
            inflight: 0,
            last_use: Instant::now(),
            idled: false,
            up_seen: false,
            child: None,
            remembered: HashMap::new(),
            primed: false,
            loaded: None,
            active: 0,
            switch: None,
        };
        Arc::new(Runtime { config, state: Mutex::new(state), starting: Mutex::new(()), cache })
    }

    /// GET `path` through `runtime.handle`; returns status line and body.
    fn ask(runtime: &Arc<Runtime>, path: &str) -> (String, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        write!(client, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        let (server, _) = listener.accept().unwrap();
        runtime.handle(server);
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_string(), body.to_string())
    }

    #[test]
    fn every_models_list_is_remembered() {
        let listed_for = |id: &str, path: &str| listed(&shipped(id).remember, path);
        assert!(listed_for("llamacpp", "/models") && listed_for("llamacpp", "/v1/models"));
        // Pi lists unloaded presets only when /props says the router autoloads them.
        assert!(listed_for("llamacpp", "/props"));
        assert!(listed_for("ollama", "/api/tags") && listed_for("ollama", "/v1/models"));
        for path in ["/v1/models", "/api/v0/models", "/api/v1/models"] {
            assert!(listed_for("lmstudio", path), "{path}");
        }
        assert!(listed_for("vllm", "/v1/models"));
    }

    #[test]
    fn serves_a_remembered_list_while_asleep_before_the_synthesized_one() {
        let runtime = sleeping("lmstudio", None);
        // Never seen: the synthesized empty list.
        assert_eq!(ask(&runtime, "/v1/models").1, r#"{"data":[],"object":"list"}"#);
        runtime.keep("/v1/models", br#"{"data":[{"id":"qwen"}]}"#.to_vec());
        assert_eq!(ask(&runtime, "/v1/models").1, r#"{"data":[{"id":"qwen"}]}"#);
        // No synthesized answer and nothing remembered: still asleep.
        let llama = sleeping("llamacpp", None);
        assert!(ask(&llama, "/v1/models").0.contains("503"));
        llama.keep("/v1/models", b"{\"data\":[]}".to_vec());
        assert!(ask(&llama, "/v1/models").0.contains("200"));
    }

    #[test]
    fn remembered_answers_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("bp-cache-{}", std::process::id()));
        let path = dir.join("remembered-llamacpp.json");
        let first = sleeping("llamacpp", Some(path.clone()));
        first.keep("/v1/models", br#"{"data":[{"id":"qwen"}]}"#.to_vec());
        let second = sleeping("llamacpp", Some(path.clone()));
        second.state().remembered = load_cache(&path);
        assert_eq!(ask(&second, "/v1/models").1, r#"{"data":[{"id":"qwen"}]}"#);
        assert!(load_cache(&dir.join("missing.json")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fills_the_lists_once_the_runtime_is_ready() {
        let mut runtime = sleeping("llamacpp", None);
        let port = fake_upstream(r#"{"data":[{"id":"qwen"}]}"#);
        let inner = Arc::get_mut(&mut runtime).unwrap();
        inner.config.upstream = port;
        inner.config.probe = String::new();
        runtime.prime();
        let deadline = Instant::now() + Duration::from_secs(5);
        while runtime.state().remembered.len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let state = runtime.state();
        assert_eq!(state.remembered["/v1/models"], br#"{"data":[{"id":"qwen"}]}"#);
        assert!(state.remembered.contains_key("/models") && state.primed);
    }

    /// POST `path` through `runtime.handle`; returns status line and body.
    fn post(runtime: &Arc<Runtime>, path: &str) -> (String, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        write!(client, "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        let (server, _) = listener.accept().unwrap();
        runtime.handle(server);
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_string(), body.to_string())
    }

    #[test]
    fn refresh_reads_the_real_lists_from_a_runtime_that_is_up() {
        let mut runtime = sleeping("llamacpp", None);
        let port = fake_upstream(r#"{"data":[{"id":"real"}]}"#);
        let inner = Arc::get_mut(&mut runtime).unwrap();
        inner.config.upstream = port;
        inner.config.probe = String::new();
        runtime.keep("/v1/models", br#"{"data":[{"id":"stale"}]}"#.to_vec());
        let (status, body) = post(&runtime, "/battlestation/refresh");
        assert!(status.contains("200"), "{status}");
        assert_eq!(body, r#"{"refreshed":3,"slept":false}"#);
        assert_eq!(runtime.state().remembered["/v1/models"], br#"{"data":[{"id":"real"}]}"#);
        assert_eq!(runtime.state().inflight, 0);
    }

    #[test]
    fn refresh_wakes_a_sleeping_runtime_and_reports_when_it_cannot() {
        let mut runtime = sleeping("llamacpp", None);
        let marker = std::env::temp_dir().join(format!("bp-refresh-{}", std::process::id()));
        let inner = Arc::get_mut(&mut runtime).unwrap();
        inner.config.probe = String::new();
        inner.config.lifecycle.mode = "daemon".into();
        inner.config.lifecycle.start = vec![vec!["touch".into(), marker.display().to_string()]];
        inner.config.lifecycle.start_timeout = Duration::from_millis(300);
        let (status, body) = post(&runtime, "/battlestation/refresh");
        assert!(marker.exists(), "start command did not run");
        assert!(status.contains("503") && body.contains("did not become ready"), "{status} {body}");
        assert_eq!(runtime.state().inflight, 0);
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn refresh_puts_a_woken_runtime_back_to_sleep_unless_another_call_uses_it() {
        let mut runtime = sleeping("llamacpp", None);
        let marker = std::env::temp_dir().join(format!("bp-slept-{}", std::process::id()));
        let inner = Arc::get_mut(&mut runtime).unwrap();
        inner.config.upstream = fake_upstream("{}");
        inner.config.idle_action = "stop".into();
        inner.config.lifecycle.mode = "daemon".into();
        inner.config.lifecycle.stop = vec![vec!["touch".into(), marker.display().to_string()]];
        runtime.begin();
        runtime.begin();
        assert!(!runtime.sleep_after_refresh() && !marker.exists(), "another call is using it");
        runtime.end();
        assert!(runtime.sleep_after_refresh() && marker.exists());
        assert!(runtime.state().idled);
        runtime.end();
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn seppia_lists_its_presets_and_picks_one_per_call() {
        let dir = std::env::temp_dir().join(format!("bp-presets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("seppia.ini");
        std::fs::write(&ini, "[qwen4]\nmodel = /m/q.gguf\ndrafter = mtp\n[inkling]\nmodel = /m/i.gguf\n").unwrap();
        let mut runtime = sleeping("seppia", None);
        Arc::get_mut(&mut runtime).unwrap().config.presets = Some(ini.clone());
        assert_eq!(runtime.config.args, ["--port", "8003"]);
        // listed while asleep, without waking it
        let (status, body) = ask(&runtime, "/v1/models");
        assert!(status.contains("200"), "{status}");
        let list: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((list["data"][0]["id"].as_str(), list["data"][1]["id"].as_str()), (Some("qwen4"), Some("inkling")));
        assert_eq!(runtime.state().inflight, 0);
        // the call's model, else the default (first)
        let (name, args) = runtime.preset_for(br#"{"model":"Inkling","messages":[]}"#).unwrap().unwrap();
        assert_eq!((name.as_str(), args), ("inkling", vec!["/m/i.gguf".into(), "--model-id".into(), "inkling".to_string()]));
        // no model, or an unknown one: nothing loads, the client gets the list
        let unknown = runtime.preset_for(br#"{"model":"gpt-4"}"#).unwrap_err();
        assert_eq!(unknown, "model 'gpt-4' not found; available: qwen4, inkling");
        assert!(runtime.preset_for(b"{}").unwrap_err().starts_with("no model given"));
        let (status, body) = post(&runtime, "/v1/chat/completions");
        assert!(status.contains("400") && body.contains("no model given"), "{status} {body}");
        assert!(runtime.state().child.is_none() && runtime.state().inflight == 0);
        // with default = a call without a model uses it
        std::fs::write(&ini, "default = inkling\n[qwen4]\nmodel = /m/q.gguf\n[inkling]\nmodel = /m/i.gguf\n").unwrap();
        assert_eq!(runtime.preset_for(b"{}").unwrap().unwrap().0, "inkling");
        assert_eq!(runtime.state().loaded, None);
        // Refresh does not load a model just to list the presets
        let (status, body) = post(&runtime, "/battlestation/refresh");
        assert!(status.contains("200") && body == r#"{"refreshed":0,"slept":false}"#, "{status} {body}");
        assert!(!runtime.up() && runtime.state().child.is_none() && runtime.state().inflight == 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Studio that keeps each request and answers every one with `status` and `body`.
    fn recording_studio(status: &'static str, body: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                log.lock().unwrap().push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (port, seen)
    }

    #[test]
    fn unsloth_auto_switch_is_asked_once_with_the_key_and_never_blocks() {
        let key = "sk-unsloth-test-key";
        // 2xx with enabled:true: asked once per Studio run, the second call does not ask again
        let (port, seen) = recording_studio("200 OK", r#"{"enabled":true}"#);
        let mut runtime = sleeping("unsloth", None);
        Arc::get_mut(&mut runtime).unwrap().config.upstream = port;
        runtime.enable_auto_switch(Some(key.into()));
        runtime.enable_auto_switch(Some(key.into()));
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with("PUT /api/settings/openai-auto-switch "), "{}", requests[0]);
            assert!(requests[0].contains(&format!("Authorization: Bearer {key}")));
            assert!(requests[0].ends_with(r#"{"enabled":true}"#));
        }
        assert!(matches!(runtime.state().switch, Some((_, true))));
        // Studio stopped: the next start asks again
        runtime.state().switch = None;
        runtime.enable_auto_switch(Some(key.into()));
        assert_eq!(seen.lock().unwrap().len(), 2);
        // no key: Studio is not asked, and the call goes on
        let (port, seen) = recording_studio("200 OK", r#"{"enabled":true}"#);
        let mut runtime = sleeping("unsloth", None);
        Arc::get_mut(&mut runtime).unwrap().config.upstream = port;
        runtime.enable_auto_switch(None);
        assert!(seen.lock().unwrap().is_empty());
        assert!(matches!(runtime.state().switch, Some((_, false))));
        // a refusal: logged, no panic, not retried within the 30 s
        let (port, seen) = recording_studio("403 Forbidden", r#"{"detail":"owner only"}"#);
        let mut runtime = sleeping("unsloth", None);
        Arc::get_mut(&mut runtime).unwrap().config.upstream = port;
        runtime.enable_auto_switch(Some(key.into()));
        runtime.enable_auto_switch(Some(key.into()));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(matches!(runtime.state().switch, Some((_, false))));
    }

    #[test]
    fn quiet_routes_still_do_not_wake_a_sleeping_runtime() {
        let runtime = sleeping("llamacpp", None);
        runtime.keep("/v1/models", b"{\"data\":[]}".to_vec());
        assert!(ask(&runtime, "/v1/models").0.contains("200"));
        assert!(!runtime.up() && runtime.state().inflight == 0);
    }
}
