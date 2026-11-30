# Metis Mesh OS

A bare-metal **Rust + Slint** MeshCore companion OS designed for the **LILYGO T-Deck Plus** (`ESP32-S3FN16R8`, `320×240` ST7789 IPS LCD, GT911 capacitive touch, BlackBerry Q10 I2C keyboard, hall-effect trackball, SX1262 LoRa, MIA-M10Q / L76K GNSS, MAX98357A I2S speaker, microSD).

Built as a shared Cargo workspace so the **exact same `no_std` core logic and `320×240` Slint UI** run both in a fast native desktop simulator and on ESP32-S3 hardware.

## Workspace Layout

- `crates/metis-mesh-core` (`no_std` + `alloc`): Models, smart message parser (`@mentions`, `#channels`, GPS pins, contact shares), deterministic avatars, battery history/stats, and demo dataset (`demo` feature).
- `crates/metis-mesh-ui`: Shared `320×240` Slint 1.19 UI (Q10 Lock Screen, Ripe Desktop, Quick Settings shade, Home KPIs, Dock & paged All Apps drawer, Channels/DMs Chat, Contacts, Offline Map, SD Files, and full Settings).
- `crates/metis-mesh-sim`: Native desktop simulator with live simulated MeshCore traffic, interactive touch/scroll/keyboard controls, in-memory `/flash` + `/sd` filesystem, and live theme/language switching.
- `crates/metis-mesh-firmware`: Bare-metal ESP32-S3 firmware (`esp-hal` + `embassy`) for LILYGO T-Deck Plus — display, 8 MB octal PSRAM, AW9364 backlight, battery ADC, Hall-effect trackball + spatial focus, GT911 capacitive touch, and BlackBerry Q10 I2C keyboard + backlight.

## Running the Desktop Simulator

```bash
cargo run -p metis-mesh-sim
```

Run workspace unit tests:

```bash
cargo test --workspace
```

## Building & Flashing Firmware (T-Deck Plus)

Requires the ESP Rust toolchain (`espup` + `espflash`):

```bash
cd crates/metis-mesh-firmware
source ~/export-esp.sh
cargo +esp run --release
```

## Key Features Implemented (Simulator)

- **Lock Screen & Desktop Shell:** BlackBerry Q10-style lock screen with unread badges, 3-zone Ripe desktop, slide-down Quick Settings shade (accessible even in full-screen Chat), and side-by-side paged All Apps drawer with swipe-down to close and Dock pinning.
- **Full-Screen Chat (Channels & DMs):** Left/right swipeable inbox, hold-swipe-left delete, smart interactive message pills (`@mentions`, GPS pins, RX heard log), and top-left Channel/DM Settings overlay (Mark as Read, Reset Path, Region & Scope page, 2-column Mute Messages/Mentions, Share Secret with tap-to-copy, Blocked Users jump, Delete History, Remove/Delete).
- **Contacts & Map:** Virtualized contacts with filtering/sorting, offline map preview with contact pins and fuzzy search.
- **SD Files & Local Flash:** Dual clickable storage cards (`Internal Storage` + `microSD`) with live used/free bars, auto-updating Quick Folders following `sd-mounted` + `save-to-sd`, a full file explorer with Rename & Delete overlays on both volumes, Format SD Card (FAT32) with an unreadable-card auto-overlay, and a user-confirmed Format Internal Storage action (or Repair when the internal volume is damaged).
- **Settings & Live Theming:** Live Night/Light/High-Contrast themes, 7 accent colors, card tint + gradient, 4 background modes, live OS-wide i18n (`English (US)`, `Español`, `Deutsch`, `Français`), Battery calibration (capped at 100%) + 24h 10-min Battery Stats graph, and System settings (Keep Chat History, Save to SD Card, SD Backups, Factory Reset).

See `SPEC.md` for the full hardware pinout and architecture specification, `TODO.md` for the roadmap, and `CHANGELOG.md` for version history.
