Name:           sejarah-clipboard-x11
Version:        0.1.0
Release:        1%{?dist}
Summary:        Sejarah Clipboard X11 untuk Linux (Daemon + Antara Muka GTK4)
License:        MIT
URL:            https://example.local/sejarah-clipboard-x11

BuildRequires:  cargo, rustc, pkgconfig(gtk4)
Requires:       gtk4, systemd

%description
Aplikasi sejarah clipboard setempat untuk sesi Linux X11 yang merangkumi
daemon sistem Rust/Tokio (XFixes + SQLite WAL + FTS5) dan antara muka GTK4.

%prep
# Sumber dibina daripada ruang kerja setempat melalui build-rpm.sh

%build
cargo build --release --manifest-path "%{_sourcedir}/Cargo.toml" -p clipboard-daemon -p clipboard-ui

%install
rm -rf %{buildroot}
install -Dm755 "%{_sourcedir}/target/release/clipboard-daemon" "%{buildroot}%{_bindir}/clipboard-daemon"
install -Dm755 "%{_sourcedir}/target/release/clipboard-ui" "%{buildroot}%{_bindir}/clipboard-ui"
install -Dm644 "%{_sourcedir}/packaging/systemd/sejarah-clipboard-x11.service" "%{buildroot}%{_unitdir}/sejarah-clipboard-x11.service"
install -Dm644 "%{_sourcedir}/packaging/config/config.toml" "%{buildroot}%{_sysconfdir}/sejarah-clipboard-x11/config.toml"
install -Dm644 "%{_sourcedir}/packaging/desktop/my.sejarah.ClipboardX11.desktop" "%{buildroot}%{_datadir}/applications/my.sejarah.ClipboardX11.desktop"
install -d -m755 "%{buildroot}%{_sharedstatedir}/sejarah-clipboard-x11"

%post
%systemd_post sejarah-clipboard-x11.service

%preun
%systemd_preun sejarah-clipboard-x11.service

%postun
%systemd_postun_with_restart sejarah-clipboard-x11.service

%files
%{_bindir}/clipboard-daemon
%{_bindir}/clipboard-ui
%{_unitdir}/sejarah-clipboard-x11.service
%config(noreplace) %{_sysconfdir}/sejarah-clipboard-x11/config.toml
%{_datadir}/applications/my.sejarah.ClipboardX11.desktop
%dir %{_sharedstatedir}/sejarah-clipboard-x11
