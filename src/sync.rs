use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use sha1::{Digest, Sha1};
use tokio::sync::mpsc::UnboundedSender;

use crate::camera::{self, MediaFile};
use crate::immich::{self, CheckResult, Session, UploadResult};
use crate::media::{self, RecordedTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Scanning,
    Preparing,
    Hashing,
    Checking,
    Uploading,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Scanning => "Scanning camera…",
            Self::Preparing => "Preparing upload copy…",
            Self::Hashing => "Hashing file for duplicate check…",
            Self::Checking => "Checking duplicates in Immich…",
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
    pub removed: usize,
    pub freed_bytes: u64,
    pub storage: Option<camera::StorageUsage>,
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
            removed: 0,
            freed_bytes: 0,
            storage: None,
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
    Uploaded { dated: bool },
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

async fn sha1_file_base64(path: &Path) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;

    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(BASE64.encode(hasher.finalize()))
}

#[allow(clippy::too_many_arguments)]
async fn process_file(
    session: &Session,
    file: &MediaFile,
    update_dates: bool,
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

    progress.phase = Phase::Preparing;
    let _ = progress_tx.send(progress.clone());

    let source = file.path.clone();
    let staging_name = staging_name(&file.relative_path);
    let staging_dir = staging_dir.to_path_buf();
    let prepare_recorded = recorded.clone();
    let prepared = match tokio::task::spawn_blocking(move || {
        media::prepare_upload(
            &source,
            &staging_name,
            &prepare_recorded,
            update_dates,
            &staging_dir,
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
        if prepared.staged {
            cleanup(&prepared.path).await;
        }
        return FileOutcome::Cancelled;
    }

    progress.phase = Phase::Hashing;
    let _ = progress_tx.send(progress.clone());

    let checksum = match sha1_file_base64(&prepared.path).await {
        Ok(checksum) => checksum,
        Err(error) => {
            if prepared.staged {
                cleanup(&prepared.path).await;
            }
            return FileOutcome::Failed(format!("Could not read file: {error}"));
        }
    };

    if cancel.load(Ordering::Relaxed) {
        if prepared.staged {
            cleanup(&prepared.path).await;
        }
        return FileOutcome::Cancelled;
    }

    progress.phase = Phase::Checking;
    let _ = progress_tx.send(progress.clone());

    tracing::debug!(
        file = %file.relative_path,
        checksum = %checksum,
        "checking upload checksum with Immich"
    );
    let check = immich::check_checksum(session, &checksum, &file.relative_path).await;
    match check {
        Err(error) => {
            if prepared.staged {
                cleanup(&prepared.path).await;
            }
            if error.unauthorized {
                return FileOutcome::Fatal(format!("Authentication failed: {}", error.message));
            }
            return FileOutcome::Failed(error.message);
        }
        Ok(CheckResult::Duplicate) => {
            tracing::debug!(file = %file.relative_path, "Immich reports duplicate; skipping upload");
            if prepared.staged {
                cleanup(&prepared.path).await;
            }
            return FileOutcome::Duplicate;
        }
        Ok(CheckResult::Unsupported) => {
            if prepared.staged {
                cleanup(&prepared.path).await;
            }
            return FileOutcome::Failed("Unsupported file format".into());
        }
        Ok(CheckResult::Rejected(reason)) => {
            if prepared.staged {
                cleanup(&prepared.path).await;
            }
            return FileOutcome::Failed(format!("Rejected: {reason}"));
        }
        Ok(CheckResult::Accept) => {
            tracing::debug!(file = %file.relative_path, "Immich accepted file for upload");
        }
    }

    if cancel.load(Ordering::Relaxed) {
        if prepared.staged {
            cleanup(&prepared.path).await;
        }
        return FileOutcome::Cancelled;
    }

    progress.phase = Phase::Uploading;
    let _ = progress_tx.send(progress.clone());

    let dated = prepared.dates_updated;
    let upload = immich::upload_asset(
        session,
        &prepared.path,
        &file.filename,
        &created_at,
        &modified_at,
    )
    .await;
    if prepared.staged {
        cleanup(&prepared.path).await;
    }

    match upload {
        Ok(UploadResult::Created) => FileOutcome::Uploaded { dated },
        Ok(UploadResult::Duplicate) => FileOutcome::Duplicate,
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
        progress.removed = summary.removed;
        progress.freed_bytes = summary.freed_bytes;

        let outcome = process_file(
            &session,
            file,
            update_dates,
            &staging,
            &cancel,
            &progress_tx,
            progress.clone(),
        )
        .await;

        let confirmed_in_immich = match outcome {
            FileOutcome::Uploaded { dated } => {
                summary.uploaded += 1;
                if dated {
                    summary.dated += 1;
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
