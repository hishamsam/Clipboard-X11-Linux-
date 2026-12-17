use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use clipboard_core::{ErrorCode, IpcRequest, IpcResponse};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::{debug, error, info, warn};

use crate::service::DaemonState;

/// Binds the local Unix domain socket and serves JSON-line IPC connections.
pub async fn serve_ipc(socket_path: &Path, state: DaemonState) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path)?;
    // Allow local desktop users on the shared machine to connect via local socket.
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o666));
    info!(path = %socket_path.display(), "Pelayan soket Unix IPC sedia menerima sambungan");

    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let st = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, st).await {
                        debug!(error = %e, "Sambungan IPC ditutup");
                    }
                });
            }
            Err(e) => {
                error!(error = %e, "Ralat menerima sambungan soket Unix");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

async fn handle_connection(stream: UnixStream, state: DaemonState) -> anyhow::Result<()> {
    let peer_uid = extract_peer_uid(&stream).unwrap_or_else(|e| {
        warn!(error = %e, "Gagal membaca SO_PEERCRED; menggunakan UID tanpa keistimewaan");
        u32::MAX
    });

    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: IpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = IpcResponse::err(
                    ErrorCode::InvalidRequest,
                    format!("Format permintaan IPC tidak sah: {e}"),
                );
                let json = serde_json::to_string(&resp)?;
                writer.write_all(json.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
                continue;
            }
        };

        let is_subscribe = matches!(req, IpcRequest::HistorySubscribe);
        let resp = state.handle_ipc_request(req, peer_uid).await;
        let json = serde_json::to_string(&resp)?;
        writer.write_all(json.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;

        if is_subscribe {
            let mut rx = state.change_tx.subscribe();
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        let ev_json = serde_json::to_string(&notif)?;
                        if writer.write_all(ev_json.as_bytes()).await.is_err()
                            || writer.write_all(b"\n").await.is_err()
                            || writer.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            break;
        }
    }

    Ok(())
}

/// Extracts caller UID from Linux `SO_PEERCRED` on the Unix domain socket.
fn extract_peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let fd = stream.as_raw_fd();
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred) as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 {
        Ok(cred.uid)
    } else {
        Err(std::io::Error::last_os_error())
    }
}
