//! SPI master driver for communicating with the ESP32 display.
//!
//! Uses Linux spidev to send display strips and receive touch events.
//! Supports Mock and HDMI framebuffer modes for testing without hardware.

use anyhow::{Context, Result};
use rppal::gpio::{Gpio, InputPin, Level};
use spidev::{SpiModeFlags, Spidev, SpidevOptions, SpidevTransfer};
use std::time::{Duration, Instant};

use spi_protocol::{self as proto, TouchAction};
use crate::hdmi_display::HdmiDisplay;

/// Wrapper enum to support SPI, HDMI framebuffer, and Mock display modes.
pub enum DisplayLink {
    Spi(SpiDisplayLink),
    Fb(HdmiDisplay),
    Mock(MockDisplayLink),
}

impl DisplayLink {
    /// Create a new real SPI display link.
    pub fn new_spi(spi_device: &str) -> Result<Self> {
        Ok(Self::Spi(SpiDisplayLink::new(spi_device)?))
    }

    /// Create a new HDMI framebuffer display link.
    pub fn new_fb(fb_path: &str) -> Result<Self> {
        Ok(Self::Fb(HdmiDisplay::new(fb_path)?))
    }

    /// Create a new mock display link (logs to stdout, no hardware).
    pub fn new_mock() -> Self {
        Self::Mock(MockDisplayLink::new())
    }

    /// Return the native output dimensions for this display.
    /// The VideoDecoder should be initialised with these dimensions.
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Spi(_)  => (proto::DISPLAY_WIDTH as u32, proto::DISPLAY_HEIGHT as u32),
            Self::Fb(_)   => (crate::hdmi_display::HDMI_VIDEO_W, crate::hdmi_display::HDMI_VIDEO_H),
            Self::Mock(_) => (proto::DISPLAY_WIDTH as u32, proto::DISPLAY_HEIGHT as u32),
        }
    }

    /// Check if the display is ready to receive data.
    pub fn is_ready(&self) -> bool {
        match self {
            Self::Spi(inner)  => inner.is_ready(),
            Self::Fb(inner)   => inner.is_ready(),
            Self::Mock(inner) => inner.is_ready(),
        }
    }

    /// Wait until the display is ready (with timeout).
    pub fn wait_ready(&self, timeout_ms: u64) -> bool {
        match self {
            Self::Spi(inner)  => inner.wait_ready(timeout_ms),
            Self::Fb(inner)   => inner.wait_ready(timeout_ms),
            Self::Mock(inner) => inner.wait_ready(timeout_ms),
        }
    }

    /// Send a full frame of RGB565 pixels at the display's native dimensions.
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        match self {
            Self::Spi(inner)  => inner.send_frame(frame),
            Self::Fb(inner)   => inner.send_frame(frame),
            Self::Mock(inner) => inner.send_frame(frame),
        }
    }

    /// Fill the screen with a solid color.
    pub fn fill_color(&mut self, color: u16) -> Result<()> {
        match self {
            Self::Spi(inner)  => inner.fill_color(color),
            Self::Fb(inner)   => { inner.fill_color(color); Ok(()) }
            Self::Mock(inner) => inner.fill_color(color),
        }
    }

    /// Poll for touch events.
    pub fn poll_touch(&mut self) -> Result<Option<(TouchAction, u16, u16)>> {
        match self {
            Self::Spi(inner)  => inner.poll_touch(),
            Self::Fb(inner)   => inner.poll_touch(),
            Self::Mock(inner) => inner.poll_touch(),
        }
    }
}

/// Real SPI implementation.
pub struct SpiDisplayLink {
    spi: Spidev,
    ready_pin: InputPin,
    tx_buf: Vec<u8>,
    rx_buf: Vec<u8>,
}

impl SpiDisplayLink {
    pub fn new(spi_device: &str) -> Result<Self> {
        let mut spi = Spidev::open(spi_device)
            .with_context(|| format!("opening SPI device {}", spi_device))?;

        let options = SpidevOptions::new()
            .bits_per_word(8)
            .max_speed_hz(proto::SPI_CLOCK_HZ)
            .mode(SpiModeFlags::SPI_MODE_0)
            .build();
        spi.configure(&options).context("configuring SPI")?;

        let gpio = Gpio::new().context("initializing GPIO")?;
        let ready_pin = gpio
            .get(proto::pins::PI_READY_INPUT)
            .context("getting READY pin")?
            .into_input();

        log::info!(
            "SPI link opened: {} @ {} MHz, READY on GPIO{}",
            spi_device,
            proto::SPI_CLOCK_HZ / 1_000_000,
            proto::pins::PI_READY_INPUT
        );

        Ok(Self {
            spi,
            ready_pin,
            tx_buf: vec![0u8; proto::SPI_FRAME_SIZE],
            rx_buf: vec![0u8; proto::TOUCH_RESPONSE_SIZE],
        })
    }

    pub fn is_ready(&self) -> bool {
        self.ready_pin.read() == Level::High
    }

    pub fn wait_ready(&self, timeout_ms: u64) -> bool {
        let start = Instant::now();
        if self.is_ready() {
            return true;
        }
        while start.elapsed().as_millis() < timeout_ms as u128 {
            if self.is_ready() {
                return true;
            }
            if start.elapsed().as_micros() > 1000 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        false
    }

    pub fn send_strip(&mut self, strip_y: u16, strip_h: u16, pixels: &[u8]) -> Result<()> {
        if !self.wait_ready(100) {
            log::warn!("ESP32 not ready for strip at y={}", strip_y);
        }

        let expected_len = proto::DISPLAY_WIDTH as usize * strip_h as usize * 2;
        // In release mode, we might skip this assertion for speed, but it's safe to keep for now
        if pixels.len() != expected_len {
             anyhow::bail!("pixel data size mismatch: got {}, expected {}", pixels.len(), expected_len);
        }

        proto::encode_strip_header(&mut self.tx_buf, strip_y, strip_h);
        self.tx_buf[proto::HEADER_SIZE..proto::HEADER_SIZE + expected_len]
            .copy_from_slice(pixels);

        let total_len = proto::HEADER_SIZE + expected_len;
        let mut transfer = SpidevTransfer::write(&self.tx_buf[..total_len]);
        self.spi
            .transfer(&mut transfer)
            .context("SPI send_strip transfer")?;

        Ok(())
    }

    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        let frame_bytes = proto::DISPLAY_WIDTH as usize * proto::DISPLAY_HEIGHT as usize * 2;
        if frame.len() != frame_bytes {
            anyhow::bail!("frame size mismatch: got {}, expected {}", frame.len(), frame_bytes);
        }

        let strip_h = proto::STRIP_LINES;
        for y in (0..proto::DISPLAY_HEIGHT).step_by(strip_h as usize) {
            let h = strip_h.min(proto::DISPLAY_HEIGHT - y);
            let offset = y as usize * proto::DISPLAY_WIDTH as usize * 2;
            let len = proto::DISPLAY_WIDTH as usize * h as usize * 2;
            self.send_strip(y, h, &frame[offset..offset + len])?;
        }
        Ok(())
    }

    pub fn fill_color(&mut self, color: u16) -> Result<()> {
        proto::encode_fill_color(&mut self.tx_buf, color);
        let mut transfer = SpidevTransfer::write(&self.tx_buf[..proto::HEADER_SIZE]);
        self.spi
            .transfer(&mut transfer)
            .context("SPI fill_color transfer")?;
        Ok(())
    }

    pub fn poll_touch(&mut self) -> Result<Option<(TouchAction, u16, u16)>> {
        proto::encode_poll_touch(&mut self.tx_buf);
        self.rx_buf.fill(0);

        let mut transfer = SpidevTransfer::read_write(
            &self.tx_buf[..proto::TOUCH_RESPONSE_SIZE],
            &mut self.rx_buf,
        );
        self.spi
            .transfer(&mut transfer)
            .context("SPI poll_touch transfer")?;

        Ok(proto::decode_touch_response(&self.rx_buf))
    }
}

/// Mock display implementation for testing without hardware.
pub struct MockDisplayLink {
    frame_count: u32,
    last_log: Instant,
}

impl MockDisplayLink {
    pub fn new() -> Self {
        log::info!("🎭 MOCK: DisplayLink initialized (dummy mode)");
        Self {
            frame_count: 0,
            last_log: Instant::now(),
        }
    }

    pub fn is_ready(&self) -> bool {
        true
    }

    pub fn wait_ready(&self, _timeout_ms: u64) -> bool {
        true
    }

    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        self.frame_count += 1;
        // Log every 60 frames (approx 1-2 sec) to avoid spamming
        if self.frame_count % 60 == 0 || self.last_log.elapsed() > Duration::from_secs(2) {
            log::info!("🎭 MOCK: send_frame() #{} ({} bytes)", self.frame_count, frame.len());
            self.last_log = Instant::now();
        }
        Ok(())
    }

    pub fn fill_color(&mut self, color: u16) -> Result<()> {
        log::info!("🎭 MOCK: fill_color(0x{:04X})", color);
        Ok(())
    }

    pub fn poll_touch(&mut self) -> Result<Option<(TouchAction, u16, u16)>> {
        // No touch events in mock mode
        Ok(None)
    }
}
