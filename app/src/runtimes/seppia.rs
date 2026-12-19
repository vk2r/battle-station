//! Seppia: model, KV-cache fill and speed from its own `/v1/stats`.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{Model, Runtimes, base_model, num, text};
use crate::http;
use crate::procs::{Proc, clean};

impl Runtimes {
    /// The one model a `seppia serve` holds.
    ///
    /// `/v1/stats` carries the KV cache (`kv.used_tokens` of `kv.max_tokens`, which is what
    /// "Context buffer" shows, and `kv.bytes`, its size for the whole context), whether a reply runs (`queue.running`) and the numbers of the
    /// last reply that finished, whose decode speed feeds the speed figures once per reply.
    /// Seppia does not say how far a running reply got or its limit: between replies the card
    /// shows the last one's tokens (`output_used`, no `output_limit`) and speed.
    pub(super) fn seppia_models(&mut self) -> Vec<Model> {
        let port = self.ports["seppia"];
        let Some(stats) = http::json(port, "/v1/stats") else { return Vec::new() };
        let name = clean(&text(stats.get("model")), 120);
        if name.is_empty() {
            return Vec::new(); // asleep behind BatteryProxy: its synthesized {}
        }
        let kv = &stats["kv"];
        let context = kv.get("max_tokens").filter(|max| num(Some(max)) > 0.0).cloned().unwrap_or(Value::Null);
        let mut model = base_model(name, "loaded", context);
        if kv.get("used_tokens").is_some() {
            model.insert("context_used".into(), json!(num(kv.get("used_tokens")) as i64));
        }
        // Constant while the model runs (kv-grow maps it as it fills): the card scales it by use.
        if num(kv.get("bytes")) > 0.0 {
            model.insert("context_memory".into(), json!(num(kv.get("bytes")) as u64));
        }
        let generating = stats["queue"]["running"].as_bool().unwrap_or(false);
        model.insert("generating".into(), json!(generating));

        let key = format!("seppia/{port}");
        let last = &stats["last_request"];
        let (tokens, seconds) = (num(last.get("generated_tokens")), num(last.get("decode_s")));
        // A reply is new when its numbers differ from the last one seen (`spells` keeps them).
        let seen = self.spells.get(&key).copied();
        let state = self.speed.entry(key.clone()).or_default();
        state.now = None;
        if tokens > 0.0 && seconds > 0.0 && seen != Some((tokens, seconds)) {
            state.add(tokens, seconds);
            self.spells.insert(key.clone(), (tokens, seconds));
        }
        if !generating && tokens > 0.0 {
            model.insert("output_used".into(), json!(tokens as i64));
        }
        model.insert("speed".into(), self.speed[&key].report());
        vec![model]
    }
}

/// The API port from the `seppia serve` command line (default 8003).
pub fn seppia_port(processes: &[Proc]) -> u16 {
    static PORT: OnceLock<Regex> = OnceLock::new();
    let port = PORT.get_or_init(|| Regex::new(r"--port[=\s]+(\d+)").unwrap());
    processes.iter().find_map(|process| port.captures(&process.cmdline)?[1].parse().ok()).unwrap_or(8003)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtimes::support::fake_child;

    #[test]
    fn stats_give_context_and_speed() {
        let body = r#"{"model":"qwen4-35b-a3b","kv":{"bytes":3229614080,"used_tokens":82,"max_tokens":1048576},"queue":{"running":false},
                       "last_request":{"generated_tokens":50,"decode_s":0.5}}"#;
        let (port, _) = fake_child(body);
        let mut runtimes = Runtimes::new();
        runtimes.ports.insert("seppia", port);
        let models = runtimes.seppia_models();
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(model["name"], "qwen4-35b-a3b");
        assert_eq!((model["context"].as_i64(), model["context_used"].as_i64()), (Some(1_048_576), Some(82)));
        assert_eq!(model["context_memory"].as_u64(), Some(3_229_614_080));
        assert_eq!(model["generating"], json!(false));
        assert_eq!(model["speed"]["last"].as_f64(), Some(100.0));
        assert_eq!((model["output_used"].as_i64(), model.get("output_limit")), (Some(50), None));
        // the same reply again: counted once
        runtimes.seppia_models();
        assert_eq!(runtimes.speed[&format!("seppia/{port}")].report()["count"].as_u64(), Some(1));
    }

    #[test]
    fn asleep_or_silent_gives_no_model() {
        let (port, _) = fake_child("{}");
        let mut runtimes = Runtimes::new();
        runtimes.ports.insert("seppia", port);
        assert!(runtimes.seppia_models().is_empty());
    }

    #[test]
    fn port_from_cmdline() {
        let proc = |cmdline: &str| Proc { pid: "1".into(), comm: "seppia".into(), cmdline: cmdline.into() };
        assert_eq!(seppia_port(&[proc("seppia serve /m/q.gguf --port 9999")]), 9999);
        assert_eq!(seppia_port(&[proc("seppia serve /m/q.gguf")]), 8003);
    }
}
