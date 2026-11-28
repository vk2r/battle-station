//! vLLM: model, KV-cache fill and activity from its OpenAI API and Prometheus metrics.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{Model, Runtimes, base_model, num, prometheus, rows, text, total};
use crate::http;
use crate::procs::{Proc, clean};

impl Runtimes {
    /// Model, KV-cache fill and activity of a vLLM server.
    ///
    /// vLLM keeps one KV-cache pool for all requests (num_gpu_blocks x block_size
    /// tokens), reserved at start-up; kv_cache_usage_perc (gpu_cache_usage_perc
    /// before v0.10) is how full that pool is, which is what "Context buffer" shows.
    pub(super) fn vllm_models(&mut self) -> Vec<Model> {
        let port = self.ports["vllm"];
        let data = http::json(port, "/v1/models");
        let metrics = prometheus(port, "/metrics", "vllm:");
        let usage = ["vllm:kv_cache_usage_perc", "vllm:gpu_cache_usage_perc"]
            .iter()
            .find_map(|name| metrics.get(*name).filter(|samples| !samples.is_empty()))
            .map(|samples| samples[0].1);
        let mut capacity = None;
        for (labels, _) in metrics.get("vllm:cache_config_info").into_iter().flatten() {
            let blocks = labels.get("num_gpu_blocks").and_then(|value| value.parse::<i64>().ok());
            let size = labels.get("block_size").and_then(|value| value.parse::<i64>().ok());
            if let (Some(blocks), Some(size)) = (blocks, size) {
                capacity = Some(blocks * size);
            }
        }
        let running = total(&metrics, "vllm:num_requests_running");
        let generated = total(&metrics, "vllm:generation_tokens_total");
        // max_tokens asked by the replies that finished: sum and count.
        let limits = (
            total(&metrics, "vllm:request_params_max_tokens_sum"),
            total(&metrics, "vllm:request_params_max_tokens_count"),
        );
        let now = self.mono();
        // The first interval of a busy spell also holds idle time before it began, so it gives no speed.
        let spell_going = self.spells.contains_key(&format!("vllm/{port}"));
        let state = self.speed.entry(format!("vllm/{port}")).or_default();
        state.now = None;
        match state.counters {
            Some(previous) if generated >= previous.0 && running > 0.0 && spell_going => {
                state.now = Some((generated - previous.0) / (now - previous.1).max(0.001));
                state.add(generated - previous.0, now - previous.1);
            }
            Some(previous) if generated < previous.0 => state.reset(), // server restarted
            _ => {}
        }
        let before = state.counters;
        if !metrics.is_empty() {
            state.counters = Some((generated, now));
        }
        // Since the server started: tokens over inter-token time, there from the first look.
        // Newer vLLM names the histogram inter_token_latency_seconds, older ones time_per_output_token_seconds.
        state.server_avg =
            ["vllm:inter_token_latency_seconds", "vllm:time_per_output_token_seconds"].iter().find_map(|name| {
                let (seconds, count) =
                    (total(&metrics, &format!("{name}_sum")), total(&metrics, &format!("{name}_count")));
                (seconds > 0.0 && count > 0.0).then(|| count / seconds)
            });
        let speed = state.report();
        let (output_used, output_limit) =
            self.vllm_output(port, (generated, limits), before.map(|before| before.0), running);
        let mut models = Vec::new();
        for row in rows(&data, "data") {
            // skip LoRA adapters
            if !row.is_object() || row.get("parent").is_some_and(|parent| !parent.is_null() && parent != "") {
                continue;
            }
            let mut model = base_model(
                clean(&text(row.get("id")), 120),
                "loaded",
                row.get("max_model_len").cloned().unwrap_or(Value::Null),
            );
            model.insert("generating".into(), json!(running > 0.0));
            model.insert("speed".into(), speed.clone());
            // While generating the limit is unknown, so only the output is shown.
            if output_limit > 0 || running > 0.0 {
                model.insert("output_used".into(), json!(output_used));
            }
            if output_limit > 0 {
                model.insert("output_limit".into(), json!(output_limit));
            }
            if let (Some(capacity), Some(usage)) = (capacity.filter(|capacity| *capacity > 0), usage) {
                model.insert("context".into(), json!(capacity));
                model.insert("context_used".into(), json!((usage * capacity as f64).round() as i64));
            }
            models.push(model);
        }
        models
    }

    /// Tokens generated in the current busy spell and the most they may reach.
    ///
    /// vLLM has no per-request view, only server totals. A spell starts when requests
    /// run and ends when they stop. used: generation_tokens_total since the spell
    /// began. limit: max_tokens of the replies that finished in it, known only once
    /// the spell ends (vLLM adds a request to the max_tokens histogram when it
    /// finishes), so 0 while generating. After the spell the last figures stay,
    /// like llama.cpp's last reply.
    fn vllm_output(&mut self, port: u16, totals: (f64, (f64, f64)), before: Option<f64>, running: f64) -> (i64, i64) {
        let (generated, (limit_sum, _)) = totals;
        let key = format!("vllm/{port}");
        let spell = self.spells.get(&key).copied();
        if running > 0.0 {
            let (start_tokens, start_limits) = spell.unwrap_or((before.unwrap_or(generated), limit_sum));
            let used = (generated - start_tokens).max(0.0);
            self.spells.insert(key.clone(), (start_tokens, start_limits));
            self.last_output
                .insert(key, Model::from_iter([("used".to_string(), json!(used)), ("limit".to_string(), json!(0))]));
            return (used as i64, 0);
        }
        if let Some((start_tokens, start_limits)) = spell {
            // finished: the exact limits of its replies
            let used = (generated - start_tokens).max(0.0);
            let limit = (limit_sum - start_limits).max(0.0);
            self.spells.remove(&key);
            self.last_output.insert(
                key.clone(),
                Model::from_iter([("used".to_string(), json!(used)), ("limit".to_string(), json!(limit))]),
            );
        }
        self.last_output.get(&key).map_or((0, 0), |last| (num(last.get("used")) as i64, num(last.get("limit")) as i64))
    }
}

/// The API port from the `vllm serve` command line (default 8000).
pub fn vllm_port(processes: &[Proc]) -> u16 {
    static PORT: OnceLock<Regex> = OnceLock::new();
    let port = PORT.get_or_init(|| Regex::new(r"--port[=\s]+(\d+)").unwrap());
    processes.iter().find_map(|process| port.captures(&process.cmdline)?[1].parse().ok()).unwrap_or(8000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vllm_spell() {
        let mut runtimes = Runtimes::new();
        // idle: nothing yet
        assert_eq!(runtimes.vllm_output(8000, (100.0, (0.0, 0.0)), Some(100.0), 0.0), (0, 0));
        // one request running: its limit is unknown, not the one of earlier replies
        assert_eq!(runtimes.vllm_output(8000, (150.0, (1024.0, 2.0)), Some(100.0), 1.0), (50, 0));
        assert_eq!(runtimes.vllm_output(8000, (220.0, (1024.0, 2.0)), Some(150.0), 1.0), (120, 0));
        // finished: 300 tokens against the 1000 max_tokens it asked for
        assert_eq!(runtimes.vllm_output(8000, (400.0, (2024.0, 3.0)), Some(220.0), 0.0), (300, 1000));
        // idle keeps the last reply
        assert_eq!(runtimes.vllm_output(8000, (400.0, (2024.0, 3.0)), Some(400.0), 0.0), (300, 1000));
    }

    /// A server answering every request with the current body.
    fn metrics_server(body: std::sync::Arc<std::sync::Mutex<String>>) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let text = body.lock().unwrap().clone();
                let reply =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        port
    }

    #[test]
    fn first_interval_of_a_busy_spell_gives_no_speed() {
        let body = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let mut runtimes = Runtimes::new();
        let port = metrics_server(body.clone());
        runtimes.ports.insert("vllm", port);
        let key = format!("vllm/{port}");
        let mut look = |running: u32, generated: u32| {
            *body.lock().unwrap() =
                format!("vllm:num_requests_running {running}\nvllm:generation_tokens_total {generated}\n");
            std::thread::sleep(std::time::Duration::from_millis(20));
            runtimes.vllm_models();
            (runtimes.speed[&key].now, runtimes.speed[&key].rates.len())
        };
        assert_eq!(look(0, 100), (None, 0)); // idle
        assert_eq!(look(1, 600), (None, 0)); // the reply began somewhere in this interval
        let (now, rates) = look(1, 900);
        assert!(now.is_some_and(|now| now > 0.0) && rates == 1);
    }
}
