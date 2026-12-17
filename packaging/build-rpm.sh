#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RPM_TOP="${ROOT_DIR}/dist/rpmbuild"

mkdir -p "${RPM_TOP}"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
rpmbuild -bb \
    --define "_topdir ${RPM_TOP}" \
    --define "_sourcedir ${ROOT_DIR}" \
    "${ROOT_DIR}/packaging/rpm/sejarah-clipboard-x11.spec"

echo "Pakej .rpm dijana di bawah ${RPM_TOP}/RPMS/"
