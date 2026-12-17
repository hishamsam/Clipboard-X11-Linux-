pub mod config;
pub mod db;
pub mod error;
pub mod ipc;
pub mod mime;
pub mod models;

pub use config::{DaemonConfig, SettingsPatch};
pub use db::{ClipboardStore, WriteOutcome};
pub use error::{CoreError, ErrorCode, Result};
pub use ipc::{
    HistoryChangeNotification, IpcPayload, IpcRequest, IpcResponse, ServiceAction,
};
pub use models::{
    CaptureInput, CapturedTarget, ClipboardEntryDetail, ClipboardEntrySummary, ContentKind,
    DaemonEvent, DaemonStatus, EntryMimePayload, EntryRevision, FileUriItem, PreviewPayload,
    SourceApp, UsageStats,
};
