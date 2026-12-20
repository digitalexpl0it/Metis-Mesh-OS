# `metis-mesh-firmware` — ESP32-S3 (LILYGO T-Deck Plus)

Bare-metal `no_std` + `alloc` Rust firmware built on `esp-hal 1.2`, `embassy`, `mipidsi`, and `slint 1.19` (`renderer-software`).

## Current Hardware Status (Verified on T-Deck Plus)

- **Boot & Memory:** 8 MB Octal PSRAM (with bootloader MMU scratch-page cleanup), `72 KB` internal SRAM + `8 MB` PSRAM heaps, `QIO 80 MHz` flash.
- **Display & Power:** `GPIO10` (`BOARD_POWERON`) 100 ms rail sequencing, `40 MHz` DMA `SPI2` + `ST7789` (`320×240` landscape), `GPIO42` AW9364 16-step backlight pulse driver, `GPIO4` battery ADC (EMA filtered).
- **Trackball (`src/trackball.rs`):** 4 independent dual-edge Hall-sensor tasks (`GPIO15/3/2/1`) + debounced click (`GPIO0`), 3 s hold-to-unlock, spatial focus navigation with 3 s idle unselect, and roll-to-scroll on app screens and list ends (velocity curve, momentum, `80 ms` post-press step guard; shared logic in `metis-mesh-ui/src/scroll.rs`, pending hardware check).
- **Touch (`src/touch.rs`):** GT911 capacitive touch on shared `I2C0` (`SDA=GPIO18`, `SCL=GPIO8`, `100 kHz`, `BusCycles(20)` ~26 ms timeout), 9-clock bus recovery, `0x5D`/`0x14` probe, landscape mapping, and missed-lift / phantom-press watchdogs.
- **Keyboard (`src/keyboard.rs`):** BlackBerry Q10 I2C keyboard (`0x55`) polled on the same `I2C0` task with C3 boot-settle retries, ASCII/control key dispatch to Slint, and Quick Settings `AUTO` / `ON` / `OFF` backlight policy.
- **LoRa Radio (`src/radio.rs`):** SX1262 on shared `SPI2` (with 40 MHz LCD clock restore), live MeshCore flood/direct TX & RX, regional presets, and signed adverts.
- **GNSS (`src/gps.rs`):** `UART1` NMEA parser (`GGA`/`RMC`/`GSV`/`GSA`) with strict fix-quality gating, wall-clock sync, and first-fix regional LoRa preset auto-detection.
- **Wireless (`src/wireless.rs`):** BLE MeshCore companion bridge (`trouble-host`, NUS GATT + persisted bonds, authenticated write gate, multi-frame `companion::dispatch` + offline RX queue), Wi-Fi scan/connect, and the Contact Exchange Xfer GATT service (custom service + Contact/Status characteristics; peripheral advertising on Receive, central scan/connect/write on Send, with the return-card leg queued across the first connection's disconnect). Companion intents land in `companion_bridge.rs`; protocol notes in [`docs/companion_protocol.md`](../../docs/companion_protocol.md).
- **Claim & Repeater Admin (`src/admin.rs`):** Encrypted claim table (admin passwords in the `kv` DualSlot), AnonReq/ECDH login, per-section job engine (one outstanding request, echo-timestamp correlation, Direct out-path learning), and the Terminal path — remote commands auto-login with the saved admin password and print raw CliData replies. Contact persistence invariant: a `Node-XXXX` placeholder label can never overwrite a known real contact name in the flash contact ring (`src/storage.rs`).
- **Audio (`src/audio.rs`):** `I2S0` + DMA (`GPIO5/7/6`, 16 kHz) for MAX98357A speaker chimes, key clicks, and DND mute.
- **microSD (`src/sd.rs`):** Shared `SPI2` (`CS=GPIO39`) with fast `CMD0` (~1.2 ms) presence probe and `CMD13` (<0.1 ms) hot-unplug check so missing or removed cards never stall the UI.
- **Metis Market & `.mapp` Runtime (`src/apps.rs`, `transfer.rs`, `discover.rs`, `maps.rs`):** Seeds starter `.mapp` bundles once into `/flash/APPS/`, scans `/flash/APPS/` first and `/sd/APPS/` second, auto-rescans on SD mount/removal (including the early boot mount path so drawer apps appear before Market is opened), and runs sandboxed bytecode apps via `metis_mesh_core::mapp_vm`. Contact Exchange / Discover / Maps pumps live in dedicated modules; Spectrum helpers live in `radio.rs`.

## Prerequisites (One-Time Setup)

1. Install the Xtensa Rust toolchain for ESP32-S3:
   ```bash
   cargo install espup
   espup install
   source ~/export-esp.sh
   ```
2. Install `espflash`:
   ```bash
   cargo install espflash
   ```

## Build & Flash to LILYGO T-Deck Plus

```bash
cd crates/metis-mesh-firmware
source ~/export-esp.sh
cargo +esp run --release
```

Connect the T-Deck Plus over USB-C (native USB Serial/JTAG on `GPIO19`/`GPIO20`). `espflash` flashes with `--flash-size 16mb --flash-mode qio --flash-freq 80mhz` and opens the serial monitor automatically.

## Partition Table & One-Time Reflash (Phase 4)

`partitions.csv` adds `otadata`, a `kv` partition for settings and the install record, two 5 MB OTA app slots, and a `storage` partition. The layout changed, so **this build must be flashed once over USB with the new table**. Later installs go through the SD installer below and do not touch the table:

```bash
cd crates/metis-mesh-firmware
cargo +esp build --release
espflash flash --flash-size 16mb --flash-mode qio --flash-freq 80mhz --partition-table partitions.csv target/xtensa-esp32s3-none-elf/release/metis-mesh-firmware
```

The real flash ceiling is the 5 MiB OTA slot (`0x500000` = 5,242,880 bytes in `partitions.csv`; `esp-hal 1.2` maps a 32 MB IROM/DROM window). Dependencies build with `opt-level = "z"` in `Cargo.toml`; the firmware crate stays at `"s"` because of an Xtensa LLVM crash in Slint-generated code. Run `./scripts/check-firmware-size.sh` after each release build to verify the `espflash save-image` output stays under `5,111,808` bytes (5 MiB minus a 128 KiB reserve). Current image (2026-12-12, API v2.4): **5,110,736 bytes** (1,072 bytes / ~1 KiB under the cap).

## Storage Layout

Internal storage is the primary store. It is a LittleFS volume at `/flash` (the free `storage` partition after the emoji blob, about 4.1 MiB). The microSD card is only written when **Save to SD Card** (`save_to_sd`) is on, and it is always used for the Files app when a card is inserted, map tiles, and firmware updates.

The volume is formatted automatically only when its region is blank (first boot) or when a first format was interrupted. Once it has been formatted, a `LFS1` marker is kept in `kv`. If the volume later stops mounting, the firmware reports it and leaves the bytes alone rather than erasing backups. Reformatting is never automatic. The Files app offers **Format Internal Storage** (or **Repair** on a damaged volume) behind a confirmation, and it erases only `/flash`. The volume logic and its power-cut tests live in `metis-mesh-core` (`lfs_volume`, feature `littlefs`). Running `cargo test -p metis-mesh-core` builds the LittleFS C core for the host, which needs a host `libclang` on `LIBCLANG_PATH`. If your shell has the ESP toolchain's `export-esp.sh` sourced, unset `LIBCLANG_PATH` for host builds.

| Path | Internal (`/flash`) | microSD (`/sd`) |
| --- | --- | --- |
| `BACKUPS/BKPnnnnn.MBK` | Always written. Encrypted settings backups. | Mirror, only when `save_to_sd` is on. |
| `DATA/BATTA.LOG`, `DATA/BATTB.LOG` | Always written. Battery history segments. | Mirror, only when `save_to_sd` is on. |
| `LANG/*.LPK`, `THEMES/*.THE` | Built-in packs seeded on boot; primary source. | Optional import (never overwrites `/flash`). |
| `APPS/*.MAP` | Installed `.mapp` apps (starter apps seeded once). A Market update overwrites this copy when it is the one in use. | Optional secondary store (Move to SD / `save_to_sd` for a first install). A Market update overwrites this copy when the app lives here. |
| `MARKET/*.MAP` | Not used. | Sideload inbox for manual `.mapp` installs. |
| `DATA/MSGSA.LOG`, `DATA/CNTCA.LOG` (and `B` segments) | Not used. | Chat and contact archives, only when `save_to_sd` is on. |
| `FIRMWARE/UPDATE.BIN` | Not used. | Firmware image (ESP app format, first byte `0xE9`), at most 5 MB. |
| `FIRMWARE/UPDATE.SIG` | Not used. | 72-byte signature file (`MMFS` v1) for `UPDATE.BIN`. |

Restore reads both copies and uses the newest backup number; on a tie the internal copy wins. `emoji.pack` falls back to the card when it is not cached in flash, whatever `save_to_sd` is set to.

FAT 8.3 names only on the card. Backups and firmware images must never be committed to git. `*.bin` and `*.MBK` are git-ignored; see the root `.gitignore`.

## Physical access & flash dumps

There is **no flash encryption or secure boot** on this image today. Anyone with USB/`espflash` (or chip-off) access to the 16 MB NOR can read the full chip. Treat a lost or seized T-Deck as fully compromised until the device is wiped and keys are rotated.

The `kv` DualSlot map (see `src/storage.rs`) is especially sensitive:

| Slot | Contents | Dump exposure |
| --- | --- | --- |
| Settings | TLV blob (`MMST`) | **Cleartext** Wi-Fi SSID/passphrase, BT PIN, muted/blocked CSVs; unlock PIN is salted SHA-256 (`unlock_pin_hash_v2`) but short PINs remain offline-bruteforceable |
| Identity | Ed25519 seed (`MMID`) | **Cleartext** — attacker can impersonate the node on the mesh |
| Channels | Joined channel records | **Cleartext** AES-128 channel PSKs |
| BLE bonds | Bond / LTK table | **Cleartext** companion link keys |
| Claims | Encrypted admin passwords | Ciphertext only until the identity seed is taken; then decryptable (key = SHA-256 of seed) |
| FS marker / boot | LittleFS marker, OTA boot record | Not secret |

`/flash` (LittleFS) and microSD are **not encrypted at rest**. Message/contact archives, `.mapp` installs, map tiles, and (when `save_to_sd` is on) SD mirrors are readable from a dump or a removed card. Encrypted `.MBK` backups remain protected by the user passphrase (PBKDF2-HMAC-SHA256 + ChaCha20-Poly1305). Signed OTA images still need a valid Ed25519 signature to install through the SD installer; a physical attacker can also rewrite OTA slots directly.

**Non-goal for now:** eFuse flash encryption / secure boot is the real fix and is deferred (open TODO). This section documents the limit; it does not add dump tooling.

## Deferred security (open TODO)

Tracked under **Security hardening (firmware)** in root `TODO.md`:

1. **Market TLS CertificateVerify** — downloads use a **leaf** SHA-256 pin (`net_market.rs`) plus origin checks. Full CertificateVerify is skipped for flash budget. Apps/packs still require signed catalog hashes (and `.mapp` Ed25519 for apps); rotate pins with `scripts/refresh-tls-pins.sh` when GitHub/OSM leaves change. See `market/README.md`.
2. **Flash encryption / secure boot** — see “Physical access & flash dumps” above.
3. **BLE Xfer Contact write gate** — NUS companion **writes** are rejected with ATT `INSUFFICIENT_AUTHENTICATION` until `EncryptedAuthenticated` (same bar as reply secret redaction). Still open: gate Xfer Contact/Status **writes** the same way once Contact Exchange adds SMP/security-request (ungated today so T-Deck↔T-Deck exchange works without pairing).

## Firmware Installer (SD + Wi-Fi OTA)

Two install paths share the same dual-slot trial/rollback logic. Images must be Ed25519-signed (`UPDATE.SIG`, MMFS format). Release builds must ship a real `FIRMWARE_PUBLIC_KEY` in `src/installer.rs` (today installs are refused when the key is `None`).

### Build, size gate, and sign

1. Build the new image and convert it to an ESP app image:

   ```bash
   cd crates/metis-mesh-firmware
   cargo +esp build --release
   espflash save-image --chip esp32s3 target/xtensa-esp32s3-none-elf/release/metis-mesh-firmware update.bin
   # from repo root:
   ./scripts/check-firmware-size.sh   # must stay under 5 MiB − 128 KiB
   ```

2. Sign it on a computer that holds the secret key (secret **outside** git):

   ```bash
   cargo run -p metis-mesh-tools --bin sign-firmware -- sign --secret ~/keys/metis.mmkey --image update.bin --out update.sig
   ```

### microSD path (offline)

3. Copy `update.bin` / `update.sig` to `FIRMWARE/` on the card (8.3 names: `UPDATE.BIN` / `UPDATE.SIG`).
4. On the device: **Settings → System → Install firmware from SD**.

### Wi-Fi path (GitHub Releases)

Publish a GitHub Release whose floating `latest` tag includes three assets:

| Asset | Contents |
| --- | --- |
| `ota-manifest.json` | `{ "version": "<semver>", "image": "UPDATE.BIN", "sig": "UPDATE.SIG", "size": <u32> }` — `version` must match Cargo package rules used by Market’s `version_is_newer`. |
| `UPDATE.BIN` | `espflash save-image` output (magic `0xE9`, ≤ 5 MiB). |
| `UPDATE.SIG` | From `sign-firmware sign`. |

Well-known URLs, tried in order (`metis_mesh_core::ota::OTA_SOURCES`); the image and signature always come from the source whose manifest was used:

1. `https://metismeshos.com/ota/ota-manifest.json` (+ `UPDATE.BIN`, `UPDATE.SIG`) — copied from the latest release by the web-flasher workflow on every deploy.
2. `https://github.com/digitalexpl0it/Metis-Mesh-OS/releases/latest/download/ota-manifest.json` — fallback, and the only source firmware ≤ v0.1.21 knows.

The Market works the same way: `https://metismeshos.com/market/` first, then `raw.githubusercontent.com/.../main/market/` (`metis_mesh_core::mapp::MARKET_ORIGINS`).

On the device (Wi-Fi connected with an IPv4): **Settings → System → Check for update**. When newer, an Update available badge appears on the System tile — then **Install over Wi‑Fi**. The image streams over HTTPS in chunks (not buffered in RAM); signature verify + flash read-back happen before otadata commit. Market and firmware hosts are not certificate-pinned: the device verifies every catalog, file and image signature itself (`host_serves_signed_content` in `net_market.rs`). Map tile and upload hosts keep leaf pins; refresh those with `./scripts/refresh-tls-pins.sh` when they rotate.

**CI (preferred):** push an annotated tag `vX.Y.Z`. The web-flasher workflow builds the image, and when repository secret `FIRMWARE_OTA_SIGNING_KEY` is set (64-char hex seed matching `FIRMWARE_PUBLIC_KEY`), it runs `scripts/prepare-ota-release.sh` and uploads the three assets to that GitHub Release. Local equivalent:

```bash
SECRET=~/keys/metis.mmkey VERSION=0.1.15 ./scripts/prepare-ota-release.sh
# then: gh release upload v0.1.15 "$OTA_OUT"/{ota-manifest.json,UPDATE.BIN,UPDATE.SIG}
```

### Trial and rollback

After either path, the device restarts into the new slot on trial. If the lock screen is not reached within three boots, the next boot restores the previous slot and shows a notice. A mid-stream disconnect or bad signature does **not** commit otadata — the current slot stays bootable.

### Signing key setup (one time)

```bash
cargo run -p metis-mesh-tools --bin sign-firmware -- keygen --secret ~/keys/metis.mmkey --public ~/keys/metis.pub
```

- The secret key is mode 0600 and must stay **outside** this repository. The tool refuses to create or use a key inside a git work tree.
- The printed `FIRMWARE_PUBLIC_KEY` line goes into `src/installer.rs`. Until it is set, every install is refused with a clear message.
- Market / sideload `.mapp` installs require `MARKET_PUBLISHER_PUBLIC_KEY` in `src/apps.rs` (public half also in `keys/market_publisher.public`). Rebuild sample apps with `sign-firmware build-sample-apps --out <DIR> --secret <FILE>` and copy into `assets/packs/APPS/` + `market/apps/`. HTTPS uses SHA-256 cert pins in `net_market.rs` (rotate when GitHub/OSM intermediates change).
- Losing the secret key means no further updates can be signed for devices built with that public key.

## Hardware Checklist (2026-12-02 additions — awaiting verification on T-Deck Plus)

- **Wi-Fi OTA:** connect Wi-Fi → Settings → System → Check for update → badge when newer → Install over Wi‑Fi → reboot → lock screen confirms trial. Interrupt mid-download or use a bad `UPDATE.SIG`: previous slot must still boot. Offline SD install path unchanged.
- **Boot readiness rail:** cold boot — curtain, then five icons solid in order (storage, input, SD, LoRa, GNSS) before lock. Touch and LoRa usable immediately after unlock; with Wi-Fi on, association still happens after unlock without holding the splash.
- **Contact Exchange (needs two T-Decks):** Exchange in both directions — the receiver's Save stores the sender's card and the automatic return card lands on the initiator without a second prompt; both devices can then DM each other. Also: Decline path, 30 s no-answer decline, 60 s screen timeout, Send with the companion phone connected (scan/send guard), and Bluetooth-off prompt. Serial markers: `Xfer send queued until disconnect`, `Xfer contact write`, `contact upserted via Transfer`.
- **Terminal (`TERM.MAP` host shell):** open from the drawer (launches via Market) — same console UI as the old built-in. Local: `help` / `ver` / `status` / Clear / quick-command `+` / Back. Remote: select a claimed repeater, run `get radio` — expect "Logging in with saved admin password…", "Logged in · admin", then the raw reply. Guest-only and wrong saved passwords must produce their specific terminal messages, not silence. Re-pin after upgrade if an old built-in dock pin vanished.
- **Advertise (`ADV.MAP` host shell):** Flood and Zero-Hop cards should TX a signed advert and show a success toast (wire size + MHz) or an error if the radio is offline. On Boot / interval chips still persist via settings. Re-pin after upgrade if needed.
- **Discover (`DISC.MAP` host shell):** Scan Now starts a 15 s zero-hop probe (Repeaters/All filter); replies fill the list with RSSI/route/role; `+ Add` / `★` persist contacts; row tap opens Device Info with Add when opened from Discover. Re-pin after upgrade if needed.
- **Claimed-name persistence:** claim a repeater, Refresh in Admin so the real name lands, then reboot/flash — the name must survive (contact ring no longer persists `Node-XXXX` placeholders).
- **Maps (Wi-Fi + SD gated):** open Maps with Wi-Fi off → full-screen "needs Wi-Fi" block with **Connect Wi-Fi** (jumps to Settings → Connections). Connect Wi-Fi with no SD card → "insert microSD" block. Insert a blank SD → "no tiles" block with **Download Tiles**; with a GPS fix, Download saves tiles under `/sd/MAPS/osm/<z>/<x>/<y>.565` (serial `map:` lines show fetch → decode → save progress) and the viewport renders; pan/zoom recompose, Topo style switches directories, Night toggle tints tiles. Located contacts (and your GPS position) appear as pins; Contacts-on-Map lists only located contacts and tapping one re-centers. Turn Wi-Fi off again → blocked despite cached tiles (locked spec).

## Hardware Checklist (Phase 4 — awaiting verification on T-Deck Plus)

Each item needs a pass on hardware before the Phase 4 checkboxes in `TODO.md` can be ticked as verified.

- **Settings persistence:** change brightness, keyboard light, and a Sound & Keys toggle; power-cycle; the values return. Pull power during a change; the previous value survives.
- **Factory reset:** Settings > System > Factory Reset restores defaults and survives a power cycle.
- **SD hot-swap:** insert and remove the card with the device on; the Files and Settings badges update within about 3 s, and nothing hangs. With Save to SD Card on, insert a card with no `BACKUPS/` folder and export; the folder is created and the backup is mirrored there. Exports always land in internal storage first, so they work with no card.
- **Backup round trip:** export with a passphrase, change settings, import with the same passphrase, and the exported values return. A wrong passphrase is refused and changes nothing. A tampered file is refused as damaged and changes nothing.
- **Backup passphrase input:** typing on the Q10 shows masked dots, Backspace works, Esc cancels, and Enter submits only at 8 or more characters. The screen shows "Encrypting backup..." while the KDF runs, and the device stays responsive afterwards (record the time it takes).
- **Audio:** chime on the speaker when Key click is on; silence with DND on; no speaker crackle at idle. Record the PBKDF2 and chime timings.
- **Firmware install (signed):** a correctly signed image installs, restarts, and reaches the lock screen; the Settings line then reads "New firmware confirmed." Confirm the otadata CRC and boot selection match `metis-mesh-core/src/ota.rs` by reading the boot log (`ota: running slot ...`).
- **Firmware install (rejected):** an image with one bit flipped, a wrong key, a truncated signature file, and a non-ESP file each stop before any flash write, with the matching message. The running firmware is unchanged.
- **Rollback:** use a test image that resets before the lock screen (build one with a deliberate panic; never ship it). After three failed boots the next boot runs the previous slot and shows "Update rolled back". Check the boot log for ESP-IDF bootloader rollback messages: if the bootloader switches slots by itself, the app-level counter and the bootloader interact and this checklist item fails until that is resolved.
- **Power loss during install:** cut power during the flash write and during the commit; the device boots the previous firmware and clears any stale install record.

Open items that only hardware can settle: the otadata CRC covers the sequence number only (matches the ESP-IDF bootloader as we read it), flash erase and write time for a full 1.5 MB image, PBKDF2 duration on the S3 with the watchdog, plain RNG entropy with the battery ADC enabled, and speaker output through the MAX98357A with no enable pin.
