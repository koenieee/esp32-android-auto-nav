//! H.264 software decoder using Espressif's esp_h264 component (v1.3.0).
//!
//! Decodes H.264 NAL units from Android Auto's video channel into
//! RGB565 framebuffer data suitable for the ST7796 display.
//!
//! Pipeline: H.264 NAL → esp_h264 SW decoder → I420 (YUV) → downscale → RGB565
//!
//! Performance on ESP32-S3R8 (SW decoder, from Espressif benchmarks):
//!   640×480 → ~9 fps (mono task) / ~11 fps (dual task)
//!   320×192 → ~23 fps (mono task) / ~27 fps (dual task)
//!
//! Android Auto sends 800×480 minimum, so we decode and downscale to
//! fit the 480×320 display.
//!
//! # FFI bindings
//!
//! The `esp_h264` component is a C library registered in the Espressif IDF
//! Component Registry (espressif/esp_h264 v1.3.0). Because it is a C
//! component — not a Rust crate — we cannot use `extern crate`. Instead,
//! `esp-idf-sys` generates bindgen Rust FFI declarations from
//! `src/esp_h264_bindings.h` which includes `esp_h264_dec_sw.h`.
//!
//! The generated symbols live in the `esp_idf_sys` crate root after the
//! component is linked into the final firmware binary.

use anyhow::{bail, Context, Result};

// ---------------------------------------------------------------------------
// Manual FFI bindings for espressif/esp_h264 v1.3.0
//
// The component is a C library (not a Rust crate), compiled as part of the
// ESP-IDF build via the IDF Component Manager.  We declare the C types and
// function prototypes here manually so the code compiles regardless of
// whether bindgen has run yet.  The linker resolves the symbols from the
// static library produced when the component is compiled.
//
// Struct layouts verified against:
//   esp_h264/interface/include/esp_h264_types.h
//   esp_h264/interface/include/esp_h264_dec.h
//   esp_h264/sw/include/esp_h264_dec_sw.h
// ---------------------------------------------------------------------------
mod ffi {
    // Error codes (esp_h264_err_t)
    pub const ESP_H264_ERR_OK: i32 = 0;

    // I420 pixel format — ESP_H264_4CC('Y','U','1','2') = 0x32315559
    pub const ESP_H264_RAW_FMT_I420: u32 =
        ('Y' as u32) | (('U' as u32) << 8) | (('1' as u32) << 16) | (('2' as u32) << 24);

    // esp_h264_dec_handle_t: opaque pointer to the decoder vtable struct
    pub type EspH264DecHandle = *mut core::ffi::c_void;

    // esp_h264_pkt_t: data buffer + length
    #[repr(C)]
    pub struct EspH264Pkt {
        pub buffer: *mut u8,
        pub len: u32,
    }

    // esp_h264_dec_cfg_t / esp_h264_dec_cfg_sw_t (identical types)
    #[repr(C)]
    pub struct EspH264DecCfg {
        pub pic_type: u32, // esp_h264_raw_format_t enum value
    }

    // esp_h264_dec_in_frame_t
    #[repr(C)]
    pub struct EspH264DecInFrame {
        pub raw_data: EspH264Pkt, // encoded input data
        pub consume: u32,         // bytes consumed on return
        pub dts: u32,
        pub pts: u32,
    }

    // esp_h264_dec_out_frame_t
    #[repr(C)]
    pub struct EspH264DecOutFrame {
        pub frame_type: i32, // esp_h264_frame_type_t (-1=invalid, 0=IDR, 1=I, 2=P)
        pub outbuf: *mut u8, // decoded I420 data (component-owned, valid until next call)
        pub out_size: u32,   // 0 for SPS/PPS/SEI, non-zero for image frames
        pub dts: u32,
        pub pts: u32,
    }

    #[allow(dead_code)]
    extern "C" {
        /// Create a new software H.264 decoder instance.
        /// Must be followed by `esp_h264_dec_open` before use.
        pub fn esp_h264_dec_sw_new(
            cfg: *const EspH264DecCfg,
            out_dec: *mut EspH264DecHandle,
        ) -> i32;

        /// Initialise the decoder (allocates internal buffers).
        pub fn esp_h264_dec_open(dec: EspH264DecHandle) -> i32;

        /// Decode one NAL unit.
        /// `in_frame.consume` is set to the number of bytes consumed.
        /// `out_frame.outbuf` / `out_frame.out_size` are set when a full
        /// image frame is ready; `out_size == 0` for SPS/PPS/SEI.
        pub fn esp_h264_dec_process(
            dec: EspH264DecHandle,
            in_frame: *mut EspH264DecInFrame,
            out_frame: *mut EspH264DecOutFrame,
        ) -> i32;

        /// Flush and uninitialise the decoder.
        pub fn esp_h264_dec_close(dec: EspH264DecHandle) -> i32;

        /// Free the decoder instance.
        pub fn esp_h264_dec_del(dec: EspH264DecHandle) -> i32;
    }
}

/// Display dimensions (WT32-SC01 Plus: ST7796 480×320)
pub const DISPLAY_WIDTH: u32 = 480;
pub const DISPLAY_HEIGHT: u32 = 320;

/// Configuration for the video decoder.
#[derive(Debug, Clone)]
pub struct DecoderConfig {
    /// Source width from Android Auto (e.g., 800)
    pub source_width: u32,
    /// Source height from Android Auto (e.g., 480)
    pub source_height: u32,
    /// Target width for display output
    pub target_width: u32,
    /// Target height for display output
    pub target_height: u32,
}

impl Default for DecoderConfig {
    fn default() -> Self {
        Self {
            source_width: 800,
            source_height: 480,
            target_width: DISPLAY_WIDTH,
            target_height: DISPLAY_HEIGHT,
        }
    }
}

/// H.264 decoder backed by the espressif/esp_h264 C component (v1.3.0).
///
/// Lifecycle: `new()` creates and opens the decoder once.
/// Each `decode_into()` call feeds one NAL unit and writes the decoded
/// RGB565 frame directly into a caller-provided buffer (e.g. a VideoFrame).
/// SPS/PPS/SEI NALs return `Ok(false)` — that is normal at stream start.
///
/// The decoder's output I420 buffer is managed internally by the C library.
/// No intermediate RGB565 buffer is allocated — the caller owns the output.
pub struct H264Decoder {
    config: DecoderConfig,
    /// esp_h264 decoder handle (opaque C pointer)
    handle: ffi::EspH264DecHandle,
    /// Total frames that produced image output
    frames_decoded: u64,
    /// Bytes of H.264 data received (for the periodic log in session.rs)
    total_bytes_fed: usize,
}

impl H264Decoder {
    /// Create and open a new software H.264 decoder.
    ///
    /// Calls `esp_h264_dec_sw_new` + `esp_h264_dec_open`.  No RGB565
    /// buffer is allocated — the caller provides the output buffer
    /// via `decode_into()`.
    pub fn new(config: DecoderConfig) -> Result<Self> {
        let cfg = ffi::EspH264DecCfg {
            pic_type: ffi::ESP_H264_RAW_FMT_I420,
        };
        let mut handle: ffi::EspH264DecHandle = core::ptr::null_mut();

        let ret = unsafe { ffi::esp_h264_dec_sw_new(&cfg, &mut handle) };
        if ret != ffi::ESP_H264_ERR_OK {
            bail!("esp_h264_dec_sw_new failed: err={}", ret);
        }

        let ret = unsafe { ffi::esp_h264_dec_open(handle) };
        if ret != ffi::ESP_H264_ERR_OK {
            unsafe { ffi::esp_h264_dec_del(handle); }
            bail!("esp_h264_dec_open failed: err={}", ret);
        }

        let free_psram = unsafe {
            esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM)
        };
        log::info!(
            "H.264 decoder ready: {}×{} → {}×{}, {} KB PSRAM free",
            config.source_width, config.source_height,
            config.target_width, config.target_height,
            free_psram / 1024,
        );

        Ok(Self {
            config,
            handle,
            frames_decoded: 0,
            total_bytes_fed: 0,
        })
    }

    /// Feed one H.264 NAL unit and decode directly into the caller's buffer.
    ///
    /// Returns `Ok(true)` when an image frame was decoded (IDR or P).
    /// Returns `Ok(false)` for SPS / PPS / SEI NALs — this is expected and
    /// normal at the start of a stream.
    ///
    /// The `rgb565_out` buffer must be at least `target_width * target_height`
    /// pixels. This avoids allocating an intermediate 300KB PSRAM buffer.
    pub fn decode_into(&mut self, h264_data: &[u8], rgb565_out: &mut [u16]) -> Result<bool> {
        self.total_bytes_fed += h264_data.len();

        let mut in_frame = ffi::EspH264DecInFrame {
            raw_data: ffi::EspH264Pkt {
                buffer: h264_data.as_ptr() as *mut u8,
                len: h264_data.len() as u32,
            },
            consume: 0,
            dts: 0,
            pts: 0,
        };
        let mut out_frame = ffi::EspH264DecOutFrame {
            frame_type: -1,
            outbuf: core::ptr::null_mut(),
            out_size: 0,
            dts: 0,
            pts: 0,
        };

        let ret = unsafe {
            ffi::esp_h264_dec_process(self.handle, &mut in_frame, &mut out_frame)
        };
        if ret != ffi::ESP_H264_ERR_OK {
            log::warn!("esp_h264_dec_process error: {}", ret);
            return Ok(false);
        }

        // SPS / PPS / SEI — no image data, completely normal
        if out_frame.out_size == 0 || out_frame.outbuf.is_null() {
            return Ok(false);
        }

        // outbuf points to component-owned I420 data, valid until next call
        let i420 = unsafe {
            core::slice::from_raw_parts(out_frame.outbuf, out_frame.out_size as usize)
        };

        // If caller passed an empty buffer (discard mode), skip conversion
        if rgb565_out.is_empty() {
            self.frames_decoded += 1;
            return Ok(true);
        }

        i420_to_rgb565_downscale(
            i420,
            self.config.source_width,
            self.config.source_height,
            rgb565_out,
            self.config.target_width,
            self.config.target_height,
        );

        self.frames_decoded += 1;
        if self.frames_decoded % 30 == 1 {
            let free_psram = unsafe {
                esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM)
            };
            let free_internal = unsafe {
                esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_INTERNAL)
            };
            log::info!(
                "🎬 Frame #{} decoded ({}×{} I420 → {}×{} RGB565, {} KB fed, PSRAM {}KB free, DRAM {}KB free)",
                self.frames_decoded,
                self.config.source_width, self.config.source_height,
                self.config.target_width, self.config.target_height,
                self.total_bytes_fed / 1024,
                free_psram / 1024,
                free_internal / 1024,
            );
        }

        Ok(true)
    }

    /// Decode one H.264 NAL unit and return a pointer to the raw I420 output.
    ///
    /// Returns `Ok(Some((ptr, len)))` when an image frame was decoded.
    /// Returns `Ok(None)` for SPS / PPS / SEI NALs.
    ///
    /// # Safety contract
    /// The returned pointer is component-owned and valid ONLY until the next
    /// `decode_raw` / `decode_into` call. The caller must consume the data
    /// before calling any other decode method.
    pub fn decode_raw(&mut self, h264_data: &[u8]) -> Result<Option<(*const u8, usize)>> {
        self.total_bytes_fed += h264_data.len();

        let mut in_frame = ffi::EspH264DecInFrame {
            raw_data: ffi::EspH264Pkt {
                buffer: h264_data.as_ptr() as *mut u8,
                len: h264_data.len() as u32,
            },
            consume: 0,
            dts: 0,
            pts: 0,
        };
        let mut out_frame = ffi::EspH264DecOutFrame {
            frame_type: -1,
            outbuf: core::ptr::null_mut(),
            out_size: 0,
            dts: 0,
            pts: 0,
        };

        let ret = unsafe {
            ffi::esp_h264_dec_process(self.handle, &mut in_frame, &mut out_frame)
        };
        if ret != ffi::ESP_H264_ERR_OK {
            log::warn!("esp_h264_dec_process error: {}", ret);
            return Ok(None);
        }

        if out_frame.out_size == 0 || out_frame.outbuf.is_null() {
            return Ok(None);
        }

        self.frames_decoded += 1;
        Ok(Some((out_frame.outbuf as *const u8, out_frame.out_size as usize)))
    }

    /// Total image frames decoded successfully.
    pub fn frames_decoded(&self) -> u64 { self.frames_decoded }

    /// Total bytes of H.264 data fed so far (used for logging in session.rs).
    pub fn nal_len(&self) -> usize { self.total_bytes_fed }

    /// Source video dimensions (what Android Auto sends).
    pub fn source_width(&self) -> u32 { self.config.source_width }
    pub fn source_height(&self) -> u32 { self.config.source_height }

    /// Output framebuffer dimensions (width, height).
    pub fn output_dimensions(&self) -> (u32, u32) {
        (self.config.target_width, self.config.target_height)
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                ffi::esp_h264_dec_close(self.handle);
                ffi::esp_h264_dec_del(self.handle);
            }
        }
        log::info!("H.264 decoder closed after {} frames", self.frames_decoded);
    }
}

// ---------------------------------------------------------------------------
// I420 → RGB565 conversion with nearest-neighbor downscaling
// ---------------------------------------------------------------------------

// YUV→RGB565 lookup tables.  Precomputed once, reused every frame.
// These replace per-pixel multiply + clamp with a single table lookup.
//
// For each of the 256 possible Y/U/V byte values, we precompute the
// partial contribution to R, G, B scaled to 16-bit fixed-point.
// At conversion time:  r = Y_R[y] + V_R[v]  (then clamp and shift)
//
// Table sizes: 4 tables × 256 entries × 4 bytes = 4 KB total.

use std::sync::OnceLock;

struct YuvLut {
    y_r: [i16; 256],   // Y contribution to R (and B) — just Y itself
    v_r: [i16; 256],   // V contribution to R:  1.370705 * (V-128)
    uv_g: [i16; 512],  // combined U+V contribution to G (indexed by u*256+v would be huge)
    u_b: [i16; 256],   // U contribution to B:  1.732446 * (U-128)
    // For G we precompute per-UV pair: -0.698001*(V-128) - 0.337633*(U-128)
    // But that's 64K entries. Instead store components separately:
    v_g: [i16; 256],   // V contribution to G: -0.698001 * (V-128)
    u_g: [i16; 256],   // U contribution to G: -0.337633 * (U-128)
}

static YUV_LUT: OnceLock<YuvLut> = OnceLock::new();

fn get_yuv_lut() -> &'static YuvLut {
    YUV_LUT.get_or_init(|| {
        let mut lut = YuvLut {
            y_r: [0; 256],
            v_r: [0; 256],
            uv_g: [0; 512],  // unused, kept for alignment
            u_b: [0; 256],
            v_g: [0; 256],
            u_g: [0; 256],
        };
        for i in 0..256 {
            lut.y_r[i] = i as i16;
            let v = i as i16 - 128;
            let u = i as i16 - 128;
            lut.v_r[i] = ((351 * v as i32) >> 8) as i16;
            lut.v_g[i] = ((179 * v as i32) >> 8) as i16;  // positive; subtracted later
            lut.u_g[i] = ((86 * u as i32) >> 8) as i16;   // positive; subtracted later
            lut.u_b[i] = ((443 * u as i32) >> 8) as i16;
        }
        lut
    })
}

/// Clamp to [0,255] without branching, then return as u16.
#[inline(always)]
fn clamp8(v: i16) -> u16 {
    v.max(0).min(255) as u16
}

/// Convert I420 (YUV 4:2:0 planar) to RGB565 with nearest-neighbor downscaling.
///
/// Optimized for ESP32-S3: uses precomputed LUTs, processes 2 pixels per UV pair
/// when possible, and minimizes cache pressure by scanning linearly.
pub fn i420_to_rgb565_downscale(
    i420: &[u8],
    src_w: u32,
    src_h: u32,
    rgb565: &mut [u16],
    dst_w: u32,
    dst_h: u32,
) {
    let lut = get_yuv_lut();
    let y_plane = &i420[..(src_w * src_h) as usize];
    let u_offset = (src_w * src_h) as usize;
    let v_offset = u_offset + (src_w * src_h / 4) as usize;
    let u_plane = &i420[u_offset..v_offset];
    let v_plane = &i420[v_offset..];
    let uv_stride = (src_w / 2) as usize;

    // Precompute horizontal and vertical mapping tables
    let x_map: Vec<u32> = (0..dst_w)
        .map(|dx| dx * src_w / dst_w)
        .collect();
    let y_map: Vec<u32> = (0..dst_h)
        .map(|dy| dy * src_h / dst_h)
        .collect();

    for dy in 0..dst_h as usize {
        let src_y = y_map[dy] as usize;
        let dst_off = dy * dst_w as usize;
        let y_off = src_y * src_w as usize;
        let uv_row = src_y / 2;
        let uv_off = uv_row * uv_stride;

        for dx in 0..dst_w as usize {
            let src_x = x_map[dx] as usize;
            let uv_x = src_x / 2;

            let y_val = lut.y_r[y_plane[y_off + src_x] as usize];
            let u_idx = u_plane[uv_off + uv_x] as usize;
            let v_idx = v_plane[uv_off + uv_x] as usize;

            let r = clamp8(y_val + lut.v_r[v_idx]);
            let g = clamp8(y_val - lut.v_g[v_idx] - lut.u_g[u_idx]);
            let b = clamp8(y_val + lut.u_b[u_idx]);

            rgb565[dst_off + dx] = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
        }
    }
}

/// Convert I420 to RGB565 without scaling (1:1 copy).
/// Use when source and target have the same dimensions.
pub fn i420_to_rgb565(
    i420: &[u8],
    width: u32,
    height: u32,
    rgb565: &mut [u16],
) {
    i420_to_rgb565_downscale(i420, width, height, rgb565, width, height);
}

/// Convert a horizontal strip of I420 to RGB565 with nearest-neighbor downscaling.
///
/// Only processes output rows `[dst_y_start .. dst_y_start + strip_h)` and writes
/// them into `out[0 .. dst_w * strip_h]`.  Designed for direct-to-DMA conversion:
/// the caller provides an SRAM DMA staging buffer as `out`, so no PSRAM intermediate
/// is needed.
///
/// Uses unsafe pointer arithmetic + `get_unchecked` to eliminate bounds checks
/// in the hot inner loop — measurably faster on ESP32-S3.
pub fn i420_to_rgb565_strip(
    i420: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst_y_start: u32,
    strip_h: u32,
    out: &mut [u16],
) {
    let lut = get_yuv_lut();
    let src_pixels = (src_w * src_h) as usize;
    let y_plane = i420.as_ptr();
    let u_plane = unsafe { y_plane.add(src_pixels) };
    let v_plane = unsafe { u_plane.add(src_pixels / 4) };
    let uv_stride = (src_w / 2) as usize;
    let dst_w_us = dst_w as usize;

    // Precompute horizontal source-x mapping on stack (max 480 for our display)
    let mut x_map = [0u16; 480];
    for dx in 0..dst_w_us.min(480) {
        x_map[dx] = (dx as u32 * src_w / dst_w) as u16;
    }

    for dy_local in 0..strip_h as usize {
        let dy = dst_y_start as usize + dy_local;
        if dy >= dst_h as usize {
            break;
        }

        let src_y = (dy as u32 * src_h / dst_h) as usize;
        let y_row = unsafe { y_plane.add(src_y * src_w as usize) };
        let uv_row_off = (src_y / 2) * uv_stride;
        let u_row = unsafe { u_plane.add(uv_row_off) };
        let v_row = unsafe { v_plane.add(uv_row_off) };
        let out_off = dy_local * dst_w_us;

        // Process 2 pixels per iteration — adjacent pixels often share
        // the same UV values, and this halves loop overhead.
        let mut dx = 0usize;
        let dst_w_pairs = dst_w_us & !1; // round down to even
        while dx < dst_w_pairs {
            unsafe {
                let src_x0 = *x_map.get_unchecked(dx) as usize;
                let src_x1 = *x_map.get_unchecked(dx + 1) as usize;
                let uv_x0 = src_x0 >> 1;
                let uv_x1 = src_x1 >> 1;

                // Pixel 0
                let y_val0 = *lut.y_r.get_unchecked(*y_row.add(src_x0) as usize);
                let u_idx0 = *u_row.add(uv_x0) as usize;
                let v_idx0 = *v_row.add(uv_x0) as usize;
                let r0 = clamp8(y_val0 + *lut.v_r.get_unchecked(v_idx0));
                let g0 = clamp8(y_val0 - *lut.v_g.get_unchecked(v_idx0) - *lut.u_g.get_unchecked(u_idx0));
                let b0 = clamp8(y_val0 + *lut.u_b.get_unchecked(u_idx0));
                *out.get_unchecked_mut(out_off + dx) = ((r0 >> 3) << 11) | ((g0 >> 2) << 5) | (b0 >> 3);

                // Pixel 1
                let y_val1 = *lut.y_r.get_unchecked(*y_row.add(src_x1) as usize);
                let u_idx1 = *u_row.add(uv_x1) as usize;
                let v_idx1 = *v_row.add(uv_x1) as usize;
                let r1 = clamp8(y_val1 + *lut.v_r.get_unchecked(v_idx1));
                let g1 = clamp8(y_val1 - *lut.v_g.get_unchecked(v_idx1) - *lut.u_g.get_unchecked(u_idx1));
                let b1 = clamp8(y_val1 + *lut.u_b.get_unchecked(u_idx1));
                *out.get_unchecked_mut(out_off + dx + 1) = ((r1 >> 3) << 11) | ((g1 >> 2) << 5) | (b1 >> 3);
            }
            dx += 2;
        }
        // Handle odd last pixel if display width is odd
        if dx < dst_w_us {
            unsafe {
                let src_x = *x_map.get_unchecked(dx) as usize;
                let uv_x = src_x >> 1;
                let y_val = *lut.y_r.get_unchecked(*y_row.add(src_x) as usize);
                let u_idx = *u_row.add(uv_x) as usize;
                let v_idx = *v_row.add(uv_x) as usize;
                let r = clamp8(y_val + *lut.v_r.get_unchecked(v_idx));
                let g = clamp8(y_val - *lut.v_g.get_unchecked(v_idx) - *lut.u_g.get_unchecked(u_idx));
                let b = clamp8(y_val + *lut.u_b.get_unchecked(u_idx));
                *out.get_unchecked_mut(out_off + dx) = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Bilinear downscaling (higher quality, more CPU)
// ---------------------------------------------------------------------------

/// Convert I420 to RGB565 with bilinear interpolation downscaling.
/// Higher quality than nearest-neighbor but ~4× slower.
/// Use only if the ESP32-S3 has enough headroom.
pub fn i420_to_rgb565_bilinear(
    i420: &[u8],
    src_w: u32,
    src_h: u32,
    rgb565: &mut [u16],
    dst_w: u32,
    dst_h: u32,
) {
    let y_plane = &i420[..(src_w * src_h) as usize];
    let u_offset = (src_w * src_h) as usize;
    let v_offset = u_offset + (src_w * src_h / 4) as usize;
    let u_plane = &i420[u_offset..v_offset];
    let v_plane = &i420[v_offset..];
    let uv_stride = (src_w / 2) as usize;
    let src_stride = src_w as usize;

    for dy in 0..dst_h {
        // Fixed-point source Y coordinate (8-bit fractional)
        let src_y_fp = (dy * ((src_h - 1) << 8)) / dst_h.max(1);
        let src_y_int = (src_y_fp >> 8) as usize;
        let src_y_frac = (src_y_fp & 0xFF) as u32;
        let src_y_next = (src_y_int + 1).min(src_h as usize - 1);

        let dst_row = (dy * dst_w) as usize;

        for dx in 0..dst_w {
            let src_x_fp = (dx * ((src_w - 1) << 8)) / dst_w.max(1);
            let src_x_int = (src_x_fp >> 8) as usize;
            let src_x_frac = (src_x_fp & 0xFF) as u32;
            let src_x_next = (src_x_int + 1).min(src_w as usize - 1);

            // Bilinear interpolation on Y plane
            let y00 = y_plane[src_y_int * src_stride + src_x_int] as u32;
            let y10 = y_plane[src_y_int * src_stride + src_x_next] as u32;
            let y01 = y_plane[src_y_next * src_stride + src_x_int] as u32;
            let y11 = y_plane[src_y_next * src_stride + src_x_next] as u32;

            let y_top = y00 * (256 - src_x_frac) + y10 * src_x_frac;
            let y_bot = y01 * (256 - src_x_frac) + y11 * src_x_frac;
            let y_val = ((y_top * (256 - src_y_frac) + y_bot * src_y_frac + 32768) >> 16) as i32;

            // UV at half resolution — nearest neighbor is fine for chroma
            let uv_x = src_x_int / 2;
            let uv_y = src_y_int / 2;
            let u_val = u_plane[uv_y * uv_stride + uv_x] as i32 - 128;
            let v_val = v_plane[uv_y * uv_stride + uv_x] as i32 - 128;

            // YUV → RGB (BT.601)
            let r = (y_val + ((351 * v_val) >> 8)).clamp(0, 255) as u16;
            let g = (y_val - ((179 * v_val + 86 * u_val) >> 8)).clamp(0, 255) as u16;
            let b = (y_val + ((443 * u_val) >> 8)).clamp(0, 255) as u16;

            rgb565[dst_row + dx as usize] =
                ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
        }
    }
}

/// Convert a horizontal strip of I420 to RGB565 using center-crop (no scaling).
///
/// Extracts the center `dst_w × dst_h` region from the `src_w × src_h` frame.
/// Each I420 pixel is converted 1:1 to RGB565 — no bilinear/nearest-neighbor
/// interpolation, no scaling math. This is ~40% faster than the downscale path
/// because the inner loop is a simple sequential read with no x_map lookup.
///
/// `dst_y_start` / `strip_h`: which output rows to produce (for strip-based DMA).
/// `out`: DMA staging buffer, must hold `dst_w * strip_h` u16 entries.
#[cfg(feature = "crop-video")]
pub fn i420_to_rgb565_strip_crop(
    i420: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst_y_start: u32,
    strip_h: u32,
    out: &mut [u16],
) {
    let lut = get_yuv_lut();
    let src_pixels = (src_w * src_h) as usize;
    let y_plane = i420.as_ptr();
    let u_plane = unsafe { y_plane.add(src_pixels) };
    let v_plane = unsafe { u_plane.add(src_pixels / 4) };
    let uv_stride = (src_w / 2) as usize;
    let dst_w_us = dst_w as usize;

    // Crop offsets: center the dst region within the src frame
    let crop_x = ((src_w - dst_w) / 2) as usize;
    let crop_y = ((src_h - dst_h) / 2) as usize;

    for dy_local in 0..strip_h as usize {
        let dy = dst_y_start as usize + dy_local;
        if dy >= dst_h as usize {
            break;
        }

        let src_y = crop_y + dy;
        let y_row = unsafe { y_plane.add(src_y * src_w as usize + crop_x) };
        let uv_row_off = (src_y / 2) * uv_stride + crop_x / 2;
        let u_row = unsafe { u_plane.add(uv_row_off) };
        let v_row = unsafe { v_plane.add(uv_row_off) };
        let out_off = dy_local * dst_w_us;

        // 1:1 pixel copy — no scaling, just YUV→RGB565 conversion.
        // Process 2 pixels at a time (share UV for adjacent pixel pairs).
        let mut dx = 0usize;
        let dst_w_pairs = dst_w_us & !1;
        while dx < dst_w_pairs {
            unsafe {
                let uv_x0 = dx >> 1;
                let uv_x1 = (dx + 1) >> 1;

                let y_val0 = *lut.y_r.get_unchecked(*y_row.add(dx) as usize);
                let u_idx0 = *u_row.add(uv_x0) as usize;
                let v_idx0 = *v_row.add(uv_x0) as usize;
                let r0 = clamp8(y_val0 + *lut.v_r.get_unchecked(v_idx0));
                let g0 = clamp8(y_val0 - *lut.v_g.get_unchecked(v_idx0) - *lut.u_g.get_unchecked(u_idx0));
                let b0 = clamp8(y_val0 + *lut.u_b.get_unchecked(u_idx0));
                *out.get_unchecked_mut(out_off + dx) = ((r0 >> 3) << 11) | ((g0 >> 2) << 5) | (b0 >> 3);

                let y_val1 = *lut.y_r.get_unchecked(*y_row.add(dx + 1) as usize);
                let u_idx1 = *u_row.add(uv_x1) as usize;
                let v_idx1 = *v_row.add(uv_x1) as usize;
                let r1 = clamp8(y_val1 + *lut.v_r.get_unchecked(v_idx1));
                let g1 = clamp8(y_val1 - *lut.v_g.get_unchecked(v_idx1) - *lut.u_g.get_unchecked(u_idx1));
                let b1 = clamp8(y_val1 + *lut.u_b.get_unchecked(u_idx1));
                *out.get_unchecked_mut(out_off + dx + 1) = ((r1 >> 3) << 11) | ((g1 >> 2) << 5) | (b1 >> 3);
            }
            dx += 2;
        }
        if dx < dst_w_us {
            unsafe {
                let uv_x = dx >> 1;
                let y_val = *lut.y_r.get_unchecked(*y_row.add(dx) as usize);
                let u_idx = *u_row.add(uv_x) as usize;
                let v_idx = *v_row.add(uv_x) as usize;
                let r = clamp8(y_val + *lut.v_r.get_unchecked(v_idx));
                let g = clamp8(y_val - *lut.v_g.get_unchecked(v_idx) - *lut.u_g.get_unchecked(u_idx));
                let b = clamp8(y_val + *lut.u_b.get_unchecked(u_idx));
                *out.get_unchecked_mut(out_off + dx) = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_i420_to_rgb565_black_frame() {
        // Pure black in I420: Y=0, U=128, V=128
        let w = 4u32;
        let h = 4u32;
        let mut i420 = vec![0u8; (w * h * 3 / 2) as usize];
        // Set U and V planes to 128 (neutral chroma)
        let uv_start = (w * h) as usize;
        for b in &mut i420[uv_start..] {
            *b = 128;
        }
        let mut rgb565 = vec![0u16; (w * h) as usize];
        i420_to_rgb565(&i420, w, h, &mut rgb565);
        // Black should be 0x0000 in RGB565
        for &pixel in &rgb565 {
            assert_eq!(pixel, 0x0000, "Expected black pixel");
        }
    }

    #[test]
    fn test_i420_to_rgb565_white_frame() {
        // Pure white in I420: Y=255, U=128, V=128
        let w = 4u32;
        let h = 4u32;
        let y_size = (w * h) as usize;
        let mut i420 = vec![255u8; y_size]; // Y=255
        // U and V planes = 128
        let uv_size = (w * h / 4) as usize;
        i420.extend(vec![128u8; uv_size]); // U
        i420.extend(vec![128u8; uv_size]); // V

        let mut rgb565 = vec![0u16; (w * h) as usize];
        i420_to_rgb565(&i420, w, h, &mut rgb565);
        // White should be 0xFFFF in RGB565
        for &pixel in &rgb565 {
            assert_eq!(pixel, 0xFFFF, "Expected white pixel");
        }
    }

    #[test]
    fn test_downscale_dimensions() {
        // 8×8 → 4×4 downscale
        let src_w = 8u32;
        let src_h = 8u32;
        let dst_w = 4u32;
        let dst_h = 4u32;

        let y_size = (src_w * src_h) as usize;
        let uv_size = (src_w * src_h / 4) as usize;
        let mut i420 = vec![128u8; y_size]; // mid-gray Y
        i420.extend(vec![128u8; uv_size]); // U
        i420.extend(vec![128u8; uv_size]); // V

        let mut rgb565 = vec![0u16; (dst_w * dst_h) as usize];
        i420_to_rgb565_downscale(&i420, src_w, src_h, &mut rgb565, dst_w, dst_h);

        // All pixels should be the same mid-gray value
        let first = rgb565[0];
        for &pixel in &rgb565 {
            assert_eq!(pixel, first, "All pixels should be same gray");
        }
    }

    #[test]
    fn test_800x480_to_480x320_downscale() {
        // Android Auto resolution → display resolution
        let src_w = 800u32;
        let src_h = 480u32;
        let dst_w = 480u32;
        let dst_h = 320u32;

        let y_size = (src_w * src_h) as usize;
        let uv_size = (src_w * src_h / 4) as usize;
        let mut i420 = vec![200u8; y_size];
        i420.extend(vec![128u8; uv_size]);
        i420.extend(vec![128u8; uv_size]);

        let mut rgb565 = vec![0u16; (dst_w * dst_h) as usize];
        i420_to_rgb565_downscale(&i420, src_w, src_h, &mut rgb565, dst_w, dst_h);

        // Should produce 480×320 = 153600 pixels
        assert_eq!(rgb565.len(), 153600);
        // All non-zero (200 Y should produce visible gray)
        assert!(rgb565.iter().all(|&p| p != 0));
    }
}
