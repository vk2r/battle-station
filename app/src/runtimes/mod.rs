//! Model details from the runtimes' local HTTP APIs, queried only while a runtime runs.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::http;
use crate::procs::{Proc, argv};

/// Seconds between reads of a child llama-server's /slots: its reply carries the whole prompt.
const CHILD_INTERVAL: f64 = 5.0;

type Model = Map<String, Value>;
/// Prometheus samples by metric name: (labels, value).
type Metrics = HashMap<String, Vec<(HashMap<String, String>, f64)>>;
/// Runtime id, commands on PATH, systemd units, data folders.
type InstallHint = (&'static str, &'static [&'static str], &'static [&'static str], &'static [&'static str]);

fn num(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn rows<'a>(data: &'a Option<Value>, key: &str) -> &'a [Value] {
    data.as_ref().and_then(|data| data.get(key)).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn base_model(name: String, state: &str, context: Value) -> Model {
    let mut model = Model::new();
    model.insert("name".into(), name.into());
    model.insert("state".into(), state.into());
    model.insert("context".into(), context);
    model
}

/// Unix seconds of an RFC 3339 time such as "2026-11-27T01:46:00.5-03:00".
fn rfc3339_seconds(stamp: &str) -> Option<f64> {
    let (date, rest) = stamp.split_once('T')?;
    let mut parts = date.split('-');
    let (year, month, day): (i64, i64, i64) =
        (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    let split = rest.find(['Z', '+', '-']).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(split);
    let mut fields = clock.split(':');
    let hours: f64 = fields.next()?.parse().ok()?;
    let minutes: f64 = fields.next()?.parse().ok()?;
    let seconds: f64 = fields.next()?.parse().ok()?;
    let offset = match zone.as_bytes().first() {
        Some(b'+' | b'-') => {
            let (sign, zone) = (if zone.starts_with('-') { -1.0 } else { 1.0 }, &zone[1..]);
            let (zone_hours, zone_minutes) = zone.split_once(':')?;
            sign * (zone_hours.parse::<f64>().ok()? * 3600.0 + zone_minutes.parse::<f64>().ok()? * 60.0)
        }
        _ => 0.0,
    };
    // days since 1970-01-01 (proleptic Gregorian, Howard Hinnant's algorithm)
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days as f64 * 86_400.0 + hours * 3600.0 + minutes * 60.0 + seconds - offset)
}

// --- Generation speed ------------------------------------------------------------

/// A reply seen while it ran, to finish its numbers once the slot goes idle.
///
/// llama-server clears `n_decoded` when a slot finishes but leaves `n_prompt_tokens`
/// at prompt + reply, so the final output is that minus the prompt alone.
struct Spell {
    tasks: Vec<String>,
    /// Prompt tokens of the reply (`n_prompt_tokens - n_decoded` while it ran).
    base: f64,
    /// A speed was already taken from two live looks.
    rated: bool,
    /// Most output seen while it ran (0 while it was only reading the prompt).
    peak: f64,
}

/// Generation-speed bookkeeping per runtime and model, kept while the engine runs.
#[derive(Default)]
struct Speed {
    rates: VecDeque<f64>,
    tokens: f64,
    seconds: f64,
    counters: Option<(f64, f64)>,
    live: Option<(Vec<String>, f64, f64, Option<f64>)>,
    now: Option<f64>,
    server_avg: Option<f64>,
    /// `rates.back()` belongs to the reply still shown (cleared when another one went unseen).
    fresh: bool,
}

impl Speed {
    fn add(&mut self, tokens: f64, seconds: f64) {
        if tokens > 0.0 && seconds > 0.0 {
            self.fresh = true;
            self.rates.push_back(tokens / seconds);
            if self.rates.len() > 500 {
                self.rates.pop_front();
            }
            self.tokens += tokens;
            self.seconds += seconds;
        }
    }

    fn reset(&mut self) {
        self.rates.clear();
        self.tokens = 0.0;
        self.seconds = 0.0;
    }

    /// now / min / avg / max tokens per second; avg is weighted by tokens.
    ///
    /// The average prefers the runtime's own totals since the model was loaded, so
    /// it is there right after the monitor starts; min and max need finished replies.
    fn report(&self) -> Value {
        let avg = self.server_avg.or((self.seconds > 0.0).then(|| self.tokens / self.seconds));
        if self.rates.is_empty() && self.now.is_none() && avg.is_none() {
            return Value::Null;
        }
        let min = self.rates.iter().copied().reduce(f64::min);
        let max = self.rates.iter().copied().reduce(f64::max);
        json!({"now": self.now, "last": self.rates.back().filter(|_| self.fresh), "count": self.rates.len(), "avg": avg, "min": min, "max": max})
    }
}

/// Prometheus samples from a metrics endpoint as {name: [(labels, value)]}.
fn prometheus(port: u16, path: &str, prefix: &str) -> Metrics {
    prometheus_with(port, path, prefix, None)
}

/// Like `prometheus`, sending `Authorization: Bearer <token>` when a token is given.
fn prometheus_with(port: u16, path: &str, prefix: &str, bearer: Option<&str>) -> Metrics {
    static LABEL: OnceLock<Regex> = OnceLock::new();
    static SAMPLE: OnceLock<Regex> = OnceLock::new();
    let label = LABEL.get_or_init(|| Regex::new(r#"(\w+)="([^"]*)""#).unwrap());
    let sample = SAMPLE.get_or_init(|| Regex::new(r"^([A-Za-z0-9_:]+)(\{[^}]*\})?\s+(\S+)").unwrap());
    let mut samples: Metrics = HashMap::new();
    let Some(body) = http::get_with(port, path, bearer) else { return samples };
    for line in String::from_utf8_lossy(&body).lines() {
        if !line.starts_with(prefix) {
            continue; // comments and other exporters' metrics
        }
        let Some(caps) = sample.captures(line) else { continue };
        let Ok(value) = caps[3].parse::<f64>() else { continue };
        let labels = caps.get(2).map_or_else(HashMap::new, |labels| {
            label.captures_iter(labels.as_str()).map(|pair| (pair[1].to_string(), pair[2].to_string())).collect()
        });
        samples.entry(caps[1].to_string()).or_default().push((labels, value));
    }
    samples
}

fn total(metrics: &Metrics, name: &str) -> f64 {
    metrics.get(name).map_or(0.0, |samples| samples.iter().map(|(_, value)| value).sum())
}

/// stdout + stderr of `command`, killed after `timeout`.
pub(crate) fn run_output(command: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        })
    };
    let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    Some(stderr.join().unwrap_or_default() + &stdout.join().unwrap_or_default())
}

/// Run a command to completion within `timeout` (killed after it), without its output.
pub(crate) fn run_status(command: &mut Command, timeout: Duration) -> bool {
    let Ok(mut child) = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

// --- State kept across snapshots -------------------------------------------------

pub struct Runtimes {
    pub ports: BTreeMap<&'static str, u16>,
    start: Instant,
    speed: HashMap<String, Speed>,
    last_output: HashMap<String, Model>,
    /// vLLM busy spells: tokens and max_tokens totals when it began.
    spells: HashMap<String, (f64, f64)>,
    context_memory: HashMap<Vec<String>, Option<u64>>,
    /// Last /slots summary of each Ollama / LM Studio child, with the time it was read.
    children: HashMap<String, (f64, Model)>,
    /// Reply in progress per slot key (see `Spell`).
    spell: HashMap<String, Spell>,
    /// Task ids of the last reply seen live, per slot key.
    answered: HashMap<String, Vec<String>>,
    /// Blob paths of a model's Modelfile from Ollama's /api/show, by (name, digest).
    shown: HashMap<(String, String), Vec<String>>,
    /// Last `lms ps --json` rows and when they were read.
    lms: Option<(f64, Vec<Value>)>,
    /// The Unsloth Studio API key found last, with when it was looked for (`unsloth_key`).
    unsloth_key: Option<(f64, Option<String>)>,
    installed_tick: u64,
    installed: HashMap<&'static str, bool>,
}

impl Runtimes {
    pub fn new() -> Self {
        let ports = BTreeMap::from([
            ("llamacpp", 8080),
            ("ollama", 11434),
            ("lmstudio", 1234),
            ("vllm", 8000),
            ("seppia", 8003),
            ("unsloth", 8888),
            ("basalt", 8080),
            ("strata", 8080),
        ]);
        Runtimes {
            ports,
            start: Instant::now(),
            speed: HashMap::new(),
            last_output: HashMap::new(),
            spells: HashMap::new(),
            context_memory: HashMap::new(),
            children: HashMap::new(),
            spell: HashMap::new(),
            answered: HashMap::new(),
            shown: HashMap::new(),
            lms: None,
            unsloth_key: None,
            installed_tick: 0,
            installed: HashMap::new(),
        }
    }

    fn mono(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    pub fn models(&mut self, runtime: &str, processes: &[Proc]) -> Vec<Value> {
        if processes.is_empty() {
            self.forget(runtime, &[]);
        }
        let models = match runtime {
            _ if processes.is_empty() => Vec::new(),
            "llamacpp" => self.llamacpp_models(processes),
            "ollama" => self.ollama_models(processes),
            "vllm" => self.vllm_models(),
            "seppia" => self.seppia_models(),
            "unsloth" => self.unsloth_models(processes),
            "basalt" => self.serve_models("basalt"),
            "strata" => self.serve_models("strata"),
            _ => self.lmstudio_models(processes),
        };
        models.into_iter().map(Value::Object).collect()
    }

    /// Context, output and speed from the slots of one llama-server (see `llamacpp_slots`).
    ///
    /// `by_delta`: the server has no /metrics counters (Ollama, LM Studio children), so
    /// the tokens decoded between two looks also feed the average and the last speed.
    fn slots_model(
        &mut self,
        key: &str,
        slots: &[Map<String, Value>],
        args: &[String],
        now: f64,
        by_delta: bool,
    ) -> Model {
        if slots.is_empty() {
            return Model::new();
        }
        let used: f64 = slots.iter().map(|slot| num(slot.get("n_prompt_tokens")).trunc()).sum();
        let largest = slots.iter().map(|slot| num(slot.get("n_ctx")).trunc()).fold(0.0, f64::max);
        let split: f64 = slots.iter().map(|slot| num(slot.get("n_ctx")).trunc()).sum();
        let (configured, unified) = context_args(args);
        // Shared pool: each slot sees more than an equal share of it.
        let shared = match (configured, unified) {
            (Some(pool), _) => largest * slots.len() as f64 > pool + 0.5,
            (None, Some(flag)) => flag,
            (None, None) => slots.len() > 1, // llama.cpp unifies when it picks the slot count
        };
        let size = configured.unwrap_or(if shared { largest } else { split });
        let (mut output_used, mut output_limit, mut generating, mut open_ended) = (0.0, 0.0, false, false);
        let mut tasks = Vec::new();
        for slot in slots.iter().filter(|slot| slot.get("is_processing").and_then(Value::as_bool).unwrap_or(false)) {
            tasks.push(text(slot.get("id_task")));
            let decoded: f64 = slot
                .get("next_token")
                .and_then(Value::as_array)
                .map_or(0.0, |tokens| tokens.iter().map(|token| num(token.get("n_decoded")).trunc()).sum());
            let mut limit = slot.get("params").map_or(0.0, |params| num(params.get("n_predict")).trunc());
            if limit <= 0.0 {
                // unlimited: the reply can grow until the context is full
                if shared {
                    limit = decoded; // the pool's free room is added once, below
                    open_ended = true;
                } else {
                    let left = num(slot.get("n_ctx")).trunc() - num(slot.get("n_prompt_tokens")).trunc() + decoded;
                    limit = decoded.max(left);
                }
            }
            output_used += decoded;
            output_limit += limit;
            generating = true;
        }
        if open_ended {
            output_limit += (size - used).max(0.0);
        }
        tasks.sort();

        let state = self.speed.entry(key.to_string()).or_default();
        let live = state.live.take();
        state.now = None;
        if generating {
            let mut rated = false;
            if let Some((_, live_used, live_time, live_now)) = live.filter(|live| live.0 == tasks) {
                let seconds = (now - live_time).max(0.001);
                state.now = if output_used > live_used {
                    if by_delta {
                        state.add(output_used - live_used, seconds);
                    }
                    rated = true;
                    Some((output_used - live_used) / seconds)
                } else {
                    live_now // no new token since the last look: keep the last value
                };
            }
            state.live = Some((tasks.clone(), output_used, now, state.now));
            let running = |slot: &&Map<String, Value>| slot.get("is_processing").and_then(Value::as_bool) == Some(true);
            let prompt: f64 = slots.iter().filter(running).map(|slot| num(slot.get("n_prompt_tokens")).trunc()).sum();
            match self.spell.get_mut(key).filter(|spell| spell.tasks == tasks) {
                Some(spell) => {
                    spell.rated |= rated;
                    spell.peak = spell.peak.max(output_used);
                }
                None => {
                    self.answered.insert(key.to_string(), tasks.clone());
                    let base = prompt - output_used;
                    let spell = Spell { tasks, base, rated, peak: output_used };
                    self.spell.insert(key.to_string(), spell);
                }
            }
        } else {
            let seen: Vec<String> =
                slots.iter().map(|slot| text(slot.get("id_task"))).filter(|id| !id.is_empty() && id != "-1").collect();
            // A slot that shows none of the last seen reply's tasks went on to another reply nobody watched.
            let mut stale = !seen.is_empty()
                && self.answered.get(key).is_some_and(|answered| !seen.iter().any(|id| answered.contains(id)));
            if let Some(spell) = self.spell.remove(key) {
                // The reply ended since the last look: its slots now hold prompt + reply.
                let held: f64 = slots
                    .iter()
                    .filter(|slot| spell.tasks.contains(&text(slot.get("id_task"))))
                    .map(|slot| num(slot.get("n_prompt_tokens")).trunc())
                    .sum();
                let total = held - spell.base;
                if held > 0.0 && total > spell.peak {
                    stale = false;
                    if by_delta && !spell.rated {
                        // The end falls somewhere between two looks, so no speed can be told: none, not a wrong one.
                        state.fresh = false;
                    }
                    let mut last = match spell.peak > 0.0 {
                        true => self.last_output.get(key).cloned().unwrap_or_default(),
                        false => Model::new(),
                    };
                    last.insert("output_used".into(), json!(total as i64));
                    let limit = num(last.get("output_limit"));
                    last.insert("output_limit".into(), json!(limit.max(total) as i64));
                    self.last_output.insert(key.to_string(), last);
                }
            }
            if stale {
                self.last_output.remove(key);
                state.fresh = false;
            }
        }

        let mut output = Model::new();
        output.insert("output_used".into(), json!(output_used as i64));
        output.insert("output_limit".into(), json!(output_limit as i64));
        output.insert("generating".into(), json!(generating));
        if generating && output_used > 0.0 {
            self.last_output.insert(key.to_string(), output.clone());
        } else if let Some(last) = self.last_output.get(key) {
            // between the prompt and the first token the previous reply stays
            output = last.clone();
            output.insert("generating".into(), json!(generating));
        }
        let mut result = Model::new();
        result.insert("context_used".into(), json!(used as i64));
        result.insert("context".into(), if size > 0.0 { json!(size as i64) } else { Value::Null });
        result.extend(output);
        result
    }

    /// Slots summary of a child llama-server, read at most every `CHILD_INTERVAL` seconds.
    ///
    /// Ollama and LM Studio run each model in a llama-server of its own on a local
    /// port. Between reads (and when the child does not answer) the last summary is
    /// reused, so a slow or silent child never costs more than one try per interval.
    fn child_slots(&mut self, runtime: &str, child: &Child, now: f64) -> Model {
        let key = format!("{runtime}/{}", child.port);
        // A reply in progress is read every cycle (short ones would be missed); an idle child every interval.
        let busy = |cached: &Model| cached.get("generating") == Some(&json!(true));
        if let Some((_, cached)) =
            self.children.get(&key).filter(|(read, cached)| now - read < CHILD_INTERVAL && !busy(cached))
        {
            return cached.clone();
        }
        let slots = fetch_slots(child.port, "/slots", child.api_key.as_deref());
        let mut result = self.slots_model(&key, &slots, &child.args, now, true);
        if !result.is_empty() {
            result.insert("speed".into(), self.speed[&key].report());
        }
        self.children.insert(key, (now, result.clone()));
        result
    }

    /// Drop what is kept for `runtime`'s children that are gone (`live` are the ones still running).
    fn forget(&mut self, runtime: &str, live: &[String]) {
        let prefix = format!("{runtime}/");
        let keep = |key: &String| !key.starts_with(&prefix) || live.contains(key);
        self.children.retain(|key, _| keep(key));
        self.speed.retain(|key, _| keep(key));
        self.last_output.retain(|key, _| keep(key));
        self.spell.retain(|key, _| keep(key));
        self.answered.retain(|key, _| keep(key));
    }

    /// Which runtimes exist on this machine, refreshed every `every` snapshots (about a minute).
    ///
    /// Lets the panel say "not installed" instead of "stopped". A runtime counts as
    /// installed when its command is on PATH, a systemd unit for it exists, or its
    /// data folder exists.
    pub fn installed(&mut self, every: u64) -> &HashMap<&'static str, bool> {
        self.installed_tick += 1;
        if self.installed_tick % every == 1 {
            self.installed = Self::scan();
        }
        &self.installed
    }

    /// The installed check itself, on demand: with BatteryProxy on it runs once and on Refresh only.
    pub fn scan() -> HashMap<&'static str, bool> {
        const UNIT_DIRS: [&str; 5] = [
            "~/.config/systemd/user",
            "/etc/systemd/user",
            "/usr/lib/systemd/user",
            "/etc/systemd/system",
            "/usr/lib/systemd/system",
        ];
        const HINTS: [InstallHint; 8] = [
            ("llamacpp", &["llama-server"], &["llama-server.service"], &[]),
            ("ollama", &["ollama"], &["ollama.service"], &[]),
            ("lmstudio", &["lms", "lm-studio"], &[], &["~/.lmstudio"]),
            ("vllm", &["vllm"], &["vllm.service"], &[]),
            ("seppia", &["seppia"], &["seppia.service"], &[]),
            ("unsloth", &["unsloth"], &["unsloth-studio.service"], &["~/.unsloth/studio"]),
            ("basalt", &["basalt"], &["basalt-inference.service", "basalt.service"], &["~/.config/basalt"]),
            // `strata` is NOT looked up on PATH: /usr/bin/strata is an unrelated GTK file
            // manager, and ~/.config/strata or ~/.local/state/strata may be its folders too.
            // The Strata Terminal installs its CLI at ~/.local/bin/strata and its files under
            // ~/.local/share/strata, with live runtime records in ~/.local/state/strata/runtime.
            (
                "strata",
                &[],
                &["strata.service"],
                &["~/.local/share/strata", "~/.local/bin/strata", "~/.local/state/strata/runtime"],
            ),
        ];
        let home = std::env::var("HOME").unwrap_or_default();
        let expand = |path: &str| path.replacen('~', &home, 1);
        let path_var = std::env::var("PATH").unwrap_or_default();
        let which = |command: &str| path_var.split(':').any(|dir| Path::new(dir).join(command).is_file());
        let mut found = HashMap::new();
        for (runtime, commands, units, paths) in HINTS {
            let hit = commands.iter().any(|command| which(command))
                || units
                    .iter()
                    .any(|unit| UNIT_DIRS.iter().any(|dir| Path::new(&expand(&format!("{dir}/{unit}"))).exists()))
                || paths.iter().any(|path| Path::new(&expand(path)).exists());
            found.insert(runtime, hit);
        }
        // A user service BatteryProxy took over is a runtime that exists, wherever its binary is.
        for id in crate::units::load(&crate::units::state_path()).into_keys() {
            if let Some(runtime) = HINTS.iter().find(|hint| hint.0 == id) {
                found.insert(runtime.0, true);
            }
        }
        found
    }
}

/// A llama-server run by Ollama or LM Studio for one model, as its own command line says.
#[derive(Clone, Debug, PartialEq)]
struct Child {
    port: u16,
    api_key: Option<String>,
    /// Path of the model file (`-m`).
    model: String,
    args: Vec<String>,
}

/// The child described by a llama-server command line, if it serves HTTP on a port.
///
/// Port and API key come from /proc of a trusted process, never from an API reply;
/// the key only travels in the Authorization header to 127.0.0.1.
fn child_from_argv(args: &[String]) -> Option<Child> {
    let value = |names: &[&str]| {
        args.iter().enumerate().find_map(|(index, arg)| {
            names.iter().find_map(|name| {
                if arg == name {
                    args.get(index + 1).cloned()
                } else {
                    arg.strip_prefix(&format!("{name}=")).map(String::from)
                }
            })
        })
    };
    let port: u16 = value(&["--port"])?.parse().ok().filter(|port| *port > 0)?;
    Some(Child {
        port,
        api_key: value(&["--api-key"]).filter(|key| !key.is_empty()),
        model: value(&["-m", "--model"]).unwrap_or_default(),
        args: args.to_vec(),
    })
}

fn children(processes: &[Proc]) -> Vec<Child> {
    let own = processes.iter().filter(|process| process.comm == "llama-server");
    own.filter_map(|process| child_from_argv(&argv(&process.pid))).collect()
}

/// The child that runs a model: its `-m` path holds one of `needles` (not already `taken`).
/// With no needle matching, `alone` (one model, one child) settles it.
fn pick_child<'a>(kids: &'a [Child], taken: &mut Vec<u16>, needles: &[String], alone: bool) -> Option<&'a Child> {
    let free = |kid: &&Child| !taken.contains(&kid.port);
    let found = kids
        .iter()
        .filter(free)
        .find(|kid| needles.iter().any(|needle| !needle.is_empty() && kid.model.contains(needle.as_str())))
        .or_else(|| kids.iter().find(free).filter(|_| alone && kids.len() == 1));
    if let Some(kid) = found {
        taken.push(kid.port);
    }
    found
}

fn fetch_slots(port: u16, path: &str, bearer: Option<&str>) -> Vec<Map<String, Value>> {
    match http::json_with(port, path, bearer) {
        Some(Value::Array(slots)) => slots.into_iter().filter_map(|slot| slot.as_object().cloned()).collect(),
        _ => Vec::new(),
    }
}

/// Context pool size (`-c` / `--ctx-size`, 0 = the model's own) and the KV-cache
/// unification switch, from a llama-server command line.
fn context_args(args: &[String]) -> (Option<f64>, Option<bool>) {
    let mut size = None;
    let mut unified = None;
    for (index, arg) in args.iter().enumerate() {
        let value = match arg.as_str() {
            "-c" | "--ctx-size" => args.get(index + 1).map(String::as_str),
            _ => arg.strip_prefix("--ctx-size="),
        };
        if let Some(parsed) = value.and_then(|value| value.parse::<f64>().ok()).filter(|value| *value > 0.0) {
            size = Some(parsed);
        }
        match arg.as_str() {
            "-kvu" | "--kv-unified" => unified = Some(true),
            "-no-kvu" | "--no-kv-unified" => unified = Some(false),
            _ => {}
        }
    }
    (size, unified)
}

mod llama;
mod lmstudio;
mod ollama;
mod seppia;
mod serve;
mod unsloth;
mod vllm;

pub use serve::{basalt_port, strata_port};
pub use seppia::seppia_port;
pub use unsloth::{enable_auto_switch, studio_key, unsloth_port};
pub use vllm::vllm_port;

#[cfg(test)]
mod support {
    use super::*;

    pub(super) fn argv(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    pub(super) fn slot(task: u64, prompt: u64, decoded: u64) -> Map<String, Value> {
        json!({"id": 0, "n_ctx": 8192, "is_processing": true, "id_task": task, "n_prompt_tokens": prompt,
               "params": {"n_predict": 512}, "next_token": [{"n_decoded": decoded}]})
        .as_object()
        .unwrap()
        .clone()
    }

    /// A local server answering GET /slots (or 404), counting the requests and keeping the last one's text.
    pub(super) fn fake_child(body: &'static str) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                log.lock().unwrap().push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let reply =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }
}

#[cfg(test)]
mod tests {
    use super::support::{argv, fake_child, slot};
    use super::*;

    #[test]
    fn rfc3339() {
        assert_eq!(rfc3339_seconds("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(rfc3339_seconds("2026-11-27T01:46:00-03:00"), Some(1_795_754_760.0));
        assert_eq!(rfc3339_seconds("2026-11-27T04:46:00.5+00:00"), Some(1_795_754_760.5));
        assert_eq!(rfc3339_seconds("nonsense"), None);
    }

    #[test]
    fn child_port_from_cmdline() {
        // Ollama: llama-server on an ephemeral port, model blob by digest
        let ollama = child_from_argv(&argv(
            "/usr/bin/llama-server --host 127.0.0.1 --port 41233 -c 8192 -np 2 -m /home/u/.ollama/models/blobs/sha256-abc123",
        ))
        .unwrap();
        assert_eq!((ollama.port, ollama.api_key.clone()), (41233, None));
        assert_eq!(ollama.model, "/home/u/.ollama/models/blobs/sha256-abc123");
        // LM Studio: --port=, --api-key
        let studio = child_from_argv(&argv(
            "llama-server --host 127.0.0.1 --port=50011 --api-key s3cret --model /m/org/repo/q.gguf --parallel 2 --kv-unified",
        ))
        .unwrap();
        assert_eq!((studio.port, studio.api_key.as_deref()), (50011, Some("s3cret")));
        assert_eq!(studio.model, "/m/org/repo/q.gguf");
        // no port, bad port: nothing to ask
        assert!(child_from_argv(&argv("llama-server -m /m/a.gguf")).is_none());
        assert!(child_from_argv(&argv("llama-server --port 99999 -m /m/a.gguf")).is_none());
        assert!(child_from_argv(&argv("llama-server --port")).is_none());
    }

    #[test]
    fn slots_fill_context_output_and_speed() {
        let mut runtimes = Runtimes::new();
        let args = argv("llama-server --port 1 -c 8192");
        let first = runtimes.slots_model("ollama/1", &[slot(7, 1000, 10)], &args, 0.0, true);
        assert_eq!((first["context_used"].as_i64(), first["context"].as_i64()), (Some(1000), Some(8192)));
        assert_eq!((first["output_used"].as_i64(), first["output_limit"].as_i64()), (Some(10), Some(512)));
        assert_eq!(first["generating"], json!(true));
        // 5 s later, 150 more tokens: 30 t/s
        let second = runtimes.slots_model("ollama/1", &[slot(7, 1150, 160)], &args, 5.0, true);
        let report = runtimes.speed["ollama/1"].report();
        assert_eq!(report["now"].as_f64(), Some(30.0));
        assert_eq!(report["avg"].as_f64(), Some(30.0));
        assert_eq!(second["output_used"].as_i64(), Some(160));
        // finished: the last reply stays, no longer generating, last speed kept
        let idle = json!({"id": 0, "n_ctx": 8192, "is_processing": false, "n_prompt_tokens": 1200})
            .as_object()
            .unwrap()
            .clone();
        let done = runtimes.slots_model("ollama/1", &[idle], &args, 10.0, true);
        assert_eq!((done["generating"].clone(), done["output_used"].as_i64()), (json!(false), Some(160)));
        assert_eq!(runtimes.speed["ollama/1"].report()["last"].as_f64(), Some(30.0));
        assert!(runtimes.speed["ollama/1"].now.is_none());
        // no slots: nothing
        assert!(runtimes.slots_model("ollama/1", &[], &args, 11.0, true).is_empty());
    }

    fn idle(task: u64, prompt_and_reply: u64) -> Map<String, Value> {
        json!({"id": 0, "n_ctx": 8192, "is_processing": false, "id_task": task, "n_prompt_tokens": prompt_and_reply})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn finished_reply_gives_real_output_and_speed() {
        let mut runtimes = Runtimes::new();
        let args = argv("llama-server --port 1 -c 8192");
        // prompt 231 tokens; the slot shows prompt + decoded while it runs
        runtimes.slots_model("ollama/1", &[slot(9, 231 + 100, 100)], &args, 0.0, true);
        runtimes.slots_model("ollama/1", &[slot(9, 231 + 600, 600)], &args, 2.0, true);
        // the reply ended with 2263 tokens: n_decoded is back to 0, n_prompt_tokens = prompt + reply
        let done = runtimes.slots_model("ollama/1", &[idle(9, 231 + 2263)], &args, 4.0, true);
        assert_eq!((done["generating"].clone(), done["output_used"].as_i64()), (json!(false), Some(2263)));
        assert!(done["output_limit"].as_i64() >= Some(2263));
        // once only: a later idle look changes nothing
        let again = runtimes.slots_model("ollama/1", &[idle(9, 231 + 2263)], &args, 9.0, true);
        assert_eq!(again["output_used"].as_i64(), Some(2263));
    }

    #[test]
    fn reply_seen_live_once_has_output_but_no_speed() {
        let mut runtimes = Runtimes::new();
        let args = argv("llama-server --port 1 -c 8192");
        // an earlier reply left a speed behind
        runtimes.slots_model("ollama/1", &[slot(3, 50 + 100, 100)], &args, 0.0, true);
        runtimes.slots_model("ollama/1", &[slot(3, 50 + 300, 300)], &args, 2.0, true);
        runtimes.slots_model("ollama/1", &[idle(3, 50 + 500)], &args, 4.0, true);
        assert!(runtimes.speed["ollama/1"].report()["last"].is_number());
        // the next one is seen live once and ends before the next look: output known, no speed, nothing of the old one
        runtimes.slots_model("ollama/1", &[slot(4, 50 + 100, 100)], &args, 6.0, true);
        let done = runtimes.slots_model("ollama/1", &[idle(4, 50 + 1800)], &args, 8.0, true);
        assert_eq!(done["output_used"].as_i64(), Some(1800));
        assert!(runtimes.speed["ollama/1"].report()["last"].is_null());
        // a speed already taken from two live looks is kept, once
        runtimes.slots_model("ollama/2", &[slot(5, 50 + 100, 100)], &args, 0.0, true);
        runtimes.slots_model("ollama/2", &[slot(5, 50 + 300, 300)], &args, 2.0, true);
        runtimes.slots_model("ollama/2", &[idle(5, 50 + 500)], &args, 4.0, true);
        let report = runtimes.speed["ollama/2"].report();
        assert_eq!((report["count"].as_u64(), report["last"].as_f64()), (Some(1), Some(100.0)));
    }

    #[test]
    fn reply_nobody_watched_does_not_keep_the_old_numbers() {
        let mut runtimes = Runtimes::new();
        let args = argv("llama-server --port 1 -c 8192");
        runtimes.slots_model("lmstudio/1", &[slot(1, 100, 100)], &args, 0.0, true);
        runtimes.slots_model("lmstudio/1", &[slot(1, 1100, 1000)], &args, 2.0, true);
        let done = runtimes.slots_model("lmstudio/1", &[idle(1, 100 + 1000)], &args, 4.0, true);
        assert_eq!(done["output_used"].as_i64(), Some(1100));
        assert!(runtimes.speed["lmstudio/1"].report()["last"].is_number());
        // another reply came and went between two looks: context is new, the old reply is gone
        let other = runtimes.slots_model("lmstudio/1", &[idle(2, 826)], &args, 9.0, true);
        assert_eq!(other["context_used"].as_i64(), Some(826));
        assert_eq!((other["output_used"].as_i64(), other["output_limit"].as_i64()), (Some(0), Some(0)));
        assert!(runtimes.speed["lmstudio/1"].report()["last"].is_null());
        // a slot without a task id (or -1) proves nothing and clears nothing
        let mut runtimes = Runtimes::new();
        runtimes.slots_model("lmstudio/1", &[slot(1, 100, 100)], &args, 0.0, true);
        runtimes.slots_model("lmstudio/1", &[idle(1, 100 + 300)], &args, 2.0, true);
        let unnamed = json!({"id": 0, "n_ctx": 8192, "is_processing": false, "id_task": -1, "n_prompt_tokens": 400})
            .as_object()
            .unwrap()
            .clone();
        let none = runtimes.slots_model("lmstudio/1", &[unnamed], &args, 7.0, true);
        assert_eq!(none["output_used"].as_i64(), Some(400));
    }

    #[test]
    fn prompt_phase_keeps_previous_reply() {
        let mut runtimes = Runtimes::new();
        let args = argv("llama-server --port 1 -c 8192");
        runtimes.slots_model("ollama/1", &[slot(1, 100, 40)], &args, 0.0, true);
        // new reply, nothing decoded yet: not stored as the last reply, the old one stays shown
        let start = runtimes.slots_model("ollama/1", &[slot(2, 300, 0)], &args, 2.0, true);
        assert_eq!((start["generating"].clone(), start["output_used"].as_i64()), (json!(true), Some(40)));
        assert_eq!(runtimes.last_output["ollama/1"]["output_used"].as_i64(), Some(40));
    }

    #[test]
    fn busy_child_is_read_every_cycle() {
        let body = r#"[{"id":0,"n_ctx":4096,"is_processing":true,"id_task":3,"n_prompt_tokens":100,"params":{"n_predict":-1},"next_token":[{"n_decoded":20}]}]"#;
        let (port, seen) = fake_child(body);
        let child = child_from_argv(&argv(&format!("llama-server --port {port} -m /blobs/sha256-x -c 4096"))).unwrap();
        let mut runtimes = Runtimes::new();
        for at in [0.0, 2.0, 4.0] {
            assert_eq!(runtimes.child_slots("ollama", &child, at)["generating"], json!(true));
        }
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn child_slots_are_read_every_five_seconds() {
        let body = r#"[{"id":0,"n_ctx":4096,"is_processing":false,"id_task":3,"n_prompt_tokens":100}]"#;
        let (port, seen) = fake_child(body);
        let child =
            child_from_argv(&argv(&format!("llama-server --port {port} --api-key k3y -m /blobs/sha256-x -c 4096")))
                .unwrap();
        let mut runtimes = Runtimes::new();
        let first = runtimes.child_slots("ollama", &child, 100.0);
        assert_eq!(first["context_used"].as_i64(), Some(100));
        assert_eq!(first["generating"], json!(false));
        assert_eq!(seen.lock().unwrap().len(), 1);
        // the key goes in the header, on the slots path
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.starts_with("GET /slots "), "{request}");
        assert!(request.contains("Authorization: Bearer k3y"), "{request}");
        // inside the 5 s: served from memory, no request
        for at in [102.0, 104.9] {
            assert_eq!(runtimes.child_slots("ollama", &child, at)["context_used"].as_i64(), Some(100));
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
        // after 5 s: one more
        runtimes.child_slots("ollama", &child, 105.1);
        assert_eq!(seen.lock().unwrap().len(), 2);
        // a runtime that is gone loses its state
        runtimes.forget("ollama", &[]);
        assert!(runtimes.children.is_empty() && runtimes.speed.is_empty());
    }

    #[test]
    fn silent_child_falls_back_and_is_not_hammered() {
        // a port nobody listens on: no fields, one try per interval
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let child = child_from_argv(&argv(&format!("llama-server --port {port} -m /blobs/sha256-x"))).unwrap();
        let mut runtimes = Runtimes::new();
        assert!(runtimes.child_slots("lmstudio", &child, 0.0).is_empty());
        runtimes.children.get_mut(&format!("lmstudio/{port}")).unwrap().1.insert("sentinel".into(), json!(1));
        assert!(runtimes.child_slots("lmstudio", &child, 3.0).contains_key("sentinel"));
        assert!(!runtimes.child_slots("lmstudio", &child, 5.5).contains_key("sentinel"));
    }
}
