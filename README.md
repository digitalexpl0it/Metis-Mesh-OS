# Metis Mesh OS

[![ko-fi](https://ko-fi.com/img/githubbutton_sm.svg)](https://ko-fi.com/A2G62CBZPW)

Bare-metal **Rust + Slint** MeshCore firmware for the **LILYGO T-Deck Plus** (`ESP32-S3FN16R8`, 16 MB Flash, 8 MB Octal PSRAM, `320×240` ST7789 IPS LCD, GT911 capacitive touch, BlackBerry Q10 I2C keyboard, Hall-effect trackball, SX1262 LoRa, MIA-M10Q / L76K GNSS, MAX98357A I2S speaker, microSD).

Built around a shared `no_std` core and `320×240` Slint UI so the firmware runs natively on ESP32-S3 hardware while keeping a fast desktop simulator for UI iteration and host unit tests.

## Firmware Features (T-Deck Plus)

- **MeshCore LoRa Radio (`SX1262`):** Live flood/direct TX & RX on shared `SPI2`, regional presets (auto-detected from GNSS on first fix or locked manually), `#Public` + private channels, signed adverts, contact discovery, and deduplication cache.
- **Desktop Shell & Input:** BlackBerry Q10-style Lock Screen (3 s trackball hold-to-unlock), 3-zone Home screen, slide-down Quick Settings shade, paged All Apps drawer with Dock pinning, GT911 capacitive touch, Q10 I2C keyboard with `AUTO`/`ON`/`OFF` backlight, and Hall-effect trackball with spatial focus and momentum scroll.
- **Internal-Storage-First Architecture (`/flash` + optional `/sd`):**
  - Primary LittleFS volume (`/flash`, ~4.1 MiB) stores settings backups, battery history, language packs, theme packs, and installed `.mapp` apps — **no microSD card required to boot or use the OS**.
  - Optional microSD (`/sd`) with fast `CMD0`/`CMD13` hot-swap detection, FAT32 formatter, dual-volume Files explorer, and optional `save_to_sd` archiving.
- **Metis Market & Sandboxed `.mapp` App Runtime:**
  - Self-contained `MAPP` v1 bundles with CRC32 integrity + optional Ed25519 signature verification (`metis-mesh-core/src/mapp.rs`).
  - Sandboxed `no_std` bytecode VM (`mapp_vm.rs`) with hard instruction budget, permission-gated OS syscalls, and native `Theme`-styled Slint host widgets that automatically inherit font size, theme, and language.
  - Starter `.mapp` apps (`NODEDIAG.MAP`, `PINGTOOL.MAP`, `GPS.MAP`, `SPECTRUM.MAP`, `XFER.MAP`, `SIGNAL.MAP`, `AIR.MAP`, `TERM.MAP`, `ADV.MAP`, `DISC.MAP`, `RF.MAP`) seed once into `/flash/APPS/`, appear directly in the App Drawer, and can be moved between internal `/flash` and `/sd` or sideloaded from `/sd/MARKET/`. With Wi-Fi up, opening Market refreshes the catalog and overwrites each installed app in place — on whichever volume it already lives — when the catalog version is newer. `TERM.MAP` / `ADV.MAP` / `DISC.MAP` open host-owned Terminal / Advertise / Discover screens (same Slint UI as before) rather than bytecode widget trees.
- **External Language & Theme Packs:** Built-in English + flash-seeded `.LPK` language packs (`Español`, `Deutsch`, `Français`) and `.THE` theme packs (`Solar`, `Nordic`, `Emerald`) with live switching and no reboot required.
- **GNSS, Wireless & Audio:**
  - `UART1` NMEA parser (`GGA`/`RMC`/`GSV`/`GSA`) for live fix, satellite skyplot, wall-clock sync, and regional LoRa preset auto-detection.
  - BLE MeshCore companion bridge (`trouble-host`, NUS GATT + persistent bonds), Wi-Fi scanning/connection, and a custom Xfer GATT service for **Contact Exchange** (below).
  - `I2S0` + DMA software synth (`MAX98357A`) for notification chimes, key clicks, and DND mute.
- **Contact Exchange (BLE card swap):** Two MetisMesh devices swap contact cards over BLE — Receive advertises the Xfer service, Send auto-detects nearby devices, and one **Exchange** tap sends this device's card (identity public key + Settings node name) in a CRC32-checked envelope. The receiver confirms before saving, then automatically sends its own card back, so both devices end up in each other's Contacts, DM-ready. Nothing is saved without confirmation on first contact; unanswered cards decline after 30 s and both screens time out after 60 s.
- **Device Info, Claim & Repeater Admin:** Claim repeaters with an admin password verified over MeshCore AnonReq (ECDH), stored encrypted in internal flash. The Admin app manages claimed repeaters (Device / Status / Radio / Position / Reboot) through a per-section job engine with Direct-path learning; the seeded **Terminal** (`TERM.MAP`) targets only this T-Deck or claimed devices and runs remote CLI after logging in with the saved admin password.
- **Security & OTA:** Power-cut-safe `flash_kv` settings, PBKDF2 + ChaCha20-Poly1305 encrypted backups, Ed25519-signed dual-slot (`ota_0`/`ota_1`) firmware installer with automatic rollback, Market catalog signing (`catalog.json.sig` + per-file `sha256`), and BLE companion NUS write gate (requires bonded+MITM). Open follow-ups (CertificateVerify, flash encryption/secure boot, Xfer write gate) live in [`TODO.md`](TODO.md) Security hardening.

## Building & Flashing Firmware (T-Deck Plus)

Requires the ESP Rust toolchain (`espup` + `espflash`):

```bash
cd crates/metis-mesh-firmware
source ~/export-esp.sh
cargo +esp build --release
espflash flash --flash-size 16mb --flash-mode qio --flash-freq 80mhz \
  --partition-table partitions.csv \
  target/xtensa-esp32s3-none-elf/release/metis-mesh-firmware --monitor
```

After every release build, run the size gate from the workspace root: `./scripts/check-firmware-size.sh`. The ceiling is the 5 MiB OTA slot minus a 128 KiB reserve (**5,111,808 bytes**). Current image (2026-12-12, API v2.4): **5,110,736 bytes** (1,072 bytes / ~1 KiB under the cap).

See [`crates/metis-mesh-firmware/README.md`](crates/metis-mesh-firmware/README.md) for prerequisites, partition layout, storage paths, and Ed25519 firmware signing.

## Workspace Layout

- `crates/metis-mesh-firmware`: Bare-metal ESP32-S3 firmware (`esp-hal 1.2` + `embassy`) for LILYGO T-Deck Plus.
- `crates/metis-mesh-core` (`no_std` + `alloc`): MeshCore protocol, `.mapp` bundle codec & sandboxed bytecode VM, LittleFS volume wrapper, `flash_kv`/`flash_log`, GNSS NMEA parser, BLE companion + Contact Exchange wire format (`transfer.rs`), language/theme/emoji pack codecs, encrypted backups, and OTA verification.
- `crates/metis-mesh-ui`: Shared `320×240` Slint 1.19 UI (Lock Screen, Home, Chat, Contacts, Map, Files, Metis Market + `.mapp` Host, Admin, Terminal, Contact Exchange, and consolidated 6-page Settings).
- `crates/metis-mesh-tools`: Host CLI (`sign-firmware`) for Ed25519 keygen/signing, `pack-blob`, `build-packs`, `build-sample-apps`, and `verify-app`.
- `crates/metis-mesh-sim`: Native desktop simulator for rapid UI development and layout testing without flashing hardware.

## Desktop Simulator & Host Tests

Host builds must not inherit the ESP toolchain's bindgen/target settings:

```bash
unset LIBCLANG_PATH CARGO_TARGET_DIR BINDGEN_EXTRA_CLANG_ARGS
HOST=$(rustc -vV | sed -n 's/^host: //p')

# Core unit tests (252 passed, 1 ignored as of 2026-12-05)
cargo test -p metis-mesh-core --target "$HOST"

# Type-check the shared UI + desktop simulator
cargo check -p metis-mesh-ui -p metis-mesh-sim --target "$HOST"

# Launch the desktop UI simulator
cargo run -p metis-mesh-sim --target "$HOST"
```

## Documentation

- [`crates/metis-mesh-firmware/README.md`](crates/metis-mesh-firmware/README.md) — Hardware bring-up, flashing, storage layout, and signed OTA workflow.
- [`SPEC.md`](SPEC.md) — Hardware pinout and OS architecture specification.
- [`TODO.md`](TODO.md) — Roadmap and current phase status.
- [`CHANGELOG.md`](CHANGELOG.md) — Version history and notable changes.
