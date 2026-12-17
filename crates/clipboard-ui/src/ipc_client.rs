use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clipboard_core::{
    DaemonConfig, ErrorCode, HistoryChangeNotification, IpcRequest, IpcResponse,
};

/// Synchronous local Unix domain socket IPC client for the GTK4 UI.
#[derive(Clone)]
pub struct IpcClient {
    socket_path: PathBuf,
}

impl IpcClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn from_default_config() -> Self {
        let cfg = std::env::var_os("SEJARAH_CLIPBOARD_CONFIG")
            .map(PathBuf::from)
            .and_then(|p| DaemonConfig::load_from_file(&p).ok())
            .unwrap_or_default();
        Self::new(cfg.socket_path)
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends a single JSON-line IPC request and parses the response.
    pub fn request(&self, req: &IpcRequest) -> Result<IpcResponse, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("Tidak dapat berhubung dengan daemon: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let encoded = serde_json::to_string(req)
            .map_err(|e| format!("Gagal mengekod permintaan IPC: {e}"))?;
        stream
            .write_all(encoded.as_bytes())
            .and_then(|_| stream.write_all(b"\n"))
            .and_then(|_| stream.flush())
            .map_err(|e| format!("Gagal menghantar permintaan ke daemon: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("Gagal membaca respons daemon: {e}"))?;
        if line.trim().is_empty() {
            return Err("Daemon menutup sambungan tanpa respons".to_string());
        }

        serde_json::from_str(&line)
            .map_err(|e| format!("Respons daemon tidak sah: {e}"))
    }

    /// Opens a long-lived `history.subscribe` stream and invokes `on_event` on each push notification.
    pub fn subscribe_loop<F>(&self, mut on_event: F) -> Result<(), String>
    where
        F: FnMut(HistoryChangeNotification) -> bool,
    {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("Sambungan langganan gagal: {e}"))?;
        let req = serde_json::to_string(&IpcRequest::HistorySubscribe)
            .map_err(|e| e.to_string())?;
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.write_all(b"\n"))
            .and_then(|_| stream.flush())
            .map_err(|e| e.to_string())?;

        let mut reader = BufReader::new(stream);
        let mut ack_line = String::new();
        reader.read_line(&mut ack_line).map_err(|e| e.to_string())?;
        let ack: IpcResponse =
            serde_json::from_str(&ack_line).map_err(|e| e.to_string())?;
        if ack.status != 200 {
            return Err(ack
                .error_message
                .unwrap_or_else(|| "Langganan ditolak".to_string()));
        }

        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => return Err("Daemon terputus".to_string()),
                Ok(_) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Ok(notif) = serde_json::from_str::<HistoryChangeNotification>(&line) {
                        if !on_event(notif) {
                            return Ok(());
                        }
                    }
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

pub fn format_ipc_error(resp: &IpcResponse) -> String {
    let code = resp
        .error_code
        .map(|c| c.as_str().to_string())
        .unwrap_or_else(|| ErrorCode::InternalError.as_str().to_string());
    let msg = resp
        .error_message
        .as_deref()
        .unwrap_or("Operasi gagal");
    format!("[{code}] {msg}")
}
