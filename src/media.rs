use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local, SecondsFormat};
use little_exif::exif_tag::ExifTag;
use little_exif::filetype::FileExtension;
use little_exif::metadata::Metadata;

/// A file that is ready to be uploaded. `path` is either the original file on
/// the camera or a staged copy with updated dates.
#[derive(Clone, Debug)]
pub struct PreparedUpload {
    pub path: PathBuf,
    pub staged: bool,
    pub dates_updated: bool,
    /// A non-fatal problem encountered while trying to normalize dates. The
    /// upload still proceeds with the original file.
    pub warning: Option<String>,
}

impl PreparedUpload {
    fn direct(source: &Path) -> Self {
        Self {
            path: source.to_path_buf(),
            staged: false,
            dates_updated: false,
            warning: None,
        }
    }

    fn direct_with_warning(source: &Path, warning: impl Into<String>) -> Self {
        Self {
            path: source.to_path_buf(),
            staged: false,
            dates_updated: false,
            warning: Some(warning.into()),
        }
    }
}

/// The local recording time derived from a camera file's modification time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedTime {
    dt: DateTime<Local>,
}

impl RecordedTime {
    pub fn from_system_time(time: SystemTime) -> Result<Self, String> {
        let dt: DateTime<Local> = time.into();
        Ok(Self { dt })
    }

    /// RFC 3339 timestamp with the local UTC offset, as Immich expects for
    /// `fileCreatedAt` and `fileModifiedAt`.
    pub fn rfc3339(&self) -> String {
        self.dt.to_rfc3339_opts(SecondsFormat::Millis, false)
    }

    /// EXIF date format (`YYYY:MM:DD HH:MM:SS`).
    pub fn exif_datetime(&self) -> String {
        self.dt.format("%Y:%m:%d %H:%M:%S").to_string()
    }

    /// EXIF timezone offset (`+HH:MM` / `-HH:MM`).
    pub fn exif_offset(&self) -> String {
        self.dt.format("%:z").to_string()
    }

    /// AVI INFO `ICRD` date format (`YYYY-MM-DD HH:MM:SS`).
    pub fn avi_datetime(&self) -> String {
        self.dt.format("%Y-%m-%d %H:%M:%S").to_string()
    }
}

fn exif_file_type(extension: &str) -> Option<FileExtension> {
    match extension {
        "jpg" | "jpeg" => Some(FileExtension::JPEG),
        "png" => Some(FileExtension::PNG {
            as_zTXt_chunk: false,
        }),
        "webp" => Some(FileExtension::WEBP),
        "tif" | "tiff" => Some(FileExtension::TIFF),
        "heic" | "heif" | "avif" | "hif" => Some(FileExtension::HEIF),
        "jxl" => Some(FileExtension::JXL),
        _ => None,
    }
}

fn write_staged(staging_dir: &Path, staging_name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(staging_dir)?;
    let staging_path = staging_dir.join(staging_name);
    std::fs::write(&staging_path, bytes)?;
    Ok(staging_path)
}

fn tag_text(metadata: &Metadata, tag: &ExifTag) -> Option<String> {
    metadata.get_tag(tag).next().and_then(|found| match found {
        ExifTag::ModifyDate(value)
        | ExifTag::DateTimeOriginal(value)
        | ExifTag::CreateDate(value)
        | ExifTag::OffsetTime(value)
        | ExifTag::OffsetTimeOriginal(value)
        | ExifTag::OffsetTimeDigitized(value) => Some(value.clone()),
        _ => None,
    })
}

fn dates_already_match(metadata: &Metadata, date: &str, offset: &str) -> bool {
    let date_tags = [
        ExifTag::ModifyDate(String::new()),
        ExifTag::DateTimeOriginal(String::new()),
        ExifTag::CreateDate(String::new()),
    ];
    let offset_tags = [
        ExifTag::OffsetTime(String::new()),
        ExifTag::OffsetTimeOriginal(String::new()),
        ExifTag::OffsetTimeDigitized(String::new()),
    ];
    date_tags
        .iter()
        .all(|tag| tag_text(metadata, tag).as_deref() == Some(date))
        && offset_tags
            .iter()
            .all(|tag| tag_text(metadata, tag).as_deref() == Some(offset))
}

fn prepare_image(
    source: &Path,
    extension: &str,
    file_type: FileExtension,
    recorded: &RecordedTime,
    staging_dir: &Path,
    staging_name: &str,
) -> PreparedUpload {
    let bytes = match std::fs::read(source) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(path = %source.display(), %error, "could not read image for EXIF update");
            return PreparedUpload::direct_with_warning(
                source,
                format!("could not read image to update EXIF dates: {error}"),
            );
        }
    };

    let mut metadata = match Metadata::new_from_vec(&bytes, file_type) {
        Ok(metadata) => metadata,
        Err(error) if error.to_string().contains("No EXIF data found") => Metadata::new(),
        Err(error) => {
            tracing::warn!(path = %source.display(), %error, "could not read EXIF; uploading original");
            return PreparedUpload::direct_with_warning(
                source,
                format!("could not read existing EXIF dates: {error}"),
            );
        }
    };

    let date = recorded.exif_datetime();
    let offset = recorded.exif_offset();
    if dates_already_match(&metadata, &date, &offset) {
        return PreparedUpload::direct(source);
    }

    metadata.set_tag(ExifTag::ModifyDate(date.clone()));
    metadata.set_tag(ExifTag::DateTimeOriginal(date.clone()));
    metadata.set_tag(ExifTag::CreateDate(date));
    metadata.set_tag(ExifTag::OffsetTime(offset.clone()));
    metadata.set_tag(ExifTag::OffsetTimeOriginal(offset.clone()));
    metadata.set_tag(ExifTag::OffsetTimeDigitized(offset));

    let mut updated = bytes.clone();
    if let Err(error) = metadata.write_to_vec(&mut updated, file_type) {
        tracing::warn!(path = %source.display(), %error, extension, "could not write EXIF; uploading original");
        return PreparedUpload::direct_with_warning(
            source,
            format!("could not write EXIF dates: {error}"),
        );
    }

    if updated == bytes {
        return PreparedUpload::direct(source);
    }

    match write_staged(staging_dir, staging_name, &updated) {
        Ok(path) => PreparedUpload {
            path,
            staged: true,
            dates_updated: true,
            warning: None,
        },
        Err(error) => {
            tracing::warn!(path = %source.display(), %error, "could not stage EXIF-updated photo; uploading original");
            PreparedUpload::direct_with_warning(
                source,
                format!("could not create a staging copy to update EXIF dates: {error}"),
            )
        }
    }
}

fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn scan_riff_chunks(
    file: &mut File,
    start: u64,
    end: u64,
    depth: u8,
) -> std::io::Result<Option<(u64, u64)>> {
    let mut pos = start;
    while pos.saturating_add(8) <= end {
        file.seek(SeekFrom::Start(pos))?;
        let mut header = [0u8; 8];
        if file.read_exact(&mut header).is_err() {
            break;
        }
        let id = &header[0..4];
        let size = read_u32_le(&header[4..8]) as u64;
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(size).min(end);

        if id == b"LIST" && depth < 4 && data_end >= data_start.saturating_add(4) {
            file.seek(SeekFrom::Start(data_start))?;
            let mut list_type = [0u8; 4];
            if file.read_exact(&mut list_type).is_ok() && &list_type == b"INFO" {
                if let Some(found) = scan_riff_chunks(file, data_start + 4, data_end, depth + 1)? {
                    return Ok(Some(found));
                }
            }
        } else if id == b"ICRD" && size >= 19 {
            // The camera stores `YYYY-MM-DD HH:MM:SS\0` in this chunk.
            return Ok(Some((data_start, size.min(20))));
        }

        // RIFF chunks are padded to even byte offsets.
        let next = data_start.saturating_add(size).saturating_add(size & 1);
        if next <= pos {
            break;
        }
        pos = next;
    }
    Ok(None)
}

/// Locates the AVI `LIST INFO` / `ICRD` date field. Returns the byte offset of
/// the field and how many bytes (19 or 20) can be written there.
fn find_avi_icrd(source: &Path) -> Option<(u64, u64)> {
    let mut file = File::open(source).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 12 {
        return None;
    }
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;
    if &header[0..4] != b"RIFF" {
        return None;
    }
    let riff_size = read_u32_le(&header[4..8]) as u64;
    let declared_end = 8u64.saturating_add(riff_size).min(file_len);
    let scan_end = if declared_end > 12 {
        declared_end
    } else {
        file_len
    };
    scan_riff_chunks(&mut file, 12, scan_end, 0).ok().flatten()
}

fn prepare_avi(
    source: &Path,
    recorded: &RecordedTime,
    staging_dir: &Path,
    staging_name: &str,
) -> PreparedUpload {
    let Some((data_offset, capacity)) = find_avi_icrd(source) else {
        // No writable in-file date tag. Immich still receives the recording
        // time through the upload's fileCreatedAt/fileModifiedAt fields.
        return PreparedUpload::direct(source);
    };

    let date = recorded.avi_datetime();
    if date.len() != 19 || capacity < 19 {
        return PreparedUpload::direct_with_warning(
            source,
            "the AVI date field is too small to update".to_string(),
        );
    }

    let mut existing = vec![0u8; capacity as usize];
    let Ok(mut file) = File::open(source) else {
        return PreparedUpload::direct_with_warning(
            source,
            "could not open video to read its date".to_string(),
        );
    };
    if file.seek(SeekFrom::Start(data_offset)).is_err() || file.read_exact(&mut existing).is_err() {
        return PreparedUpload::direct_with_warning(
            source,
            "could not read the AVI date field".to_string(),
        );
    }
    let already_matches =
        &existing[..19] == date.as_bytes() && (capacity < 20 || existing[19] == 0);
    if already_matches {
        return PreparedUpload::direct(source);
    }

    if let Err(error) = std::fs::create_dir_all(staging_dir) {
        tracing::warn!(%error, "could not create staging directory");
        return PreparedUpload::direct_with_warning(
            source,
            format!("could not create a staging directory for the video: {error}"),
        );
    }
    let staging_path = staging_dir.join(staging_name);
    if let Err(error) = std::fs::copy(source, &staging_path) {
        tracing::warn!(path = %source.display(), %error, "could not stage video; uploading original");
        return PreparedUpload::direct_with_warning(
            source,
            format!("could not create a staging copy of the video: {error}"),
        );
    }

    let result = (|| -> std::io::Result<()> {
        let mut staged = std::fs::OpenOptions::new()
            .write(true)
            .open(&staging_path)?;
        staged.seek(SeekFrom::Start(data_offset))?;
        let mut value = vec![0u8; capacity as usize];
        value[..19].copy_from_slice(date.as_bytes());
        staged.write_all(&value)?;
        staged.flush()?;
        Ok(())
    })();
    if let Err(error) = result {
        tracing::warn!(path = %source.display(), %error, "could not patch staged video; uploading original");
        let _ = std::fs::remove_file(&staging_path);
        return PreparedUpload::direct_with_warning(
            source,
            format!("could not update the AVI date on a staging copy: {error}"),
        );
    }

    PreparedUpload {
        path: staging_path,
        staged: true,
        dates_updated: true,
        warning: None,
    }
}

/// Prepares an upload copy with recording dates written into EXIF (photos) or
/// the AVI INFO `ICRD` field (videos). Originals on the camera are never
/// changed, and a staged copy is only created when the dates differ.
pub fn prepare_upload(
    source: &Path,
    staging_name: &str,
    recorded: &RecordedTime,
    update_dates: bool,
    staging_dir: &Path,
) -> PreparedUpload {
    if !update_dates {
        return PreparedUpload::direct(source);
    }

    let extension = source
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    if let Some(file_type) = exif_file_type(&extension) {
        return prepare_image(
            source,
            &extension,
            file_type,
            recorded,
            staging_dir,
            staging_name,
        );
    }
    if extension == "avi" {
        return prepare_avi(source, recorded, staging_dir, staging_name);
    }
    PreparedUpload::direct(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mini-cam-immich-media-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_767_177_096)
    }

    fn make_avi(date: &str) -> Vec<u8> {
        let mut avi = Vec::new();
        avi.extend_from_slice(b"RIFF\x00\x00\x00\x00AVI ");
        // A JUNK chunk before the INFO list checks that chunk padding and
        // seeking are handled.
        avi.extend_from_slice(b"JUNK\x03\x00\x00\x00abc\x00");
        avi.extend_from_slice(b"LIST\x1c\x00\x00\x00INFO");
        avi.extend_from_slice(b"INAM\x08\x00\x00\x00test.avi");
        let mut date_field = [0u8; 20];
        date_field[..date.len()].copy_from_slice(date.as_bytes());
        avi.extend_from_slice(b"ICRD\x14\x00\x00\x00");
        avi.extend_from_slice(&date_field);
        avi.extend_from_slice(b"junk");
        let riff_size = (avi.len() - 8) as u32;
        avi[4..8].copy_from_slice(&riff_size.to_le_bytes());
        avi
    }

    #[test]
    fn recorded_time_formats() {
        let recorded = RecordedTime::from_system_time(sample_time()).unwrap();
        let exif = recorded.exif_datetime();
        assert_eq!(exif.len(), 19);
        assert!(exif.contains(':'));
        let offset = recorded.exif_offset();
        assert_eq!(offset.len(), 6);
        assert!(offset.starts_with('+') || offset.starts_with('-'));
        let rfc = recorded.rfc3339();
        assert!(rfc.contains('T'));
        assert!(rfc.contains(':') && (rfc.ends_with('Z') || rfc.len() >= 25));
        assert_eq!(recorded.avi_datetime().len(), 19);
    }

    #[test]
    fn avi_icrd_is_patched_on_staged_copy() {
        let root = temp_dir("avi");
        let source = root.join("MOVI0001.avi");
        let original = make_avi("2026-12-25 00:00:00");
        std::fs::write(&source, &original).unwrap();

        let recorded = RecordedTime::from_system_time(sample_time()).unwrap();
        let staging = root.join("staging");
        let prepared = prepare_upload(&source, "VIDEO_MOVI0001.avi", &recorded, true, &staging);
        assert!(prepared.staged);
        assert!(prepared.dates_updated);
        assert!(prepared.warning.is_none());
        let patched = std::fs::read(&prepared.path).unwrap();
        assert_eq!(patched.len(), original.len());
        let text = String::from_utf8_lossy(&patched);
        assert!(text.contains(&recorded.avi_datetime()));
        assert_eq!(std::fs::read(&source).unwrap(), original);

        // Patching the already-correct staged file is a no-op.
        let again = prepare_upload(
            &prepared.path,
            "VIDEO_MOVI0001-again.avi",
            &recorded,
            true,
            &staging,
        );
        assert!(!again.staged);
        assert!(!again.dates_updated);
        assert_eq!(again.path, prepared.path);

        // With update_dates disabled the original is returned untouched.
        let off = prepare_upload(&source, "off.avi", &recorded, false, &staging);
        assert!(!off.staged);
        assert_eq!(off.path, source);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn avi_without_icrd_is_left_alone() {
        let root = temp_dir("avi-no-icrd");
        let source = root.join("MOVI0002.avi");
        let mut avi = Vec::new();
        avi.extend_from_slice(b"RIFF\x04\x00\x00\x00AVI ");
        avi.extend_from_slice(b"junk");
        std::fs::write(&source, &avi).unwrap();
        let recorded = RecordedTime::from_system_time(sample_time()).unwrap();
        let prepared = prepare_upload(&source, "x.avi", &recorded, true, &root.join("staging"));
        assert!(!prepared.staged);
        assert!(prepared.warning.is_none());
        assert_eq!(prepared.path, source);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn jpeg_exif_dates_are_normalized_on_staged_copy() {
        let root = temp_dir("jpeg");
        let source = root.join("PICT0000.jpg");
        let original = include_bytes!("../tests/fixtures/wrong-date.jpg").to_vec();
        std::fs::write(&source, &original).unwrap();

        let recorded = RecordedTime::from_system_time(sample_time()).unwrap();
        let staging = root.join("staging");
        let prepared = prepare_upload(&source, "PHOTO_PICT0000.jpg", &recorded, true, &staging);
        assert!(prepared.staged, "warning: {:?}", prepared.warning);
        assert!(prepared.dates_updated);
        assert!(prepared.warning.is_none());
        assert_eq!(std::fs::read(&source).unwrap(), original);

        let updated = std::fs::read(&prepared.path).unwrap();
        assert_ne!(updated, original);
        // JPEG SOI marker and trailing EOI are still intact.
        assert_eq!(&updated[..2], &[0xff, 0xd8]);
        assert_eq!(&updated[updated.len() - 2..], &[0xff, 0xd9]);

        let metadata = Metadata::new_from_vec(&updated, FileExtension::JPEG).unwrap();
        assert!(dates_already_match(
            &metadata,
            &recorded.exif_datetime(),
            &recorded.exif_offset()
        ));

        // Applying the same recording time again detects the matching dates
        // and avoids creating another staged copy.
        let again = prepare_upload(
            &prepared.path,
            "PHOTO_PICT0000-again.jpg",
            &recorded,
            true,
            &staging,
        );
        assert!(!again.staged);
        assert!(!again.dates_updated);
        assert_eq!(again.path, prepared.path);

        // Deterministic output: a second preparation from the original yields
        // identical bytes, so checksums are stable across sync runs.
        let restaged = prepare_upload(
            &source,
            "PHOTO_PICT0000-second.jpg",
            &recorded,
            true,
            &staging,
        );
        assert!(restaged.staged);
        assert_eq!(std::fs::read(&restaged.path).unwrap(), updated);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn jpeg_with_matching_dates_is_not_staged() {
        let root = temp_dir("jpeg-match");
        let source = root.join("PICT0001.jpg");
        let original = include_bytes!("../tests/fixtures/wrong-date.jpg").to_vec();
        std::fs::write(&source, &original).unwrap();
        let recorded = RecordedTime::from_system_time(sample_time()).unwrap();
        let staging = root.join("staging");

        // First create a staged copy with the right dates.
        let first = prepare_upload(&source, "first.jpg", &recorded, true, &staging);
        assert!(first.staged);
        // Then use that copy as the source.
        let second = prepare_upload(&first.path, "second.jpg", &recorded, true, &staging);
        assert!(!second.staged);
        assert_eq!(second.path, first.path);
        assert_eq!(
            std::fs::read(&second.path).unwrap(),
            std::fs::read(&first.path).unwrap()
        );

        // With updates disabled the original always goes straight through.
        let off = prepare_upload(&source, "off.jpg", &recorded, false, &staging);
        assert!(!off.staged);
        assert_eq!(off.path, source);

        std::fs::remove_dir_all(root).unwrap();
    }
}
