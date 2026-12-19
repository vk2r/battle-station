//! Hybrid-graphics laptops (Optimus, iGPU + dGPU): detection and the saved engine check.
//!
//! Everything here reads sysfs and plain files, never the GPU, so a sleeping dGPU stays asleep.
//! On a hybrid machine the engines are validated once and the result is kept in a state file;
//! on any other machine nothing in this module changes the behaviour.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// DMI chassis types of portable machines (Portable, Laptop, Notebook, Handheld, Sub Notebook,
/// Tablet, Convertible, Detachable).
const PORTABLE_CHASSIS: [u32; 8] = [8, 9, 10, 11, 14, 30, 31, 32];
/// Chassis types that are certainly not portable: desktops, towers, servers, all-in-one, mini PCs.
const FIXED_CHASSIS: [u32; 12] = [3, 4, 5, 6, 7, 13, 15, 16, 17, 23, 24, 35];

fn read_in(root: &Path, relative: &str) -> String {
    fs::read_to_string(root.join(relative)).unwrap_or_default().trim().to_string()
}

/// Display adapters (PCI class 0x03) under `/sys/class/drm`, one per PCI device.
fn display_cards(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root.join("sys/class/drm")) else { return 0 };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // card0, card1 ...; the connectors (card0-eDP-1) and render nodes are not cards.
        if !name.strip_prefix("card").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())) {
            continue;
        }
        let device = entry.path().join("device");
        let class = fs::read_to_string(device.join("class")).unwrap_or_default();
        if !class.trim().starts_with("0x03") {
            continue;
        }
        let id = fs::canonicalize(&device).unwrap_or(device);
        if !devices.contains(&id) {
            devices.push(id);
        }
    }
    devices.len()
}

/// A laptop-like machine: by DMI chassis type, or a battery when the chassis is unknown.
fn portable(root: &Path) -> bool {
    if let Ok(chassis) = read_in(root, "sys/class/dmi/id/chassis_type").parse::<u32>() {
        if PORTABLE_CHASSIS.contains(&chassis) {
            return true;
        }
        if FIXED_CHASSIS.contains(&chassis) {
            return false;
        }
    }
    let Ok(entries) = fs::read_dir(root.join("sys/class/power_supply")) else { return false };
    entries
        .flatten()
        .any(|entry| fs::read_to_string(entry.path().join("type")).is_ok_and(|kind| kind.trim() == "Battery"))
}

/// Two or more display adapters in a portable machine. `root` is `/` outside the tests.
pub fn detect(root: &Path) -> bool {
    display_cards(root) >= 2 && portable(root)
}

/// `BATTLESTATION_HYBRID=1|0` forces the answer (to try the panel on a desktop); otherwise sysfs decides.
pub fn is_hybrid() -> bool {
    match std::env::var("BATTLESTATION_HYBRID").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => detect(Path::new("/")),
    }
}

// --- Saved engine check ------------------------------------------------------------

/// What the last validation found for one engine.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Check {
    pub installed: bool,
    pub config: bool,
}

pub struct Saved {
    /// Unix time of the validation.
    pub validated: u64,
    pub engines: BTreeMap<String, Check>,
}

impl Saved {
    /// Whether the panel should list this engine: installed and its settings file reads well.
    pub fn available(&self) -> HashMap<&'static str, bool> {
        crate::RUNTIMES
            .iter()
            .map(|(id, _)| (*id, self.engines.get(*id).is_some_and(|check| check.installed && check.config)))
            .collect()
    }
}

/// `$XDG_STATE_HOME/battlestation/engines.json` (default `~/.local/state`).
pub fn state_file() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|path| Path::new(path).is_absolute())
        .unwrap_or_else(|| format!("{}/.local/state", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(base).join("battlestation/engines.json")
}

/// `app/runtimes/` next to `bin/`: the defaults shipped with the plugin, replaced on every update.
/// `BATTLESTATION_CONFIG_DIR` overrides it (development builds).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("BATTLESTATION_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent().and_then(Path::parent).unwrap_or(Path::new("/")).join("app/runtimes")
}

/// `$XDG_CONFIG_HOME/battlestation/runtimes` (default `~/.config`): the user's changes, outside the
/// plugin so an update never touches them.
pub fn user_dir() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|path| Path::new(path).is_absolute())
        .unwrap_or_else(|| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(base).join("battlestation/runtimes")
}

/// `<id>.toml`, except llama.cpp, whose file is `llama.toml`.
fn config_file(id: &str) -> String {
    let name = if id == "llamacpp" { "llama" } else { id };
    format!("{name}.toml")
}

/// Lay `over` on `base` key by key; tables merge, any other value replaces.
fn merge(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(inner)), toml::Value::Table(value)) => merge(inner, value),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// One engine's configuration: the plugin's defaults with the user's file, if any, on top.
/// `None` when the defaults are missing or either file does not parse.
pub fn config(defaults: &Path, user: &Path, id: &str) -> Option<toml::Table> {
    let name = config_file(id);
    let mut table = fs::read_to_string(defaults.join(&name)).ok()?.parse::<toml::Table>().ok()?;
    match fs::read_to_string(user.join(&name)) {
        Ok(text) => merge(&mut table, text.parse().ok()?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    Some(table)
}

/// BatteryProxy's port for each runtime, from `[proxy] port` in its configuration. A runtime
/// whose file is missing or broken is left out, so the panel keeps reading its own port.
pub fn proxy_ports(defaults: &Path, user: &Path) -> BTreeMap<&'static str, u16> {
    crate::RUNTIMES
        .iter()
        .filter_map(|(id, _)| {
            let config = config(defaults, user, id)?;
            let port = config.get("proxy")?.get("port")?.as_integer()?;
            Some((*id, u16::try_from(port).ok()?))
        })
        .collect()
}

/// The engine's command line: the user's own args as they came, then each `[engine]
/// required_args` entry. A flag followed by a value (`"--port", "8081"`) replaces the
/// user's own `--flag x` or `--flag=x`; a bare flag is added only if they did not pass
/// it, either as `--flag`, `--flag=…` or `--no-flag`.
pub fn engine_args(user: &[String], config: &toml::Table) -> Vec<String> {
    let required = config
        .get("engine")
        .and_then(|engine| engine.get("required_args"))
        .and_then(toml::Value::as_array)
        .map(|items| items.iter().filter_map(toml::Value::as_str).map(|item| resolve(item, config)).collect::<Vec<_>>())
        .unwrap_or_default();
    apply_required(user, required)
}

/// `engine_args` with `required_args` already resolved (BatteryProxy lays them on a preset's args).
pub fn apply_required(user: &[String], required: Vec<String>) -> Vec<String> {
    let name = |arg: &str| arg.split_once('=').map_or(arg, |(name, _)| name).to_string();
    let mut args = user.to_vec();
    let mut required = required.into_iter().peekable();
    while let Some(flag) = required.next() {
        if let Some(value) = required.next_if(|next| !next.starts_with('-')) {
            let mut kept = Vec::with_capacity(args.len());
            let mut old = args.into_iter();
            while let Some(arg) = old.next() {
                if arg == flag {
                    old.next(); // its value
                } else if name(&arg) != flag {
                    kept.push(arg);
                }
            }
            args = kept;
            args.extend([flag, value]);
            continue;
        }
        let negated = flag.strip_prefix("--").map(|name| format!("--no-{name}"));
        let given = args.iter().any(|arg| name(arg) == flag || Some(name(arg)) == negated);
        if !given {
            args.push(flag);
        }
    }
    args
}

/// A `required_args` entry with `{section.key}` (e.g. `{upstream.port}`) replaced by
/// that configuration value, so a setting is written in one place only.
fn resolve(item: &str, config: &toml::Table) -> String {
    let Some(key) = item.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')) else {
        return item.to_string();
    };
    let mut parts = key.split('.').peekable();
    let mut table = config;
    while let Some(part) = parts.next() {
        match (table.get(part), parts.peek()) {
            (Some(toml::Value::Table(inner)), Some(_)) => table = inner,
            (Some(toml::Value::String(text)), None) => return text.clone(),
            (Some(toml::Value::Integer(number)), None) => return number.to_string(),
            _ => break,
        }
    }
    item.to_string()
}

/// Whether the merged configuration parses and names this engine.
pub fn config_ok(defaults: &Path, user: &Path, id: &str) -> bool {
    config(defaults, user, id).is_some_and(|table| table.get("id").and_then(toml::Value::as_str) == Some(id))
}

/// Check every engine now: `installed` is the PATH / unit / data-folder scan.
pub fn validate(installed: &HashMap<&'static str, bool>, defaults: &Path, user: &Path) -> Saved {
    let engines = crate::RUNTIMES
        .iter()
        .map(|(id, _)| {
            let config = config_ok(defaults, user, id);
            let check = Check { installed: installed.get(id).copied().unwrap_or(false), config };
            (id.to_string(), check)
        })
        .collect();
    let validated = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
    Saved { validated, engines }
}

pub fn load(path: &Path) -> Option<Saved> {
    let data: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let validated = data["validated"].as_u64()?;
    let engines = data["engines"]
        .as_object()?
        .iter()
        .filter_map(|(id, check)| {
            Some((id.clone(), Check { installed: check["installed"].as_bool()?, config: check["config"].as_bool()? }))
        })
        .collect();
    Some(Saved { validated, engines })
}

/// Write through a temporary file so a crash never leaves half a state file.
pub fn save(path: &Path, saved: &Saved) -> std::io::Result<()> {
    let engines: serde_json::Map<String, Value> = saved
        .engines
        .iter()
        .map(|(id, check)| (id.clone(), json!({"installed": check.installed, "config": check.config})))
        .collect();
    let text = json!({"validated": saved.validated, "engines": engines}).to_string();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A throwaway sysfs tree under the system temp folder, removed on drop.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("battlestation-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Tree(path)
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        /// A DRM card backed by PCI device `pci`, bound to `driver`.
        fn card(&self, index: u32, pci: &str, driver: &str, boot_vga: bool) {
            let device = self.0.join(format!("sys/devices/pci0000:00/{pci}"));
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("class"), "0x030000\n").unwrap();
            fs::write(device.join("boot_vga"), if boot_vga { "1\n" } else { "0\n" }).unwrap();
            let drivers = self.0.join(format!("sys/bus/pci/drivers/{driver}"));
            fs::create_dir_all(&drivers).unwrap();
            let _ = symlink(&drivers, device.join("driver"));
            let card = self.0.join(format!("sys/class/drm/card{index}"));
            fs::create_dir_all(&card).unwrap();
            symlink(&device, card.join("device")).unwrap();
            // The connector and the render node are not cards.
            fs::create_dir_all(self.0.join(format!("sys/class/drm/card{index}-eDP-{index}"))).unwrap();
            fs::create_dir_all(self.0.join(format!("sys/class/drm/renderD{}", 128 + index))).unwrap();
        }

        fn battery(&self) {
            self.write("sys/class/power_supply/BAT0/type", "Battery\n");
            self.write("sys/class/power_supply/AC/type", "Mains\n");
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn optimus_laptop() {
        let tree = Tree::new("optimus");
        tree.card(0, "0000:00:02.0", "i915", true);
        tree.card(1, "0000:01:00.0", "nvidia", false);
        tree.write("sys/class/dmi/id/chassis_type", "10\n");
        tree.battery();
        assert!(detect(&tree.0));
    }

    #[test]
    fn amd_plus_amd_laptop() {
        let tree = Tree::new("amd-amd");
        tree.card(0, "0000:65:00.0", "amdgpu", true);
        tree.card(1, "0000:03:00.0", "amdgpu", false);
        tree.battery(); // no DMI chassis type: the battery decides
        assert!(detect(&tree.0));
    }

    #[test]
    fn desktop_with_two_gpus() {
        let tree = Tree::new("desktop-two");
        tree.card(0, "0000:01:00.0", "nvidia", true);
        tree.card(1, "0000:02:00.0", "nvidia", false);
        tree.write("sys/class/dmi/id/chassis_type", "3\n");
        // A UPS or a wireless mouse can show up as a battery; the chassis wins.
        tree.battery();
        assert!(!detect(&tree.0));
    }

    #[test]
    fn desktop_with_one_gpu() {
        let tree = Tree::new("desktop-one");
        tree.card(0, "0000:01:00.0", "nvidia", true);
        tree.write("sys/class/dmi/id/chassis_type", "3\n");
        assert!(!detect(&tree.0));
    }

    #[test]
    fn laptop_with_one_gpu() {
        let tree = Tree::new("laptop-one");
        tree.card(0, "0000:00:02.0", "i915", true);
        tree.write("sys/class/dmi/id/chassis_type", "9\n");
        tree.battery();
        assert!(!detect(&tree.0));
    }

    #[test]
    fn two_cards_on_one_pci_device_count_once() {
        let tree = Tree::new("same-device");
        tree.card(0, "0000:01:00.0", "amdgpu", true);
        let device = tree.0.join("sys/devices/pci0000:00/0000:01:00.0");
        let second = tree.0.join("sys/class/drm/card1");
        fs::create_dir_all(&second).unwrap();
        symlink(&device, second.join("device")).unwrap();
        tree.write("sys/class/dmi/id/chassis_type", "9\n");
        assert!(!detect(&tree.0));
    }

    #[test]
    fn missing_sysfs_is_not_hybrid() {
        let tree = Tree::new("empty");
        assert!(!detect(&tree.0));
    }

    #[test]
    fn config_check_reads_toml_and_id() {
        let tree = Tree::new("config");
        tree.write("ollama.toml", "id = \"ollama\"\n[proxy]\nport = 11435\n");
        tree.write("vllm.toml", "id = \"ollama\"\n"); // names another engine
        tree.write("lmstudio.toml", "id = \"lmstudio\"\n[proxy\n"); // broken
        let user = tree.0.join("user");
        assert!(config_ok(&tree.0, &user, "ollama"));
        assert!(!config_ok(&tree.0, &user, "vllm"));
        assert!(!config_ok(&tree.0, &user, "lmstudio"));
        assert!(!config_ok(&tree.0, &user, "llamacpp")); // missing file
        tree.write("llama.toml", "id = \"llamacpp\"\n");
        assert!(config_ok(&tree.0, &user, "llamacpp"));
    }

    #[test]
    fn engine_args_add_only_the_missing_required_flags() {
        let config: toml::Table = "[engine]\nrequired_args = [\"--metrics\", \"--slots\"]".parse().unwrap();
        let args = |user: &[&str]| engine_args(&user.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(), &config);
        assert_eq!(args(&[]), ["--metrics", "--slots"]);
        assert_eq!(args(&["-m", "a.gguf", "--metrics"]), ["-m", "a.gguf", "--metrics", "--slots"]);
        assert_eq!(args(&["--no-slots", "--metrics=1"]), ["--no-slots", "--metrics=1"]);
        assert_eq!(engine_args(&["-v".to_string()], &toml::Table::new()), ["-v"]);
    }

    #[test]
    fn engine_args_replace_the_users_value_of_a_required_flag() {
        let config: toml::Table = "[engine]\nrequired_args = [\"--metrics\", \"--port\", \"8081\"]".parse().unwrap();
        let args = |user: &[&str]| engine_args(&user.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(), &config);
        assert_eq!(args(&[]), ["--metrics", "--port", "8081"]);
        assert_eq!(args(&["--port", "8080", "-m", "a.gguf"]), ["-m", "a.gguf", "--metrics", "--port", "8081"]);
        assert_eq!(args(&["--port=8080", "--metrics"]), ["--metrics", "--port", "8081"]);
    }

    #[test]
    fn engine_args_take_placeholders_from_the_configuration() {
        let config: toml::Table = "[upstream]\nport = 8091\n[engine]\nrequired_args = [\"--port\", \"{upstream.port}\", \"--x\", \"{missing.key}\"]".parse().unwrap();
        assert_eq!(
            engine_args(&["--port".to_string(), "8080".to_string()], &config),
            ["--port", "8091", "--x", "{missing.key}"]
        );
    }

    #[test]
    fn user_file_overrides_only_its_keys() {
        let tree = Tree::new("user-config");
        let user = tree.0.join("user");
        tree.write("ollama.toml", "id = \"ollama\"\n[proxy]\nhost = \"127.0.0.1\"\nport = 11435\n");
        tree.write("user/ollama.toml", "[proxy]\nport = 11500\n");
        let table = config(&tree.0, &user, "ollama").unwrap();
        assert_eq!(table["id"].as_str(), Some("ollama"));
        assert_eq!(table["proxy"]["host"].as_str(), Some("127.0.0.1")); // kept from the defaults
        assert_eq!(table["proxy"]["port"].as_integer(), Some(11500));
        tree.write("user/ollama.toml", "[proxy\n"); // a broken user file fails the check
        assert!(!config_ok(&tree.0, &user, "ollama"));
        tree.write("user/vllm.toml", "id = \"vllm\"\n"); // no defaults: nothing to lay it on
        assert!(!config_ok(&tree.0, &user, "vllm"));
    }

    #[test]
    fn proxy_ports_come_from_each_configuration() {
        let tree = Tree::new("proxy-ports");
        let user = tree.0.join("user");
        tree.write("ollama.toml", "id = \"ollama\"\n[proxy]\nport = 9434\n");
        tree.write("llama.toml", "id = \"llamacpp\"\n[proxy]\nport = 9080\n");
        tree.write("user/llama.toml", "[proxy]\nport = 9081\n");
        tree.write("vllm.toml", "id = \"vllm\"\n"); // no [proxy]
        let ports = proxy_ports(&tree.0, &user);
        assert_eq!(ports, BTreeMap::from([("llamacpp", 9081), ("ollama", 9434)]));
    }

    #[test]
    fn saved_state_round_trips() {
        let tree = Tree::new("state");
        let installed = HashMap::from([("ollama", true), ("vllm", true)]);
        tree.write("ollama.toml", "id = \"ollama\"\n");
        let saved = validate(&installed, &tree.0, &tree.0.join("user"));
        let file = tree.0.join("state/battlestation/engines.json");
        save(&file, &saved).unwrap();
        let loaded = load(&file).unwrap();
        assert_eq!(loaded.validated, saved.validated);
        assert_eq!(loaded.engines, saved.engines);
        let available = loaded.available();
        assert!(available["ollama"]); // installed and configured
        assert!(!available["vllm"]); // installed, no settings file
        assert!(!available["lmstudio"]); // not installed
        assert!(load(&tree.0.join("missing.json")).is_none());
    }
}
