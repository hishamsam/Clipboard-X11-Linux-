use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, ErrorCode, Result};

/// Validated daemon and storage configuration (F7.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    /// Path to the shared machine SQLite database file.
    pub db_path: PathBuf,
    /// Path to the local Unix domain socket for IPC.
    pub socket_path: PathBuf,
    /// Maximum number of unpinned entries retained (MVP default: 50).
    pub retention_max_unpinned: usize,
    /// Interval in seconds for background retention and lightweight FTS5 maintenance.
    pub cleanup_interval_secs: u64,
    /// Logging level: DEBUG, INFO, WARN, or ERROR.
    pub log_level: String,
    /// Systemd unit name controlled via `daemon.control`.
    pub systemd_unit: String,
    /// Whether systemd control runs in `--user` mode (useful for non-root desktop sessions).
    pub systemd_user_mode: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let data_dir = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
            })
            .unwrap_or_else(|| PathBuf::from("/var/lib"));

        Self {
            db_path: data_dir
                .join("sejarah-clipboard-x11")
                .join("clipboard.db"),
            socket_path: runtime_dir.join("sejarah-clipboard-x11.sock"),
            retention_max_unpinned: 50,
            cleanup_interval_secs: 300,
            log_level: "INFO".to_string(),
            systemd_unit: "sejarah-clipboard-x11.service".to_string(),
            systemd_user_mode: false,
        }
    }
}

/// Partial settings update payload for `settings.update`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    pub db_path: Option<PathBuf>,
    pub retention_max_unpinned: Option<usize>,
    pub cleanup_interval: Option<u64>,
    pub log_level: Option<String>,
}

impl DaemonConfig {
    /// Loads configuration from TOML file, returning `CoreError(InvalidConfig)` on parse or validation error.
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|e| {
            CoreError::new(
                ErrorCode::InvalidConfig,
                format!("Gagal membaca fail konfigurasi {}: {e}", path.display()),
            )
        })?;
        let mut cfg: Self = toml::from_str(&raw).map_err(|e| {
            CoreError::new(
                ErrorCode::InvalidConfig,
                format!("Format TOML konfigurasi tidak sah: {e}"),
            )
        })?;
        cfg.log_level = cfg.log_level.trim().to_ascii_uppercase();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Persists the configuration as TOML cleanly.
    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    CoreError::new(
                        ErrorCode::InvalidConfig,
                        format!("Gagal mencipta direktori konfigurasi: {e}"),
                    )
                })?;
            }
        }
        let encoded = toml::to_string_pretty(self).map_err(|e| {
            CoreError::new(
                ErrorCode::InvalidConfig,
                format!("Gagal menyusun konfigurasi TOML: {e}"),
            )
        })?;
        fs::write(path, encoded).map_err(|e| {
            CoreError::new(
                ErrorCode::InvalidConfig,
                format!("Gagal menulis fail konfigurasi: {e}"),
            )
        })?;
        Ok(())
    }

    /// Returns a cloned config with validated patch fields applied.
    pub fn with_patch(&self, patch: &SettingsPatch) -> Result<Self> {
        let mut next = self.clone();
        if let Some(db_path) = &patch.db_path {
            next.db_path = db_path.clone();
        }
        if let Some(limit) = patch.retention_max_unpinned {
            next.retention_max_unpinned = limit;
        }
        if let Some(interval) = patch.cleanup_interval {
            next.cleanup_interval_secs = interval;
        }
        if let Some(level) = &patch.log_level {
            next.log_level = level.trim().to_ascii_uppercase();
        }
        next.validate()?;
        Ok(next)
    }

    /// Validates business rules (F7.3): writable DB path, positive retention & cleanup interval, valid log level.
    pub fn validate(&self) -> Result<()> {
        if self.db_path.as_os_str().is_empty() {
            return Err(CoreError::new(
                ErrorCode::InvalidConfig,
                "Laluan pangkalan data tidak boleh kosong",
            ));
        }

        if self.retention_max_unpinned == 0 {
            return Err(CoreError::new(
                ErrorCode::InvalidConfig,
                "Had retensi tidak dipin mesti integer positif (> 0)",
            ));
        }

        if self.cleanup_interval_secs == 0 {
            return Err(CoreError::new(
                ErrorCode::InvalidConfig,
                "Selang pembersihan mesti integer positif (> 0 saat)",
            ));
        }

        let normalized_level = self.log_level.trim().to_ascii_uppercase();
        if !matches!(
            normalized_level.as_str(),
            "DEBUG" | "INFO" | "WARN" | "ERROR"
        ) {
            return Err(CoreError::new(
                ErrorCode::InvalidConfig,
                format!(
                    "Tahap log tidak sah '{}'; gunakan DEBUG, INFO, WARN atau ERROR",
                    self.log_level
                ),
            ));
        }

        if self.socket_path.as_os_str().is_empty() {
            return Err(CoreError::new(
                ErrorCode::InvalidConfig,
                "Laluan soket IPC tidak boleh kosong",
            ));
        }

        // Verify the database path or its parent directory is writable.
        if self.db_path.exists() {
            let meta = fs::metadata(&self.db_path).map_err(|e| {
                CoreError::new(
                    ErrorCode::InvalidConfig,
                    format!("Tidak dapat mengakses laluan pangkalan data: {e}"),
                )
            })?;
            if meta.is_dir() {
                return Err(CoreError::new(
                    ErrorCode::InvalidConfig,
                    "Laluan pangkalan data merujuk kepada direktori, bukan fail",
                ));
            }
            fs::OpenOptions::new()
                .write(true)
                .open(&self.db_path)
                .map_err(|e| {
                    CoreError::new(
                        ErrorCode::InvalidConfig,
                        format!("Fail pangkalan data tidak boleh ditulis: {e}"),
                    )
                })?;
        } else {
            let parent = self.db_path.parent().ok_or_else(|| {
                CoreError::new(
                    ErrorCode::InvalidConfig,
                    "Laluan pangkalan data tiada direktori induk yang sah",
                )
            })?;
            if !parent.as_os_str().is_empty() {
                if !parent.exists() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CoreError::new(
                            ErrorCode::InvalidConfig,
                            format!(
                                "Direktori induk pangkalan data '{}' tidak boleh dicipta: {e}",
                                parent.display()
                            ),
                        )
                    })?;
                }
                // Probe write permission in the parent directory.
                let probe_path =
                    parent.join(format!(".clipboard_write_probe_{}", std::process::id()));
                fs::write(&probe_path, b"").map_err(|e| {
                    CoreError::new(
                        ErrorCode::InvalidConfig,
                        format!(
                            "Direktori '{}' tidak boleh ditulis oleh daemon: {e}",
                            parent.display()
                        ),
                    )
                })?;
                let _ = fs::remove_file(&probe_path);
            }
        }

        Ok(())
    }
}
