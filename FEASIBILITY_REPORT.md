# Feasibility Report: WT32-SC01 Plus + Raspberry Pi Zero 2 W Android Auto

## 1. Executive Summary

The proposed architecture **is feasible** but with a specific bottleneck: the SPI link bandwidth.

*   **Logic**: The Raspberry Pi Zero 2 W handles H.264 decoding (using hardware VideoCore IV), which solves the ESP32's primary weakness (slow software decoding).
*   **Bottleneck**: Streaming raw video from Pi to ESP32 over SPI is bandwidth-constrained.
*   **Result**: Expect **15-20 FPS** usable framerate, not a silky smooth 30/60 FPS. This is generally acceptable for automotive navigation and audio control.

## 2. Architecture Analysis

### The Bandwidth Challenge
The WT32-SC01 Plus screen resolution is **480x320**.
*   **Pixels per frame**: 480 × 320 = 153,600 pixels.
*   **Color depth**: 16-bit RGB565 (2 bytes/pixel).
*   **Data per frame**: 153,600 × 2 = **307.2 KB**.
*   **Required Throughput for 30 FPS**: 307.2 KB × 30 = **9.2 MB/s (73.7 Mbps)**.

### SPI Link Reality
*   **ESP32-S3 SPI Slave Limit**: Theoretically up to 80 MHz, but practically limited by signal integrity and wire length.
*   **Pi Zero 2 W SPI Master**: Can drive high frequencies, but reliable transmission over jumper wires typically tops out around **40-60 MHz**.
*   **Effective Throughput**: At 40 MHz SPI clock, ignoring overhead, max theoretical is 40 Mbps. Realistically, with protocol overhead (headers, ack), you will get **~30-35 Mbps**.

### Performance Projection
| SPI Clock | Max Possible FPS (Ideal) | Realistic FPS (with overhead) |
|-----------|--------------------------|-------------------------------|
| 20 MHz    | ~8 FPS                   | ~6-7 FPS                      |
| 40 MHz    | ~16 FPS                  | ~13-15 FPS                    |
| 60 MHz    | ~24 FPS                  | ~20 FPS (Signal integrity risk)|
| 80 MHz    | ~32 FPS                  | ~25 FPS (Very hard to stabilize)|

**Conclusion**: You will likely achieve **15-20 FPS** stable.

### Alternatives considered
*   **USB**: ESP32-S3 native USB is Full Speed (12 Mbps) only. **Too slow** (slower than SPI).
*   **WiFi (UDP)**: High latency, overhead. SPI is better for direct connection.
*   **Parallel (I80/8-bit)**: Would require 8 data pins + control pins. Theoretically 2-4x faster than SPI. Doable, but requires complex GPIO bit-banging or SMI (Secondary Memory Interface) on the Pi, which is poorly documented and hard to implement. **Stick to SPI for simplicity.**

## 3. OS Recommendation for Raspberry Pi Zero 2 W

To achieve "very fast" boot times (aiming for <10s to music/map), standard desktop OSs are too heavy.

### Recommendation 1: Buildroot (The "Pro" Choice)
*   **Boot Time**: **3-6 seconds**.
*   **Pros**: Absolute minimal image (kernel + init + your app). No background services. Read-only rootfs by default (unpluggable power safe).
*   **Cons**: Steep learning curve. You must compile the entire Linux distro from scratch.
*   **Verdict**: **Best for final product.**

### Recommendation 2: DietPi (The "Easy & Fast" Choice)
*   **Boot Time**: **15-20 seconds** (optimized).
*   **Pros**: Debian-based (easy to install packages), highly optimized, configuration tools included.
*   **Cons**: Slower than Buildroot.
*   **Verdict**: **Best for development.**

### Recommendation 3: Alpine Linux (The "Middle Ground")
*   **Boot Time**: **10-15 seconds**.
*   **Pros**: Runs from RAM (diskless mode), very resilient to power cuts.
*   **Cons**: Uses `musl` instead of `glibc`, which can cause compatibility issues with some pre-compiled binaries (though Rust binaries usually handle this well if compiled for `musl`).

## 4. Implementation Plan

1.  **Develop on Raspberry Pi OS Lite (64-bit)**: Easiest to debug, setup Rust, and get the SPI/Bluetooth stack working.
2.  **Optimize SPI**: Use short (<10cm) wires. Shielded if possible. Try 60MHz.
3.  **Migrate to Buildroot**: Once the application is stable, create a Buildroot configuration to generate a tiny, fast-booting image that launches your application immediately as `init`.

## 5. Summary
The architecture is **valid and recommended** over a standalone ESP32 for this use case because:
1.  **Hardware H.264 decoding** on Pi is essential for smooth video decoding.
2.  **Bluetooth Classic** on Pi enables proper wireless Android Auto pairing (ESP32-S3 lacks BT Classic).
3.  **Limitations**: The display update rate will be the main compromise (15-20 FPS), but this is a worthy trade-off for a working system compared to the 3-5 FPS software decoding on ESP32 alone.
