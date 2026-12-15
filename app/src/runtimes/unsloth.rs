//! Unsloth Studio: model from its `/api/inference/status`; context, output and speed from the
//! `/slots` and `/metrics` it forwards from the llama-server it runs.
//!
//! Studio asks for `Authorization: Bearer <key>` on nearly all of its routes. The key is looked for
//! in `UNSLOTH_STUDIO_AUTH_TOKEN`, then `api_key` of the user's `unsloth.toml`, then the file
//! `unsloth run` caches in `<studio home>/auth`. It only travels to 127.0.0.1 and is never logged
//! or put in a snapshot. Without one only the public `/api/liveness` and `/api/health` could be
//! asked, which name no model, so the card shows the process and nothing more.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use super::{Model, Runtimes, base_model, fetch_slots, num, prometheus_with, text};
use crate::http;
use crate::procs::{self, Proc, argv, clean};

/// Seconds a key found (or not found) is kept before the places are looked at again.
const KEY_INTERVAL: f64 = 30.0;

/// What `/api/inference/status` says is loaded: name, state and context length.
///
/// `loaded` and `loading` list the chat model's ids; `active_model` is the public id of the one
/// being served. Nothing in any of them (or no `loaded` field and no `active_model`) is no model.
fn status_model(status: &Value) -> Option<(String, &'static str, Value)> {
    let ids = |key: &str| -> Vec<String> {
        status
            .get(key)
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |ids| ids.iter().map(|id| text(Some(id))).filter(|id| !id.is_empty()).collect())
    };
    let active = text(status.get("active_model"));
    let (loaded, loading) = (ids("loaded"), ids("loading"));
    let (name, state) = if !loaded.is_empty() {
        (Some(active.clone()).filter(|name| !name.is_empty()).unwrap_or_else(|| loaded[0].clone()), "loaded")
    } else if !loading.is_empty() {
        (loading[0].clone(), "loading")
    } else if status.get("loaded").is_none() && !active.is_empty() {
        (active, "loaded") // a version that does not list them
    } else {
        return None;
    };
    let name = clean(&name, 120);
    let context = status.get("context_length").filter(|length| num(Some(length)) > 0.0).cloned().unwrap_or(Value::Null);
    (!name.is_empty()).then_some((name, state, context))
}

/// The folder of Studio's `auth/` files: `UNSLOTH_STUDIO_HOME`, `UNSLOTH_HOME/studio`, or `~/.unsloth/studio`.
fn auth_dir(studio_home: Option<&str>, unsloth_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let absolute = |path: Option<&str>| path.filter(|path| Path::new(path).is_absolute()).map(PathBuf::from);
    let root = absolute(studio_home)
        .or_else(|| absolute(unsloth_home).map(|dir| dir.join("studio")))
        .or_else(|| absolute(home).map(|dir| dir.join(".unsloth/studio")))?;
    Some(root.join("auth"))
}

/// A key as one header value: printable ASCII, no spaces.
fn sane(key: &str) -> Option<String> {
    let key = key.trim();
    (!key.is_empty() && key.len() <= 512 && key.bytes().all(|byte| byte.is_ascii_graphic())).then(|| key.to_string())
}

/// The key `unsloth run` caches as `<auth>/.cli_api_key_cli_<digest>` (the digest is Studio's, so only the
/// prefix is matched). Read only when it is a file of ours that nobody else can open.
fn cached_key(auth: &Path) -> Option<String> {
    let mut files: Vec<PathBuf> = fs::read_dir(auth)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".cli_api_key_cli_"))
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files.into_iter().find_map(|path| {
        let meta = fs::symlink_metadata(&path).ok()?;
        let private = meta.is_file() && meta.uid() == procs::my_uid() && meta.mode() & 0o077 == 0;
        private.then(|| fs::read_to_string(&path).ok().and_then(|text| sane(&text))).flatten()
    })
}

/// Studio's key, in this order: the environment, the user's `api_key`, the cached file.
fn find_key(token: Option<&str>, configured: Option<&str>, auth: Option<&Path>) -> Option<String> {
    token.and_then(sane).or_else(|| configured.and_then(sane)).or_else(|| auth.and_then(cached_key))
}

/// Arguments of the llama-server that runs the chat model, among Studio's children: the one
/// that is no embeddings server.
fn chat_child_args(children: Vec<Vec<String>>) -> Vec<String> {
    let embeds = |args: &Vec<String>| args.iter().any(|arg| matches!(arg.as_str(), "--embedding" | "--embeddings"));
    children.into_iter().find(|args| !embeds(args)).unwrap_or_default()
}

/// The model a chat child is loading, from its `-m`/`--model` (file name without `.gguf`).
///
/// Studio's status says nothing while the child starts, so the child's command line is the only
/// sign that a model is on its way.
fn loading_from_child(args: &[String]) -> Option<String> {
    let flags = args.get(..args.len().saturating_sub(1))?;
    let index = flags.iter().position(|flag| flag == "-m" || flag == "--model")?;
    let path = Path::new(&args[index + 1]);
    let name = path.file_stem()?.to_string_lossy();
    let name = clean(&name, 120);
    (!name.is_empty()).then_some(name)
}

/// Studio's key from the environment, `configured` (the user's `api_key`) or the cached file.
pub fn studio_key(configured: Option<&str>) -> Option<String> {
    let env = |name: &str| std::env::var(name).ok();
    let auth = auth_dir(env("UNSLOTH_STUDIO_HOME").as_deref(), env("UNSLOTH_HOME").as_deref(), env("HOME").as_deref());
    find_key(env("UNSLOTH_STUDIO_AUTH_TOKEN").as_deref(), configured, auth.as_deref())
}

/// Turn on Studio's Model auto-switch (`PUT /api/settings/openai-auto-switch`, owner key): a `/v1`
/// call naming a downloaded model then loads it, replacing the previous one. True only when Studio
/// answers 2xx with `enabled: true`. Idempotent, and Studio keeps it between restarts. The key is
/// sent to 127.0.0.1 only and never logged.
pub fn enable_auto_switch(port: u16, key: &str) -> bool {
    http::send_json_with(port, "PUT", "/api/settings/openai-auto-switch", Some(key), &serde_json::json!({"enabled": true}))
        .is_some_and(|state| state["enabled"] == Value::Bool(true))
}

impl Runtimes {
    /// The key to talk to Studio with (see the module), looked up at most every `KEY_INTERVAL` seconds.
    fn unsloth_key(&mut self) -> Option<String> {
        let now = self.mono();
        if let Some((read, key)) = &self.unsloth_key
            && now - read < KEY_INTERVAL
        {
            return key.clone();
        }
        let configured = crate::hybrid::config(&crate::hybrid::config_dir(), &crate::hybrid::user_dir(), "unsloth")
            .and_then(|table| table.get("api_key").and_then(toml::Value::as_str).map(String::from));
        let key = studio_key(configured.as_deref());
        self.unsloth_key = Some((now, key.clone()));
        key
    }

    /// The chat model Studio serves. Context use, output and speed come from the `/slots` and
    /// `/metrics` Studio forwards from its llama-server (503 while no model is loaded: not an error).
    pub(super) fn unsloth_models(&mut self, processes: &[Proc]) -> Vec<Model> {
        let port = self.ports["unsloth"];
        let Some(key) = self.unsloth_key() else { return Vec::new() };
        let bearer = Some(key.as_str());
        let slots_key = format!("unsloth/{port}");
        let Some((name, state, context)) =
            http::json_with(port, "/api/inference/status", bearer).and_then(|status| status_model(&status))
        else {
            self.forget("unsloth", &[]);
            let children = processes.iter().filter(|process| process.comm == "llama-server");
            let args = chat_child_args(children.map(|process| argv(&process.pid)).collect());
            return loading_from_child(&args).map_or_else(Vec::new, |name| vec![base_model(name, "loading", Value::Null)]);
        };
        let mut model = base_model(name, state, context.clone());
        if state != "loaded" {
            self.forget("unsloth", &[]);
            return vec![model];
        }
        let children =
            processes.iter().filter(|process| process.comm == "llama-server").map(|process| argv(&process.pid));
        let args = chat_child_args(children.collect());
        let slots = fetch_slots(port, "/slots", bearer);
        let mut result = self.slots_model(&slots_key, &slots, &args, self.mono(), false);
        if !result.is_empty() {
            let metrics = prometheus_with(port, "/metrics", "llamacpp:", bearer);
            self.counters_speed(&slots_key, &metrics);
            result.insert("speed".into(), self.speed[&slots_key].report());
        }
        let context = result.get("context").filter(|context| !context.is_null()).cloned().unwrap_or(context);
        model.extend(result);
        model.insert("context".into(), context);
        self.forget("unsloth", &[slots_key]);
        vec![model]
    }
}

/// The API port from the `unsloth studio` / `unsloth run` command line (default 8888).
///
/// The llama-server children have a `--port` of their own, a random one Studio picks: they do not count.
pub fn unsloth_port(processes: &[Proc]) -> u16 {
    static PORT: OnceLock<Regex> = OnceLock::new();
    let port = PORT.get_or_init(|| Regex::new(r"(?:^|\s)(?:-p|--port)(?:=|\s+)(\d+)").unwrap());
    let mut own = processes.iter().filter(|process| process.comm != "llama-server");
    own.find_map(|process| port.captures(&process.cmdline)?[1].parse().ok()).unwrap_or(8888)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtimes::support::argv as split;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    const KEY: &str = "sk-unsloth-0123456789abcdef";

    /// A Studio that answers by path (503 when it knows none, like Studio with no model) and keeps the requests.
    fn fake_studio(routes: &'static [(&'static str, &'static str)]) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let head = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let authorized = head.contains(&format!("Authorization: Bearer {KEY}"));
                log.lock().unwrap().push(head);
                let found = routes.iter().find(|(route, _)| *route == path).filter(|_| authorized);
                let (status, body) = match found {
                    Some((_, body)) => ("200 OK", *body),
                    None if !authorized => ("401 Unauthorized", r#"{"detail":"Not authenticated"}"#),
                    None => ("503 Service Unavailable", r#"{"error":{"code":503}}"#),
                };
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }

    fn runtimes_with_key(port: u16) -> Runtimes {
        let mut runtimes = Runtimes::new();
        runtimes.ports.insert("unsloth", port);
        runtimes.unsloth_key = Some((runtimes.mono(), Some(KEY.to_string())));
        runtimes
    }

    const STATUS: &str = r#"{"active_model":"SmolLM2-135M-Instruct-Q4_K_M","model_identifier":"ref:f0a89d","loaded":["SmolLM2-135M-Instruct-Q4_K_M"],
        "loading":[],"context_length":2048,"resident_mib":248,"resident_on_gpu":true}"#;
    const SLOTS: &str = r#"[{"id":0,"n_ctx":2048,"is_processing":false,"id_task":-1,"n_prompt_tokens":40},
        {"id":1,"n_ctx":2048,"is_processing":false,"id_task":-1,"n_prompt_tokens":0}]"#;
    const METRICS: &str = "llamacpp:tokens_predicted_total 50\nllamacpp:tokens_predicted_seconds_total 0.5\n";

    #[test]
    fn model_context_and_speed_come_from_studio_with_the_key() {
        let (port, seen) = fake_studio(&[("/api/inference/status", STATUS), ("/slots", SLOTS), ("/metrics", METRICS)]);
        let mut runtimes = runtimes_with_key(port);
        let models = runtimes.unsloth_models(&[]);
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(
            (model["name"].as_str(), model["state"].as_str()),
            (Some("SmolLM2-135M-Instruct-Q4_K_M"), Some("loaded"))
        );
        assert_eq!((model["context"].as_i64(), model["context_used"].as_i64()), (Some(2048), Some(40)));
        assert_eq!(model["generating"], json!(false));
        // the three routes were asked with the Bearer, and the key is nowhere in what the panel gets
        let requests = seen.lock().unwrap().clone();
        for path in ["/api/inference/status", "/slots", "/metrics"] {
            let head = requests.iter().find(|head| head.contains(&format!("GET {path} "))).expect(path);
            assert!(head.contains(&format!("Authorization: Bearer {KEY}")), "{path}");
        }
        assert!(!serde_json::to_string(&models).unwrap().contains("sk-unsloth"));
    }

    #[test]
    fn no_model_loaded_is_no_card_and_no_error() {
        // /slots and /metrics answer 503 with no model, status says nothing is loaded
        let (port, _) = fake_studio(&[("/api/inference/status", r#"{"active_model":null,"loaded":[],"loading":[]}"#)]);
        let mut runtimes = runtimes_with_key(port);
        assert!(runtimes.unsloth_models(&[]).is_empty());
        // loaded, but Studio's /slots is 503: the model still shows, from the status alone
        let (port, _) = fake_studio(&[("/api/inference/status", STATUS)]);
        let mut runtimes = runtimes_with_key(port);
        let models = runtimes.unsloth_models(&[]);
        assert_eq!(
            (models[0]["name"].as_str(), models[0]["context"].as_i64()),
            (Some("SmolLM2-135M-Instruct-Q4_K_M"), Some(2048))
        );
        assert!(models[0].get("context_used").is_none());
    }

    #[test]
    fn a_chat_child_with_a_model_and_an_empty_status_is_loading() {
        let args = |line: &str| split(line);
        assert_eq!(
            loading_from_child(&args("llama-server -m /m/lfm3-1.7b-bf16.gguf --port 4000")).as_deref(),
            Some("lfm3-1.7b-bf16")
        );
        assert_eq!(loading_from_child(&args("llama-server --model /m/a.gguf --port 4000")).as_deref(), Some("a"));
        assert_eq!(loading_from_child(&args("llama-server --port 4000 -m")), None);
        assert_eq!(loading_from_child(&args("llama-server --port 4000")), None);
        assert_eq!(loading_from_child(&[]), None);
    }

    #[test]
    fn loading_model_is_reported_as_loading() {
        let body = r#"{"active_model":null,"loaded":[],"loading":["Qwen4-8B"],"context_length":0}"#;
        let status: Value = serde_json::from_str(body).unwrap();
        assert_eq!(status_model(&status), Some(("Qwen4-8B".into(), "loading", Value::Null)));
        let old: Value = serde_json::from_str(r#"{"active_model":"m","context_length":4096}"#).unwrap();
        assert_eq!(status_model(&old), Some(("m".into(), "loaded", json!(4096))));
        assert_eq!(status_model(&json!({})), None);
    }

    #[test]
    fn without_a_key_or_with_a_wrong_one_nothing_is_shown() {
        let (port, seen) = fake_studio(&[("/api/inference/status", STATUS)]);
        let mut runtimes = Runtimes::new();
        runtimes.ports.insert("unsloth", port);
        runtimes.unsloth_key = Some((runtimes.mono(), None));
        assert!(runtimes.unsloth_models(&[]).is_empty());
        assert!(seen.lock().unwrap().is_empty(), "no key: Studio is not even asked");
        runtimes.unsloth_key = Some((runtimes.mono(), Some("sk-unsloth-wrong".into())));
        assert!(runtimes.unsloth_models(&[]).is_empty()); // 401
    }

    /// A Studio that records each request (head and body) and answers every one with `status` and `body`.
    fn recording_studio(status: &'static str, body: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                log.lock().unwrap().push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }

    #[test]
    fn auto_switch_is_a_put_with_the_bearer_and_enabled_true() {
        let (port, seen) = recording_studio("200 OK", r#"{"enabled":true,"default_enabled":false}"#);
        assert!(enable_auto_switch(port, KEY));
        assert!(enable_auto_switch(port, KEY), "a repeated PUT is tolerated");
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        for head in requests {
            assert!(head.starts_with("PUT /api/settings/openai-auto-switch HTTP/1.1"), "{head}");
            assert!(head.contains(&format!("Authorization: Bearer {KEY}")));
            assert!(head.ends_with(r#"{"enabled":true}"#), "{head}");
        }
    }

    #[test]
    fn auto_switch_is_false_unless_studio_says_2xx_and_enabled() {
        for (status, body) in [
            ("401 Unauthorized", r#"{"detail":"Not authenticated"}"#),
            ("403 Forbidden", r#"{"detail":"owner only"}"#),
            ("200 OK", r#"{"enabled":false}"#),
            ("200 OK", "not json"),
        ] {
            let (port, _) = recording_studio(status, body);
            assert!(!enable_auto_switch(port, KEY), "{status} {body}");
        }
        assert!(!enable_auto_switch(1, KEY), "nothing listens");
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("battlestation-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, text: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn key_search_order_environment_then_config_then_cached_file() {
        let dir = Dir::new("unsloth-key");
        write(&dir.0.join(".cli_api_key_cli_99bb88401742"), "sk-unsloth-cached\n", 0o600);
        write(&dir.0.join(".bootstrap_password"), "not-a-key", 0o600);
        let auth = Some(dir.0.as_path());
        assert_eq!(find_key(Some("sk-unsloth-env"), Some("sk-unsloth-cfg"), auth).as_deref(), Some("sk-unsloth-env"));
        assert_eq!(find_key(None, Some("sk-unsloth-cfg"), auth).as_deref(), Some("sk-unsloth-cfg"));
        assert_eq!(find_key(Some("  "), None, auth).as_deref(), Some("sk-unsloth-cached"));
        // no key anywhere
        assert_eq!(find_key(None, None, Some(&dir.0.join("missing"))), None);
        assert_eq!(find_key(None, None, None), None);
        // a value that is no header (spaces, line breaks) is no key
        assert_eq!(find_key(Some("a b"), Some("x\r\nHost: evil"), None), None);
    }

    #[test]
    fn cached_key_must_be_private_to_us() {
        let dir = Dir::new("unsloth-mode");
        let file = dir.0.join(".cli_api_key_cli_abc");
        write(&file, "sk-unsloth-open", 0o644);
        assert_eq!(cached_key(&dir.0), None);
        write(&file, "sk-unsloth-private", 0o600);
        assert_eq!(cached_key(&dir.0).as_deref(), Some("sk-unsloth-private"));
        // a link to somebody else's file is not followed
        fs::remove_file(&file).unwrap();
        write(&dir.0.join("other"), "sk-unsloth-linked", 0o600);
        std::os::unix::fs::symlink(dir.0.join("other"), &file).unwrap();
        assert_eq!(cached_key(&dir.0), None);
    }

    #[test]
    fn auth_folder_follows_studios_own_homes() {
        assert_eq!(auth_dir(Some("/s"), Some("/u"), Some("/h")), Some("/s/auth".into()));
        assert_eq!(auth_dir(None, Some("/u"), Some("/h")), Some("/u/studio/auth".into()));
        assert_eq!(auth_dir(None, None, Some("/h")), Some("/h/.unsloth/studio/auth".into()));
        assert_eq!(auth_dir(Some("relative"), None, None), None);
    }

    #[test]
    fn port_from_cmdline_skips_the_llama_server_child() {
        let proc = |comm: &str, cmdline: &str| Proc { pid: "1".into(), comm: comm.into(), cmdline: cmdline.into() };
        let child =
            proc("llama-server", "/h/.unsloth/studio/llama.cpp/llama-server -m /m/q.gguf --port 44801 --parallel 4");
        let studio = |line: &str| proc("unsloth", line);
        assert_eq!(
            unsloth_port(&[child.clone(), studio("python unsloth studio -H 127.0.0.1 -p 9999 --api-only")]),
            9999
        );
        assert_eq!(unsloth_port(&[studio("python unsloth run --model /m/q.gguf --port=7777")]), 7777);
        assert_eq!(unsloth_port(&[child, studio("python unsloth studio")]), 8888);
        assert_eq!(unsloth_port(&[]), 8888);
    }

    #[test]
    fn chat_child_is_the_one_that_is_no_embedder() {
        let chat = split("/s/llama.cpp/llama-server -m /m/q.gguf --port 1 --metrics");
        let embed = split("/s/llama.cpp/llama-server -m /m/bge.gguf --port 2 --embeddings");
        assert_eq!(chat_child_args(vec![embed.clone(), chat.clone()]), chat);
        assert!(chat_child_args(vec![embed]).is_empty());
        assert!(chat_child_args(Vec::new()).is_empty());
    }
}
