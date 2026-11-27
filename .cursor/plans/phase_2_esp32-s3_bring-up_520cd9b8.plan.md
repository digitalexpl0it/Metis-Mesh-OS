---
name: Phase 2 ESP32-S3 Bring-Up
overview: Install the ESP32-S3 Xtensa Rust toolchain, upgrade metis-mesh-firmware to shared async DMA SPI2 + live battery ADC, and flash the Slint UI onto a physical LILYGO T-Deck Plus over USB-C.
todos:
  - id: install-toolchain
    content: Install espup (Xtensa ESP32-S3 toolchain) and espflash, then verify T-Deck Plus USB-C detection
    status: pending
  - id: compile-firmware
    content: Compile crates/metis-mesh-firmware for xtensa-esp32s3-none-elf and resolve any no_std or esp-hal API mismatches
    status: pending
  - id: wire-adc-dma-spi
    content: Wire GPIO4 battery ADC task and shared SPI2 DMA bus with Aw9364Backlight callback in main.rs and display.rs
    status: pending
  - id: flash-verify-tdeck
    content: Flash metis-mesh-firmware to the LILYGO T-Deck Plus, verify ST7789 display output and serial logs, and update TODO.md
    status: pending
isProject: false
---

# Phase 2: ESP32-S3 HAL & Display Bring-Up

## Goal
Bring up `metis-mesh-firmware` on a physical **LILYGO T-Deck Plus (`ESP32-S3FN16R8`)** with 8 MB PSRAM, `GPIO10` power-rail sequencing, `GPIO42` 16-step backlight control, live `GPIO4` battery ADC, and a shared `SPI2` DMA bus driving the `ST7789` (`320x240`) display via Slint's `MinimalSoftwareWindow`.

## Architecture

```mermaid
flowchart TD
    Boot["Boot: GPIO10 HIGH + 100ms delay"] --> Heaps["SRAM + 8MB PSRAM Allocator"]
    Heaps --> SpiBus["Shared SPI2 Bus (40MHz DMA)"]
    SpiBus --> LcdDev["ST7789 LCD (CS GPIO12, DC GPIO11)"]
    SpiBus --> LoraCs["SX1262 LoRa (CS GPIO9 idle HIGH)"]
    SpiBus --> SdCs["microSD (CS GPIO39 idle HIGH)"]
    Heaps --> Bl["AW9364 Backlight (GPIO42 pulse)"]
    Heaps --> Adc["Battery ADC Task (GPIO4 1:2 + EMA)"]
    Adc --> SlintUi["Slint MinimalSoftwareWindow"]
    SlintUi -->|"Rgb565 scanline flush"| LcdDev
```

## Implementation Steps

### 1. Toolchain & Flasher Setup
- Install `espup` and run `espup install` to provision the `esp` Xtensa toolchain (`xtensa-esp32s3-none-elf`), then source `~/export-esp.sh`.
- Install `espflash` (`cargo install espflash`) and verify USB-C Serial/JTAG detection (`espflash board-info`) with the T-Deck Plus connected.

### 2. First Clean On-Target Build (`crates/metis-mesh-firmware`)
- Verify [crates/metis-mesh-firmware/Cargo.toml](crates/metis-mesh-firmware/Cargo.toml) and [crates/metis-mesh-firmware/.cargo/config.toml](crates/metis-mesh-firmware/.cargo/config.toml) compile cleanly for `xtensa-esp32s3-none-elf` with `SLINT_EMBED_RESOURCES=embed-for-software-renderer`.
- Align `esp-hal` / `esp-hal-embassy` / `esp-alloc` API versions if any compiler mismatches appear on the installed `esp` toolchain, and verify `metis-mesh-core` + `metis-mesh-ui` compile cleanly under `no_std` + `alloc`.

### 3. Hardware Bring-Up Upgrades
- **Battery ADC (`GPIO4`):** Wire `esp_hal::analog::adc::Adc` in [crates/metis-mesh-firmware/src/main.rs](crates/metis-mesh-firmware/src/main.rs) into an Embassy background task feeding `BatteryMonitor::update()` in [crates/metis-mesh-firmware/src/board.rs](crates/metis-mesh-firmware/src/board.rs), updating `MetisMeshWindow`'s `battery_pct` every 5 seconds.
- **Shared `SPI2` Bus + DMA:** Upgrade `SPI2` in [crates/metis-mesh-firmware/src/main.rs](crates/metis-mesh-firmware/src/main.rs) from `ExclusiveDevice` to a shared `SpiBus` behind `embassy_sync::mutex::Mutex` + DMA channel (`DmaTxBuf`/`DmaRxBuf` in internal SRAM) so `ST7789`, `SX1262` (`GPIO9`), and `microSD` (`GPIO39`) can safely share `SPI2` in later phases.
- **Display Flush & Backlight Hook:** Connect `MetisMeshWindow`'s brightness slider callback to `Aw9364Backlight::set_level()` (`GPIO42`), and optimize `DisplayLineBuffer` in [crates/metis-mesh-firmware/src/display.rs](crates/metis-mesh-firmware/src/display.rs) for fast `Rgb565` dirty-rectangle pushes.

### 4. Flash & Verify on T-Deck Plus
- Run `cargo run --release` inside `crates/metis-mesh-firmware` to flash over USB-C and monitor `esp-println` JTAG logs.
- Confirm on hardware:
  - Boot log shows `BOARD_POWERON enabled`, PSRAM heap initialized, and `ST7789 320x240 initialized`.
  - Screen lights up cleanly in landscape (`320x240`), colors are not inverted/swapped, and the Q10 Lock Screen renders crisply.
  - Battery percentage updates from live `GPIO4` ADC readings.
- Check off completed Phase 2 items in [TODO.md](TODO.md).
