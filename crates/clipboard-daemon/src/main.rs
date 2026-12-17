use std::path::PathBuf;
use std::time::Duration;

use clipboard_core::{ClipboardStore, DaemonConfig};
use clipboard_daemon::ipc_server::serve_ipc;
use clipboard_daemon::service::DaemonState;
use clipboard_daemon::x11::start_x11_monitor;
use tokio::sync::mpsc;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config_path = parse_config_arg();
    let config = match &config_path {
        Some(path) if path.exists() => DaemonConfig::load_from_file(path)?,
        Some(path) => {
            let default_cfg = DaemonConfig::default();
            default_cfg.save_to_file(path)?;
            default_cfg
        }
        None => DaemonConfig::default(),
    };
    config.validate()?;

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(config.log_level.to_ascii_lowercase()));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let mut store = ClipboardStore::open(&config.db_path)?;
    store.sync_app_settings(&config)?;

    let (x11_tx, mut x11_rx) = mpsc::unbounded_channel();
    let x11_handle = match start_x11_monitor(x11_tx) {
        Ok(handle) => {
            let _ = store.log_event(
                "INFO",
                "DAEMON_STARTED",
                "Daemon Sejarah Clipboard X11 berjaya dimulakan",
            );
            handle
        }
        Err(err) => {
            let _ = store.log_event("ERROR", err.code.as_str(), &err.message);
            error!(code = err.code.as_str(), "{err}");
            std::process::exit(1);
        }
    };

    let socket_path = config.socket_path.clone();
    let state = DaemonState::new(store, config, config_path, Some(x11_handle.clone()));

    // Spawn X11 event consumer task.
    let x11_state = state.clone();
    tokio::spawn(async move {
        while let Some(msg) = x11_rx.recv().await {
            if !x11_state.handle_x11_event(msg) {
                error!("Sambungan X11 gagal; daemon akan berhenti supaya systemd memulakan semula");
                std::process::exit(1);
            }
        }
    });

    // Spawn scheduled retention & lightweight FTS5 maintenance loop (F6.4).
    let maint_state = state.clone();
    tokio::spawn(async move {
        loop {
            let interval_secs = maint_state
                .config
                .read()
                .map(|c| c.cleanup_interval_secs.max(10))
                .unwrap_or(300);
            tokio::time::sleep(Duration::from_secs(interval_secs)).await;
            let st = maint_state.clone();
            let _ = tokio::task::spawn_blocking(move || st.run_scheduled_maintenance()).await;
        }
    });

    info!(
        socket = %socket_path.display(),
        "Daemon Sejarah Clipboard X11 aktif"
    );

    tokio::select! {
        res = serve_ipc(&socket_path, state.clone()) => {
            if let Err(e) = res {
                error!(error = %e, "Pelayan IPC berhenti dengan ralat");
            }
        }
        _ = shutdown_signal() => {
            info!("Isyarat henti diterima; menutup daemon dengan teratur");
        }
    }

    x11_handle.shutdown();
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

fn parse_config_arg() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" || arg == "-c" {
            if let Some(val) = args.next() {
                return Some(PathBuf::from(val));
            }
        }
    }
    std::env::var_os("SEJARAH_CLIPBOARD_CONFIG").map(PathBuf::from)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
