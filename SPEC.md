# Metis Mesh OS — Master Firmware Specification

**Target Hardware:** LILYGO T-Deck Plus (`ESP32-S3FN16R8`, 16 MB Flash, 8 MB PSRAM, SX1262 LoRa, ST7789 320×240 IPS LCD, GT911 Capacitive Touch, BlackBerry Q10 I2C Keyboard, Hall-Effect Trackball, MIA-M10Q / L76K GNSS, MAX98357A I2S Speaker, microSD)  
**Design Language:** BlackBerry 10 (Q10 Lock Screen) + Ripe Launcher Desktop (3-Zone Action Bar, Live Mesh KPI/Graph Viewport, Horizontally Scrollable Bottom Dock & Swipe-Up Full App Drawer)  
**Feature Reference:** MeshCore protocol & companion capabilities inspired by [`ALLFATHER-BV/wadamesh`](https://github.com/ALLFATHER-BV/wadamesh), re-architected from scratch in bare-metal Rust + Slint for lower latency, smaller footprint, cleaner visual polish, and longer battery life.

---

## 1. Tech Stack & Build Constraints

- **Language & Runtime:** `no_std` + `alloc` Rust using `esp-hal` + `embassy-executor` (async interrupt-driven dual-core tasks, zero FreeRTOS / ESP-IDF bloat).
  - **PSRAM Allocator:** Configure `esp-alloc` with an 8 MB PSRAM heap region for Slint `VecModel`s, map tile LRU cache, and optional offline city boundary polygons; keep hot ISR/radio/SPI buffers in internal SRAM.
- **UI Framework:** `slint` (`no_std`, `renderer-software`) compiled via `slint-build` with `EmbedForSoftwareRenderer`, subsetted anti-aliased bitmap fonts, and monochrome SVGs colorized at runtime via Slint's `colorize` property.
- **Display Driver:** `mipidsi` driving the ST7789 over 40 MHz DMA SPI in **16-bit `Rgb565`** with ordered dithering and zero-copy scanline / dirty-rectangle pushes.
- **LoRa Radio:** `lora-phy` driving the SX1262 transceiver (with 1.8 V TCXO on DIO3), layered under a dedicated `no_std` MeshCore protocol engine (Ed25519 identity/signatures, X25519/AES-128-ECB/HMAC-SHA256 MeshCore packet crypto, flood & direct-path routing).
- **Storage & Filesystem:** Internal flash is the primary store: the `kv` partition holds settings, the Ed25519 identity, channels, and the boot record, and the `storage` partition holds a browsable LittleFS volume (`/flash`) for battery history and encrypted backups, plus the message and contact logs. microSD (`embedded-sdmmc`, FAT32) is written only when **Save to SD Card** is on, and it always serves map packs, firmware updates, and the emoji pack fallback. Persistent writes are CRC-checked or LittleFS-atomic, so sudden power loss never corrupts committed state. A damaged internal volume is reported, never reformatted automatically; the user repairs it from the Files app.
- **Size & Speed Optimization (T-Deck Plus Tuned):**
  - **Minimal Flash Footprint:** Release profile configured with `opt-level = "z"` (or `"s"` if benchmarks show tighter hot loops), `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`, and `default-features = false` across all crates so zero unused peripherals, codecs, or UI widgets compile in. Avoid `core::fmt` formatting bloat on the firmware target (use compact fixed-buffer integer/ASCII formatters and `defmt` behind a dev feature flag).
  - **Subsetted Assets:** Embed only the exact Unicode glyph ranges needed per font size (e.g., digits + `:` + `AM/PM` only for the `54px` Q10 lock clock; ASCII + core symbols for UI fonts) and compact monochrome SVG icons colorized at runtime.
  - **Hardware-Specific Speed (ESP32-S3):** Place time-critical ISRs (trackball dual-edge handlers, SPI DMA callbacks) and inner RGB565 scanline/tile blitters in internal SRAM/IRAM (`#[ram]`), use double-buffered DMA scanlines to overlap CPU rendering with 40 MHz SPI transfers, and target Xtensa ESP32-S3 (`-C target-cpu=esp32s3`) with `no_std` zero-allocation hot paths.
  - **Zero-Panic Runtime:** Zero `unwrap()` / `expect()` in runtime loops; all hardware/I2C/SPI/SD/radio errors must degrade gracefully with user-visible diagnostics.

---

## 2. Exact Hardware Pinout & Bus Topology (T-Deck Plus)

Strictly adhere to the verified LILYGO T-Deck Plus hardware mapping:

### Power, Battery & Boot Sequencing
- **Peripheral Power Rail (`BOARD_POWERON`):** `GPIO10` (`Output`). **Must be driven `HIGH` first at boot**, followed by a **`100 ms` stabilization delay**, before initializing I2C, SPI, LCD, touch, keyboard, trackball, SD, or LoRa. (Required on battery power; safe on USB.)
- **Battery Voltage ADC:** `GPIO4` (100kΩ / 100kΩ 1:2 voltage divider — multiply ADC reading by `2.0`). Smooth with a rolling median/EMA filter and map LiPo discharge curve (`3.30 V – 4.20 V`) to percentage. (No hardware fuel gauge.)
- **Debug Console:** Use native **USB Serial/JTAG** (`GPIO19` / `GPIO20`) for logging/defmt. Do **not** attach UART0 console to `GPIO43`/`GPIO44` (reserved for GNSS).
- **Strapping Pins (handle carefully):** `GPIO0` (Trackball Click / BOOT), `GPIO3` (Trackball Up), `GPIO45` (LoRa DIO1), `GPIO46` (Keyboard INT — never drive `HIGH` during reset).

### Shared SPI Bus (`SPI2`)
- **Bus Pins:** `SCK = GPIO40`, `MOSI = GPIO41`, `MISO = GPIO38`.
- **Chip Selects (keep all inactive CS lines `HIGH` before any transaction):**
  - **ST7789 LCD:** `CS = GPIO12`, `DC = GPIO11`, no hardware RST pin. Color inversion **ON**, post-2024-07-26 LilyGO ST7789 init sequence, landscape `320×240`, **40 MHz** SPI clock.
  - **SX1262 LoRa:** `CS = GPIO9`, `BUSY = GPIO13`, `RST = GPIO17`, `DIO1 = GPIO45`. **≤ 16 MHz** SPI clock; configure **1.8 V TCXO** via DIO3 (`tcxo_ctrl`).
  - **microSD Slot:** `CS = GPIO39`. Init at `400 kHz`, step up to `16–20 MHz` after card init.
- **Arbitration:** Share `SPI2` via `embassy-embedded-hal` async `SpiDevice` mutexes (`Mutex<NoopRawMutex, ...>` or `CriticalSectionRawMutex` only for handle handoff, never holding a critical section across DMA transfers). Complete SD tile reads into PSRAM before initiating LCD frame flushes.

### Display Backlight (AW9364 16-Step Pulse Driver — NOT PWM)
- **Pin:** `GPIO42` (`Output`).
- **Protocol:** Hardware uses an AW9364-style 16-step single-wire pulse counter (`0` = off, `1..=16` = brightness steps):
  - **Turn Off:** Drive `GPIO42` `LOW` for **`≥ 3 ms`**.
  - **Turn On / Step:** From off, drive `HIGH` (starts at step `16` after `30 µs`), then emit `N` short `LOW -> HIGH` pulses (`~2 µs` each) to step down to the desired level (`1..=16`).
  - Track the current step in firmware state (the chip has no readback). Do **not** drive `GPIO42` with LEDC PWM.

### Shared I2C Bus (`I2C0` at `100 kHz`, `BusCycles(20)` ~26 ms timeout)
- **Bus Pins:** `SDA = GPIO18`, `SCL = GPIO8` (runs at `100 kHz` with ~26 ms timeout and 9-clock boot recovery so the Q10 keyboard's ESP32-C3 has headroom to clock-stretch SCL alongside the GT911).
- **GT911 Capacitive Touch:** Address `0x5D` (fallback `0x14`), `TOUCH_INT = GPIO16`.
- **BlackBerry Q10 Keyboard (ESP32-C3 Coprocessor):** Address `0x55`, `KEY_INT = GPIO46`.
  - Read 1 byte for ASCII key press (`0x0D` Enter, `0x08` Backspace, etc.).
  - Keyboard Backlight Control: Write `[0x01, duty]` (`duty: 0..=255`) to set brightness immediately; write `[0x02, duty]` (`30..=255`) to configure `Alt+B` default brightness. (`AUTO` mode is implemented in host firmware by syncing keyboard backlight to screen awake/sleep/dim state.)
- **ES7210 Microphone Codec (Reserved):** Address `0x40` on `I2C0`, I2S pins `MCLK = GPIO48`, `LRCK = GPIO21`, `SCK = GPIO47`, `DIN = GPIO14`. Reserved — do not repurpose these pins.

### Trackball (Hall-Effect + Mechanical Center Switch)
All configured as `Input` with `Pull::Up` (after boot for `GPIO0`):
- `UP = GPIO3`
- `DOWN = GPIO15`
- `LEFT = GPIO1`
- `RIGHT = GPIO2`
- `CLICK = GPIO0` (Active `LOW` mechanical switch)

### GNSS & Audio Peripherals
- **GNSS UART (`UART1`):** ESP `TX = GPIO43`, ESP `RX = GPIO44`. Supports **u-blox MIA-M10Q** (default `38400` baud) and **L76K** (`9600` baud) via auto-baud NMEA detection at startup.
- **Speaker (MAX98357A I2S Amp):** `WS = GPIO5`, `BCK = GPIO7`, `DOUT = GPIO6`. Used for subtle notification chimes (DM, `@mention`, channel msg, ACK) — muted completely when **DND** is active. The driver is `esp-hal` I2S0 (Philips standard, 16-bit, DMA) at 16 kHz; cues are generated in software (`metis-mesh-core/src/audio.rs`). The MAX98357A has no enable pin in this wiring, so it is always on; speaker output has not yet been verified on hardware. Key clicks are off by default and follow the Sound & Keys setting; DM and `@mention` chimes have no trigger until the Phase 5 radio exists.

---

## 3. Dual-Core Task Architecture & Input Subsystem

### Core Allocation (ESP32-S3 Dual-Core LX7)
- **Core 0 (I/O, Input & Comms):**
  - Embassy async tasks for Trackball dual-edge capture, GT911 touch I2C reads, Q10 keyboard (`0x55`), SX1262 LoRa TX/RX & MeshCore router, GNSS NMEA parser, Battery ADC monitor, and optional Wi-Fi/BLE tasks.
  - Pushes normalized input events into a lock-free `embassy_sync::channel::Channel<CriticalSectionRawMutex, InputEvent, 32>`.
- **Core 1 (Slint UI & DMA Display):**
  - Drains `InputEvent`s at the start of every `slint::platform::run_event_loop()` iteration, dispatches `WindowEvent`s to `MinimalSoftwareWindow`, runs `slint::platform::update_timers_and_animations()`, and flushes dirty rectangles to the ST7789 over DMA SPI.

### High-Precision Trackball Engine (`src/input/trackball.rs`)
1. **Dual-Edge (`AnyEdge`) Interrupts / Async Edge Tasks:**
   - Trigger on both rising and falling edges on `GPIO3`, `GPIO15`, `GPIO1`, `GPIO2` (2× tracking resolution).
   - Minimal handler: apply **`1.5 ms`** per-pin noise-rejection timestamp check and update `TRACKBALL_DX: AtomicI16`, `TRACKBALL_DY: AtomicI16`.
2. **Mechanical Click Debounce & Jitter Guard:**
   - Debounce `GPIO0` (`CLICK`) with a **`20 ms`** confirmation window.
   - **Click-Jitter Guard:** On press (`LOW`), suppress/discard `DX`/`DY` movement for **`80 ms`** around the click so pressing down never scrolls a list before registering selection.
3. **Frame-Synced Motion Shaping (`drain_trackball_frame()`):**
   - Called once per Slint frame (`~16–30 ms`), atomically swapping `DX`/`DY` to `0`:
   - **Dominant-Axis Locking:** If `abs(dy) >= abs(dx) * 2`, set `dx = 0`; if `abs(dx) >= abs(dy) * 2`, set `dy = 0`.
   - **Non-Linear Velocity Curve & Momentum:**
     - `1` raw tick → `14 px` (fine single-item step).
     - `2..=3` ticks → `24 px` / tick.
     - `4+` ticks → `36 px` / tick + decaying residual velocity over the next `3` frames (`0.5×` decay/frame) for smooth list/chat/dock gliding.
4. **Context-Aware Slint Event Dispatch:**
   - **Scroll Mode (Chat / Lists / Maps / Horizontal Dock):** Emit `WindowEvent::PointerScrolled { position, delta_x, delta_y }` targeted at the **active viewport's center** (e.g., `(160, 108)` for the middle viewport, `(160, 216)` for the dock, `(160, 132)` for the expanded drawer) — never blind screen coordinates that could hit the top status bar. Implemented as: a roll that cannot move focus (app screens with no focus targets, or the end of a list) becomes a scroll tick; each frame's ticks go through the curve above and are dispatched at the focused target's centre, or `(160, 120)` when nothing is focused. Rolls move focus whenever a target lies that way.
   - **Focus / Navigation Mode (Menus / Grids / Settings):** Emit discrete `KeyPressed`/`KeyReleased` (`UpArrow`, `DownArrow`, `LeftArrow`, `RightArrow`) with a `65 ms` repeat cooldown, and `Return` (or Back/Home on long-press) on `CLICK`. Implemented per step without the cooldown; the step guard after a press (`80 ms`) is applied in the trackball task.

### GT911 Capacitive Touch Driver (`src/input/gt911.rs`)
1. **Boot & Polarity Auto-Detection:**
   - After `GPIO10` `HIGH` + `100 ms`, probe `0x5D` (fallback `0x14`) by reading Product ID (`0x8140..0x8143`).
   - Sample `GPIO16` (`TOUCH_INT`) idle polarity at boot; trigger reads on transitions away from idle, with a **`20 ms`** fallback poll while a finger is down so drags never stall.
2. **Mandatory Status Clear (`0x814E`):**
   - Read `0x814E`. If `(status & 0x80) != 0`, extract `points = status & 0x0F`.
   - If `points > 0`, read primary touch point (`0x8150..0x8155`: `x`, `y`, `size`).
   - **Always write `0x00` to `0x814E`** whenever buffer-ready is set so the GT911 never locks up.
3. **Landscape Coordinate Mapping (`320×240`):**
   - Apply X/Y swap and axis inversion matching the ST7789 `MADCTL` landscape orientation; clamp to `0..320` and `0..240`.
4. **Touch Slop & Lift Debounce:**
   - **Touch Slop (`7 px` radius):** Record `anchor_pos` on touch down and emit `PointerPressed`. Suppress `PointerMoved` until distance from `anchor_pos` exceeds `7 px`, preventing finger tremor from turning taps into accidental drags in Slint `Flickable` lists.
   - **Lift Debounce (`2` consecutive empty reads / `~12 ms`):** Only emit `PointerReleased` after `points == 0` is confirmed twice consecutively to eliminate phantom double-taps.

---

## 4. Battery Optimization & Power States

- **Clock Scaling & Light Sleep (`power.rs`, Battery Saver):**
  - **Battery Saver OFF (default / peak performance):** fixed **240 MHz** CPU, **continuous** SX1262 RX, **16 ms** UI loop while the screen is on.
  - **Battery Saver ON:** **80 MHz** CPU (sticky RTC preference from cold boot; a live toggle soft-reboots once — esp-hal freezes clocks after `init`), SX1262 **duty-cycle RX** (~500 ms listen / 500 ms sleep ≈ 50%), **100–250 ms** UI loop when `screen-asleep`. A `WakeLock` “boost” slot surrounds heavy LCD flush / backup KDF work (true mid-run 80↔240 MHz is not available after init).
  - **Wall clock:** GPS / mesh consensus anchors are kept in RTC fast RAM across soft reboot and mirrored to a kv DualSlot so hard power-off still restores the lock-screen clock (time may lag by the off duration until the next sync).
  - Force **continuous RX** even with Saver ON during Spectrum scans, Discover scans, and ~2.5 s after own TX so echoes / Admin replies are not slept through. Modem listen policy is **not** the Airtime “duty-cycle” KPI (channel utilization).
  - **Light sleep:** `esp-rtos` auto light-sleep idle hook, gated by WakeLock. Allowed only when Saver ON + screen asleep + Wi-Fi/BT off. Wakes on SX1262 `DIO1` (`GPIO45`), GT911 `TOUCH_INT` (`GPIO16`), Keyboard `KEY_INT` (`GPIO46`), Trackball `CLICK` (`GPIO0`), or Embassy timers. No deep sleep (mesh UI stays resident).
- **Screen Idle Timeout (implemented):**
  - User-selected on Settings > Display & Theme (`30 s`, `60 s` default, `2 m`, `5 m`, `10 m`, or `Never`). Idle time counts touch, Q10 key, and trackball input.
  - On timeout: drive `GPIO42` `LOW` for `>= 3 ms` (AW9364 backlight off), show a full-screen black overlay (`screen-asleep`), ST7789 `SLPIN`, keyboard backlight forced off, slower touch poll (~80 ms; GT911 stays active so a tap can wake), and, when the Lock Screen Off toggle ("Auto-lock on sleep", default on) is enabled, return to the lock screen and close Quick Settings and the App Drawer.
  - Wake: any touch, Q10 key, or trackball input restores the last non-zero backlight step (`SLPOUT` + GT911 active) and is swallowed, so the wake tap never also activates a control. Logic lives in `metis-mesh-ui/src/screen_timeout.rs`.
  - **Still optional:** the planned dim stage (step `GPIO42` to ~12 % at T−10 s).
- **Charging detection (inferred):** the TP4065B charger's `CHRG` pin only drives the board's blue LED, and VBUS is not sensed, so the firmware infers charging from the battery voltage trend (`metis_mesh_core::battery::ChargeDetector`). It reads the ADC every 5 s and fits a 5-minute least-squares slope with hysteresis (on at ≥ 1.5 mV/min, off below 0.5 mV/min). The top bar and lock screen show a lightning bolt on the battery glyph while charging, and battery history records the same flag. It is an estimate: it takes about 15 s to react to a plug-in step, and the slope is flat once the cell reaches full, so it reads "not charging" then. Thresholds need tuning on hardware.
- **Persistence (Phase 4, implemented, awaiting hardware check):**
  - **Internal flash (`kv` partition, `0x10000`–`0x50000`):** settings use a dual-sector ping-pong record (`MMKV` header, sequence number, CRC) so a power cut during a save keeps the previous value. Settings are a versioned TLV record (`MMST` v1, CRC32, unknown tags skipped, newer versions refused and left in place). Changes are debounced: snapshot every 250 ms, write after 1 s of quiet.
  - **Internal LittleFS volume (`/flash`, `storage` partition after the emoji blob, `0xBE0000`, 4.125 MiB):** battery history (`DATA/BATTA.LOG`, `DATA/BATTB.LOG`) and encrypted backups (`BACKUPS/BKPnnnnn.MBK`) are written here first. The volume is formatted only when its region is blank or a first format was interrupted. A `LFS1` marker in `kv` records that the volume was formatted; a marked volume that stops mounting is refused and left intact. Formatting and repair are user-confirmed in the Files app and erase only `/flash`. The LittleFS block device uses 4-byte reads and writes and 4 KiB blocks, and the volume is mounted per operation.
  - **microSD (`FAT`, shared SPI2, CS `GPIO39`):** mirrors the internal writes only when Save to SD Card is on. Bulk data (contacts, channels, history, battery log) uses append-only segment logs with per-record CRCs that rotate between two files; small state uses two generation files, each commit overwriting the one that is not newest. FAT has no atomic rename on this driver, so a torn append starts a fresh segment at the next boot rather than rewriting the damaged one. Card init runs at `400 kHz`, data at `20 MHz`, and the LCD returns to `40 MHz` afterwards. Insertion and removal are detected by polling every 3 s; there is no card-detect pin.
  - **Known limits:** settings writes block the render loop for the flash erase (a few tens of ms); FAT timestamps are fixed until GNSS time sync exists (Phase 5); identity / private-channel / backup / xfer-nonce draws use the plain ESP32-S3 RNG only after battery ADC1 is enabled (plus one discard sample before first-boot identity) — entropy is **not** certified TRNG and does not require Wi-Fi/BT radios. **Physical flash dumps** (no flash encryption / secure boot today) expose identity seed, channel PSKs, Wi-Fi/BT secrets, and BLE LTKs in `kv`; see [crates/metis-mesh-firmware/README.md](crates/metis-mesh-firmware/README.md) “Physical access & flash dumps”. **Market HTTPS** pins the GitHub leaf cert only (CertificateVerify deferred for flash budget); install integrity is signed `catalog.json` + per-file `sha256` (plus `.mapp` Ed25519 for apps) — see `market/README.md`. **BLE:** companion NUS replies redact secrets until `EncryptedAuthenticated`, but NUS/Xfer GATT **writes** are not yet refused on an unencrypted link (TODO Security hardening).
- **Radio & Peripheral Gating:**
  - **Wi-Fi & BLE:** Completely uninitialized at boot (zero RAM/power draw) unless explicitly toggled on by the user.
  - **GNSS:** Adaptive power management (active NMEA at 1 Hz when moving, sleep/backup mode when stationary or disabled).
  - **LoRa Battery Saver:** SX1262 `SetRxDutyCycle` when Battery Saver is enabled (see Clock Scaling above); Saver OFF keeps continuous RX.
- **Dirty-Rectangle Rendering:** Lock screen updates clock once per minute (no seconds); Home KPI graphs update only on packet/telemetry delta.

---

## 5. Visual Design & UI Architecture (`320×240` Landscape)

### Visual Theme (BlackBerry 10 + Ripe Dark Glass)
Designed specifically to look modern, ultra-crisp, and banding-free on a 16-bit `RGB565` IPS display:
- **Background:** Deep midnight slate (`#0A0F1A` → `#111C30` subtle dithered gradient).
- **Glass Cards / Overlays:** `#141D2E` with `1px` `#24324A` hairline borders and `6–8px` corner radii.
- **Typography:** Clean light/thin sans-serif for the Q10 hero clock; crisp regular/semibold sans-serif (`11px`, `12px`, `14px`, `16px`) for UI chrome.
- **Semantic Accents:** Primary cyan-blue (`#38BDF8`), Unread red (`#EF4444`), `@Mention` gold (`#F59E0B`), Online/Good SNR emerald (`#22C55E`), Muted secondary text (`#94A3B8`).

### A. BlackBerry Q10-Style Lock Screen (`320×240`)
Matches the Q10 lock screen layout:
- **Left Translucent Rail (`48×240px`):** Vertical stack of crisp `20×20px` monochrome white icons, each with a red unread dot on its top-right corner and the unread count directly **underneath**:
  1. Unread DMs
  2. Unread Channel Messages
  3. Unread `@Mentions`
- **Top-Right Status (`y: 8px`):** Compact battery icon + `%` (and subtle LoRa/GPS status dot).
- **Center-Right Hero (`x: 64px`):**
  - Thin/light anti-aliased **Time** (`52–56px` font, e.g., `11:16` with smaller `AM/PM` or 24h option).
  - **Date** directly underneath (`14px` font, e.g., `Mon, Jun 10`).
  - **Latest Alert / Status Preview** below the date (2 muted lines, mirroring the Q10 "Next event" block — shows latest `@mention`/DM preview or mesh node count; hidden if private-lock is enabled).
- **Unlock:** Hold Trackball Click (`GPIO0`) for **3 seconds** (displays a translucent 3→2→1 countdown overlay while held; releasing early cancels), or **swipe up** on the touchscreen.

### B. Main OS 3-Zone Desktop (Ripe Launcher Style)
1. **Top Action Bar (`320×24px`, `y: 0..24`):**
   - **Left:** Companion/Node name (`12px` semibold) — optionally shows current **Offline City Locator** town name when enabled and a GPS fix is active.
   - **Right:** Conditional `13×13px` icons for **Wi-Fi**, **Bluetooth**, and **GPS** (completely collapsed/hidden when disabled), followed by **Battery icon + `%`** and **Time**.
   - **Interaction:** Tap or swipe down to open the **Slide-Down Quick Settings Drawer**.
2. **Slide-Down Quick Settings Drawer (`320×240px` overlay):**
   - **Row 1 (4 toggles):** `GPS`, `Wi-Fi`, `Bluetooth`, `Battery Saver`.
   - **Row 2 (3 toggles):** `DND` (mutes speaker & wake alerts), `KB Light` (cycles `OFF → ON → AUTO` via I2C `0x55` + host policy), `Lock` (immediately locks screen).
   - **Row 3:** Thick touch-draggable **16-Step Brightness Slider** (`1..16` mapped to `GPIO42` pulse driver).
   - **Bottom:** Swipe up / close handle.
3. **Middle Content Viewport:**
   - **Home View (`320×168px`, `y: 24..192` — Live Mesh Telemetry & KPIs):**
     - **RX/TX Traffic Sparkline:** Compact bar chart built from lightweight Slint `Rectangle` bars (zero heavy canvas overhead).
     - **Signal KPIs:** Live **RSSI (dBm)** and **SNR (dB)** signal meters with color-coded quality bands.
     - **Mesh KPIs:** Active **Nodes / Repeaters Heard**, **LoRa Airtime / Duty-Cycle %**, and **Battery Voltage (`V`)**.
   - **Active App View:**
     - Standard apps render in `320×168px` above the dock.
     - Full-height apps (**Chat**, **Map**) can auto-collapse the bottom dock to reclaim `320×216px` (`y: 24..240`) so the `28px` keyboard composer or map canvas has maximum vertical room; pressing Trackball Click (`GPIO0`) or swiping up from the bottom edge returns to the Dock / Home.
4. **Ripe-Style Horizontally Scrollable Bottom Dock & Swipe-Up Full App Drawer:**
   - **Collapsed Dock (`320×48px`, `y: 192..240`):**
     - Top-center subtle grab handle (`32×3px` pill).
     - Horizontal `Flickable` strip of circular/pill app icons (`~36×36px` icon inside `50×38px` touch target) with red unread badges. Scrolls smoothly left/right via touch or trackball.
   - **Swipe-Up Full App Drawer (`320×216px`, `y: 24..240`):**
     - Swiping up on the dock (or tapping the grab handle) smoothly expands up to the bottom edge of the Top Action Bar.
     - Scrollable 4-column grid (`74×58px` tiles: `24×24px` icon + `11px` label) containing all apps & tools:
       - **Chat**, **Contacts**, **Map**, **Nodes / Radar**, **Repeater Admin**, **Regions**, **Radio Presets**, **Contact Exchange**, **Terminal**, **Files / SD**, **GPS Skyplot**, **Diagnostics**, **Settings**.
     - Swiping down or pressing Trackball Click (`GPIO0`) collapses the drawer back to the dock or returns to Home.

---

## 6. Feature Specifications (MeshCore + WadaMesh Parity, Faster & Cleaner)

### MeshCore Radio, Routing & Companion Protocol
- **Packet Engine:** Full MeshCore framing, Ed25519 identity keys, direct-path routing with automatic flood fallback & retry policy, duplicate-packet suppression, and hop-count tracking.
- **Node Adverts & Zero-Hop Discovery:** Manual & periodic node adverts (flood or zero-hop), automatic contact discovery, and contact verification (hex key / QR code display).
- **Region Discovery & Per-Channel Flood Scopes:**
  - Zero-hop discovery scan to query nearby repeaters for their allowed public regions (bounded by radio duty-cycle budget).
  - **Known Regions** registry and per-channel **Region & Scope** override (blank = device default scope).
- **Repeater & Room Server Admin:** Password-authenticated login to remote MeshCore repeaters/rooms, remote status & telemetry fetch, neighbor inspection, traceroute/path trace, and remote CLI console.
- **Companion Bridge Mode (Optional):** When BLE or Wi-Fi TCP (or USB bridge) is toggled on, expose the MeshCore companion serial/frame protocol so external mobile/web companion clients can pair if desired.

### Channels & Messaging View
- **Separated Channels & DMs (No Mixed List):**
  - The Chat inbox splits cleanly into two tabs — **Channels** (Public `#hashtag`, Private PSK, Room Servers) and **DMs** (Direct Messages) — switched via a **left/right horizontal swipe** across the Chat inbox (or tapping the compact `Channels | DMs` header pills with independent unread counts).
  - **Hold-and-Swipe-Left to Delete:** Pressing and holding on any Channel or DM row and swiping left reveals a crimson **Delete** action pill on the right (requiring a tap to confirm so normal scrolling or tab-swiping never accidentally deletes a conversation).
- **Deterministic Avatars & Color Matching:**
  - Extract the first Unicode grapheme emoji from the sender's name for a `26×26px` circular `AvatarBadge` (fallback to first uppercase ASCII letter).
  - Hash `node_id % 8` into a fixed 8-color high-contrast dark-UI palette (`#38BDF8`, `#A78BFA`, `#34D399`, `#FB7185`, `#FBBF24`, `#2DD4BF`, `#F97316`, `#818CF8`) to tint the avatar, bubble border, and subtle bubble fill.
- **Message Metadata & Reactions:** Sender name, body, timestamp + hop count (`16:34 • 2 hops`) or `Sending` / `Sent` / `Delivered` ACK state, plus lightweight emoji **Reactions**.
- **Smart Interactive Parsing (in Rust on packet receive):**
  - `@Mentions`: Render `@Name` as an inline rounded pill. If matching local companion name, highlight bubble border in gold (`#F59E0B`), increment lock screen `@mention` badge, and play chime/wake screen (unless DND).
  - `#Channels`: Tapping a `#channel` tag jumps to or offers to join that hashtag channel.
  - **Shared Contacts:** Render MeshCore contact shares/URIs as an inline `[ + Add <Name> ]` button that saves to Contacts and updates to `✓ Saved`.
  - **GPS Coordinates:** Render coordinate strings or position payloads as a `[ 📍 <lat>, <lon> ]` button that jumps to **Map**, drops a pin, and pauses GPS auto-follow.
- **Input:** Compact `28px` bottom text composer driven directly by the physical Q10 keyboard (no on-screen virtual keyboard).

### Contacts & Nodes View
- **True Virtualized List (No Artificial UI Cap):** Backed by a PSRAM-allocated Slint `VecModel` rendered inside a virtualized `ListView` (only instantiating the ~5–6 visible rows on screen). Display **all** saved contacts and discovered nodes smoothly with **no arbitrary list truncation** and no `"X nodes left — search to find"` cutoff.
  - Separate **Saved / Verified Contacts** (persisted in flash/SD) from the **Heard Nodes Cache** (generous PSRAM ring/LRU store, e.g. 500–1,000+ nodes, only evicting the oldest unverified stale entries if memory limits are ever reached).
- **Zero Scroll-Jump Live Updates:** When new node adverts or messages arrive while the user is browsing Contacts, Nodes, or Chat:
  - **Never** rebuild/clear the `VecModel` or reset `viewport-y` back to the top.
  - Perform **in-place row updates** (`Model::set_row_data`) for existing nodes, and defer list re-sorting / top-insertions while the user is actively scrolling (or compensate `viewport-y` by inserted row height) so the user's reading position stays rock-solid. Optionally show a subtle non-blocking `"• 2 new"` pill at the edge if new items are waiting.
- **Non-Intrusive Notifications (No Disruptive Toasts):**
  - Incoming node adverts are **silent** (no toast popup).
  - Incoming DMs / `@mentions` update unread badges on the Top Action Bar, Dock, and Lock Screen (plus optional I2S chime if not in DND) and may display a slim, non-focus-stealing status-bar ticker — **never** a modal/toast overlay that steals touch/trackball focus or resets the active list.
- Shared deterministic `AvatarBadge` system.
- Top `34px` bar with **Category Filter** (`All`, `Favorites`, `Companions`, `Repeaters`, `Rooms`) and live **Search Box** driven by typing on the Q10 keyboard (purely as a fast filter, never required to uncover hidden nodes).
- Tapping a contact opens its DM thread, locates it on the Map, inspects last-heard RSSI/SNR/path, or opens Repeater Admin (for repeaters/rooms).
- **Swipe-Left Row Actions:** Swiping left on any contact row reveals **Block** and **Delete** buttons.
- **Contact Management Page (Planned — accessible via Contact Management icon/settings):**
  - **Blocked Users List:** View and **unblock** previously blocked contacts.
  - **Favorites Manager:** Dedicated view to browse and manage favorite contacts.
  - **Channel History Retention:** Configurable option to set message history length/retention on channels.
  - **Overwrite Oldest Contacts:** Toggle to automatically overwrite the oldest non-favorite contacts when the contact store reaches capacity.
  - **Protect Favorites:** Toggle to **never automatically remove favorite contacts** during cleanup or overwrite.
  - **Auto-Delete Stale Contacts:** Configurable option to automatically delete contacts not heard for **X days** (respecting the Protect Favorites toggle).

### High-Speed Offline / Online Map View
- **Primary Format (`.pack` RGB565 Archive):** Single contiguous indexed binary archive on microSD storing pre-converted raw **16-bit `RGB565`** `256×256` tiles (`128 KB` each) — zero PNG decode latency and zero FAT32 directory lookup lag.
- **Secondary Compatibility:** Optional support for unpacked `z/x/y.png` directories and **PMTiles v3** archives (`maps/<name>/<name>.pmtiles`) on SD (exFAT supported for archives `> 4 GB`), plus optional **Zoom: map levels only** clamping.
- **Zoom Pyramid & Overzoom:** Store even zoom levels (`z = 6, 8, 10, 12, 14, 16`) and perform fast nearest-neighbor 2× scaling in PSRAM for intermediate odd levels (`7, 9, 11, 13, 15`) and instant zoom previews while target tiles load asynchronously.
- **PSRAM Tile Cache:** `1.5 MB` (`12-tile`) LRU cache in 8 MB PSRAM for smooth touch & trackball panning; graceful vector/grid fallback when no SD card or tiles are present.
- **Live Overlays:** GPS position, heading, remote node pins, and **Auto-Follow** toggle rendered as lightweight Slint overlays. Optional Wi-Fi on-demand tile fetch (auto-cached to SD) when Wi-Fi is enabled.

### GNSS, Time & Offline City Locator
- **Clock & Timezones:** Sync internal RTC from GNSS / MeshCore time, apply built-in POSIX timezone/DST table, and enforce a monotonic clock floor so timestamps never regress to 1970 across reboots.
- **GPS Skyplot:** Satellite constellation & per-PRN SNR view in the GPS diagnostics app.
- **Offline City Locator (Optional):** Load `cities.bin` (US Census TIGER/Line simplified polygons, ≤ 4 MB) in non-blocking slices into PSRAM on first GPS fix; run point-in-polygon check every `10 s` with 2-check hysteresis (`~20 s`) to display current town/city with zero internet or mesh traffic.

### Contact Exchange, Files & OTA
- **Encrypted settings backups (Phase 4, awaiting hardware check):** Settings > System > Export / Import writes `BACKUPS/BKPnnnnn.MBK` on the microSD card. The file is keyed by a passphrase typed on the Q10 (8–64 characters, PBKDF2-HMAC-SHA256 with 120 000 iterations by default, ChaCha20-Poly1305 with the header as associated data). Export reads the file back and compares it before reporting success. Import applies settings only after the file authenticates.
- **Firmware installer (Phase 4, awaiting hardware check):** Settings > System > Install firmware reads `FIRMWARE/UPDATE.BIN` and `FIRMWARE/UPDATE.SIG` from the microSD card. The signature is Ed25519 over a fixed context, the image length, and the SHA-256 of the image. The image is hashed and verified before any flash write, written into the inactive `ota_0` / `ota_1` slot one 4 KB frame at a time, read back and hashed again, then committed through the otadata entry and a restart. The new image runs as a trial; it is confirmed when the lock screen appears, and after three boots that never reach it, the next boot restores the previous slot and shows a notice. Installs are refused until a signing key is provisioned in the firmware. No Wi-Fi download is involved; the file comes from a computer over USB/SD.
- **Contact Exchange App (implemented 2026-12-02):** BLE-only card swap between two MetisMesh devices (custom Xfer GATT service; CRC32-checked contact envelope). Updated 2026-12-02: The earlier Wi-Fi Transfer design (LAN HTTP server with session PIN) was removed; the app always exchanges this device's own contact card, the receiver confirms before saving, and the receiver's card is automatically sent back so both sides can DM each other. It does not transfer files.
- **OTA Updates:** Optional HTTP OTA over Wi-Fi using an NVS-preserving partition layout so identity keys, contacts, channels, and Wi-Fi credentials survive firmware upgrades.

---

## 7. Workspace Architecture & Desktop Simulator

Structure the project as a Cargo workspace so the **exact same `.slint` UI and `no_std` core logic** run both in a fast native desktop simulator and on the ESP32-S3 T-Deck Plus without flashing hardware on every iteration:

- `crates/metis-mesh-core` (`no_std` + `alloc`): MeshCore packet framing/crypto, state models, smart message parser (`@mentions`, `#channels`, contact shares, GPS coordinates), deterministic `AvatarBadge` + 8-color palette, and telemetry ring buffers.
- `crates/metis-mesh-ui`: Shared `320×240` `.slint` UI (Q10 Lock Screen, Ripe Desktop, Quick Settings, Dock/Drawer, Chat, Contacts, Map) compiled with `slint-build`.
- `crates/metis-mesh-sim` (`std` desktop binary): Native Linux/macOS/Windows simulator rendering the exact `320×240` Slint UI (scaled 2×/3× for crisp desktop viewing):
  - **Mouse click/drag** → GT911 touch (with the same `7 px` slop and swipe gestures).
  - **Mouse wheel / Arrow keys / Enter** → Hall-effect trackball scroll, navigation, and `GPIO0` click.
  - **PC keyboard** → BlackBerry Q10 I2C keyboard input.
  - **Mock MeshCore Radio Engine** → Injects simulated LoRa RX/TX traffic, RSSI/SNR updates, incoming DMs, `@mentions`, and node adverts so you can verify zero-scroll-jump, lock screen badges, swipe-to-delete, and every screen interactively before touching hardware.
- `crates/metis-mesh-firmware` (`no_std` ESP32-S3 binary): Links `metis-mesh-core` + `metis-mesh-ui` with `esp-hal`, `embassy`, `mipidsi`, `lora-phy`, `embedded-sdmmc`, and the T-Deck Plus hardware drivers.

---

## 8. Implementation Order

1. **Workspace & Desktop Simulator First (`metis-mesh-core` + `metis-mesh-ui` + `metis-mesh-sim`):** Build the full `320×240` BlackBerry Q10 Lock Screen + Ripe Desktop shell, Quick Settings shade, Home KPI/Graph view, Horizontally Scrollable Dock & Swipe-Up Drawer, Channels/DMs (with left/right tab swipe + hold-swipe-left delete), Virtualized Contacts, and Map preview — runnable immediately in a live desktop window with simulated MeshCore traffic.
2. **ESP32-S3 HAL & Display Bring-Up (`metis-mesh-firmware`):** Scaffold `esp-hal` + `embassy` dual-core runtime, 8 MB PSRAM allocator, `GPIO10` power-rail sequencing, `GPIO42` 16-step backlight driver, shared `SPI2` async mutexes, `GPIO4` battery ADC, and `slint` software renderer glued to `mipidsi` (`ST7789`).
3. **Hardware Input Subsystem (`src/input/`):** Implement `mod.rs` (`InputEvent` channel), `trackball.rs` (dual-edge hall sensors, axis-locking, velocity curve, momentum, click-jitter guard), `gt911.rs` (polarity detection, `0x814E` clear, `7 px` slop, lift debounce), Q10 I2C keyboard (`0x55` + backlight commands), and `src/platform/slint_backend.rs`.
4. **Persistence & Audio:** Implement atomic flash/SD persistence for contacts, channels, messages, and settings, plus MAX98357A I2S alert chimes.
5. **MeshCore Radio & Protocol:** Integrate `lora-phy` (SX1262 + 1.8 V TCXO), MeshCore crypto/framing/routing, advert/discovery, region discovery & channel flood scopes, and Repeater Admin.
6. **Map Engine, GNSS & Utilities:** Build the PSRAM tile blitter + `.pack` (and optional PMTiles) SD reader, zoom/overzoom controls, MIA-M10Q/L76K GNSS + Skyplot + Offline City Locator, and Light Sleep power management. (The planned Wi-Fi Transfer server was dropped in favor of the BLE Contact Exchange app.)
