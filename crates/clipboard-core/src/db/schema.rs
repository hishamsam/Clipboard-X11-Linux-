use rusqlite::Connection;

use crate::error::{CoreError, ErrorCode, Result};

/// Initializes SQLite WAL mode, verifies FTS5 support, and creates all PRD Section 8 tables/indexes.
pub fn initialize_database(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 5000;
        ",
    )?;

    // Verify FTS5 module is compiled and enabled before creating virtual tables.
    let fts5_enabled: i64 = conn
        .query_row(
            "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if fts5_enabled == 0 {
        return Err(CoreError::new(
            ErrorCode::FtsUnavailable,
            "Sambungan SQLite FTS5 tidak tersedia dalam pustaka SQLite semasa",
        ));
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS source_apps (
            id TEXT PRIMARY KEY,
            wm_class TEXT UNIQUE NOT NULL,
            display_name TEXT,
            first_seen_at TEXT NOT NULL,
            last_seen_at TEXT NOT NULL
        );

        CREATE UNIQUE INDEX IF NOT EXISTS uq_source_wm_class
            ON source_apps (wm_class);
        CREATE INDEX IF NOT EXISTS idx_source_last_seen
            ON source_apps (last_seen_at DESC);

        CREATE TABLE IF NOT EXISTS clipboard_entries (
            id TEXT PRIMARY KEY,
            content_hash TEXT NOT NULL,
            primary_mime TEXT NOT NULL,
            preview_text TEXT NOT NULL DEFAULT '',
            search_text TEXT NOT NULL DEFAULT '',
            html_text TEXT NOT NULL DEFAULT '',
            file_paths TEXT NOT NULL DEFAULT '',
            byte_size INTEGER NOT NULL,
            is_pinned INTEGER NOT NULL DEFAULT 0,
            pinned_order INTEGER NULL,
            source_app_id TEXT NULL REFERENCES source_apps(id) ON DELETE SET NULL,
            x11_owner_window TEXT NULL,
            created_at TEXT NOT NULL,
            last_used_at TEXT NOT NULL,
            use_count INTEGER NOT NULL DEFAULT 1,
            edited_at TEXT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_entries_last_used
            ON clipboard_entries (last_used_at DESC);
        CREATE INDEX IF NOT EXISTS idx_entries_unpinned_last_used
            ON clipboard_entries (last_used_at DESC)
            WHERE is_pinned = 0;
        CREATE INDEX IF NOT EXISTS idx_entries_pinned_order
            ON clipboard_entries (pinned_order)
            WHERE is_pinned = 1;
        CREATE INDEX IF NOT EXISTS idx_entries_content_hash
            ON clipboard_entries (content_hash);
        CREATE INDEX IF NOT EXISTS idx_entries_primary_mime
            ON clipboard_entries (primary_mime);
        CREATE INDEX IF NOT EXISTS idx_entries_source_app
            ON clipboard_entries (source_app_id);

        CREATE TABLE IF NOT EXISTS entry_mime_payloads (
            id TEXT PRIMARY KEY,
            entry_id TEXT NOT NULL REFERENCES clipboard_entries(id) ON DELETE CASCADE,
            mime_type TEXT NOT NULL,
            payload_text TEXT NULL,
            payload_blob BLOB NULL,
            byte_size INTEGER NOT NULL,
            content_hash TEXT NOT NULL,
            is_primary INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        );

        CREATE UNIQUE INDEX IF NOT EXISTS uq_payload_entry_mime
            ON entry_mime_payloads (entry_id, mime_type);
        CREATE INDEX IF NOT EXISTS idx_payload_mime_type
            ON entry_mime_payloads (mime_type);

        CREATE TABLE IF NOT EXISTS entry_revisions (
            id TEXT PRIMARY KEY,
            entry_id TEXT NOT NULL REFERENCES clipboard_entries(id) ON DELETE CASCADE,
            revision_no INTEGER NOT NULL,
            content_text TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            edited_at TEXT NOT NULL
        );

        CREATE UNIQUE INDEX IF NOT EXISTS uq_revision_entry_no
            ON entry_revisions (entry_id, revision_no);
        CREATE INDEX IF NOT EXISTS idx_revision_edited_at
            ON entry_revisions (edited_at DESC);

        CREATE VIRTUAL TABLE IF NOT EXISTS clipboard_entries_fts USING fts5(
            preview_text,
            search_text,
            html_text,
            file_paths,
            content='clipboard_entries',
            content_rowid='rowid',
            tokenize='unicode61'
        );

        CREATE TRIGGER IF NOT EXISTS clipboard_entries_ai
        AFTER INSERT ON clipboard_entries BEGIN
            INSERT INTO clipboard_entries_fts(rowid, preview_text, search_text, html_text, file_paths)
            VALUES (new.rowid, new.preview_text, new.search_text, new.html_text, new.file_paths);
        END;

        CREATE TRIGGER IF NOT EXISTS clipboard_entries_ad
        AFTER DELETE ON clipboard_entries BEGIN
            INSERT INTO clipboard_entries_fts(clipboard_entries_fts, rowid, preview_text, search_text, html_text, file_paths)
            VALUES ('delete', old.rowid, old.preview_text, old.search_text, old.html_text, old.file_paths);
        END;

        CREATE TRIGGER IF NOT EXISTS clipboard_entries_au
        AFTER UPDATE OF preview_text, search_text, html_text, file_paths ON clipboard_entries BEGIN
            INSERT INTO clipboard_entries_fts(clipboard_entries_fts, rowid, preview_text, search_text, html_text, file_paths)
            VALUES ('delete', old.rowid, old.preview_text, old.search_text, old.html_text, old.file_paths);
            INSERT INTO clipboard_entries_fts(rowid, preview_text, search_text, html_text, file_paths)
            VALUES (new.rowid, new.preview_text, new.search_text, new.html_text, new.file_paths);
        END;

        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            value_type TEXT NOT NULL CHECK(value_type IN ('string', 'integer', 'boolean', 'path')),
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS daemon_events (
            id TEXT PRIMARY KEY,
            level TEXT NOT NULL CHECK(level IN ('DEBUG', 'INFO', 'WARN', 'ERROR')),
            event_code TEXT NOT NULL,
            message TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_events_created_at
            ON daemon_events (created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_events_level
            ON daemon_events (level);
        ",
    )
    .map_err(|e| {
        let msg = e.to_string();
        if msg.to_ascii_lowercase().contains("fts5") {
            CoreError::new(ErrorCode::FtsUnavailable, msg)
        } else {
            CoreError::db_write(msg)
        }
    })?;

    Ok(())
}
