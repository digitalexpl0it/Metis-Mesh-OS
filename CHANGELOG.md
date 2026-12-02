# Changelog

All notable changes to **Metis Mesh OS** are documented here.

## [Unreleased] — Phase 5–7 Radio, GNSS, External Packs & Metis Market

### Added
- **Device Info, Claim & Repeater Admin (`claim_store.rs`, `mesh_crypto.rs`, `admin.rs`, `device_info_overlay.slint`, `admin_view.slint`):**
  - MeshCore-compatible ECDH shared-secret helpers plus AnonReq login, Req/Response, and CliData codecs with unit tests.
  - Encrypted per-pubkey admin password table in internal flash (`CLAIMS_SLOT`); `StoredContact.claimed` flag (passwords never mirrored to SD).
  - Shared Device Info overlay from Discover/Contacts; Claim opens the passphrase overlay immediately and persists credentials.
  - Firmware Admin app with claimed list, Connect / existing ACL session, and on-demand Refresh for Device, Status, Neighbors, ACL, Radio, Path / Hash, and Reboot (3 s TX rate-limit). Simulator stubs exercise the same UI without LoRa.
  - **Device section:** pull/set name & owner (`get`/`set name`, `owner.info`), show full pubkey, hops / last advert / distance from GNSS, set repeater lat/lon from the T-Deck GPS fix.
  - **Path / Hash section:** set advert `path.hash.mode` to 1 / 2 / 3 byte hashes; toggle session routing Flood vs learned Direct out-path.
- **Metis Market & `.mapp` Sandboxed Runtime (`mapp.rs`, `mapp_vm.rs`, `apps.rs`, `market_view.slint`):**
  - Self-contained `MAPP` v1 binary bundle codec with CRC32 integrity, permission bitmasks, `runtime_kind` header, and optional Ed25519 signature verification.
  - Sandboxed `no_std` bytecode VM with a 4,096-step tick budget, permission-gated OS syscalls, and native `Theme`-styled Slint host widgets (`section`, `kpi`, `card`, `badge`, `button`, `toggle`) honoring `Theme.font-scale` and `MarqueeText`.
  - Internal-first `/flash/APPS/` + optional `/sd/APPS/` storage manager with one-time starter app seeding (`NODEDIAG.MAP`, `PINGTOOL.MAP`, `GPS.MAP`, `SPECTRUM.MAP`), automatic SD mount/unmount rescanning, Flash ↔ SD migration, `/sd/MARKET/` sideloading, and automatic App Drawer / Dock integration.
  - **Live GitHub Catalog Sync (`net_market.rs`, `wireless.rs`, `market_view.slint`):** On-demand `embassy-net` (DHCPv4 + DNS + TCP) + `embedded-tls` TLS 1.3 client fetches `market/catalog.json` and `.MAP` bundles over Wi-Fi, auto-syncs when opening Market with Wi-Fi connected, and auto-dismisses transient status banners.
  - **Full `.mapp` GPS & Spectrum Apps (v1.1.0):** Restored live GPS coordinates + skyplot (`GPS.MAP`) and RF line-graph spectrum (`SPECTRUM.MAP`) as installable `.mapp` apps with 1 Hz live host refresh.
  - **Firmware Size Gate (`scripts/check-firmware-size.sh`):** Automated release check enforcing the 5 MiB OTA slot ceiling minus a 128 KiB reserve.
- **External Language & Theme Packs (`lang_pack.rs`, `theme_pack.rs`, `packs.rs`):** Flash-seeded `.LPK` language packs (`ES`, `DE`, `FR`) and `.THE` theme packs (`SOLAR`, `NORDIC`, `EMERALD`) with dynamic Settings pickers and live switching.
- **LoRa MeshCore Radio, GNSS & Wireless:** Live SX1262 LoRa TX/RX, `UART1` GNSS NMEA parser with strict `GGA`/`RMC` fix gating, BLE MeshCore companion bridge (`trouble-host`), Wi-Fi scan/connect with password visibility toggle (`eye.svg`/`eye_off.svg`), and single-shot Wi-Fi Connected toast deduplication.

### Fixed
- **Admin blank claimed list:** Admin now builds its list from the encrypted claim table (not only restored contacts), so claimed repeaters still appear when they fall outside the 128-contact restore window; select/connect use the full claim pubkey. List panels use Discover’s stretch-body layout so rows actually get height on the 240px screen.
- **Admin claimed-row clip:** Claimed list rows are width-constrained and top-aligned so they no longer sit off the bottom edge or spill past the right side of the 320px screen.
- **Claim passphrase eye toggle:** Passphrase overlay (Claim / backup) has an eye icon to reveal typed text, matching Wi-Fi settings.
- **Admin Path-return MAC / Direct routing:** After login, PATH replies learn a reversed Direct out-path (including 0-hop). Subsequent Req/CliData use Direct so Flood 1-byte hash collisions no longer fail MAC on Status/CLI replies. Multi-byte MeshCore `path_len` encode/decode (`path_hash_size` 1–3) is corrected.
- **Discover/Admin `Node-XXXX` names:** `NODE_DISCOVER_RESP` has no name field; Discover now resolves known contact names on RESP, and any matching Advert (including Flood) upgrades placeholder `Node-…` labels in Discover + claimed Admin rows. Device `get name` also writes the contact/Admin list name.
- **Advert name parse (feature1/feature2):** MeshCore appdata can include 2-byte `feature1`/`feature2` fields before the name. Skipping them was missing, so many repeater Adverts decoded as empty UTF-8 and showed up as `Node-XXXX` in Contacts/Discover/Admin (nearby repeaters with location+features were hit hardest).

### Changed
- **Claim verifies password first:** Entering a Claim password sends MeshCore AnonReq login and only persists the claim after Login-OK with admin; wrong password / no reply / guest-only show an error toast and do not save.
- **Admin Connect → Manage:** Successful Connect / existing-session login jumps to the Manage hub (Device / Status / Neighbors / ACL / Radio / Path·Hash / Reboot). Connect is scrollable with Manage, Forget password, and Unclaim; `is_admin` also honors ACL role bits.
- **Slint Footprint Optimization (−286 KB reclaimed → 4.83 MB, ~406 KiB OTA headroom):** Removed `slint/software-renderer-path` (`zeno` + vector path rasterizer) in favor of a lightweight `no_std` polyline rasterizer (`graph_img.rs`) and `bolt.svg`, merged ~40 layout-safe `if` conditionals to cut `Conditional<T>` monomorphizations, and dropped the single-use `19px` boot-splash font size.
- **Market UI Readability (`market_view.slint`, `trash.svg`):** Bumped card/button/hint typography for the 2.8" T-Deck screen, added rounded author/size/source metadata pills, and replaced `"Del"` with a `trash.svg` icon button.
- **Contacts Polish & Pagination (`contacts_view.slint`, `main.rs`):** Added 16-contact pagination, wired firmware filter/sort/search, and removed the empty right-hand map-pin box.
- **Channel/DM Heard Pill Fix (`main.rs`):** Tracked `conv_id` in `recent_tx_hashes` so repeated TX copies increment the `"N heard"` pill on both `#Public` and custom channels/DMs.
- **Active MeshCore Discover (`meshcore.rs`, `discover_view.slint`, `main.rs`):** Implemented `PayloadType::Control` (`11`) `NODE_DISCOVER_REQ` / `NODE_DISCOVER_RESP` codec and active scan flow — Discover now opens empty until **Scan Now** is tapped, transmits a tagged zero-hop discovery request, collects live repeater/node replies (with RSSI & remote SNR), and supports `Repeaters`/`All` filtering, `+ Add`, and flash-persisted `★` Favorite repeaters.
- **UI Polish (`top_bar.slint`, `chat_view.slint`, `contacts_view.slint`):** Added a touch-draggable **Volume** slider under Brightness in Quick Settings (eliminating header dead space and aligning `T-Deck Plus` top-right), increased Join/Create Channel modal height so action buttons sit cleanly inside the card, and increased card padding/typography on Contacts and Channels/DMs lists.
- **Settings UI Refactor (`settings_view.slint`, `components.slint`):** Consolidated 10 sub-pages into 6 pages using shared UI primitives (`SettingSectionHeader`, `SettingActionRow`, `ModalShell`, `ListPickerModal`, `ConfirmModal`), saving ~57 KB of firmware flash.
- **microSD Hot-Swap Reliability (`sd.rs`):** Added fast `CMD0` (~1.2 ms) presence probe and `CMD13` (<0.1 ms) mounted health check so booting without an SD card or hot-unplugging never stalls the render loop.
- **BLE Bond Boot Handling (`bonds.rs`):** Blank bond flash slots now decode cleanly as empty instead of logging a truncation error.

## [Unreleased] — Phase 4 Persistence, Audio & SD Installer

### Added
- **Browsable internal storage (`lfs_volume` in `metis-mesh-core`, `flash_fs.rs`):** a LittleFS volume at `/flash` in the `storage` partition. Battery history and encrypted backups are written there first, so they work with no microSD card. The Files app browses, renames, and deletes on both `/flash` and `/sd`.
- **microSD only when Save to SD Card is on:** the card mirrors battery history and backups when the setting is on, and the Files app uses it whenever a card is inserted. Settings changes apply without a reboot.
- **Format Internal Storage (Files app):** a user-confirmed action that erases only `/flash`, with a progress overlay. A damaged internal volume is reported at boot and offers a Repair action instead of being reformatted automatically.
- **Working microSD format:** Format SD Card now writes a FAT32 volume with an MBR, so the card mounts after formatting. An unreadable card raises a single overlay instead of repeating the event every few seconds.
- **Internal-flash settings (`storage.rs`, `metis-mesh-core/src/flash_kv.rs`, `settings.rs`):** Settings persist in the `kv` partition as a dual-sector ping-pong record with a versioned, CRC-checked TLV payload. Unknown tags are skipped and newer versions are refused and left in place. Saves are debounced (250 ms observe, 1 s quiet). A corrupt record is rewritten with defaults on boot.
- **microSD driver (`sd.rs`):** `embedded-sdmmc` 0.8 on the shared SPI2 bus (CS `GPIO39`), with a 400 kHz init, 20 MHz data clock, and LCD clock restore. Polled hot-swap (no card-detect pin), read-at for streaming, and a shared `BlobStore` contract.
- **Bulk store (`store.rs`, `history.rs`):** Contacts, channels, history, and battery samples as CRC-framed segment logs that rotate between two files. Small state uses two generation files, since FAT rename is not atomic here. A torn append starts a fresh segment at boot.
- **Battery history:** the 10-minute battery sample ring persists to the card and reloads into the Battery Stats graph at mount.
- **Encrypted settings backups (`backup.rs`, `passphrase.rs`):** Export / Import under Settings > System, writing `BACKUPS/BKPnnnnn.MBK`. PBKDF2-HMAC-SHA256 (120 000 iterations by default) with ChaCha20-Poly1305 and a header bound as associated data. The passphrase (8–64 characters) is typed on the Q10 in a masked overlay. Export reads back and compares before reporting success. Import applies settings only after the file authenticates.
- **Audio (`audio.rs` in core and firmware):** `esp-hal` I2S0 + DMA on GPIO5/7/6 at 16 kHz for the MAX98357A. Software-generated chimes and a key click (off by default), with DND mute.
- **Firmware installer (`ota.rs` in core, `installer.rs` in firmware, `metis-mesh-tools`):** Installs `FIRMWARE/UPDATE.BIN` from the microSD card after an Ed25519 signature check over a fixed context, the image length, and the SHA-256 digest. The image is verified before any flash write, written into the inactive OTA slot in 4 KB frames, read back, and committed through otadata. The new image runs on trial; it is confirmed at the lock screen, and it rolls back to the previous slot after three failed boots, with a notice. Installs stay off until the firmware signing key is provisioned.
- **`sign-firmware` host tool (`crates/metis-mesh-tools`):** `keygen`, `pubkey`, `sign`, and `verify`. Secret keys are written mode 0600, and the tool refuses to use a key inside a git repository.

### Changed
- **Partition table (`partitions.csv`):** `otadata` (`0x9000`), `kv` (`0x10000`, 256 KB), `ota_0` / `ota_1` (5 MB each), and `storage`. Flashing this build needs a one-time USB reflash, because the layout changed.
- **Firmware profile:** dependencies build with `opt-level = "z"` so the image fits the 4 MB window that `esp-hal` allows for code and read-only data.
- **Factory reset** now restores the firmware defaults for backlight, keyboard light, and brightness, and reports the result from Rust.

### Known limits (see `crates/metis-mesh-firmware/README.md` hardware checklist)
- Rollback, otadata CRC, flash timing, PBKDF2 duration on the S3, speaker output, and RNG entropy are host-tested or reasoned about, but not yet verified on hardware.
- No charger-status pin or VBUS sense is wired, so charging is inferred from the battery voltage trend (`ChargeDetector`, 5-minute least-squares slope with hysteresis). It is an estimate: it needs a few minutes after plug-in or unplug, and it reads not-charging once the cell is held flat at full. Thresholds need tuning on hardware.
- No DM or `@mention` chime trigger until the Phase 5 radio exists.

## [Unreleased] — Phase 2 & Phase 3 Hardware Bring-Up (T-Deck Plus)

### Added
- **Bare-Metal ESP32-S3 Firmware (`crates/metis-mesh-firmware`):**
  - `esp-hal 0.23` + `embassy` async runtime targeting LILYGO T-Deck Plus (`QIO 80 MHz`, `16 MB` flash).
  - **8 MB Octal PSRAM** support with bootloader MMU scratch-page cleanup (`_rodata_end`..512) and `72 KB` internal SRAM + `8 MB` PSRAM heap allocators.
  - **Display & Board Power:** `GPIO10` (`BOARD_POWERON`) rail sequencing, `40 MHz` DMA-backed `SPI2` + `mipidsi` (`ST7789`, `320×240` landscape) glued to Slint `MinimalSoftwareWindow`, `GPIO42` AW9364 16-step backlight pulse driver, and `GPIO4` battery ADC with EMA filtering.
  - **Hall-Effect Trackball & Spatial Focus (`trackball.rs`, `focus.rs`, `unlock.rs`):** 4 independent dual-edge (`wait_for_any_edge`) axis tasks on `GPIO15/3/2/1` + debounced click on `GPIO0`, 3-second hold-to-unlock, nearest-in-direction spatial focus ring with 3-second idle unselect, and desktop simulator arrow-key parity + headless integration tests.
  - **GT911 Capacitive Touch (`touch.rs`):** Async driver on shared `I2C0` (`SDA=GPIO18`, `SCL=GPIO8`, `100 kHz`, `BusCycles(20)` ~26 ms timeout), 9-clock bus recovery, `0x5D`/`0x14` probe, landscape coordinate mapping, and missed-lift / phantom-press watchdogs.
  - **BlackBerry Q10 I2C Keyboard (`keyboard.rs`):** Shared `I2C0` poller at `0x55` with boot-settle probe retries, ASCII / Backspace / Enter / Esc dispatch to Slint, and Quick Settings **KB Light** backlight policy (`AUTO` 10 s auto-off / `ON` / `OFF`).

- **Trackball Roll-to-Scroll (`scroll.rs`, `focus.rs`, `trackball.rs`):** Rolls that cannot move focus (app screens with no focus targets, or the end of a list) now scroll the content under the focus ring or the viewport centre via `PointerScrolled`. Velocity curve per frame (`14 px` / `24 px` per tick / `36 px` per tick for 4+ ticks), dominant-axis locking, 3-frame momentum glide (`0.5×` decay), and an `80 ms` post-press step guard so pressing the ball does not move focus under the tap. Losing a focused target to a scroll resumes focus from its last position instead of the top-left.
- **Screen Idle Timeout (`screen_timeout.rs`, `main.slint`, `main.rs`):** Honours the Settings **Screen Timeout** (`30s` / `60s` default / `2m` / `5m` / `10m` / `Never`). After idle the AW9364 backlight goes off, a black blackout overlay covers the UI, and if **Lock when screen off** is on (default) the device returns to the lock screen. Any touch, key, or trackball input restores the last backlight level and is swallowed so the wake tap does not also trigger a control.

### Fixed
- **Touch Swipe-Up Gestures (`top_bar.slint`, `dock_drawer.slint`):** Added live `moved` swipe detection on the Quick Settings close handle/shade and Bottom Dock (`Flickable` cancel-safe) so swiping up reliably opens the All Apps drawer and closes Quick Settings.

## [0.1.0] — 2026-11-26 (Desktop Simulator Milestone)

### Added
- **SD Files & Local Flash App (`sd_files_view.slint`):**
  - Clickable **Internal Flash (16 MB)** and **microSD (32 GB)** storage cards with live used/free progress bars and percentages.
  - Auto-updating **Quick Folders** that react live to `sd-card-mounted` and Settings `save-to-sd`.
  - Full File Explorer with directory navigation, **Rename** overlay, **Delete** confirmation overlay, and **Format SD Card (FAT32)** with automatic unreadable-card overlay.
- **Channel & DM Settings (`chat_view.slint`):**
  - Top-left Settings (`⚙`) button and far-left Home button in open threads.
  - Adaptive Channel/DM Settings overlay: Mark as Read, Reset Path (DM), Region & Scope overlay page (Channel), 2-column Mute Messages / Mute Mentions pill cards (Channel), Share Secret with tap-to-copy & Copy Key button (Channel), Blocked Users jump to Settings → Contacts, Delete History, and Remove Channel / Delete DM Chat.
- **System Settings & Battery Stats (`settings_view.slint`, `battery.rs`):**
  - New **System** settings page with Keep Chat History selector (`Forever`, `1h`–`30d`), Factory Reset confirmation overlay, Save to SD Card toggle (with SD mount check), and Export/Import SD Backups.
  - **Battery Stats** overlay with 24h 10-minute line graph (respecting 12h/24h clock format), Awake Cycles, Screen On %, and Sleep %.
  - Battery calibration (`Calibrate as Full`) applied across all OS battery indicators and capped at `100%`.
- **UI & Navigation Polish:**
  - Full-screen `320×240` Chat view (expands over top bar while preserving top-edge swipe-down for Quick Settings).
  - Horizontally paged 4×3 **All Apps** drawer with swipe-down to close and clickable page indicator dots.
  - Updated All Apps lineup: added Mentions, Advertise, Signal, Discover, Spectrum, Terminal, Airtime, and GPS; removed Radar, Regions, Radio, Repeaters, and Skyplot placeholders.
  - Converted Settings toggles across Profile, Radio & Mesh, Contacts, Connections, Lock, Sound & Keys, Clock, and Battery to touch-friendly `PillToggleCard` and `FillSliderCard` components.
  - Full live theme audit across every page, overlay, Quick Settings shade, and Lock Screen, plus live OS-wide i18n (`English (US)`, `Español`, `Deutsch`, `Français`).
