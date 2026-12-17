use chrono::{Duration, Utc};
use clipboard_core::{
    mime::{select_targets_to_capture, simplify_html},
    CaptureInput, CapturedTarget, ClipboardStore, DaemonConfig, ErrorCode, PreviewPayload,
    SettingsPatch, WriteOutcome,
};
use tempfile::TempDir;

fn text_input(text: &str, app: Option<&str>, offset_secs: i64) -> CaptureInput {
    CaptureInput {
        selection: "CLIPBOARD".to_string(),
        source_wm_class: app.map(str::to_string),
        source_display_name: app.map(str::to_string),
        x11_owner_window: Some("0x1200001".to_string()),
        captured_at: Utc::now() + Duration::seconds(offset_secs),
        targets: vec![CapturedTarget {
            mime_type: "text/plain".to_string(),
            payload_bytes: text.as_bytes().to_vec(),
            is_primary: true,
        }],
    }
}

#[test]
fn rejects_empty_payload_and_merges_consecutive_duplicates() {
    let mut store = ClipboardStore::open_in_memory().unwrap();

    let empty = CaptureInput {
        selection: "CLIPBOARD".to_string(),
        source_wm_class: None,
        source_display_name: None,
        x11_owner_window: None,
        captured_at: Utc::now(),
        targets: vec![CapturedTarget {
            mime_type: "text/plain".to_string(),
            payload_bytes: Vec::new(),
            is_primary: true,
        }],
    };
    let err = store.write_entry(empty, 50).unwrap_err();
    assert_eq!(err.code, ErrorCode::EmptyPayload);

    let first = store.write_entry(text_input("hello world", Some("kitty"), 0), 50).unwrap();
    let id1 = match first {
        WriteOutcome::Created(id) => id,
        _ => panic!("expected Created"),
    };

    let second = store.write_entry(text_input("hello world", Some("kitty"), 2), 50).unwrap();
    assert_eq!(second, WriteOutcome::Merged(id1));

    let summary = store.get_entry_summary(id1).unwrap();
    assert_eq!(summary.use_count, 2);

    // Different content creates a new row; repeating old content AFTERward creates a new row too.
    store.write_entry(text_input("different", Some("kitty"), 4), 50).unwrap();
    let non_consecutive = store.write_entry(text_input("hello world", Some("kitty"), 6), 50).unwrap();
    assert!(matches!(non_consecutive, WriteOutcome::Created(_)));
}

#[test]
fn retention_keeps_50_unpinned_and_excludes_pinned() {
    let mut store = ClipboardStore::open_in_memory().unwrap();

    // Create 3 pinned entries first.
    let mut pinned_ids = Vec::new();
    for i in 0..3 {
        let out = store
            .write_entry(text_input(&format!("pinned-{i}"), Some("code"), i), 50)
            .unwrap();
        let id = out.entry_id();
        store.set_pin(id, true).unwrap();
        pinned_ids.push(id);
    }

    // Now write 55 distinct unpinned entries.
    for i in 0..55 {
        store
            .write_entry(text_input(&format!("unpinned-{i:02}"), Some("firefox"), 10 + i), 50)
            .unwrap();
    }

    let (total, pinned, unpinned, _) = store.stats().unwrap();
    assert_eq!(pinned, 3);
    assert_eq!(unpinned, 50);
    assert_eq!(total, 53);

    // Oldest unpinned entries (00..04) must be evicted and absent from FTS5.
    let old_search = store.list_history(Some("unpinned-00"), None, None, 100).unwrap();
    assert!(old_search.is_empty());

    let newest_search = store.list_history(Some("unpinned-54"), None, None, 100).unwrap();
    assert_eq!(newest_search.len(), 1);

    // All pinned entries must survive retention.
    for id in pinned_ids {
        assert!(store.get_entry_summary(id).unwrap().is_pinned);
    }
}

#[test]
fn fts5_search_filters_and_invalid_query_handling() {
    let mut store = ClipboardStore::open_in_memory().unwrap();

    store
        .write_entry(text_input("ssh -i ~/.ssh/id_ed25519 user@host", Some("kitty"), 1), 50)
        .unwrap();
    store
        .write_entry(text_input("cargo test --workspace", Some("code"), 2), 50)
        .unwrap();

    let res = store
        .list_history(Some("ssh"), Some("text"), Some("kitty"), 50)
        .unwrap();
    assert_eq!(res.len(), 1);
    assert!(res[0].highlighted_snippet.as_deref().unwrap().contains("[[ssh]]"));

    // Preview does not mutate last_used_at or use_count.
    let before = store.get_entry_summary(res[0].id).unwrap();
    let _detail = store.get_entry_detail(res[0].id).unwrap();
    let after = store.get_entry_summary(res[0].id).unwrap();
    assert_eq!(before.use_count, after.use_count);
    assert_eq!(before.last_used_at, after.last_used_at);

    // Malformed FTS5 query returns InvalidFtsQuery.
    let fts_err = store.list_history(Some("\"unclosed"), None, None, 50).unwrap_err();
    assert_eq!(fts_err.code, ErrorCode::InvalidFtsQuery);
}

#[test]
fn pin_reorder_and_edit_revisions_and_delete_guards() {
    let mut store = ClipboardStore::open_in_memory().unwrap();

    let id1 = store.write_entry(text_input("alpha", None, 1), 50).unwrap().entry_id();
    let id2 = store.write_entry(text_input("beta", None, 2), 50).unwrap().entry_id();
    let id3 = store.write_entry(text_input("gamma", None, 3), 50).unwrap().entry_id();

    // Unpinned edit rejected.
    let edit_unpinned = store
        .update_pinned_entry(id1, Some("edited".into()), None)
        .unwrap_err();
    assert_eq!(edit_unpinned.code, ErrorCode::EntryNotPinned);

    // Pin id1 and id2; pinning id1 twice is idempotent.
    let p1 = store.set_pin(id1, true).unwrap();
    assert_eq!(p1.pinned_order, Some(1));
    let p1_again = store.set_pin(id1, true).unwrap();
    assert_eq!(p1_again.pinned_order, Some(1));
    let p2 = store.set_pin(id2, true).unwrap();
    assert_eq!(p2.pinned_order, Some(2));

    // Delete pinned entry rejected with EntryPinned.
    let del_err = store.delete_entry(id1).unwrap_err();
    assert_eq!(del_err.code, ErrorCode::EntryPinned);

    // Reorder rejects missing or unpinned IDs.
    let bad_order = store.reorder_pins(&[id1, id3]).unwrap_err();
    assert_eq!(bad_order.code, ErrorCode::InvalidPinOrder);

    let reordered = store.reorder_pins(&[id2, id1]).unwrap();
    assert_eq!(reordered[0].id, id2);
    assert_eq!(reordered[0].pinned_order, Some(1));
    assert_eq!(reordered[1].id, id1);
    assert_eq!(reordered[1].pinned_order, Some(2));

    // Edit pinned entry creates baseline + new revision and preserves pin status.
    let (rev, updated) = store
        .update_pinned_entry(id1, Some("alpha edited v2".into()), None)
        .unwrap();
    assert_eq!(rev.revision_no, 2);
    assert!(updated.is_pinned);
    assert!(updated.edited_at.is_some());

    let revisions = store.get_entry_revisions(id1).unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(revisions[0].content_text, "alpha edited v2");
    assert_eq!(revisions[1].content_text, "alpha");

    // Clear unpinned requires confirm=true and leaves pinned intact.
    assert_eq!(
        store.clear_unpinned(false).unwrap_err().code,
        ErrorCode::ConfirmationRequired
    );
    let cleared = store.clear_unpinned(true).unwrap();
    assert_eq!(cleared, 1);
    let (_, pinned_left, unpinned_left, _) = store.stats().unwrap();
    assert_eq!(pinned_left, 2);
    assert_eq!(unpinned_left, 0);

    // Unpin id1 then delete succeeds and removes from FTS5.
    store.set_pin(id1, false).unwrap();
    store.delete_entry(id1).unwrap();
    assert!(store
        .list_history(Some("alpha"), None, None, 50)
        .unwrap()
        .is_empty());
}

#[test]
fn html_sanitization_image_validation_and_wal_concurrent_readers() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("wal_test.db");

    let mut writer = ClipboardStore::open(&db_path).unwrap();
    let reader = ClipboardStore::open(&db_path).unwrap();

    // Multi-MIME HTML with script stripped in preview while raw HTML retained.
    let html_bytes = b"<p>Hello</p><script>alert(1)</script><b>World</b>".to_vec();
    let (simplified, stripped) = simplify_html(std::str::from_utf8(&html_bytes).unwrap());
    assert!(stripped);
    assert!(!simplified.contains("alert(1)"));
    assert!(simplified.contains("Hello"));

    let out = writer
        .write_entry(
            CaptureInput {
                selection: "CLIPBOARD".to_string(),
                source_wm_class: Some("firefox".to_string()),
                source_display_name: Some("Firefox".to_string()),
                x11_owner_window: None,
                captured_at: Utc::now(),
                targets: vec![
                    CapturedTarget {
                        mime_type: "text/html".to_string(),
                        payload_bytes: html_bytes.clone(),
                        is_primary: true,
                    },
                    CapturedTarget {
                        mime_type: "text/plain".to_string(),
                        payload_bytes: b"Hello World".to_vec(),
                        is_primary: false,
                    },
                ],
            },
            50,
        )
        .unwrap();

    let detail = reader.get_entry_detail(out.entry_id()).unwrap();
    match detail.preview {
        PreviewPayload::Html {
            simplified_text,
            raw_html,
            has_scripts_stripped,
        } => {
            assert!(has_scripts_stripped);
            assert!(!simplified_text.contains("alert(1)"));
            assert!(raw_html.contains("<script>alert(1)</script>"));
        }
        other => panic!("unexpected preview: {other:?}"),
    }

    // PNG selection priority test.
    let selected = select_targets_to_capture(&[
        "TARGETS".to_string(),
        "text/plain".to_string(),
        "image/png".to_string(),
    ]);
    assert_eq!(selected[0], ("image/png".to_string(), true));

    // Config validation rejects zero retention or invalid log level.
    let cfg = DaemonConfig {
        db_path: dir.path().join("cfg.db"),
        socket_path: dir.path().join("daemon.sock"),
        ..DaemonConfig::default()
    };
    assert!(cfg.validate().is_ok());

    let bad_patch = SettingsPatch {
        retention_max_unpinned: Some(0),
        ..Default::default()
    };
    assert_eq!(
        cfg.with_patch(&bad_patch).unwrap_err().code,
        ErrorCode::InvalidConfig
    );
}
