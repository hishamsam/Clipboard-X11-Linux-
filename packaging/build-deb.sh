#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="${ROOT_DIR}/dist"
PKG_ROOT="${DIST_DIR}/deb-staging"

rm -rf "${PKG_ROOT}"
mkdir -p "${PKG_ROOT}/DEBIAN" \
         "${PKG_ROOT}/usr/bin" \
         "${PKG_ROOT}/lib/systemd/system" \
         "${PKG_ROOT}/etc/sejarah-clipboard-x11" \
         "${PKG_ROOT}/usr/share/applications"

cargo build --release -p clipboard-daemon -p clipboard-ui --manifest-path "${ROOT_DIR}/Cargo.toml"

install -m 0755 "${ROOT_DIR}/target/release/clipboard-daemon" "${PKG_ROOT}/usr/bin/clipboard-daemon"
install -m 0755 "${ROOT_DIR}/target/release/clipboard-ui" "${PKG_ROOT}/usr/bin/clipboard-ui"
install -m 0644 "${ROOT_DIR}/packaging/systemd/sejarah-clipboard-x11.service" "${PKG_ROOT}/lib/systemd/system/sejarah-clipboard-x11.service"
install -m 0644 "${ROOT_DIR}/packaging/config/config.toml" "${PKG_ROOT}/etc/sejarah-clipboard-x11/config.toml"
install -m 0644 "${ROOT_DIR}/packaging/desktop/my.sejarah.ClipboardX11.desktop" "${PKG_ROOT}/usr/share/applications/my.sejarah.ClipboardX11.desktop"

install -m 0644 "${ROOT_DIR}/packaging/debian/control" "${PKG_ROOT}/DEBIAN/control"
install -m 0644 "${ROOT_DIR}/packaging/debian/conffiles" "${PKG_ROOT}/DEBIAN/conffiles"
install -m 0755 "${ROOT_DIR}/packaging/debian/postinst" "${PKG_ROOT}/DEBIAN/postinst"

dpkg-deb --build --root-owner-group "${PKG_ROOT}" "${DIST_DIR}/sejarah-clipboard-x11_0.1.0_amd64.deb"
echo "Pakej .deb dijana: ${DIST_DIR}/sejarah-clipboard-x11_0.1.0_amd64.deb"
