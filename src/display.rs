//! Minimal ST7796 display driver for WT32-SC01 Plus.
//!
//! Simple single-buffer approach: write RGB565 pixel data directly
//! to the display via I80 8-bit parallel bus + DMA.
//! No double-buffering, no VSYNC sync — just raw pixel pushing.

use std::ffi::c_void;
use std::ptr;

use anyhow::{Context, Result, bail};
use esp_idf_hal::gpio::{Output, PinDriver};
use esp_idf_sys as sys;

/// Display dimensions (landscape)
pub const DISPLAY_WIDTH: u16 = 480;
pub const DISPLAY_HEIGHT: u16 = 320;
pub const DISPLAY_PIXELS: usize = DISPLAY_WIDTH as usize * DISPLAY_HEIGHT as usize;

/// Height of each DMA strip (lines). Larger = fewer DMA calls but more SRAM.
/// 40 lines × 480 × 2 = 38,400 bytes. With double-buffer (2 strips), ~76.8 KB internal SRAM.
pub const STRIP_LINES: usize = 40;
const STRIP_BYTES: usize = DISPLAY_WIDTH as usize * STRIP_LINES * 2;

// WT32-SC01 Plus GPIO pin assignments
const PIN_D0: i32 = 9;
const PIN_D1: i32 = 46;
const PIN_D2: i32 = 3;
const PIN_D3: i32 = 8;
const PIN_D4: i32 = 18;
const PIN_D5: i32 = 17;
const PIN_D6: i32 = 16;
const PIN_D7: i32 = 15;
const PIN_WR: i32 = 47;
const PIN_DC: i32 = 0;
const PIN_RST: i32 = 4;
const PIN_BACKLIGHT: i32 = 45;

/// Simple display handle.
pub struct Display {
    panel_handle: sys::esp_lcd_panel_handle_t,
    io_handle: sys::esp_lcd_panel_io_handle_t,
    /// Double DMA staging buffers in internal SRAM (NOT PSRAM).
    /// While DMA sends buf[0], CPU fills buf[1], then swap.
    dma_stage: [*mut u8; 2],
}

// SAFETY: The display handles are used from a single thread (video_display_loop)
unsafe impl Send for Display {}

impl Display {
    /// Initialize the ST7796 display on the I80 bus.
    pub fn init(
        reset_pin: impl esp_idf_hal::gpio::OutputPin + 'static,
        backlight_pin: impl esp_idf_hal::gpio::OutputPin + 'static,
    ) -> Result<Self> {
        unsafe {
            // Hardware reset
            let mut reset_driver = PinDriver::output(reset_pin)?;
            reset_driver.set_high()?;
            std::thread::sleep(std::time::Duration::from_millis(100));
            reset_driver.set_low()?;
            std::thread::sleep(std::time::Duration::from_millis(100));
            reset_driver.set_high()?;
            std::thread::sleep(std::time::Duration::from_millis(120));
            std::mem::forget(reset_driver);

            // Backlight ON (simple GPIO high, no PWM)
            let mut bl_pin = PinDriver::output(backlight_pin)?;
            bl_pin.set_high()?;
            std::mem::forget(bl_pin);

            // Create I80 bus
            let bus_handle = Self::init_i80_bus()?;

            // Create panel IO
            let io_handle = Self::init_panel_io(bus_handle)?;

            // Create and initialize ST7796 panel
            let panel_handle = Self::init_panel(io_handle)?;

            // Allocate double DMA staging buffers in internal SRAM
            let dma_stage_0 = sys::heap_caps_malloc(
                STRIP_BYTES,
                sys::MALLOC_CAP_DMA | sys::MALLOC_CAP_INTERNAL,
            ) as *mut u8;
            let dma_stage_1 = sys::heap_caps_malloc(
                STRIP_BYTES,
                sys::MALLOC_CAP_DMA | sys::MALLOC_CAP_INTERNAL,
            ) as *mut u8;
            if dma_stage_0.is_null() || dma_stage_1.is_null() {
                bail!("Failed to allocate {}B ×2 DMA stage buffers in internal SRAM", STRIP_BYTES);
            }

            log::info!("ST7796 display initialized ({}×{}, DMA stage {}B×2)", DISPLAY_WIDTH, DISPLAY_HEIGHT, STRIP_BYTES);

            Ok(Self { panel_handle, io_handle, dma_stage: [dma_stage_0, dma_stage_1] })
        }
    }

    /// Write a full-screen RGB565 framebuffer to the display.
    ///
    /// `data` must be exactly DISPLAY_WIDTH × DISPLAY_HEIGHT × 2 bytes.
    /// Copies through internal SRAM staging buffer for DMA compatibility
    /// (PSRAM data can't be DMA'd reliably on the I80 bus).
    pub fn draw_rgb565(&self, data: &[u8]) {
        debug_assert_eq!(data.len(), DISPLAY_PIXELS * 2);

        let mut buf_idx = 0usize;
        for y in (0..DISPLAY_HEIGHT as usize).step_by(STRIP_LINES) {
            let h = STRIP_LINES.min(DISPLAY_HEIGHT as usize - y);
            let offset = y * DISPLAY_WIDTH as usize * 2;
            let len = DISPLAY_WIDTH as usize * h * 2;

            // Copy from PSRAM → internal SRAM staging buffer
            // With trans_queue_depth=2, the previous strip's DMA may still
            // be in flight on the OTHER buffer — that's fine, we write to
            // the alternating buffer.
            unsafe {
                ptr::copy_nonoverlapping(
                    data[offset..].as_ptr(),
                    self.dma_stage[buf_idx],
                    len,
                );
                Self::flush_pixels(
                    self.io_handle,
                    0, y as u16,
                    DISPLAY_WIDTH, (y + h) as u16,
                    self.dma_stage[buf_idx],
                    len,
                );
            }
            buf_idx ^= 1; // alternate between buf 0 and 1
        }
    }

    /// Write a rectangular region of RGB565 pixels.
    pub fn draw_region(&self, x: u16, y: u16, w: u16, h: u16, data: &[u8]) {
        unsafe {
            Self::flush_pixels(
                self.io_handle,
                x, y,
                x + w, y + h,
                data.as_ptr(),
                data.len(),
            );
        }
    }

    /// Fill entire screen with a solid RGB565 color.
    /// Get a mutable u16 slice into one of the DMA staging buffers.
    ///
    /// `idx` must be 0 or 1. The returned slice has `DISPLAY_WIDTH * STRIP_LINES`
    /// entries. Callers can write RGB565 pixels directly here, then call
    /// `flush_strip()` to DMA the data to the LCD — zero-copy from conversion.
    ///
    /// # Safety
    /// The caller must ensure the previous DMA transfer using this buffer index
    /// has completed. With `trans_queue_depth=2` and alternating indices, the
    /// blocking `flush_strip` call on the OTHER buffer guarantees this.
    pub fn dma_stage_mut(&self, idx: usize) -> &mut [u16] {
        debug_assert!(idx < 2);
        unsafe {
            std::slice::from_raw_parts_mut(
                self.dma_stage[idx] as *mut u16,
                DISPLAY_WIDTH as usize * STRIP_LINES,
            )
        }
    }

    /// Push one strip from a DMA staging buffer to the LCD.
    ///
    /// `y`: starting row on the display.
    /// `h`: number of rows in this strip.
    /// `buf_idx`: which DMA staging buffer (0 or 1) holds the data.
    ///
    /// With `trans_queue_depth=2` this may block until a previous transfer
    /// completes, providing the back-pressure needed for safe double-buffering.
    pub fn flush_strip(&self, y: u16, h: u16, buf_idx: usize) {
        let len = DISPLAY_WIDTH as usize * h as usize * 2;
        unsafe {
            Self::flush_pixels(
                self.io_handle,
                0, y,
                DISPLAY_WIDTH, y + h,
                self.dma_stage[buf_idx],
                len,
            );
        }
    }

    pub fn fill_color(&self, color: u16) {
        // Fill both DMA staging buffers with the color
        let pixels = DISPLAY_WIDTH as usize * STRIP_LINES;
        unsafe {
            for buf in &self.dma_stage {
                let stage_u16 = *buf as *mut u16;
                for i in 0..pixels {
                    *stage_u16.add(i) = color;
                }
            }
        }

        for y in (0..DISPLAY_HEIGHT).step_by(STRIP_LINES) {
            let h = STRIP_LINES.min((DISPLAY_HEIGHT - y) as usize) as u16;
            let len = DISPLAY_WIDTH as usize * h as usize * 2;
            unsafe {
                Self::flush_pixels(
                    self.io_handle,
                    0, y,
                    DISPLAY_WIDTH, y + h,
                    self.dma_stage[0],
                    len,
                );
            }
        }
    }

    // --- Text rendering (nav-only mode) ---
    // Removed: per-character DMA methods caused race conditions (garbled text).
    // Use the free functions render_text_to_strip() and render_image_to_strip()
    // below, which composite into a full strip buffer before a single DMA push.

    // --- Private initialization helpers ---

    unsafe fn init_i80_bus() -> Result<sys::esp_lcd_i80_bus_handle_t> {
        let bus_config = sys::esp_lcd_i80_bus_config_t {
            clk_src: sys::soc_periph_lcd_clk_src_t_LCD_CLK_SRC_PLL160M,
            dc_gpio_num: PIN_DC,
            wr_gpio_num: PIN_WR,
            data_gpio_nums: [
                PIN_D0, PIN_D1, PIN_D2, PIN_D3,
                PIN_D4, PIN_D5, PIN_D6, PIN_D7,
                -1, -1, -1, -1, -1, -1, -1, -1,
            ],
            bus_width: 8,
            max_transfer_bytes: STRIP_BYTES, // Must match strip size
            sram_trans_align: 64,
            __bindgen_anon_1: sys::esp_lcd_i80_bus_config_t__bindgen_ty_1 {
                psram_trans_align: 64,
            },
        };

        let mut bus_handle: sys::esp_lcd_i80_bus_handle_t = ptr::null_mut();
        let ret = sys::esp_lcd_new_i80_bus(&bus_config, &mut bus_handle);
        if ret != sys::ESP_OK {
            bail!("Failed to create I80 bus: 0x{:x}", ret);
        }
        Ok(bus_handle)
    }

    unsafe fn init_panel_io(
        bus_handle: sys::esp_lcd_i80_bus_handle_t,
    ) -> Result<sys::esp_lcd_panel_io_handle_t> {
        let mut io_config: sys::esp_lcd_panel_io_i80_config_t = std::mem::zeroed();
        io_config.cs_gpio_num = -1;
        io_config.pclk_hz = 40_000_000; // 40MHz
        io_config.trans_queue_depth = 2; // Double-buffer: 1 in-flight DMA + 1 being filled by CPU
        io_config.lcd_cmd_bits = 8;
        io_config.lcd_param_bits = 8;
        io_config.on_color_trans_done = None;
        io_config.user_ctx = ptr::null_mut();

        // DC levels — critical for I80
        io_config.dc_levels.set_dc_idle_level(0);
        io_config.dc_levels.set_dc_cmd_level(0);
        io_config.dc_levels.set_dc_dummy_level(0);
        io_config.dc_levels.set_dc_data_level(1);

        // Swap bytes for RGB565 (ESP32 little-endian → display big-endian)
        io_config.flags.set_swap_color_bytes(1);

        let mut io_handle: sys::esp_lcd_panel_io_handle_t = ptr::null_mut();
        let ret = sys::esp_lcd_new_panel_io_i80(bus_handle, &io_config, &mut io_handle);
        if ret != sys::ESP_OK {
            bail!("Failed to create panel IO: 0x{:x}", ret);
        }
        Ok(io_handle)
    }

    unsafe fn init_panel(
        io_handle: sys::esp_lcd_panel_io_handle_t,
    ) -> Result<sys::esp_lcd_panel_handle_t> {
        let mut panel_config: sys::esp_lcd_panel_dev_config_t = std::mem::zeroed();
        panel_config.reset_gpio_num = -1; // Already reset via GPIO
        panel_config.bits_per_pixel = 16;
        panel_config.__bindgen_anon_1.rgb_ele_order =
            sys::lcd_rgb_element_order_t_LCD_RGB_ELEMENT_ORDER_RGB;

        let mut panel_handle: sys::esp_lcd_panel_handle_t = ptr::null_mut();
        let ret = sys::esp_lcd_new_panel_st7789(io_handle, &panel_config, &mut panel_handle);
        if ret != sys::ESP_OK {
            bail!("Failed to create panel: 0x{:x}", ret);
        }

        // Software reset
        sys::esp_lcd_panel_reset(panel_handle);
        std::thread::sleep(std::time::Duration::from_millis(100));

        // ST7796 vendor init commands
        // Enable extension command 2
        Self::send_cmd(io_handle, 0xF0, &[0xC3]);
        Self::send_cmd(io_handle, 0xF0, &[0x96]);

        // Display function control
        Self::send_cmd(io_handle, 0xB4, &[0x01]);
        Self::send_cmd(io_handle, 0xB6, &[0x80, 0x22, 0x3B]);

        // Display output ctrl
        Self::send_cmd(io_handle, 0xE8, &[0x40, 0x8A, 0x00, 0x00, 0x29, 0x19, 0xA5, 0x33]);

        // Power control
        Self::send_cmd(io_handle, 0xC1, &[0x06]);
        Self::send_cmd(io_handle, 0xC2, &[0xA7]);
        Self::send_cmd(io_handle, 0xC5, &[0x18]);
        std::thread::sleep(std::time::Duration::from_millis(120));

        // Gamma correction
        Self::send_cmd(io_handle, 0xE0, &[
            0xF0, 0x09, 0x0B, 0x06, 0x04, 0x15, 0x2F,
            0x54, 0x42, 0x3C, 0x17, 0x14, 0x18, 0x1B,
        ]);
        Self::send_cmd(io_handle, 0xE1, &[
            0xE0, 0x09, 0x0B, 0x06, 0x04, 0x03, 0x2B,
            0x43, 0x42, 0x3B, 0x16, 0x14, 0x17, 0x1B,
        ]);
        std::thread::sleep(std::time::Duration::from_millis(120));

        // Disable extension command 2
        Self::send_cmd(io_handle, 0xF0, &[0x3C]);
        Self::send_cmd(io_handle, 0xF0, &[0x69]);

        // Exit sleep
        Self::send_cmd(io_handle, 0x11, &[]);
        std::thread::sleep(std::time::Duration::from_millis(130));

        // 16-bit RGB565 pixel format
        Self::send_cmd(io_handle, 0x3A, &[0x55]);

        // Display inversion on (required for ST7796 correct colors)
        sys::esp_lcd_panel_invert_color(panel_handle, true);

        // Landscape: MADCTL MV|MY = 0xA0
        sys::esp_lcd_panel_swap_xy(panel_handle, true);
        sys::esp_lcd_panel_mirror(panel_handle, false, true);
        sys::esp_lcd_panel_set_gap(panel_handle, 0, 0);

        // Idle off
        Self::send_cmd(io_handle, 0x38, &[]);

        // Display on
        sys::esp_lcd_panel_disp_on_off(panel_handle, true);
        std::thread::sleep(std::time::Duration::from_millis(20));

        Ok(panel_handle)
    }

    unsafe fn send_cmd(io_handle: sys::esp_lcd_panel_io_handle_t, cmd: u32, data: &[u8]) {
        sys::esp_lcd_panel_io_tx_param(
            io_handle,
            cmd as i32,
            data.as_ptr() as *const c_void,
            data.len(),
        );
    }

    unsafe fn flush_pixels(
        io_handle: sys::esp_lcd_panel_io_handle_t,
        x_start: u16, y_start: u16,
        x_end: u16, y_end: u16,
        data: *const u8, data_len: usize,
    ) {
        // CASET (Column Address Set)
        let caset: [u8; 4] = [
            (x_start >> 8) as u8, (x_start & 0xFF) as u8,
            ((x_end - 1) >> 8) as u8, ((x_end - 1) & 0xFF) as u8,
        ];
        sys::esp_lcd_panel_io_tx_param(
            io_handle, 0x2A,
            caset.as_ptr() as *const c_void, 4,
        );

        // RASET (Row Address Set)
        let raset: [u8; 4] = [
            (y_start >> 8) as u8, (y_start & 0xFF) as u8,
            ((y_end - 1) >> 8) as u8, ((y_end - 1) & 0xFF) as u8,
        ];
        sys::esp_lcd_panel_io_tx_param(
            io_handle, 0x2B,
            raset.as_ptr() as *const c_void, 4,
        );

        // RAMWR + pixel data via DMA
        sys::esp_lcd_panel_io_tx_color(
            io_handle, 0x2C,
            data as *const c_void, data_len,
        );
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        for buf in &self.dma_stage {
            if !buf.is_null() {
                unsafe { sys::heap_caps_free(*buf as *mut c_void); }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Strip-based rendering functions (nav-only mode)
//
// These write directly into a provided strip buffer (e.g. a DMA staging buf).
// The caller fills the strip, then calls lcd.flush_strip() ONCE — this avoids
// the DMA race condition that caused garbled text with per-character rendering.
// ---------------------------------------------------------------------------

/// Render text into a horizontal strip buffer.
///
/// - `buf`: strip pixel buffer, width × strip_h pixels (RGB565).
/// - `buf_w`: width of the buffer (DISPLAY_WIDTH).
/// - `strip_y`: global Y of the first row in this strip.
/// - `strip_h`: height of this strip in pixels.
/// - `text`: ASCII string to render.
/// - `text_x`, `text_y`: global X, Y position of the text top-left.
/// - `color`: RGB565 foreground color (background is left untouched).
/// - `scale`: pixel multiplier (1=tiny, 3=normal, 5=large).
#[cfg(feature = "nav-only")]
pub fn render_text_to_strip(
    buf: &mut [u16],
    buf_w: u16,
    strip_y: u16,
    strip_h: u16,
    text: &str,
    text_x: u16,
    text_y: u16,
    color: u16,
    scale: u16,
) {
    let char_w = 5 * scale;
    let char_h = 7 * scale;
    let gap = scale;

    // Quick reject: does the text row overlap this strip at all?
    if text_y + char_h <= strip_y || text_y >= strip_y + strip_h {
        return;
    }

    let mut cx = text_x;
    for &ch in text.as_bytes() {
        if cx >= buf_w { break; }
        if ch < 32 || ch > 127 { cx += char_w + gap; continue; }

        let glyph = &FONT_5X7[(ch - 32) as usize];

        // Which glyph rows are visible in this strip?
        let vis_y_start = text_y.max(strip_y);
        let vis_y_end = (text_y + char_h).min(strip_y + strip_h);

        for gy in vis_y_start..vis_y_end {
            let glyph_row = ((gy - text_y) / scale) as usize;
            if glyph_row >= 7 { break; }
            let bits = glyph[glyph_row];
            let buf_row = (gy - strip_y) as usize;

            for col in 0..5u16 {
                if (bits >> (4 - col)) & 1 != 0 {
                    for sx in 0..scale {
                        let px = (cx + col * scale + sx) as usize;
                        if px < buf_w as usize {
                            buf[buf_row * buf_w as usize + px] = color;
                        }
                    }
                }
            }
        }

        cx += char_w + gap;
    }
}

/// Render text horizontally centered at the given Y.
#[cfg(feature = "nav-only")]
pub fn render_text_centered_to_strip(
    buf: &mut [u16],
    buf_w: u16,
    strip_y: u16,
    strip_h: u16,
    text: &str,
    text_y: u16,
    color: u16,
    scale: u16,
) {
    let char_advance = 6 * scale; // 5px + 1px gap, scaled
    let text_w = text.len() as u16 * char_advance;
    let x = if text_w >= buf_w { 0 } else { (buf_w - text_w) / 2 };
    render_text_to_strip(buf, buf_w, strip_y, strip_h, text, x, text_y, color, scale);
}

/// Blit a pre-decoded RGB565 image into a strip buffer.
///
/// `img`: RGB565 pixels, row-major, `img_w × img_h`.
/// `img_x`, `img_y`: global position on screen where the image top-left goes.
/// Only the rows overlapping the current strip are copied.
#[cfg(feature = "nav-only")]
pub fn render_image_to_strip(
    buf: &mut [u16],
    buf_w: u16,
    strip_y: u16,
    strip_h: u16,
    img: &[u16],
    img_w: u16,
    img_h: u16,
    img_x: u16,
    img_y: u16,
) {
    // Quick reject
    if img_y + img_h <= strip_y || img_y >= strip_y + strip_h { return; }
    if img_x >= buf_w { return; }

    let vis_y_start = img_y.max(strip_y);
    let vis_y_end = (img_y + img_h).min(strip_y + strip_h);
    let copy_w = img_w.min(buf_w - img_x) as usize;

    for gy in vis_y_start..vis_y_end {
        let src_row = (gy - img_y) as usize;
        let dst_row = (gy - strip_y) as usize;
        let src_off = src_row * img_w as usize;
        let dst_off = dst_row * buf_w as usize + img_x as usize;
        buf[dst_off..dst_off + copy_w].copy_from_slice(&img[src_off..src_off + copy_w]);
    }
}

// ---------------------------------------------------------------------------
// 5×7 bitmap font — ASCII 32 (' ') through 127 ('~'+DEL)
//
// Each glyph is 7 rows of 5 bits packed in a u8 (MSB = leftmost pixel).
// Example: 'A' = [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11]
//                    .###.  #...#  #...#  #####  #...#  #...#  #...#
// ---------------------------------------------------------------------------
#[cfg(feature = "nav-only")]
#[rustfmt::skip]
static FONT_5X7: [[u8; 7]; 96] = [
    [0x00,0x00,0x00,0x00,0x00,0x00,0x00], // 32 ' '
    [0x04,0x04,0x04,0x04,0x04,0x00,0x04], // 33 '!'
    [0x0A,0x0A,0x00,0x00,0x00,0x00,0x00], // 34 '"'
    [0x0A,0x1F,0x0A,0x0A,0x1F,0x0A,0x00], // 35 '#'
    [0x04,0x0F,0x14,0x0E,0x05,0x1E,0x04], // 36 '$'
    [0x18,0x19,0x02,0x04,0x08,0x13,0x03], // 37 '%'
    [0x08,0x14,0x14,0x08,0x15,0x12,0x0D], // 38 '&'
    [0x04,0x04,0x00,0x00,0x00,0x00,0x00], // 39 '''
    [0x02,0x04,0x08,0x08,0x08,0x04,0x02], // 40 '('
    [0x08,0x04,0x02,0x02,0x02,0x04,0x08], // 41 ')'
    [0x00,0x04,0x15,0x0E,0x15,0x04,0x00], // 42 '*'
    [0x00,0x04,0x04,0x1F,0x04,0x04,0x00], // 43 '+'
    [0x00,0x00,0x00,0x00,0x00,0x04,0x08], // 44 ','
    [0x00,0x00,0x00,0x1F,0x00,0x00,0x00], // 45 '-'
    [0x00,0x00,0x00,0x00,0x00,0x00,0x04], // 46 '.'
    [0x01,0x02,0x02,0x04,0x08,0x08,0x10], // 47 '/'
    [0x0E,0x11,0x13,0x15,0x19,0x11,0x0E], // 48 '0'
    [0x04,0x0C,0x04,0x04,0x04,0x04,0x0E], // 49 '1'
    [0x0E,0x11,0x01,0x06,0x08,0x10,0x1F], // 50 '2'
    [0x0E,0x11,0x01,0x0E,0x01,0x11,0x0E], // 51 '3'
    [0x02,0x06,0x0A,0x12,0x1F,0x02,0x02], // 52 '4'
    [0x1F,0x10,0x1E,0x01,0x01,0x11,0x0E], // 53 '5'
    [0x06,0x08,0x10,0x1E,0x11,0x11,0x0E], // 54 '6'
    [0x1F,0x01,0x02,0x04,0x08,0x08,0x08], // 55 '7'
    [0x0E,0x11,0x11,0x0E,0x11,0x11,0x0E], // 56 '8'
    [0x0E,0x11,0x11,0x0F,0x01,0x02,0x0C], // 57 '9'
    [0x00,0x00,0x04,0x00,0x00,0x04,0x00], // 58 ':'
    [0x00,0x00,0x04,0x00,0x00,0x04,0x08], // 59 ';'
    [0x02,0x04,0x08,0x10,0x08,0x04,0x02], // 60 '<'
    [0x00,0x00,0x1F,0x00,0x1F,0x00,0x00], // 61 '='
    [0x08,0x04,0x02,0x01,0x02,0x04,0x08], // 62 '>'
    [0x0E,0x11,0x01,0x02,0x04,0x00,0x04], // 63 '?'
    [0x0E,0x11,0x17,0x15,0x17,0x10,0x0E], // 64 '@'
    [0x0E,0x11,0x11,0x1F,0x11,0x11,0x11], // 65 'A'
    [0x1E,0x11,0x11,0x1E,0x11,0x11,0x1E], // 66 'B'
    [0x0E,0x11,0x10,0x10,0x10,0x11,0x0E], // 67 'C'
    [0x1E,0x11,0x11,0x11,0x11,0x11,0x1E], // 68 'D'
    [0x1F,0x10,0x10,0x1E,0x10,0x10,0x1F], // 69 'E'
    [0x1F,0x10,0x10,0x1E,0x10,0x10,0x10], // 70 'F'
    [0x0E,0x11,0x10,0x17,0x11,0x11,0x0F], // 71 'G'
    [0x11,0x11,0x11,0x1F,0x11,0x11,0x11], // 72 'H'
    [0x0E,0x04,0x04,0x04,0x04,0x04,0x0E], // 73 'I'
    [0x07,0x02,0x02,0x02,0x02,0x12,0x0C], // 74 'J'
    [0x11,0x12,0x14,0x18,0x14,0x12,0x11], // 75 'K'
    [0x10,0x10,0x10,0x10,0x10,0x10,0x1F], // 76 'L'
    [0x11,0x1B,0x15,0x15,0x11,0x11,0x11], // 77 'M'
    [0x11,0x19,0x15,0x13,0x11,0x11,0x11], // 78 'N'
    [0x0E,0x11,0x11,0x11,0x11,0x11,0x0E], // 79 'O'
    [0x1E,0x11,0x11,0x1E,0x10,0x10,0x10], // 80 'P'
    [0x0E,0x11,0x11,0x11,0x15,0x12,0x0D], // 81 'Q'
    [0x1E,0x11,0x11,0x1E,0x14,0x12,0x11], // 82 'R'
    [0x0E,0x11,0x10,0x0E,0x01,0x11,0x0E], // 83 'S'
    [0x1F,0x04,0x04,0x04,0x04,0x04,0x04], // 84 'T'
    [0x11,0x11,0x11,0x11,0x11,0x11,0x0E], // 85 'U'
    [0x11,0x11,0x11,0x11,0x0A,0x0A,0x04], // 86 'V'
    [0x11,0x11,0x11,0x15,0x15,0x1B,0x11], // 87 'W'
    [0x11,0x11,0x0A,0x04,0x0A,0x11,0x11], // 88 'X'
    [0x11,0x11,0x0A,0x04,0x04,0x04,0x04], // 89 'Y'
    [0x1F,0x01,0x02,0x04,0x08,0x10,0x1F], // 90 'Z'
    [0x0E,0x08,0x08,0x08,0x08,0x08,0x0E], // 91 '['
    [0x10,0x08,0x08,0x04,0x02,0x02,0x01], // 92 '\'
    [0x0E,0x02,0x02,0x02,0x02,0x02,0x0E], // 93 ']'
    [0x04,0x0A,0x11,0x00,0x00,0x00,0x00], // 94 '^'
    [0x00,0x00,0x00,0x00,0x00,0x00,0x1F], // 95 '_'
    [0x08,0x04,0x00,0x00,0x00,0x00,0x00], // 96 '`'
    [0x00,0x00,0x0E,0x01,0x0F,0x11,0x0F], // 97 'a'
    [0x10,0x10,0x1E,0x11,0x11,0x11,0x1E], // 98 'b'
    [0x00,0x00,0x0E,0x11,0x10,0x11,0x0E], // 99 'c'
    [0x01,0x01,0x0F,0x11,0x11,0x11,0x0F], // 100 'd'
    [0x00,0x00,0x0E,0x11,0x1F,0x10,0x0E], // 101 'e'
    [0x06,0x08,0x1E,0x08,0x08,0x08,0x08], // 102 'f'
    [0x00,0x00,0x0F,0x11,0x0F,0x01,0x0E], // 103 'g'
    [0x10,0x10,0x1E,0x11,0x11,0x11,0x11], // 104 'h'
    [0x04,0x00,0x0C,0x04,0x04,0x04,0x0E], // 105 'i'
    [0x02,0x00,0x06,0x02,0x02,0x12,0x0C], // 106 'j'
    [0x10,0x10,0x12,0x14,0x18,0x14,0x12], // 107 'k'
    [0x0C,0x04,0x04,0x04,0x04,0x04,0x0E], // 108 'l'
    [0x00,0x00,0x1A,0x15,0x15,0x11,0x11], // 109 'm'
    [0x00,0x00,0x1E,0x11,0x11,0x11,0x11], // 110 'n'
    [0x00,0x00,0x0E,0x11,0x11,0x11,0x0E], // 111 'o'
    [0x00,0x00,0x1E,0x11,0x1E,0x10,0x10], // 112 'p'
    [0x00,0x00,0x0F,0x11,0x0F,0x01,0x01], // 113 'q'
    [0x00,0x00,0x16,0x19,0x10,0x10,0x10], // 114 'r'
    [0x00,0x00,0x0F,0x10,0x0E,0x01,0x1E], // 115 's'
    [0x08,0x08,0x1E,0x08,0x08,0x09,0x06], // 116 't'
    [0x00,0x00,0x11,0x11,0x11,0x13,0x0D], // 117 'u'
    [0x00,0x00,0x11,0x11,0x11,0x0A,0x04], // 118 'v'
    [0x00,0x00,0x11,0x11,0x15,0x15,0x0A], // 119 'w'
    [0x00,0x00,0x11,0x0A,0x04,0x0A,0x11], // 120 'x'
    [0x00,0x00,0x11,0x11,0x0F,0x01,0x0E], // 121 'y'
    [0x00,0x00,0x1F,0x02,0x04,0x08,0x1F], // 122 'z'
    [0x02,0x04,0x04,0x08,0x04,0x04,0x02], // 123 '{'
    [0x04,0x04,0x04,0x04,0x04,0x04,0x04], // 124 '|'
    [0x08,0x04,0x04,0x02,0x04,0x04,0x08], // 125 '}'
    [0x00,0x00,0x08,0x15,0x02,0x00,0x00], // 126 '~'
    [0x1F,0x1F,0x1F,0x1F,0x1F,0x1F,0x1F], // 127 DEL (solid block)
];
