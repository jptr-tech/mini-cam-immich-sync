use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertedVideo {
    pub uploaded_checksum: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConversionLedger {
    #[serde(default)]
    entries: BTreeMap<String, ConvertedVideo>,
}

fn ledger_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("mini-cam-immich").join("converted.json"))
}

impl ConversionLedger {
    pub fn load() -> Self {
        let Some(path) = ledger_path() else {
            return Self::default();
        };
        let Ok(contents) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&contents).unwrap_or_else(|error| {
            tracing::warn!(%error, "could not parse conversion ledger; starting fresh");
            Self::default()
        })
    }

    pub fn get(&self, original_checksum: &str) -> Option<&ConvertedVideo> {
        self.entries.get(original_checksum)
    }

    pub fn insert(&mut self, original_checksum: String, uploaded_checksum: String) {
        self.entries
            .insert(original_checksum, ConvertedVideo { uploaded_checksum });
    }

    pub fn remove(&mut self, original_checksum: &str) {
        self.entries.remove(original_checksum);
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = ledger_path() else {
            return Err("Could not determine the config directory.".into());
        };
        let Some(parent) = path.parent() else {
            return Err("Could not determine the config directory.".into());
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create the config directory: {error}"))?;
        let contents = serde_json::to_string_pretty(self)
            .map_err(|error| format!("Could not serialize the conversion ledger: {error}"))?;
        std::fs::write(&path, contents)
            .map_err(|error| format!("Could not write the conversion ledger: {error}"))
    }
}
