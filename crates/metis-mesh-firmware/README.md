# `metis-mesh-firmware` — ESP32-S3 (LILYGO T-Deck Plus)

Bare-metal `no_std` + `alloc` Rust firmware built on `esp-hal 0.23`, `embassy`, `mipidsi`, and `slint 1.19` (`renderer-software`).

## Current Hardware Status (Verified on T-Deck Plus)

- **Boot & Memory:** 8 MB Octal PSRAM (with bootloader MMU scratch-page cleanup), `72 KB` internal SRAM + `8 MB` PSRAM heaps, `QIO 80 MHz` flash.
- **Display & Power:** `GPIO10` (`BOARD_POWERON`) 100 ms rail sequencing, `40 MHz` DMA `SPI2` + `ST7789` (`320×240` landscape), `GPIO42` AW9364 16-step backlight pulse driver, `GPIO4` battery ADC (EMA filtered).
- **Trackball (`src/trackball.rs`):** 4 independent dual-edge Hall-sensor tasks (`GPIO15/3/2/1`) + debounced click (`GPIO0`), 3 s hold-to-unlock, spatial focus navigation with 3 s idle unselect, and roll-to-scroll on app screens and list ends (velocity curve, momentum, `80 ms` post-press step guard; shared logic in `metis-mesh-ui/src/scroll.rs`, pending hardware check).
- **Touch (`src/touch.rs`):** GT911 capacitive touch on shared `I2C0` (`SDA=GPIO18`, `SCL=GPIO8`, `100 kHz`, `BusCycles(20)` ~26 ms timeout), 9-clock bus recovery, `0x5D`/`0x14` probe, landscape mapping, and missed-lift / phantom-press watchdogs.
- **Keyboard (`src/keyboard.rs`):** BlackBerry Q10 I2C keyboard (`0x55`) polled on the same `I2C0` task with C3 boot-settle retries, ASCII/control key dispatch to Slint, and Quick Settings `AUTO` / `ON` / `OFF` backlight policy.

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
