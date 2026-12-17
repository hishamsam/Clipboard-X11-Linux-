use std::collections::HashSet;
use std::fs;
use std::path::Path;

use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use uuid::Uuid;

use crate::config::DaemonConfig;
use crate::db::schema::initialize_database;
use crate::error::{CoreError, ErrorCode, Result};
use crate::mime::{
    canonicalize_mime, classify_content, compute_entry_hash, hex_preview, is_valid_image_bytes,
    parse_file_uris, sha256_hex, simplify_html, truncate_preview,
};
use crate::models::{
    CaptureInput, CapturedTarget, ClipboardEntryDetail, ClipboardEntrySummary, ContentKind,
    DaemonEvent, EntryRevision, PreviewPayload, SourceApp, UsageStats,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    Created(Uuid),
    Merged(Uuid),
}

impl WriteOutcome {
    pub fn entry_id(&self) -> Uuid {
        match self {
            Self::Created(id) | Self::Merged(id) => *id,
        }
    }
}

/// Single-writer SQLite WAL + FTS5 clipboard store.
pub struct ClipboardStore {
    conn: Connection,
    db_path: Option<std::path::PathBuf>,
}

impl ClipboardStore {
    /// Opens (or creates) a WAL+FTS5 SQLite database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| {
                    CoreError::db_write(format!(
                        "Gagal mencipta direktori pangkalan data {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let conn = Connection::open(path)?;
        initialize_database(&conn)?;
        Ok(Self {
            conn,
            db_path: Some(path.to_path_buf()),
        })
    }

    /// Opens an in-memory SQLite database (for isolated tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        initialize_database(&conn)?;
        Ok(Self {
            conn,
            db_path: None,
        })
    }

    /// Returns the underlying connection path if file-backed.
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Synchronizes current config keys into `app_settings`.
    pub fn sync_app_settings(&mut self, cfg: &DaemonConfig) -> Result<()> {
        let now = fmt_ts(Utc::now());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pairs = [
            (
                "db_path",
                cfg.db_path.to_string_lossy().into_owned(),
                "path",
            ),
            (
                "retention_max_unpinned",
                cfg.retention_max_unpinned.to_string(),
                "integer",
            ),
            (
                "cleanup_interval_secs",
                cfg.cleanup_interval_secs.to_string(),
                "integer",
            ),
            ("log_level", cfg.log_level.clone(), "string"),
        ];
        for (key, value, vtype) in pairs {
            tx.execute(
                "INSERT INTO app_settings (key, value, value_type, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET
                    value = excluded.value,
                    value_type = excluded.value_type,
                    updated_at = excluded.updated_at",
                params![key, value, vtype, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Records a non-content operational event in `daemon_events` (F7.4).
    pub fn log_event(&mut self, level: &str, event_code: &str, message: &str) -> Result<DaemonEvent> {
        let normalized_level = match level.to_ascii_uppercase().as_str() {
            "DEBUG" => "DEBUG",
            "WARN" => "WARN",
            "ERROR" => "ERROR",
            _ => "INFO",
        };
        let id = Uuid::new_v4();
        let now = Utc::now();
        let now_str = fmt_ts(now);
        self.conn.execute(
            "INSERT INTO daemon_events (id, level, event_code, message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id.to_string(), normalized_level, event_code, message, now_str],
        )?;
        Ok(DaemonEvent {
            id,
            level: normalized_level.to_string(),
            event_code: event_code.to_string(),
            message: message.to_string(),
            created_at: now,
        })
    }

    /// Returns recent operational events (ordered newest first).
    pub fn list_events(&self, limit: usize) -> Result<Vec<DaemonEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, level, event_code, message, created_at
             FROM daemon_events
             ORDER BY created_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |row| {
            let id_str: String = row.get(0)?;
            let ts_str: String = row.get(4)?;
            Ok(DaemonEvent {
                id: parse_uuid(&id_str),
                level: row.get(1)?,
                event_code: row.get(2)?,
                message: row.get(3)?,
                created_at: parse_ts(&ts_str),
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// Returns the latest ERROR event if any.
    pub fn last_error_event(&self) -> Result<Option<DaemonEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, level, event_code, message, created_at
             FROM daemon_events
             WHERE level = 'ERROR'
             ORDER BY created_at DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map([], |row| {
            let id_str: String = row.get(0)?;
            let ts_str: String = row.get(4)?;
            Ok(DaemonEvent {
                id: parse_uuid(&id_str),
                level: row.get(1)?,
                event_code: row.get(2)?,
                message: row.get(3)?,
                created_at: parse_ts(&ts_str),
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// Captures and stores a new clipboard entry in a single ACID WAL transaction,
    /// merging consecutive identical hashes and enforcing the unpinned retention limit (F1.4, F6).
    pub fn write_entry(
        &mut self,
        input: CaptureInput,
        retention_max_unpinned: usize,
    ) -> Result<WriteOutcome> {
        let non_empty_targets: Vec<CapturedTarget> = input
            .targets
            .into_iter()
            .filter(|t| !t.payload_bytes.is_empty())
            .collect();

        if non_empty_targets.is_empty() {
            return Err(CoreError::new(
                ErrorCode::EmptyPayload,
                "Muatan clipboard kosong dan diabaikan",
            ));
        }

        // Validate images if primary is PNG/JPEG; reject malformed empty/non-image headers if no fallback exists.
        let primary_target = non_empty_targets
            .iter()
            .find(|t| t.is_primary)
            .unwrap_or(&non_empty_targets[0]);
        let primary_mime = canonicalize_mime(&primary_target.mime_type);
        if (primary_mime == "image/png" || primary_mime == "image/jpeg")
            && !is_valid_image_bytes(&primary_mime, &primary_target.payload_bytes)
        {
            return Err(CoreError::new(
                ErrorCode::UnsupportedContent,
                format!("Muatan imej {primary_mime} tidak sah"),
            ));
        }

        let content_hash = compute_entry_hash(&non_empty_targets);
        let now_str = fmt_ts(input.captured_at);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // Upsert source app if WM_CLASS is present.
        let source_app_id = if let Some(ref wm_class) = input.source_wm_class {
            let trimmed = wm_class.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(upsert_source_app(
                    &tx,
                    trimmed,
                    input.source_display_name.as_deref(),
                    &now_str,
                )?)
            }
        } else {
            None
        };

        // Consecutive duplicate check against ONLY the latest entry (F1.4 / F6.3).
        let latest: Option<(String, String)> = tx
            .query_row(
                "SELECT id, content_hash
                 FROM clipboard_entries
                 ORDER BY last_used_at DESC, created_at DESC, id DESC
                 LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((latest_id, latest_hash)) = latest {
            if latest_hash == content_hash {
                tx.execute(
                    "UPDATE clipboard_entries
                     SET last_used_at = ?1,
                         use_count = use_count + 1
                     WHERE id = ?2",
                    params![now_str, latest_id],
                )?;
                tx.commit()?;
                return Ok(WriteOutcome::Merged(parse_uuid(&latest_id)));
            }
        }

        // Extract preview, search_text, html_text, and file_paths for FTS5 indexing.
        let extracted = extract_index_fields(&primary_mime, &non_empty_targets);
        let total_bytes: i64 = non_empty_targets
            .iter()
            .map(|t| t.payload_bytes.len() as i64)
            .sum();

        let entry_id = Uuid::new_v4();
        let entry_id_str = entry_id.to_string();

        tx.execute(
            "INSERT INTO clipboard_entries (
                id, content_hash, primary_mime, preview_text, search_text,
                html_text, file_paths, byte_size, is_pinned, pinned_order,
                source_app_id, x11_owner_window, created_at, last_used_at, use_count, edited_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, ?9, ?10, ?11, ?11, 1, NULL)",
            params![
                entry_id_str,
                content_hash,
                primary_mime,
                extracted.preview_text,
                extracted.search_text,
                extracted.html_text,
                extracted.file_paths,
                total_bytes,
                source_app_id.map(|u| u.to_string()),
                input.x11_owner_window,
                now_str,
            ],
        )?;

        let mut seen_mimes = HashSet::new();
        for target in &non_empty_targets {
            let norm_mime = canonicalize_mime(&target.mime_type);
            if !seen_mimes.insert(norm_mime.clone()) {
                continue;
            }
            let payload_id = Uuid::new_v4().to_string();
            let target_hash = sha256_hex(&target.payload_bytes);
            let is_text = is_text_like_mime(&norm_mime);
            let payload_text = if is_text {
                Some(String::from_utf8_lossy(&target.payload_bytes).into_owned())
            } else {
                None
            };
            let payload_blob = if is_text {
                None
            } else {
                Some(target.payload_bytes.as_slice())
            };
            tx.execute(
                "INSERT INTO entry_mime_payloads (
                    id, entry_id, mime_type, payload_text, payload_blob,
                    byte_size, content_hash, is_primary, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    payload_id,
                    entry_id_str,
                    norm_mime,
                    payload_text,
                    payload_blob,
                    target.payload_bytes.len() as i64,
                    target_hash,
                    if target.is_primary { 1 } else { 0 },
                    now_str,
                ],
            )?;
        }

        // Enforce unpinned retention within the same ACID transaction (F6.1 / F6.2 / F6.4).
        enforce_retention_tx(&tx, retention_max_unpinned)?;

        tx.commit()?;
        Ok(WriteOutcome::Created(entry_id))
    }

    /// Runs retention cleanup explicitly (e.g., from background timer `Schedule.cleanup`).
    pub fn run_retention(&mut self, retention_max_unpinned: usize) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| CoreError::new(ErrorCode::RetentionFailed, e.to_string()))?;
        let deleted = enforce_retention_tx(&tx, retention_max_unpinned)
            .map_err(|e| CoreError::new(ErrorCode::RetentionFailed, e.message))?;
        tx.commit()
            .map_err(|e| CoreError::new(ErrorCode::RetentionFailed, e.to_string()))?;
        Ok(deleted)
    }

    /// Performs lightweight FTS5 & WAL maintenance without blocking readers (F6.4).
    pub fn run_fts_maintenance(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO clipboard_entries_fts(clipboard_entries_fts) VALUES('optimize')",
            [],
        )
        .map_err(|e| CoreError::new(ErrorCode::FtsSyncFailed, e.to_string()))?;
        tx.commit()?;
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        Ok(())
    }

    /// Lists or searches clipboard history combining FTS5 query, MIME filter, and source app filter (F2).
    pub fn list_history(
        &self,
        query: Option<&str>,
        mime_filter: Option<&str>,
        source_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ClipboardEntrySummary>> {
        let clean_query = query.map(str::trim).filter(|q| !q.is_empty());
        let clean_mime = mime_filter
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "ALL");
        let clean_source = source_filter
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "ALL");

        if let Some(m) = clean_mime {
            if m.len() > 128 {
                return Err(CoreError::new(
                    ErrorCode::InvalidFilter,
                    "Penapis jenis MIME terlalu panjang",
                ));
            }
        }

        let mut sql = String::from(
            "SELECT
                e.id, e.content_hash, e.primary_mime, e.preview_text, e.search_text,
                e.byte_size, e.is_pinned, e.pinned_order, e.source_app_id,
                s.wm_class, s.display_name, e.x11_owner_window,
                e.created_at, e.last_used_at, e.use_count, e.edited_at",
        );

        if clean_query.is_some() {
            sql.push_str(
                ", snippet(clipboard_entries_fts, -1, '[[', ']]', '…', 24) AS snippet_hl",
            );
        } else {
            sql.push_str(", NULL AS snippet_hl");
        }

        sql.push_str(" FROM clipboard_entries e ");
        if clean_query.is_some() {
            sql.push_str("JOIN clipboard_entries_fts ON clipboard_entries_fts.rowid = e.rowid ");
        }
        sql.push_str("LEFT JOIN source_apps s ON s.id = e.source_app_id ");

        let mut where_clauses = Vec::new();
        let mut bound_values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(q) = clean_query {
            where_clauses.push("clipboard_entries_fts MATCH ?");
            bound_values.push(rusqlite::types::Value::Text(normalize_fts_query(q)));
        }

        if let Some(mime) = clean_mime {
            match mime {
                "text" => where_clauses.push("(e.primary_mime LIKE 'text/plain%')"),
                "html" => where_clauses.push("(e.primary_mime = 'text/html')"),
                "image" => where_clauses.push("(e.primary_mime LIKE 'image/%')"),
                "file" => where_clauses
                    .push("(e.primary_mime IN ('text/uri-list', 'x-special/gnome-copied-files'))"),
                "custom" => where_clauses.push(
                    "(e.primary_mime NOT LIKE 'text/plain%' AND e.primary_mime != 'text/html' AND e.primary_mime NOT LIKE 'image/%' AND e.primary_mime NOT IN ('text/uri-list', 'x-special/gnome-copied-files'))",
                ),
                exact => {
                    where_clauses.push("(e.primary_mime = ?)");
                    bound_values.push(rusqlite::types::Value::Text(exact.to_string()));
                }
            }
        }

        if let Some(src) = clean_source {
            where_clauses.push("(s.wm_class = ? OR s.id = ?)");
            bound_values.push(rusqlite::types::Value::Text(src.to_string()));
            bound_values.push(rusqlite::types::Value::Text(src.to_string()));
        }

        if !where_clauses.is_empty() {
            sql.push_str("WHERE ");
            sql.push_str(&where_clauses.join(" AND "));
            sql.push(' ');
        }

        sql.push_str(
            "ORDER BY e.is_pinned DESC,
                      CASE WHEN e.is_pinned = 1 THEN e.pinned_order END ASC,
                      e.last_used_at DESC,
                      e.created_at DESC,
                      e.id DESC
             LIMIT ?",
        );
        bound_values.push(rusqlite::types::Value::Integer(limit as i64));

        let mut stmt = self.conn.prepare(&sql).map_err(|e| {
            let msg = e.to_string();
            if msg.to_ascii_lowercase().contains("fts5") {
                CoreError::new(ErrorCode::InvalidFtsQuery, format!("Pertanyaan FTS5 tidak sah: {msg}"))
            } else {
                CoreError::db_write(msg)
            }
        })?;

        let rows = stmt
            .query_map(rusqlite::params_from_iter(bound_values), row_to_summary)
            .map_err(|e| map_query_error(e, clean_query.is_some()))?;

        let mut results = Vec::new();
        for row in rows {
            match row {
                Ok(item) => results.push(item),
                Err(e) => return Err(map_query_error(e, clean_query.is_some())),
            }
        }
        Ok(results)
    }

    /// Returns distinct source applications and MIME types for UI filter dropdowns (F2.3).
    pub fn list_sources_and_mimes(&self) -> Result<(Vec<SourceApp>, Vec<String>)> {
        let mut src_stmt = self.conn.prepare(
            "SELECT id, wm_class, display_name, first_seen_at, last_seen_at
             FROM source_apps
             ORDER BY last_seen_at DESC",
        )?;
        let src_rows = src_stmt.query_map([], |row| {
            let id_str: String = row.get(0)?;
            let first_str: String = row.get(3)?;
            let last_str: String = row.get(4)?;
            Ok(SourceApp {
                id: parse_uuid(&id_str),
                wm_class: row.get(1)?,
                display_name: row.get(2)?,
                first_seen_at: parse_ts(&first_str),
                last_seen_at: parse_ts(&last_str),
            })
        })?;
        let mut sources = Vec::new();
        for s in src_rows {
            sources.push(s?);
        }

        let mut mime_stmt = self.conn.prepare(
            "SELECT DISTINCT primary_mime FROM clipboard_entries ORDER BY primary_mime ASC",
        )?;
        let mime_rows = mime_stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut mimes = Vec::new();
        for m in mime_rows {
            mimes.push(m?);
        }
        Ok((sources, mimes))
    }

    /// Returns full entry preview WITHOUT updating `last_used_at` or `use_count` (F2.4).
    pub fn get_entry_detail(&self, entry_id: Uuid) -> Result<ClipboardEntryDetail> {
        let summary = self.get_entry_summary(entry_id)?;
        let payloads = self.get_entry_raw_targets(entry_id)?;
        let mime_targets = payloads.iter().map(|t| t.mime_type.clone()).collect();
        let preview = build_preview(&summary.primary_mime, &payloads);
        let revisions = self.get_entry_revisions(entry_id)?;
        Ok(ClipboardEntryDetail {
            summary,
            preview,
            mime_targets,
            revisions,
        })
    }

    /// Fetches all stored MIME targets for an entry so `clipboard.copy` can restore them (F4.4 / F5.1).
    pub fn get_entry_raw_targets(&self, entry_id: Uuid) -> Result<Vec<CapturedTarget>> {
        let exists: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM clipboard_entries WHERE id = ?1",
                [entry_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(CoreError::new(
                ErrorCode::EntryNotFound,
                format!("Entri {entry_id} tidak ditemui"),
            ));
        }

        let mut stmt = self.conn.prepare(
            "SELECT mime_type, payload_text, payload_blob, is_primary
             FROM entry_mime_payloads
             WHERE entry_id = ?1
             ORDER BY is_primary DESC, created_at ASC",
        )?;
        let rows = stmt.query_map([entry_id.to_string()], |row| {
            let mime: String = row.get(0)?;
            let text_opt: Option<String> = row.get(1)?;
            let blob_opt: Option<Vec<u8>> = row.get(2)?;
            let is_primary: i64 = row.get(3)?;
            let bytes = match (blob_opt, text_opt) {
                (Some(b), _) => b,
                (None, Some(t)) => t.into_bytes(),
                (None, None) => Vec::new(),
            };
            Ok(CapturedTarget {
                mime_type: mime,
                payload_bytes: bytes,
                is_primary: is_primary != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            let t = r?;
            if !t.payload_bytes.is_empty() {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Updates `last_used_at` and increments `use_count` after a successful clipboard restore (F5.1 / F5.4).
    pub fn mark_entry_copied(&mut self, entry_id: Uuid) -> Result<UsageStats> {
        let now = Utc::now();
        let now_str = fmt_ts(now);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE clipboard_entries
             SET last_used_at = ?1,
                 use_count = use_count + 1
             WHERE id = ?2",
            params![now_str, entry_id.to_string()],
        )?;
        if updated == 0 {
            return Err(CoreError::new(
                ErrorCode::EntryNotFound,
                format!("Entri {entry_id} tidak ditemui"),
            ));
        }
        let use_count: i64 = tx.query_row(
            "SELECT use_count FROM clipboard_entries WHERE id = ?1",
            [entry_id.to_string()],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(UsageStats {
            entry_id,
            last_used_at: now,
            use_count,
        })
    }

    /// Returns usage counters for an entry (`history.usage`).
    pub fn get_usage(&self, entry_id: Uuid) -> Result<UsageStats> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT last_used_at, use_count FROM clipboard_entries WHERE id = ?1",
                [entry_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((ts, count)) => Ok(UsageStats {
                entry_id,
                last_used_at: parse_ts(&ts),
                use_count: count,
            }),
            None => Err(CoreError::new(
                ErrorCode::EntryNotFound,
                format!("Entri {entry_id} tidak ditemui"),
            )),
        }
    }

    /// Pins or unpins an entry idempotently (F3.1).
    pub fn set_pin(&mut self, entry_id: Uuid, pinned: bool) -> Result<ClipboardEntrySummary> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<(i64, Option<i64>)> = tx
            .query_row(
                "SELECT is_pinned, pinned_order FROM clipboard_entries WHERE id = ?1",
                [entry_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let (already_pinned, _) = match current {
            Some((p, ord)) => (p != 0, ord),
            None => {
                return Err(CoreError::new(
                    ErrorCode::EntryNotFound,
                    format!("Entri {entry_id} tidak ditemui"),
                ));
            }
        };

        if pinned && !already_pinned {
            let max_order: i64 = tx.query_row(
                "SELECT COALESCE(MAX(pinned_order), 0) FROM clipboard_entries WHERE is_pinned = 1",
                [],
                |r| r.get(0),
            )?;
            tx.execute(
                "UPDATE clipboard_entries
                 SET is_pinned = 1, pinned_order = ?1
                 WHERE id = ?2",
                params![max_order + 1, entry_id.to_string()],
            )?;
        } else if !pinned && already_pinned {
            tx.execute(
                "UPDATE clipboard_entries
                 SET is_pinned = 0, pinned_order = NULL
                 WHERE id = ?1",
                [entry_id.to_string()],
            )?;
        }
        tx.commit()?;
        self.get_entry_summary(entry_id)
    }

    /// Reorders pinned entries manually (`pin.reorder`, F3.2).
    pub fn reorder_pins(&mut self, ordered_ids: &[Uuid]) -> Result<Vec<ClipboardEntrySummary>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut stmt = tx.prepare(
            "SELECT id FROM clipboard_entries WHERE is_pinned = 1 ORDER BY pinned_order ASC",
        )?;
        let existing_rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut existing_set = HashSet::new();
        for row in existing_rows {
            existing_set.insert(parse_uuid(&row?));
        }
        drop(stmt);

        let mut seen = HashSet::new();
        for id in ordered_ids {
            if !seen.insert(*id) {
                return Err(CoreError::new(
                    ErrorCode::InvalidPinOrder,
                    "Senarai susunan pin mengandungi ID bertindih",
                ));
            }
            if !existing_set.contains(id) {
                return Err(CoreError::new(
                    ErrorCode::InvalidPinOrder,
                    format!("Entri {id} tidak wujud atau belum dipin"),
                ));
            }
        }
        if seen.len() != existing_set.len() {
            return Err(CoreError::new(
                ErrorCode::InvalidPinOrder,
                "Senarai susunan pin mesti merangkumi semua entri yang sedang dipin",
            ));
        }

        for (idx, id) in ordered_ids.iter().enumerate() {
            tx.execute(
                "UPDATE clipboard_entries SET pinned_order = ?1 WHERE id = ?2",
                params![(idx + 1) as i64, id.to_string()],
            )?;
        }
        tx.commit()?;

        let mut out = Vec::with_capacity(ordered_ids.len());
        for id in ordered_ids {
            out.push(self.get_entry_summary(*id)?);
        }
        Ok(out)
    }

    /// Edits a pinned entry's text or display metadata, storing a revision while preserving origin (F3.3).
    pub fn update_pinned_entry(
        &mut self,
        entry_id: Uuid,
        new_text: Option<String>,
        display_metadata: Option<serde_json::Value>,
    ) -> Result<(EntryRevision, ClipboardEntrySummary)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let row: Option<(i64, String, String, String, String)> = tx
            .query_row(
                "SELECT is_pinned, preview_text, search_text, content_hash, created_at
                 FROM clipboard_entries
                 WHERE id = ?1",
                [entry_id.to_string()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .optional()?;

        let (is_pinned, old_preview, old_search, old_hash, created_at) = match row {
            Some(v) => v,
            None => {
                return Err(CoreError::new(
                    ErrorCode::EntryNotFound,
                    format!("Entri {entry_id} tidak ditemui"),
                ));
            }
        };

        if is_pinned == 0 {
            return Err(CoreError::new(
                ErrorCode::EntryNotPinned,
                "Hanya entri dipin boleh disunting",
            ));
        }

        let meta_label = display_metadata
            .as_ref()
            .and_then(|v| {
                v.get("preview_text")
                    .or_else(|| v.get("label"))
                    .and_then(|s| s.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if new_text.is_none() && meta_label.is_none() {
            return Err(CoreError::new(
                ErrorCode::InvalidEdit,
                "Kandungan teks atau metadata paparan baharu diperlukan untuk suntingan",
            ));
        }

        if let Some(ref txt) = new_text {
            if txt.is_empty() {
                return Err(CoreError::new(
                    ErrorCode::InvalidEdit,
                    "Teks suntingan tidak boleh kosong",
                ));
            }
        }

        let current_max_rev: i64 = tx.query_row(
            "SELECT COALESCE(MAX(revision_no), 0) FROM entry_revisions WHERE entry_id = ?1",
            [entry_id.to_string()],
            |r| r.get(0),
        )?;

        // Preserve original baseline as revision 1 before applying the first edit.
        let mut next_rev = current_max_rev + 1;
        if current_max_rev == 0 {
            let baseline_text = if !old_search.is_empty() {
                old_search.clone()
            } else {
                old_preview.clone()
            };
            tx.execute(
                "INSERT INTO entry_revisions (id, entry_id, revision_no, content_text, content_hash, edited_at)
                 VALUES (?1, ?2, 1, ?3, ?4, ?5)",
                params![
                    Uuid::new_v4().to_string(),
                    entry_id.to_string(),
                    baseline_text,
                    old_hash,
                    created_at
                ],
            )?;
            next_rev = 2;
        }

        let now = Utc::now();
        let now_str = fmt_ts(now);

        let updated_search = new_text.clone().unwrap_or(old_search);
        let updated_preview = meta_label
            .unwrap_or_else(|| truncate_preview(&updated_search, 140));
        let updated_hash = sha256_hex(updated_search.as_bytes());

        let rev_id = Uuid::new_v4();
        tx.execute(
            "INSERT INTO entry_revisions (id, entry_id, revision_no, content_text, content_hash, edited_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                rev_id.to_string(),
                entry_id.to_string(),
                next_rev,
                updated_search,
                updated_hash,
                now_str
            ],
        )?;

        let updated_byte_size = updated_search.len() as i64;
        tx.execute(
            "UPDATE clipboard_entries
             SET preview_text = ?1,
                 search_text = ?2,
                 content_hash = ?3,
                 byte_size = CASE WHEN ?4 > 0 THEN ?4 ELSE byte_size END,
                 edited_at = ?5
             WHERE id = ?6",
            params![
                updated_preview,
                updated_search,
                updated_hash,
                if new_text.is_some() { updated_byte_size } else { 0 },
                now_str,
                entry_id.to_string(),
            ],
        )?;

        if let Some(ref txt) = new_text {
            // Update or insert text/plain payload so copying the edited pinned entry uses the edited text.
            let updated_payload = tx.execute(
                "UPDATE entry_mime_payloads
                 SET payload_text = ?1,
                     payload_blob = NULL,
                     byte_size = ?2,
                     content_hash = ?3
                 WHERE entry_id = ?4 AND mime_type = 'text/plain'",
                params![txt, txt.len() as i64, updated_hash, entry_id.to_string()],
            )?;
            if updated_payload == 0 {
                tx.execute(
                    "INSERT INTO entry_mime_payloads (
                        id, entry_id, mime_type, payload_text, payload_blob,
                        byte_size, content_hash, is_primary, created_at
                     ) VALUES (?1, ?2, 'text/plain', ?3, NULL, ?4, ?5, 0, ?6)",
                    params![
                        Uuid::new_v4().to_string(),
                        entry_id.to_string(),
                        txt,
                        txt.len() as i64,
                        updated_hash,
                        now_str
                    ],
                )?;
            }
        }

        tx.commit()?;
        let revision = EntryRevision {
            id: rev_id,
            entry_id,
            revision_no: next_rev,
            content_text: updated_search,
            content_hash: updated_hash,
            edited_at: now,
        };
        let summary = self.get_entry_summary(entry_id)?;
        Ok((revision, summary))
    }

    /// Lists edit revisions for an entry (`entry.revisions`).
    pub fn get_entry_revisions(&self, entry_id: Uuid) -> Result<Vec<EntryRevision>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, entry_id, revision_no, content_text, content_hash, edited_at
             FROM entry_revisions
             WHERE entry_id = ?1
             ORDER BY revision_no DESC",
        )?;
        let rows = stmt.query_map([entry_id.to_string()], |row| {
            let id_str: String = row.get(0)?;
            let eid_str: String = row.get(1)?;
            let ts_str: String = row.get(5)?;
            Ok(EntryRevision {
                id: parse_uuid(&id_str),
                entry_id: parse_uuid(&eid_str),
                revision_no: row.get(2)?,
                content_text: row.get(3)?,
                content_hash: row.get(4)?,
                edited_at: parse_ts(&ts_str),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Deletes a single unpinned entry and syncs FTS5 in the same transaction (F5.2).
    /// Returns `409 ENTRY_PINNED` if the entry is pinned.
    pub fn delete_entry(&mut self, entry_id: Uuid) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_pinned: Option<i64> = tx
            .query_row(
                "SELECT is_pinned FROM clipboard_entries WHERE id = ?1",
                [entry_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        match is_pinned {
            None => {
                return Err(CoreError::new(
                    ErrorCode::EntryNotFound,
                    format!("Entri {entry_id} tidak ditemui"),
                ));
            }
            Some(p) if p != 0 => {
                return Err(CoreError::new(
                    ErrorCode::EntryPinned,
                    "Entri dipin mesti dinyah-pin sebelum dipadam",
                ));
            }
            Some(_) => {}
        }

        tx.execute(
            "DELETE FROM clipboard_entries WHERE id = ?1",
            [entry_id.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Clears all unpinned entries while keeping pinned entries untouched (F5.3).
    pub fn clear_unpinned(&mut self, confirm: bool) -> Result<usize> {
        if !confirm {
            return Err(CoreError::new(
                ErrorCode::ConfirmationRequired,
                "Pengesahan diperlukan untuk mengosongkan sejarah tidak dipin",
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute("DELETE FROM clipboard_entries WHERE is_pinned = 0", [])?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Returns entry counts `(total, pinned, unpinned)` and database file size in bytes.
    pub fn stats(&self) -> Result<(i64, i64, i64, u64)> {
        let (total, pinned, unpinned): (i64, i64, i64) = self.conn.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN is_pinned = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_pinned = 0 THEN 1 ELSE 0 END), 0)
             FROM clipboard_entries",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;

        let size_bytes = match &self.db_path {
            Some(p) => fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            None => 0,
        };
        Ok((total, pinned, unpinned, size_bytes))
    }

    /// Fetches a single entry summary by ID.
    pub fn get_entry_summary(&self, entry_id: Uuid) -> Result<ClipboardEntrySummary> {
        let mut stmt = self.conn.prepare(
            "SELECT
                e.id, e.content_hash, e.primary_mime, e.preview_text, e.search_text,
                e.byte_size, e.is_pinned, e.pinned_order, e.source_app_id,
                s.wm_class, s.display_name, e.x11_owner_window,
                e.created_at, e.last_used_at, e.use_count, e.edited_at,
                NULL AS snippet_hl
             FROM clipboard_entries e
             LEFT JOIN source_apps s ON s.id = e.source_app_id
             WHERE e.id = ?1",
        )?;
        let summary = stmt
            .query_row([entry_id.to_string()], row_to_summary)
            .optional()?;
        summary.ok_or_else(|| {
            CoreError::new(
                ErrorCode::EntryNotFound,
                format!("Entri {entry_id} tidak ditemui"),
            )
        })
    }
}

fn upsert_source_app(
    tx: &Transaction<'_>,
    wm_class: &str,
    display_name: Option<&str>,
    now_str: &str,
) -> Result<Uuid> {
    if let Some(existing_id) = tx
        .query_row(
            "SELECT id FROM source_apps WHERE wm_class = ?1",
            [wm_class],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        tx.execute(
            "UPDATE source_apps
             SET last_seen_at = ?1,
                 display_name = COALESCE(?2, display_name)
             WHERE id = ?3",
            params![now_str, display_name, existing_id],
        )?;
        return Ok(parse_uuid(&existing_id));
    }

    let id = Uuid::new_v4();
    tx.execute(
        "INSERT INTO source_apps (id, wm_class, display_name, first_seen_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![id.to_string(), wm_class, display_name, now_str],
    )?;
    Ok(id)
}

fn enforce_retention_tx(tx: &Transaction<'_>, max_unpinned: usize) -> Result<usize> {
    let unpinned_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM clipboard_entries WHERE is_pinned = 0",
        [],
        |r| r.get(0),
    )?;
    let excess = unpinned_count - (max_unpinned as i64);
    if excess <= 0 {
        return Ok(0);
    }
    let deleted = tx.execute(
        "DELETE FROM clipboard_entries
         WHERE id IN (
             SELECT id FROM clipboard_entries
             WHERE is_pinned = 0
             ORDER BY last_used_at ASC, created_at ASC, id ASC
             LIMIT ?1
         )",
        [excess],
    )?;
    Ok(deleted)
}

struct ExtractedFields {
    preview_text: String,
    search_text: String,
    html_text: String,
    file_paths: String,
}

fn extract_index_fields(primary_mime: &str, targets: &[CapturedTarget]) -> ExtractedFields {
    let plain_text = targets
        .iter()
        .find(|t| {
            let m = canonicalize_mime(&t.mime_type);
            m == "text/plain"
        })
        .map(|t| String::from_utf8_lossy(&t.payload_bytes).into_owned())
        .unwrap_or_default();

    let html_raw = targets
        .iter()
        .find(|t| canonicalize_mime(&t.mime_type) == "text/html")
        .map(|t| String::from_utf8_lossy(&t.payload_bytes).into_owned())
        .unwrap_or_default();

    let html_text = if html_raw.is_empty() {
        String::new()
    } else {
        simplify_html(&html_raw).0
    };

    let uri_raw = targets
        .iter()
        .find(|t| {
            let m = canonicalize_mime(&t.mime_type);
            m == "text/uri-list" || m == "x-special/gnome-copied-files"
        })
        .map(|t| String::from_utf8_lossy(&t.payload_bytes).into_owned())
        .unwrap_or_default();

    let file_items = if uri_raw.is_empty() {
        Vec::new()
    } else {
        parse_file_uris(&uri_raw)
    };
    let file_paths = file_items
        .iter()
        .map(|f| f.path.as_deref().unwrap_or(&f.uri))
        .collect::<Vec<_>>()
        .join("\n");

    let primary_bytes = targets
        .iter()
        .find(|t| t.is_primary)
        .unwrap_or(&targets[0])
        .payload_bytes
        .len();

    let preview_text = match primary_mime {
        "text/uri-list" | "x-special/gnome-copied-files" => {
            if file_items.is_empty() {
                truncate_preview(&uri_raw, 140)
            } else if file_items.len() == 1 {
                format!("Fail: {}", file_items[0].file_name)
            } else {
                format!(
                    "{} fail ({}, ...)",
                    file_items.len(),
                    file_items[0].file_name
                )
            }
        }
        "image/png" => format!("Imej PNG ({} bait)", primary_bytes),
        "image/jpeg" => format!("Imej JPEG ({} bait)", primary_bytes),
        "text/html" => {
            if !plain_text.is_empty() {
                truncate_preview(&plain_text, 140)
            } else {
                truncate_preview(&html_text, 140)
            }
        }
        "text/plain" => truncate_preview(&plain_text, 140),
        other => {
            if let Ok(utf8) = std::str::from_utf8(
                &targets
                    .iter()
                    .find(|t| t.is_primary)
                    .unwrap_or(&targets[0])
                    .payload_bytes,
            ) {
                if !utf8.trim().is_empty() {
                    format!("[{other}] {}", truncate_preview(utf8, 120))
                } else {
                    format!("[{other}] ({primary_bytes} bait)")
                }
            } else {
                format!("[{other}] ({primary_bytes} bait)")
            }
        }
    };

    let search_text = if !plain_text.is_empty() {
        plain_text
    } else if !html_text.is_empty() {
        html_text.clone()
    } else if !file_paths.is_empty() {
        file_paths.clone()
    } else {
        preview_text.clone()
    };

    ExtractedFields {
        preview_text,
        search_text,
        html_text,
        file_paths,
    }
}

fn build_preview(primary_mime: &str, targets: &[CapturedTarget]) -> PreviewPayload {
    let primary = targets
        .iter()
        .find(|t| t.is_primary)
        .unwrap_or(&targets[0]);

    let norm_primary = canonicalize_mime(primary_mime);
    match norm_primary.as_str() {
        "text/uri-list" | "x-special/gnome-copied-files" => {
            let raw = String::from_utf8_lossy(&primary.payload_bytes).into_owned();
            let items = parse_file_uris(&raw);
            PreviewPayload::FileUris {
                items,
                raw_text: raw,
            }
        }
        "image/png" | "image/jpeg" => {
            let valid = is_valid_image_bytes(&norm_primary, &primary.payload_bytes);
            let encoded = base64::engine::general_purpose::STANDARD.encode(&primary.payload_bytes);
            PreviewPayload::Image {
                mime_type: norm_primary,
                image_base64: encoded,
                byte_size: primary.payload_bytes.len(),
                decode_placeholder: !valid,
            }
        }
        "text/html" => {
            let raw_html = String::from_utf8_lossy(&primary.payload_bytes).into_owned();
            let (simplified_text, has_scripts_stripped) = simplify_html(&raw_html);
            PreviewPayload::Html {
                simplified_text,
                raw_html,
                has_scripts_stripped,
            }
        }
        "text/plain" => {
            let text = String::from_utf8_lossy(&primary.payload_bytes).into_owned();
            let is_monospace = matches!(
                classify_content(&norm_primary, Some(&text)),
                ContentKind::CodeOrPath
            );
            PreviewPayload::Text { text, is_monospace }
        }
        _ => {
            let utf8_preview = std::str::from_utf8(&primary.payload_bytes)
                .ok()
                .map(|s| s.chars().take(4096).collect());
            PreviewPayload::Custom {
                mime_type: norm_primary,
                byte_size: primary.payload_bytes.len(),
                utf8_preview,
                hex_preview: hex_preview(&primary.payload_bytes, 64),
            }
        }
    }
}

fn is_text_like_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || lower == "application/rtf"
        || lower == "x-special/gnome-copied-files"
        || lower == "application/json"
        || lower == "application/xml"
}

fn row_to_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipboardEntrySummary> {
    let id_str: String = row.get(0)?;
    let primary_mime: String = row.get(2)?;
    let preview_text: String = row.get(3)?;
    let search_text: String = row.get(4)?;
    let is_pinned: i64 = row.get(6)?;
    let source_app_id: Option<String> = row.get(8)?;
    let created_str: String = row.get(12)?;
    let last_used_str: String = row.get(13)?;
    let edited_str: Option<String> = row.get(15)?;
    let snippet_hl: Option<String> = row.get(16)?;

    let content_kind = classify_content(&primary_mime, Some(&search_text));

    Ok(ClipboardEntrySummary {
        id: parse_uuid(&id_str),
        content_hash: row.get(1)?,
        primary_mime,
        content_kind,
        preview_text,
        highlighted_snippet: snippet_hl,
        byte_size: row.get(5)?,
        is_pinned: is_pinned != 0,
        pinned_order: row.get(7)?,
        source_app_id: source_app_id.as_deref().map(parse_uuid),
        source_wm_class: row.get(9)?,
        source_display_name: row.get(10)?,
        x11_owner_window: row.get(11)?,
        created_at: parse_ts(&created_str),
        last_used_at: parse_ts(&last_used_str),
        use_count: row.get(14)?,
        edited_at: edited_str.as_deref().map(parse_ts),
    })
}

fn fmt_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn parse_uuid(raw: &str) -> Uuid {
    Uuid::parse_str(raw).unwrap_or_else(|_| Uuid::nil())
}

fn normalize_fts_query(raw: &str) -> String {
    let trimmed = raw.trim();
    // Preserve intentionally malformed quotes so FTS5 returns InvalidFtsQuery.
    if trimmed.chars().filter(|&c| c == '"').count() % 2 != 0 {
        return trimmed.to_string();
    }
    trimmed
        .split_whitespace()
        .map(|tok| {
            if tok.starts_with('"') && tok.ends_with('"') {
                tok.to_string()
            } else if matches!(tok, "AND" | "OR" | "NOT") || tok.starts_with("NEAR(") {
                tok.to_string()
            } else if tok.contains('-') || tok.contains('/') || tok.contains('@') {
                format!("\"{tok}\"")
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn map_query_error(err: rusqlite::Error, has_fts_query: bool) -> CoreError {
    let msg = err.to_string();
    if has_fts_query {
        CoreError::new(
            ErrorCode::InvalidFtsQuery,
            format!("Pertanyaan carian FTS5 tidak sah: {msg}"),
        )
    } else {
        CoreError::db_write(msg)
    }
}
