//! /proc: runtime processes, their CPU and memory, and the clients talking to them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

pub fn read(path: &str) -> String {
    fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default()
}

pub fn pids() -> impl Iterator<Item = String> {
    fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        name.bytes().all(|byte| byte.is_ascii_digit()).then_some(name)
    })
}

pub fn comm(pid: &str) -> String {
    read(&format!("/proc/{pid}/comm")).trim().to_string()
}

pub fn argv(pid: &str) -> Vec<String> {
    read(&format!("/proc/{pid}/cmdline")).split('\0').filter(|arg| !arg.is_empty()).map(String::from).collect()
}

pub fn cmdline(pid: &str) -> String {
    read(&format!("/proc/{pid}/cmdline")).replace('\0', " ").trim().to_string()
}

/// Names from runtime APIs and /proc, safe to show in any Qt label.
///
/// Without "<" and ">" Qt never treats the text as rich text, so a model
/// or process name cannot carry markup such as remote images.
pub fn clean(text: &str, limit: usize) -> String {
    let text: String = text.chars().filter(|ch| !ch.is_control() && !"<>&".contains(*ch)).collect();
    text.trim().chars().take(limit).collect()
}

pub fn my_uid() -> u32 {
    static UID: OnceLock<u32> = OnceLock::new();
    *UID.get_or_init(|| fs::metadata("/proc/self").map(|meta| meta.uid()).unwrap_or(u32::MAX))
}

/// Our own processes, or system services, which only root can start.
///
/// Another local account's processes would let that account choose the
/// names, model names and API answers this widget shows.
pub fn trusted(pid: &str) -> bool {
    match fs::metadata(format!("/proc/{pid}")) {
        Ok(meta) if meta.uid() == my_uid() => true,
        Ok(_) => read(&format!("/proc/{pid}/cgroup"))
            .lines()
            .any(|line| line.splitn(3, ':').last().unwrap_or("").starts_with("/system.slice/")),
        Err(_) => false,
    }
}

/// `path` resolved, if only root or we can change what it runs.
///
/// A trusted process may still run as a service account; a helper found next
/// to its binary is only run when the file and every directory above it belong
/// to root or to us and nobody else can write them, so that account cannot
/// plant code that runs as the desktop user.
pub fn safe_executable(path: &Path) -> Option<PathBuf> {
    let path = fs::canonicalize(path).ok()?;
    let safe = |part: &Path| {
        fs::metadata(part).is_ok_and(|meta| (meta.uid() == 0 || meta.uid() == my_uid()) && meta.mode() & 0o022 == 0)
    };
    (fs::metadata(&path).is_ok_and(|meta| meta.is_file()) && path.ancestors().all(safe)).then_some(path)
}

// One-shot llama.cpp programs: they load a model on the GPU for one run and serve
// no HTTP API, so they report VRAM, CPU and RAM but no context or output buffers.
// (/proc/<pid>/comm is cut to 15 characters.)
pub const LLAMACPP_TOOLS: [&str; 5] = ["llama-tts", "llama-cli", "llama-mtmd-cli", "llama-run", "llama-simple"];

#[derive(Clone)]
pub struct Proc {
    pub pid: String,
    pub comm: String,
    pub cmdline: String,
}

/// A llama-server whose own executable sits in an Unsloth folder (`~/.unsloth/studio/llama.cpp/...`).
///
/// Only the executable counts: a plain llama-server may well load a model from a path with
/// "unsloth" in it (`-m ~/models/unsloth/...`, Hugging Face's `models--unsloth--...`).
fn unsloth_server(cmdline: &str) -> bool {
    cmdline.split_whitespace().next().is_some_and(|binary| binary.to_lowercase().contains("unsloth"))
}

/// A llama-server that Unsloth Studio started, whatever folder its install lives in.
///
/// With `UNSLOTH_STUDIO_HOME=/opt/studio` the executable is `/opt/studio/llama.cpp/llama-server`,
/// with no "unsloth" in it, so the parent decides: Studio renames its process to "unsloth".
/// The key file Studio hands its child (`auth/llama_api_key_*`) marks one whose Studio is gone.
fn unsloth_child(parent_comm: &str, cmdline: &str) -> bool {
    parent_comm == "unsloth"
        || cmdline
            .split_whitespace()
            .skip_while(|arg| *arg != "--api-key-file")
            .nth(1)
            .is_some_and(|file| file.rsplit('/').next().is_some_and(|name| name.starts_with("llama_api_key_")))
}

fn parent_comm(pid: &str) -> String {
    parent(pid).map(|ppid| comm(&ppid)).unwrap_or_default()
}

fn classify(pid: &str, comm: &str, cmdline: &str) -> Option<&'static str> {
    static VLLM: OnceLock<Regex> = OnceLock::new();
    // Several runtimes ship an engine called llama-server (Ollama 0.3x, LM Studio, Unsloth Studio),
    // so the owning systemd unit and the executable path decide, not the name.
    let cgroup = read(&format!("/proc/{pid}/cgroup"));
    // Basalt runs a Python HTTP server (serve.server) that starts a `basalt` engine.
    let lowered = cmdline.to_lowercase();
    if cgroup.contains("basalt")
        || comm == "basalt"
        || lowered.contains("/basalt/")
        || (lowered.contains("serve.server") && lowered.contains("basalt"))
    {
        return Some("basalt");
    }
    // Strata: the Python API server (serve.server) or the `strata_control` runtime supervisor,
    // and an engine named `strata`. /usr/bin/strata is an unrelated GTK file manager, so that
    // executable never counts as the engine.
    let exe = fs::read_link(format!("/proc/{pid}/exe"))
        .map(|path| path.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let strata_serve = (lowered.contains("serve.server") || lowered.contains("serve/server.py"))
        && lowered.contains("strata");
    let strata_supervisor = (lowered.contains("strata_control") || lowered.contains("strata-control"))
        && (lowered.contains("runtime") || lowered.contains("serve"));
    if exe != "/usr/bin/strata"
        && (cgroup.contains("strata") || lowered.contains("/strata/") || strata_serve || strata_supervisor)
    {
        return Some("strata");
    }
    // Unsloth Studio (comm "unsloth") and its llama-server children come before Llama.cpp, whose
    // rule takes every llama-server; a model path of theirs may hold ".lmstudio" or "/ollama/".
    if comm == "unsloth"
        || cgroup.contains("unsloth-studio.service")
        || (comm == "llama-server" && (unsloth_server(cmdline) || unsloth_child(&parent_comm(pid), cmdline)))
    {
        return Some("unsloth");
    }
    if cgroup.contains("ollama.service")
        || comm == "ollama"
        || cmdline.contains("/ollama/")
        || cmdline.contains("/blobs/sha256-")
    {
        return Some("ollama");
    }
    // The headless daemon is `llmster` with no path in its cmdline; its Node helpers do carry ~/.lmstudio.
    if cmdline.contains(".lmstudio")
        || cmdline.contains("lm-studio")
        || comm.starts_with("lm-studio")
        || comm == "llmster"
    {
        return Some("lmstudio");
    }
    if cgroup.contains("llama-server.service") || comm == "llama-server" || LLAMACPP_TOOLS.contains(&comm) {
        return Some("llamacpp");
    }
    // vLLM renames its engine and worker processes to VLLM::EngineCore, VLLM::Worker...
    // Seppia is one binary; its updater script (seppia-setup) has another name.
    if comm == "seppia" {
        return Some("seppia");
    }
    let vllm = VLLM.get_or_init(|| Regex::new(r"\bvllm(\s+serve\b|\.entrypoints)").unwrap());
    if comm.to_lowercase().starts_with("vllm") || vllm.is_match(cmdline) {
        return Some("vllm");
    }
    None
}

/// Runtime processes, grouped by runtime id.
pub fn process_table() -> BTreeMap<&'static str, Vec<Proc>> {
    let mut groups: BTreeMap<&'static str, Vec<Proc>> = BTreeMap::new();
    for pid in pids() {
        let comm = comm(&pid);
        // vLLM and Basalt/Strata run as Python programs (Basalt's engine is `basalt`).
        let maybe_vllm = comm.to_lowercase().starts_with("vllm") || comm.starts_with("python");
        if !matches!(comm.as_str(), "llama-server" | "ollama" | "seppia" | "unsloth" | "basalt" | "strata")
            && !LLAMACPP_TOOLS.contains(&comm.as_str())
            && !comm.starts_with("lm-studio")
            && comm != "llmster"
            && !comm.starts_with("node")
            && !maybe_vllm
        {
            continue;
        }
        if !trusted(&pid) {
            continue;
        }
        let cmdline = cmdline(&pid);
        if comm.starts_with("python")
            && !cmdline.contains("vllm")
            && !cmdline.contains("basalt")
            && !cmdline.contains("strata")
        {
            continue;
        }
        if comm.starts_with("node") && !cmdline.contains(".lmstudio") {
            continue;
        }
        if let Some(runtime) = classify(&pid, &comm, &cmdline) {
            groups.entry(runtime).or_default().push(Proc { pid, comm, cmdline });
        }
    }
    groups
}

/// The field at `index` of /proc/<pid>/stat, counted after the "(comm)" field.
fn stat_field(pid: &str, index: usize) -> Option<String> {
    let stat = read(&format!("/proc/{pid}/stat"));
    let end = stat.rfind(')')?;
    stat.get(end + 2..)?.split_whitespace().nth(index).map(String::from)
}

pub fn ticks(pid: &str) -> u64 {
    let stat = read(&format!("/proc/{pid}/stat"));
    let Some(end) = stat.rfind(')') else { return 0 };
    let mut fields = stat.get(end + 2..).unwrap_or("").split_whitespace().skip(11);
    match (
        fields.next().and_then(|value| value.parse::<u64>().ok()),
        fields.next().and_then(|value| value.parse::<u64>().ok()),
    ) {
        (Some(user), Some(system)) => user + system,
        _ => 0,
    }
}

pub fn parent(pid: &str) -> Option<String> {
    stat_field(pid, 1)
}

fn kib_field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find(|line| line.starts_with(key))
        .and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|kib| kib * 1024)
}

pub fn pss(pid: &str) -> u64 {
    kib_field(&read(&format!("/proc/{pid}/smaps_rollup")), "Pss:")
        .or_else(|| kib_field(&read(&format!("/proc/{pid}/status")), "VmRSS:"))
        .unwrap_or(0)
}

pub fn model_from_cmdline(cmdline: &str) -> String {
    static MODEL: OnceLock<Regex> = OnceLock::new();
    let model = MODEL.get_or_init(|| Regex::new(r"(?:--model|-m)\s+(\S+)").unwrap());
    let Some(path) = model.captures(cmdline).map(|caps| caps[1].to_string()) else {
        return String::new();
    };
    let name = path.rsplit('/').next().unwrap_or(&path);
    clean(name.strip_suffix(".gguf").unwrap_or(name), 120)
}

// --- Clients: who is talking to a runtime right now ----------------------------

/// Owning pid of each wanted socket inode; stops scanning once all are found.
fn socket_owners(wanted: &HashSet<&str>) -> HashMap<String, String> {
    let mut owners = HashMap::new();
    for pid in pids() {
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else { continue };
            let target = target.to_string_lossy();
            if let Some(inode) = target.strip_prefix("socket:[").and_then(|rest| rest.strip_suffix(']'))
                && wanted.contains(inode)
            {
                owners.insert(inode.to_string(), pid.clone());
            }
        }
        if owners.len() == wanted.len() {
            break;
        }
    }
    owners
}

pub fn client_label(pid: &str) -> Option<String> {
    let cmdline = read(&format!("/proc/{pid}/cmdline")).replace('\0', " ");
    let comm = comm(pid);
    if cmdline.contains("app.native") || cmdline.contains("simple-recipes") {
        return Some("Simple Recipes".into());
    }
    if cmdline.contains("/pi/") || comm == "pi" {
        return Some("pi".into());
    }
    if cmdline.contains("opencode") {
        return Some("opencode".into());
    }
    if cmdline.contains("kindle-reader") || cmdline.contains("KindleReader") || cmdline.contains("simple-reader") {
        return Some("Simple Reader".into());
    }
    if cmdline.contains("lm-studio") {
        return None;
    }
    Some(clean(&comm, 40)).filter(|label| !label.is_empty())
}

/// Programs with an established connection to a runtime's port, by runtime id.
pub fn clients_by_port(ports: &BTreeMap<&'static str, u16>) -> HashMap<&'static str, Vec<String>> {
    let wanted: HashMap<u16, &'static str> = ports.iter().map(|(runtime, port)| (*port, *runtime)).collect();
    let mut inodes = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        for line in read(table).lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 10 || parts[3] != "01" {
                continue; // not ESTABLISHED
            }
            let remote = parts[2].rsplit(':').next().and_then(|port| u16::from_str_radix(port, 16).ok());
            if let Some(runtime) = remote.and_then(|port| wanted.get(&port)) {
                inodes.push((parts[9].to_string(), *runtime));
            }
        }
    }
    let mut found: HashMap<&'static str, Vec<String>> = HashMap::new();
    if inodes.is_empty() {
        return found;
    }
    let owners = socket_owners(&inodes.iter().map(|(inode, _)| inode.as_str()).collect());
    for (inode, runtime) in inodes {
        let label = owners.get(&inode).filter(|pid| trusted(pid)).and_then(|pid| client_label(pid));
        let labels = found.entry(runtime).or_default();
        if let Some(label) = label.filter(|label| !labels.contains(label)) {
            labels.push(label);
        }
    }
    found
}

/// The process listening on each runtime's port, by runtime id (BatteryProxy's, when it is on).
pub fn listeners_by_port(ports: &BTreeMap<&'static str, u16>) -> HashMap<&'static str, String> {
    let wanted: HashMap<u16, &'static str> = ports.iter().map(|(runtime, port)| (*port, *runtime)).collect();
    let mut inodes = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        for line in read(table).lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 10 || parts[3] != "0A" {
                continue; // not LISTEN
            }
            let local = parts[1].rsplit(':').next().and_then(|port| u16::from_str_radix(port, 16).ok());
            if let Some(runtime) = local.and_then(|port| wanted.get(&port)) {
                inodes.push((parts[9].to_string(), *runtime));
            }
        }
    }
    if inodes.is_empty() {
        return HashMap::new();
    }
    let owners = socket_owners(&inodes.iter().map(|(inode, _)| inode.as_str()).collect());
    inodes
        .into_iter()
        .filter_map(|(inode, runtime)| Some((runtime, owners.get(&inode).filter(|pid| trusted(pid))?.clone())))
        .collect()
}

/// The programs that started one-shot llama.cpp tools (they have no socket to trace).
pub fn tool_clients(processes: &[Proc]) -> Vec<String> {
    let mut found = Vec::new();
    for process in processes.iter().filter(|process| LLAMACPP_TOOLS.contains(&process.comm.as_str())) {
        let Some(parent) = parent(&process.pid) else { continue };
        if let Some(label) = trusted(&parent).then(|| client_label(&parent)).flatten()
            && !found.contains(&label)
        {
            found.push(label);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_on_a_port_is_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let found = listeners_by_port(&BTreeMap::from([("llamacpp", port)]));
        assert_eq!(found.get("llamacpp"), Some(&std::process::id().to_string()));
        assert!(listeners_by_port(&BTreeMap::from([("vllm", 1)])).is_empty());
    }

    #[test]
    fn classify_lmstudio_daemon() {
        // pid "0" has no /proc entry, so only the name and command line decide
        assert_eq!(classify("0", "llmster", "llmster"), Some("lmstudio"));
        let helper = "/home/vk/.lmstudio/.internal/utils/node -e function connectPort(port) {}";
        assert_eq!(classify("0", "node-MainThread", helper), Some("lmstudio"));
        assert_eq!(classify("0", "node", "node server.js"), None);
    }

    #[test]
    fn classify_unsloth_and_its_llama_server() {
        // Studio itself and the llama-server it runs, in its default and in an isolated home
        let studio = "/home/vk/.unsloth/studio/unsloth_studio/bin/python /home/vk/.local/bin/unsloth studio -p 8888";
        assert_eq!(classify("0", "unsloth", studio), Some("unsloth"));
        let child = "/home/vk/.unsloth/studio/llama.cpp/llama-server -m /m/q.gguf --port 44801 --metrics";
        assert_eq!(classify("0", "llama-server", child), Some("unsloth"));
        assert_eq!(
            classify("0", "llama-server", "/tmp/unsloth-studio/llama.cpp/llama-server --port 1"),
            Some("unsloth")
        );
        // even when the model sits in LM Studio's or Ollama's folders
        let lms = "/home/vk/.unsloth/studio/llama.cpp/llama-server -m /home/vk/.lmstudio/models/q.gguf --port 2";
        assert_eq!(classify("0", "llama-server", lms), Some("unsloth"));
    }

    #[test]
    fn llama_server_of_a_custom_studio_home_is_unsloth() {
        // Observed: Studio under UNSLOTH_STUDIO_HOME=/tmp/bps/studio, its child has no "unsloth" in argv[0].
        let child = "/tmp/bps/studio/llama.cpp/llama-server -m /mnt/data/AI/models/liquidai/lfm3-1.7b-bf16.gguf --port 44201 \
            --metrics --slot-save-path /tmp/bps/studio/cache/llama-slots --api-key-file /tmp/bps/studio/auth/llama_api_key_5fe091d61e2a8260";
        assert!(!unsloth_server(child));
        assert!(unsloth_child("unsloth", child));
        // a Studio that is gone leaves the child with its key file
        assert!(unsloth_child("systemd", child));
        // a plain llama-server, even one loading an Unsloth model or with an api key file of its own
        let plain = "/usr/bin/llama-server -m /home/vk/models/unsloth/Qwen3-GGUF/q.gguf --port 8080";
        assert!(!unsloth_child("bash", plain));
        assert!(!unsloth_child("llama-server", "/usr/bin/llama-server --api-key-file /etc/llama/key --port 1"));
        assert!(!unsloth_child("bash", "/usr/bin/llama-server --api-key-file"));
    }

    #[test]
    fn llama_server_with_an_unsloth_model_stays_llamacpp() {
        let plain = "/usr/bin/llama-server -m /home/vk/models/unsloth/Qwen3-GGUF/q.gguf --port 8080";
        assert_eq!(classify("0", "llama-server", plain), Some("llamacpp"));
        let cache = "/usr/bin/llama-server -m /home/vk/.cache/huggingface/hub/models--unsloth--Qwen3-GGUF/q.gguf";
        assert_eq!(classify("0", "llama-server", cache), Some("llamacpp"));
        assert_eq!(classify("0", "llama-server", "llama-server --port 8080"), Some("llamacpp"));
        // and an unrelated program called "unsloth-something" is no Unsloth Studio
        assert_eq!(classify("0", "unsloth-tool", "unsloth-tool"), None);
    }
}
