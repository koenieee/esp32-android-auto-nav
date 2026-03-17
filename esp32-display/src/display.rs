//! Minimal ST7796 display driver for WT32-SC01 Plus.
//!
//! Adapted from the main project's display.rs — same hardware, same driver,
//! but stripped down to just pixel output (no nav-only text rendering).

use std::ffi::c_void;
use std::ptr;

use anyhow::{bail, Context, Result};
use esp_idf_hal::gpio::PinDriver;
use esp_idf_sys as sys;

/// Display dimensions (landscape)
pub const DISPLAY_WIDTH: u16 = 480;
pub const DISPLAY_HEIGHT: u16 = 320;
pub const DISPLAY_PIXELS: usize = DISPLAY_WIDTH as usize * DISPLAY_HEIGHT as usize;

/// Height of each DMA strip (lines). Matches spi-protocol::STRIP_LINES.
pub const STRIP_LINES: usize = 40;
const STRIP_BYTES: usize = DISPLAY_WIDTH as usize * STRIP_LINES * 2;

// WT32-SC01 Plus GPIO pin assignments (I80 parallel bus)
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

/// Display handle.
pub struct Display {
    panel_handle: sys::esp_lcd_panel_handle_t,
    io_handle: sys::esp_lcd_panel_io_handle_t,
    /// Double DMA staging buffers in internal SRAM.
    dma_stage: [*mut u8; 2],
}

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

            // Backlight ON
            let mut bl_pin = PinDriver::output(backlight_pin)?;
            bl_pin.set_high()?;
            std::mem::forget(bl_pin);

            let bus_handle = Self::init_i80_bus()?;
            let io_handle = Self::init_panel_io(bus_handle)?;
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
                bail!("Failed to allocate DMA stage buffers");
            }

            log::info!(
                "ST7796 display initialized ({}×{}, DMA stage {}B×2)",
                DISPLAY_WIDTH, DISPLAY_HEIGHT, STRIP_BYTES
            );

            Ok(Self {
                panel_handle,
                io_handle,
                dma_stage: [dma_stage_0, dma_stage_1],
            })
        }
    }

    /// Get a mutable slice into one of the DMA staging buffers.
    pub fn dma_stage_mut(&self, idx: usize) -> &mut [u8] {
        debug_assert!(idx < 2);
        unsafe { std::slice::from_raw_parts_mut(self.dma_stage[idx], STRIP_BYTES) }
    }

    /// Push one strip from a DMA staging buffer to the LCD.
    pub fn flush_strip(&self, y: u16, h: u16, buf_idx: usize) {
        let len = DISPLAY_WIDTH as usize * h as usize * 2;
        unsafe {
            Self::flush_pixels(
                self.io_handle,
                0,
                y,
                DISPLAY_WIDTH,
                y + h,
                self.dma_stage[buf_idx],
                len,
            );
        }
    }

    /// Fill entire screen with a solid RGB565 color.
    pub fn fill_color(&self, color: u16) {
        let pixels = DISPLAY_WIDTH as usize * STRIP_LINES;
        unsafe {
            let stage_u16 = self.dma_stage[0] as *mut u16;
            for i in 0..pixels {
                *stage_u16.add(i) = color;
            }
        }
        for y in (0..DISPLAY_HEIGHT).step_by(STRIP_LINES) {
            let h = STRIP_LINES.min((DISPLAY_HEIGHT - y) as usize) as u16;
            let len = DISPLAY_WIDTH as usize * h as usize * 2;
            unsafe {
                Self::flush_pixels(self.io_handle, 0, y, DISPLAY_WIDTH, y + h, self.dma_stage[0], len);
            }
        }
    }

    // --- Private initialization helpers (identical to main project) ---

    unsafe fn init_i80_bus() -> Result<sys::esp_lcd_i80_bus_handle_t> {
        let bus_config = sys::esp_lcd_i80_bus_config_t {
            clk_src: sys::soc_periph_lcd_clk_src_t_LCD_CLK_SRC_PLL160M,
            dc_gpio_num: PIN_DC,
            wr_gpio_num: PIN_WR,
            data_gpio_nums: [
                PIN_D0, PIN_D1, PIN_D2, PIN_D3, PIN_D4, PIN_D5, PIN_D6, PIN_D7,
                -1, -1, -1, -1, -1, -1, -1, -1,
            ],
            bus_width: 8,
            max_transfer_bytes: STRIP_BYTES,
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
        io_config.pclk_hz = 40_000_000;
        io_config.trans_queue_depth = 2;
        io_config.lcd_cmd_bits = 8;
        io_config.lcd_param_bits = 8;
        io_config.on_color_trans_done = None;
        io_config.user_ctx = ptr::null_mut();
        io_config.dc_levels.set_dc_idle_level(0);
        io_config.dc_levels.set_dc_cmd_level(0);
        io_config.dc_levels.set_dc_dummy_level(0);
        io_config.dc_levels.set_dc_data_level(1);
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
        panel_config.reset_gpio_num = -1;
        panel_config.bits_per_pixel = 16;
        panel_config.__bindgen_anon_1.rgb_ele_order =
            sys::lcd_rgb_element_order_t_LCD_RGB_ELEMENT_ORDER_RGB;

        let mut panel_handle: sys::esp_lcd_panel_handle_t = ptr::null_mut();
        let ret = sys::esp_lcd_new_panel_st7789(io_handle, &panel_config, &mut panel_handle);
        if ret != sys::ESP_OK {
            bail!("Failed to create panel: 0x{:x}", ret);
        }

        sys::esp_lcd_panel_reset(panel_handle);
        std::thread::sleep(std::time::Duration::from_millis(100));

        // ST7796 vendor init commands
        Self::send_cmd(io_handle, 0xF0, &[0xC3]);
        Self::send_cmd(io_handle, 0xF0, &[0x96]);
        Self::send_cmd(io_handle, 0xB4, &[0x01]);
        Self::send_cmd(io_handle, 0xB6, &[0x80, 0x22, 0x3B]);
        Self::send_cmd(io_handle, 0xE8, &[0x40, 0x8A, 0x00, 0x00, 0x29, 0x19, 0xA5, 0x33]);
        Self::send_cmd(io_handle, 0xC1, &[0x06]);
        Self::send_cmd(io_handle, 0xC2, &[0xA7]);
        Self::send_cmd(io_handle, 0xC5, &[0x18]);
        std::thread::sleep(std::time::Duration::from_millis(120));
        Self::send_cmd(io_handle, 0xE0, &[
            0xF0, 0x09, 0x0B, 0x06, 0x04, 0x15, 0x2F,
            0x54, 0x42, 0x3C, 0x17, 0x14, 0x18, 0x1B,
        ]);
        Self::send_cmd(io_handle, 0xE1, &[
            0xE0, 0x09, 0x0B, 0x06, 0x04, 0x03, 0x2B,
            0x43, 0x42, 0x3B, 0x16, 0x14, 0x17, 0x1B,
        ]);
        std::thread::sleep(std::time::Duration::from_millis(120));
        Self::send_cmd(io_handle, 0xF0, &[0x3C]);
        Self::send_cmd(io_handle, 0xF0, &[0x69]);
        Self::send_cmd(io_handle, 0x11, &[]);
        std::thread::sleep(std::time::Duration::from_millis(130));
        Self::send_cmd(io_handle, 0x3A, &[0x55]);
        sys::esp_lcd_panel_invert_color(panel_handle, true);
        sys::esp_lcd_panel_swap_xy(panel_handle, true);
        sys::esp_lcd_panel_mirror(panel_handle, false, true);
        sys::esp_lcd_panel_set_gap(panel_handle, 0, 0);
        Self::send_cmd(io_handle, 0x38, &[]);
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
        x_start: u16,
        y_start: u16,
        x_end: u16,
        y_end: u16,
        data: *const u8,
        data_len: usize,
    ) {
        let caset: [u8; 4] = [
            (x_start >> 8) as u8, (x_start & 0xFF) as u8,
            ((x_end - 1) >> 8) as u8, ((x_end - 1) & 0xFF) as u8,
        ];
        sys::esp_lcd_panel_io_tx_param(io_handle, 0x2A, caset.as_ptr() as *const c_void, 4);
        let raset: [u8; 4] = [
            (y_start >> 8) as u8, (y_start & 0xFF) as u8,
            ((y_end - 1) >> 8) as u8, ((y_end - 1) & 0xFF) as u8,
        ];
        sys::esp_lcd_panel_io_tx_param(io_handle, 0x2B, raset.as_ptr() as *const c_void, 4);
        sys::esp_lcd_panel_io_tx_color(io_handle, 0x2C, data as *const c_void, data_len);
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        for buf in &self.dma_stage {
            if !buf.is_null() {
                unsafe {
                    sys::heap_caps_free(*buf as *mut c_void);
                }
            }
        }
    }
}
