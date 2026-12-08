#!/usr/bin/env bash
# Vendor a pinned esp-web-tools dist/web bundle into web/vendor/esp-web-tools/
# so the flasher never loads install JS from a CDN.
#
# Usage:
#   ./scripts/vendor-esp-web-tools.sh
#
# Bump VERSION + EXPECTED_SHA256 together when upgrading.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="10.1.0"
EXPECTED_SHA256="61a1c3c374fe0b43adb0d6b6dd1c31342777f0bfc9859ea823cc81f01523571a"
URL="https://registry.npmjs.org/esp-web-tools/-/esp-web-tools-${VERSION}.tgz"
OUT_DIR="$REPO_ROOT/web/vendor/esp-web-tools"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/metis-ewt.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

echo "==> Downloading esp-web-tools@${VERSION}"
curl -fsSL -o "$TMP/ewt.tgz" "$URL"
echo "${EXPECTED_SHA256}  $TMP/ewt.tgz" | sha256sum -c -

echo "==> Extracting package/dist/web → ${OUT_DIR}"
tar -xzf "$TMP/ewt.tgz" -C "$TMP"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"
cp -a "$TMP/package/dist/web/." "$OUT_DIR/"
cp "$TMP/package/LICENSE" "$OUT_DIR/LICENSE"
cat >"$OUT_DIR/VERSION" <<EOF
esp-web-tools@${VERSION}
source: ${URL}
sha256: ${EXPECTED_SHA256}
extracted: package/dist/web/*
EOF

test -f "$OUT_DIR/install-button.js"
echo "==> Vendored $(find "$OUT_DIR" -type f | wc -l) files"
du -sh "$OUT_DIR"
