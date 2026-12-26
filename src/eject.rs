use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MountEntry {
    pub(crate) mount_point: PathBuf,
    pub(crate) source: String,
}

fn decode_mount_path(raw: &str) -> PathBuf {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1].is_ascii_digit()
            && bytes[index + 2].is_ascii_digit()
            && bytes[index + 3].is_ascii_digit()
        {
            let value = (bytes[index + 1] - b'0') * 64
                + (bytes[index + 2] - b'0') * 8
                + (bytes[index + 3] - b'0');
            decoded.push(value);
            index += 4;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    PathBuf::from(String::from_utf8_lossy(&decoded).into_owned())
}

fn parse_mountinfo(contents: &str) -> Vec<MountEntry> {
    let mut entries = Vec::new();
    for line in contents.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        let Some(separator) = fields.iter().skip(6).position(|field| *field == "-") else {
            continue;
        };
        let separator = separator + 6;
        if fields.len() <= separator + 2 {
            continue;
        }
        entries.push(MountEntry {
            mount_point: decode_mount_path(fields[4]),
            source: fields[separator + 2].to_string(),
        });
    }
    entries
}

fn best_mount_for<'a>(root: &Path, entries: &'a [MountEntry]) -> Option<&'a MountEntry> {
    entries
        .iter()
        .filter(|entry| root.starts_with(&entry.mount_point))
        .max_by_key(|entry| entry.mount_point.as_os_str().len())
}

pub(crate) fn current_mount_entries() -> Vec<MountEntry> {
    std::fs::read_to_string("/proc/self/mountinfo")
        .map(|contents| parse_mountinfo(&contents))
        .unwrap_or_default()
}

fn mount_for_path(root: &Path) -> Option<MountEntry> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let entries = current_mount_entries();
    best_mount_for(&root, &entries).cloned()
}

pub(crate) fn device_name_for_root(root: &Path) -> Option<String> {
    let mount = mount_for_path(root)?;
    let name = Path::new(&mount.source).file_name()?.to_str()?;
    Some(name.to_string())
}

fn drive_device(block_device: &str) -> Option<PathBuf> {
    let device = Path::new(block_device);
    let name = device.file_name()?.to_str()?;
    let sys_path = PathBuf::from("/sys/class/block").join(name);
    let canonical = sys_path.canonicalize().ok()?;
    if sys_path.join("partition").exists() {
        let parent = canonical.parent()?.file_name()?.to_str()?;
        Some(PathBuf::from("/dev").join(parent))
    } else {
        Some(device.to_path_buf())
    }
}

fn output_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    format!("command failed with {}", output.status)
}

pub(crate) fn command_output(program: &str, args: &[&str]) -> std::io::Result<Output> {
    if Path::new("/.flatpak-info").exists() {
        let mut all = Vec::with_capacity(args.len() + 2);
        all.push("--host");
        all.push(program);
        all.extend_from_slice(args);
        Command::new("flatpak-spawn").args(all).output()
    } else {
        Command::new(program).args(args).output()
    }
}

fn run_command(
    program: &str,
    args: &[&str],
    fallback_program: Option<(&str, &[&str])>,
) -> Result<(), String> {
    match command_output(program, args) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(output_error(&output)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some((fallback_program, fallback_args)) = fallback_program {
                match command_output(fallback_program, fallback_args) {
                    Ok(output) if output.status.success() => Ok(()),
                    Ok(output) => Err(output_error(&output)),
                    Err(fallback_error) => Err(format!(
                        "could not run {program} or {fallback_program}: {fallback_error}"
                    )),
                }
            } else {
                Err(format!("could not run {program}: {error}"))
            }
        }
        Err(error) => Err(format!("could not run {program}: {error}")),
    }
}

fn unmount(block_device: &str) -> Result<(), String> {
    run_command(
        "udisksctl",
        &["unmount", "-b", block_device, "--no-user-interaction"],
        Some(("umount", &[block_device])),
    )
    .map_err(|error| format!("Could not unmount the camera: {error}"))
}

fn power_off(drive: &Path) -> Result<(), String> {
    let drive = drive.to_string_lossy();
    run_command(
        "udisksctl",
        &["power-off", "-b", drive.as_ref(), "--no-user-interaction"],
        None,
    )
}

/// Unmounts the filesystem containing `root` and powers off its drive if possible.
pub fn eject_camera(root: &Path) -> Result<(), String> {
    let mount = mount_for_path(root)
        .ok_or_else(|| "Could not find the mount point for the camera.".to_string())?;
    if !mount.source.starts_with("/dev/") {
        return Err(format!(
            "The camera is not mounted from a block device ({}).",
            mount.source
        ));
    }

    unmount(&mount.source)?;
    if let Some(drive) = drive_device(&mount.source) {
        if let Err(error) = power_off(&drive) {
            tracing::warn!(
                %error,
                device = %drive.display(),
                "camera unmounted, but the drive could not be powered off"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountinfo_and_decodes_escapes() {
        let contents = concat!(
            "944 54 8:17 / /run/media/covalent/094A-31EB rw,relatime shared:683 - vfat /dev/sdb1 rw,utf8\n",
            "100 54 0:30 / /run/media/covalent/My\\040Card rw shared:1 - exfat /dev/sdc1 rw\n",
            "1 0 0:1 / /proc rw - proc proc rw\n"
        );
        let entries = parse_mountinfo(contents);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0].mount_point,
            Path::new("/run/media/covalent/094A-31EB")
        );
        assert_eq!(entries[0].source, "/dev/sdb1");
        assert_eq!(
            entries[1].mount_point,
            Path::new("/run/media/covalent/My Card")
        );

        let best =
            best_mount_for(Path::new("/run/media/covalent/094A-31EB/PHOTO"), &entries).unwrap();
        assert_eq!(best.source, "/dev/sdb1");
    }

    #[test]
    fn picks_the_longest_matching_mount() {
        let entries = vec![
            MountEntry {
                mount_point: PathBuf::from("/run/media"),
                source: "/dev/root".into(),
            },
            MountEntry {
                mount_point: PathBuf::from("/run/media/covalent/094A-31EB"),
                source: "/dev/sdb1".into(),
            },
        ];
        let best = best_mount_for(
            Path::new("/run/media/covalent/094A-31EB/VIDEO/a.avi"),
            &entries,
        )
        .unwrap();
        assert_eq!(best.source, "/dev/sdb1");
        assert!(best_mount_for(Path::new("/run/media/covalent/other"), &entries).is_some());
    }
}
