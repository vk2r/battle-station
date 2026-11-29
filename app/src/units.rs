//! User services that BatteryProxy takes over: a runtime the user's own `systemd --user` unit
//! keeps running (for example `llama-router.service`). While BatteryProxy is on it disables and
//! stops the unit and starts it again on the next model call; turning BatteryProxy off puts it
//! back as it was. Services of the system (`system.slice`) are never touched: that needs root.
//!
//! What was taken lives in `$XDG_STATE_HOME/battlestation/units.json` (never in the user's TOML),
//! so a BatteryProxy that dies or restarts resumes from it and never leaves a unit disabled with
//! nobody to start it. `engine restore` puts the units back by hand.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::{hybrid, procs, runtimes};

const TIMEOUT: Duration = Duration::from_secs(15);

/// A unit taken over, with how it was before.
#[derive(Debug, PartialEq, Clone)]
pub struct Taken {
    pub unit: String,
    pub enabled: bool,
    pub active: bool,
}

pub type Units = BTreeMap<String, Taken>;

pub fn state_path() -> PathBuf {
    hybrid::state_file().with_file_name("units.json")
}

pub fn load(path: &Path) -> Units {
    let Ok(text) = std::fs::read_to_string(path) else { return Units::new() };
    let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&text) else { return Units::new() };
    entries
        .iter()
        .filter_map(|(id, entry)| {
            let unit = entry["unit"].as_str().filter(|unit| valid(unit))?;
            let taken = Taken {
                unit: unit.to_string(),
                enabled: entry["enabled"].as_bool().unwrap_or(false),
                active: entry["active"].as_bool().unwrap_or(false),
            };
            Some((id.clone(), taken))
        })
        .collect()
}

/// Saved through a temporary file, so a crash never leaves half a record. An empty set deletes it.
pub fn save(path: &Path, units: &Units) {
    if units.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let entries: serde_json::Map<String, Value> = units
        .iter()
        .map(|(id, taken)| (id.clone(), json!({"unit": taken.unit, "enabled": taken.enabled, "active": taken.active})))
        .collect();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let temporary = path.with_extension("tmp");
    if std::fs::write(&temporary, Value::Object(entries).to_string()).is_ok() {
        let _ = std::fs::rename(&temporary, path);
    }
}

/// A unit name that is safe to pass to systemctl: no option, no path.
fn valid(unit: &str) -> bool {
    unit.ends_with(".service")
        && !unit.starts_with(['-', '.'])
        && unit.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.@:\\".contains(ch))
}

/// The user service whose cgroup holds the process: `0::/user.slice/user-1000.slice/user@1000.service/
/// app.slice/llama-router.service` is `llama-router.service`. A system service, a scope (a program
/// started from a terminal or launcher) or the session itself is `None`.
pub fn user_service(cgroup: &str, uid: u32) -> Option<String> {
    let manager = format!("user@{uid}.service");
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let mut parts = path.split('/').skip_while(|part| *part != manager);
    parts.next()?;
    parts.find(|part| part.ends_with(".service")).filter(|unit| valid(unit)).map(String::from)
}

fn systemctl(args: &[&str]) -> String {
    let mut command = Command::new("systemctl");
    command.arg("--user").args(args);
    runtimes::run_output(&mut command, TIMEOUT).unwrap_or_default().trim().to_string()
}

fn ok(args: &[&str]) -> bool {
    let mut command = Command::new("systemctl");
    command.arg("--user").args(args);
    runtimes::run_status(&mut command, TIMEOUT)
}

/// The user unit that runs whatever listens on `port`, if it is one BatteryProxy may take: a real
/// unit file (enabled or disabled, not transient or static) of the user's own manager.
fn owner(id: &'static str, port: u16) -> Option<Taken> {
    let listener = procs::listeners_by_port(&BTreeMap::from([(id, port)])).remove(id)?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let unit = user_service(&procs::read(&format!("/proc/{listener}/cgroup")), uid)?;
    let enabled = match systemctl(&["is-enabled", &unit]).as_str() {
        "enabled" => true,
        "disabled" => false,
        _ => return None,
    };
    let active = systemctl(&["is-active", &unit]) == "active";
    Some(Taken { unit, enabled, active })
}

/// Take over the user service behind `id`'s upstream `port`, saving how it was first.
pub fn take(id: &'static str, port: u16, units: &mut Units, path: &Path) -> Option<String> {
    let taken = owner(id, port)?;
    units.insert(id.to_string(), taken.clone());
    save(path, units);
    ok(&["disable", &taken.unit]);
    ok(&["stop", &taken.unit]);
    Some(taken.unit)
}

/// A unit already taken (BatteryProxy restarted): make sure it is still disabled; it is left as it
/// is otherwise, the idle time stops it.
pub fn keep(taken: &Taken) {
    keep_disabled(&taken.unit);
}

/// Disable `unit` again if someone enabled it meanwhile (an updater, say). Never `mask`.
/// Returns whether it had to.
pub fn keep_disabled(unit: &str) -> bool {
    let enabled = systemctl(&["is-enabled", unit]) == "enabled";
    if enabled {
        ok(&["disable", unit]);
    }
    enabled
}

/// Put one unit back as it was before.
pub fn put_back(taken: &Taken) {
    if taken.enabled {
        ok(&["enable", &taken.unit]);
    }
    let active = systemctl(&["is-active", &taken.unit]) == "active";
    if taken.active && !active {
        ok(&["start", &taken.unit]);
    } else if !taken.active && active {
        ok(&["stop", &taken.unit]);
    }
}

/// Put every unit back and forget them. Turning BatteryProxy off, or `engine restore`.
pub fn restore_all(path: &Path) {
    let units = load(path);
    for (id, taken) in &units {
        put_back(taken);
        eprintln!("{id}: {} restored (enabled {}, active {})", taken.unit, taken.enabled, taken.active);
    }
    save(path, &Units::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/llama-router.service\n";

    #[test]
    fn finds_the_user_service() {
        assert_eq!(user_service(USER, 1000).as_deref(), Some("llama-router.service"));
        // Another user's manager, a scope, the session and a system service are not ours to take.
        assert_eq!(user_service(USER, 1001), None);
        assert_eq!(
            user_service("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-foot-1.scope\n", 1000),
            None
        );
        assert_eq!(user_service("0::/user.slice/user-1000.slice/session-2.scope\n", 1000), None);
        assert_eq!(user_service("0::/system.slice/ollama.service\n", 1000), None);
        assert_eq!(user_service("", 1000), None);
        // A process in a sub-group of the service still belongs to it.
        let nested = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/llama-router.service/workers\n";
        assert_eq!(user_service(nested, 1000).as_deref(), Some("llama-router.service"));
        assert_eq!(user_service("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n", 1000), None);
    }

    #[test]
    fn unit_names_cannot_be_options() {
        assert!(valid("llama-router.service"));
        assert!(valid("app-a\\x2db@x.service"));
        assert!(!valid("--now.service"));
        assert!(!valid("a b.service"));
        assert!(!valid("llama-router.timer"));
    }

    #[test]
    fn saves_and_loads_what_was_taken() {
        let dir = std::env::temp_dir().join(format!("bs-units-{}", std::process::id()));
        let path = dir.join("units.json");
        let mut units = Units::new();
        assert!(load(&path).is_empty());
        units.insert("llamacpp".into(), Taken { unit: "llama-router.service".into(), enabled: true, active: false });
        save(&path, &units);
        assert_eq!(load(&path), units);
        // A bad unit name or a broken file is ignored, never passed on to systemctl.
        std::fs::write(&path, r#"{"a":{"unit":"--x.service","enabled":true},"b":{"unit":"ok.service"}}"#).unwrap();
        assert_eq!(load(&path).keys().collect::<Vec<_>>(), ["b"]);
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_empty());
        save(&path, &Units::new());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
