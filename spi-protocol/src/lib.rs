//! Shared SPI wire protocol between Pi Zero 2 W headunit and ESP32 display.
//!
//! The Pi acts as SPI master, the ESP32 as SPI slave.
//! Communication is half-duplex using a simple framed protocol:
//!
//! ## Pi → ESP32 (display frames)
//!
//! Each SPI transaction carries one strip of RGB565 pixel data:
//!
//! ```text
//! [MAGIC: u16][cmd: u8][strip_y: u16][strip_h: u16][reserved: u8][payload...]
//! ```
//!
//! ## ESP32 → Pi (touch events)
//!
//! Touch events are sent in response to a poll command:
//!
//! ```text
//! [MAGIC: u16][event_type: u8][x: u16][y: u16][reserved: u8]
//! ```

#![no_std]

/// Protocol magic bytes (ASCII "AA" = Android Auto)
pub const MAGIC: u16 = 0x4141;

/// Header size in bytes
pub const HEADER_SIZE: usize = 8;

/// Display dimensions (WT32-SC01 Plus landscape)
pub const DISPLAY_WIDTH: u16 = 480;
pub const DISPLAY_HEIGHT: u16 = 320;

/// Strip height — matches ESP32's DMA strip size
pub const STRIP_LINES: u16 = 40;

/// Bytes per strip: 480 × 40 × 2 (RGB565)
pub const STRIP_BYTES: usize = DISPLAY_WIDTH as usize * STRIP_LINES as usize * 2;

/// Maximum SPI clock speed (Hz). The ESP32-S3 SPI slave supports up to 80 MHz
/// but reliable operation over wires typically requires <= 40 MHz.
pub const SPI_CLOCK_HZ: u32 = 20_000_000; // 20 MHz — conservative for jumper wires

/// SPI transaction size: header + one strip of pixels
pub const SPI_FRAME_SIZE: usize = HEADER_SIZE + STRIP_BYTES;

/// Touch response size
pub const TOUCH_RESPONSE_SIZE: usize = 8;

// ---------------------------------------------------------------------------
// Commands (Pi → ESP32)
// ---------------------------------------------------------------------------

/// Command IDs sent from Pi to ESP32
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Command {
    /// No-op / keepalive
    Nop = 0x00,
    /// Send a display strip: header + STRIP_BYTES of RGB565 data
    DisplayStrip = 0x01,
    /// Fill entire screen with a solid color (payload: 2 bytes RGB565)
    FillColor = 0x02,
    /// Poll for touch events (ESP32 responds with TouchResponse)
    PollTouch = 0x10,
    /// Set backlight brightness (payload: 1 byte, 0-255)
    SetBacklight = 0x20,
}

impl Command {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x00 => Some(Self::Nop),
            0x01 => Some(Self::DisplayStrip),
            0x02 => Some(Self::FillColor),
            0x10 => Some(Self::PollTouch),
            0x20 => Some(Self::SetBacklight),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Touch event types (ESP32 → Pi)
// ---------------------------------------------------------------------------

/// Touch action types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TouchAction {
    /// No touch detected
    None = 0x00,
    /// Finger pressed down
    Press = 0x01,
    /// Finger moved while pressed
    Drag = 0x02,
    /// Finger released
    Release = 0x03,
}

impl TouchAction {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x00 => Some(Self::None),
            0x01 => Some(Self::Press),
            0x02 => Some(Self::Drag),
            0x03 => Some(Self::Release),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Frame encoding / decoding (no_std compatible)
// ---------------------------------------------------------------------------

/// Encode a DisplayStrip header into a buffer.
/// Returns the number of header bytes written (HEADER_SIZE).
pub fn encode_strip_header(buf: &mut [u8], strip_y: u16, strip_h: u16) {
    assert!(buf.len() >= HEADER_SIZE);
    buf[0] = (MAGIC >> 8) as u8;
    buf[1] = (MAGIC & 0xFF) as u8;
    buf[2] = Command::DisplayStrip as u8;
    buf[3] = (strip_y >> 8) as u8;
    buf[4] = (strip_y & 0xFF) as u8;
    buf[5] = (strip_h >> 8) as u8;
    buf[6] = (strip_h & 0xFF) as u8;
    buf[7] = 0; // reserved
}

/// Encode a FillColor command.
pub fn encode_fill_color(buf: &mut [u8], color: u16) {
    assert!(buf.len() >= HEADER_SIZE);
    buf[0] = (MAGIC >> 8) as u8;
    buf[1] = (MAGIC & 0xFF) as u8;
    buf[2] = Command::FillColor as u8;
    buf[3] = (color >> 8) as u8;
    buf[4] = (color & 0xFF) as u8;
    buf[5] = 0;
    buf[6] = 0;
    buf[7] = 0;
}

/// Encode a PollTouch command.
pub fn encode_poll_touch(buf: &mut [u8]) {
    assert!(buf.len() >= HEADER_SIZE);
    buf[0] = (MAGIC >> 8) as u8;
    buf[1] = (MAGIC & 0xFF) as u8;
    buf[2] = Command::PollTouch as u8;
    buf[3] = 0;
    buf[4] = 0;
    buf[5] = 0;
    buf[6] = 0;
    buf[7] = 0;
}

/// Decode a received header. Returns (command, arg1_u16, arg2_u16).
/// Returns None if magic doesn't match.
pub fn decode_header(buf: &[u8]) -> Option<(Command, u16, u16)> {
    if buf.len() < HEADER_SIZE {
        return None;
    }
    let magic = ((buf[0] as u16) << 8) | buf[1] as u16;
    if magic != MAGIC {
        return None;
    }
    let cmd = Command::from_u8(buf[2])?;
    let arg1 = ((buf[3] as u16) << 8) | buf[4] as u16;
    let arg2 = ((buf[5] as u16) << 8) | buf[6] as u16;
    Some((cmd, arg1, arg2))
}

/// Encode a touch response (ESP32 → Pi).
pub fn encode_touch_response(buf: &mut [u8], action: TouchAction, x: u16, y: u16) {
    assert!(buf.len() >= TOUCH_RESPONSE_SIZE);
    buf[0] = (MAGIC >> 8) as u8;
    buf[1] = (MAGIC & 0xFF) as u8;
    buf[2] = action as u8;
    buf[3] = (x >> 8) as u8;
    buf[4] = (x & 0xFF) as u8;
    buf[5] = (y >> 8) as u8;
    buf[6] = (y & 0xFF) as u8;
    buf[7] = 0; // reserved
}

/// Decode a touch response. Returns (action, x, y) or None.
pub fn decode_touch_response(buf: &[u8]) -> Option<(TouchAction, u16, u16)> {
    if buf.len() < TOUCH_RESPONSE_SIZE {
        return None;
    }
    let magic = ((buf[0] as u16) << 8) | buf[1] as u16;
    if magic != MAGIC {
        return None;
    }
    let action = TouchAction::from_u8(buf[2])?;
    let x = ((buf[3] as u16) << 8) | buf[4] as u16;
    let y = ((buf[5] as u16) << 8) | buf[6] as u16;
    Some((action, x, y))
}

/// GPIO pin assignments for the SPI link between Pi and ESP32.
///
/// Pi Zero 2 W SPI0 ↔ ESP32-S3 SPI2 (FSPI)
///
/// | Signal | Pi GPIO (BCM) | ESP32-S3 GPIO | Notes |
/// |--------|--------------|---------------|-------|
/// | SCLK   | GPIO 11      | GPIO 12       | SPI clock |
/// | MOSI   | GPIO 10      | GPIO 11       | Pi → ESP32 (display data) |
/// | MISO   | GPIO 9       | GPIO 13       | ESP32 → Pi (touch data) |
/// | CS     | GPIO 8 (CE0) | GPIO 10       | Active low |
/// | READY  | GPIO 25      | GPIO 14       | ESP32 → Pi, high = ready for data |
pub mod pins {
    // ESP32-S3 side (SPI2 / FSPI)
    pub const ESP32_SPI_CLK: i32 = 12;
    pub const ESP32_SPI_MOSI: i32 = 11;
    pub const ESP32_SPI_MISO: i32 = 13;
    pub const ESP32_SPI_CS: i32 = 10;
    pub const ESP32_READY: i32 = 14; // Output: signals Pi that ESP32 is ready

    // Raspberry Pi side (SPI0, BCM numbering)
    pub const PI_SPI_CLK: u8 = 11;
    pub const PI_SPI_MOSI: u8 = 10;
    pub const PI_SPI_MISO: u8 = 9;
    pub const PI_SPI_CS: u8 = 8;
    pub const PI_READY_INPUT: u8 = 25; // Input: reads ESP32 ready signal
}
