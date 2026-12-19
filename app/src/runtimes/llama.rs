//! Llama.cpp: the server's own API, router mode with several models, context memory.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::{
    Metrics, Model, Runtimes, base_model, context_args, fetch_slots, prometheus, rows, run_output, text, total,
};
use crate::http;
use crate::procs::{self, LLAMACPP_TOOLS, Proc, argv, clean, model_from_cmdline, trusted};

// --- Context memory (llama.cpp) --------------------------------------------------

// Flags that decide how much memory the context (KV cache, recurrent state) takes.
const CONTEXT_FLAGS: [(&str, &str); 16] = [
    ("-m", "-m"),
    ("--model", "-m"),
    ("-c", "-c"),
    ("--ctx-size", "-c"),
    ("-ctk", "-ctk"),
    ("--cache-type-k", "-ctk"),
    ("-ctv", "-ctv"),
    ("--cache-type-v", "-ctv"),
    ("-fa", "-fa"),
    ("--flash-attn", "-fa"),
    ("-np", "-np"),
    ("--parallel", "-np"),
    ("-ub", "-ub"),
    ("--ubatch-size", "-ub"),
    ("-b", "-b"),
    ("--batch-size", "-b"),
];
const CONTEXT_SWITCHES: [&str; 5] = ["-kvu", "--kv-unified", "-no-kvu", "--no-kv-unified", "--swa-full"];

impl Runtimes {
    /// Bytes llama.cpp allocates for the context of the llama-server `pid`.
    ///
    /// Binary and arguments come from /proc of that trusted process, never from
    /// the HTTP API: any local account can answer on the port, so its replies
    /// must not choose what runs here or which model file gets parsed.
    ///
    /// llama-fit-params (next to the llama-server binary) projects the memory
    /// breakdown without loading weights; `-dev none` keeps it off the GPU. It
    /// only runs if root or we own it and its directories (`safe_executable`). The
    /// KV cache is allocated in full at load, so this is what the context holds
    /// in VRAM. Cached per argument set: it runs once per model load.
    fn context_memory(&mut self, pid: &str) -> Option<u64> {
        static ROW: OnceLock<Regex> = OnceLock::new();
        let binary = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let args = argv(pid);
        if args.is_empty() || !trusted(pid) {
            return None;
        }
        let mut wanted = Vec::new();
        let mut index = 1;
        while index < args.len() {
            let flag = args[index].as_str();
            if let Some((_, short)) = CONTEXT_FLAGS.iter().find(|(long, _)| *long == flag)
                && index + 1 < args.len()
            {
                wanted.push(short.to_string());
                wanted.push(args[index + 1].clone());
                index += 2;
                continue;
            }
            if CONTEXT_SWITCHES.contains(&flag) {
                wanted.push(flag.to_string());
            }
            index += 1;
        }
        if !wanted.iter().any(|arg| arg == "-m") {
            return None;
        }
        let mut key = vec![binary.to_string_lossy().into_owned()];
        key.extend(wanted.iter().cloned());
        if let Some(cached) = self.context_memory.get(&key) {
            return *cached;
        }
        let helper = binary.parent().unwrap_or(Path::new("/")).join("llama-fit-params");
        let output = procs::safe_executable(&helper).and_then(|tool| {
            run_output(Command::new(tool).args(&wanted).args(["-dev", "none", "-lv", "4"]), Duration::from_secs(30))
        });
        // "|   - Host   |   7444 =  4935 +  1877 +  631   |": model + context + compute
        let row = ROW.get_or_init(|| Regex::new(r"\|\s+- .*?\|\s+\d+\s*=\s*\d+\s*\+\s*(\d+)\s*\+\s*\d+").unwrap());
        let total = output.and_then(|output| {
            let mib: Vec<u64> = row.captures_iter(&output).filter_map(|caps| caps[1].parse().ok()).collect();
            (!mib.is_empty()).then(|| mib.iter().sum::<u64>() << 20)
        });
        self.context_memory.insert(key, total);
        total
    }

    // --- llama.cpp ---

    /// Speed of finished replies from llama.cpp's /metrics counters.
    ///
    /// tokens_predicted_total / tokens_predicted_seconds_total grow when a reply
    /// ends and count decode time only (no prompt processing), so each increase is
    /// the generation speed of the replies that just finished. Needs --metrics.
    fn llamacpp_speed(&mut self, model: &str, key: &str) {
        let path =
            if model.is_empty() { "/metrics".to_string() } else { format!("/metrics?model={}", http::quote(model)) };
        let metrics = prometheus(self.ports["llamacpp"], &path, "llamacpp:");
        self.counters_speed(key, &metrics);
    }

    /// Speed from the counters of a llama-server's /metrics (`llamacpp_speed`; Unsloth's child is one too).
    pub(super) fn counters_speed(&mut self, key: &str, metrics: &Metrics) {
        if metrics.is_empty() {
            return;
        }
        let tokens = total(metrics, "llamacpp:tokens_predicted_total");
        let seconds = total(metrics, "llamacpp:tokens_predicted_seconds_total");
        let state = self.speed.entry(key.to_string()).or_default();
        match state.counters {
            Some(previous) if tokens >= previous.0 => state.add(tokens - previous.0, seconds - previous.1),
            Some(_) => state.reset(), // counters went back: the model was reloaded
            None => {}
        }
        state.counters = Some((tokens, seconds));
        state.server_avg = (tokens > 0.0 && seconds > 0.0).then(|| tokens / seconds);
    }

    /// Context and output fill, summed over the server's slots.
    ///
    /// The context is one KV-cache pool of `--ctx-size` tokens. With a unified KV
    /// cache (llama.cpp's default when it picks the slot count) every slot reports
    /// the whole pool as its n_ctx, so the pool is counted once, not per slot;
    /// split caches give each slot its share, which add up to the same pool.
    ///
    /// context_used: tokens in the slots (n_prompt_tokens counts generated ones too).
    /// output_used / output_limit: tokens generated for the reply in progress and
    /// the most it may produce (n_predict, or what is left of the context). The
    /// last reply's figures stay visible after it ends, marked as not generating.
    fn llamacpp_slots(&mut self, model: &str, args: &[String]) -> Model {
        let path = if model.is_empty() { "/slots".to_string() } else { format!("/slots?model={}", http::quote(model)) };
        let slots = fetch_slots(self.ports["llamacpp"], &path, None);
        let key = format!("llamacpp/{model}");
        let now = self.mono();
        let mut result = self.slots_model(&key, &slots, args, now, false);
        if !result.is_empty() {
            self.llamacpp_speed(model, &key);
            result.insert("speed".into(), self.speed[&key].report());
        }
        result
    }

    pub(super) fn llamacpp_models(&mut self, processes: &[Proc]) -> Vec<Model> {
        let (tools, servers): (Vec<&Proc>, Vec<&Proc>) =
            processes.iter().partition(|process| LLAMACPP_TOOLS.contains(&process.comm.as_str()));
        let servers: Vec<Proc> = servers.into_iter().cloned().collect();
        let mut models = if servers.is_empty() { Vec::new() } else { self.llamacpp_server_models(&servers) };
        for tool in tools {
            let name = model_from_cmdline(&tool.cmdline);
            if !name.is_empty() && models.iter().all(|model| model.get("name") != Some(&json!(name))) {
                models.push(base_model(name, "loaded", Value::Null));
            }
        }
        models
    }

    fn llamacpp_server_models(&mut self, processes: &[Proc]) -> Vec<Model> {
        let mut models = Vec::new();
        let data = http::json(self.ports["llamacpp"], "/models");
        for row in rows(&data, "data") {
            let status = row.get("status");
            let state = text(status.and_then(|status| status.get("value")));
            if !matches!(state.as_str(), "loaded" | "loading" | "sleeping") {
                continue;
            }
            let args: Vec<String> = status
                .and_then(|status| status.get("args"))
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |args| args.iter().map(|arg| text(Some(arg))).collect());
            let ctx = context_args(&args).0.map_or(Value::Null, |size| Value::from(size as i64));
            let id = text(row.get("id"));
            let mut model = base_model(clean(&id, 120), &state, ctx.clone());
            if state == "loaded" {
                let slots = self.llamacpp_slots(&id, &args);
                let pid = server_for(processes, &args);
                let context = slots.get("context").filter(|context| !context.is_null()).cloned().unwrap_or(ctx);
                model.extend(slots);
                model.insert("context".into(), context);
                let memory = pid.and_then(|pid| self.context_memory(&pid));
                model.insert("context_memory".into(), json!(memory));
            }
            models.push(model);
        }
        if models.is_empty() {
            for process in processes {
                let name = model_from_cmdline(&process.cmdline);
                if !name.is_empty() {
                    let mut model = base_model(name, "loaded", Value::Null);
                    let argv = argv(&process.pid);
                    model.extend(self.llamacpp_slots("", &argv));
                    let memory = self.context_memory(&process.pid);
                    model.insert("context_memory".into(), json!(memory));
                    models.push(model);
                }
            }
        }
        models
    }
}

/// The trusted llama-server process running the model the API describes with `args`.
///
/// Router mode starts one child per model; the API only says which one, the
/// child's own /proc entry supplies everything that is acted on.
fn server_for(processes: &[Proc], args: &[String]) -> Option<String> {
    fn model_path(argv: &[String]) -> Option<&String> {
        let flags = argv.get(..argv.len().saturating_sub(1))?;
        ["-m", "--model"]
            .iter()
            .find_map(|wanted| flags.iter().position(|flag| flag == wanted))
            .map(|index| &argv[index + 1])
    }
    let wanted_args = args.get(1..).unwrap_or(&[]);
    let wanted = model_path(wanted_args);
    processes.iter().filter(|process| process.comm == "llama-server").find_map(|process| {
        let argv = procs::argv(&process.pid);
        let own = argv.get(1..).unwrap_or(&[]);
        (own == wanted_args || (wanted.is_some() && model_path(own) == wanted)).then(|| process.pid.clone())
    })
}
