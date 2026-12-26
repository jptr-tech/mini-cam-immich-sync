use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::immich::AuthMode;

const KEYRING_SERVICE: &str = "tech.jptr.MiniCamImmich";
const LEGACY_KEYRING_SERVICE: &str = "dev.covalent.MiniCamImmich";
const KEYRING_USER: &str = "credentials";
const KEYRING_TIMEOUT: Duration = Duration::from_millis(1500);
static KEYRING_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server_url: String,
    pub update_dates: bool,
    pub wipe_when_full: bool,
    pub auto_eject: bool,
    pub reencode_videos: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            update_dates: true,
            wipe_when_full: true,
            auto_eject: false,
            reencode_videos: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedCredentials {
    pub server_url: String,
    pub email: String,
    pub auth_mode: AuthMode,
    /// Password for password auth, or API key for API-key auth.
    pub secret: String,
}

fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("mini-cam-immich"))
}

fn config_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("config.json"))
}

fn credentials_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("credentials.json"))
}

pub fn load() -> Config {
    let Some(path) = config_path() else {
        return Config::default();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

pub fn save(config: &Config) {
    let Some(path) = config_path() else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(error) = std::fs::create_dir_all(parent) {
        tracing::warn!(%error, "could not create config directory");
        return;
    }
    match serde_json::to_string_pretty(config) {
        Ok(contents) => {
            if let Err(error) = std::fs::write(&path, contents) {
                tracing::warn!(%error, "could not write config");
            }
        }
        Err(error) => tracing::warn!(%error, "could not serialize config"),
    }
}

fn run_keyring<T, F>(operation: F) -> Result<T, keyring::Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, keyring::Error> + Send + 'static,
{
    if KEYRING_UNAVAILABLE.load(Ordering::Relaxed) {
        return Err(keyring::Error::PlatformFailure(Box::new(
            std::io::Error::other("system keyring unavailable"),
        )));
    }

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(operation());
    });
    match rx.recv_timeout(KEYRING_TIMEOUT) {
        Ok(result) => result,
        Err(_) => {
            KEYRING_UNAVAILABLE.store(true, Ordering::Relaxed);
            Err(keyring::Error::PlatformFailure(Box::new(
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "system keyring did not respond (it may be locked)",
                ),
            )))
        }
    }
}

fn read_fallback() -> Option<SavedCredentials> {
    let path = credentials_path()?;
    let contents = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&contents) {
        Ok(credentials) => Some(credentials),
        Err(error) => {
            tracing::warn!(%error, "saved local credentials are invalid");
            None
        }
    }
}

fn write_fallback(credentials: &SavedCredentials) -> Result<(), String> {
    let Some(dir) = config_dir() else {
        return Err("Could not determine the config directory.".into());
    };
    let path = dir.join("credentials.json");
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create the config directory: {error}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    let contents = serde_json::to_string(credentials)
        .map_err(|error| format!("Could not serialize credentials: {error}"))?;

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options
            .open(&path)
            .map_err(|error| format!("Could not write local credentials: {error}"))?;
        file.write_all(contents.as_bytes())
            .map_err(|error| format!("Could not write local credentials: {error}"))?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    #[cfg(not(unix))]
    {
        std::fs::write(&path, contents)
            .map_err(|error| format!("Could not write local credentials: {error}"))?;
    }

    Ok(())
}

fn remove_fallback() -> Result<(), String> {
    let Some(path) = credentials_path() else {
        return Ok(());
    };
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not remove local credentials: {error}")),
    }
}

pub fn load_credentials() -> Option<SavedCredentials> {
    let keyring_result = run_keyring(|| {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)?;
        entry.get_password()
    });
    match keyring_result {
        Ok(contents) => match serde_json::from_str::<SavedCredentials>(&contents) {
            Ok(credentials) => return Some(credentials),
            Err(error) => {
                tracing::warn!(%error, "saved keyring credentials are invalid; checking local fallback");
            }
        },
        Err(keyring::Error::NoEntry) => {
            // Migrate credentials saved under the old app id.
            match run_keyring(|| {
                let entry = keyring::Entry::new(LEGACY_KEYRING_SERVICE, KEYRING_USER)?;
                entry.get_password()
            }) {
                Ok(contents) => match serde_json::from_str::<SavedCredentials>(&contents) {
                    Ok(credentials) => {
                        let migrated = contents.clone();
                        let _ = run_keyring(move || {
                            let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)?;
                            entry.set_password(&migrated)
                        });
                        let _ = run_keyring(|| {
                            let entry = keyring::Entry::new(LEGACY_KEYRING_SERVICE, KEYRING_USER)?;
                            match entry.delete_credential() {
                                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                                Err(error) => Err(error),
                            }
                        });
                        return Some(credentials);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "saved legacy keyring credentials are invalid");
                    }
                },
                Err(keyring::Error::NoEntry) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not read the legacy system keyring entry");
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "could not read the system keyring; checking local fallback");
        }
    }
    read_fallback()
}

pub fn save_credentials(credentials: &SavedCredentials) -> Result<(), String> {
    let contents = serde_json::to_string(credentials)
        .map_err(|error| format!("Could not serialize credentials: {error}"))?;
    let keyring_result = run_keyring(move || {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)?;
        entry.set_password(&contents)
    });
    match keyring_result {
        Ok(()) => {
            let _ = remove_fallback();
            Ok(())
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "could not save credentials to the system keyring; saving to local fallback"
            );
            write_fallback(credentials)
        }
    }
}

fn delete_keyring_service(service: &'static str) -> Option<String> {
    if KEYRING_UNAVAILABLE.load(Ordering::Relaxed) {
        return None;
    }
    match run_keyring(move || {
        let entry = keyring::Entry::new(service, KEYRING_USER)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error),
        }
    }) {
        Ok(()) => None,
        Err(error) => {
            tracing::warn!(%error, "could not delete credentials from the system keyring");
            Some(format!(
                "Could not delete saved credentials from the system keyring: {error}"
            ))
        }
    }
}

pub fn delete_credentials() -> Result<(), String> {
    let errors: Vec<String> = [KEYRING_SERVICE, LEGACY_KEYRING_SERVICE]
        .into_iter()
        .filter_map(delete_keyring_service)
        .collect();
    let keyring_error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    let file_result = remove_fallback();
    match (keyring_error, file_result) {
        (None, Ok(())) => Ok(()),
        (Some(keyring), Err(file)) => Err(format!("{keyring}; {file}")),
        (Some(keyring), Ok(())) => Err(keyring),
        (None, Err(file)) => Err(file),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_enable_sync_options_but_not_auto_eject() {
        let config = Config::default();
        assert!(config.update_dates);
        assert!(config.wipe_when_full);
        assert!(!config.auto_eject);
        assert!(!config.reencode_videos);
    }

    #[test]
    fn old_config_defaults_new_checkbox_fields() {
        let config: Config = serde_json::from_str(r#"{"server_url":"http://immich"}"#).unwrap();
        assert_eq!(config.server_url, "http://immich");
        assert!(config.update_dates);
        assert!(config.wipe_when_full);
        assert!(!config.auto_eject);
        assert!(!config.reencode_videos);
    }

    #[test]
    fn config_roundtrip_keeps_checkbox_state() {
        let config = Config {
            server_url: "http://immich".into(),
            update_dates: false,
            wipe_when_full: false,
            auto_eject: true,
            reencode_videos: true,
        };
        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: Config = serde_json::from_str(&encoded).unwrap();
        assert!(!decoded.update_dates);
        assert!(!decoded.wipe_when_full);
        assert!(decoded.auto_eject);
        assert!(decoded.reencode_videos);
    }
}
