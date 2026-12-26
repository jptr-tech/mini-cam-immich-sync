use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::media::RecordedTime;

static QSV_FAILED: AtomicBool = AtomicBool::new(false);
static VAAPI_FAILED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    QuickSync,
    Vaapi,
    X265,
}

impl Encoder {
    pub fn label(self) -> &'static str {
        match self {
            Self::QuickSync => "Intel QuickSync (hevc_qsv)",
            Self::Vaapi => "Intel VAAPI (hevc_vaapi)",
            Self::X265 => "libx265",
        }
    }
}

fn is_intel_cpu() -> bool {
    std::fs::read_to_string("/proc/cpuinfo")
        .map(|contents| contents.contains("GenuineIntel"))
        .unwrap_or(false)
}

fn ffmpeg_args(source: &Path, output: &Path, encoder: Encoder, created_at: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-hide_banner", "-loglevel", "error", "-y", "-i"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(source.as_os_str().to_os_string());
    args.extend(
        ["-map", "0:v:0", "-map", "0:a?"]
            .into_iter()
            .map(OsString::from),
    );

    match encoder {
        Encoder::QuickSync => {
            args.extend(
                [
                    "-c:v",
                    "hevc_qsv",
                    "-preset",
                    "medium",
                    "-global_quality",
                    "26",
                    "-pix_fmt",
                    "yuv420p",
                ]
                .into_iter()
                .map(OsString::from),
            );
        }
        Encoder::Vaapi => {
            args.extend(
                [
                    "-vaapi_device",
                    "/dev/dri/renderD128",
                    "-vf",
                    "format=nv12,hwupload",
                    "-c:v",
                    "hevc_vaapi",
                    "-qp",
                    "26",
                ]
                .into_iter()
                .map(OsString::from),
            );
        }
        Encoder::X265 => {
            args.extend(
                [
                    "-c:v",
                    "libx265",
                    "-preset",
                    "medium",
                    "-crf",
                    "26",
                    "-x265-params",
                    "log-level=error",
                    "-pix_fmt",
                    "yuv420p",
                ]
                .into_iter()
                .map(OsString::from),
            );
        }
    }

    args.extend(
        [
            "-tag:v",
            "hvc1",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
            "-metadata",
        ]
        .into_iter()
        .map(OsString::from),
    );
    args.push(OsString::from(format!("creation_time={created_at}")));
    args.push(output.as_os_str().to_os_string());
    args
}

fn command_error(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let message = if !stderr.is_empty() { stderr } else { stdout };
    let message = message.trim();
    if message.is_empty() {
        format!("ffmpeg exited with {}", output.status)
    } else if message.len() > 500 {
        format!("…{}", &message[message.len() - 500..])
    } else {
        message.to_string()
    }
}

fn run_ffmpeg(program: &OsString, args: &[OsString], output_path: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(output_path);
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("could not run ffmpeg: {error}"))?;
    if !output.status.success() {
        let _ = std::fs::remove_file(output_path);
        return Err(command_error(&output));
    }
    match std::fs::metadata(output_path) {
        Ok(metadata) if metadata.len() > 0 => Ok(()),
        _ => {
            let _ = std::fs::remove_file(output_path);
            Err("ffmpeg finished without producing an output file".into())
        }
    }
}

/// Re-encodes `source` to an H.265/HEVC MP4. On Intel CPUs this tries Intel
/// QuickSync first and falls back to libx265 if hardware encoding is
/// unavailable or fails.
pub fn reencode_to_hevc(
    source: &Path,
    output: &Path,
    recorded: &RecordedTime,
) -> Result<Encoder, String> {
    let program = std::env::var_os("MINICAM_FFMPEG").unwrap_or_else(|| OsString::from("ffmpeg"));
    let created_at = recorded.rfc3339();
    let mut errors = Vec::new();

    if is_intel_cpu() && !QSV_FAILED.load(Ordering::Relaxed) {
        let args = ffmpeg_args(source, output, Encoder::QuickSync, &created_at);
        match run_ffmpeg(&program, &args, output) {
            Ok(()) => return Ok(Encoder::QuickSync),
            Err(error) => {
                QSV_FAILED.store(true, Ordering::Relaxed);
                tracing::warn!("QuickSync HEVC unavailable; trying hardware VAAPI fallback");
                tracing::debug!(%error, "QuickSync HEVC error");
                errors.push(format!("{}: {error}", Encoder::QuickSync.label()));
            }
        }
    }

    if is_intel_cpu()
        && !VAAPI_FAILED.load(Ordering::Relaxed)
        && Path::new("/dev/dri/renderD128").exists()
    {
        let args = ffmpeg_args(source, output, Encoder::Vaapi, &created_at);
        match run_ffmpeg(&program, &args, output) {
            Ok(()) => return Ok(Encoder::Vaapi),
            Err(error) => {
                VAAPI_FAILED.store(true, Ordering::Relaxed);
                tracing::warn!("VAAPI HEVC unavailable; falling back to libx265");
                tracing::debug!(%error, "VAAPI HEVC error");
                errors.push(format!("{}: {error}", Encoder::Vaapi.label()));
            }
        }
    }

    let args = ffmpeg_args(source, output, Encoder::X265, &created_at);
    match run_ffmpeg(&program, &args, output) {
        Ok(()) => Ok(Encoder::X265),
        Err(error) => {
            errors.push(format!("{}: {error}", Encoder::X265.label()));
            Err(errors.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_strings(encoder: Encoder) -> Vec<String> {
        ffmpeg_args(
            Path::new("/tmp/in.avi"),
            Path::new("/tmp/out.mp4"),
            encoder,
            "2025-01-01T00:00:00.000-05:00",
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn qsv_args_request_hevc_mp4() {
        let args = args_strings(Encoder::QuickSync);
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "hevc_qsv"]));
        assert!(args.windows(2).any(|pair| pair == ["-tag:v", "hvc1"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-movflags", "+faststart"]));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-metadata" && pair[1].contains("creation_time=")));
    }

    #[test]
    fn vaapi_args_request_hevc_mp4() {
        let args = args_strings(Encoder::Vaapi);
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "hevc_vaapi"]));
        assert!(args.windows(2).any(|pair| pair == ["-tag:v", "hvc1"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "aac"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-vaapi_device", "/dev/dri/renderD128"]));
    }

    #[test]
    fn software_args_use_libx265() {
        let args = args_strings(Encoder::X265);
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "libx265"]));
        assert!(args.windows(2).any(|pair| pair == ["-tag:v", "hvc1"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:a", "aac"]));
    }

    #[cfg(unix)]
    #[test]
    fn falls_back_to_libx265_and_writes_output() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("mini-cam-transcode-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let fake = root.join("ffmpeg");
        std::fs::write(
            &fake,
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"hevc_qsv\" ] || [ \"$arg\" = \"hevc_vaapi\" ]; then\n    echo hw-unavailable >&2\n    exit 1\n  fi\ndone\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\nprintf 'fake-mp4' > \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let previous = std::env::var_os("MINICAM_FFMPEG");
        std::env::set_var("MINICAM_FFMPEG", &fake);

        let output = root.join("out.mp4");
        let recorded = RecordedTime::from_system_time(
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_177_096),
        )
        .unwrap();
        let result = reencode_to_hevc(Path::new("/tmp/in.avi"), &output, &recorded);

        match previous {
            Some(value) => std::env::set_var("MINICAM_FFMPEG", value),
            None => std::env::remove_var("MINICAM_FFMPEG"),
        }

        assert_eq!(result.unwrap(), Encoder::X265);
        assert_eq!(std::fs::read(&output).unwrap(), b"fake-mp4");
        let _ = std::fs::remove_dir_all(root);
    }
}
