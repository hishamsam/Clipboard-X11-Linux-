mod ipc_client;
mod ui;

use gtk4::prelude::*;

fn main() -> gtk4::glib::ExitCode {
    tracing_subscriber::fmt::init();

    let app = gtk4::Application::builder()
        .application_id("my.sejarah.ClipboardX11")
        .build();

    app.connect_activate(ui::build_ui);
    app.run()
}
