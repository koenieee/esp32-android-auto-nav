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
/// Each `decode()` call feeds one NAL unit and returns an RGB565 frame
/// when a complete image frame is ready (IDR/P).  SPS/PPS/SEI NALs return
/// `Ok(None)` — that is normal and expected at stream start.
///
/// The decoder's output I420 buffer is managed internally by the C library.
/// Only the RGB565 output framebuffer is allocated here (in PSRAM).
pub struct H264Decoder {
    config: DecoderConfig,
    /// esp_h264 decoder handle (opaque C pointer)
    handle: ffi::EspH264DecHandle,
    /// Output RGB565 framebuffer (480×320 × 2 bytes) — in PSRAM
    rgb565_buf: PsramBuf,
    /// Total frames that produced image output
    frames_decoded: u64,
    /// Bytes of H.264 data received (for the periodic log in session.rs)
    total_bytes_fed: usize,
}

/// A buffer allocated in PSRAM via heap_caps_malloc.
struct PsramBuf {
    ptr: *mut u8,
    capacity: usize,
}

impl PsramBuf {
    fn new(size: usize) -> Result<Self> {
        let ptr = unsafe {
            esp_idf_sys::heap_caps_malloc(size, esp_idf_sys::MALLOC_CAP_SPIRAM)
        };
        if ptr.is_null() {
            let free = unsafe { esp_idf_sys::esp_get_free_heap_size() };
            bail!(
                "PSRAM alloc failed: {} KB requested, {} KB free heap",
                size / 1024,
                free / 1024,
            );
        }
        unsafe { std::ptr::write_bytes(ptr as *mut u8, 0, size); }
        Ok(Self { ptr: ptr as *mut u8, capacity: size })
    }

    fn as_u16_slice(&self, pixel_count: usize) -> &[u16] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u16, pixel_count) }
    }

    fn as_u16_mut_slice(&mut self, pixel_count: usize) -> &mut [u16] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u16, pixel_count) }
    }
}

impl Drop for PsramBuf {
    fn drop(&mut self) {
        unsafe { esp_idf_sys::heap_caps_free(self.ptr as *mut std::ffi::c_void); }
    }
}

impl H264Decoder {
    /// Create and open a new software H.264 decoder.
    ///
    /// Calls `esp_h264_dec_sw_new` + `esp_h264_dec_open`.  Allocates only
    /// the RGB565 output framebuffer in PSRAM; all I420 buffers are managed
    /// internally by the C component.
    pub fn new(config: DecoderConfig) -> Result<Self> {
        let rgb565_size = (config.target_width * config.target_height * 2) as usize;
        let rgb565_buf = PsramBuf::new(rgb565_size)
            .context("allocating RGB565 output buffer in PSRAM")?;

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
            "H.264 decoder ready: {}×{} → {}×{}, RGB565 {}KB in PSRAM, {} KB PSRAM free",
            config.source_width, config.source_height,
            config.target_width, config.target_height,
            rgb565_size / 1024,
            free_psram / 1024,
        );

        Ok(Self {
            config,
            handle,
            rgb565_buf,
            frames_decoded: 0,
            total_bytes_fed: 0,
        })
    }

    /// Feed one H.264 NAL unit from Android Auto and decode it.
    ///
    /// Returns `Ok(Some(rgb565))` when an image frame was decoded (IDR or P).
    /// Returns `Ok(None)` for SPS / PPS / SEI NALs — this is expected and
    /// normal at the start of a stream.
    ///
    /// The returned slice is valid until the next call to `decode()`.
    pub fn decode(&mut self, h264_data: &[u8]) -> Result<Option<&[u16]>> {
        self.total_bytes_fed += h264_data.len();

        // Build input frame pointing directly at the caller's slice.
        // The C API reads (does not write) this buffer, so casting away
        // const is safe for the duration of the synchronous FFI call.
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

        // SPS / PPS / SEI — no image data, completely normal
        if out_frame.out_size == 0 || out_frame.outbuf.is_null() {
            return Ok(None);
        }

        // outbuf points to component-owned I420 data, valid until next call
        let i420 = unsafe {
            core::slice::from_raw_parts(out_frame.outbuf, out_frame.out_size as usize)
        };

        let pixels = (self.config.target_width * self.config.target_height) as usize;
        let rgb565 = self.rgb565_buf.as_u16_mut_slice(pixels);

        i420_to_rgb565_downscale(
            i420,
            self.config.source_width,
            self.config.source_height,
            rgb565,
            self.config.target_width,
            self.config.target_height,
        );

        self.frames_decoded += 1;
        if self.frames_decoded % 30 == 1 {
            log::info!(
                "🎬 Frame #{} decoded ({}×{} I420 → {}×{} RGB565, {} KB fed total)",
                self.frames_decoded,
                self.config.source_width, self.config.source_height,
                self.config.target_width, self.config.target_height,
                self.total_bytes_fed / 1024,
            );
        }

        Ok(Some(self.rgb565_buf.as_u16_slice(pixels)))
    }

    /// Total image frames decoded successfully.
    pub fn frames_decoded(&self) -> u64 { self.frames_decoded }

    /// Total bytes of H.264 data fed so far (used for logging in session.rs).
    pub fn nal_len(&self) -> usize { self.total_bytes_fed }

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

/// Convert I420 (YUV 4:2:0 planar) to RGB565 with nearest-neighbor downscaling.
///
/// I420 layout:
///   Y plane: src_w × src_h bytes (one byte per pixel)
///   U plane: (src_w/2) × (src_h/2) bytes
///   V plane: (src_w/2) × (src_h/2) bytes
///
/// RGB565 layout: 16-bit per pixel, [RRRRRGGG_GGGBBBBB]
///
/// Nearest-neighbor scaling maps each output pixel to the closest input pixel,
/// which is fast and sufficient for a 480×320 embedded display.
pub fn i420_to_rgb565_downscale(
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

    // Precompute horizontal and vertical mapping tables
    // This avoids repeated division in the inner loop
    let x_map: Vec<u32> = (0..dst_w)
        .map(|dx| dx * src_w / dst_w)
        .collect();
    let y_map: Vec<u32> = (0..dst_h)
        .map(|dy| dy * src_h / dst_h)
        .collect();

    for dy in 0..dst_h {
        let src_y = y_map[dy as usize];
        let dst_row_offset = (dy * dst_w) as usize;
        let y_row_offset = (src_y * src_w) as usize;
        let uv_row = (src_y / 2) as usize;

        for dx in 0..dst_w {
            let src_x = x_map[dx as usize];

            // Fetch YUV values
            let y_val = y_plane[y_row_offset + src_x as usize] as i32;
            let u_val = u_plane[uv_row * uv_stride + (src_x / 2) as usize] as i32 - 128;
            let v_val = v_plane[uv_row * uv_stride + (src_x / 2) as usize] as i32 - 128;

            // YUV → RGB (BT.601 standard, integer math)
            let r = (y_val + ((351 * v_val) >> 8)).clamp(0, 255) as u16;
            let g = (y_val - ((179 * v_val + 86 * u_val) >> 8)).clamp(0, 255) as u16;
            let b = (y_val + ((443 * u_val) >> 8)).clamp(0, 255) as u16;

            // Pack RGB565: RRRRR_GGGGGG_BBBBB
            rgb565[dst_row_offset + dx as usize] =
                ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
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
