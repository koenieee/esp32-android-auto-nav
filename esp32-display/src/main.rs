//! ESP32-S3 Thin Display Client for WT32-SC01 Plus
//!
//! Receives RGB565 display strips over SPI from a Raspberry Pi Zero 2 W
//! and sends touch events back. The Pi runs Android Auto; this ESP32
//! is just the display + touch peripheral.
//!
//! Architecture:
//!   Pi (SPI master) ──MOSI──► ESP32 (SPI slave) → ST7796 LCD
//!   Pi (SPI master) ◄──MISO── ESP32 (SPI slave) ← FT6336U touch

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use esp_idf_hal::gpio::PinDriver;
use esp_idf_hal::peripherals::Peripherals;
use esp_idf_sys as sys;

mod display;
mod touch;

use spi_protocol::{self as proto, Command, TouchAction};

/// Latest touch state, shared between touch polling thread and SPI handler.
static TOUCH_STATE: Mutex<(TouchAction, u16, u16)> =
    Mutex::new((TouchAction::None, 0, 0));

/// Tracks whether a touch press is active (for DRAG vs PRESS detection).
static TOUCH_ACTIVE: AtomicBool = AtomicBool::new(false);

fn main() -> Result<()> {
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    log::info!("=== ESP32 Thin Display Client (WT32-SC01 Plus) ===");
    log::info!("Waiting for SPI commands from Raspberry Pi...");

    let peripherals = Peripherals::take().context("taking peripherals")?;

    // Initialize display
    let lcd = display::Display::init(peripherals.pins.gpio4, peripherals.pins.gpio45)
        .context("initializing display")?;
    lcd.fill_color(0x0000); // Black screen
    log::info!("Display ready");

    // Initialize touch controller
    let touch_driver = touch::Touch::new(
        peripherals.i2c0,
        peripherals.pins.gpio6,
        peripherals.pins.gpio5,
    )
    .context("initializing touch")?;

    // Set READY pin high to signal Pi that we're initialized
    let mut ready_pin =
        PinDriver::output(peripherals.pins.gpio14).context("initializing READY pin")?;
    ready_pin.set_high()?;

    // Spawn touch polling thread
    let _touch_thread = thread::Builder::new()
        .name("touch-poll".into())
        .stack_size(4096)
        .spawn(move || {
            touch_poll_loop(touch_driver);
        })
        .context("spawning touch thread")?;

    // Main loop: SPI slave receives commands from Pi
    spi_slave_loop(lcd, ready_pin)?;

    Ok(())
}

/// Poll the FT6336U touch controller and update shared state.
fn touch_poll_loop(mut touch: touch::Touch<'_>) {
    loop {
        if let Some(event) = touch.poll() {
            let action = if event.pressed {
                if TOUCH_ACTIVE.load(Ordering::Relaxed) {
                    TouchAction::Drag
                } else {
                    TOUCH_ACTIVE.store(true, Ordering::Relaxed);
                    TouchAction::Press
                }
            } else {
                TOUCH_ACTIVE.store(false, Ordering::Relaxed);
                TouchAction::Release
            };

            if let Ok(mut state) = TOUCH_STATE.lock() {
                *state = (action, event.x, event.y);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// SPI slave main loop. Receives display strip commands and sends touch responses.
///
/// Uses ESP-IDF SPI slave driver. The Pi sends framed commands:
/// - DisplayStrip: header + 38400 bytes of RGB565 pixel data
/// - PollTouch: header only, ESP32 responds with touch state
/// - FillColor: header with color value
fn spi_slave_loop(
    lcd: display::Display,
    mut ready_pin: PinDriver<'_, impl esp_idf_hal::gpio::OutputPin, esp_idf_hal::gpio::Output>,
) -> Result<()> {
    unsafe {
        // Configure SPI2 (FSPI) as slave
        let bus_config = sys::spi_bus_config_t {
            mosi_io_num: proto::pins::ESP32_SPI_MOSI,
            miso_io_num: proto::pins::ESP32_SPI_MISO,
            sclk_io_num: proto::pins::ESP32_SPI_CLK,
            quadwp_io_num: -1,
            quadhd_io_num: -1,
            data4_io_num: -1,
            data5_io_num: -1,
            data6_io_num: -1,
            data7_io_num: -1,
            max_transfer_sz: proto::SPI_FRAME_SIZE as i32,
            flags: sys::SPICOMMON_BUSFLAG_SLAVE,
            isr_cpu_id: sys::esp_intr_cpu_affinity_t_ESP_INTR_CPU_AFFINITY_AUTO,
            intr_flags: 0,
        };

        let slave_config = sys::spi_slave_interface_config_t {
            spics_io_num: proto::pins::ESP32_SPI_CS,
            flags: 0,
            queue_size: 2,
            mode: 0, // SPI mode 0 (CPOL=0, CPHA=0)
            post_setup_cb: None,
            post_trans_cb: None,
        };

        let ret = sys::spi_slave_initialize(
            sys::spi_host_device_t_SPI2_HOST,
            &bus_config,
            &slave_config,
            sys::spi_common_dma_t_SPI_DMA_CH_AUTO,
        );
        if ret != sys::ESP_OK {
            anyhow::bail!("SPI slave init failed: 0x{:x}", ret);
        }
        log::info!("SPI slave initialized on SPI2 (FSPI)");

        // Allocate DMA-capable receive buffer
        let rx_buf = sys::heap_caps_malloc(
            proto::SPI_FRAME_SIZE,
            sys::MALLOC_CAP_DMA | sys::MALLOC_CAP_INTERNAL,
        ) as *mut u8;
        if rx_buf.is_null() {
            anyhow::bail!("Failed to allocate SPI RX buffer");
        }

        // Allocate DMA-capable transmit buffer (for touch responses)
        let tx_buf = sys::heap_caps_malloc(
            proto::TOUCH_RESPONSE_SIZE,
            sys::MALLOC_CAP_DMA | sys::MALLOC_CAP_INTERNAL,
        ) as *mut u8;
        if tx_buf.is_null() {
            anyhow::bail!("Failed to allocate SPI TX buffer");
        }

        let mut buf_idx: usize = 0;

        loop {
            // Signal ready for new transaction
            ready_pin.set_high()?;

            // Prepare a slave transaction to receive up to a full frame
            let mut trans: sys::spi_slave_transaction_t = std::mem::zeroed();
            trans.length = (proto::SPI_FRAME_SIZE * 8) as u32; // in bits
            trans.rx_buffer = rx_buf as *mut std::ffi::c_void;
            trans.tx_buffer = tx_buf as *mut std::ffi::c_void;

            let ret = sys::spi_slave_transmit(
                sys::spi_host_device_t_SPI2_HOST,
                &mut trans,
                sys::TickType_t::MAX,
            );
            
            // Transaction done (CS went high), signal busy
            ready_pin.set_low()?;

            if ret != sys::ESP_OK {
                log::warn!("SPI slave transaction failed: 0x{:x}", ret);
                continue;
            }

            let rx_len = (trans.trans_len / 8) as usize;
            if rx_len < proto::HEADER_SIZE {
                continue;
            }

            // Parse header
            let header_buf = std::slice::from_raw_parts(rx_buf, proto::HEADER_SIZE);
            let (cmd, arg1, arg2) = match proto::decode_header(header_buf) {
                Some(v) => v,
                None => continue, // Bad magic
            };

            match cmd {
                Command::DisplayStrip => {
                    let strip_y = arg1;
                    let strip_h = arg2;
                    let expected_payload = proto::DISPLAY_WIDTH as usize * strip_h as usize * 2;

                    if rx_len < proto::HEADER_SIZE + expected_payload {
                        log::warn!("DisplayStrip: short payload ({} < {})", rx_len, proto::HEADER_SIZE + expected_payload);
                        continue;
                    }

                    // Copy received pixel data directly into DMA staging buffer
                    let dma_buf = lcd.dma_stage_mut(buf_idx);
                    std::ptr::copy_nonoverlapping(
                        rx_buf.add(proto::HEADER_SIZE),
                        dma_buf.as_mut_ptr(),
                        expected_payload,
                    );
                    lcd.flush_strip(strip_y, strip_h, buf_idx);
                    buf_idx ^= 1; // Alternate DMA buffers
                }

                Command::FillColor => {
                    let color = arg1;
                    lcd.fill_color(color);
                }

                Command::PollTouch => {
                    // Prepare touch response for next transaction
                    let (action, x, y) = *TOUCH_STATE.lock().unwrap();
                    let resp = std::slice::from_raw_parts_mut(tx_buf, proto::TOUCH_RESPONSE_SIZE);
                    proto::encode_touch_response(resp, action, x, y);

                    // Clear the touch state after reading (Release is one-shot)
                    if action == TouchAction::Release {
                        if let Ok(mut state) = TOUCH_STATE.lock() {
                            state.0 = TouchAction::None;
                        }
                    }
                }

                Command::SetBacklight => {
                    // TODO: PWM backlight control
                    log::info!("SetBacklight: {}", arg1);
                }

                Command::Nop => {}
            }
        }
    }
}
