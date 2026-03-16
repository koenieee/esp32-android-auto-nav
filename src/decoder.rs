//! H.264 software decoder using Espressif's esp_h264 component.
//!
//! Decodes H.264 NAL units from Android Auto's video channel into
//! RGB565 framebuffer data suitable for the ST7796 display.
//!
//! Pipeline: H.264 NAL → esp_h264 decoder → I420 (YUV) → downscale → RGB565
//!
//! Performance on ESP32-S3 (dual-task decoder):
//!   320×192 → ~27 fps
//!   640×480 → ~11 fps
//!
//! Android Auto sends 800×480 minimum, so we decode and downscale to
//! fit the 480×320 display.

use anyhow::{Result, bail, Context};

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

/// H.264 decoder state.
///
/// Wraps the esp_h264 C decoder API via unsafe FFI.
/// All large buffers are allocated in PSRAM (8MB) to avoid internal SRAM OOM.
pub struct H264Decoder {
    config: DecoderConfig,
    /// Decoded I420 buffer (Y + U + V planes) — in PSRAM
    i420_buf: PsramBuf,
    /// Output RGB565 framebuffer (target dimensions) — in PSRAM
    rgb565_buf: PsramBuf,
    /// NAL unit accumulator (H.264 frames arrive in chunks) — in PSRAM
    nal_buf: PsramBuf,
    /// Current write position in nal_buf
    nal_len: usize,
    /// Total frames decoded (for stats)
    frames_decoded: u64,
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

    fn as_slice(&self, len: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, len.min(self.capacity)) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.capacity) }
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
    /// Create a new decoder instance. All large buffers go to PSRAM.
    pub fn new(config: DecoderConfig) -> Result<Self> {
        let i420_size = (config.source_width * config.source_height * 3 / 2) as usize;
        let rgb565_size = (config.target_width * config.target_height * 2) as usize;
        let nal_capacity = 512 * 1024; // 512KB for keyframes

        log::info!(
            "H.264 decoder: {}×{} → {}×{} (I420: {}KB, RGB565: {}KB, NAL: {}KB) — all PSRAM",
            config.source_width, config.source_height,
            config.target_width, config.target_height,
            i420_size / 1024, rgb565_size / 1024, nal_capacity / 1024,
        );

        let i420_buf = PsramBuf::new(i420_size).context("allocating I420 buffer in PSRAM")?;
        let rgb565_buf = PsramBuf::new(rgb565_size).context("allocating RGB565 buffer in PSRAM")?;
        let nal_buf = PsramBuf::new(nal_capacity).context("allocating NAL buffer in PSRAM")?;

        let free_psram = unsafe {
            esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM)
        };
        log::info!("PSRAM free after decoder init: {} KB", free_psram / 1024);

        Ok(Self {
            config,
            i420_buf,
            rgb565_buf,
            nal_buf,
            nal_len: 0,
            frames_decoded: 0,
        })
    }

    /// Feed H.264 data (NAL units) from Android Auto.
    /// Returns Some(rgb565 framebuffer slice) when a complete frame is decoded.
    pub fn decode(&mut self, h264_data: &[u8]) -> Result<Option<&[u16]>> {
        // Accumulate NAL data into PSRAM buffer
        let new_len = self.nal_len + h264_data.len();
        if new_len > self.nal_buf.capacity {
            log::warn!("NAL overflow, discarding {} bytes", self.nal_len);
            self.nal_len = 0;
            return Ok(None);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                h264_data.as_ptr(),
                self.nal_buf.ptr.add(self.nal_len),
                h264_data.len(),
            );
        }
        self.nal_len = new_len;

        // TODO: Feed to esp_h264 decoder (bindings not yet generated)
        // Generate a test pattern frame periodically to verify display pipeline
        if self.nal_len > 32 * 1024 {
            self.nal_len = 0;
            self.frames_decoded += 1;

            // Generate alternating color test pattern to prove display works
            let pixels = self.config.target_width * self.config.target_height;
            let rgb565 = self.rgb565_buf.as_u16_mut_slice(pixels as usize);
            let color = match self.frames_decoded % 4 {
                0 => 0x07E0u16, // Green
                1 => 0x001Fu16, // Blue
                2 => 0xF800u16, // Red
                _ => 0xFFFFu16, // White
            };
            for px in rgb565.iter_mut() {
                *px = color;
            }
            log::info!(
                "🎨 Test frame #{} (color=0x{:04X}, {}x{})",
                self.frames_decoded, color,
                self.config.target_width, self.config.target_height
            );
            return Ok(Some(self.rgb565_buf.as_u16_slice(pixels as usize)));
        }

        Ok(None)
    }

    /// Get the number of frames decoded so far.
    pub fn frames_decoded(&self) -> u64 {
        self.frames_decoded
    }

    /// Get the current NAL accumulator length.
    pub fn nal_len(&self) -> usize {
        self.nal_len
    }

    /// Get the output framebuffer dimensions.
    pub fn output_dimensions(&self) -> (u32, u32) {
        (self.config.target_width, self.config.target_height)
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        // TODO: esp_h264_dec_close(self.decoder_handle);
        log::info!(
            "H.264 decoder closed after {} frames",
            self.frames_decoded
        );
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
