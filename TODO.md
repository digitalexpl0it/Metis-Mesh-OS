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
- [ ] Build out remaining All Apps screens in simulator:
  - [ ] **Mentions** inbox app
  - [ ] **Advertise** node broadcast app
  - [ ] **Signal** live RSSI/SNR diagnostics app
  - [ ] **Discover** nearby nodes/repeaters scanner app
  - [ ] **Spectrum** RF channel noise/waterfall analyzer app
  - [ ] **Terminal** MeshCore CLI / packet console app
  - [ ] **Airtime** duty-cycle & TX budget tracker app
  - [ ] **GPS** satellite status & fix view app
  - [ ] **Transfer** Wi-Fi HTTP upload server UI

## Phase 2: ESP32-S3 HAL & Display Bring-Up (`metis-mesh-firmware`)
- [ ] Scaffold `crates/metis-mesh-firmware` (`esp-hal` + `embassy` dual-core runtime)
- [ ] 8 MB PSRAM allocator & `GPIO10` (`BOARD_POWERON`) 100 ms power-rail sequencing
- [ ] `GPIO42` 16-step backlight pulse driver & `GPIO4` battery ADC (1:2 divider + EMA filter)
- [ ] Shared `SPI2` async mutexes + `mipidsi` (`ST7789`) DMA flush glued to Slint software renderer

## Phase 3: Hardware Input Subsystem
- [ ] Hall-effect trackball dual-edge capture, velocity curve, momentum, and click-jitter guard (`GPIO0`)
- [ ] GT911 capacitive touch driver (`0x814E` clear, `7 px` slop, lift debounce)
- [ ] BlackBerry Q10 I2C keyboard (`0x55`) + backlight policy (`OFF` / `ON` / `AUTO`)

## Phase 4: Persistence & Audio
- [ ] Atomic flash (`NVS`/littlefs) & microSD (`embedded-sdmmc`) persistence for settings, contacts, channels, messages, and battery history
- [ ] Export / Import encrypted backups to `/sd/backups/`
- [ ] MAX98357A I2S alert chimes & key-click audio

## Phase 5: MeshCore Radio & Protocol
- [ ] `lora-phy` SX1262 + 1.8 V TCXO integration
- [ ] `no_std` MeshCore packet framing, AES/Ed25519 crypto, routing, and region flood scopes
- [ ] Node adverts, auto-discovery, and repeater admin

## Phase 6: Map Engine, GNSS & Power Management
- [ ] PSRAM `.pack` / `.pmtiles` tile blitter from microSD
- [ ] MIA-M10Q / L76K GNSS NMEA parser & Offline City Locator (`cities.bin`)
- [ ] Wi-Fi Transfer local HTTP server & NVS-preserving HTTP OTA
- [ ] 80 MHz / 240 MHz clock scaling, light sleep, and SX1262 duty-cycle RX
