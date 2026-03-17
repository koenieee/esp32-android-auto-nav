//! SPI master driver for communicating with the ESP32 display.
//!
//! Uses Linux spidev to send display strips and receive touch events.

use anyhow::{Context, Result};
use rppal::gpio::{Gpio, InputPin, Level};
use spidev::{SpiModeFlags, Spidev, SpidevOptions, SpidevTransfer};

use spi_protocol::{self as proto, TouchAction};

/// SPI link to the ESP32 display peripheral.
pub struct DisplayLink {
    spi: Spidev,
    ready_pin: InputPin,
    /// Reusable send buffer: header + one strip of pixels
    tx_buf: Vec<u8>,
    /// Reusable receive buffer for touch responses
    rx_buf: Vec<u8>,
}

impl DisplayLink {
    /// Open the SPI device and configure the READY input pin.
    ///
    /// `spi_device`: e.g. "/dev/spidev0.0" for SPI0 CE0.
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

    /// Check if the ESP32 is ready (READY pin high).
    pub fn is_ready(&self) -> bool {
        self.ready_pin.read() == Level::High
    }

    /// Wait until the ESP32 signals READY (with timeout).
    pub fn wait_ready(&self, timeout_ms: u64) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed().as_millis() < timeout_ms as u128 {
            if self.is_ready() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        false
    }

    /// Send a strip of RGB565 pixel data to the ESP32 display.
    ///
    /// `strip_y`: starting row on the display (0-based).
    /// `strip_h`: number of rows in this strip.
    /// `pixels`: RGB565 pixel data, must be `DISPLAY_WIDTH * strip_h * 2` bytes.
    pub fn send_strip(&mut self, strip_y: u16, strip_h: u16, pixels: &[u8]) -> Result<()> {
        let expected_len = proto::DISPLAY_WIDTH as usize * strip_h as usize * 2;
        assert_eq!(pixels.len(), expected_len, "pixel data size mismatch");

        // Encode header
        proto::encode_strip_header(&mut self.tx_buf, strip_y, strip_h);

        // Copy pixel data after header
        self.tx_buf[proto::HEADER_SIZE..proto::HEADER_SIZE + expected_len]
            .copy_from_slice(pixels);

        let total_len = proto::HEADER_SIZE + expected_len;
        let mut transfer = SpidevTransfer::write(&self.tx_buf[..total_len]);
        self.spi
            .transfer(&mut transfer)
            .context("SPI send_strip transfer")?;

        Ok(())
    }

    /// Send a full frame of RGB565 pixels, split into strips.
    ///
    /// `frame`: full frame RGB565 data, `DISPLAY_WIDTH * DISPLAY_HEIGHT * 2` bytes.
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        let frame_bytes = proto::DISPLAY_WIDTH as usize * proto::DISPLAY_HEIGHT as usize * 2;
        assert_eq!(frame.len(), frame_bytes, "frame size mismatch");

        let strip_h = proto::STRIP_LINES;

        for y in (0..proto::DISPLAY_HEIGHT).step_by(strip_h as usize) {
            let h = strip_h.min(proto::DISPLAY_HEIGHT - y);
            let offset = y as usize * proto::DISPLAY_WIDTH as usize * 2;
            let len = proto::DISPLAY_WIDTH as usize * h as usize * 2;
            self.send_strip(y, h, &frame[offset..offset + len])?;
        }

        Ok(())
    }

    /// Fill the entire display with a solid RGB565 color.
    pub fn fill_color(&mut self, color: u16) -> Result<()> {
        proto::encode_fill_color(&mut self.tx_buf, color);
        let mut transfer = SpidevTransfer::write(&self.tx_buf[..proto::HEADER_SIZE]);
        self.spi
            .transfer(&mut transfer)
            .context("SPI fill_color transfer")?;
        Ok(())
    }

    /// Poll for a touch event from the ESP32.
    ///
    /// Sends a PollTouch command and reads the response simultaneously.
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
