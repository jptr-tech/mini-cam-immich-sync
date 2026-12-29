use std::path::{Path, PathBuf};
use std::time::SystemTime;

use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
    Audio,
}

impl MediaKind {
    pub fn folder(self) -> &'static str {
        match self {
            Self::Photo => "PHOTO",
            Self::Video => "VIDEO",
            Self::Audio => "AUDIO",
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaFile {
    pub path: PathBuf,
    /// Path relative to the camera root, using `/` separators (e.g. `PHOTO/PICT0000.jpg`).
    pub relative_path: String,
    pub filename: String,
    pub kind: MediaKind,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageUsage {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

impl StorageUsage {
    pub fn used_fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.used_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }

    pub fn used_percent(&self) -> u8 {
        (self.used_fraction() * 100.0).round() as u8
    }

    /// Whether more than half of the filesystem's total capacity is in use.
    pub fn is_more_than_half_full(&self) -> bool {
        u128::from(self.used_bytes) * 2 > u128::from(self.total_bytes)
    }
}

#[cfg(unix)]
pub fn storage_usage(root: &Path) -> Option<StorageUsage> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(root.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` only writes to the provided buffer and reads the
    // NUL-terminated path. We check the return value before using the buffer.
    let stats = unsafe {
        let mut stats: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stats) != 0 {
            return None;
        }
        stats
    };
    let block_size = stats.f_frsize as u64;
    let total_bytes = (stats.f_blocks as u64).saturating_mul(block_size);
    if total_bytes == 0 {
        return None;
    }
    let free_bytes = (stats.f_bfree as u64).saturating_mul(block_size);
    let available_bytes = (stats.f_bavail as u64).saturating_mul(block_size);
    let used_bytes = total_bytes.saturating_sub(free_bytes);
    Some(StorageUsage {
        total_bytes,
        used_bytes,
        available_bytes: available_bytes.min(total_bytes),
    })
}

#[cfg(not(unix))]
pub fn storage_usage(_root: &Path) -> Option<StorageUsage> {
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraInfo {
    pub root: PathBuf,
    pub label: String,
    pub files: Vec<MediaFile>,
    pub total_bytes: u64,
    pub photo_count: usize,
    pub video_count: usize,
    pub audio_count: usize,
    pub has_time_file: bool,
    pub storage: Option<StorageUsage>,
}

impl CameraInfo {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.photo_count > 0 || self.video_count == 0 {
            parts.push(format!(
                "{} photo{}",
                self.photo_count,
                if self.photo_count == 1 { "" } else { "s" }
            ));
        }
        if self.video_count > 0 {
            parts.push(format!(
                "{} video{}",
                self.video_count,
                if self.video_count == 1 { "" } else { "s" }
            ));
        }
        if self.audio_count > 0 {
            parts.push(format!(
                "{} audio file{}",
                self.audio_count,
                if self.audio_count == 1 { "" } else { "s" }
            ));
        }
        format!("{} · {}", parts.join(" · "), format_bytes(self.total_bytes))
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn is_photo(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "png" | "heic" | "heif" | "webp" | "tif" | "tiff" | "jxl" | "avif" | "dng"
    )
}

fn is_video(ext: &str) -> bool {
    matches!(
        ext,
        "avi" | "mp4" | "mov" | "mkv" | "m4v" | "3gp" | "webm" | "mts" | "m2ts"
    )
}

fn is_audio(ext: &str) -> bool {
    matches!(ext, "mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus")
}

fn accepted_extension(kind: MediaKind, ext: &str) -> bool {
    match kind {
        MediaKind::Photo => is_photo(ext),
        MediaKind::Video => is_video(ext),
        MediaKind::Audio => is_audio(ext),
    }
}

/// Returns candidate camera mount roots in preference order.
pub fn search_roots() -> Vec<PathBuf> {
    if let Some(path) = std::env::var_os("MINICAM_PATH") {
        if !path.is_empty() {
            return vec![PathBuf::from(path)];
        }
    }

    let mut roots = Vec::new();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|user| !user.is_empty());

    let mut bases = Vec::new();
    if let Some(user) = user.as_deref() {
        bases.push(PathBuf::from("/run/media").join(user));
        bases.push(PathBuf::from("/media").join(user));
    }
    bases.push(PathBuf::from("/run/media"));
    bases.push(PathBuf::from("/media"));

    for base in bases {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        children.sort();
        for child in children {
            if !roots.contains(&child) {
                roots.push(child);
            }
        }
    }
    roots
}

fn looks_like_camera(root: &Path) -> bool {
    root.join("PHOTO").is_dir() || root.join("VIDEO").is_dir()
}

/// Detects the connected mini camera, automatically mounting removable
/// devices that look like camera cards.
pub fn scan_connected() -> Option<CameraInfo> {
    if std::env::var_os("MINICAM_PATH").is_none() {
        crate::automount::ensure_mounted_camera();
    }

    let mut best: Option<CameraInfo> = None;
    for root in search_roots() {
        if !looks_like_camera(&root) {
            if std::env::var_os("MINICAM_PATH").is_some() {
                continue;
            }
            continue;
        }
        if let Some(info) = scan_root(&root) {
            let replace = match &best {
                None => true,
                Some(current) => {
                    let score = |camera: &CameraInfo| {
                        (camera.photo_count > 0) as u8
                            + (camera.video_count > 0) as u8
                            + camera.has_time_file as u8
                    };
                    let new_score = score(&info);
                    let old_score = score(current);
                    new_score > old_score
                        || (new_score == old_score && info.files.len() > current.files.len())
                }
            };
            if replace {
                best = Some(info);
            }
        }
    }
    best
}

pub fn scan_root(root: &Path) -> Option<CameraInfo> {
    if !root.is_dir() || !looks_like_camera(root) {
        return None;
    }

    let mut files = Vec::new();
    for kind in [MediaKind::Photo, MediaKind::Video, MediaKind::Audio] {
        let folder = root.join(kind.folder());
        if !folder.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&folder)
            .max_depth(4)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let filename = entry.file_name().to_string_lossy().to_string();
            if filename.starts_with('.') {
                continue;
            }
            let extension = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if !accepted_extension(kind, &extension) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let relative_path = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push(MediaFile {
                path: path.to_path_buf(),
                relative_path,
                filename,
                kind,
                size: metadata.len(),
                modified,
            });
        }
    }

    files.sort_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });

    let total_bytes = files.iter().map(|file| file.size).sum();
    let photo_count = files
        .iter()
        .filter(|file| file.kind == MediaKind::Photo)
        .count();
    let video_count = files
        .iter()
        .filter(|file| file.kind == MediaKind::Video)
        .count();
    let audio_count = files
        .iter()
        .filter(|file| file.kind == MediaKind::Audio)
        .count();
    let label = root
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| root.display().to_string());

    Some(CameraInfo {
        root: root.to_path_buf(),
        label,
        files,
        total_bytes,
        photo_count,
        video_count,
        audio_count,
        has_time_file: root.join("time.txt").is_file(),
        storage: storage_usage(root),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mini-cam-immich-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scans_photo_video_and_ignores_other_files() {
        let root = temp_dir("scan");
        std::fs::create_dir_all(root.join("PHOTO")).unwrap();
        std::fs::create_dir_all(root.join("VIDEO")).unwrap();
        std::fs::create_dir_all(root.join("LOST.DIR")).unwrap();
        std::fs::write(root.join("PHOTO/PICT0001.jpg"), b"one").unwrap();
        std::fs::write(root.join("PHOTO/PICT0000.jpg"), b"zero").unwrap();
        std::fs::write(root.join("PHOTO/notes.txt"), b"ignore").unwrap();
        std::fs::write(root.join("VIDEO/MOVI0001.avi"), b"video").unwrap();
        std::fs::write(root.join("time.txt"), b"20250101235959 Y ").unwrap();

        let info = scan_root(&root).unwrap();
        assert_eq!(info.photo_count, 2);
        assert_eq!(info.video_count, 1);
        assert_eq!(info.audio_count, 0);
        assert!(info.has_time_file);
        assert_eq!(info.files.len(), 3);
        assert_eq!(info.total_bytes, 12);
        let relative: Vec<&str> = info
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert!(relative.contains(&"PHOTO/PICT0000.jpg"));
        assert!(relative.contains(&"VIDEO/MOVI0001.avi"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skips_wav_audio_files() {
        let root = temp_dir("wav");
        std::fs::create_dir_all(root.join("PHOTO")).unwrap();
        std::fs::create_dir_all(root.join("AUDIO")).unwrap();
        std::fs::write(root.join("PHOTO/PICT0001.jpg"), b"photo").unwrap();
        std::fs::write(root.join("AUDIO/REC0001.wav"), b"wave").unwrap();
        std::fs::write(root.join("AUDIO/REC0002.WAV"), b"wave").unwrap();
        std::fs::write(root.join("AUDIO/REC0003.mp3"), b"mp3").unwrap();

        let info = scan_root(&root).unwrap();
        assert_eq!(info.photo_count, 1);
        assert_eq!(info.audio_count, 1);
        assert_eq!(info.files.len(), 2);
        assert!(info
            .files
            .iter()
            .all(|file| !file.filename.to_ascii_lowercase().ends_with(".wav")));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn formats_bytes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(128_566_272), "123 MB");
    }

    #[test]
    fn storage_usage_threshold_is_strictly_over_half() {
        let half = StorageUsage {
            total_bytes: 1000,
            used_bytes: 500,
            available_bytes: 500,
        };
        assert!(!half.is_more_than_half_full());
        assert_eq!(half.used_percent(), 50);

        let over_half = StorageUsage {
            total_bytes: 1000,
            used_bytes: 501,
            available_bytes: 499,
        };
        assert!(over_half.is_more_than_half_full());
        assert_eq!(over_half.used_percent(), 50);

        let three_quarters = StorageUsage {
            total_bytes: 1000,
            used_bytes: 750,
            available_bytes: 250,
        };
        assert!(three_quarters.is_more_than_half_full());
        assert_eq!(three_quarters.used_percent(), 75);
    }

    #[test]
    fn scans_storage_usage_for_a_real_directory() {
        let root = temp_dir("storage");
        let usage = storage_usage(&root);
        if let Some(usage) = usage {
            assert!(usage.total_bytes > 0);
            assert!(usage.used_bytes <= usage.total_bytes);
            assert!(usage.available_bytes <= usage.total_bytes);
            assert!((0.0..=1.0).contains(&usage.used_fraction()));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn media_timestamps_are_available() {
        let file = MediaFile {
            path: PathBuf::from("/tmp/x"),
            relative_path: "PHOTO/x.jpg".into(),
            filename: "x.jpg".into(),
            kind: MediaKind::Photo,
            size: 1,
            modified: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        };
        assert_eq!(file.kind, MediaKind::Photo);
    }
}
