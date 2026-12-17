#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="${ROOT_DIR}/dist"
RPM_TOP="$(mktemp -d "${TMPDIR:-/tmp}/sejarah-rpmbuild.XXXXXX")"
trap 'rm -rf "${RPM_TOP}"' EXIT

mkdir -p "${RPM_TOP}"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
rpmbuild -bb \
    --define "_topdir ${RPM_TOP}" \
    --define "_sourcedir ${ROOT_DIR}" \
    "${ROOT_DIR}/packaging/rpm/sejarah-clipboard-x11.spec"

mkdir -p "${DIST_DIR}"
find "${RPM_TOP}/RPMS" -name '*.rpm' -exec cp -v {} "${DIST_DIR}/" \;
echo "Pakej .rpm dijana di ${DIST_DIR}/"
