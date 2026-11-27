# `metis-mesh-firmware` — ESP32-S3 (LILYGO T-Deck Plus)

Bare-metal `no_std` + `alloc` Rust firmware built on `esp-hal`, `embassy`, `mipidsi`, and `slint` (`renderer-software`).

## Prerequisites (One-Time Setup)

1. Install the Xtensa Rust toolchain for ESP32-S3:
   ```bash
   cargo install espup
   espup install
   . ~/export-esp.sh
   ```
2. Install `espflash`:
   ```bash
   cargo install espflash
   ```

## Build & Flash to LILYGO T-Deck Plus

```bash
cd crates/metis-mesh-firmware
cargo run --release
```

Connect the T-Deck Plus over USB-C (native USB Serial/JTAG on `GPIO19`/`GPIO20`). `espflash` will flash the binary and open the serial monitor automatically.
