use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Structured error codes aligned with the PRD IPC and internal module contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    X11Unavailable,
    XfixesUnavailable,
    EmptyPayload,
    DbWriteFailed,
    FtsUnavailable,
    FtsSyncFailed,
    InvalidFilter,
    InvalidFtsQuery,
    EntryNotFound,
    InvalidPinOrder,
    InvalidEdit,
    EntryNotPinned,
    EntryPinned,
    UnsupportedContent,
    NoRestorableTarget,
    ConfirmationRequired,
    RetentionFailed,
    InvalidConfig,
    ReloadFailed,
    PermissionDenied,
    ServiceControlFailed,
    InvalidRequest,
    InternalError,
}

impl ErrorCode {
    /// Returns the HTTP-style status code mapped to IPC responses in PRD Section 6.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::InvalidFilter
            | Self::InvalidFtsQuery
            | Self::InvalidPinOrder
            | Self::InvalidEdit
            | Self::UnsupportedContent
            | Self::ConfirmationRequired
            | Self::InvalidConfig
            | Self::InvalidRequest
            | Self::EmptyPayload => 400,
            Self::PermissionDenied => 403,
            Self::EntryNotFound => 404,
            Self::EntryNotPinned | Self::EntryPinned | Self::NoRestorableTarget => 409,
            Self::X11Unavailable
            | Self::XfixesUnavailable
            | Self::DbWriteFailed
            | Self::FtsUnavailable
            | Self::FtsSyncFailed
            | Self::RetentionFailed
            | Self::ReloadFailed
            | Self::ServiceControlFailed
            | Self::InternalError => 500,
        }
    }

    /// Canonical string representation of the error code.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::X11Unavailable => "X11_UNAVAILABLE",
            Self::XfixesUnavailable => "XFIXES_UNAVAILABLE",
            Self::EmptyPayload => "EMPTY_PAYLOAD",
            Self::DbWriteFailed => "DB_WRITE_FAILED",
            Self::FtsUnavailable => "FTS_UNAVAILABLE",
            Self::FtsSyncFailed => "FTS_SYNC_FAILED",
            Self::InvalidFilter => "INVALID_FILTER",
            Self::InvalidFtsQuery => "INVALID_FTS_QUERY",
            Self::EntryNotFound => "ENTRY_NOT_FOUND",
            Self::InvalidPinOrder => "INVALID_PIN_ORDER",
            Self::InvalidEdit => "INVALID_EDIT",
            Self::EntryNotPinned => "ENTRY_NOT_PINNED",
            Self::EntryPinned => "ENTRY_PINNED",
            Self::UnsupportedContent => "UNSUPPORTED_CONTENT",
            Self::NoRestorableTarget => "NO_RESTORABLE_TARGET",
            Self::ConfirmationRequired => "CONFIRMATION_REQUIRED",
            Self::RetentionFailed => "RETENTION_FAILED",
            Self::InvalidConfig => "INVALID_CONFIG",
            Self::ReloadFailed => "RELOAD_FAILED",
            Self::PermissionDenied => "PERMISSION_DENIED",
            Self::ServiceControlFailed => "SERVICE_CONTROL_FAILED",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::InternalError => "INTERNAL_ERROR",
        }
    }
}

/// Core error type for clipboard storage, validation, and IPC handling.
#[derive(Debug, Error)]
#[error("{code:?}: {message}")]
pub struct CoreError {
    pub code: ErrorCode,
    pub message: String,
}

impl CoreError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn db_write(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DbWriteFailed, message)
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::new(ErrorCode::DbWriteFailed, err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;
