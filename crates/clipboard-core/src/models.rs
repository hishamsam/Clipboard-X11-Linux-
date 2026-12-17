use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// High-level content classification for UI icons and preview rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    PlainText,
    CodeOrPath,
    Html,
    FileUri,
    ImagePng,
    ImageJpeg,
    CustomMime,
}

/// Source X11 application metadata (`source_apps`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceApp {
    pub id: Uuid,
    pub wm_class: String,
    pub display_name: Option<String>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// A single MIME target captured from X11 selection or restored on copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedTarget {
    pub mime_type: String,
    pub payload_bytes: Vec<u8>,
    pub is_primary: bool,
}

/// Input payload passed to `ClipboardStore::write_entry`.
#[derive(Debug, Clone)]
pub struct CaptureInput {
    pub selection: String,
    pub source_wm_class: Option<String>,
    pub source_display_name: Option<String>,
    pub x11_owner_window: Option<String>,
    pub captured_at: DateTime<Utc>,
    pub targets: Vec<CapturedTarget>,
}

/// Stored MIME target row (`entry_mime_payloads`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryMimePayload {
    pub id: Uuid,
    pub entry_id: Uuid,
    pub mime_type: String,
    pub payload_text: Option<String>,
    pub payload_blob_b64: Option<String>,
    pub byte_size: i64,
    pub content_hash: String,
    pub is_primary: bool,
    pub created_at: DateTime<Utc>,
}

/// Revision row created when editing a pinned entry (`entry_revisions`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryRevision {
    pub id: Uuid,
    pub entry_id: Uuid,
    pub revision_no: i64,
    pub content_text: String,
    pub content_hash: String,
    pub edited_at: DateTime<Utc>,
}

/// Summary & list representation of a `clipboard_entries` row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardEntrySummary {
    pub id: Uuid,
    pub content_hash: String,
    pub primary_mime: String,
    pub content_kind: ContentKind,
    pub preview_text: String,
    pub highlighted_snippet: Option<String>,
    pub byte_size: i64,
    pub is_pinned: bool,
    pub pinned_order: Option<i64>,
    pub source_app_id: Option<Uuid>,
    pub source_wm_class: Option<String>,
    pub source_display_name: Option<String>,
    pub x11_owner_window: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    pub use_count: i64,
    pub edited_at: Option<DateTime<Utc>>,
}

/// Detailed file entry extracted from `text/uri-list` without modifying files on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileUriItem {
    pub uri: String,
    pub path: Option<String>,
    pub file_name: String,
    pub byte_size: Option<u64>,
    pub exists: bool,
}

/// Typed preview payload returned to the UI without updating usage counters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "preview_type", rename_all = "snake_case")]
pub enum PreviewPayload {
    Text {
        text: String,
        is_monospace: bool,
    },
    Html {
        simplified_text: String,
        raw_html: String,
        has_scripts_stripped: bool,
    },
    Image {
        mime_type: String,
        image_base64: String,
        byte_size: usize,
        decode_placeholder: bool,
    },
    FileUris {
        items: Vec<FileUriItem>,
        raw_text: String,
    },
    Custom {
        mime_type: String,
        byte_size: usize,
        utf8_preview: Option<String>,
        hex_preview: String,
    },
}

/// Full entry detail returned by `history.preview` and `content.preview`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardEntryDetail {
    pub summary: ClipboardEntrySummary,
    pub preview: PreviewPayload,
    pub mime_targets: Vec<String>,
    pub revisions: Vec<EntryRevision>,
}

/// Non-content daemon operational event (`daemon_events`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonEvent {
    pub id: Uuid,
    pub level: String,
    pub event_code: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// Daemon status summary (`daemon.status`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub status: String,
    pub version: String,
    pub entry_count: i64,
    pub pinned_count: i64,
    pub unpinned_count: i64,
    pub db_size_bytes: u64,
    pub last_error: Option<DaemonEvent>,
    pub x11_connected: bool,
}

/// Usage metadata returned by `clipboard.copy` and `history.usage`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageStats {
    pub entry_id: Uuid,
    pub last_used_at: DateTime<Utc>,
    pub use_count: i64,
}
