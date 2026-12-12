#!/usr/bin/env bash
# Metis Mesh OS — prepare Cloudflare Pages web/ firmware artifacts
#
# Builds (optional) the release ELF, then extracts the flash parts expected by
# web/manifest-*.json:
#
#   firmware/bootloader.bin         @ 0x0
#   firmware/partition-table.bin    @ 0x8000
#   firmware/otadata.bin            @ 0x9000   (forces boot slot ota_0)
#   firmware/metis-mesh-os.bin      @ 0x60000
#   firmware/emoji.bin              @ 0xAC0000 (FlashBlob-framed EMOJI.PAC)
#
# Merge / extract commands:
#   1. cargo +esp build --release   (unless SKIP_BUILD=1)
#   2. espflash save-image --merge --skip-padding … → merged.bin
#   3. dd slices for bootloader (0x0..0x8000), partition table (0x8000..0x9000),
#      and app (0x60000..EOF)
#   4. Python builds otadata (seq=1 → slot 0) and wraps EMOJI.PAC as MMBL FlashBlob
#   5. Rewrites web/manifest-*.json version from VERSION (default: Cargo.toml)
#
# Usage:
#   ./scripts/prepare-web-flash.sh
#   SKIP_BUILD=1 ./scripts/prepare-web-flash.sh
#   VERSION=0.1.0 ./scripts/prepare-web-flash.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FW_DIR="$REPO_ROOT/crates/metis-mesh-firmware"
WEB_DIR="$REPO_ROOT/web"
OUT_DIR="$WEB_DIR/firmware"
PARTITIONS="$FW_DIR/partitions.csv"
ELF="$FW_DIR/target/xtensa-esp32s3-none-elf/release/metis-mesh-firmware"
EMOJI_PAC="$REPO_ROOT/market/packs/EMOJI/EMOJI.PAC"
SKIP_BUILD="${SKIP_BUILD:-0}"

if [[ -z "${VERSION:-}" ]]; then
  VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$FW_DIR/Cargo.toml" | head -1)"
fi
VERSION="${VERSION:-0.1.0}"

mkdir -p "$OUT_DIR"

if [[ "$SKIP_BUILD" != "1" ]]; then
  if [[ -f "${HOME}/export-esp.sh" ]]; then
    # shellcheck disable=SC1091
    source "${HOME}/export-esp.sh"
  fi
  echo "==> Building release firmware"
  (cd "$FW_DIR" && cargo +esp build --release)
fi

if [[ ! -f "$ELF" ]]; then
  echo "ERROR: firmware ELF missing: $ELF" >&2
  echo "Build first or unset SKIP_BUILD." >&2
  exit 2
fi

if ! command -v espflash >/dev/null 2>&1; then
  echo "ERROR: espflash not found on PATH" >&2
  exit 2
fi

if [[ ! -f "$EMOJI_PAC" ]]; then
  echo "ERROR: emoji pack missing: $EMOJI_PAC" >&2
  exit 2
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/metis-web-flash.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT
MERGED="$TMP_DIR/merged.bin"

echo "==> Merging bootloader + partition table + app"
espflash save-image \
  --chip esp32s3 \
  --flash-size 16mb \
  --flash-mode qio \
  --flash-freq 80mhz \
  --partition-table "$PARTITIONS" \
  --merge \
  --skip-padding \
  "$ELF" \
  "$MERGED"

python3 - "$MERGED" "$OUT_DIR" "$EMOJI_PAC" <<'PY'
import pathlib
import struct
import sys

merged_path, out_dir, emoji_path = map(pathlib.Path, sys.argv[1:4])
data = merged_path.read_bytes()
out = pathlib.Path(out_dir)
out.mkdir(parents=True, exist_ok=True)

BOOTLOADER_END = 0x8000
PART_END = 0x9000
APP_OFF = 0x60000

if len(data) < APP_OFF + 0x1000:
    raise SystemExit(f"merged image too small: {len(data)} bytes")

(out / "bootloader.bin").write_bytes(data[0:BOOTLOADER_END])
(out / "partition-table.bin").write_bytes(data[BOOTLOADER_END:PART_END])
(out / "metis-mesh-os.bin").write_bytes(data[APP_OFF:])


def crc32_raw(init: int, payload: bytes) -> int:
    crc = init & 0xFFFFFFFF
    for byte in payload:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ 0xEDB88320 if crc & 1 else crc >> 1
            crc &= 0xFFFFFFFF
    return crc


def crc32(payload: bytes) -> int:
    return (~crc32_raw(0xFFFFFFFF, payload)) & 0xFFFFFFFF


# otadata @ 0x9000: one Valid entry with seq=1 → slot 0 (ota_0). Sector 1 erased.
OTA_ENTRY_LEN = 32
OTADATA_SIZE = 0x2000
seq = 1
label = b"metis" + b"\x00" * 15
state = 2  # Valid
entry = bytearray(OTA_ENTRY_LEN)
entry[0:4] = struct.pack("<I", seq)
entry[4:24] = label
entry[24:28] = struct.pack("<I", state)
entry[28:32] = struct.pack("<I", crc32_raw(0xFFFFFFFF, struct.pack("<I", seq)))
otadata = bytearray(b"\xff" * OTADATA_SIZE)
otadata[0:OTA_ENTRY_LEN] = entry
(out / "otadata.bin").write_bytes(otadata)

# FlashBlob frame expected by save_emoji_pack_flash / FlashBlob::load
payload = pathlib.Path(emoji_path).read_bytes()
if not payload:
    raise SystemExit("emoji pack is empty")
hdr = bytearray(16)
hdr[0:4] = b"MMBL"
hdr[4] = 1
hdr[8:12] = struct.pack("<I", len(payload))
hdr[12:16] = struct.pack("<I", crc32(payload))
# Payload is written 4-byte aligned with 0xFF padding in flash; include padding so
# a direct flash of this blob matches runtime layout for the committed region.
pad = (4 - (len(payload) % 4)) % 4
framed = bytes(hdr) + payload + (b"\xff" * pad)
(out / "emoji.bin").write_bytes(framed)

print(f"bootloader.bin         {BOOTLOADER_END} B")
print(f"partition-table.bin    {PART_END - BOOTLOADER_END} B")
print(f"otadata.bin            {OTADATA_SIZE} B")
print(f"metis-mesh-os.bin      {len(data) - APP_OFF} B")
print(f"emoji.bin              {len(framed)} B (payload {len(payload)} B)")
PY

write_manifest() {
  local path="$1"
  local erase="$2"
  local parts_json="$3"
  cat >"$path" <<EOF
{
  "name": "Metis Mesh OS",
  "version": "${VERSION}",
  "new_install_prompt_erase": ${erase},
  "builds": [
    {
      "chipFamily": "ESP32-S3",
      "parts": ${parts_json}
    }
  ]
}
EOF
}

UPDATE_PARTS='[
        { "path": "firmware/metis-mesh-os.bin", "offset": 393216 }
      ]'

FRESH_PARTS='[
        { "path": "firmware/bootloader.bin", "offset": 0 },
        { "path": "firmware/partition-table.bin", "offset": 32768 },
        { "path": "firmware/otadata.bin", "offset": 36864 },
        { "path": "firmware/metis-mesh-os.bin", "offset": 393216 },
        { "path": "firmware/emoji.bin", "offset": 11272192 }
      ]'

echo "==> Regenerating Market page from catalog.json"
python3 "$REPO_ROOT/scripts/generate-web-market.py"

echo "==> Writing manifests (version ${VERSION})"
write_manifest "$WEB_DIR/manifest-update.json" false "$UPDATE_PARTS"
write_manifest "$WEB_DIR/manifest-fresh.json" true "$FRESH_PARTS"

# Stamp the visible version on the flasher landing page + a plain text sidecar.
if [[ -f "$WEB_DIR/index.html" ]]; then
  python3 - "$WEB_DIR/index.html" "$VERSION" <<'PY'
import pathlib
import re
import sys

path = pathlib.Path(sys.argv[1])
version = sys.argv[2]
html = path.read_text(encoding="utf-8")
updated, n = re.subn(
    r'(<span id="fw-version">)[^<]*(</span>)',
    rf"\g<1>{version}\g<2>",
    html,
    count=1,
)
if n != 1:
    raise SystemExit("failed to stamp #fw-version in web/index.html")
path.write_text(updated, encoding="utf-8")
PY
fi
printf '%s\n' "$VERSION" >"$WEB_DIR/firmware-version.txt"

echo "==> Web flash artifacts ready in ${OUT_DIR}"
ls -lah "$OUT_DIR"
