# Buildroot for Pi Head Unit

This directory contains a [Buildroot](https://buildroot.org/) `external tree` for building a custom Linux image for the Raspberry Pi Zero 2 W head unit.

## Prerequisites

You need a Linux machine (or WSL2) with standard build tools (gcc, make, etc.).

## How to Build

### Option A: Using Docker (Recommended)

This ensures you have all dependencies without installing them on your host.

1. **Run the wrapper script:**
   ```bash
   ./build_with_docker.sh
   ```
   This will build the Docker image and run the build inside it. The output will be in `buildroot/output/images/sdcard.img`.

### Option B: Native Build

1. **Clone Buildroot:**
   ```bash
   git clone https://git.buildroot.net/buildroot
   cd buildroot
   # Use a recent stable branch
   git checkout 2024.02.x
   ```

2. **Configure:**
   Point `BR2_EXTERNAL` to this directory.
   ```bash
   make BR2_EXTERNAL=../buildroot-external pi_headunit_defconfig
   ```

3. **Build:**
   ```bash
   make
   ```
   This will take a long time (hours) as it cross-compiles the toolchain, kernel, and all packages including Rust and the head unit application.

4. **Flash:**
   The output image will be in `output/images/sdcard.img`. Flash it to an SD card:
   ```bash
   dd if=output/images/sdcard.img of=/dev/sdX bs=4M status=progress
   ```

## Connectivity

- **Bluetooth**: BlueZ 5 is included.
- **WiFi**: NetworkManager and wpa_supplicant are included for handling P2P/AP connections.
- **Application**: The `pi-headunit` binary runs automatically on boot via `/etc/init.d/S99piheadunit`.
