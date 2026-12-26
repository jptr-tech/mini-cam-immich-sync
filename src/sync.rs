use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use sha1::{Digest, Sha1};
use tokio::sync::mpsc::UnboundedSender;

use crate::camera::{self, MediaFile};
use crate::hash_cache;
use crate::immich::{self, CheckResult, Session, UploadResult};
use crate::ledger;
use crate::media::{self, RecordedTime};
use crate::transcode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Scanning,
    Preparing,
    Hashing,
    Checking,
    Reencoding,
    Uploading,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Scanning => "Scanning camera…",
            Self::Preparing => "Preparing upload copy…",
            Self::Hashing => "Hashing file for duplicate check…",
            Self::Checking => "Checking duplicates in Immich…",
            Self::Reencoding => "Re-encoding video to H.265…",
            Self::Uploading => "Uploading…",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SyncProgress {
    pub total: usize,
    pub current_index: usize,
    pub current: String,
    pub phase: Phase,
    pub uploaded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub dated: usize,
    pub reencoded: usize,
    pub removed: usize,
    pub freed_bytes: u64,
    pub storage: Option<camera::StorageUsage>,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

impl SyncProgress {
    pub fn new(total: usize) -> Self {
        Self {
            total,
            current_index: 0,
            current: String::new(),
            phase: Phase::Scanning,
            uploaded: 0,
            skipped: 0,
            failed: 0,
            dated: 0,
            reencoded: 0,
            removed: 0,
            freed_bytes: 0,
            storage: None,
            bytes_done: 0,
            bytes_total: 0,
        }
    }

    pub fn processed(&self) -> usize {
        self.uploaded + self.skipped + self.failed
    }

    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.processed() as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SyncSummary {
    pub total: usize,
    pub uploaded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub dated: usize,
    pub reencoded: usize,
    pub removed: usize,
    pub freed_bytes: u64,
    pub remove_errors: usize,
    pub cancelled: bool,
    pub errors: Vec<String>,
    pub fatal: Option<String>,
}

impl SyncSummary {
    pub fn processed(&self) -> usize {
        self.uploaded + self.skipped + self.failed
    }

    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.processed() as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

enum FileOutcome {
    Uploaded { dated: bool, reencoded: bool },
    Duplicate,
    Failed(String),
    Fatal(String),
    Cancelled,
}

fn should_remove_after_upload(wipe_when_full: bool, storage: Option<camera::StorageUsage>) -> bool {
    wipe_when_full && storage.is_some_and(|usage| usage.is_more_than_half_full())
}

fn staging_root() -> PathBuf {
    dirs::cache_dir()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(std::env::temp_dir)
        .join("mini-cam-immich")
        .join("staging")
}

fn staging_name(relative_path: &str) -> String {
    let mut name = relative_path
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' => '_',
            other => other,
        })
        .collect::<String>();
    name = name.replace("__", "_");
    if name.is_empty() {
        name.push_str("upload");
    }
    name
}

async fn cleanup(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

async fn sha1_file_base64_with_progress(
    path: &Path,
    mut on_progress: impl FnMut(u64, u64),
) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;

    let mut file = tokio::fs::File::open(path).await?;
    let total = file
        .metadata()
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let mut hasher = Sha1::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut done = 0u64;
    on_progress(0, total);
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        done = done.saturating_add(read as u64);
        on_progress(done, total);
    }
    Ok(BASE64.encode(hasher.finalize()))
}

async fn sha1_file_base64(path: &Path) -> std::io::Result<String> {
    sha1_file_base64_with_progress(path, |_, _| {}).await
}

fn is_avi_file(file: &MediaFile) -> bool {
    file.path
        .extension()
        .map(|extension| extension.to_string_lossy().eq_ignore_ascii_case("avi"))
        .unwrap_or(false)
}

fn mp4_filename(filename: &str) -> String {
    let mut path = PathBuf::from(filename);
    path.set_extension("mp4");
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{filename}.mp4"))
}

fn converted_staging_path(staging_dir: &Path, relative_path: &str) -> PathBuf {
    let mut name = PathBuf::from(staging_name(relative_path));
    name.set_extension("mp4");
    staging_dir.join(name)
}

async fn cleanup_prepared(prepared: &media::PreparedUpload, extra: Option<&Path>) {
    if prepared.staged {
        cleanup(&prepared.path).await;
    }
    if let Some(path) = extra {
        cleanup(path).await;
    }
}

async fn check_converted_duplicate(
    session: &Session,
    file: &MediaFile,
    original_checksum: &str,
    ledger: &mut ledger::ConversionLedger,
) -> Result<bool, FileOutcome> {
    if !is_avi_file(file) {
        return Ok(false);
    }
    let Some(entry) = ledger.get(original_checksum).cloned() else {
        return Ok(false);
    };
    let converted_id = format!("{}#hevc", file.relative_path);
    tracing::debug!(
        file = %file.relative_path,
        checksum = %entry.uploaded_checksum,
        "checking converted MP4 checksum with Immich"
    );
    match immich::check_checksum(session, &entry.uploaded_checksum, &converted_id).await {
        Ok(CheckResult::Duplicate) => {
            tracing::debug!(
                file = %file.relative_path,
                "Immich already has the converted MP4; skipping re-encode and upload"
            );
            Ok(true)
        }
        Ok(CheckResult::Accept) => {
            ledger.remove(original_checksum);
            Ok(false)
        }
        Err(error) => {
            if error.unauthorized {
                Err(FileOutcome::Fatal(format!(
                    "Authentication failed: {}",
                    error.message
                )))
            } else {
                Err(FileOutcome::Failed(error.message))
            }
        }
        Ok(CheckResult::Unsupported) => Err(FileOutcome::Failed("Unsupported file format".into())),
        Ok(CheckResult::Rejected(reason)) => {
            Err(FileOutcome::Failed(format!("Rejected: {reason}")))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_file(
    session: &Session,
    file: &MediaFile,
    volume: &str,
    update_dates: bool,
    reencode_videos: bool,
    ledger: &mut ledger::ConversionLedger,
    hash_cache: &mut hash_cache::HashCache,
    staging_dir: &Path,
    cancel: &Arc<AtomicBool>,
    progress_tx: &UnboundedSender<SyncProgress>,
    mut progress: SyncProgress,
) -> FileOutcome {
    let recorded = match RecordedTime::from_system_time(file.modified) {
        Ok(recorded) => recorded,
        Err(error) => return FileOutcome::Failed(error),
    };
    let created_at = recorded.rfc3339();
    let modified_at = created_at.clone();

    let mut prechecked_checksum: Option<String> = None;
    if let Some(cached_checksum) = hash_cache.get(volume, file, update_dates) {
        progress.phase = Phase::Checking;
        progress.bytes_done = 0;
        progress.bytes_total = 0;
        let _ = progress_tx.send(progress.clone());
        tracing::debug!(
            file = %file.relative_path,
            checksum = %cached_checksum,
            "using cached checksum; checking with Immich"
        );
        match immich::check_checksum(session, &cached_checksum, &file.relative_path).await {
            Ok(CheckResult::Duplicate) => {
                tracing::debug!(
                    file = %file.relative_path,
                    "Immich reports cached checksum duplicate; skipping without reading file"
                );
                return FileOutcome::Duplicate;
            }
            Ok(CheckResult::Accept) => {
                match check_converted_duplicate(session, file, &cached_checksum, ledger).await {
                    Ok(true) => return FileOutcome::Duplicate,
                    Ok(false) => prechecked_checksum = Some(cached_checksum),
                    Err(outcome) => return outcome,
                }
            }
            Ok(CheckResult::Unsupported) => {
                return FileOutcome::Failed("Unsupported file format".into());
            }
            Ok(CheckResult::Rejected(reason)) => {
                return FileOutcome::Failed(format!("Rejected: {reason}"));
            }
            Err(error) => {
                if error.unauthorized {
                    return FileOutcome::Fatal(format!("Authentication failed: {}", error.message));
                }
                return FileOutcome::Failed(error.message);
            }
        }
    }

    progress.phase = Phase::Preparing;
    progress.bytes_done = 0;
    progress.bytes_total = 0;
    let _ = progress_tx.send(progress.clone());

    let source = file.path.clone();
    let staging_name = staging_name(&file.relative_path);
    let staging_dir = staging_dir.to_path_buf();
    let prepare_staging_dir = staging_dir.clone();
    let prepare_recorded = recorded.clone();
    let prepared = match tokio::task::spawn_blocking(move || {
        media::prepare_upload(
            &source,
            &staging_name,
            &prepare_recorded,
            update_dates,
            &prepare_staging_dir,
        )
    })
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => return FileOutcome::Failed(format!("Could not prepare upload: {error}")),
    };

    if let Some(warning) = &prepared.warning {
        tracing::warn!(
            file = %file.relative_path,
            warning = %warning,
            "uploading original file without date normalization"
        );
    }

    if cancel.load(Ordering::Relaxed) {
        cleanup_prepared(&prepared, None).await;
        return FileOutcome::Cancelled;
    }

    progress.phase = Phase::Hashing;
    progress.bytes_total = tokio::fs::metadata(&prepared.path)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    progress.bytes_done = 0;
    let _ = progress_tx.send(progress.clone());

    let mut last_progress = std::time::Instant::now();
    let original_checksum = match sha1_file_base64_with_progress(&prepared.path, |done, total| {
        let now = std::time::Instant::now();
        if done >= total
            || now.duration_since(last_progress) >= std::time::Duration::from_millis(100)
        {
            last_progress = now;
            progress.bytes_done = done;
            progress.bytes_total = total;
            let _ = progress_tx.send(progress.clone());
        }
    })
    .await
    {
        Ok(checksum) => checksum,
        Err(error) => {
            cleanup_prepared(&prepared, None).await;
            return FileOutcome::Failed(format!("Could not read file: {error}"));
        }
    };

    if cancel.load(Ordering::Relaxed) {
        cleanup_prepared(&prepared, None).await;
        return FileOutcome::Cancelled;
    }

    hash_cache.insert(volume, file, update_dates, original_checksum.clone());
    if let Err(error) = hash_cache.save() {
        tracing::warn!(%error, "could not save hash cache");
    }

    if prechecked_checksum.as_deref() != Some(original_checksum.as_str()) {
        progress.phase = Phase::Checking;
        let _ = progress_tx.send(progress.clone());

        tracing::debug!(
            file = %file.relative_path,
            checksum = %original_checksum,
            "checking upload checksum with Immich"
        );
        let check = immich::check_checksum(session, &original_checksum, &file.relative_path).await;
        match check {
            Err(error) => {
                cleanup_prepared(&prepared, None).await;
                if error.unauthorized {
                    return FileOutcome::Fatal(format!("Authentication failed: {}", error.message));
                }
                return FileOutcome::Failed(error.message);
            }
            Ok(CheckResult::Duplicate) => {
                tracing::debug!(
                    file = %file.relative_path,
                    "Immich reports duplicate; skipping upload"
                );
                cleanup_prepared(&prepared, None).await;
                return FileOutcome::Duplicate;
            }
            Ok(CheckResult::Unsupported) => {
                cleanup_prepared(&prepared, None).await;
                return FileOutcome::Failed("Unsupported file format".into());
            }
            Ok(CheckResult::Rejected(reason)) => {
                cleanup_prepared(&prepared, None).await;
                return FileOutcome::Failed(format!("Rejected: {reason}"));
            }
            Ok(CheckResult::Accept) => {
                tracing::debug!(file = %file.relative_path, "Immich accepted file for upload");
            }
        }
    } else {
        tracing::debug!(
            file = %file.relative_path,
            "checksum matched prechecked cache result"
        );
    }

    if cancel.load(Ordering::Relaxed) {
        cleanup_prepared(&prepared, None).await;
        return FileOutcome::Cancelled;
    }

    let dated = prepared.dates_updated;
    let avi = is_avi_file(file);

    match check_converted_duplicate(session, file, &original_checksum, ledger).await {
        Ok(true) => {
            cleanup_prepared(&prepared, None).await;
            return FileOutcome::Duplicate;
        }
        Ok(false) => {}
        Err(outcome) => {
            cleanup_prepared(&prepared, None).await;
            return outcome;
        }
    }

    let mut upload_path = prepared.path.clone();
    let mut upload_filename = file.filename.clone();
    let mut converted_path: Option<PathBuf> = None;
    let mut reencoded = false;

    if avi && reencode_videos {
        if let Err(error) = std::fs::create_dir_all(&staging_dir) {
            cleanup_prepared(&prepared, None).await;
            return FileOutcome::Failed(format!(
                "Could not create re-encode staging directory: {error}"
            ));
        }
        let output = converted_staging_path(&staging_dir, &file.relative_path);
        progress.phase = Phase::Reencoding;
        let _ = progress_tx.send(progress.clone());

        let encode_source = prepared.path.clone();
        let encode_output = output.clone();
        let encode_recorded = recorded.clone();
        let encode_result = tokio::task::spawn_blocking(move || {
            transcode::reencode_to_hevc(&encode_source, &encode_output, &encode_recorded)
        })
        .await;

        match encode_result {
            Ok(Ok(encoder)) => {
                tracing::debug!(
                    file = %file.relative_path,
                    encoder = encoder.label(),
                    "re-encoded video to H.265 MP4"
                );
                upload_path = output.clone();
                upload_filename = mp4_filename(&file.filename);
                converted_path = Some(output);
                reencoded = true;
            }
            Ok(Err(error)) => {
                cleanup_prepared(&prepared, None).await;
                return FileOutcome::Failed(format!("Could not re-encode video: {error}"));
            }
            Err(error) => {
                cleanup_prepared(&prepared, None).await;
                return FileOutcome::Failed(format!("Re-encode task failed: {error}"));
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        cleanup_prepared(&prepared, converted_path.as_deref()).await;
        return FileOutcome::Cancelled;
    }

    progress.phase = Phase::Uploading;
    let _ = progress_tx.send(progress.clone());

    let upload = immich::upload_asset(
        session,
        &upload_path,
        &upload_filename,
        &created_at,
        &modified_at,
    )
    .await;
    let converted_checksum = if reencoded {
        match sha1_file_base64(&upload_path).await {
            Ok(checksum) => Some(checksum),
            Err(error) => {
                tracing::warn!(
                    %error,
                    file = %file.relative_path,
                    "could not checksum converted video for the conversion ledger"
                );
                None
            }
        }
    } else {
        None
    };
    cleanup_prepared(&prepared, converted_path.as_deref()).await;

    match upload {
        Ok(UploadResult::Created) => {
            if reencoded {
                if let Some(checksum) = converted_checksum {
                    ledger.insert(original_checksum, checksum);
                    if let Err(error) = ledger.save() {
                        tracing::warn!(%error, "could not save conversion ledger");
                    }
                }
            }
            FileOutcome::Uploaded { dated, reencoded }
        }
        Ok(UploadResult::Duplicate) => {
            if reencoded {
                if let Some(checksum) = converted_checksum {
                    ledger.insert(original_checksum, checksum);
                    if let Err(error) = ledger.save() {
                        tracing::warn!(%error, "could not save conversion ledger");
                    }
                }
            }
            FileOutcome::Duplicate
        }
        Err(error) if error.unauthorized => {
            FileOutcome::Fatal(format!("Authentication failed: {}", error.message))
        }
        Err(error) => FileOutcome::Failed(error.message),
    }
}

pub async fn run(
    session: Session,
    camera_root: PathBuf,
    update_dates: bool,
    wipe_when_full: bool,
    reencode_videos: bool,
    cancel: Arc<AtomicBool>,
    progress_tx: UnboundedSender<SyncProgress>,
) -> SyncSummary {
    let mut summary = SyncSummary::default();

    let staging = staging_root();
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(error) = std::fs::create_dir_all(&staging) {
        summary.fatal = Some(format!("Could not create staging directory: {error}"));
        return summary;
    }

    let scan_root = camera_root.clone();
    let camera = match tokio::task::spawn_blocking(move || camera::scan_root(&scan_root)).await {
        Ok(Some(camera)) => camera,
        Ok(None) => {
            summary.fatal = Some("The mini camera is no longer connected.".into());
            let _ = std::fs::remove_dir_all(&staging);
            return summary;
        }
        Err(error) => {
            summary.fatal = Some(format!("Could not scan the camera: {error}"));
            let _ = std::fs::remove_dir_all(&staging);
            return summary;
        }
    };

    summary.total = camera.files.len();
    if camera.files.is_empty() {
        let _ = std::fs::remove_dir_all(&staging);
        return summary;
    }

    let mut progress = SyncProgress::new(camera.files.len());
    progress.storage = camera.storage;
    let _ = progress_tx.send(progress.clone());
    let mut ledger = ledger::ConversionLedger::load();
    let mut hash_cache = hash_cache::HashCache::load();
    let volume_key = camera.label.clone();

    for (index, file) in camera.files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }

        progress.current_index = index + 1;
        progress.current = file.filename.clone();
        progress.uploaded = summary.uploaded;
        progress.skipped = summary.skipped;
        progress.failed = summary.failed;
        progress.dated = summary.dated;
        progress.reencoded = summary.reencoded;
        progress.removed = summary.removed;
        progress.freed_bytes = summary.freed_bytes;

        let outcome = process_file(
            &session,
            file,
            &volume_key,
            update_dates,
            reencode_videos,
            &mut ledger,
            &mut hash_cache,
            &staging,
            &cancel,
            &progress_tx,
            progress.clone(),
        )
        .await;

        let confirmed_in_immich = match outcome {
            FileOutcome::Uploaded { dated, reencoded } => {
                summary.uploaded += 1;
                if dated {
                    summary.dated += 1;
                }
                if reencoded {
                    summary.reencoded += 1;
                }
                true
            }
            FileOutcome::Duplicate => {
                summary.skipped += 1;
                true
            }
            FileOutcome::Failed(error) => {
                summary.failed += 1;
                if summary.errors.len() < 100 {
                    summary.errors.push(format!("{}: {error}", file.filename));
                }
                false
            }
            FileOutcome::Fatal(error) => {
                summary.fatal = Some(error);
                break;
            }
            FileOutcome::Cancelled => {
                summary.cancelled = true;
                break;
            }
        };

        if confirmed_in_immich {
            let storage = camera::storage_usage(&camera.root);
            if should_remove_after_upload(wipe_when_full, storage) {
                match tokio::fs::remove_file(&file.path).await {
                    Ok(()) => {
                        summary.removed += 1;
                        summary.freed_bytes = summary.freed_bytes.saturating_add(file.size);
                    }
                    Err(error) => {
                        summary.remove_errors += 1;
                        if summary.errors.len() < 100 {
                            summary.errors.push(format!(
                                "{}: uploaded, but could not be removed from the camera: {error}",
                                file.filename
                            ));
                        }
                    }
                }
                progress.uploaded = summary.uploaded;
                progress.skipped = summary.skipped;
                progress.failed = summary.failed;
                progress.dated = summary.dated;
                progress.reencoded = summary.reencoded;
                progress.removed = summary.removed;
                progress.freed_bytes = summary.freed_bytes;
                progress.storage = camera::storage_usage(&camera.root);
                let _ = progress_tx.send(progress.clone());
            }
        }
    }

    let _ = std::fs::remove_dir_all(&staging);
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::PreparedUpload;

    #[test]
    fn progress_fraction_is_bounded() {
        let mut progress = SyncProgress::new(4);
        assert_eq!(progress.fraction(), 0.0);
        progress.uploaded = 1;
        progress.skipped = 1;
        assert_eq!(progress.fraction(), 0.5);
        progress.failed = 10;
        progress.total = 4;
        assert_eq!(progress.fraction(), 1.0);
    }

    #[test]
    fn removal_only_happens_when_enabled_and_over_half_full() {
        let over_half = camera::StorageUsage {
            total_bytes: 1000,
            used_bytes: 600,
            available_bytes: 400,
        };
        let half = camera::StorageUsage {
            total_bytes: 1000,
            used_bytes: 500,
            available_bytes: 500,
        };
        assert!(should_remove_after_upload(true, Some(over_half)));
        assert!(!should_remove_after_upload(false, Some(over_half)));
        assert!(!should_remove_after_upload(true, Some(half)));
        assert!(!should_remove_after_upload(true, None));
    }

    #[test]
    fn staging_names_are_safe() {
        assert_eq!(staging_name("PHOTO/PICT0000.jpg"), "PHOTO_PICT0000.jpg");
        assert_eq!(staging_name("VIDEO/MOVI0008.avi"), "VIDEO_MOVI0008.avi");
    }

    #[test]
    fn hashing_reports_progress() {
        let root =
            std::env::temp_dir().join(format!("mini-cam-hash-progress-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("sample.bin");
        let data = vec![7u8; 2 * 1024 * 1024 + 123];
        std::fs::write(&path, &data).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut last = (0u64, 0u64);
        let mut calls = 0;
        let result = runtime
            .block_on(sha1_file_base64_with_progress(&path, |done, total| {
                calls += 1;
                last = (done, total);
            }))
            .unwrap();
        assert!(!result.is_empty());
        assert_eq!(last.1, data.len() as u64);
        assert_eq!(last.0, data.len() as u64);
        assert!(calls >= 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn converted_video_names_use_mp4_extension() {
        assert_eq!(mp4_filename("MOVI0008.avi"), "MOVI0008.mp4");
        assert_eq!(
            converted_staging_path(Path::new("/tmp/staging"), "VIDEO/MOVI0008.avi"),
            PathBuf::from("/tmp/staging/VIDEO_MOVI0008.mp4")
        );
    }

    #[test]
    fn prepared_upload_cleanup_contract() {
        let prepared = PreparedUpload {
            path: PathBuf::from("/tmp/none"),
            staged: false,
            dates_updated: false,
            warning: None,
        };
        assert!(!prepared.staged);
        assert!(!prepared.dates_updated);
        assert!(prepared.warning.is_none());
    }
}
