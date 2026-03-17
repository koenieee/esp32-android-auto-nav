# Pi Zero 2 W + WT32-SC01 Plus: Split Android Auto Head Unit

This branch splits the Android Auto head unit into two components:

## Architecture

```
Phone ──WiFi/BT──► Raspberry Pi Zero 2 W (pi-headunit)
                     ├─ android-auto crate (TLS, protobuf, all channels)
                     ├─ BT Classic wireless pairing
                     ├─ OpenH264 decode → RGB565
                     │
                   SPI bus (20 MHz)
                     │
                   WT32-SC01 Plus / ESP32-S3 (esp32-display)
                     ├─ SPI slave → ST7796 LCD (480×320)
                     └─ FT6336U touch → SPI slave → Pi
```

## Components

| Crate | Target | Description |
|-------|--------|-------------|
| `spi-protocol/` | `no_std` | Shared SPI wire protocol types |
| `pi-headunit/` | `aarch64-unknown-linux-gnu` | Pi Zero 2 W: Android Auto + SPI master |
| `esp32-display/` | `xtensa-esp32s3-espidf` | ESP32: SPI slave + display + touch |

The original standalone ESP32 head unit code remains in the root `src/` directory.

## Wiring

| Signal | Pi GPIO (BCM) | ESP32-S3 GPIO | Color suggestion |
|--------|--------------|---------------|------------------|
| SCLK   | GPIO 11      | GPIO 12       | Yellow |
| MOSI   | GPIO 10      | GPIO 11       | Green |
| MISO   | GPIO 9       | GPIO 13       | Blue |
| CS     | GPIO 8 (CE0) | GPIO 10       | Orange |
| READY  | GPIO 25      | GPIO 14       | White |
| GND    | GND          | GND           | Black |

## Building

### Pi headunit (on the Pi or cross-compile)

```bash
cd pi-headunit
cargo build --release
```

### ESP32 display client (requires ESP-IDF toolchain)

```bash
cd esp32-display
cargo build --release
espflash flash target/xtensa-esp32s3-espidf/release/esp32-display
```

## SPI Protocol

The Pi sends framed commands over SPI:

- **DisplayStrip**: 8-byte header + 38,400 bytes RGB565 (480×40 pixels)
- **FillColor**: 8-byte header with color value
- **PollTouch**: 8-byte header, ESP32 responds with touch state

At 20 MHz SPI, one strip takes ~15 ms, a full frame (8 strips) ~120 ms → ~8 fps.
Increase to 40 MHz for ~16 fps. The SPI clock can be tuned in `spi-protocol/src/lib.rs`.

## Key Advantages over Standalone ESP32

- **H.264 hardware decode** on Pi → 30 fps (vs 3-5 fps software decode on ESP32)
- **BT Classic** on Pi → proper wireless Android Auto pairing
- **USB host** on Pi → wired Android Auto also possible
- **512 MB RAM** → no memory constraints
- **Full Linux** → audio output, OTA updates, logging
