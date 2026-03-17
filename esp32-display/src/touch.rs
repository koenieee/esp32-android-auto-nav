//! FT6336U capacitive touch driver for WT32-SC01 Plus.
//!
//! Same as the main project's touch.rs — reads raw x/y from I2C.

use esp_idf_hal::i2c::{I2cConfig, I2cDriver};
use esp_idf_hal::units::KiloHertz;

use anyhow::Result;

const FT6336U_ADDR: u8 = 0x38;
const REG_NUM_TOUCHES: u8 = 0x02;

/// A touch event with display-coordinate x/y.
#[derive(Debug, Clone, Copy)]
pub struct TouchEvent {
    pub x: u16,
    pub y: u16,
    pub pressed: bool,
}

/// FT6336U touch driver.
pub struct Touch<'d> {
    i2c: I2cDriver<'d>,
    last_pressed: bool,
    last_x: u16,
    last_y: u16,
}

impl<'d> Touch<'d> {
    pub fn new(
        i2c: impl esp_idf_hal::i2c::I2c + 'd,
        sda: impl esp_idf_hal::gpio::InputPin + esp_idf_hal::gpio::OutputPin + 'd,
        scl: impl esp_idf_hal::gpio::InputPin + esp_idf_hal::gpio::OutputPin + 'd,
    ) -> Result<Self> {
        let config = I2cConfig::new().baudrate(KiloHertz(400).into());
        let i2c = I2cDriver::new(i2c, sda, scl, &config)?;
        log::info!("FT6336U touch controller initialized");
        Ok(Self {
            i2c,
            last_pressed: false,
            last_x: 0,
            last_y: 0,
        })
    }

    /// Poll for touch. Returns Some(event) on press, release, or drag.
    /// Coordinates are in landscape display space (480×320).
    pub fn poll(&mut self) -> Option<TouchEvent> {
        let mut buf = [0u8; 5];
        if self.i2c.write_read(FT6336U_ADDR, &[REG_NUM_TOUCHES], &mut buf, 100).is_err() {
            if self.last_pressed {
                self.last_pressed = false;
                return Some(TouchEvent {
                    x: self.last_x,
                    y: self.last_y,
                    pressed: false,
                });
            }
            return None;
        }

        let num_touches = buf[0] & 0x0F;
        if num_touches == 0 {
            if self.last_pressed {
                self.last_pressed = false;
                return Some(TouchEvent {
                    x: self.last_x,
                    y: self.last_y,
                    pressed: false,
                });
            }
            return None;
        }

        // Parse touch point 1 (buf[1..5] = XH, XL, YH, YL)
        let raw_x = (((buf[1] & 0x0F) as u16) << 8) | (buf[2] as u16);
        let raw_y = (((buf[3] & 0x0F) as u16) << 8) | (buf[4] as u16);

        // FT6336U reports in portrait orientation. Convert to landscape:
        // landscape_x = 479 - raw_y, landscape_y = raw_x
        let x = 479u16.saturating_sub(raw_y);
        let y = raw_x;

        self.last_x = x;
        self.last_y = y;
        self.last_pressed = true;

        Some(TouchEvent {
            x,
            y,
            pressed: true,
        })
    }
}
