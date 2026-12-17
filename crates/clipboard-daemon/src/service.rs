use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use clipboard_core::{
    CaptureInput, ClipboardStore, CoreError, DaemonConfig, DaemonStatus, ErrorCode,
    HistoryChangeNotification, IpcPayload, IpcRequest, IpcResponse, ServiceAction, SettingsPatch,
    WriteOutcome,
};
use tokio::sync::broadcast;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::x11::{X11EventMsg, X11Handle};

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shared state driving IPC requests, X11 capture writes, and scheduled maintenance.
#[derive(Clone)]
pub struct DaemonState {
    pub store: Arc<Mutex<ClipboardStore>>,
    pub config: Arc<RwLock<DaemonConfig>>,
    pub config_path: Option<PathBuf>,
    pub x11: Option<Arc<X11Handle>>,
    pub x11_connected: Arc<AtomicBool>,
    pub revision: Arc<AtomicU64>,
    pub change_tx: broadcast::Sender<HistoryChangeNotification>,
    pub daemon_uid: u32,
}

impl DaemonState {
    pub fn new(
        store: ClipboardStore,
        config: DaemonConfig,
        config_path: Option<PathBuf>,
        x11: Option<X11Handle>,
    ) -> Self {
        let (change_tx, _) = broadcast::channel(128);
        let x11_connected = Arc::new(AtomicBool::new(x11.is_some()));
        let daemon_uid = unsafe { libc::getuid() };
        Self {
            store: Arc::new(Mutex::new(store)),
            config: Arc::new(RwLock::new(config)),
            config_path,
            x11: x11.map(Arc::new),
            x11_connected,
            revision: Arc::new(AtomicU64::new(1)),
            change_tx,
            daemon_uid,
        }
    }

    /// Processes a captured clipboard event from the X11 XFixes loop.
    pub fn handle_x11_event(&self, msg: X11EventMsg) -> bool {
        match msg {
            X11EventMsg::Captured(input) => {
                self.record_capture(input);
                true
            }
            X11EventMsg::FatalError { code, message } => {
                self.x11_connected.store(false, Ordering::SeqCst);
                if let Ok(mut store) = self.store.lock() {
                    let _ = store.log_event("ERROR", code.as_str(), &message);
                }
                error!(code = code.as_str(), "{message}");
                false
            }
        }
    }

    /// Writes a captured clipboard entry into SQLite WAL store and broadcasts UI notification.
    pub fn record_capture(&self, input: CaptureInput) {
        let max_unpinned = self
            .config
            .read()
            .map(|c| c.retention_max_unpinned)
            .unwrap_or(50);

        let outcome = {
            let Ok(mut store) = self.store.lock() else {
                error!("Kunci stor clipboard rosak");
                return;
            };
            match store.write_entry(input, max_unpinned) {
                Ok(out) => out,
                Err(e) if e.code == ErrorCode::EmptyPayload => return,
                Err(e) => {
                    let _ = store.log_event("ERROR", e.code.as_str(), &e.message);
                    error!(code = e.code.as_str(), error = %e.message, "Gagal merakam entri clipboard");
                    return;
                }
            }
        };

        let event_name = match outcome {
            WriteOutcome::Created(_) => "entry_created",
            WriteOutcome::Merged(_) => "entry_reused",
        };
        self.emit_change(event_name, Some(outcome.entry_id()));
    }

    /// Runs scheduled retention and lightweight FTS5 optimization (F6.4).
    pub fn run_scheduled_maintenance(&self) {
        let max_unpinned = self
            .config
            .read()
            .map(|c| c.retention_max_unpinned)
            .unwrap_or(50);
        let deleted = {
            let Ok(mut store) = self.store.lock() else {
                return;
            };
            let deleted = match store.run_retention(max_unpinned) {
                Ok(n) => n,
                Err(e) => {
                    let _ = store.log_event("ERROR", e.code.as_str(), &e.message);
                    warn!(error = %e.message, "Tugas retensi berjadual gagal");
                    0
                }
            };
            if let Err(e) = store.run_fts_maintenance() {
                let _ = store.log_event("WARN", e.code.as_str(), &e.message);
                warn!(error = %e.message, "Penyelenggaraan ringan FTS5 gagal");
            }
            deleted
        };

        if deleted > 0 {
            info!(deleted, "Pembersihan retensi berjadual selesai");
            self.emit_change("retention_cleanup", None);
        }
    }

    /// Executes an IPC request with peer UID authorization checks.
    pub async fn handle_ipc_request(&self, req: IpcRequest, peer_uid: u32) -> IpcResponse {
        match req {
            IpcRequest::HistoryList {
                query,
                mime,
                source,
                limit,
            } => self.exec_store(move |store| {
                let entries = store.list_history(
                    query.as_deref(),
                    mime.as_deref(),
                    source.as_deref(),
                    limit.unwrap_or(200),
                )?;
                Ok(IpcPayload::HistoryList { entries })
            }),
            IpcRequest::HistorySearch {
                query,
                mime,
                source,
                limit,
            } => self.exec_store(move |store| {
                let entries = store.list_history(
                    Some(&query),
                    mime.as_deref(),
                    source.as_deref(),
                    limit.unwrap_or(200),
                )?;
                Ok(IpcPayload::HistoryList { entries })
            }),
            IpcRequest::HistoryPreview { entry_id } | IpcRequest::ContentPreview { entry_id } => {
                self.exec_store(move |store| {
                    let entry = store.get_entry_detail(entry_id)?;
                    Ok(IpcPayload::HistoryPreview { entry })
                })
            }
            IpcRequest::HistorySources => self.exec_store(|store| {
                let (sources, mime_types) = store.list_sources_and_mimes()?;
                Ok(IpcPayload::HistorySources {
                    sources,
                    mime_types,
                })
            }),
            IpcRequest::PinSet { entry_id, pinned } => {
                let res = self.exec_store_mut(move |store| {
                    let entry = store.set_pin(entry_id, pinned)?;
                    Ok(IpcPayload::PinSet { entry })
                });
                if res.status == 200 {
                    self.emit_change("pin_updated", Some(entry_id));
                }
                res
            }
            IpcRequest::PinReorder { ordered_entry_ids } => {
                let res = self.exec_store_mut(move |store| {
                    let pinned_entries = store.reorder_pins(&ordered_entry_ids)?;
                    Ok(IpcPayload::PinReorder { pinned_entries })
                });
                if res.status == 200 {
                    self.emit_change("pin_reordered", None);
                }
                res
            }
            IpcRequest::EntryUpdate {
                entry_id,
                text,
                display_metadata,
            } => {
                let res = self.exec_store_mut(move |store| {
                    let (entry_version, entry) =
                        store.update_pinned_entry(entry_id, text, display_metadata)?;
                    Ok(IpcPayload::EntryUpdate {
                        entry_version,
                        entry,
                    })
                });
                if res.status == 200 {
                    self.emit_change("entry_edited", Some(entry_id));
                }
                res
            }
            IpcRequest::EntryRevisions { entry_id } => self.exec_store(move |store| {
                let revisions = store.get_entry_revisions(entry_id)?;
                Ok(IpcPayload::EntryRevisions { revisions })
            }),
            IpcRequest::ClipboardCopy { entry_id } => self.handle_clipboard_copy(entry_id).await,
            IpcRequest::HistoryDelete { entry_id } => {
                if let Err(resp) = self.require_authorized(peer_uid, "history.delete") {
                    return resp;
                }
                let res = self.exec_store_mut(move |store| {
                    store.delete_entry(entry_id)?;
                    Ok(IpcPayload::HistoryDelete { deleted: true })
                });
                if res.status == 200 {
                    self.emit_change("entry_deleted", Some(entry_id));
                }
                res
            }
            IpcRequest::HistoryClearUnpinned { confirm } => {
                if let Err(resp) = self.require_authorized(peer_uid, "history.clear_unpinned") {
                    return resp;
                }
                let res = self.exec_store_mut(move |store| {
                    let deleted_count = store.clear_unpinned(confirm)?;
                    let _ = store.log_event(
                        "INFO",
                        "HISTORY_CLEARED",
                        &format!("Mengosongkan {deleted_count} entri tidak dipin"),
                    );
                    Ok(IpcPayload::HistoryClearUnpinned { deleted_count })
                });
                if res.status == 200 {
                    self.emit_change("history_cleared", None);
                }
                res
            }
            IpcRequest::HistoryUsage { entry_id } => self.exec_store(move |store| {
                let usage = store.get_usage(entry_id)?;
                Ok(IpcPayload::HistoryUsage { usage })
            }),
            IpcRequest::DaemonStatus => {
                let x11_ok = self.x11_connected.load(Ordering::SeqCst);
                self.exec_store(move |store| {
                    let (entry_count, pinned_count, unpinned_count, db_size_bytes) =
                        store.stats()?;
                    let last_error = store.last_error_event()?;
                    Ok(IpcPayload::DaemonStatus {
                        status: DaemonStatus {
                            status: if x11_ok {
                                "Aktif".to_string()
                            } else {
                                "Ralat X11".to_string()
                            },
                            version: DAEMON_VERSION.to_string(),
                            entry_count,
                            pinned_count,
                            unpinned_count,
                            db_size_bytes,
                            last_error,
                            x11_connected: x11_ok,
                        },
                    })
                })
            }
            IpcRequest::DaemonEvents { limit } => self.exec_store(move |store| {
                let events = store.list_events(limit.unwrap_or(30))?;
                Ok(IpcPayload::DaemonEvents { events })
            }),
            IpcRequest::DaemonControl { action } => {
                if let Err(resp) = self.require_authorized(peer_uid, "daemon.control") {
                    return resp;
                }
                self.handle_daemon_control(action)
            }
            IpcRequest::SettingsGet => {
                let cfg = self.config.read().unwrap().clone();
                IpcResponse::ok(IpcPayload::Settings {
                    db_path: cfg.db_path,
                    retention_max_unpinned: cfg.retention_max_unpinned,
                    cleanup_interval: cfg.cleanup_interval_secs,
                    log_level: cfg.log_level,
                })
            }
            IpcRequest::SettingsUpdate {
                db_path,
                retention_max_unpinned,
                cleanup_interval,
                log_level,
            } => {
                if let Err(resp) = self.require_authorized(peer_uid, "settings.update") {
                    return resp;
                }
                self.handle_settings_update(SettingsPatch {
                    db_path,
                    retention_max_unpinned,
                    cleanup_interval,
                    log_level,
                })
            }
            IpcRequest::SettingsReload => {
                if let Err(resp) = self.require_authorized(peer_uid, "settings.reload") {
                    return resp;
                }
                self.handle_settings_reload()
            }
            IpcRequest::HistorySubscribe => IpcResponse::ok(IpcPayload::Subscribed {
                revision: self.revision.load(Ordering::SeqCst),
            }),
        }
    }

    async fn handle_clipboard_copy(&self, entry_id: Uuid) -> IpcResponse {
        let targets = {
            let Ok(store) = self.store.lock() else {
                return IpcResponse::err(ErrorCode::InternalError, "Kunci stor rosak");
            };
            match store.get_entry_raw_targets(entry_id) {
                Ok(t) => t,
                Err(e) => return IpcResponse::err(e.code, e.message),
            }
        };

        if targets.is_empty() {
            return IpcResponse::err(
                ErrorCode::NoRestorableTarget,
                "Tiada sasaran MIME yang boleh dipulihkan",
            );
        }

        let Some(ref x11) = self.x11 else {
            return IpcResponse::err(
                ErrorCode::X11Unavailable,
                "Pelayan X11 tidak disambungkan",
            );
        };

        if let Err(e) = x11.restore_clipboard(targets).await {
            return IpcResponse::err(e.code, e.message);
        }

        // Only update last_used_at and use_count AFTER X11 restore succeeded (F5.1).
        let res = self.exec_store_mut(move |store| {
            let usage = store.mark_entry_copied(entry_id)?;
            Ok(IpcPayload::ClipboardCopy { usage })
        });
        if res.status == 200 {
            self.emit_change("entry_copied", Some(entry_id));
        }
        res
    }

    fn handle_settings_update(&self, patch: SettingsPatch) -> IpcResponse {
        let current = self.config.read().unwrap().clone();
        let next = match current.with_patch(&patch) {
            Ok(cfg) => cfg,
            Err(e) => return IpcResponse::err(e.code, e.message),
        };

        if let Some(ref path) = self.config_path {
            if let Err(e) = next.save_to_file(path) {
                return IpcResponse::err(e.code, e.message);
            }
        }

        {
            let mut guard = self.config.write().unwrap();
            *guard = next.clone();
        }

        if let Ok(mut store) = self.store.lock() {
            let _ = store.sync_app_settings(&next);
            let _ = store.log_event(
                "INFO",
                "SETTINGS_UPDATED",
                "Konfigurasi daemon dikemas kini dan disahkan",
            );
        }

        IpcResponse::ok(IpcPayload::Settings {
            db_path: next.db_path,
            retention_max_unpinned: next.retention_max_unpinned,
            cleanup_interval: next.cleanup_interval_secs,
            log_level: next.log_level,
        })
    }

    fn handle_settings_reload(&self) -> IpcResponse {
        let Some(ref path) = self.config_path else {
            // No external config file; re-validate active config.
            let cfg = self.config.read().unwrap().clone();
            return match cfg.validate() {
                Ok(()) => IpcResponse::ok(IpcPayload::SettingsReload { applied: true }),
                Err(e) => IpcResponse::err(e.code, e.message),
            };
        };

        let next = match DaemonConfig::load_from_file(path) {
            Ok(cfg) => cfg,
            Err(e) => {
                // Keep old active configuration intact on validation error (F7.3).
                if let Ok(mut store) = self.store.lock() {
                    let _ = store.log_event("WARN", e.code.as_str(), &e.message);
                }
                return IpcResponse::err(e.code, e.message);
            }
        };

        {
            let mut guard = self.config.write().unwrap();
            *guard = next.clone();
        }

        if let Ok(mut store) = self.store.lock() {
            if let Err(e) = store.sync_app_settings(&next) {
                return IpcResponse::err(ErrorCode::ReloadFailed, e.message);
            }
            let _ = store.log_event("INFO", "SETTINGS_RELOADED", "Konfigurasi berjaya dimuat semula");
        }

        IpcResponse::ok(IpcPayload::SettingsReload { applied: true })
    }

    fn handle_daemon_control(&self, action: ServiceAction) -> IpcResponse {
        let cfg = self.config.read().unwrap().clone();
        let verb = match action {
            ServiceAction::Start => "start",
            ServiceAction::Stop => "stop",
            ServiceAction::Restart => "restart",
        };

        let mut cmd = Command::new("systemctl");
        if cfg.systemd_user_mode {
            cmd.arg("--user");
        }
        cmd.arg(verb).arg(&cfg.systemd_unit);

        let output = match cmd.output() {
            Ok(out) => out,
            Err(e) => {
                let msg = format!("Gagal memanggil systemctl: {e}");
                if let Ok(mut store) = self.store.lock() {
                    let _ = store.log_event("ERROR", "SERVICE_CONTROL_FAILED", &msg);
                }
                return IpcResponse::err(ErrorCode::ServiceControlFailed, msg);
            }
        };

        if output.status.success() {
            if let Ok(mut store) = self.store.lock() {
                let _ = store.log_event(
                    "INFO",
                    "SERVICE_CONTROL",
                    &format!("Tindakan systemd '{verb}' berjaya untuk {}", cfg.systemd_unit),
                );
            }
            return IpcResponse::ok(IpcPayload::DaemonControl {
                status: format!("{verb}:ok"),
            });
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        let is_perm_denied = lower.contains("access denied")
            || lower.contains("permission denied")
            || lower.contains("authentication")
            || lower.contains("polkit")
            || output.status.code() == Some(4);

        let code = if is_perm_denied {
            ErrorCode::PermissionDenied
        } else {
            ErrorCode::ServiceControlFailed
        };

        if let Ok(mut store) = self.store.lock() {
            let _ = store.log_event("ERROR", code.as_str(), &stderr);
        }
        IpcResponse::err(
            code,
            if stderr.is_empty() {
                format!("Tindakan systemctl '{verb}' gagal")
            } else {
                stderr
            },
        )
    }

    fn require_authorized(&self, peer_uid: u32, action: &str) -> Result<(), IpcResponse> {
        if peer_uid == self.daemon_uid || peer_uid == 0 {
            return Ok(());
        }
        let msg = format!(
            "UID {peer_uid} tidak dibenarkan melaksanakan tindakan '{action}'"
        );
        if let Ok(mut store) = self.store.lock() {
            let _ = store.log_event("WARN", "PERMISSION_DENIED", &msg);
        }
        Err(IpcResponse::err(ErrorCode::PermissionDenied, msg))
    }

    fn emit_change(&self, event: &str, entry_id: Option<Uuid>) {
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.change_tx.send(HistoryChangeNotification {
            event: event.to_string(),
            revision: rev,
            entry_id,
        });
    }

    fn exec_store<F>(&self, f: F) -> IpcResponse
    where
        F: FnOnce(&ClipboardStore) -> Result<IpcPayload, CoreError>,
    {
        let Ok(store) = self.store.lock() else {
            return IpcResponse::err(ErrorCode::InternalError, "Kunci stor rosak");
        };
        match f(&store) {
            Ok(payload) => IpcResponse::ok(payload),
            Err(e) => IpcResponse::err(e.code, e.message),
        }
    }

    fn exec_store_mut<F>(&self, f: F) -> IpcResponse
    where
        F: FnOnce(&mut ClipboardStore) -> Result<IpcPayload, CoreError>,
    {
        let Ok(mut store) = self.store.lock() else {
            return IpcResponse::err(ErrorCode::InternalError, "Kunci stor rosak");
        };
        match f(&mut store) {
            Ok(payload) => IpcResponse::ok(payload),
            Err(e) => IpcResponse::err(e.code, e.message),
        }
    }
}
