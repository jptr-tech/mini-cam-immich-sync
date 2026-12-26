use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::eject::{command_output, current_mount_entries};

#[derive(Default)]
struct State {
    suppressed: HashSet<String>,
    ignored: HashSet<String>,
    mounted_cameras: HashSet<String>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

/// Removable block devices that are safe to consider for auto-mounting.
fn removable_devices() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/block") else {
        return Vec::new();
    };

    let mut disks_with_partitions = HashSet::new();
    let mut all = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
            continue;
        }
        let sys_path = entry.path();
        let is_partition = sys_path.join("partition").exists();
        let disk = if is_partition {
            sys_path
                .canonicalize()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .and_then(|parent| parent.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| name.clone())
        } else {
            name.clone()
        };
        if is_partition {
            disks_with_partitions.insert(disk.clone());
        }
        let removable = read_trimmed(
            &PathBuf::from("/sys/class/block")
                .join(&disk)
                .join("removable"),
        )
        .is_some_and(|value| value == "1");
        if !removable {
            continue;
        }
        all.push((name, is_partition));
    }

    let mut devices: Vec<String> = all
        .into_iter()
        .filter(|(name, is_partition)| {
            let sys_path = PathBuf::from("/sys/class/block").join(name);
            let disk = if *is_partition {
                sys_path
                    .canonicalize()
                    .ok()
                    .and_then(|path| path.parent().map(Path::to_path_buf))
                    .and_then(|parent| parent.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| name.clone())
            } else {
                name.clone()
            };
            *is_partition || !disks_with_partitions.contains(&disk)
        })
        .map(|(name, _)| name)
        .collect();
    devices.sort();
    devices
}

fn mount_map() -> HashMap<String, PathBuf> {
    current_mount_entries()
        .into_iter()
        .map(|entry| (entry.source, entry.mount_point))
        .collect()
}

fn looks_like_camera(root: &Path) -> bool {
    root.join("PHOTO").is_dir() || root.join("VIDEO").is_dir()
}

fn run_udisks(args: &[&str]) -> bool {
    command_output("udisksctl", args)
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn mount_device(device: &str) -> bool {
    run_udisks(&["mount", "-b", device, "--no-user-interaction"])
}

fn unmount_device(device: &str) -> bool {
    run_udisks(&["unmount", "-b", device, "--no-user-interaction"])
}

/// Auto-mounts newly connected removable devices, checks whether they are the
/// mini camera, and leaves non-camera devices unmounted. Devices that were
/// explicitly ejected/unmounted stay suppressed until they are disconnected
/// and reconnected.
pub fn ensure_mounted_camera() {
    let devices = removable_devices();
    let present: HashSet<String> = devices.iter().cloned().collect();

    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    state.suppressed.retain(|device| present.contains(device));
    state.ignored.retain(|device| present.contains(device));
    state
        .mounted_cameras
        .retain(|device| present.contains(device));

    let mounts = mount_map();

    // Track mounted cameras and detect a camera that disappeared from mounts
    // while the device is still connected (e.g. ejected or manually unmounted).
    for device in &devices {
        let source = format!("/dev/{device}");
        if let Some(mount_point) = mounts.get(&source) {
            if looks_like_camera(mount_point) {
                state.suppressed.remove(device);
                state.ignored.remove(device);
                state.mounted_cameras.insert(device.clone());
            }
        } else if state.mounted_cameras.remove(device) {
            state.suppressed.insert(device.clone());
        }
    }

    for device in &devices {
        let source = format!("/dev/{device}");
        if mounts.contains_key(&source)
            || state.suppressed.contains(device)
            || state.ignored.contains(device)
        {
            continue;
        }

        if !mount_device(&source) {
            continue;
        }

        let updated_mounts = mount_map();
        let mount_point = updated_mounts.get(&source).cloned();
        let is_camera = mount_point.as_deref().is_some_and(looks_like_camera);
        if let Some(mount_point) = mount_point {
            if is_camera {
                state.mounted_cameras.insert(device.clone());
                tracing::debug!(
                    device = %device,
                    mount_point = %mount_point.display(),
                    "auto-mounted mini camera"
                );
            } else {
                unmount_device(&source);
                state.ignored.insert(device.clone());
            }
        } else {
            unmount_device(&source);
            state.ignored.insert(device.clone());
        }
    }
}

/// Prevents `device` (e.g. `sda1`) from being auto-mounted again until it
/// disappears and reconnects.
pub fn suppress_device(device: &str) {
    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    state.suppressed.insert(device.to_string());
}

pub fn unsuppress_device(device: &str) {
    let mut state = state().lock().unwrap_or_else(|error| error.into_inner());
    state.suppressed.remove(device);
}
