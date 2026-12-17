use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use clipboard_core::{
    ClipboardEntryDetail, ClipboardEntrySummary, ContentKind, DaemonStatus, EntryRevision,
    IpcPayload, IpcRequest, PreviewPayload, ServiceAction, SourceApp,
};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use uuid::Uuid;

use crate::ipc_client::{format_ipc_error, IpcClient};

const APP_CSS: &str = "
.monospace-preview {
    font-family: monospace;
    font-size: 10.5pt;
}
.badge-pin {
    background-color: alpha(@accent_bg_color, 0.22);
    color: @accent_fg_color;
    border-radius: 6px;
    padding: 2px 6px;
    font-size: 8.5pt;
    font-weight: bold;
}
.badge-count {
    background-color: alpha(@theme_fg_color, 0.10);
    border-radius: 6px;
    padding: 2px 6px;
    font-size: 8.5pt;
}
.status-connected {
    color: #2e7d32;
    font-weight: bold;
}
.status-disconnected {
    color: #c62828;
    font-weight: bold;
}
.banner-error {
    background-color: alpha(#d32f2f, 0.12);
    border-radius: 6px;
    padding: 6px 10px;
}
.section-header {
    font-weight: bold;
    font-size: 9pt;
    opacity: 0.75;
    margin-top: 6px;
    margin-bottom: 2px;
}
";

struct UiState {
    client: IpcClient,
    entries: Vec<ClipboardEntrySummary>,
    sources: Vec<SourceApp>,
    selected_id: Option<Uuid>,
    selected_detail: Option<ClipboardEntryDetail>,
    connected: bool,
    suppress_filter_signals: bool,
    search_debounce_source: Option<glib::SourceId>,
}

#[derive(Clone)]
struct Widgets {
    window: gtk4::ApplicationWindow,
    status_label: gtk4::Label,
    search_entry: gtk4::SearchEntry,
    mime_dropdown: gtk4::DropDown,
    source_dropdown: gtk4::DropDown,
    error_banner: gtk4::Box,
    error_label: gtk4::Label,
    pinned_list: gtk4::ListBox,
    history_list: gtk4::ListBox,
    pinned_header: gtk4::Label,
    history_header: gtk4::Label,
    preview_stack: gtk4::Stack,
    preview_meta_label: gtk4::Label,
    text_view: gtk4::TextView,
    html_notice_label: gtk4::Label,
    html_raw_toggle: gtk4::CheckButton,
    html_text_view: gtk4::TextView,
    image_picture: gtk4::Picture,
    image_placeholder_label: gtk4::Label,
    image_info_label: gtk4::Label,
    file_list_box: gtk4::ListBox,
    custom_info_label: gtk4::Label,
    custom_text_view: gtk4::TextView,
    btn_copy: gtk4::Button,
    btn_pin: gtk4::Button,
    btn_edit: gtk4::Button,
    btn_delete: gtk4::Button,
    btn_clear: gtk4::Button,
    btn_settings: gtk4::Button,
}

pub fn build_ui(app: &gtk4::Application) {
    load_css();

    let window = gtk4::ApplicationWindow::builder()
        .application(app)
        .title("Sejarah Clipboard X11")
        .default_width(1060)
        .default_height(680)
        .build();

    let header = gtk4::HeaderBar::new();
    let title_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    let title_label = gtk4::Label::new(Some("Sejarah Clipboard X11"));
    title_label.add_css_class("title");
    let status_label = gtk4::Label::new(Some("Menyambung..."));
    status_label.add_css_class("status-disconnected");
    title_box.append(&title_label);
    title_box.append(&status_label);
    header.set_title_widget(Some(&title_box));

    let btn_clear = gtk4::Button::with_label("Kosongkan Tidak Dipin");
    btn_clear.set_tooltip_text(Some("Padam semua entri tidak dipin (entri dipin dikekalkan)"));
    let btn_settings = gtk4::Button::with_label("Tetapan & Status");
    header.pack_end(&btn_settings);
    header.pack_end(&btn_clear);
    window.set_titlebar(Some(&header));

    let root_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    root_box.set_margin_top(10);
    root_box.set_margin_bottom(10);
    root_box.set_margin_start(10);
    root_box.set_margin_end(10);

    // Search & filter bar (F2.2 / F2.3)
    let filter_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let search_entry = gtk4::SearchEntry::new();
    search_entry.set_hexpand(true);
    search_entry.set_placeholder_text(Some("Cari teks, kod, HTML atau laluan fail (FTS5)..."));

    let mime_dropdown = gtk4::DropDown::from_strings(&[
        "Semua Jenis",
        "Teks Biasa",
        "HTML",
        "Imej (PNG/JPEG)",
        "URI Fail",
        "MIME Tersuai",
    ]);
    let source_dropdown = gtk4::DropDown::from_strings(&["Semua Aplikasi"]);

    filter_bar.append(&search_entry);
    filter_bar.append(&mime_dropdown);
    filter_bar.append(&source_dropdown);
    root_box.append(&filter_bar);

    // Validation / connection error banner
    let error_banner = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    error_banner.add_css_class("banner-error");
    error_banner.set_visible(false);
    let error_label = gtk4::Label::new(None);
    error_label.set_wrap(true);
    error_label.set_xalign(0.0);
    error_label.set_hexpand(true);
    error_banner.append(&error_label);
    root_box.append(&error_banner);

    // Split pane: Left (Pinned + Recent History) | Right (Preview & Actions)
    let paned = gtk4::Paned::new(gtk4::Orientation::Horizontal);
    paned.set_vexpand(true);
    paned.set_position(430);

    // Left pane
    let left_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();
    let left_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    left_box.set_margin_end(6);

    let pinned_header = gtk4::Label::new(Some("ENTRI DIPIN"));
    pinned_header.add_css_class("section-header");
    pinned_header.set_xalign(0.0);

    let pinned_list = gtk4::ListBox::new();
    pinned_list.set_selection_mode(gtk4::SelectionMode::Single);
    pinned_list.add_css_class("boxed-list");

    let history_header = gtk4::Label::new(Some("SEJARAH TERKINI"));
    history_header.add_css_class("section-header");
    history_header.set_xalign(0.0);

    let history_list = gtk4::ListBox::new();
    history_list.set_selection_mode(gtk4::SelectionMode::Single);
    history_list.add_css_class("boxed-list");

    left_box.append(&pinned_header);
    left_box.append(&pinned_list);
    left_box.append(&history_header);
    left_box.append(&history_list);
    left_scroll.set_child(Some(&left_box));
    paned.set_start_child(Some(&left_scroll));

    // Right pane (Preview + Action bar)
    let right_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    right_box.set_margin_start(8);

    let preview_meta_label = gtk4::Label::new(Some("Pilih satu entri untuk pratonton"));
    preview_meta_label.set_xalign(0.0);
    preview_meta_label.set_wrap(true);
    right_box.append(&preview_meta_label);

    let preview_stack = gtk4::Stack::new();
    preview_stack.set_vexpand(true);

    // 1) Empty placeholder page
    let empty_label = gtk4::Label::new(Some(
        "Tiada entri dipilih. Salin sesuatu dalam X11 atau pilih daripada senarai di kiri.",
    ));
    empty_label.set_wrap(true);
    preview_stack.add_named(&empty_label, Some("empty"));

    // 2) Plain text / code / paths page
    let text_scroll = gtk4::ScrolledWindow::builder().vexpand(true).build();
    let text_view = gtk4::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    text_scroll.set_child(Some(&text_view));
    preview_stack.add_named(&text_scroll, Some("text"));

    // 3) Safe HTML preview page
    let html_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let html_top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let html_notice_label = gtk4::Label::new(Some("Pratonton HTML dipermudahkan (skrip dinyahaktifkan)"));
    html_notice_label.set_xalign(0.0);
    html_notice_label.set_hexpand(true);
    let html_raw_toggle = gtk4::CheckButton::with_label("Papar sumber HTML mentah");
    html_top.append(&html_notice_label);
    html_top.append(&html_raw_toggle);
    let html_scroll = gtk4::ScrolledWindow::builder().vexpand(true).build();
    let html_text_view = gtk4::TextView::builder()
        .editable(false)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    html_scroll.set_child(Some(&html_text_view));
    html_box.append(&html_top);
    html_box.append(&html_scroll);
    preview_stack.add_named(&html_box, Some("html"));

    // 4) Image preview page
    let img_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let image_info_label = gtk4::Label::new(None);
    image_info_label.set_xalign(0.0);
    let image_placeholder_label = gtk4::Label::new(None);
    image_placeholder_label.set_visible(false);
    image_placeholder_label.set_wrap(true);
    let image_picture = gtk4::Picture::new();
    image_picture.set_can_shrink(true);
    image_picture.set_vexpand(true);
    img_box.append(&image_info_label);
    img_box.append(&image_placeholder_label);
    img_box.append(&image_picture);
    preview_stack.add_named(&img_box, Some("image"));

    // 5) File URI list page
    let file_scroll = gtk4::ScrolledWindow::builder().vexpand(true).build();
    let file_list_box = gtk4::ListBox::new();
    file_list_box.set_selection_mode(gtk4::SelectionMode::None);
    file_list_box.add_css_class("boxed-list");
    file_scroll.set_child(Some(&file_list_box));
    preview_stack.add_named(&file_scroll, Some("files"));

    // 6) Custom MIME page
    let custom_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let custom_info_label = gtk4::Label::new(None);
    custom_info_label.set_xalign(0.0);
    let custom_scroll = gtk4::ScrolledWindow::builder().vexpand(true).build();
    let custom_text_view = gtk4::TextView::builder()
        .editable(false)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .build();
    custom_text_view.add_css_class("monospace-preview");
    custom_scroll.set_child(Some(&custom_text_view));
    custom_box.append(&custom_info_label);
    custom_box.append(&custom_scroll);
    preview_stack.add_named(&custom_box, Some("custom"));

    preview_stack.set_visible_child_name("empty");
    right_box.append(&preview_stack);

    // Action bar (F5 / F3)
    let action_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let btn_copy = gtk4::Button::with_label("Salin Semula");
    btn_copy.add_css_class("suggested-action");
    let btn_pin = gtk4::Button::with_label("Pin");
    let btn_edit = gtk4::Button::with_label("Sunting");
    let btn_delete = gtk4::Button::with_label("Padam");
    btn_delete.add_css_class("destructive-action");

    action_bar.append(&btn_copy);
    action_bar.append(&btn_pin);
    action_bar.append(&btn_edit);
    action_bar.append(&btn_delete);
    right_box.append(&action_bar);

    paned.set_end_child(Some(&right_box));
    root_box.append(&paned);
    window.set_child(Some(&root_box));

    let client = IpcClient::from_default_config();
    let state = Rc::new(RefCell::new(UiState {
        client: client.clone(),
        entries: Vec::new(),
        sources: Vec::new(),
        selected_id: None,
        selected_detail: None,
        connected: false,
        suppress_filter_signals: false,
        search_debounce_source: None,
    }));

    let widgets = Widgets {
        window: window.clone(),
        status_label,
        search_entry: search_entry.clone(),
        mime_dropdown: mime_dropdown.clone(),
        source_dropdown: source_dropdown.clone(),
        error_banner,
        error_label,
        pinned_list: pinned_list.clone(),
        history_list: history_list.clone(),
        pinned_header,
        history_header,
        preview_stack,
        preview_meta_label,
        text_view,
        html_notice_label,
        html_raw_toggle: html_raw_toggle.clone(),
        html_text_view,
        image_picture,
        image_placeholder_label,
        image_info_label,
        file_list_box,
        custom_info_label,
        custom_text_view,
        btn_copy: btn_copy.clone(),
        btn_pin: btn_pin.clone(),
        btn_edit: btn_edit.clone(),
        btn_delete: btn_delete.clone(),
        btn_clear: btn_clear.clone(),
        btn_settings: btn_settings.clone(),
    };

    update_action_sensitivity(&widgets, None);

    // Wire selection handlers for both lists
    {
        let st = state.clone();
        let w = widgets.clone();
        pinned_list.connect_row_selected(move |_, row| {
            if let Some(r) = row {
                w.history_list.unselect_all();
                let id_str = r.widget_name();
                if let Ok(id) = Uuid::parse_str(id_str.as_str()) {
                    load_preview(&st, &w, id);
                }
            }
        });
    }
    {
        let st = state.clone();
        let w = widgets.clone();
        history_list.connect_row_selected(move |_, row| {
            if let Some(r) = row {
                w.pinned_list.unselect_all();
                let id_str = r.widget_name();
                if let Ok(id) = Uuid::parse_str(id_str.as_str()) {
                    load_preview(&st, &w, id);
                }
            }
        });
    }

    // Wire search (debounced FTS5 live query) & dropdown filters
    {
        let st = state.clone();
        let w = widgets.clone();
        search_entry.connect_search_changed(move |_| {
            let mut s = st.borrow_mut();
            if let Some(src) = s.search_debounce_source.take() {
                src.remove();
            }
            let st_inner = st.clone();
            let w_inner = w.clone();
            let source_id = glib::timeout_add_local_once(Duration::from_millis(160), move || {
                st_inner.borrow_mut().search_debounce_source = None;
                refresh_history(&st_inner, &w_inner);
            });
            s.search_debounce_source = Some(source_id);
        });
    }
    {
        let st = state.clone();
        let w = widgets.clone();
        mime_dropdown.connect_selected_notify(move |_| {
            if !st.borrow().suppress_filter_signals {
                refresh_history(&st, &w);
            }
        });
    }
    {
        let st = state.clone();
        let w = widgets.clone();
        source_dropdown.connect_selected_notify(move |_| {
            if !st.borrow().suppress_filter_signals {
                refresh_history(&st, &w);
            }
        });
    }

    // Wire HTML raw/simplified toggle
    {
        let st = state.clone();
        let w = widgets.clone();
        html_raw_toggle.connect_toggled(move |_| {
            let detail_opt = st.borrow().selected_detail.clone();
            if let Some(detail) = detail_opt {
                render_preview(&w, &detail);
            }
        });
    }

    // Wire Copy button
    {
        let st = state.clone();
        let w = widgets.clone();
        btn_copy.connect_clicked(move |_| {
            trigger_copy_selected(&st, &w);
        });
    }

    // Wire Pin/Unpin button
    {
        let st = state.clone();
        let w = widgets.clone();
        btn_pin.connect_clicked(move |_| {
            trigger_toggle_pin(&st, &w);
        });
    }

    // Wire Edit pinned entry button
    {
        let st = state.clone();
        let w = widgets.clone();
        btn_edit.connect_clicked(move |_| {
            open_edit_dialog(&st, &w);
        });
    }

    // Wire Delete individual entry button
    {
        let st = state.clone();
        let w = widgets.clone();
        btn_delete.connect_clicked(move |_| {
            trigger_delete_selected(&st, &w);
        });
    }

    // Wire Clear unpinned confirmation dialog
    {
        let st = state.clone();
        let w = widgets.clone();
        btn_clear.connect_clicked(move |_| {
            confirm_and_clear_unpinned(&st, &w);
        });
    }

    // Wire Settings & Daemon Status dialog
    {
        let st = state.clone();
        let w = widgets.clone();
        btn_settings.connect_clicked(move |_| {
            open_settings_dialog(&st, &w);
        });
    }

    // Keyboard navigation shortcuts (NFR Kebolehgunaan)
    let key_ctrl = gtk4::EventControllerKey::new();
    {
        let st = state.clone();
        let w = widgets.clone();
        key_ctrl.connect_key_pressed(move |_, key, _, mods| {
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            if ctrl && (key == gdk::Key::f || key == gdk::Key::F) {
                w.search_entry.grab_focus();
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::Key::Return || key == gdk::Key::KP_Enter) {
                trigger_copy_selected(&st, &w);
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::Key::p || key == gdk::Key::P) {
                trigger_toggle_pin(&st, &w);
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Delete && !w.search_entry.has_focus() {
                trigger_delete_selected(&st, &w);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    window.add_controller(key_ctrl);

    // Background subscriber & automatic reconnect monitor (Flow 7.1 & 7.6)
    let needs_refresh = Arc::new(AtomicBool::new(true));
    let sub_connected = Arc::new(AtomicBool::new(false));
    {
        let sub_client = client;
        let flag = needs_refresh.clone();
        let conn_flag = sub_connected.clone();
        std::thread::Builder::new()
            .name("ipc-subscriber".to_string())
            .spawn(move || loop {
                let res = sub_client.subscribe_loop(|_| {
                    flag.store(true, Ordering::SeqCst);
                    true
                });
                conn_flag.store(res.is_ok(), Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(2));
                // Trigger reconnect check
                flag.store(true, Ordering::SeqCst);
            })
            .ok();
    }

    // Gentle UI poll on atomic flags (zero IPC traffic unless notified or disconnected)
    {
        let st = state.clone();
        let w = widgets.clone();
        let flag = needs_refresh;
        glib::timeout_add_local(Duration::from_millis(250), move || {
            let was_connected = st.borrow().connected;
            if flag.swap(false, Ordering::SeqCst) || !was_connected {
                refresh_sources(&st, &w);
                refresh_history(&st, &w);
            }
            glib::ControlFlow::Continue
        });
    }

    // Initial load
    refresh_sources(&state, &widgets);
    refresh_history(&state, &widgets);

    window.present();
}

fn load_css() {
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(APP_CSS);
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn set_connection_status(state: &Rc<RefCell<UiState>>, widgets: &Widgets, connected: bool) {
    state.borrow_mut().connected = connected;
    if connected {
        widgets.status_label.set_text("Berhubung");
        widgets.status_label.remove_css_class("status-disconnected");
        widgets.status_label.add_css_class("status-connected");
    } else {
        widgets.status_label.set_text("Tidak Berhubung");
        widgets.status_label.remove_css_class("status-connected");
        widgets.status_label.add_css_class("status-disconnected");
    }
}

fn show_banner(widgets: &Widgets, message: Option<&str>) {
    match message {
        Some(msg) => {
            widgets.error_label.set_text(msg);
            widgets.error_banner.set_visible(true);
        }
        None => {
            widgets.error_banner.set_visible(false);
        }
    }
}

fn selected_mime_filter(widgets: &Widgets) -> Option<String> {
    match widgets.mime_dropdown.selected() {
        1 => Some("text".to_string()),
        2 => Some("html".to_string()),
        3 => Some("image".to_string()),
        4 => Some("file".to_string()),
        5 => Some("custom".to_string()),
        _ => None,
    }
}

fn selected_source_filter(state: &Rc<RefCell<UiState>>, widgets: &Widgets) -> Option<String> {
    let idx = widgets.source_dropdown.selected();
    if idx == 0 || idx == gtk4::INVALID_LIST_POSITION {
        return None;
    }
    state
        .borrow()
        .sources
        .get((idx - 1) as usize)
        .map(|s| s.wm_class.clone())
}

fn refresh_sources(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let client = state.borrow().client.clone();
    let Ok(resp) = client.request(&IpcRequest::HistorySources) else {
        return;
    };
    if let Some(IpcPayload::HistorySources { sources, .. }) = resp.data {
        let current_wm = selected_source_filter(state, widgets);
        let mut labels = vec!["Semua Aplikasi".to_string()];
        for s in &sources {
            let label = s
                .display_name
                .as_deref()
                .filter(|d| !d.is_empty() && *d != s.wm_class)
                .map(|d| format!("{d} ({})", s.wm_class))
                .unwrap_or_else(|| s.wm_class.clone());
            labels.push(label);
        }
        let str_refs: Vec<&str> = labels.iter().map(String::as_str).collect();

        state.borrow_mut().suppress_filter_signals = true;
        state.borrow_mut().sources = sources.clone();
        widgets.source_dropdown.set_model(Some(&gtk4::StringList::new(&str_refs)));
        let restored_idx = current_wm
            .and_then(|wm| sources.iter().position(|s| s.wm_class == wm))
            .map(|i| (i + 1) as u32)
            .unwrap_or(0);
        widgets.source_dropdown.set_selected(restored_idx);
        state.borrow_mut().suppress_filter_signals = false;
    }
}

fn refresh_history(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let client = state.borrow().client.clone();
    let query_text = widgets.search_entry.text().to_string();
    let mime = selected_mime_filter(widgets);
    let source = selected_source_filter(state, widgets);

    let req = if query_text.trim().is_empty() {
        IpcRequest::HistoryList {
            query: None,
            mime,
            source,
            limit: Some(200),
        }
    } else {
        IpcRequest::HistorySearch {
            query: query_text,
            mime,
            source,
            limit: Some(200),
        }
    };

    match client.request(&req) {
        Ok(resp) => {
            set_connection_status(state, widgets, true);
            if resp.status != 200 {
                // Keep previous results on invalid FTS query (F2.2 business rule).
                show_banner(widgets, Some(&format_ipc_error(&resp)));
                return;
            }
            show_banner(widgets, None);
            if let Some(IpcPayload::HistoryList { entries }) = resp.data {
                state.borrow_mut().entries = entries.clone();
                rebuild_lists(state, widgets, &entries);
            }
        }
        Err(err) => {
            set_connection_status(state, widgets, false);
            show_banner(widgets, Some(&err));
        }
    }
}

fn clear_listbox(list: &gtk4::ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

fn rebuild_lists(
    state: &Rc<RefCell<UiState>>,
    widgets: &Widgets,
    entries: &[ClipboardEntrySummary],
) {
    clear_listbox(&widgets.pinned_list);
    clear_listbox(&widgets.history_list);

    let pinned: Vec<&ClipboardEntrySummary> = entries.iter().filter(|e| e.is_pinned).collect();
    let unpinned: Vec<&ClipboardEntrySummary> = entries.iter().filter(|e| !e.is_pinned).collect();

    widgets
        .pinned_header
        .set_visible(!pinned.is_empty());
    widgets
        .pinned_list
        .set_visible(!pinned.is_empty());
    widgets
        .history_header
        .set_text(&format!("SEJARAH TERKINI ({})", unpinned.len()));

    let pinned_ids: Vec<Uuid> = pinned.iter().map(|e| e.id).collect();

    for (idx, entry) in pinned.iter().enumerate() {
        let row = build_entry_row(state, widgets, entry, Some((idx, &pinned_ids)));
        widgets.pinned_list.append(&row);
    }

    for entry in unpinned {
        let row = build_entry_row(state, widgets, entry, None);
        widgets.history_list.append(&row);
    }

    if let Some(selected_id) = state.borrow().selected_id {
        if entries.iter().any(|e| e.id == selected_id) {
            load_preview(state, widgets, selected_id);
        } else {
            state.borrow_mut().selected_id = None;
            state.borrow_mut().selected_detail = None;
            widgets.preview_stack.set_visible_child_name("empty");
            widgets
                .preview_meta_label
                .set_text("Pilih satu entri untuk pratonton");
            update_action_sensitivity(widgets, None);
        }
    }
}

fn build_entry_row(
    state: &Rc<RefCell<UiState>>,
    widgets: &Widgets,
    entry: &ClipboardEntrySummary,
    pin_ctx: Option<(usize, &[Uuid])>,
) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::new();
    row.set_widget_name(&entry.id.to_string());

    let outer = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    outer.set_margin_top(6);
    outer.set_margin_bottom(6);
    outer.set_margin_start(8);
    outer.set_margin_end(8);

    let icon_name = match entry.content_kind {
        ContentKind::PlainText => "text-x-generic-symbolic",
        ContentKind::CodeOrPath => "utilities-terminal-symbolic",
        ContentKind::Html => "text-html-symbolic",
        ContentKind::FileUri => "folder-documents-symbolic",
        ContentKind::ImagePng | ContentKind::ImageJpeg => "image-x-generic-symbolic",
        ContentKind::CustomMime => "application-x-executable-symbolic",
    };
    let icon = gtk4::Image::from_icon_name(icon_name);
    outer.append(&icon);

    let body = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
    body.set_hexpand(true);

    let title = gtk4::Label::new(None);
    title.set_xalign(0.0);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.set_max_width_chars(44);
    if let Some(ref snip) = entry.highlighted_snippet {
        title.set_markup(&render_highlighted_markup(snip));
    } else {
        title.set_text(&entry.preview_text);
    }
    body.append(&title);

    let meta_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let ts_text = entry
        .last_used_at
        .with_timezone(&chrono::Local)
        .format("%d/%m %H:%M:%S")
        .to_string();
    let app_text = entry
        .source_display_name
        .as_deref()
        .or(entry.source_wm_class.as_deref())
        .unwrap_or("X11");
    let meta_label = gtk4::Label::new(Some(&format!(
        "{} · {} · {}",
        entry.primary_mime, app_text, ts_text
    )));
    meta_label.set_xalign(0.0);
    meta_label.set_opacity(0.70);
    meta_row.append(&meta_label);

    let count_badge = gtk4::Label::new(Some(&format!("{}×", entry.use_count)));
    count_badge.add_css_class("badge-count");
    meta_row.append(&count_badge);

    if entry.is_pinned {
        let pin_badge = gtk4::Label::new(Some("DIPIN"));
        pin_badge.add_css_class("badge-pin");
        meta_row.append(&pin_badge);
    }
    body.append(&meta_row);
    outer.append(&body);

    // Manual up/down + drag-and-drop reordering for pinned entries (F3.2)
    if let Some((idx, all_pinned)) = pin_ctx {
        let reorder_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        let up_btn = gtk4::Button::from_icon_name("go-up-symbolic");
        up_btn.set_sensitive(idx > 0);
        up_btn.set_tooltip_text(Some("Naikkan susunan pin"));
        let down_btn = gtk4::Button::from_icon_name("go-down-symbolic");
        down_btn.set_sensitive(idx + 1 < all_pinned.len());
        down_btn.set_tooltip_text(Some("Turunkan susunan pin"));

        {
            let st = state.clone();
            let w = widgets.clone();
            let mut swapped = all_pinned.to_vec();
            if idx > 0 {
                swapped.swap(idx, idx - 1);
            }
            up_btn.connect_clicked(move |_| {
                submit_pin_reorder(&st, &w, &swapped);
            });
        }
        {
            let st = state.clone();
            let w = widgets.clone();
            let mut swapped = all_pinned.to_vec();
            if idx + 1 < all_pinned.len() {
                swapped.swap(idx, idx + 1);
            }
            down_btn.connect_clicked(move |_| {
                submit_pin_reorder(&st, &w, &swapped);
            });
        }

        reorder_box.append(&up_btn);
        reorder_box.append(&down_btn);
        outer.append(&reorder_box);

        // Drag-and-drop support
        let drag_src = gtk4::DragSource::new();
        drag_src.set_actions(gdk::DragAction::MOVE);
        let drag_id = entry.id.to_string();
        drag_src.connect_prepare(move |_, _, _| {
            Some(gdk::ContentProvider::for_value(&drag_id.to_value()))
        });
        row.add_controller(drag_src);

        let drop_target = gtk4::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
        let st_drop = state.clone();
        let w_drop = widgets.clone();
        let target_id = entry.id;
        let current_order = all_pinned.to_vec();
        drop_target.connect_drop(move |_, val, _, _| {
            if let Ok(src_str) = val.get::<String>() {
                if let Ok(src_id) = Uuid::parse_str(&src_str) {
                    if src_id != target_id {
                        if let (Some(from_pos), Some(to_pos)) = (
                            current_order.iter().position(|&id| id == src_id),
                            current_order.iter().position(|&id| id == target_id),
                        ) {
                            let mut next = current_order.clone();
                            let moved = next.remove(from_pos);
                            next.insert(to_pos, moved);
                            submit_pin_reorder(&st_drop, &w_drop, &next);
                            return true;
                        }
                    }
                }
            }
            false
        });
        row.add_controller(drop_target);
    }

    row.set_child(Some(&outer));
    row
}

fn render_highlighted_markup(snippet: &str) -> String {
    let escaped = glib::markup_escape_text(snippet);
    escaped
        .replace("[[", "<span background=\"#ffe082\" foreground=\"#000000\"><b>")
        .replace("]]", "</b></span>")
}

fn submit_pin_reorder(
    state: &Rc<RefCell<UiState>>,
    widgets: &Widgets,
    ordered_ids: &[Uuid],
) {
    let client = state.borrow().client.clone();
    match client.request(&IpcRequest::PinReorder {
        ordered_entry_ids: ordered_ids.to_vec(),
    }) {
        Ok(resp) if resp.status == 200 => {
            show_banner(widgets, None);
            refresh_history(state, widgets);
        }
        Ok(resp) => show_banner(widgets, Some(&format_ipc_error(&resp))),
        Err(err) => show_banner(widgets, Some(&err)),
    }
}

fn load_preview(state: &Rc<RefCell<UiState>>, widgets: &Widgets, entry_id: Uuid) {
    let client = state.borrow().client.clone();
    match client.request(&IpcRequest::HistoryPreview { entry_id }) {
        Ok(resp) if resp.status == 200 => {
            if let Some(IpcPayload::HistoryPreview { entry }) = resp.data {
                state.borrow_mut().selected_id = Some(entry_id);
                state.borrow_mut().selected_detail = Some(entry.clone());
                render_preview(widgets, &entry);
                update_action_sensitivity(widgets, Some(&entry.summary));
            }
        }
        Ok(resp) => show_banner(widgets, Some(&format_ipc_error(&resp))),
        Err(err) => show_banner(widgets, Some(&err)),
    }
}

fn render_preview(widgets: &Widgets, detail: &ClipboardEntryDetail) {
    let summary = &detail.summary;
    let edited_str = summary
        .edited_at
        .map(|dt| {
            format!(
                " · Disunting: {}",
                dt.with_timezone(&chrono::Local).format("%d/%m %H:%M")
            )
        })
        .unwrap_or_default();
    widgets.preview_meta_label.set_text(&format!(
        "MIME: {} · {} bait · Digunakan {}× · Sasaran: [{}]{}",
        summary.primary_mime,
        summary.byte_size,
        summary.use_count,
        detail.mime_targets.join(", "),
        edited_str
    ));

    match &detail.preview {
        PreviewPayload::Text { text, is_monospace } => {
            if *is_monospace {
                widgets.text_view.add_css_class("monospace-preview");
            } else {
                widgets.text_view.remove_css_class("monospace-preview");
            }
            widgets.text_view.buffer().set_text(text);
            widgets.preview_stack.set_visible_child_name("text");
        }
        PreviewPayload::Html {
            simplified_text,
            raw_html,
            has_scripts_stripped,
        } => {
            let notice = if *has_scripts_stripped {
                "Pratonton HTML dipermudahkan (skrip berbahaya disekat)"
            } else {
                "Pratonton HTML dipermudahkan (salin semula mengekalkan HTML asal)"
            };
            widgets.html_notice_label.set_text(notice);
            if widgets.html_raw_toggle.is_active() {
                widgets.html_text_view.add_css_class("monospace-preview");
                widgets.html_text_view.buffer().set_text(raw_html);
            } else {
                widgets.html_text_view.remove_css_class("monospace-preview");
                widgets.html_text_view.buffer().set_text(simplified_text);
            }
            widgets.preview_stack.set_visible_child_name("html");
        }
        PreviewPayload::Image {
            mime_type,
            image_base64,
            byte_size,
            decode_placeholder,
        } => {
            widgets
                .image_info_label
                .set_text(&format!("Imej {mime_type} ({byte_size} bait)"));
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(image_base64)
                .ok()
                .filter(|_| !*decode_placeholder)
                .and_then(|bytes| {
                    let gbytes = glib::Bytes::from_owned(bytes);
                    gdk::Texture::from_bytes(&gbytes).ok()
                });

            if let Some(tex) = decoded {
                widgets.image_placeholder_label.set_visible(false);
                widgets.image_picture.set_paintable(Some(&tex));
                widgets.image_picture.set_visible(true);
            } else {
                widgets.image_picture.set_paintable(gdk::Paintable::NONE);
                widgets.image_picture.set_visible(false);
                widgets.image_placeholder_label.set_text(
                    "Pratonton imej tidak dapat dinyahkod, tetapi muatan asal masih boleh disalin semula.",
                );
                widgets.image_placeholder_label.set_visible(true);
            }
            widgets.preview_stack.set_visible_child_name("image");
        }
        PreviewPayload::FileUris { items, raw_text } => {
            clear_listbox(&widgets.file_list_box);
            if items.is_empty() {
                let row = gtk4::ListBoxRow::new();
                row.set_child(Some(&gtk4::Label::new(Some(raw_text))));
                widgets.file_list_box.append(&row);
            } else {
                for item in items {
                    let row = gtk4::ListBoxRow::new();
                    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
                    vbox.set_margin_top(6);
                    vbox.set_margin_bottom(6);
                    vbox.set_margin_start(8);
                    vbox.set_margin_end(8);
                    let size_txt = item
                        .byte_size
                        .map(|b| format!("{b} bait"))
                        .unwrap_or_else(|| {
                            if item.exists {
                                "Direktori / pautan".to_string()
                            } else {
                                "Saiz tidak tersedia".to_string()
                            }
                        });
                    let title = gtk4::Label::new(Some(&format!(
                        "{} ({size_txt})",
                        item.file_name
                    )));
                    title.set_xalign(0.0);
                    let uri_lbl = gtk4::Label::new(Some(&item.uri));
                    uri_lbl.set_xalign(0.0);
                    uri_lbl.set_opacity(0.75);
                    uri_lbl.add_css_class("monospace-preview");
                    vbox.append(&title);
                    vbox.append(&uri_lbl);
                    row.set_child(Some(&vbox));
                    widgets.file_list_box.append(&row);
                }
            }
            widgets.preview_stack.set_visible_child_name("files");
        }
        PreviewPayload::Custom {
            mime_type,
            byte_size,
            utf8_preview,
            hex_preview,
        } => {
            widgets
                .custom_info_label
                .set_text(&format!("MIME Tersuai: {mime_type} ({byte_size} bait)"));
            let body = if let Some(utf8) = utf8_preview {
                format!("{utf8}\n\n--- Heksadesimal ---\n{hex_preview}")
            } else {
                format!("Data binari ({byte_size} bait)\n\n--- Heksadesimal ---\n{hex_preview}")
            };
            widgets.custom_text_view.buffer().set_text(&body);
            widgets.preview_stack.set_visible_child_name("custom");
        }
    }
}

fn update_action_sensitivity(widgets: &Widgets, summary: Option<&ClipboardEntrySummary>) {
    match summary {
        None => {
            widgets.btn_copy.set_sensitive(false);
            widgets.btn_pin.set_sensitive(false);
            widgets.btn_edit.set_sensitive(false);
            widgets.btn_delete.set_sensitive(false);
        }
        Some(s) => {
            widgets.btn_copy.set_sensitive(true);
            widgets.btn_pin.set_sensitive(true);
            widgets
                .btn_pin
                .set_label(if s.is_pinned { "Nyah-pin" } else { "Pin" });
            widgets.btn_edit.set_sensitive(s.is_pinned);
            widgets.btn_delete.set_sensitive(true);
        }
    }
}

fn trigger_copy_selected(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let Some(entry_id) = state.borrow().selected_id else {
        return;
    };
    let client = state.borrow().client.clone();
    match client.request(&IpcRequest::ClipboardCopy { entry_id }) {
        Ok(resp) if resp.status == 200 => {
            show_banner(widgets, None);
            refresh_history(state, widgets);
        }
        Ok(resp) => show_banner(widgets, Some(&format_ipc_error(&resp))),
        Err(err) => show_banner(widgets, Some(&err)),
    }
}

fn trigger_toggle_pin(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let Some(detail) = state.borrow().selected_detail.clone() else {
        return;
    };
    let next_pinned = !detail.summary.is_pinned;
    let client = state.borrow().client.clone();
    match client.request(&IpcRequest::PinSet {
        entry_id: detail.summary.id,
        pinned: next_pinned,
    }) {
        Ok(resp) if resp.status == 200 => {
            show_banner(widgets, None);
            refresh_history(state, widgets);
        }
        Ok(resp) => show_banner(widgets, Some(&format_ipc_error(&resp))),
        Err(err) => show_banner(widgets, Some(&err)),
    }
}

fn trigger_delete_selected(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let Some(detail) = state.borrow().selected_detail.clone() else {
        return;
    };
    if detail.summary.is_pinned {
        // Explicit confirmation / conflict message (F3.4 / F5.2)
        show_banner(
            widgets,
            Some("[ENTRY_PINNED] Entri dipin tidak boleh dipadam terus. Sila nyah-pin terlebih dahulu."),
        );
        return;
    }

    let entry_id = detail.summary.id;
    let dialog = gtk4::AlertDialog::builder()
        .message("Padam entri ini?")
        .detail("Entri akan dipadam secara kekal daripada sejarah dan indeks carian.")
        .buttons(["Batal", "Padam"])
        .cancel_button(0)
        .default_button(0)
        .build();

    let st = state.clone();
    let w = widgets.clone();
    dialog.choose(Some(&widgets.window), gio::Cancellable::NONE, move |res| {
        if res == Ok(1) {
            let client = st.borrow().client.clone();
            match client.request(&IpcRequest::HistoryDelete { entry_id }) {
                Ok(resp) if resp.status == 200 => {
                    show_banner(&w, None);
                    st.borrow_mut().selected_id = None;
                    st.borrow_mut().selected_detail = None;
                    refresh_history(&st, &w);
                }
                Ok(resp) => show_banner(&w, Some(&format_ipc_error(&resp))),
                Err(err) => show_banner(&w, Some(&err)),
            }
        }
    });
}

fn confirm_and_clear_unpinned(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let unpinned_count = state
        .borrow()
        .entries
        .iter()
        .filter(|e| !e.is_pinned)
        .count();

    let dialog = gtk4::AlertDialog::builder()
        .message("Kosongkan semua sejarah tidak dipin?")
        .detail(format!(
            "Sebanyak {unpinned_count} entri tidak dipin akan dipadam. Semua entri dipin akan dikekalkan."
        ))
        .buttons(["Batal", "Kosongkan"])
        .cancel_button(0)
        .default_button(0)
        .build();

    let st = state.clone();
    let w = widgets.clone();
    dialog.choose(Some(&widgets.window), gio::Cancellable::NONE, move |res| {
        if res == Ok(1) {
            let client = st.borrow().client.clone();
            match client.request(&IpcRequest::HistoryClearUnpinned { confirm: true }) {
                Ok(resp) if resp.status == 200 => {
                    show_banner(&w, None);
                    refresh_history(&st, &w);
                }
                Ok(resp) => show_banner(&w, Some(&format_ipc_error(&resp))),
                Err(err) => show_banner(&w, Some(&err)),
            }
        }
    });
}

fn open_edit_dialog(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let Some(detail) = state.borrow().selected_detail.clone() else {
        return;
    };
    if !detail.summary.is_pinned {
        show_banner(widgets, Some("Hanya entri dipin boleh disunting."));
        return;
    }

    let dlg = gtk4::Window::builder()
        .title("Sunting Entri Dipin")
        .transient_for(&widgets.window)
        .modal(true)
        .default_width(600)
        .default_height(460)
        .build();

    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);

    let initial_text = match &detail.preview {
        PreviewPayload::Text { text, .. } => text.clone(),
        PreviewPayload::Html { simplified_text, .. } => simplified_text.clone(),
        PreviewPayload::FileUris { raw_text, .. } => raw_text.clone(),
        _ => detail.summary.preview_text.clone(),
    };

    let editor_lbl = gtk4::Label::new(Some("Kandungan Teks Baharu:"));
    editor_lbl.set_xalign(0.0);
    let scroll = gtk4::ScrolledWindow::builder().vexpand(true).build();
    let editor_view = gtk4::TextView::builder()
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(6)
        .bottom_margin(6)
        .left_margin(6)
        .right_margin(6)
        .build();
    editor_view.buffer().set_text(&initial_text);
    scroll.set_child(Some(&editor_view));

    let rev_label = gtk4::Label::new(Some(&format!(
        "Sejarah Semakan ({} versi):",
        detail.revisions.len()
    )));
    rev_label.set_xalign(0.0);
    let rev_list = gtk4::ListBox::new();
    rev_list.set_selection_mode(gtk4::SelectionMode::None);
    for rev in &detail.revisions {
        let r_lbl = gtk4::Label::new(Some(&format_revision(rev)));
        r_lbl.set_xalign(0.0);
        r_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        rev_list.append(&r_lbl);
    }

    let err_lbl = gtk4::Label::new(None);
    err_lbl.set_xalign(0.0);
    err_lbl.set_visible(false);

    let btn_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    btn_box.set_halign(gtk4::Align::End);
    let cancel_btn = gtk4::Button::with_label("Batal");
    let save_btn = gtk4::Button::with_label("Simpan Versi Baharu");
    save_btn.add_css_class("suggested-action");
    btn_box.append(&cancel_btn);
    btn_box.append(&save_btn);

    vbox.append(&editor_lbl);
    vbox.append(&scroll);
    vbox.append(&rev_label);
    vbox.append(&rev_list);
    vbox.append(&err_lbl);
    vbox.append(&btn_box);
    dlg.set_child(Some(&vbox));

    {
        let dlg_c = dlg.clone();
        cancel_btn.connect_clicked(move |_| dlg_c.close());
    }
    {
        let st = state.clone();
        let w = widgets.clone();
        let dlg_s = dlg.clone();
        let entry_id = detail.summary.id;
        save_btn.connect_clicked(move |_| {
            let buf = editor_view.buffer();
            let text = buf
                .text(&buf.start_iter(), &buf.end_iter(), false)
                .to_string();
            let client = st.borrow().client.clone();
            match client.request(&IpcRequest::EntryUpdate {
                entry_id,
                text: Some(text),
                display_metadata: None,
            }) {
                Ok(resp) if resp.status == 200 => {
                    dlg_s.close();
                    refresh_history(&st, &w);
                }
                Ok(resp) => {
                    err_lbl.set_text(&format_ipc_error(&resp));
                    err_lbl.set_visible(true);
                }
                Err(e) => {
                    err_lbl.set_text(&e);
                    err_lbl.set_visible(true);
                }
            }
        });
    }

    dlg.present();
}

fn format_revision(rev: &EntryRevision) -> String {
    let ts = rev
        .edited_at
        .with_timezone(&chrono::Local)
        .format("%d/%m %H:%M:%S");
    let snippet: String = rev.content_text.chars().take(60).collect();
    format!("v{} ({ts}): {snippet}", rev.revision_no)
}

fn open_settings_dialog(state: &Rc<RefCell<UiState>>, widgets: &Widgets) {
    let dlg = gtk4::Window::builder()
        .title("Tetapan & Status Daemon")
        .transient_for(&widgets.window)
        .modal(true)
        .default_width(580)
        .default_height(520)
        .build();

    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);

    let status_info = gtk4::Label::new(Some("Memuatkan status daemon..."));
    status_info.set_xalign(0.0);
    status_info.set_wrap(true);
    vbox.append(&status_info);

    // Service control buttons (F7.4)
    let svc_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let btn_start = gtk4::Button::with_label("Mula");
    let btn_stop = gtk4::Button::with_label("Henti");
    let btn_restart = gtk4::Button::with_label("Mula Semula");
    svc_box.append(&btn_start);
    svc_box.append(&btn_stop);
    svc_box.append(&btn_restart);
    vbox.append(&svc_box);

    // Configuration fields (F7.3)
    let grid = gtk4::Grid::builder()
        .row_spacing(8)
        .column_spacing(10)
        .build();
    let db_entry = gtk4::Entry::new();
    db_entry.set_hexpand(true);
    let ret_entry = gtk4::Entry::new();
    let interval_entry = gtk4::Entry::new();
    let log_dropdown = gtk4::DropDown::from_strings(&["DEBUG", "INFO", "WARN", "ERROR"]);

    grid.attach(&gtk4::Label::new(Some("Laluan SQLite:")), 0, 0, 1, 1);
    grid.attach(&db_entry, 1, 0, 1, 1);
    grid.attach(&gtk4::Label::new(Some("Had Entri Tidak Dipin:")), 0, 1, 1, 1);
    grid.attach(&ret_entry, 1, 1, 1, 1);
    grid.attach(&gtk4::Label::new(Some("Selang Pembersihan (saat):")), 0, 2, 1, 1);
    grid.attach(&interval_entry, 1, 2, 1, 1);
    grid.attach(&gtk4::Label::new(Some("Tahap Log:")), 0, 3, 1, 1);
    grid.attach(&log_dropdown, 1, 3, 1, 1);
    vbox.append(&grid);

    let feedback_lbl = gtk4::Label::new(None);
    feedback_lbl.set_xalign(0.0);
    feedback_lbl.set_wrap(true);
    vbox.append(&feedback_lbl);

    let events_scroll = gtk4::ScrolledWindow::builder().vexpand(true).build();
    let events_view = gtk4::TextView::builder().editable(false).build();
    events_view.add_css_class("monospace-preview");
    events_scroll.set_child(Some(&events_view));
    vbox.append(&gtk4::Label::new(Some("Log Operasi Terkini (tanpa muatan clipboard):")));
    vbox.append(&events_scroll);

    let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    footer.set_halign(gtk4::Align::End);
    let btn_close = gtk4::Button::with_label("Tutup");
    let btn_save = gtk4::Button::with_label("Simpan & Muat Semula");
    btn_save.add_css_class("suggested-action");
    footer.append(&btn_close);
    footer.append(&btn_save);
    vbox.append(&footer);

    dlg.set_child(Some(&vbox));

    // Populate status, settings, and recent daemon events
    let client = state.borrow().client.clone();
    if let Ok(resp) = client.request(&IpcRequest::DaemonStatus) {
        if let Some(IpcPayload::DaemonStatus { status }) = resp.data {
            status_info.set_text(&format_daemon_status(&status));
        }
    }
    if let Ok(resp) = client.request(&IpcRequest::SettingsGet) {
        if let Some(IpcPayload::Settings {
            db_path,
            retention_max_unpinned,
            cleanup_interval,
            log_level,
        }) = resp.data
        {
            db_entry.set_text(&db_path.to_string_lossy());
            ret_entry.set_text(&retention_max_unpinned.to_string());
            interval_entry.set_text(&cleanup_interval.to_string());
            let idx = match log_level.as_str() {
                "DEBUG" => 0,
                "INFO" => 1,
                "WARN" => 2,
                "ERROR" => 3,
                _ => 1,
            };
            log_dropdown.set_selected(idx);
        }
    }
    if let Ok(resp) = client.request(&IpcRequest::DaemonEvents { limit: Some(15) }) {
        if let Some(IpcPayload::DaemonEvents { events }) = resp.data {
            let lines = events
                .iter()
                .map(|ev| {
                    format!(
                        "{} [{}] {} - {}",
                        ev.created_at
                            .with_timezone(&chrono::Local)
                            .format("%d/%m %H:%M:%S"),
                        ev.level,
                        ev.event_code,
                        ev.message
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            events_view.buffer().set_text(&lines);
        }
    }

    for (btn, action) in [
        (&btn_start, ServiceAction::Start),
        (&btn_stop, ServiceAction::Stop),
        (&btn_restart, ServiceAction::Restart),
    ] {
        let c = client.clone();
        let fb = feedback_lbl.clone();
        btn.connect_clicked(move |_| match c.request(&IpcRequest::DaemonControl { action }) {
            Ok(resp) if resp.status == 200 => fb.set_text("Tindakan perkhidmatan systemd berjaya."),
            Ok(resp) => fb.set_text(&format_ipc_error(&resp)),
            Err(e) => fb.set_text(&e),
        });
    }

    {
        let c = client.clone();
        let fb = feedback_lbl.clone();
        btn_save.connect_clicked(move |_| {
            let retention = match ret_entry.text().trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    fb.set_text("[INVALID_CONFIG] Had entri tidak dipin mesti integer positif.");
                    return;
                }
            };
            let interval = match interval_entry.text().trim().parse::<u64>() {
                Ok(n) => n,
                Err(_) => {
                    fb.set_text("[INVALID_CONFIG] Selang pembersihan mesti integer positif.");
                    return;
                }
            };
            let level = match log_dropdown.selected() {
                0 => "DEBUG",
                1 => "INFO",
                2 => "WARN",
                _ => "ERROR",
            }
            .to_string();

            match c.request(&IpcRequest::SettingsUpdate {
                db_path: Some(PathBuf::from(db_entry.text().trim())),
                retention_max_unpinned: Some(retention),
                cleanup_interval: Some(interval),
                log_level: Some(level),
            }) {
                Ok(resp) if resp.status == 200 => {
                    match c.request(&IpcRequest::SettingsReload) {
                        Ok(r2) if r2.status == 200 => {
                            fb.set_text("Tetapan disimpan, disahkan dan dimuat semula.");
                        }
                        Ok(r2) => fb.set_text(&format_ipc_error(&r2)),
                        Err(e) => fb.set_text(&e),
                    }
                }
                Ok(resp) => fb.set_text(&format_ipc_error(&resp)),
                Err(e) => fb.set_text(&e),
            }
        });
    }

    {
        let d = dlg.clone();
        btn_close.connect_clicked(move |_| d.close());
    }

    dlg.present();
}

fn format_daemon_status(st: &DaemonStatus) -> String {
    let err_line = st
        .last_error
        .as_ref()
        .map(|e| format!("{} ({})", e.event_code, e.message))
        .unwrap_or_else(|| "Tiada".to_string());
    format!(
        "Status: {} | Versi Daemon: {} | X11: {}\nJumlah Entri: {} (Dipin: {}, Tidak Dipin: {}) | Saiz SQLite: {} bait\nRalat Terakhir: {}",
        st.status,
        st.version,
        if st.x11_connected { "Aktif" } else { "Terputus" },
        st.entry_count,
        st.pinned_count,
        st.unpinned_count,
        st.db_size_bytes,
        err_line
    )
}
