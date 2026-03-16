//! Minimal FT6336U capacitive touch driver for WT32-SC01 Plus.
//!
//! Reads touch coordinates via I2C. No gesture detection,
//! just raw x/y + press/release.

use esp_idf_hal::i2c::{I2cConfig, I2cDriver};
use esp_idf_hal::units::KiloHertz;

use anyhow::Result;

const FT6336U_ADDR: u8 = 0x38;
const REG_NUM_TOUCHES: u8 = 0x02;
const REG_TOUCH1_XH: u8 = 0x03;

/// A touch event.
#[derive(Debug, Clone, Copy)]
pub struct TouchEvent {
    pub x: u16,
    pub y: u16,
    pub pressed: bool,
}

/// Simple FT6336U touch driver.
pub struct Touch<'d> {
    i2c: I2cDriver<'d>,
    last_pressed: bool,
    last_x: u16,
    last_y: u16,
}

impl<'d> Touch<'d> {
    /// Initialize the touch controller on I2C (SDA=GPIO6, SCL=GPIO5).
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

    /// Poll for touch. Returns Some(event) on press, release, or drag (while pressed).
    pub fn poll(&mut self) -> Option<TouchEvent> {
        let mut buf = [0u8; 5]; // num_touches + 4 bytes for touch1
        if self.i2c.write_read(FT6336U_ADDR, &[REG_NUM_TOUCHES], &mut buf, 100).is_err() {
            // I2C error — treat as no touch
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
        let x = (((buf[1] & 0x0F) as u16) << 8) | (buf[2] as u16);
        let y = (((buf[3] & 0x0F) as u16) << 8) | (buf[4] as u16);

        self.last_x = x;
        self.last_y = y;
        self.last_pressed = true;

        // Always emit while pressed (press + drag + drag + ... until release)
        Some(TouchEvent {
            x,
            y,
            pressed: true,
        })
    }
}
