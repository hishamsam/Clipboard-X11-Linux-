use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use clipboard_core::{
    CaptureInput, CapturedTarget, ClipboardStore, DaemonConfig, ErrorCode,
    HistoryChangeNotification, IpcPayload, IpcRequest, IpcResponse,
};
use clipboard_daemon::ipc_server::serve_ipc;
use clipboard_daemon::service::DaemonState;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

async fn send_ipc(socket: &Path, req: &IpcRequest) -> IpcResponse {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let payload = serde_json::to_string(req).unwrap();
    stream.write_all(payload.as_bytes()).await.unwrap();
    stream.write_all(b"\n").await.unwrap();
    stream.flush().await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn ipc_end_to_end_and_config_reload_and_uid_checks() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let sock_path = dir.path().join("test.sock");
    let cfg_path = dir.path().join("config.toml");

    let cfg = DaemonConfig {
        db_path: db_path.clone(),
        socket_path: sock_path.clone(),
        retention_max_unpinned: 50,
        cleanup_interval_secs: 60,
        log_level: "INFO".to_string(),
        systemd_unit: "sejarah-clipboard-x11.service".to_string(),
        systemd_user_mode: true,
    };
    cfg.save_to_file(&cfg_path).unwrap();

    let store = ClipboardStore::open(&db_path).unwrap();
    let state = DaemonState::new(store, cfg.clone(), Some(cfg_path.clone()), None);

    // Spawn IPC server.
    let srv_state = state.clone();
    let srv_sock = sock_path.clone();
    let server_handle = tokio::spawn(async move {
        let _ = serve_ipc(&srv_sock, srv_state).await;
    });

    // Wait briefly for socket binding.
    for _ in 0..20 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Subscribe on a second connection to verify live push notifications.
    let mut sub_stream = UnixStream::connect(&sock_path).await.unwrap();
    let sub_req = serde_json::to_string(&IpcRequest::HistorySubscribe).unwrap();
    sub_stream.write_all(sub_req.as_bytes()).await.unwrap();
    sub_stream.write_all(b"\n").await.unwrap();
    sub_stream.flush().await.unwrap();
    let mut sub_reader = BufReader::new(sub_stream);
    let mut first_line = String::new();
    sub_reader.read_line(&mut first_line).await.unwrap();
    let sub_ack: IpcResponse = serde_json::from_str(&first_line).unwrap();
    assert_eq!(sub_ack.status, 200);

    // Simulate X11 capture.
    state.record_capture(CaptureInput {
        selection: "CLIPBOARD".to_string(),
        source_wm_class: Some("Alacritty".to_string()),
        source_display_name: Some("Alacritty".to_string()),
        x11_owner_window: Some("0x42".to_string()),
        captured_at: Utc::now(),
        targets: vec![CapturedTarget {
            mime_type: "text/plain".to_string(),
            payload_bytes: b"systemctl status sejarah-clipboard-x11".to_vec(),
            is_primary: true,
        }],
    });

    // Subscriber receives push notification.
    let mut push_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), sub_reader.read_line(&mut push_line))
        .await
        .unwrap()
        .unwrap();
    let notif: HistoryChangeNotification = serde_json::from_str(&push_line).unwrap();
    assert_eq!(notif.event, "entry_created");
    let entry_id = notif.entry_id.unwrap();

    // Query history.search via IPC.
    let search_resp = send_ipc(
        &sock_path,
        &IpcRequest::HistorySearch {
            query: "systemctl".to_string(),
            mime: Some("text".to_string()),
            source: Some("Alacritty".to_string()),
            limit: None,
        },
    )
    .await;
    assert_eq!(search_resp.status, 200);
    let entries = match search_resp.data.unwrap() {
        IpcPayload::HistoryList { entries } => entries,
        other => panic!("unexpected payload: {other:?}"),
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, entry_id);

    // Pin and edit entry via IPC.
    let pin_resp = send_ipc(
        &sock_path,
        &IpcRequest::PinSet {
            entry_id,
            pinned: true,
        },
    )
    .await;
    assert_eq!(pin_resp.status, 200);

    // Deleting pinned entry returns 409 ENTRY_PINNED.
    let del_pinned = send_ipc(&sock_path, &IpcRequest::HistoryDelete { entry_id }).await;
    assert_eq!(del_pinned.status, 409);
    assert_eq!(del_pinned.error_code, Some(ErrorCode::EntryPinned));

    // Invalid config reload keeps old active configuration (F7.3).
    std::fs::write(&cfg_path, "retention_max_unpinned = 0\nlog_level = 'BOGUS'\n").unwrap();
    let reload_err = send_ipc(&sock_path, &IpcRequest::SettingsReload).await;
    assert_eq!(reload_err.status, 400);
    assert_eq!(reload_err.error_code, Some(ErrorCode::InvalidConfig));

    let settings_now = send_ipc(&sock_path, &IpcRequest::SettingsGet).await;
    match settings_now.data.unwrap() {
        IpcPayload::Settings {
            retention_max_unpinned,
            log_level,
            ..
        } => {
            assert_eq!(retention_max_unpinned, 50);
            assert_eq!(log_level, "INFO");
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Foreign UID is denied on destructive / admin actions (Section 9).
    let denied = state
        .handle_ipc_request(
            IpcRequest::HistoryClearUnpinned { confirm: true },
            state.daemon_uid.saturating_add(1),
        )
        .await;
    assert_eq!(denied.status, 403);
    assert_eq!(denied.error_code, Some(ErrorCode::PermissionDenied));

    // Daemon status succeeds and reports entry counts.
    let status_resp = send_ipc(&sock_path, &IpcRequest::DaemonStatus).await;
    assert_eq!(status_resp.status, 200);
    match status_resp.data.unwrap() {
        IpcPayload::DaemonStatus { status } => {
            assert_eq!(status.entry_count, 1);
            assert_eq!(status.pinned_count, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    server_handle.abort();
}

#[tokio::test]
async fn live_x11_xfixes_capture_and_restore_roundtrip() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("DISPLAY tidak ditetapkan; ujian X11 langsung dilangkau");
        return;
    }

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("x11_live.db");
    let sock_path = dir.path().join("x11_live.sock");

    let cfg = DaemonConfig {
        db_path: db_path.clone(),
        socket_path: sock_path.clone(),
        ..DaemonConfig::default()
    };
    let store = ClipboardStore::open(&db_path).unwrap();
    let (x11_tx, mut x11_rx) = tokio::sync::mpsc::unbounded_channel();
    let x11_handle = match clipboard_daemon::x11::start_x11_monitor(x11_tx) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("X11/XFixes tidak tersedia dalam persekitaran ujian: {e}");
            return;
        }
    };

    let state = DaemonState::new(store, cfg, None, Some(x11_handle.clone()));
    let st_loop = state.clone();
    let consumer = tokio::spawn(async move {
        while let Some(msg) = x11_rx.recv().await {
            if !st_loop.handle_x11_event(msg) {
                break;
            }
        }
    });

    // Trigger an XFixes CLIPBOARD change via xclip if installed.
    let marker = format!("sejarah-x11-test-{}", uuid::Uuid::new_v4());
    let xclip_ok = std::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-i"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(ref mut stdin) = child.stdin {
                stdin.write_all(marker.as_bytes())?;
            }
            child.wait()
        })
        .map(|s| s.success())
        .unwrap_or(false);

    if xclip_ok {
        let mut found_id = None;
        for _ in 0..30 {
            let entries = state
                .store
                .lock()
                .unwrap()
                .list_history(Some("sejarah"), None, None, 20)
                .unwrap();
            if let Some(hit) = entries.into_iter().find(|e| e.preview_text.contains(&marker)) {
                found_id = Some(hit.id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let id = found_id.expect("Daemon XFixes mesti merakam salinan CLIPBOARD baharu");

        // Test restoring via clipboard.copy IPC handler (updates use_count to 2).
        let copy_resp = state
            .handle_ipc_request(IpcRequest::ClipboardCopy { entry_id: id }, state.daemon_uid)
            .await;
        assert_eq!(copy_resp.status, 200);
        match copy_resp.data.unwrap() {
            IpcPayload::ClipboardCopy { usage } => assert_eq!(usage.use_count, 2),
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    x11_handle.shutdown();
    consumer.abort();
}
