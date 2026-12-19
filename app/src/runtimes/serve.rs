//! Basalt and Strata: one HTTP API, a llama.cpp-shaped server with /models, /slots, /props
//! and Prometheus metrics.
//!
//! Basalt is a fork of Strata and both speak the same API: each configured model has a
//! status, and /slots lists the active model's slots. /metrics answers Prometheus text when
//! asked with `?format=prometheus`: generation tokens and decode seconds give the speed,
//! decode_tokens_per_second the live rate. Basalt names those series `basalt_*`, Strata
//! `strata_*`; whichever prefix the server exports is used.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{Metrics, Model, Runtimes, base_model, fetch_slots, num, prometheus, rows, text};
use crate::http;
use crate::procs::{Proc, argv, clean};

impl Runtimes {
    /// Models, context fill and activity of a Basalt or Strata server.
    pub(super) fn serve_models(&mut self, runtime: &'static str) -> Vec<Model> {
        let port = self.ports[runtime];
        let data = http::json(port, "/models");
        let alias = http::json(port, "/props")
            .and_then(|props| props.get("model_alias").cloned())
            .map(|alias| text(Some(&alias)))
            .unwrap_or_default();
        let metrics = prometheus(port, "/metrics?format=prometheus", "");
        let slots = fetch_slots(port, "/slots", None);
        let mut models = Vec::new();
        for row in rows(&data, "data") {
            // Strata releases before the fork may omit the status row: a listed
            // model then counts as loaded.
            let status = match row.get("status").and_then(|status| status.get("value")) {
                Some(value) => text(Some(value)),
                None => "loaded".to_string(),
            };
            if !matches!(status.as_str(), "loaded" | "loading") {
                continue;
            }
            let asleep = row.get("asleep").and_then(Value::as_bool).unwrap_or(false);
            let state = if asleep { "sleeping".to_string() } else { status };
            let id = text(row.get("id"));
            let ctx = row
                .get("context_length")
                .filter(|value| !value.is_null())
                .or_else(|| row.get("meta").and_then(|meta| meta.get("n_ctx")))
                .cloned()
                .unwrap_or(Value::Null);
            let mut model = base_model(clean(&id, 120), &state, ctx.clone());
            if state == "loaded" && (alias.is_empty() || alias == id) {
                let size = slots.iter().map(|slot| num(slot.get("n_ctx")).trunc()).fold(0.0, f64::max);
                let used: f64 = slots.iter().map(|slot| num(slot.get("ctx_used")).trunc()).sum();
                let (mut output_used, mut output_limit, mut generating) = (0.0, 0.0, false);
                for slot in slots
                    .iter()
                    .filter(|slot| slot.get("is_processing").and_then(Value::as_bool).unwrap_or(false))
                {
                    let decoded = num(slot.get("generated")).trunc();
                    let mut limit = num(slot.get("max_tokens")).trunc();
                    if limit <= 0.0 {
                        // unlimited: the reply can grow until the context is full
                        limit = decoded.max(decoded + (size - used).max(0.0));
                    }
                    output_used += decoded;
                    output_limit += limit;
                    generating = true;
                }

                let key = format!("{runtime}/{id}");
                let tokens = serve_metric(&metrics, "generation_tokens_total", &id);
                let seconds = serve_metric(&metrics, "decode_seconds_total", &id);
                let live_rate = serve_metric(&metrics, "decode_tokens_per_second", &id);
                let speed = self.speed.entry(key.clone()).or_default();
                speed.now = None;
                match speed.counters {
                    Some(previous) if tokens >= previous.0 && seconds >= previous.1 => {
                        speed.add(tokens - previous.0, seconds - previous.1)
                    }
                    Some(_) => speed.reset(), // counters went back: the engine restarted
                    None => {}
                }
                if !metrics.is_empty() {
                    speed.counters = Some((tokens, seconds));
                }
                speed.server_avg = (tokens > 0.0 && seconds > 0.0).then(|| tokens / seconds);
                if live_rate > 0.0 {
                    speed.now = Some(live_rate);
                }

                let mut output = Model::new();
                output.insert("output_used".into(), json!(output_used as i64));
                output.insert("output_limit".into(), json!(output_limit as i64));
                output.insert("generating".into(), json!(generating));
                if generating {
                    self.last_output.insert(key.clone(), output.clone());
                } else if let Some(last) = self.last_output.get(&key) {
                    output = last.clone();
                    output.insert("generating".into(), json!(false));
                }
                model.extend(output);
                model.insert("context_used".into(), json!(used as i64));
                if size > 0.0 {
                    model.insert("context".into(), json!(size as i64));
                }
                model.insert("speed".into(), self.speed[&key].report());
            }
            models.push(model);
        }
        models
    }
}

/// One metric of a Basalt or Strata server (`basalt_*` or `strata_*`), limited to the
/// samples labelled `model_name = model`.
fn serve_metric(metrics: &Metrics, suffix: &str, model: &str) -> f64 {
    let name = ["basalt_", "strata_"]
        .iter()
        .map(|prefix| format!("{prefix}{suffix}"))
        .find(|name| metrics.contains_key(name));
    name.map_or(0.0, |name| labeled(metrics, &name, model))
}

/// Sum of one Prometheus series, limited to samples labelled `model_name = model`.
fn labeled(metrics: &Metrics, name: &str, model: &str) -> f64 {
    metrics.get(name).map_or(0.0, |samples| {
        samples
            .iter()
            .filter(|(labels, _)| labels.get("model_name").is_none_or(|owner| owner == model))
            .map(|(_, value)| value)
            .sum()
    })
}

/// The API port of the Basalt server: `--port` on its command line, else
/// `server.port` in the `--config` file it was started with, else 8080.
pub fn basalt_port(processes: &[Proc]) -> u16 {
    static PORT: OnceLock<Regex> = OnceLock::new();
    let port = PORT.get_or_init(|| Regex::new(r"--port[=\s]+(\d+)").unwrap());
    processes
        .iter()
        .find_map(|process| port.captures(&process.cmdline)?[1].parse().ok())
        .or_else(|| {
            processes.iter().find_map(|process| {
                let args = argv(&process.pid);
                let index = args.iter().position(|arg| arg == "--config" || arg == "--config-file")?;
                let path = args.get(index + 1)?;
                let text = std::fs::read_to_string(path).ok()?;
                let config: Value = serde_json::from_str(&text).ok()?;
                config.get("server")?.get("port")?.as_u64().map(|port| port as u16)
            })
        })
        .unwrap_or(8080)
}

/// The Strata API port: `--port` on its command line, else the port in the
/// `--config` JSON or the `--profile` JSON under ~/.config/strata/profiles or
/// ~/.local/state/strata/launch, else 8080.
pub fn strata_port(processes: &[Proc]) -> u16 {
    static PORT: OnceLock<Regex> = OnceLock::new();
    let port = PORT.get_or_init(|| Regex::new(r"--port[=\s]+(\d+)").unwrap());
    let home = std::env::var("HOME").unwrap_or_default();
    let mut configs: Vec<String> = Vec::new();
    for process in processes {
        if let Some(found) = port.captures(&process.cmdline).and_then(|caps| caps[1].parse().ok()) {
            return found;
        }
        let args = argv(&process.pid);
        for (index, arg) in args.iter().enumerate() {
            match arg.as_str() {
                "--config" | "--config-file" => {
                    if let Some(path) = args.get(index + 1) {
                        configs.push(path.clone());
                    }
                }
                "--profile" => {
                    if let Some(name) = args.get(index + 1).filter(|name| {
                        !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch))
                    }) {
                        configs.push(format!("{home}/.config/strata/profiles/{name}.json"));
                        configs.push(format!("{home}/.local/state/strata/launch/{name}.json"));
                    }
                }
                _ => {
                    if let Some(path) = arg.strip_prefix("--config=") {
                        configs.push(path.to_string());
                    }
                }
            }
        }
    }
    configs
        .iter()
        .find_map(|path| {
            let config: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
            let found = config
                .get("port")
                .and_then(Value::as_u64)
                .or_else(|| config.get("server").and_then(|server| server.get("port")).and_then(Value::as_u64))
                .or_else(|| config.get("profile").and_then(|profile| profile.get("port")).and_then(Value::as_u64))
                .or_else(|| {
                    config
                        .get("profile")
                        .and_then(|profile| profile.get("server"))
                        .and_then(|server| server.get("port"))
                        .and_then(Value::as_u64)
                })?;
            (1..=65535).contains(&found).then_some(found as u16)
        })
        .unwrap_or(8080)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn proc_with(cmdline: &str) -> Proc {
        Proc { pid: "999999".into(), comm: "python3".into(), cmdline: cmdline.into() }
    }

    #[test]
    fn port_from_cmdline() {
        assert_eq!(basalt_port(&[proc_with("python3 serve/server.py --port 8095")]), 8095);
        assert_eq!(strata_port(&[proc_with("python3 serve/server.py --port=8096")]), 8096);
    }

    #[test]
    fn serve_metrics_are_filtered_by_model_and_prefix() {
        let mut metrics: Metrics = HashMap::new();
        let mut labels: HashMap<String, String> = HashMap::new();
        labels.insert("model_name".into(), "mock-strata-model".into());
        metrics.insert("strata_generation_tokens_total".into(), vec![(labels, 400.0)]);
        assert_eq!(serve_metric(&metrics, "generation_tokens_total", "mock-strata-model"), 400.0);
        assert_eq!(serve_metric(&metrics, "generation_tokens_total", "other"), 0.0);
        assert_eq!(serve_metric(&metrics, "decode_seconds_total", "mock-strata-model"), 0.0);
    }
}
