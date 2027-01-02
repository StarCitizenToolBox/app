//! What the computer is, which programs run, and values of the registry.

use crate::module::{Caller, Capability, HostError, Module, Op, Risk, Text};
use crate::modules::{only_keys, strings, text};
use serde_json::{Value as Json, json};
use sysinfo::{Disks, ProcessRefreshKind, ProcessesToUpdate};

pub struct System;

impl Module for System {
    fn name(&self) -> &'static str {
        "system"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![
            Capability {
                name: "system.info",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("system_info"))
                },
                risk: |_| Risk::Low,
            },
            Capability {
                name: "system.processes",
                describe: |params| {
                    only_keys(params, &["names"])?;
                    let names = strings(params, "names")?;
                    Ok(Text::new("system_processes").with("names", names.join(", ")))
                },
                risk: |_| Risk::Low,
            },
        ]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "info", needs: Some("system.info") }, Op { name: "processes", needs: Some("system.processes") }]
    }

    fn call(&self, op: &str, _args: &Json, caller: &Caller) -> Result<Json, HostError> {
        if op == "processes" { processes(&caller.grants) } else { info() }
    }
}

fn processes(grants: &[Json]) -> Result<Json, HostError> {
    let bare = |name: &str| name.to_lowercase().trim_end_matches(".exe").to_string();
    let mut system = sysinfo::System::new().map_err(HostError::failed)?;
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let running: Vec<_> = system.processes().values().map(|process| bare(&process.name().to_string_lossy())).collect();
    let names = grants.iter().filter_map(|grant| strings(grant, "names").ok()).flatten();
    let counted = names.map(|name| {
        let wanted = bare(name);
        (name, running.iter().filter(|running| **running == wanted).count())
    });
    Ok(counted.filter(|(_, count)| *count > 0).map(|(name, count)| json!({ "name": name, "count": count })).collect())
}

fn info() -> Result<Json, HostError> {
    let mut system = sysinfo::System::new().map_err(HostError::failed)?;
    system.refresh_memory();
    system.refresh_cpu_all();
    let disks = Disks::new_with_refreshed_list().map_err(HostError::failed)?;
    let disks: Vec<_> = (disks.iter())
        .map(|disk| {
            let kind = match disk.kind() {
                sysinfo::DiskKind::SSD => "ssd",
                sysinfo::DiskKind::HDD => "hdd",
                sysinfo::DiskKind::Unknown(_) => "unknown",
            };
            json!({
                "name": disk.name().to_string_lossy(),
                "mount": disk.mount_point().to_string_lossy(),
                "filesystem": disk.file_system().to_string_lossy(),
                "kind": kind,
                "model": super::drive::model(&disk.name().to_string_lossy(), disk.mount_point()),
                "total": disk.total_space(),
                "free": disk.available_space(),
            })
        })
        .collect();
    let cpu = system.cpus().first().map(|cpu| cpu.brand().trim().to_string()).unwrap_or_default();
    let total = system.total_memory();
    let gpus: Vec<_> = gpus().into_iter().map(|(name, memory)| json!({ "name": name, "memory": memory })).collect();
    Ok(json!({
        "os": sysinfo::System::name().unwrap_or_else(|_| std::env::consts::OS.into()),
        "version": sysinfo::System::long_os_version().unwrap_or_default(),
        "arch": std::env::consts::ARCH,
        "cpu": {
            "name": cpu,
            "cores": sysinfo::System::physical_core_count().unwrap_or_default(),
            "threads": system.cpus().len(),
            "processors": super::cpu::processors(),
        },
        // What the firmware keeps for itself is not missing.
        "memory": { "total": total, "used": system.used_memory(), "installed": installed_memory().unwrap_or(total) },
        "disks": disks,
        "gpus": gpus,
    }))
}

#[cfg(windows)]
fn installed_memory() -> Option<u64> {
    let mut kilobytes = 0;
    // SAFETY: writes one number.
    let known =
        unsafe { windows_sys::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory(&mut kilobytes) };
    (known != 0 && kilobytes > 0).then(|| kilobytes * 1024)
}

#[cfg(not(windows))]
fn installed_memory() -> Option<u64> {
    None
}

/// The graphics cards and their own memory in bytes, as their drivers write
/// it down. WMI only knows it up to 4 GB.
#[cfg(windows)]
fn gpus() -> Vec<(String, Option<u64>)> {
    const CARDS: &str = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
    let Ok(cards) = windows_registry::LOCAL_MACHINE.open(CARDS) else { return Vec::new() };
    let numbers = cards.keys().into_iter().flatten().filter(|key| key.bytes().all(|b| b.is_ascii_digit()));
    let cards = numbers.filter_map(|number| {
        let card = cards.open(number).ok()?;
        let name = card.get_string("DriverDesc").ok().filter(|name| !name.trim().is_empty())?;
        let memory = card.get_value("HardwareInformation.qwMemorySize").ok();
        let memory = memory.and_then(|value| Some(u64::from_le_bytes(value.get(..8)?.try_into().ok()?)));
        Some((name.trim().to_string(), memory.filter(|bytes| *bytes > 0)))
    });
    // Drivers leave the keys of cards that are gone, and of their own screens.
    let (real, other): (Vec<_>, Vec<_>) = cards.partition(|(_, memory)| memory.is_some());
    if real.is_empty() { other } else { real }
}

#[cfg(target_os = "linux")]
fn gpus() -> Vec<(String, Option<u64>)> {
    let read = |path: std::path::PathBuf| Some(std::fs::read_to_string(path).ok()?.trim().to_string());
    let folders = |path: &str| {
        let entries = std::fs::read_dir(path).into_iter().flatten();
        entries.filter_map(|entry| Some(entry.ok()?.path())).collect::<Vec<_>>()
    };
    let nvidia = folders("/proc/driver/nvidia/gpus").into_iter().filter_map(|card| {
        let about = read(card.join("information"))?;
        let name = about.lines().find_map(|line| line.strip_prefix("Model:"))?;
        Some((name.trim().to_string(), None))
    });
    let others = folders("/sys/class/drm").into_iter().filter_map(|card| {
        let number = card.file_name()?.to_str()?.strip_prefix("card")?;
        let maker = match read(card.join("device/vendor"))?.as_str() {
            "0x1002" => "AMD",
            "0x8086" => "Intel",
            _ => return None,
        };
        let device = read(card.join("device/device"))?;
        let memory = read(card.join("device/mem_info_vram_total")).and_then(|bytes| bytes.parse().ok());
        number.bytes().all(|b| b.is_ascii_digit()).then(|| (format!("{maker} ({device})"), memory))
    });
    nvidia.chain(others).collect()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn gpus() -> Vec<(String, Option<u64>)> {
    Vec::new()
}

/// Reading only: changes go through the app's own operations.
pub struct Registry;

impl Module for Registry {
    fn name(&self) -> &'static str {
        "registry"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "registry.read",
            describe: |params| {
                only_keys(params, &["keys"])?;
                let keys = strings(params, "keys")?;
                if let Some(key) = keys.iter().find(|key| split(key).is_none_or(|(_, path)| !path.contains('\\'))) {
                    return Err(format!("bad key {key:?}"));
                }
                Ok(Text::new("registry_read").with("keys", keys.join(", ")))
            },
            risk: |_| Risk::Medium,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "read", needs: Some("registry.read") }]
    }

    fn call(&self, _op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let (key, value) = (text(args, "key")?, text(args, "value")?);
        if !(caller.grants.iter().filter_map(|grant| strings(grant, "keys").ok()).flatten())
            .any(|allowed| is_below(key, allowed))
        {
            return Err(HostError::denied(format!("the manifest doesn't declare {key}")));
        }
        let (root, path) = split(key).ok_or_else(|| HostError::invalid("a key starts with HKCU or HKLM"))?;
        read(root, path, value)
    }
}

/// `HKCU\Software\..` into its root and the rest.
fn split(key: &str) -> Option<(&str, &str)> {
    let (root, path) = key.split_once('\\')?;
    let plain = path.split('\\').all(|part| !part.is_empty());
    (matches!(root, "HKCU" | "HKLM") && plain).then_some((root, path))
}

/// The key itself, or one under it.
fn is_below(key: &str, allowed: &str) -> bool {
    let (key, allowed) = (key.to_lowercase(), allowed.to_lowercase());
    key.strip_prefix(&allowed).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

#[cfg(windows)]
fn read(root: &str, path: &str, value: &str) -> Result<Json, HostError> {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE, Type};
    let root = if root == "HKCU" { CURRENT_USER } else { LOCAL_MACHINE };
    let Ok(key) = root.open(path) else { return Ok(Json::Null) };
    let Ok(found) = key.get_value(value) else { return Ok(Json::Null) };
    Ok(match found.ty() {
        Type::U32 => key.get_u32(value).map(Json::from).unwrap_or_default(),
        Type::U64 => key.get_u64(value).map(Json::from).unwrap_or_default(),
        // One text for each line.
        Type::MultiString => key.get_multi_string(value).map(|lines| lines.join("\n").into()).unwrap_or_default(),
        _ => key.get_string(value).map(Json::from).unwrap_or_default(),
    })
}

#[cfg(not(windows))]
fn read(_root: &str, _path: &str, _value: &str) -> Result<Json, HostError> {
    let kind = crate::module::ErrorKind::Unavailable;
    Err(HostError::new(kind, "there is no registry on this system"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_covers_only_what_is_below_it() {
        let allowed = r"HKCU\Software\Star Citizen";
        assert!(is_below(r"hkcu\software\star citizen\Launcher", allowed));
        assert!(is_below(allowed, allowed));
        assert!(!is_below(r"HKCU\Software\Star Citizen2", allowed));
        assert!(!is_below(r"HKCU\Software", allowed));
        assert!(split("HKCR\\x\\y").is_none());
        assert!(split("HKCU\\\\x").is_none());
    }
}
