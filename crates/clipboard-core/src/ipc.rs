use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ErrorCode;
use crate::models::{
    ClipboardEntryDetail, ClipboardEntrySummary, DaemonEvent, DaemonStatus, EntryRevision,
    SourceApp, UsageStats,
};

/// IPC actions supported over the local Unix domain socket (PRD Section 6).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum IpcRequest {
    #[serde(rename = "history.list")]
    HistoryList {
        query: Option<String>,
        mime: Option<String>,
        source: Option<String>,
        limit: Option<usize>,
    },
    #[serde(rename = "history.search")]
    HistorySearch {
        query: String,
        mime: Option<String>,
        source: Option<String>,
        limit: Option<usize>,
    },
    #[serde(rename = "history.preview")]
    HistoryPreview { entry_id: Uuid },
    #[serde(rename = "content.preview")]
    ContentPreview { entry_id: Uuid },
    #[serde(rename = "history.sources")]
    HistorySources,
    #[serde(rename = "pin.set")]
    PinSet { entry_id: Uuid, pinned: bool },
    #[serde(rename = "pin.reorder")]
    PinReorder { ordered_entry_ids: Vec<Uuid> },
    #[serde(rename = "entry.update")]
    EntryUpdate {
        entry_id: Uuid,
        text: Option<String>,
        display_metadata: Option<serde_json::Value>,
    },
    #[serde(rename = "entry.revisions")]
    EntryRevisions { entry_id: Uuid },
    #[serde(rename = "clipboard.copy")]
    ClipboardCopy { entry_id: Uuid },
    #[serde(rename = "history.delete")]
    HistoryDelete { entry_id: Uuid },
    #[serde(rename = "history.clear_unpinned")]
    HistoryClearUnpinned { confirm: bool },
    #[serde(rename = "history.usage")]
    HistoryUsage { entry_id: Uuid },
    #[serde(rename = "daemon.status")]
    DaemonStatus,
    #[serde(rename = "daemon.control")]
    DaemonControl { action: ServiceAction },
    #[serde(rename = "daemon.events")]
    DaemonEvents { limit: Option<usize> },
    #[serde(rename = "settings.get")]
    SettingsGet,
    #[serde(rename = "settings.update")]
    SettingsUpdate {
        db_path: Option<PathBuf>,
        retention_max_unpinned: Option<usize>,
        cleanup_interval: Option<u64>,
        log_level: Option<String>,
    },
    #[serde(rename = "settings.reload")]
    SettingsReload,
    #[serde(rename = "history.subscribe")]
    HistorySubscribe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

/// Envelope returned by the daemon over IPC with HTTP-equivalent status code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<IpcPayload>,
}

impl IpcResponse {
    pub fn ok(payload: IpcPayload) -> Self {
        Self {
            status: 200,
            error_code: None,
            error_message: None,
            data: Some(payload),
        }
    }

    pub fn err(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status: code.status_code(),
            error_code: Some(code),
            error_message: Some(message.into()),
            data: None,
        }
    }
}

/// Typed response payloads for each IPC method.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcPayload {
    HistoryList {
        entries: Vec<ClipboardEntrySummary>,
    },
    HistoryPreview {
        entry: ClipboardEntryDetail,
    },
    HistorySources {
        sources: Vec<SourceApp>,
        mime_types: Vec<String>,
    },
    PinSet {
        entry: ClipboardEntrySummary,
    },
    PinReorder {
        pinned_entries: Vec<ClipboardEntrySummary>,
    },
    EntryUpdate {
        entry_version: EntryRevision,
        entry: ClipboardEntrySummary,
    },
    EntryRevisions {
        revisions: Vec<EntryRevision>,
    },
    ClipboardCopy {
        usage: UsageStats,
    },
    HistoryDelete {
        deleted: bool,
    },
    HistoryClearUnpinned {
        deleted_count: usize,
    },
    HistoryUsage {
        usage: UsageStats,
    },
    DaemonStatus {
        status: DaemonStatus,
    },
    DaemonControl {
        status: String,
    },
    DaemonEvents {
        events: Vec<DaemonEvent>,
    },
    Settings {
        db_path: PathBuf,
        retention_max_unpinned: usize,
        cleanup_interval: u64,
        log_level: String,
    },
    SettingsReload {
        applied: bool,
    },
    Subscribed {
        revision: u64,
    },
}

/// Push event emitted on a subscribed IPC stream when history changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryChangeNotification {
    pub event: String,
    pub revision: u64,
    pub entry_id: Option<Uuid>,
}
