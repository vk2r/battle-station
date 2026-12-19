//! Model presets for a runtime that serves one model per process (Seppia).
//!
//! An ini file with one section per model, read by BatteryProxy on every model call, so an
//! edit applies to the next start without restarting anything:
//!
//! ```ini
//! default = qwen4-35b-a3b    ; optional: the model for calls that name none; without it
//!                            ; such a call loads nothing and gets the list (HTTP 400)
//!
//! [*]                        ; optional: keys every model gets (a model's own key wins)
//! drafter = mtp
//!
//! [qwen4-35b-a3b]            ; the name clients use as "model"
//! model = /m/qwen4.gguf      ; the checkpoint, passed as the positional argument
//! ctx = 1048576              ; --ctx 1048576
//! embed-host = true          ; --embed-host, a bare flag; false leaves the flag out
//! ```
//!
//! `;` and `#` start comments; `version` is ignored, as in llama.cpp's models preset. Each model
//! is also started with `--model-id <section>`, so the API reports the name it was asked by.

use std::collections::BTreeMap;

use serde_json::{Value, json};

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Presets {
    /// Section names in file order.
    pub names: Vec<String>,
    sections: BTreeMap<String, Vec<(String, String)>>,
    global: Vec<(String, String)>,
    default: Option<String>,
}

/// A value without a trailing ` ; comment` (a `;` inside the value stays).
fn strip_comment(value: &str) -> &str {
    let cut = [" ;", "\t;", " #", "\t#"].iter().filter_map(|mark| value.find(mark)).min();
    cut.map_or(value, |cut| &value[..cut])
}

/// `~/` at the start of a value is the user's home.
fn expand(value: &str) -> String {
    match value.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
        None => value.to_string(),
    }
}

impl Presets {
    pub fn parse(text: &str) -> Presets {
        let mut presets = Presets::default();
        let mut section: Option<String> = None;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
                let name = name.trim().to_string();
                if name != "*" && !presets.sections.contains_key(&name) {
                    presets.names.push(name.clone());
                    presets.sections.insert(name.clone(), Vec::new());
                }
                section = Some(name);
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let (key, value) = (key.trim().to_string(), strip_comment(value).trim().trim_matches('"').to_string());
            match section.as_deref() {
                None if key == "default" => presets.default = Some(value),
                None => {} // version and other top-level keys
                Some("*") => presets.global.push((key, value)),
                Some(name) => presets.sections.entry(name.to_string()).or_default().push((key, value)),
            }
        }
        presets
    }

    /// The section a client asked for: same name, or the same ignoring case.
    pub fn find(&self, wanted: &str) -> Option<&str> {
        let wanted = wanted.trim();
        self.names
            .iter()
            .find(|name| *name == wanted)
            .or_else(|| self.names.iter().find(|name| name.eq_ignore_ascii_case(wanted)))
            .map(String::as_str)
    }

    /// `default =` when it names a section; no default without one.
    pub fn default_name(&self) -> Option<&str> {
        self.default.as_deref().and_then(|name| self.find(name))
    }

    /// The engine arguments of one model: its path first, then `--key value` for every key of
    /// `[*]` and of the section (the section's value wins). `None` without a `model` key.
    pub fn args(&self, name: &str) -> Option<Vec<String>> {
        let mut keys: Vec<(String, String)> = Vec::new();
        for (key, value) in self.global.iter().chain(self.sections.get(name)?) {
            keys.retain(|(old, _)| old != key);
            keys.push((key.clone(), value.clone()));
        }
        let model = keys.iter().find(|(key, _)| key == "model").map(|(_, value)| expand(value))?;
        let mut args = vec![model];
        for (key, value) in keys.iter().filter(|(key, _)| key != "model") {
            match value.to_ascii_lowercase().as_str() {
                "true" => args.push(format!("--{key}")),
                "false" => {}
                _ => args.extend([format!("--{key}"), expand(value)]),
            }
        }
        if !keys.iter().any(|(key, _)| key == "model-id") {
            args.extend(["--model-id".to_string(), name.to_string()]);
        }
        Some(args)
    }

    /// `/v1/models` as an OpenAI list of every preset; `loaded` is the one running, if any.
    pub fn listing(&self, owner: &str, loaded: Option<&str>) -> Value {
        let data: Vec<Value> = self
            .names
            .iter()
            .map(|name| {
                let state = if loaded == Some(name.as_str()) { "loaded" } else { "unloaded" };
                json!({"id": name, "object": "model", "owned_by": owner, "status": {"value": state}})
            })
            .collect();
        json!({"object": "list", "data": data})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI: &str = "version = 1\ndefault = inkling ; the small one\n\n[*]\nquant = kv=seal2\nembed-host = true\n\n\
                       [qwen4]\nmodel = /m/qwen4.gguf\nctx = 1048576\ndrafter = mtp\n\n\
                       [inkling]\nmodel = \"/m/inkling.gguf\"\nembed-host = false\nquant = kv=seal2,dense=int8\n\n\
                       [broken]\nctx = 10\n";

    #[test]
    fn parses_sections_defaults_and_flags() {
        let presets = Presets::parse(INI);
        assert_eq!(presets.names, ["qwen4", "inkling", "broken"]);
        assert_eq!(presets.default_name(), Some("inkling"));
        assert_eq!(
            presets.args("qwen4").unwrap(),
            [
                "/m/qwen4.gguf",
                "--quant",
                "kv=seal2",
                "--embed-host",
                "--ctx",
                "1048576",
                "--drafter",
                "mtp",
                "--model-id",
                "qwen4"
            ]
        );
        // a model's own value wins over [*]; false leaves the flag out
        assert_eq!(presets.args("inkling").unwrap(), ["/m/inkling.gguf", "--quant", "kv=seal2,dense=int8", "--model-id", "inkling"]);
        assert!(presets.args("broken").is_none() && presets.args("missing").is_none());
    }

    #[test]
    fn finds_names_and_lists_them() {
        let presets = Presets::parse(INI);
        assert_eq!(presets.find("QWEN4"), Some("qwen4"));
        assert_eq!(presets.find("gpt-4"), None);
        assert_eq!(Presets::parse("[a]\nmodel=x\n[b]\nmodel=y\n").default_name(), None);
        let list = presets.listing("seppia", Some("qwen4"));
        assert_eq!(list["data"][0], json!({"id": "qwen4", "object": "model", "owned_by": "seppia", "status": {"value": "loaded"}}));
        assert_eq!(list["data"][1]["status"]["value"], "unloaded");
    }
}
