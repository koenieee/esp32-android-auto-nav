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

/// Height of each DMA strip (lines). Tradeoff: larger = fewer DMA calls, more SRAM.
/// 20 lines × 480 × 2 = 19,200 bytes of internal SRAM.
const STRIP_LINES: usize = 20;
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
    /// DMA staging buffer in internal SRAM (NOT PSRAM).
    /// PSRAM data can't be DMA'd directly on ESP32-S3 I80 bus reliably.
    /// We copy strip-by-strip: PSRAM → stage → DMA → display.
    dma_stage: *mut u8,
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

            // Allocate DMA staging buffer in internal SRAM
            let dma_stage = sys::heap_caps_malloc(
                STRIP_BYTES,
                sys::MALLOC_CAP_DMA | sys::MALLOC_CAP_INTERNAL,
            ) as *mut u8;
            if dma_stage.is_null() {
                bail!("Failed to allocate {}B DMA stage buffer in internal SRAM", STRIP_BYTES);
            }

            log::info!("ST7796 display initialized ({}×{}, DMA stage {}B)", DISPLAY_WIDTH, DISPLAY_HEIGHT, STRIP_BYTES);

            Ok(Self { panel_handle, io_handle, dma_stage })
        }
    }

    /// Write a full-screen RGB565 framebuffer to the display.
    ///
    /// `data` must be exactly DISPLAY_WIDTH × DISPLAY_HEIGHT × 2 bytes.
    /// Copies through internal SRAM staging buffer for DMA compatibility
    /// (PSRAM data can't be DMA'd reliably on the I80 bus).
    pub fn draw_rgb565(&self, data: &[u8]) {
        debug_assert_eq!(data.len(), DISPLAY_PIXELS * 2);

        for y in (0..DISPLAY_HEIGHT as usize).step_by(STRIP_LINES) {
            let h = STRIP_LINES.min(DISPLAY_HEIGHT as usize - y);
            let offset = y * DISPLAY_WIDTH as usize * 2;
            let len = DISPLAY_WIDTH as usize * h * 2;

            // Copy from PSRAM → internal SRAM staging buffer
            unsafe {
                ptr::copy_nonoverlapping(
                    data[offset..].as_ptr(),
                    self.dma_stage,
                    len,
                );
                Self::flush_pixels(
                    self.io_handle,
                    0, y as u16,
                    DISPLAY_WIDTH, (y + h) as u16,
                    self.dma_stage,
                    len,
                );
            }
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
    pub fn fill_color(&self, color: u16) {
        // Fill the DMA staging buffer with the color
        let pixels = DISPLAY_WIDTH as usize * STRIP_LINES;
        unsafe {
            let stage_u16 = self.dma_stage as *mut u16;
            for i in 0..pixels {
                *stage_u16.add(i) = color;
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
                    self.dma_stage,
                    len,
                );
            }
        }
    }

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
        io_config.trans_queue_depth = 1; // Blocking: wait for DMA to finish before reusing stage buffer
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
        if !self.dma_stage.is_null() {
            unsafe { sys::heap_caps_free(self.dma_stage as *mut c_void); }
        }
    }
}
