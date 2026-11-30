# Metis Mesh OS — TODO & Roadmap

## Phase 1: Desktop Simulator & UI (`metis-mesh-core` + `metis-mesh-ui` + `metis-mesh-sim`)
- [x] BlackBerry Q10 Lock Screen with unread badges & PIN unlock
- [x] Ripe 3-zone Desktop, Top Action Bar, Slide-Down Quick Settings Shade
- [x] Horizontally paged All Apps Drawer with swipe-down to close & Dock pinning
- [x] Full-screen `320×240` Channels & DMs Chat with swipe-to-delete, smart pills, and Channel/DM Settings overlay
- [x] Contacts view with filtering, sorting, and favorites
- [x] Map view with contact pins and fuzzy search
- [x] SD Files & Internal Flash explorer (used/free bars, auto-updating Quick Folders, Rename, Delete, Format FAT32 + unreadable SD overlay)
- [x] Full Settings (Profile, Radio & Mesh, Contacts, Connections, Display & Theme, Lock Screen, Sound & Keys, Clock & Language, Battery & Stats graph, System)
- [x] Build out remaining All Apps screens in simulator:
  - [x] **Mentions** inbox app (swipe-left delete + 1d/7d/30d/all clear overlay)
  - [x] **Advertise** node broadcast app (Flood & Zero-Hop cards + auto-advert settings + OS toast framework)
  - [x] **Signal** live RSSI/SNR, Bars, Heard, Traffic counters & Signal Probe app
  - [x] **Discover** nearby Direct / 1-hop continuous node scanner app
  - [x] **Spectrum** RF channel noise/waterfall analyzer app (Peak/Floor/Channel/Busy KPIs + live sweep + waterfall)
  - [x] **Terminal** MeshCore CLI / Repeater Admin console app (target picker + `+` quick commands overlay)
  - [x] **Airtime** duty-cycle & TX budget tracker app (live KPIs, 60s graph & TX/RX utilization bar)
  - [x] **GPS** satellite status, coordinates, fix & live compass app
  - [x] **Transfer** BLE (T-Deck ↔ T-Deck) & LAN Web UI upload/download server app
- [ ] Marquee text overflow: instead of truncating long single-line labels with `...` (`overflow: elide`), smoothly scroll the text horizontally, pause at the end, and reset/scroll again (reusable Slint component). Done for single labels (top bar ticker, screen headers, chat and region titles, settings tiles and values, sd Files cards and paths, toasts, terminal, transfer, spectrum). Still elided: list rows (chat list, contacts, mentions, discover, file rows, language picker). Each overflowing row would run its own 60 ms timer on the MCU, so these need a focus gate (`MarqueeText { active: row is focused }`) before converting.

## Phase 2: ESP32-S3 HAL & Display Bring-Up (`metis-mesh-firmware`)
- [x] Scaffold `crates/metis-mesh-firmware` (`esp-hal` + `embassy` dual-core runtime)
- [x] 8 MB PSRAM allocator (AP Memory Gen 3 Octal PSRAM verified on hardware with bootloader MMU cleanup) & `GPIO10` (`BOARD_POWERON`) 100 ms power-rail sequencing
- [x] `GPIO42` 16-step backlight pulse driver & `GPIO4` battery ADC (1:2 divider + EMA filter)
- [x] Shared `SPI2` async mutexes + `mipidsi` (`ST7789`) DMA flush glued to Slint software renderer
- [x] Flash & verify on T-Deck Plus: boot splash renders, transitions to lock screen (8 MB Octal PSRAM + QIO 80 MHz)

## Phase 3: Hardware Input Subsystem
- [ ] Hall-effect trackball dual-edge capture, velocity curve, momentum, and click-jitter guard (`GPIO0`) — dual-edge capture (`wait_for_any_edge`, 4 independent axis tasks) on GPIO15/3/2/1, device-calibrated screen mapping, debounced click on GPIO0 → Slint arrow/Enter key events, 3 s hold-to-unlock, and spatial focus navigation with 3 s idle unselect are verified on hardware. Roll-to-scroll (14/24/36 px per tick curve, dominant-axis locking, 3-frame momentum, 80 ms post-press step guard) is implemented and host-tested; awaiting hardware check. Not yet done: a pre-press guard (the 25 ms click debounce means steps in that window still count).
- [x] Screen idle timeout & auto-lock — Settings `Screen Timeout` (30 s–10 m / Never) blacks out the backlight and overlay, returns to lock when enabled; any input wakes and is swallowed (`src/screen_timeout.rs` in `metis-mesh-ui`, wired in `metis-mesh-firmware/src/main.rs`). Host-tested; awaiting hardware check.
- [x] GT911 capacitive touch driver (`0x814E` clear, `7 px` slop, lift debounce) — verified on T-Deck Plus (`src/touch.rs`, shared I2C0 SDA 18 / SCL 8 @ 100 kHz with `BusCycles(20)` timeout, 9-clock bus recovery, `0x5D`/`0x14` probe, landscape mapping, missed-lift + phantom-press watchdogs → Slint pointer events).
- [x] BlackBerry Q10 I2C keyboard (`0x55`) + backlight policy (`OFF` / `ON` / `AUTO`) — verified on T-Deck Plus (`src/keyboard.rs`, shared I2C0 task with GT911, retry probe for C3 boot settle, ASCII + Backspace/Enter/Esc → Slint key events, Quick Settings `KB Light` tile wired to `AUTO`/`ON`/`OFF` with 10 s auto-off).

## Phase 4: Persistence & Audio
- [x] Persistence: settings in internal flash (dual-slot KV in the `kv` partition, CRC-checked TLV record, 1 s debounced save) and bulk data on microSD (`embedded-sdmmc`; contacts, channels, history, and battery log as CRC-framed segment logs; small state in two generation files, since FAT rename is not atomic here). Host-tested; awaiting hardware check. Not done: message and contact producers wait on the Phase 5 radio, and identity keys have no store yet.
- [ ] Browsable internal storage: a LittleFS `/flash` volume (`lfs_volume` in `metis-mesh-core`, `flash_fs` in firmware) holds battery history and backups, the microSD card is used only when Save to SD is on, and the Files app browses, renames, and deletes on both volumes. Formatting is user-confirmed and erases only `/flash`; a damaged volume is reported and repaired on request, never reformatted automatically. Host-tested (init policy, power-cut sweep, record log round-trip). Awaiting hardware checks: first-boot format time, Save to SD on/off, backup restore with the card removed, power cut during a battery-log write, damaged-volume repair, and per-operation mount latency (each operation remounts the volume; hold it mounted if this is slow).
- [x] SD card firmware installation: `FIRMWARE/UPDATE.BIN` + `UPDATE.SIG` (Ed25519 over context, length, and SHA-256), verified before any flash write, written to the inactive OTA slot with read-back, committed through otadata, then trialled with rollback after 3 failed boots. Host-tested for the signature and slot logic; the flash path awaits hardware check. Installs stay off until `FIRMWARE_PUBLIC_KEY` is provisioned. Not done: Launcher-compatible `.bin` export (M5Launcher / T-Deck Launcher).
- [x] Export / Import encrypted backups to the microSD `BACKUPS/` folder (`BKPnnnnn.MBK`): PBKDF2-HMAC-SHA256 + ChaCha20-Poly1305, passphrase typed on the Q10, read-back check on export. Host-tested; awaiting hardware check.
- [x] MAX98357A I2S alert chimes & key-click audio: `esp-hal` I2S0 + DMA on GPIO5/7/6 at 16 kHz, software-generated chimes, key click (off by default), DND mute. Host-tested; awaiting speaker check. DM and `@mention` chimes have no trigger until the Phase 5 radio exists.

## Phase 5: MeshCore Radio & Protocol
- [ ] `lora-phy` SX1262 + 1.8 V TCXO integration
- [ ] `no_std` MeshCore packet framing, AES/Ed25519 crypto, routing, and region flood scopes
- [ ] Node adverts, auto-discovery, and repeater admin

## Phase 6: Map Engine, GNSS & Power Management
- [ ] PSRAM `.pack` / `.pmtiles` tile blitter from microSD
- [ ] MIA-M10Q / L76K GNSS NMEA parser & Offline City Locator (`cities.bin`)
- [ ] Wi-Fi Transfer local HTTP server & NVS-preserving HTTP OTA
- [ ] 80 MHz / 240 MHz clock scaling, light sleep, and SX1262 duty-cycle RX

## Phase 7: Metis Market (Internal Flash & SD-Card App & Pack Store)
- [ ] **Installable App Runtime & `.mapp` Framework (`/flash/APPS/` + `/sd/APPS/`):**
  - Keep core OS shell built-in (Home, Dock/Launcher, Chat, Contacts, Settings, Lock Screen, Files, App Runtime, Market) and move non-core apps (**GPS, Discover, Advertise, Spectrum, Signal, Airtime, Transfer, Terminal**) out of compiled firmware into installable `.mapp` bundles so the core firmware stays lean inside the 5 MB OTA slot.
  - **Runtime:** Sandboxed `no_std` WebAssembly runtime (e.g. `wasmi`) running in 8 MB PSRAM with a versioned Host API (native Slint host widgets inheriting active `Theme`/`I18n` + permission-gated hardware/OS services: GPS, radio, Wi-Fi, scoped storage, audio cues).
  - **Bundle format & verification:** Self-contained `.mapp` file (magic/version/CRC32 header, manifest with app ID/version/icon/permissions, `.wasm` payload, Ed25519 signature). Atomic temp-file write + verify + rename on install.
  - **Storage & `save_to_sd` integration:** Default apps pre-populated in internal LittleFS `/flash/APPS/` on fresh install (works with no SD card). Launcher merges `/flash/APPS/` and `/sd/APPS/`. When `save_to_sd` is enabled and SD is mounted, new installs target `/sd/APPS/` and existing apps can be migrated between internal flash and microSD (copy + CRC verify + remove).
- [ ] **Market App** to browse, install, update, and remove add-on apps and asset packs (including the full WADAMESH-compatible `emoji.pack` ~1,350-emoji Noto pack).
  - **Storage routing:** Installs to `/flash/APPS/` (or `/flash/LANG/`, `/flash/THEMES/`) by default, or to `/sd/` when `save_to_sd` is enabled and a microSD card is mounted; large packs (e.g. map tiles, `cities.bin`) require microSD.
  - **Wi-Fi + GitHub catalog:** Uses Wi-Fi to fetch a JSON catalog manifest and signed/checksummed app & pack bundles directly from our GitHub repository so new apps and packs can be published and installed over-the-air without reflashing firmware.
- [x] **Storage policy: internal flash first, SD second (standing rule):** Packs and assets are read from `/flash` first. microSD is an optional second source that is never the default and is never required to boot.
  - Built-in packs (ES/DE/FR `.LPK`, SOLAR/NORDIC/EMERALD `.THE`) are seeded into `/flash/LANG/` and `/flash/THEMES/` on every boot via `packs::seed_builtin_packs` (write only if missing or different).
  - SD import only fills names that are not already on `/flash` and never overwrites an existing flash pack.
  - Emoji: the SD `emoji.pack` seeds the flash cache only when the flash cache is empty; a different SD pack never replaces the cached one.
  - [ ] Wallpapers & map tiles: wallpapers will be installed via Metis Market (`/flash/WALLPAPERS/` default, `/sd/WALLPAPERS/` when `save_to_sd` is on) or manually dropped on microSD (`/sd/WALLPAPERS/`); replace the 4 placeholder names in Settings with live discovery. Map tiles (`/sd/maps/`) require microSD with a clear empty/no-SD state.
  - [x] Language picker is driven by `installed-lang-packs` (with built-in `"English (US)"` fallback) instead of hardcoded names.
- [x] **External Language Packs (`/flash/LANG/` + `/sd/LANG/` fallback):** English is built-in as the zero-dependency fallback. Other languages are compact MLPK (CRC-checked) packs loaded into `I18n` `in-out` properties on boot and on language switch. Built-in ES/DE/FR packs are seeded to internal flash so they work with no SD card. New languages can be installed via Metis Market or SD without reflashing.
- [x] **External Theme Packs (`/flash/THEMES/` + `/sd/THEMES/` fallback):** `theme.slint` takes palette inputs from MTPK `.theme` packs (CRC-checked colors, bools, and strings), applied on boot and on switch and wired through `Settings.theme_pack`. Built-in SOLAR/NORDIC/EMERALD themes are seeded to internal flash.
- [ ] **Firmware Size Profiling (`cargo bloat`):** Run `cargo +esp bloat --release --crates` on `metis-mesh-firmware` to quantify `.text`/`.rodata` contributors before cutting or migrating modules.

## Phase 8: Release & Web Flasher
- [ ] **WebSerial Web Flasher (Cloudflare Pages):** Build a browser-based installer page (Chrome / Chromium / Microsoft Edge via WebSerial / `esp-web-tools`, similar to WADAMESH) hosted on Cloudflare so users can perform a one-click fresh install directly from the web page.
  - Fresh-install manifest flashes bootloader, partition table, firmware (`ota_0` at `0x60000`), and `emoji.blob` (`storage` at `0xAC0000`) in a single pass so brand-new T-Deck Plus units work out of the box with full-color emojis and no SD card required.
  - Optional "Update Firmware Only" mode that flashes `ota_0` while preserving `kv`, logs, and `emoji.blob`.

