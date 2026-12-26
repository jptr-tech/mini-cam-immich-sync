use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::camera::MediaFile;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedHash {
    size: u64,
    modified_secs: u64,
    modified_nanos: u32,
    update_dates: bool,
    checksum: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HashCache {
    #[serde(default)]
    entries: BTreeMap<String, CachedHash>,
}

fn cache_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("mini-cam-immich").join("hash-cache.json"))
}

fn modified_parts(time: SystemTime) -> (u64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs(), duration.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

fn entry_key(volume: &str, relative_path: &str) -> String {
    format!("{volume}|{relative_path}")
}

impl HashCache {
    pub fn load() -> Self {
        let Some(path) = cache_path() else {
            return Self::default();
        };
        let Ok(contents) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&contents).unwrap_or_else(|error| {
            tracing::warn!(%error, "could not parse hash cache; starting fresh");
            Self::default()
        })
    }

    pub fn get(&self, volume: &str, file: &MediaFile, update_dates: bool) -> Option<String> {
        let entry = self.entries.get(&entry_key(volume, &file.relative_path))?;
        let (modified_secs, modified_nanos) = modified_parts(file.modified);
        if entry.size == file.size
            && entry.modified_secs == modified_secs
            && entry.modified_nanos == modified_nanos
            && entry.update_dates == update_dates
        {
            Some(entry.checksum.clone())
        } else {
            None
        }
    }

    pub fn insert(&mut self, volume: &str, file: &MediaFile, update_dates: bool, checksum: String) {
        let (modified_secs, modified_nanos) = modified_parts(file.modified);
        self.entries.insert(
            entry_key(volume, &file.relative_path),
            CachedHash {
                size: file.size,
                modified_secs,
                modified_nanos,
                update_dates,
                checksum,
            },
        );
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = cache_path() else {
            return Err("Could not determine the config directory.".into());
        };
        let Some(parent) = path.parent() else {
            return Err("Could not determine the config directory.".into());
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the config directory: {error}"))?;
        let contents = serde_json::to_string_pretty(self)
            .map_err(|error| format!("Could not serialize the hash cache: {error}"))?;
        std::fs::write(&path, contents)
            .map_err(|error| format!("Could not write the hash cache: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::MediaKind;

    fn sample_file(size: u64, seconds: u64) -> MediaFile {
        MediaFile {
            path: PathBuf::from("/tmp/PHOTO/x.jpg"),
            relative_path: "PHOTO/x.jpg".into(),
            filename: "x.jpg".into(),
            kind: MediaKind::Photo,
            size,
            modified: UNIX_EPOCH + std::time::Duration::from_secs(seconds),
        }
    }

    #[test]
    fn returns_hash_for_matching_metadata_only() {
        let mut cache = HashCache::default();
        let file = sample_file(1234, 100);
        cache.insert("card", &file, true, "checksum".into());
        assert_eq!(cache.get("card", &file, true).as_deref(), Some("checksum"));
        assert!(cache.get("other-card", &file, true).is_none());
        assert!(cache.get("card", &file, false).is_none());
        assert!(cache.get("card", &sample_file(1235, 100), true).is_none());
        assert!(cache.get("card", &sample_file(1234, 101), true).is_none());
    }
}
