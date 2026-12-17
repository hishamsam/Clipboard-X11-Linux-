# Sejarah Clipboard X11 (Linux)

Implementasi berdasarkan spesifikasi `krafprd-prd.md`:

- **`crates/clipboard-core`**: Model data SQLite WAL + FTS5, penggabungan pendua berturutan, retensi 50 entri tidak dipin, pengurusan pin/susunan/semakan suntingan, pengendalian MIME (teks/kod, HTML selamat, PNG/JPEG, URI fail, MIME tersuai), pengesahan konfigurasi, dan protokol IPC JSON.
- **`crates/clipboard-daemon`**: Daemon sistem Rust/Tokio dengan pemantauan X11 XFixes (`CLIPBOARD` & `PRIMARY`), pemulihan sasaran MIME ke `CLIPBOARD`, pelayan soket Unix domain dengan pengesahan `SO_PEERCRED` UID, penyelenggaraan berkala, dan kawalan `systemd`.
- **`crates/clipboard-ui`**: Antara muka desktop GTK4 (`gtk4-rs`) dengan senarai sejarah, carian langsung FTS5 + penyerlahan padanan, penapis jenis/aplikasi, pratonton mengikut format, susunan pin seret-lepas/naik-turun, penyunting semakan entri dipin, dan dialog tetapan/status daemon.
- **`packaging/`**: Unit `systemd`, fail konfigurasi lalai, fail `.desktop`, skrip pembinaan `.deb` / `.rpm`, dan manifes Flatpak (`my.sejarah.ClipboardX11.yml`).

## Keperluan Pembangunan

- Rust toolchain (`rustc`, `cargo`) + `gcc`
- Untuk `clipboard-ui` (`gtk4-rs`): pakej pembangunan GTK4 (`libgtk-4-dev` pada Debian/Ubuntu atau `gtk4-devel` pada Fedora)

## Ujian & Pembinaan

```bash
# Jalankan ujian teras dan daemon (SQLite WAL/FTS5, retensi, pin, IPC, pengesahan UID)
cargo test -p clipboard-core -p clipboard-daemon

# Bina binari penuh termasuk antara muka GTK4 (memerlukan libgtk-4-dev)
cargo build --release --workspace
```

## Pembungkusan

- **Debian/Ubuntu (`.deb`)**: `./packaging/build-deb.sh`
- **Fedora/RHEL (`.rpm`)**: `./packaging/build-rpm.sh`
- **Flatpak**: `flatpak-builder build-dir packaging/flatpak/my.sejarah.ClipboardX11.yml`
