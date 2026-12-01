#!/usr/bin/env bash
# Metis Mesh OS — ESP32-S3 Firmware Size Budget Gate
#
# Measures the final `espflash save-image` binary against the 5 MiB OTA slot
# (`ota_0`/`ota_1` = 0x500000 = 5,242,880 bytes in `partitions.csv`) minus a
# configurable safety reserve (default: 128 KiB = 131,072 bytes).
#
# Usage:
#   ./scripts/check-firmware-size.sh [path/to/metis-mesh-firmware.elf]
#   RESERVE_BYTES=262144 ./scripts/check-firmware-size.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FW_DIR="$REPO_ROOT/crates/metis-mesh-firmware"
ELF="${1:-$FW_DIR/target/xtensa-esp32s3-none-elf/release/metis-mesh-firmware}"

OTA_SLOT_BYTES=5242880          # 0x500000 (5 MiB) in partitions.csv
RESERVE_BYTES="${RESERVE_BYTES:-131072}"  # 128 KiB default reserve
MAX_ALLOWED=$((OTA_SLOT_BYTES - RESERVE_BYTES))

if [[ ! -f "$ELF" ]]; then
    echo "ERROR: Firmware ELF not found: $ELF" >&2
    echo "Build it first: cd crates/metis-mesh-firmware && source ~/export-esp.sh && cargo +esp build --release" >&2
    exit 2
fi

if ! command -v espflash >/dev/null 2>&1; then
    echo "ERROR: 'espflash' not found on PATH." >&2
    exit 2
fi

TMP_DIR="$FW_DIR/target/tmp"
mkdir -p "$TMP_DIR"
TMP_BIN="$TMP_DIR/size-gate-$$.bin"
trap 'rm -f "$TMP_BIN"' EXIT

espflash save-image --chip esp32s3 --flash-size 16mb "$ELF" "$TMP_BIN" >/dev/null
IMG_BYTES="$(stat -c '%s' "$TMP_BIN")"

FREE_IN_SLOT=$((OTA_SLOT_BYTES - IMG_BYTES))
MARGIN_ABOVE_GATE=$((MAX_ALLOWED - IMG_BYTES))
SLOT_PCT="$(awk -v s="$IMG_BYTES" -v m="$OTA_SLOT_BYTES" 'BEGIN { printf "%.2f", (s * 100.0) / m }')"

echo "=== Metis Mesh OS Firmware Size Gate ==="
echo "ELF:          $ELF"
echo "Flash image:  $IMG_BYTES bytes ($SLOT_PCT% of 5 MiB OTA slot)"
echo "OTA slot:     $OTA_SLOT_BYTES bytes (0x500000)"
echo "Free in slot: $FREE_IN_SLOT bytes ($((FREE_IN_SLOT / 1024)) KiB)"
echo "Budget cap:   $MAX_ALLOWED bytes (slot - $((RESERVE_BYTES / 1024)) KiB reserve)"

if command -v xtensa-esp32s3-elf-size >/dev/null 2>&1; then
    echo "--- ELF sections ---"
    xtensa-esp32s3-elf-size -A "$ELF" | awk '$1 ~ /^\.(text|rodata|rodata\.wifi|data|rwtext|rwtext\.wifi)$/ && $2 > 0 { printf "  %-14s %9d bytes\n", $1, $2 }'
fi

if (( IMG_BYTES > OTA_SLOT_BYTES )); then
    echo "FAIL: Image exceeds 5 MiB OTA slot by $((IMG_BYTES - OTA_SLOT_BYTES)) bytes!" >&2
    exit 1
elif (( IMG_BYTES > MAX_ALLOWED )); then
    echo "FAIL: Image exceeds budget cap (5 MiB - $((RESERVE_BYTES / 1024)) KiB reserve) by $((IMG_BYTES - MAX_ALLOWED)) bytes!" >&2
    exit 1
else
    echo "PASS: $MARGIN_ABOVE_GATE bytes ($((MARGIN_ABOVE_GATE / 1024)) KiB) under budget cap."
fi
