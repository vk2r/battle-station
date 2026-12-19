//! GPU metrics through all-smi (NVIDIA via NVML, AMD via liball_smi_amd.so, Intel via i915/xe).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use all_smi::device::readers::{amd::AmdGpuReader, intel_gpu_linux::IntelGpuReader, nvidia::NvidiaGpuReader};
use all_smi::device::{GpuInfo, GpuReader, get_gpu_readers, has_intel_gpu};
use regex::Regex;
use serde_json::{Value, json};

use crate::procs::{pids, read};

/// How long a managed NVIDIA card may stay awake, with nothing of ours using
/// it, before the monitor opens it anyway (a system service may be using it).
const STRANGER_GRACE: Duration = Duration::from_secs(30);

pub struct Gpu {
    /// One per driver; `None` while the managed NVIDIA reader is closed.
    readers: Vec<Option<Box<dyn GpuReader>>>,
    /// Every GPU this machine has, largest memory first.
    devices: Vec<Device>,
    /// The GPU this monitor follows: an index into `devices`.
    selected: Option<usize>,
    /// Hybrid laptop: the NVIDIA card runtime-suspends when idle.
    managed: Option<Managed>,
}

/// An NVIDIA card with runtime power management. NVML keeps /dev/nvidia* open,
/// which keeps the card awake, so its reader is open only while something else
/// already uses the card; otherwise the card shows as asleep, read from sysfs.
struct Managed {
    /// Its reader's index in `readers`.
    reader: usize,
    /// PCI slots of its cards.
    slots: Vec<String>,
    /// Since when a card has been awake with the reader closed.
    awake_since: Option<Instant>,
    /// Processes that had a card open while it slept or before the engine
    /// started (a compositor): having it open does not mean they use it.
    bystanders: HashSet<String>,
    /// When `bystanders` was last read.
    learned: Option<Instant>,
}

impl Managed {
    fn asleep(&self) -> bool {
        self.slots.iter().all(|slot| asleep(slot))
    }

    /// Reads the bystanders from the sleeping cards, once per grace period.
    fn learn(&mut self) {
        if self.learned.is_none_or(|at| at.elapsed() >= STRANGER_GRACE) {
            self.bystanders = holders();
            self.learned = Some(Instant::now());
        }
    }

    /// A process other than the bystanders has a card open.
    fn newcomer(&mut self, holders: &HashSet<String>) -> bool {
        self.bystanders.retain(|pid| holders.contains(pid));
        holders.iter().any(|pid| !self.bystanders.contains(pid))
    }
}

/// One GPU: where to read it and the id the panel selects it by.
struct Device {
    /// Reader (driver) and the device's position in its listing; both are
    /// stable while the engine runs, so they address the device without
    /// relying on the uuid, which some drivers leave empty.
    reader: usize,
    index: usize,
    name: String,
    /// The uuid all-smi reports, used to attribute per-process memory.
    uuid: String,
    /// The id handed to the panel and back through `--gpu`: the all-smi uuid,
    /// or the PCI slot when the driver has no uuid.
    id: String,
    vendor: &'static str,
    total_memory: u64,
    /// PCI slot, when the driver reports one.
    slot: Option<String>,
    /// PCI slot of the DRM card behind this GPU, for AMD spilled-memory accounting.
    drm_slot: Option<String>,
}

impl Device {
    fn from_info(reader: usize, index: usize, info: &GpuInfo) -> Self {
        let vendor = vendor_of(&info.name);
        let slot = pci_slot(info);
        Device {
            reader,
            index,
            name: info.name.clone(),
            uuid: info.uuid.clone(),
            id: if info.uuid.is_empty() {
                slot.clone().unwrap_or_else(|| format!("{reader}:{index}"))
            } else {
                info.uuid.clone()
            },
            vendor,
            total_memory: info.total_memory,
            // amdgpu evicts buffers to system RAM when VRAM runs full;
            // other drivers do not, so only AMD cards need a DRM slot.
            drm_slot: if vendor == "amd" { slot.as_deref().and_then(drm_slot) } else { None },
            slot,
        }
    }
}

fn vendor_of(name: &str) -> &'static str {
    let name = name.to_lowercase();
    if name.contains("nvidia") {
        "nvidia"
    } else if name.contains("amd") || name.contains("radeon") || name.contains("advanced micro") {
        "amd"
    } else if name.contains("intel") {
        "intel"
    } else {
        ""
    }
}

/// The brand colour of a vendor, sent to the QML for the load ring and the bar
/// meters: NVIDIA green, AMD red, Intel blue; none for anything else.
fn color_of(vendor: &str) -> Option<&'static str> {
    match vendor {
        "nvidia" => Some("#76b900"),
        "amd" => Some("#ed1c24"),
        "intel" => Some("#0071c5"),
        _ => None,
    }
}

impl Gpu {
    pub fn new(preferred: Option<&str>) -> Self {
        let slots: Vec<String> = pci_displays("0x10de").into_iter().filter(|slot| runtime_pm(slot)).collect();
        let mut devices: Vec<Device> = Vec::new();
        let (readers, managed) = if slots.is_empty() {
            (get_gpu_readers().into_iter().map(Some).collect::<Vec<_>>(), None)
        } else {
            // Never lspci (all-smi's detection): reading a card's PCI config wakes it.
            let mut readers: Vec<Option<Box<dyn GpuReader>>> = vec![None];
            if !pci_displays("0x1002").is_empty() {
                match AmdGpuReader::try_new() {
                    Ok(reader) => readers.push(Some(Box::new(reader))),
                    Err(error) => eprintln!("AMD backend unavailable: {error}"),
                }
            }
            if has_intel_gpu() {
                readers.push(Some(Box::new(IntelGpuReader::new())));
            }
            // The closed NVIDIA cards, as last seen awake.
            let known = load_known();
            for (index, slot) in slots.iter().enumerate() {
                let seen = known.iter().find(|card| card["slot"].as_str() == Some(slot));
                let field = |key: &str| seen.and_then(|card| card[key].as_str()).unwrap_or_default().to_string();
                let uuid = field("uuid");
                devices.push(Device {
                    reader: 0,
                    index,
                    name: Some(field("name")).filter(|name| !name.is_empty()).unwrap_or_else(|| "NVIDIA GPU".into()),
                    id: if uuid.is_empty() { slot.clone() } else { uuid.clone() },
                    uuid,
                    vendor: "nvidia",
                    total_memory: seen.and_then(|card| card["total_memory"].as_u64()).unwrap_or(0),
                    slot: Some(slot.clone()),
                    drm_slot: None,
                });
            }
            (readers, Some(Managed { reader: 0, slots, awake_since: None, bystanders: holders(), learned: None }))
        };
        for (reader, gpu_reader) in readers.iter().enumerate() {
            let Some(gpu_reader) = gpu_reader else { continue };
            for (index, info) in gpu_reader.get_gpu_info().iter().enumerate() {
                devices.push(Device::from_info(reader, index, info));
            }
        }
        // Largest memory first: the auto pick skips an iGPU next to the discrete
        // GPU. A managed NVIDIA card never seen awake has no size yet, but is the dGPU.
        devices.sort_by_key(|device| {
            let unknown_dgpu =
                managed.as_ref().is_some_and(|managed| device.reader == managed.reader) && device.total_memory == 0;
            std::cmp::Reverse(if unknown_dgpu { u64::MAX } else { device.total_memory })
        });
        // The card the panel picked, or the one with the largest memory.
        let selected = preferred
            .and_then(|id| devices.iter().position(|device| device.id == id))
            .or_else(|| (!devices.is_empty()).then_some(0));
        let mut gpu = Gpu { readers, devices, selected, managed };
        // Found awake: a model may already be loaded. The refresh closes it again if not.
        if gpu.managed.as_ref().is_some_and(|managed| !managed.bystanders.is_empty() && !managed.asleep()) {
            gpu.open_managed();
        }
        gpu.refresh();
        gpu
    }

    /// Opens or closes the managed NVIDIA reader, once per snapshot: open while
    /// another process uses the card, closed when nothing does, so it can suspend.
    pub fn refresh(&mut self) {
        let Some(managed) = self.managed.as_mut() else { return };
        let slot = managed.reader;
        match &self.readers[slot] {
            Some(reader) => {
                let me = std::process::id();
                let (processes, _) = reader.get_gpu_processes();
                let used = processes.iter().any(|process| process.pid != me && process.used_memory > 0);
                if !used && !managed.newcomer(&holders()) {
                    self.readers[slot] = None;
                    managed.awake_since = None;
                }
            }
            None => {
                if managed.asleep() {
                    managed.awake_since = None;
                    managed.learn();
                    return;
                }
                managed.learned = None;
                let since = *managed.awake_since.get_or_insert_with(Instant::now);
                if managed.newcomer(&holders()) || since.elapsed() >= STRANGER_GRACE {
                    managed.awake_since = None;
                    self.open_managed();
                }
            }
        }
    }

    /// Opens the managed NVIDIA reader and fills in its cards from NVML.
    fn open_managed(&mut self) {
        let Some((slot, slots)) = self.managed.as_ref().map(|managed| (managed.reader, managed.slots.clone())) else {
            return;
        };
        let reader: Box<dyn GpuReader> = Box::new(NvidiaGpuReader::new());
        let infos = reader.get_gpu_info();
        if infos.is_empty() {
            return; // NVML failed; try again on a later snapshot
        }
        let mut known = Vec::new();
        for (index, info) in infos.iter().enumerate() {
            let mut fresh = Device::from_info(slot, index, info);
            // all-smi reports no PCI slot for NVIDIA; NVML lists cards in PCI order.
            fresh.slot = fresh.slot.or_else(|| slots.get(index).cloned());
            if let Some(sysfs) =
                slots.iter().find(|known| Some(canonical_slot(known)) == fresh.slot.as_deref().map(canonical_slot))
            {
                known.push(
                    json!({ "slot": sysfs, "name": info.name, "uuid": info.uuid, "total_memory": info.total_memory }),
                );
            }
            let same = |device: &Device| {
                device.reader == slot
                    && device.slot.as_deref().map(canonical_slot) == fresh.slot.as_deref().map(canonical_slot)
            };
            match self.devices.iter_mut().find(|device| same(device)) {
                Some(device) => *device = fresh,
                None => self.devices.push(fresh),
            }
        }
        save_known(known);
        self.readers[slot] = Some(reader);
    }

    fn selected(&self) -> Option<&Device> {
        self.selected.and_then(|index| self.devices.get(index))
    }

    fn reader(&self, device: &Device) -> Option<&dyn GpuReader> {
        self.readers.get(device.reader)?.as_deref()
    }

    fn info(&self) -> Option<GpuInfo> {
        let device = self.selected()?;
        self.reader(device)?.get_gpu_info().into_iter().nth(device.index)
    }

    pub fn stats(&self) -> Option<Value> {
        let Some(info) = self.info() else { return self.closed_stats() };
        let vendor = vendor_of(&info.name);
        // all-smi reads AMD load from gpu_metrics, whose APU tables (v2.x) count
        // in hundredths of a percent, so an iGPU always shows 100 %; amdgpu's
        // own busy counter is right on every card. Socket power has the same
        // problem (watts on APUs, divided by 1000 as if milliwatts), so it
        // comes from amdgpu's hwmon sensor too.
        let amd_slot = (vendor == "amd").then(|| pci_slot(&info)).flatten();
        let busy = amd_slot.as_deref().and_then(amd_busy);
        let power = amd_slot.as_deref().and_then(amd_power);
        Some(json!({
            "vendor": vendor,
            "color": color_of(vendor),
            "vram_used": info.used_memory,
            "vram_total": info.total_memory,
            "busy": busy.unwrap_or(info.utilization),
            // 0 °C means the driver reported nothing.
            "temp": (info.temperature > 0).then_some(info.temperature),
            "power": power.unwrap_or(info.power_consumption),
            "slot": pci_slot(&info).unwrap_or_default(),
        }))
    }

    /// The followed card while its managed reader is closed: idle, from sysfs.
    fn closed_stats(&self) -> Option<Value> {
        let device = self.selected()?;
        let managed = self.managed.as_ref().filter(|managed| managed.reader == device.reader)?;
        let slot = device.slot.clone().unwrap_or_default();
        // NVML names it 00000000:01:00.0 once seen awake, sysfs 0000:01:00.0.
        let sysfs = managed.slots.iter().find(|known| canonical_slot(known) == canonical_slot(&slot));
        Some(json!({
            "vendor": "nvidia",
            "color": color_of("nvidia"),
            "vram_used": 0,
            "vram_total": device.total_memory,
            "busy": 0,
            "temp": null,
            "power": null,
            "slot": slot,
            // Runtime-suspended: the panel shows it asleep rather than idle.
            "asleep": sysfs.is_some_and(|sysfs| asleep(sysfs)),
        }))
    }

    /// The GPUs on this machine, for the panel's settings selector.
    pub fn list(&self) -> Value {
        json!(
            self.devices
                .iter()
                .map(|device| json!({
                    "id": device.id,
                    "name": device.name,
                    "vendor": device.vendor,
                    "vram_total": device.total_memory,
                }))
                .collect::<Vec<_>>()
        )
    }

    /// GPU memory per process on the selected GPU, in bytes.
    pub fn process_vram(&self) -> HashMap<String, u64> {
        let mut usage = HashMap::new();
        let Some(device) = self.selected() else { return usage };
        let Some(reader) = self.reader(device) else { return usage };
        let (processes, _) = reader.get_gpu_processes();
        for process in
            processes.iter().filter(|process| process.device_uuid == device.uuid || process.device_uuid.is_empty())
        {
            *usage.entry(process.pid.to_string()).or_insert(0) += process.used_memory;
        }
        usage
    }
    /// Bytes of `pid`'s GPU memory that amdgpu moved to system RAM, on the GPU
    /// this monitor follows.
    pub fn spilled(&self, pid: &str) -> u64 {
        let Some(slot) = self.selected().and_then(|device| device.drm_slot.as_deref()) else { return 0 };
        spilled(pid, slot)
    }
}

// --- Runtime power management (hybrid laptops) ------------------------------------
//
// sysfs attributes under /sys/bus/pci/devices are read without waking a card;
// its PCI config space, NVML and /dev/nvidia* are not.

/// PCI slots of the display controllers (class 0x03xxxx) of a vendor, from sysfs.
fn pci_displays(vendor: &str) -> Vec<String> {
    let mut slots: Vec<String> = fs::read_dir("/sys/bus/pci/devices")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            read(&path.join("vendor").to_string_lossy()).trim() == vendor
                && read(&path.join("class").to_string_lossy()).trim().starts_with("0x03")
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    slots.sort();
    slots
}

/// The kernel may suspend the card when idle (power/control = auto).
fn runtime_pm(slot: &str) -> bool {
    read(&format!("/sys/bus/pci/devices/{slot}/power/control")).trim() == "auto"
}

fn asleep(slot: &str) -> bool {
    matches!(read(&format!("/sys/bus/pci/devices/{slot}/power/runtime_status")).trim(), "suspended" | "suspending")
}

/// The other processes of this user that have an NVIDIA card open (/dev/nvidia0, …).
fn holders() -> HashSet<String> {
    let me = std::process::id().to_string();
    pids()
        .filter(|pid| *pid != me)
        .filter(|pid| {
            fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten().any(|fd| {
                fs::read_link(fd.path()).is_ok_and(|target| {
                    target
                        .to_str()
                        .and_then(|target| target.strip_prefix("/dev/nvidia"))
                        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
                })
            })
        })
        .collect()
}

/// `$XDG_CACHE_HOME/battlestation/nvidia.json` (default `~/.cache`): the managed
/// NVIDIA cards as last seen awake, to name them while they sleep.
fn known_path() -> Option<PathBuf> {
    let base = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var("HOME").ok().map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("battlestation/nvidia.json"))
}

fn load_known() -> Vec<Value> {
    let Some(path) = known_path() else { return Vec::new() };
    serde_json::from_slice::<Value>(&fs::read(path).unwrap_or_default())
        .ok()
        .and_then(|cards| cards.as_array().cloned())
        .unwrap_or_default()
}

fn save_known(cards: Vec<Value>) {
    let Some(path) = known_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, Value::from(cards).to_string());
}

/// The PCI slot an all-smi reader reports in its details, if any.
fn pci_slot(info: &GpuInfo) -> Option<String> {
    ["PCI Bus ID", "PCI Bus"].iter().find_map(|key| info.detail.get(*key)).cloned().filter(|slot| !slot.is_empty())
}

/// GPU load in percent from amdgpu's sysfs counter, for the card at a PCI slot
/// as all-smi's AMD reader names it (0000:04:00.0).
fn amd_busy(slot: &str) -> Option<f64> {
    let busy = read(&format!("/sys/bus/pci/devices/{slot}/gpu_busy_percent")).trim().parse::<f64>().ok()?;
    Some(busy.clamp(0.0, 100.0))
}

/// Power draw in watts from amdgpu's hwmon sensor (microwatts), for the card at
/// a PCI slot: the average where the card has one, else the current reading.
/// On an APU this is the whole package (PPT), as the GPU has no sensor of its own.
fn amd_power(slot: &str) -> Option<f64> {
    let hwmon = fs::read_dir(format!("/sys/bus/pci/devices/{slot}/hwmon")).ok()?.flatten().next()?.path();
    ["power1_average", "power1_input"].iter().find_map(|file| {
        let microwatts = read(&hwmon.join(file).to_string_lossy()).trim().parse::<u64>().ok()?;
        Some(microwatts as f64 / 1_000_000.0)
    })
}

/// The DRM card behind an all-smi PCI slot. DRM names slots like 0000:0b:00.0
/// and NVML like 00000000:0B:00.0, so they are compared without leading zeros;
/// when nothing matches, the largest AMD card wins (the old auto pick).
fn drm_slot(slot: &str) -> Option<String> {
    let cards = amd_drm_slots();
    let want = canonical_slot(slot);
    cards
        .iter()
        .find(|(known, _)| canonical_slot(known) == want)
        .or_else(|| cards.iter().find(|(known, _)| canonical_slot(known).ends_with(&want)))
        .or_else(|| cards.first())
        .map(|(known, _)| known.clone())
}

/// PCI slot in one comparable form: lowercase, each colon segment without leading zeros.
fn canonical_slot(slot: &str) -> String {
    slot.trim().to_lowercase().split(':').map(|part| part.trim_start_matches('0')).collect::<Vec<_>>().join(":")
}

/// PCI slot and VRAM size of every DRM card that reports VRAM (i.e. AMD), largest first.
fn amd_drm_slots() -> &'static Vec<(String, u64)> {
    static SLOTS: OnceLock<Vec<(String, u64)>> = OnceLock::new();
    SLOTS.get_or_init(|| {
        let mut cards: HashMap<String, u64> = HashMap::new();
        if let Ok(entries) = fs::read_dir("/sys/class/drm") {
            for entry in entries.flatten() {
                let device = entry.path().join("device");
                let Ok(size) = read(&device.join("mem_info_vram_total").to_string_lossy()).trim().parse::<u64>() else {
                    continue;
                };
                let uevent = read(&device.join("uevent").to_string_lossy());
                if let Some(slot) = uevent.lines().find_map(|line| line.strip_prefix("PCI_SLOT_NAME=")) {
                    // Connectors and render nodes share the card's device dir.
                    cards.insert(slot.trim().to_string(), size);
                }
            }
        }
        let mut slots: Vec<(String, u64)> = cards.into_iter().collect();
        slots.sort_by_key(|a| std::cmp::Reverse(a.1));
        slots
    })
}

// --- Spilled memory (amdgpu) ----------------------------------------------------
//
// all-smi reports what a process holds on the GPU. amdgpu also evicts buffers to
// system RAM when VRAM runs full; its DRM fdinfo tells what was requested
// (`amd-requested-vram`) and what is really resident (`drm-resident-vram`).
// Other drivers do not expose both, so they never report spilled memory.

fn kib(info: &str, keys: &[&str]) -> u64 {
    static FIELD: OnceLock<Regex> = OnceLock::new();
    let field = FIELD.get_or_init(|| Regex::new(r"(?m)^([\w-]+):\s*(\d+)\s*KiB").unwrap());
    let values: HashMap<&str, u64> = field
        .captures_iter(info)
        .filter_map(|caps| Some((caps.get(1)?.as_str(), caps[2].parse::<u64>().ok()?)))
        .collect();
    keys.iter().find_map(|key| values.get(key)).map_or(0, |value| value * 1024)
}

/// Bytes of `pid`'s GPU memory that amdgpu moved to system RAM on the DRM card
/// with the given PCI slot, one entry per DRM client.
fn spilled(pid: &str, slot: &str) -> u64 {
    let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else { return 0 };
    let mut clients: HashMap<String, u64> = HashMap::new();
    for fd in fds.flatten() {
        let is_drm = fs::read_link(fd.path()).is_ok_and(|target| target.starts_with("/dev/dri/"));
        if !is_drm {
            continue;
        }
        let info = read(&format!("/proc/{pid}/fdinfo/{}", fd.file_name().to_string_lossy()));
        let client = info.lines().find_map(|line| line.strip_prefix("drm-client-id:")).map(str::trim);
        let other_gpu = info.contains("drm-pdev:") && !info.contains(&format!("drm-pdev:\t{slot}"));
        let (Some(client), false) = (client, other_gpu) else { continue };
        let resident = kib(&info, &["drm-resident-vram", "drm-memory-vram"]);
        let requested = resident.max(kib(&info, &["amd-requested-vram", "drm-total-vram", "drm-memory-vram"]));
        clients.insert(client.to_string(), requested - resident);
    }
    clients.values().sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pids(pids: &[&str]) -> HashSet<String> {
        pids.iter().map(|pid| pid.to_string()).collect()
    }

    fn managed(bystanders: &[&str]) -> Managed {
        Managed { reader: 0, slots: Vec::new(), awake_since: None, bystanders: pids(bystanders), learned: None }
    }

    #[test]
    fn a_bystander_holding_the_card_is_not_a_newcomer() {
        let mut managed = managed(&["1487"]);
        assert!(!managed.newcomer(&pids(&["1487"])));
        assert!(!managed.newcomer(&pids(&[])));
    }

    #[test]
    fn a_process_that_opens_the_card_later_is_a_newcomer() {
        let mut managed = managed(&["1487"]);
        assert!(managed.newcomer(&pids(&["1487", "9000"])));
        assert!(managed.newcomer(&pids(&["1487", "9000"])));
    }

    #[test]
    fn a_bystander_that_let_go_is_forgotten() {
        let mut managed = managed(&["1487", "2000"]);
        assert!(!managed.newcomer(&pids(&["1487"])));
        assert!(managed.newcomer(&pids(&["1487", "2000"])));
    }
}
