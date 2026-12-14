#!/usr/bin/env bash
# Metis Mesh OS — prepare Wi-Fi OTA Release assets
#
# Builds (optional) the release ELF, runs the size gate, writes UPDATE.BIN via
# espflash save-image, signs UPDATE.SIG, and writes ota-manifest.json.
#
# Required:
#   SECRET   path to 32-byte Ed25519 seed hex file (mode 0600, outside the git tree)
#
# Optional:
#   VERSION  semver string (default: crates/metis-mesh-firmware/Cargo.toml)
#   SKIP_BUILD=1  reuse existing release ELF
#   OTA_OUT  output directory (default: $RUNNER_TEMP/metis-ota-$VERSION or /tmp/…)
#
# Usage:
#   SECRET=~/keys/metis.mmkey ./scripts/prepare-ota-release.sh
#   SECRET=/tmp/key VERSION=0.1.15 SKIP_BUILD=1 ./scripts/prepare-ota-release.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FW_DIR="$REPO_ROOT/crates/metis-mesh-firmware"
ELF="$FW_DIR/target/xtensa-esp32s3-none-elf/release/metis-mesh-firmware"
PARTITIONS="$FW_DIR/partitions.csv"
SKIP_BUILD="${SKIP_BUILD:-0}"

if [[ -z "${SECRET:-}" ]]; then
  echo "ERROR: set SECRET=/path/to/firmware.secret (outside the git tree)" >&2
  exit 2
fi
if [[ ! -f "$SECRET" ]]; then
  echo "ERROR: SECRET file not found: $SECRET" >&2
  exit 2
fi

if [[ -z "${VERSION:-}" ]]; then
  VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$FW_DIR/Cargo.toml" | head -1)"
fi
VERSION="${VERSION:-0.0.0}"

if [[ -z "${OTA_OUT:-}" ]]; then
  if [[ -n "${RUNNER_TEMP:-}" ]]; then
    OTA_OUT="${RUNNER_TEMP}/metis-ota-${VERSION}"
  else
    OTA_OUT="/tmp/metis-ota-${VERSION}"
  fi
fi
mkdir -p "$OTA_OUT"

if [[ "$SKIP_BUILD" != "1" ]]; then
  if [[ -f "${HOME}/export-esp.sh" ]]; then
    # shellcheck disable=SC1091
    source "${HOME}/export-esp.sh"
  fi
  echo "==> Building release firmware (v${VERSION})"
  (cd "$FW_DIR" && cargo +esp build --release)
fi

if [[ ! -f "$ELF" ]]; then
  echo "ERROR: firmware ELF missing: $ELF" >&2
  exit 2
fi

echo "==> Size gate"
(cd "$REPO_ROOT" && ./scripts/check-firmware-size.sh "$ELF")

BIN="$OTA_OUT/UPDATE.BIN"
SIG="$OTA_OUT/UPDATE.SIG"
MANIFEST="$OTA_OUT/ota-manifest.json"

echo "==> espflash save-image → $BIN"
espflash save-image \
  --chip esp32s3 \
  --flash-size 16mb \
  --partition-table "$PARTITIONS" \
  "$ELF" \
  "$BIN"

SIZE="$(stat -c '%s' "$BIN")"
echo "==> Image size: ${SIZE} bytes"

echo "==> Sign UPDATE.SIG"
(
  cd "$REPO_ROOT"
  unset LIBCLANG_PATH CARGO_TARGET_DIR || true
  cargo run -p metis-mesh-tools --bin sign-firmware -- sign \
    --secret "$SECRET" \
    --image "$BIN" \
    --out "$SIG"
)

printf '%s\n' "{\"version\":\"${VERSION}\",\"image\":\"UPDATE.BIN\",\"sig\":\"UPDATE.SIG\",\"size\":${SIZE}}" >"$MANIFEST"
echo "==> Wrote $MANIFEST"
cat "$MANIFEST"
ls -la "$BIN" "$SIG" "$MANIFEST"
echo "OTA_OUT=$OTA_OUT"
