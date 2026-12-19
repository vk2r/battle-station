//! LM Studio: models from its REST API, `lms ps --json` and the llama-server children.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Model, Runtimes, base_model, children, pick_child, rows, run_output, text};
use crate::http;
use crate::procs::{Proc, clean, model_from_cmdline, safe_executable};

/// Seconds `lms ps --json` is reused (it starts a Node process).
const LMS_INTERVAL: f64 = 10.0;

impl Runtimes {
    /// Models of LM Studio from /api/v1/models, with a child llama-server's /slots.
    ///
    /// The child is found through `lms ps --json` (its model path against the child's
    /// `-m`), or directly when one model and one child leave no doubt. Without a child
    /// (an LM Studio that keeps the engine in-process), `lms ps` still says whether
    /// the model is generating or processing a prompt. `generating` is only reported
    /// as true from there: the list is up to ten seconds old.
    pub(super) fn lmstudio_models(&mut self, processes: &[Proc]) -> Vec<Model> {
        let port = self.ports["lmstudio"];
        let data = if http::port_open(port) { http::json(port, "/api/v1/models") } else { None };
        let kids = children(processes);
        let mut loaded = Vec::new();
        for row in rows(&data, "models") {
            for instance in row.get("loaded_instances").and_then(Value::as_array).into_iter().flatten() {
                let context = instance.get("config").and_then(|config| config.get("context_length")).cloned();
                loaded.push((text(row.get("key")), text(instance.get("id")), context.unwrap_or(Value::Null)));
            }
        }
        // `lms` starts a Node process: only asked when there is no other way to tell.
        let single = loaded.len() == 1;
        let ambiguous = if kids.is_empty() { !loaded.is_empty() } else { loaded.len() > 1 };
        let entries = if ambiguous { self.lms_ps() } else { Vec::new() };
        let mono = self.mono();
        let mut taken = Vec::new();
        let mut live = Vec::new();
        let mut models = Vec::new();
        for (key, instance, context) in loaded {
            let mut model = base_model(clean(&key, 120), "loaded", context.clone());
            let entry = entries.iter().find(|entry| lms_entry_is(entry, &key, &instance));
            let needle: Vec<String> =
                entry.map(|entry| text(entry.get("path"))).filter(|path| !path.is_empty()).into_iter().collect();
            if let Some(child) = pick_child(&kids, &mut taken, &needle, single) {
                live.push(format!("lmstudio/{}", child.port));
                model.extend(self.child_slots("lmstudio", child, mono));
                model.insert("context".into(), if context.is_null() { model["context"].clone() } else { context });
            } else if entry.is_some_and(lms_generating) {
                model.insert("generating".into(), json!(true));
            }
            models.push(model);
        }
        if models.is_empty() {
            // The daemon may run without its HTTP server; the engine's cmdline still names the model.
            for child in &kids {
                let name = model_from_cmdline(&child.args.join(" "));
                if !name.is_empty() {
                    live.push(format!("lmstudio/{}", child.port));
                    let mut model = base_model(name, "loaded", Value::Null);
                    model.extend(self.child_slots("lmstudio", child, mono));
                    models.push(model);
                }
            }
        }
        self.forget("lmstudio", &live);
        models
    }

    /// Rows of `lms ps --json` (one per loaded instance), at most every `LMS_INTERVAL` seconds.
    ///
    /// The binary is `~/.lmstudio/bin/lms`, run only if `safe_executable` allows it.
    fn lms_ps(&mut self) -> Vec<Value> {
        let now = self.mono();
        if let Some((read, rows)) = &self.lms
            && now - read < LMS_INTERVAL
        {
            return rows.clone();
        }
        let home = std::env::var("HOME").unwrap_or_default();
        let output = safe_executable(Path::new(&format!("{home}/.lmstudio/bin/lms")))
            .and_then(|lms| run_output(Command::new(lms).args(["ps", "--json"]), Duration::from_secs(3)));
        let rows = output.and_then(|output| parse_lms_ps(&output)).unwrap_or_default();
        self.lms = Some((now, rows.clone()));
        rows
    }
}

/// The rows of `lms ps --json`, ignoring any text around the JSON array.
fn parse_lms_ps(output: &str) -> Option<Vec<Value>> {
    let json = output.get(output.find('[')?..=output.rfind(']')?)?;
    serde_json::from_str::<Vec<Value>>(json).ok()
}

/// Whether an `lms ps` row is the loaded instance with this model key / instance id.
fn lms_entry_is(entry: &Value, key: &str, instance: &str) -> bool {
    let same = |field: &str, wanted: &str| !wanted.is_empty() && text(entry.get(field)) == wanted;
    same("identifier", instance) || same("identifier", key) || same("modelKey", key) || same("path", key)
}

/// `lms ps` status of a model that is working (generating or reading its prompt).
fn lms_generating(entry: &Value) -> bool {
    matches!(text(entry.get("status")).as_str(), "generating" | "processingPrompt")
}

#[cfg(test)]
mod tests {
    use super::super::support::*;
    use super::super::{Child, child_from_argv};
    use super::*;

    #[test]
    fn lmstudio_ps_picks_child() {
        let output = "warning: update available\n[{\"identifier\": \"qwen3-8b\", \"modelKey\": \"qwen/qwen3-8b\", \
            \"path\": \"lmstudio-community/Qwen3-8B-GGUF/Qwen3-8B-Q4_K_M.gguf\", \"status\": \"generating\", \"contextLength\": 8192},\
            {\"identifier\": \"gemma\", \"path\": \"g/gemma.gguf\", \"status\": \"idle\"}]\n";
        let entries = parse_lms_ps(output).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(parse_lms_ps("no json").is_none());
        let qwen = entries.iter().find(|entry| lms_entry_is(entry, "qwen/qwen3-8b", "qwen3-8b")).unwrap();
        assert!(lms_generating(qwen));
        let gemma = entries.iter().find(|entry| lms_entry_is(entry, "google/gemma", "gemma")).unwrap();
        assert!(!lms_generating(gemma));
        let kids: Vec<Child> = [
            "llama-server --port 50001 --model /home/u/.lmstudio/models/g/gemma.gguf",
            "llama-server --port 50002 --model /home/u/.lmstudio/models/lmstudio-community/Qwen3-8B-GGUF/Qwen3-8B-Q4_K_M.gguf",
        ]
        .iter()
        .map(|line| child_from_argv(&argv(line)).unwrap())
        .collect();
        let needle = vec![text(qwen.get("path"))];
        assert_eq!(pick_child(&kids, &mut Vec::new(), &needle, false).map(|kid| kid.port), Some(50002));
    }
}
