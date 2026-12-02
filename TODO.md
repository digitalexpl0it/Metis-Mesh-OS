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
- [x] **Contacts Polish, Heard Pill & Live Discover (`contacts_view.slint`, `discover_view.slint`, `main.rs`):**
  - Contacts 16-item pagination (`< Prev` / `Next >`), live filter/sort/search wired on firmware (`All`, `Repeaters`, `Companions`, `Rooms`, `Favorites`, `Has Location`, `Direct 0-Hop`), and removed the empty right-hand emoji map-pin box.
  - Outgoing `"N heard"` bubble pill now updates live across all channels/DMs (`recent_tx_hashes` tracks `conv_id`).
  - Active **Discover** app on hardware (`PayloadType::Control` `NODE_DISCOVER_REQ` / `NODE_DISCOVER_RESP`): starts empty until **Scan Now** is tapped, transmits a tagged zero-hop discovery request (defaulting to **Repeaters** with one-tap `Repeaters`/`All` toggle), collects live replies with RSSI & remote SNR during the 15 s scan window, and supports `+ Add` and persistent `★` Favorite repeaters saved to flash for the upcoming Repeater Admin app.
  - Quick Settings & Chat/Contacts UI polish: added Volume slider under Brightness in Quick Settings (fixed header alignment/dead space), enlarged Join/Create Channel modal height, and added breathing room to Contacts and Channels/DMs list cards.
- [x] **Device Info, Claim & Firmware Repeater Admin:**
  - Shared Device Info overlay from Discover/Contacts row taps (Add / Favorite / Claim / Unclaim).
  - Claim (2A): passphrase overlay → AnonReq password verify → encrypted admin password in internal `flash_kv` DualSlot + `StoredContact.claimed` (wrong/guest/no-reply does not save).
  - Admin app (1C): claimed list, AnonReq login / blank ACL session, on-demand section Refresh with 3 s TX rate-limit; PATH returns learn Direct out-path for reliable CLI/status decrypt.
    - **Device:** pull/set name & owner, show pubkey, hops / last advert / distance, set lat/lon from GNSS.
    - **Status / Neighbors / ACL / Radio / Reboot:** MeshCore Req + CliData manage pages.
    - **Path / Hash:** `path.hash.mode` 1/2/3-byte advert hashes; Flood vs learned Direct session route.
  - Simulator stubs exercise the same Admin UI without LoRa.
- [ ] `lora-phy` SX1262 + 1.8 V TCXO integration
- [ ] `no_std` MeshCore packet framing, AES/Ed25519 crypto, routing, and region flood scopes
- [ ] Node adverts and broader auto-discovery polish (Advert flood path exists; Claim/Admin landed above)

## Phase 6: Map Engine, GNSS & Power Management
- [ ] PSRAM `.pack` / `.pmtiles` tile blitter from microSD
- [ ] MIA-M10Q / L76K GNSS NMEA parser & Offline City Locator (`cities.bin`)
- [ ] Wi-Fi Transfer local HTTP server & NVS-preserving HTTP OTA
- [ ] 80 MHz / 240 MHz clock scaling, light sleep, and SX1262 duty-cycle RX

## Phase 7: Metis Market (Internal Flash & SD-Card App & Pack Store)
- [x] **Installable App Runtime & `.mapp` Framework Foundation (`/flash/APPS/` + `/sd/APPS/`):**
  - **Bundle format & verification (`metis-mesh-core/src/mapp.rs`):** Self-contained `MAPP` v1 binary bundle (magic/version/runtime_kind/permissions/CRC32 header, manifest, payload, optional Ed25519 signature trailer). Atomic temp-file write + rename on flash install.
  - **Sandboxed Bytecode VM (`metis-mesh-core/src/mapp_vm.rs`):** `no_std` stack/register VM with strict instruction budget (`4,096` steps/tick), permission-gated host queries/actions, and native `Theme`-styled Slint host widgets (`section`, `kpi`, `card`, `badge`, `button`, `toggle`).
  - **Storage & `save_to_sd` integration (`metis-mesh-firmware/src/apps.rs`):** Starter `.mapp` bundles (`NODEDIAG.MAP`, `PINGTOOL.MAP`, `GPS.MAP`, `SPECTRUM.MAP`, ~1.4 KB total) are seeded to `/flash/APPS/` on boot (works with no SD card). Market scans `/flash/APPS/` first, `/sd/APPS/` second, supports `/sd/MARKET/` sideloading, removal, and Flash ↔ SD migration.
  - [ ] Migrate non-core compiled views into `.mapp` bundles to reclaim flash space in the 5 MB OTA slot:
    - [x] **GPS & Spectrum** migrated to full `.mapp` apps (v1.1.0): `market/apps/GPS.MAP` (308 B, live coordinates + skyplot) & `market/apps/SPECTRUM.MAP` (368 B, RF line graph + KPIs), listed in `market/catalog.json`, compiled `GpsView`/`SpectrumView` removed from core firmware. Built-in copies in `assets/packs/APPS/` are regenerated with `metis-mesh-tools build-sample-apps`. Awaiting hardware check: install from Market over Wi-Fi, 1 Hz refresh, skyplot dots, and the Spectrum waterfall-style graph with a live LoRa RX.
    - [ ] Remaining: **Advertise, Signal, Airtime, Discover, Transfer, Terminal**. Transfer needs a service-backed design first (BLE GATT, LAN HTTP server, and SD writes stay in firmware; only the UI moves), since the `.mapp` host has no text input, progress, or file-transfer syscalls yet.
    - [ ] **Settings split:** keep a boot-critical recovery screen in firmware (Wi-Fi/radio recovery, safe mode) and move the rest into a `.mapp` app in `/flash/APPS/`. Requires `.mapp` API v2 (get/set settings with validation, text input, choice lists). Must keep live apply in firmware and update the settings-integration rule if it changes.
- [ ] **`.mapp` host API v2 (design):** versioned host API (`sys::API_VERSION`), list reads for contacts/messages/nodes, actions with arguments, app-scoped storage (`store_get`/`store_put`/`store_del` on `flash_kv`-style CRC-checked records with quotas), async I/O handles for HTTP and SD, generic widgets (progress, text field, list), and a permission manifest enforced on every host call and approved at install.
- [ ] **Market App — Wi-Fi OTA Catalog & Asset Packs:**
  - [x] Core Market UI + `.mapp` Runtime Host (`market_view.slint`) with Installed / SD Sideload tabs, Flash/SD storage routing, Move Flash↔SD, and Remove.
  - [x] **Wi-Fi + GitHub catalog, apps only (`https://raw.githubusercontent.com/digitalexpl0it/Metis-Mesh-OS/main/market/`):** Sync fetches `market/catalog.json` over HTTPS/TLS 1.3 (`net_market.rs`, `embassy-net` + `embedded-tls`, 128 KiB cap). "Available Online" lists apps with Install/Update, auto-syncs on entering Market when Wi-Fi is connected, and auto-dismisses the status banner after 4 s (6 s on error). Downloaded `.MAP` bundles are validated with `mapp::decode` before writing to `/flash/APPS/` or `/sd/APPS/`. Market cards updated with larger readable typography, author/size/source pills, and a `trash.svg` delete button. Verified on hardware (Wi-Fi connect, auto-sync, online list).
  - [ ] **Wi-Fi catalog, non-app assets:** language packs, theme packs, wallpapers, and `emoji.pack` over Wi-Fi without reflashing firmware. Signature/checksum verification for remote assets is not yet implemented, and Market installs currently trust the catalog's transport.
- [x] **Storage policy: internal flash first, SD second (standing rule):** Packs and assets are read from `/flash` first. microSD is an optional second source that is never the default and is never required to boot.
  - Built-in packs (ES/DE/FR `.LPK`, SOLAR/NORDIC/EMERALD `.THE`) are seeded into `/flash/LANG/` and `/flash/THEMES/` on every boot via `packs::seed_builtin_packs` (write only if missing or different).
  - SD import only fills names that are not already on `/flash` and never overwrites an existing flash pack.
  - Emoji: the SD `emoji.pack` seeds the flash cache only when the flash cache is empty; a different SD pack never replaces the cached one.
  - [ ] Wallpapers & map tiles: wallpapers will be installed via Metis Market (`/flash/WALLPAPERS/` default, `/sd/WALLPAPERS/` when `save_to_sd` is on) or manually dropped on microSD (`/sd/WALLPAPERS/`); replace the 4 placeholder names in Settings with live discovery. Map tiles (`/sd/maps/`) require microSD with a clear empty/no-SD state.
  - [x] Language picker is driven by `installed-lang-packs` (with built-in `"English (US)"` fallback) instead of hardcoded names.
- [x] **External Language Packs (`/flash/LANG/` + `/sd/LANG/` fallback):** English is built-in as the zero-dependency fallback. Other languages are compact MLPK (CRC-checked) packs loaded into `I18n` `in-out` properties on boot and on language switch. Built-in ES/DE/FR packs are seeded to internal flash so they work with no SD card. New languages can be installed via Metis Market or SD without reflashing.
- [x] **External Theme Packs (`/flash/THEMES/` + `/sd/THEMES/` fallback):** `theme.slint` takes palette inputs from MTPK `.theme` packs (CRC-checked colors, bools, and strings), applied on boot and on switch and wired through `Settings.theme_pack`. Built-in SOLAR/NORDIC/EMERALD themes are seeded to internal flash.
- [x] **Firmware Size Profiling (`cargo bloat`) & Slint Bloat Pass 1:** Run `CARGO_PROFILE_RELEASE_STRIP=none cargo +esp bloat --release --crates` on `metis-mesh-firmware` to quantify `.text`/`.rodata` contributors before cutting or migrating modules. Done (2026-12-01).
  - Baseline (2026-11-30): **5,113,552 B** (`.text` 4.24 MB, `.rodata` 740.6 KB; 129.3 KB headroom in 5 MB OTA slot). Top `.text` contributors: `metis_mesh_ui` 1.6 MiB (40%), `i_slint_core` 677 KiB (of which `Conditional<T>` was 515 KiB across 583 monomorphizations), `metis_mesh_firmware` 358 KiB, `trouble_host` 108 KiB, `i_slint_renderer_software` 106 KiB, `ed25519_compact` 99 KiB, `zeno` 95 KiB.
  - **Pass 1 + Pass 2 (2026-12-01): −286,368 B (−279.7 KiB) reclaimed → 4,827,184 B** (**415,696 B / ~406 KiB free** in 5 MB OTA slot) with zero apps removed and lock-screen clock font preserved:
    - Dropped `slint/software-renderer-path` (removed `zeno` + vector path rasterizer) by replacing charging-bolt `Path`s with `bolt.svg`, the map link `Path` with dotted `Rectangle`s, and the 4 line graphs (`pkt`, `battery`, `airtime`, `Market LineGraph`) with a tiny `no_std` polyline rasterizer (`crates/metis-mesh-ui/src/graph_img.rs`).
    - Converted ~40 layout-safe `if cond :` Slint conditionals to `visible:` / merged ternary widgets across `chat_view.slint`, `settings_view.slint`, `contacts_view.slint`, `sd_files_view.slint`, `lock_screen.slint`, `map_view.slint`, and `main.slint` to cut `Conditional<T>` monomorphizations.
    - Eliminated the single-use `19px` bitmap font table (`boot_screen.slint` `19px` → `15px`, ~21 KB `.rodata`).
  - Remaining headroom levers (if needed for Phase 5 LoRa): bump `ota_0`/`ota_1` from 5 MB to 6 MB each in `partitions.csv` (keeps dual-slot OTA + ~2.1 MB `/flash` LittleFS).
- [x] **Firmware size budget gate:** Implemented `scripts/check-firmware-size.sh` — runs `espflash save-image` on the release ELF and fails above `5,242,880 - 131,072 = 5,111,808` bytes (5 MiB OTA slot minus 128 KiB reserve; override via `RESERVE_BYTES`). Updated `.cursor/rules/tdeck-plus-optimization.mdc`, `crates/metis-mesh-firmware/Cargo.toml`, and `crates/metis-mesh-firmware/README.md` to reflect the 5 MiB OTA slot ceiling instead of the old 4 MB `esp-hal 0.23` figure.
- [ ] **Asset relocation:** Candidates are the NotoEmoji subset (`assets/fonts`, 114 KB TTF, about 135 KB of glyph data in `.rodata`), the 80 SVG icons, and the emoji SVGs. Each should load from `/flash` or `/sd` into PSRAM at boot instead of being compiled in, once the emoji font's use is confirmed. The font alone is larger than the current reserve shortfall.

## Phase 8: Release & Web Flasher
- [ ] **WebSerial Web Flasher (Cloudflare Pages):** Build a browser-based installer page (Chrome / Chromium / Microsoft Edge via WebSerial / `esp-web-tools`, similar to WADAMESH) hosted on Cloudflare so users can perform a one-click fresh install directly from the web page.
  - Fresh-install manifest flashes bootloader, partition table, firmware (`ota_0` at `0x60000`), and `emoji.blob` (`storage` at `0xAC0000`) in a single pass so brand-new T-Deck Plus units work out of the box with full-color emojis and no SD card required.
  - Optional "Update Firmware Only" mode that flashes `ota_0` while preserving `kv`, logs, and `emoji.blob`.

