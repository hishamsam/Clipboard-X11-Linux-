use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use chrono::Utc;
use clipboard_core::mime::select_targets_to_capture;
use clipboard_core::{CaptureInput, CapturedTarget, CoreError, ErrorCode};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as XfixesConnectionExt, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as XprotoConnectionExt, CreateWindowAux,
    EventMask, PropMode, PropertyNotifyEvent, SelectionNotifyEvent, SelectionRequestEvent, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

const SELECTION_TIMEOUT: Duration = Duration::from_millis(1500);
const INCR_CHUNK_THRESHOLD: usize = 200_000;

/// Commands sent from the Tokio runtime to the X11 event thread.
pub enum X11Command {
    RestoreClipboard {
        targets: Vec<CapturedTarget>,
        reply: oneshot::Sender<Result<Vec<String>, CoreError>>,
    },
    Shutdown,
}

/// Notifications emitted by the X11 event thread to the daemon writer.
pub enum X11EventMsg {
    Captured(CaptureInput),
    FatalError { code: ErrorCode, message: String },
}

/// Handle used by the Tokio runtime to send commands to the X11 thread.
#[derive(Clone)]
pub struct X11Handle {
    cmd_tx: mpsc::UnboundedSender<X11Command>,
    wake_write_fd: std::os::fd::RawFd,
}

// Wake pipe fd is only written with a single byte and closed when the X11 thread exits.
unsafe impl Send for X11Handle {}
unsafe impl Sync for X11Handle {}

impl X11Handle {
    pub async fn restore_clipboard(
        &self,
        targets: Vec<CapturedTarget>,
    ) -> Result<Vec<String>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(X11Command::RestoreClipboard { targets, reply: tx })
            .map_err(|_| {
                CoreError::new(
                    ErrorCode::X11Unavailable,
                    "Gelung peristiwa X11 tidak lagi aktif",
                )
            })?;
        self.wake();
        rx.await.map_err(|_| {
            CoreError::new(
                ErrorCode::X11Unavailable,
                "Tiada respons daripada pelayan X11 semasa memulihkan clipboard",
            )
        })?
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(X11Command::Shutdown);
        self.wake();
    }

    fn wake(&self) {
        let byte = [1u8; 1];
        unsafe {
            libc::write(self.wake_write_fd, byte.as_ptr() as *const libc::c_void, 1);
        }
    }
}

struct Atoms {
    clipboard: Atom,
    primary: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8_string: Atom,
    wm_class: Atom,
    net_wm_name: Atom,
    wm_name: Atom,
    transfer_prop: Atom,
    atom_type: Atom,
}

struct IncrTransfer {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Vec<u8>,
    offset: usize,
}

/// Verifies X11 + XFixes availability synchronously on startup, then spawns the event thread.
pub fn start_x11_monitor(
    event_tx: mpsc::UnboundedSender<X11EventMsg>,
) -> Result<X11Handle, CoreError> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| {
        CoreError::new(
            ErrorCode::X11Unavailable,
            format!("Gagal menyambung ke pelayan X11: {e}"),
        )
    })?;

    // Check XFixes extension availability (Section 10: 500 XFIXES_UNAVAILABLE).
    let xfixes_ver = conn
        .xfixes_query_version(5, 0)
        .map_err(|e| {
            CoreError::new(
                ErrorCode::XfixesUnavailable,
                format!("Sambungan XFixes tidak tersedia: {e}"),
            )
        })?
        .reply()
        .map_err(|e| {
            CoreError::new(
                ErrorCode::XfixesUnavailable,
                format!("XFixes tidak bertindak balas: {e}"),
            )
        })?;

    info!(
        major = xfixes_ver.major_version,
        minor = xfixes_ver.minor_version,
        "Sambungan X11 dan XFixes disahkan"
    );

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    let atoms = Atoms {
        clipboard: intern_atom(&conn, "CLIPBOARD")?,
        primary: intern_atom(&conn, "PRIMARY")?,
        targets: intern_atom(&conn, "TARGETS")?,
        timestamp: intern_atom(&conn, "TIMESTAMP")?,
        incr: intern_atom(&conn, "INCR")?,
        utf8_string: intern_atom(&conn, "UTF8_STRING")?,
        wm_class: intern_atom(&conn, "WM_CLASS")?,
        net_wm_name: intern_atom(&conn, "_NET_WM_NAME")?,
        wm_name: intern_atom(&conn, "WM_NAME")?,
        transfer_prop: intern_atom(&conn, "SEJARAH_CLIPBOARD_PROP")?,
        atom_type: AtomEnum::ATOM.into(),
    };

    let daemon_win = conn
        .generate_id()
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        daemon_win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?;

    let mask = SelectionEventMask::SET_SELECTION_OWNER;
    conn.xfixes_select_selection_input(root, atoms.clipboard, mask)
        .map_err(|e| CoreError::new(ErrorCode::XfixesUnavailable, e.to_string()))?;
    conn.xfixes_select_selection_input(root, atoms.primary, mask)
        .map_err(|e| CoreError::new(ErrorCode::XfixesUnavailable, e.to_string()))?;
    conn.flush()
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?;

    // Create a self-pipe so Tokio commands wake `poll()` immediately without CPU polling.
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "Gagal mencipta saluran paip bangun X11",
        ));
    }
    let wake_read_fd = fds[0];
    let wake_write_fd = fds[1];

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let handle = X11Handle {
        cmd_tx,
        wake_write_fd,
    };

    std::thread::Builder::new()
        .name("x11-xfixes-loop".to_string())
        .spawn(move || {
            run_x11_loop(
                conn,
                daemon_win,
                atoms,
                wake_read_fd,
                wake_write_fd,
                &mut cmd_rx,
                &event_tx,
            );
        })
        .map_err(|e| {
            CoreError::new(
                ErrorCode::InternalError,
                format!("Gagal memulakan bebenang X11: {e}"),
            )
        })?;

    Ok(handle)
}

fn run_x11_loop(
    conn: RustConnection,
    daemon_win: Window,
    atoms: Atoms,
    wake_read_fd: i32,
    wake_write_fd: i32,
    cmd_rx: &mut mpsc::UnboundedReceiver<X11Command>,
    event_tx: &mpsc::UnboundedSender<X11EventMsg>,
) {
    let mut atom_name_cache: HashMap<Atom, String> = HashMap::new();
    let mut owned_targets: Vec<CapturedTarget> = Vec::new();
    let mut owned_timestamp: u32 = x11rb::CURRENT_TIME;
    let mut incr_outgoing: HashMap<(Window, Atom), IncrTransfer> = HashMap::new();
    let mut ignore_next_self_owner = false;

    let x11_fd = conn.stream().as_raw_fd();

    loop {
        // Drain pending commands before polling.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                X11Command::Shutdown => {
                    unsafe {
                        libc::close(wake_read_fd);
                        libc::close(wake_write_fd);
                    }
                    return;
                }
                X11Command::RestoreClipboard { targets, reply } => {
                    let res = handle_restore_command(
                        &conn,
                        daemon_win,
                        &atoms,
                        targets,
                        &mut owned_targets,
                        &mut owned_timestamp,
                        &mut ignore_next_self_owner,
                    );
                    let _ = reply.send(res);
                }
            }
        }

        // Process all queued X11 events.
        loop {
            match conn.poll_for_event() {
                Ok(Some(ev)) => {
                    handle_x11_event(
                        &conn,
                        daemon_win,
                        &atoms,
                        ev,
                        &mut atom_name_cache,
                        &owned_targets,
                        owned_timestamp,
                        &mut incr_outgoing,
                        &mut ignore_next_self_owner,
                        event_tx,
                    );
                }
                Ok(None) => break,
                Err(e) => {
                    error!(error = %e, "Sambungan X11 terputus");
                    let _ = event_tx.send(X11EventMsg::FatalError {
                        code: ErrorCode::X11Unavailable,
                        message: format!("Sambungan X11 terputus: {e}"),
                    });
                    unsafe {
                        libc::close(wake_read_fd);
                        libc::close(wake_write_fd);
                    }
                    return;
                }
            }
        }

        // Sleep cleanly via poll(2) on both X11 socket and command wake pipe.
        let mut pollfds = [
            libc::pollfd {
                fd: x11_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ret = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, -1) };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            error!(error = %err, "poll(2) gagal dalam gelung X11");
            break;
        }
        if pollfds[1].revents & libc::POLLIN != 0 {
            let mut drain = [0u8; 64];
            unsafe {
                while libc::read(wake_read_fd, drain.as_mut_ptr() as *mut libc::c_void, 64) > 0 {}
            }
        }
    }

    unsafe {
        libc::close(wake_read_fd);
        libc::close(wake_write_fd);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_x11_event(
    conn: &RustConnection,
    daemon_win: Window,
    atoms: &Atoms,
    event: Event,
    atom_cache: &mut HashMap<Atom, String>,
    owned_targets: &[CapturedTarget],
    owned_timestamp: u32,
    incr_outgoing: &mut HashMap<(Window, Atom), IncrTransfer>,
    ignore_next_self_owner: &mut bool,
    event_tx: &mpsc::UnboundedSender<X11EventMsg>,
) {
    match event {
        Event::XfixesSelectionNotify(ev) => {
            if ev.selection != atoms.clipboard && ev.selection != atoms.primary {
                return;
            }
            if ev.owner == x11rb::NONE {
                return;
            }
            if ev.owner == daemon_win {
                if *ignore_next_self_owner {
                    *ignore_next_self_owner = false;
                }
                debug!("Mengabaikan peristiwa XFixes daripada tetingkap pemulihan daemon sendiri");
                return;
            }

            let selection_name = if ev.selection == atoms.clipboard {
                "CLIPBOARD"
            } else {
                "PRIMARY"
            };

            match capture_selection(conn, daemon_win, atoms, ev.selection, ev.owner, atom_cache) {
                Ok(Some(mut input)) => {
                    input.selection = selection_name.to_string();
                    let _ = event_tx.send(X11EventMsg::Captured(input));
                }
                Ok(None) => {
                    debug!(selection = selection_name, "Tiada muatan berguna untuk dirakam");
                }
                Err(e) => {
                    warn!(selection = selection_name, error = %e, "Gagal membaca pemilihan X11; diabaikan tanpa entri separa");
                }
            }
        }
        Event::SelectionRequest(req) => {
            handle_selection_request(
                conn,
                atoms,
                req,
                owned_targets,
                owned_timestamp,
                incr_outgoing,
            );
        }
        Event::PropertyNotify(prop_ev) => {
            if prop_ev.state == x11rb::protocol::xproto::Property::DELETE {
                continue_incr_send(conn, prop_ev, incr_outgoing);
            }
        }
        _ => {}
    }
}

fn handle_restore_command(
    conn: &RustConnection,
    daemon_win: Window,
    atoms: &Atoms,
    targets: Vec<CapturedTarget>,
    owned_targets: &mut Vec<CapturedTarget>,
    owned_timestamp: &mut u32,
    ignore_next_self_owner: &mut bool,
) -> Result<Vec<String>, CoreError> {
    let valid_targets: Vec<CapturedTarget> = targets
        .into_iter()
        .filter(|t| !t.payload_bytes.is_empty())
        .collect();

    if valid_targets.is_empty() {
        return Err(CoreError::new(
            ErrorCode::NoRestorableTarget,
            "Tiada sasaran MIME yang boleh dipulihkan untuk entri ini",
        ));
    }

    let supported: Vec<String> = valid_targets.iter().map(|t| t.mime_type.clone()).collect();
    *owned_targets = valid_targets;
    *owned_timestamp = x11rb::CURRENT_TIME;
    *ignore_next_self_owner = true;

    conn.set_selection_owner(daemon_win, atoms.clipboard, x11rb::CURRENT_TIME)
        .map_err(|e| {
            CoreError::new(
                ErrorCode::X11Unavailable,
                format!("Gagal menetapkan pemilik CLIPBOARD: {e}"),
            )
        })?;
    conn.flush()
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?;

    let owner = conn
        .get_selection_owner(atoms.clipboard)
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?
        .reply()
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?;

    if owner.owner != daemon_win {
        return Err(CoreError::new(
            ErrorCode::NoRestorableTarget,
            "Gagal mengambil alih pemilikan CLIPBOARD pada pelayan X11",
        ));
    }

    Ok(supported)
}

fn handle_selection_request(
    conn: &RustConnection,
    atoms: &Atoms,
    req: SelectionRequestEvent,
    owned_targets: &[CapturedTarget],
    owned_timestamp: u32,
    incr_outgoing: &mut HashMap<(Window, Atom), IncrTransfer>,
) {
    let property = if req.property == x11rb::NONE {
        req.target
    } else {
        req.property
    };

    let mut notify_prop = x11rb::NONE;

    if req.target == atoms.targets {
        let mut target_atoms = vec![atoms.targets, atoms.timestamp];
        for t in owned_targets {
            if let Ok(a) = intern_atom(conn, &t.mime_type) {
                target_atoms.push(a);
                if t.mime_type == "text/plain" {
                    target_atoms.push(atoms.utf8_string);
                }
            }
        }
        let bytes: Vec<u8> = target_atoms
            .iter()
            .flat_map(|a| a.to_ne_bytes())
            .collect();
        if conn
            .change_property(
                PropMode::REPLACE,
                req.requestor,
                property,
                atoms.atom_type,
                32,
                target_atoms.len() as u32,
                &bytes,
            )
            .is_ok()
        {
            notify_prop = property;
        }
    } else if req.target == atoms.timestamp {
        let bytes = owned_timestamp.to_ne_bytes();
        if conn
            .change_property(
                PropMode::REPLACE,
                req.requestor,
                property,
                AtomEnum::INTEGER,
                32,
                1,
                &bytes,
            )
            .is_ok()
        {
            notify_prop = property;
        }
    } else {
        let target_name = get_atom_name(conn, req.target).unwrap_or_default();
        let matched = owned_targets.iter().find(|t| {
            t.mime_type.eq_ignore_ascii_case(&target_name)
                || (t.mime_type == "text/plain"
                    && (req.target == atoms.utf8_string
                        || target_name.eq_ignore_ascii_case("text/plain;charset=utf-8")
                        || target_name.eq_ignore_ascii_case("STRING")
                        || target_name.eq_ignore_ascii_case("TEXT")))
        });

        if let Some(target_data) = matched {
            if target_data.payload_bytes.len() > INCR_CHUNK_THRESHOLD {
                // Begin INCR transfer.
                let _ = conn.change_window_attributes(
                    req.requestor,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                );
                let size_val = (target_data.payload_bytes.len() as u32).to_ne_bytes();
                if conn
                    .change_property(
                        PropMode::REPLACE,
                        req.requestor,
                        property,
                        atoms.incr,
                        32,
                        1,
                        &size_val,
                    )
                    .is_ok()
                {
                    incr_outgoing.insert(
                        (req.requestor, property),
                        IncrTransfer {
                            requestor: req.requestor,
                            property,
                            target: req.target,
                            data: target_data.payload_bytes.clone(),
                            offset: 0,
                        },
                    );
                    notify_prop = property;
                }
            } else if conn
                .change_property(
                    PropMode::REPLACE,
                    req.requestor,
                    property,
                    req.target,
                    8,
                    target_data.payload_bytes.len() as u32,
                    &target_data.payload_bytes,
                )
                .is_ok()
            {
                notify_prop = property;
            }
        }
    }

    let notify = SelectionNotifyEvent {
        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: req.time,
        requestor: req.requestor,
        selection: req.selection,
        target: req.target,
        property: notify_prop,
    };
    let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
    let _ = conn.flush();
}

fn continue_incr_send(
    conn: &RustConnection,
    prop_ev: PropertyNotifyEvent,
    incr_outgoing: &mut HashMap<(Window, Atom), IncrTransfer>,
) {
    let key = (prop_ev.window, prop_ev.atom);
    let Some(transfer) = incr_outgoing.get_mut(&key) else {
        return;
    };

    if transfer.offset >= transfer.data.len() {
        let _ = conn.change_property(
            PropMode::REPLACE,
            transfer.requestor,
            transfer.property,
            transfer.target,
            8,
            0,
            &[],
        );
        let _ = conn.flush();
        incr_outgoing.remove(&key);
        return;
    }

    let end = (transfer.offset + INCR_CHUNK_THRESHOLD).min(transfer.data.len());
    let chunk = &transfer.data[transfer.offset..end];
    if conn
        .change_property(
            PropMode::REPLACE,
            transfer.requestor,
            transfer.property,
            transfer.target,
            8,
            chunk.len() as u32,
            chunk,
        )
        .is_ok()
    {
        transfer.offset = end;
        let _ = conn.flush();
    } else {
        incr_outgoing.remove(&key);
    }
}

fn capture_selection(
    conn: &RustConnection,
    daemon_win: Window,
    atoms: &Atoms,
    selection: Atom,
    owner: Window,
    atom_cache: &mut HashMap<Atom, String>,
) -> Result<Option<CaptureInput>, String> {
    let (wm_class, display_name) = read_owner_app_metadata(conn, atoms, owner);

    // 1. Request TARGETS list.
    let target_atoms = match request_selection_bytes(conn, daemon_win, atoms, selection, atoms.targets) {
        Ok(Some((prop_type, bytes))) if prop_type == atoms.atom_type || bytes.len() % 4 == 0 => {
            bytes
                .chunks_exact(4)
                .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                .collect::<Vec<Atom>>()
        }
        Ok(_) => Vec::new(),
        Err(e) => return Err(e),
    };

    let mut available_names = Vec::new();
    let mut name_to_atom = HashMap::new();
    for atom in target_atoms {
        if atom == x11rb::NONE {
            continue;
        }
        let name = if let Some(cached) = atom_cache.get(&atom) {
            cached.clone()
        } else if let Ok(fetched) = get_atom_name(conn, atom) {
            atom_cache.insert(atom, fetched.clone());
            fetched
        } else {
            continue;
        };
        name_to_atom.insert(name.clone(), atom);
        available_names.push(name);
    }

    // Fallback when TARGETS isn't provided: try UTF8_STRING.
    let selected = if available_names.is_empty() {
        name_to_atom.insert("UTF8_STRING".to_string(), atoms.utf8_string);
        vec![("UTF8_STRING".to_string(), true)]
    } else {
        select_targets_to_capture(&available_names)
    };

    if selected.is_empty() {
        return Ok(None);
    }

    let mut captured_targets = Vec::new();
    for (mime_name, is_primary) in selected {
        let Some(&target_atom) = name_to_atom.get(&mime_name) else {
            continue;
        };
        match request_selection_bytes(conn, daemon_win, atoms, selection, target_atom) {
            Ok(Some((_, bytes))) if !bytes.is_empty() => {
                captured_targets.push(CapturedTarget {
                    mime_type: mime_name,
                    payload_bytes: bytes,
                    is_primary,
                });
            }
            Ok(_) => {}
            Err(e) => {
                debug!(mime = %mime_name, error = %e, "Sasaran MIME tamat masa atau gagal dibaca");
            }
        }
    }

    if captured_targets.is_empty() {
        return Ok(None);
    }

    // Ensure at least one target is marked primary if the original primary was empty.
    if !captured_targets.iter().any(|t| t.is_primary) {
        captured_targets[0].is_primary = true;
    }

    Ok(Some(CaptureInput {
        selection: "CLIPBOARD".to_string(),
        source_wm_class: wm_class,
        source_display_name: display_name,
        x11_owner_window: Some(format!("0x{owner:x}")),
        captured_at: Utc::now(),
        targets: captured_targets,
    }))
}

fn request_selection_bytes(
    conn: &RustConnection,
    daemon_win: Window,
    atoms: &Atoms,
    selection: Atom,
    target: Atom,
) -> Result<Option<(Atom, Vec<u8>)>, String> {
    let _ = conn.delete_property(daemon_win, atoms.transfer_prop);
    conn.convert_selection(
        daemon_win,
        selection,
        target,
        atoms.transfer_prop,
        x11rb::CURRENT_TIME,
    )
    .map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;

    let deadline = Instant::now() + SELECTION_TIMEOUT;
    let notify = loop {
        if Instant::now() >= deadline {
            return Err("Permintaan pemilihan X11 tamat masa".to_string());
        }
        if let Some(ev) = conn.poll_for_event().map_err(|e| e.to_string())? {
            if let Event::SelectionNotify(sn) = ev {
                if sn.requestor == daemon_win && sn.selection == selection && sn.target == target {
                    break sn;
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    if notify.property == x11rb::NONE {
        return Ok(None);
    }

    let prop_reply = conn
        .get_property(
            true,
            daemon_win,
            notify.property,
            AtomEnum::ANY,
            0,
            u32::MAX / 4,
        )
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;

    if prop_reply.type_ == atoms.incr {
        return read_incr_property(conn, daemon_win, notify.property, deadline);
    }

    Ok(Some((prop_reply.type_, prop_reply.value)))
}

fn read_incr_property(
    conn: &RustConnection,
    daemon_win: Window,
    property: Atom,
    deadline: Instant,
) -> Result<Option<(Atom, Vec<u8>)>, String> {
    let mut accumulated = Vec::new();
    let mut last_type = x11rb::NONE;

    loop {
        if Instant::now() >= deadline {
            return Err("Pemindahan INCR X11 tamat masa".to_string());
        }
        if let Some(ev) = conn.poll_for_event().map_err(|e| e.to_string())? {
            if let Event::PropertyNotify(pn) = ev {
                if pn.window == daemon_win
                    && pn.atom == property
                    && pn.state == x11rb::protocol::xproto::Property::NEW_VALUE
                {
                    let reply = conn
                        .get_property(true, daemon_win, property, AtomEnum::ANY, 0, u32::MAX / 4)
                        .map_err(|e| e.to_string())?
                        .reply()
                        .map_err(|e| e.to_string())?;
                    if reply.value.is_empty() {
                        break;
                    }
                    last_type = reply.type_;
                    accumulated.extend_from_slice(&reply.value);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    Ok(Some((last_type, accumulated)))
}

fn read_owner_app_metadata(
    conn: &RustConnection,
    atoms: &Atoms,
    owner: Window,
) -> (Option<String>, Option<String>) {
    let wm_class = conn
        .get_property(false, owner, atoms.wm_class, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| {
            let parts: Vec<&str> = r
                .value
                .split(|&b| b == 0)
                .filter_map(|slice| std::str::from_utf8(slice).ok())
                .filter(|s| !s.is_empty())
                .collect();
            parts.last().map(|s| s.to_string())
        });

    let display_name = conn
        .get_property(false, owner, atoms.net_wm_name, atoms.utf8_string, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| String::from_utf8(r.value).ok())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            conn.get_property(false, owner, atoms.wm_name, AtomEnum::STRING, 0, 256)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| String::from_utf8(r.value).ok())
                .filter(|s| !s.trim().is_empty())
        });

    (wm_class, display_name)
}

fn intern_atom(conn: &RustConnection, name: &str) -> Result<Atom, CoreError> {
    conn.intern_atom(false, name.as_bytes())
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| CoreError::new(ErrorCode::X11Unavailable, e.to_string()))
}

fn get_atom_name(conn: &RustConnection, atom: Atom) -> Result<String, String> {
    let reply = conn
        .get_atom_name(atom)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&reply.name).into_owned())
}
