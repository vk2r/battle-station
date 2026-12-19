//! Ollama: models of the scheduler, with the llama-server child each one runs in.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{Model, Runtimes, base_model, children, pick_child, rfc3339_seconds, rows, text};
use crate::http;
use crate::procs::{Proc, clean};

impl Runtimes {
    /// Models of Ollama's scheduler, from /api/ps (memory only, no GPU work).
    ///
    /// /api/ps has no token counters, speed or KV-cache size. Each model runs in a
    /// llama-server child on its own port: when a child is found (`pick_child`, by the
    /// model blob digest) its /slots give context use, output and speed like llama.cpp.
    /// Without one, the one activity hint is expires_at: the scheduler stops the
    /// keep-alive timer while a request is in flight and leaves the old deadline, so a
    /// model still loaded past its deadline is serving one. A request that starts
    /// before the deadline is not seen.
    pub(super) fn ollama_models(&mut self, processes: &[Proc]) -> Vec<Model> {
        let data = http::json(self.ports["ollama"], "/api/ps");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |time| time.as_secs_f64());
        let mono = self.mono();
        let kids = children(processes);
        let loaded = rows(&data, "models");
        let mut taken = Vec::new();
        let mut live = Vec::new();
        let mut models = Vec::new();
        for row in loaded {
            let name = text(row.get("name"));
            let name = name.strip_suffix(":latest").unwrap_or(&name);
            let context = row.get("context_length").cloned().unwrap_or(Value::Null);
            let mut model = base_model(clean(name, 120), "loaded", context.clone());
            model.insert("vram".into(), row.get("size_vram").cloned().unwrap_or(Value::Null));
            let deadline = row.get("expires_at").and_then(Value::as_str).and_then(rfc3339_seconds);
            if deadline.is_some_and(|deadline| deadline < now - 1.0) {
                model.insert("generating".into(), json!(true));
            }
            let digest = text(row.get("digest"));
            let digest = digest.strip_prefix("sha256:").unwrap_or(&digest);
            let needle = if digest.is_empty() { Vec::new() } else { vec![format!("sha256-{digest}")] };
            // /api/ps' digest is the manifest's; when no child holds it, the blob path of the
            // Modelfile (/api/show) is what the child was started with.
            let mut picked = pick_child(&kids, &mut taken, &needle, false);
            if picked.is_none() && kids.iter().any(|kid| !taken.contains(&kid.port)) {
                let blobs = self.blobs(name, digest);
                picked = pick_child(&kids, &mut taken, &blobs, loaded.len() == 1);
            }
            if let Some(child) = picked {
                live.push(format!("ollama/{}", child.port));
                model.extend(self.child_slots("ollama", child, mono));
                model.insert("context".into(), if context.is_null() { model["context"].clone() } else { context });
            }
            models.push(model);
        }
        self.forget("ollama", &live);
        models
    }
}

impl Runtimes {
    /// `sha256-…` blob names of a model's `FROM` lines in /api/show, remembered per (name, digest).
    fn blobs(&mut self, name: &str, digest: &str) -> Vec<String> {
        let key = (name.to_string(), digest.to_string());
        if let Some(found) = self.shown.get(&key) {
            return found.clone();
        }
        let port = self.ports["ollama"];
        let Some(shown) = http::post_json(port, "/api/show", &json!({"model": name})) else { return Vec::new() };
        let found = modelfile_blobs(&text(shown.get("modelfile")));
        if !found.is_empty() {
            self.shown.insert(key, found.clone());
        }
        found
    }
}

/// `sha256-…` of each `FROM /…/blobs/sha256-…` line of a Modelfile.
fn modelfile_blobs(modelfile: &str) -> Vec<String> {
    let from = modelfile.lines().filter_map(|line| line.trim().strip_prefix("FROM ")).map(str::trim);
    from.filter_map(|path| path.rsplit('/').next())
        .filter(|blob| blob.starts_with("sha256-"))
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::support::*;
    use super::super::{Child, child_from_argv};
    use super::*;

    #[test]
    fn ollama_digest_picks_child() {
        let kids: Vec<Child> =
            ["llama-server --port 40001 -m /blobs/sha256-aaaa", "llama-server --port 40002 -m /blobs/sha256-bbbb"]
                .iter()
                .map(|line| child_from_argv(&argv(line)).unwrap())
                .collect();
        let mut taken = Vec::new();
        // /api/ps digests: "sha256:" prefix already stripped by the caller
        assert_eq!(pick_child(&kids, &mut taken, &["sha256-bbbb".into()], false).map(|kid| kid.port), Some(40002));
        assert_eq!(pick_child(&kids, &mut taken, &["sha256-aaaa".into()], false).map(|kid| kid.port), Some(40001));
        // unknown digest with two children: no guess
        assert!(pick_child(&kids, &mut Vec::new(), &["sha256-cccc".into()], true).is_none());
        // one model, one child: no doubt
        assert_eq!(pick_child(&kids[..1], &mut Vec::new(), &[], true).map(|kid| kid.port), Some(40001));
        assert!(pick_child(&kids[..1], &mut Vec::new(), &[], false).is_none());
    }

    #[test]
    fn modelfile_from_lines_give_blob_names() {
        let modelfile = "# Modelfile generated by \"ollama show\"\n\nFROM /home/vk/.ollama/models/blobs/sha256-f535f83e\n\
                         TEMPLATE \"\"\"{{ .Prompt }}\"\"\"\nFROM /m/blobs/sha256-0002 \nFROM llama3\nPARAMETER stop <|im_end|>\n";
        assert_eq!(modelfile_blobs(modelfile), ["sha256-f535f83e", "sha256-0002"]);
        assert!(modelfile_blobs("").is_empty());
        assert!(modelfile_blobs("FROM llama3").is_empty());
    }
}
