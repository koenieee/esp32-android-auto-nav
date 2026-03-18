//! Android Auto Head Unit for Raspberry Pi Zero 2 W
//!
//! Uses the `android-auto` crate for the full protocol stack and sends
//! decoded video frames to a WT32-SC01 Plus (ESP32-S3) over SPI.
//! Touch events from the ESP32 are relayed back to the phone.
//!
//! ## Architecture
//!
//! ```text
//! Phone ──WiFi/BT──► Pi Zero 2 W
//!                      ├─ android-auto crate (TLS, protobuf, channels)
//!                      ├─ OpenH264 decode → RGB565
//!                      ├─ SPI master ──► ESP32 → ST7796 LCD
//!                      └─ SPI master ◄── ESP32 ← FT6336U touch
//! ```

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::{mpsc, Mutex, Notify};

use android_auto::{
    AndroidAutoAudioInputTrait, AndroidAutoAudioOutputTrait, AndroidAutoConfiguration,
    AndroidAutoInputChannelTrait, AndroidAutoMainTrait, AndroidAutoMessage,
    AndroidAutoNavigationTrait, AndroidAutoSensorTrait, AndroidAutoVideoChannelTrait,
    AudioChannelType, HeadUnitInfo, InputConfiguration, SendableAndroidAutoMessage,
    SensorInformation, VideoConfiguration, Wifi,
};

mod spi_display;
mod video;

use spi_protocol::TouchAction;

/// The head unit implementation.
struct PiHeadUnit {
    /// SPI link to ESP32 display (protected for async access)
    display: Arc<Mutex<spi_display::DisplayLink>>,
    /// Video decoder
    decoder: Arc<Mutex<video::VideoDecoder>>,
    /// Video configuration
    video_config: VideoConfiguration,
    /// Input configuration
    input_config: InputConfiguration,
    /// Sensor information
    sensor_info: SensorInformation,
    /// Notifier for video focus
    focus_notify: Arc<Notify>,
    /// Whether we have video focus
    has_focus: Arc<std::sync::atomic::AtomicBool>,
    /// Channel for sending messages back to the phone
    message_tx: mpsc::Sender<SendableAndroidAutoMessage>,
    /// Receiver (taken once by get_receiver)
    message_rx: Mutex<Option<mpsc::Receiver<SendableAndroidAutoMessage>>>,
}

impl PiHeadUnit {
    fn new(display: spi_display::DisplayLink) -> Self {
        let (message_tx, message_rx) = mpsc::channel(64);

        let mut sensors = HashSet::new();
        sensors.insert(Wifi::sensor_type::Enum::DRIVING_STATUS);
        sensors.insert(Wifi::sensor_type::Enum::NIGHT_DATA);

        Self {
            display: Arc::new(Mutex::new(display)),
            decoder: Arc::new(Mutex::new(
                video::VideoDecoder::new().expect("creating video decoder"),
            )),
            video_config: VideoConfiguration {
                resolution: Wifi::video_resolution::Enum::_480p,
                fps: Wifi::video_fps::Enum::_30,
                dpi: 160,
            },
            input_config: InputConfiguration {
                keycodes: vec![],
                touchscreen: Some((800, 480)),
            },
            sensor_info: SensorInformation { sensors },
            focus_notify: Arc::new(Notify::new()),
            has_focus: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            message_tx,
            message_rx: Mutex::new(Some(message_rx)),
        }
    }
}

// --- Trait implementations for android-auto crate ---

#[async_trait]
impl AndroidAutoMainTrait for PiHeadUnit {
    async fn connect(&self) {
        log::info!("Android Auto connected");
        if let Ok(mut display) = self.display.try_lock() {
            let _ = display.fill_color(0x000F); // Dark blue = connected
        }
    }

    async fn disconnect(&self) {
        log::info!("Android Auto disconnected");
        self.has_focus
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut display) = self.display.try_lock() {
            let _ = display.fill_color(0x0000); // Black = disconnected
        }
    }

    async fn get_receiver(&self) -> Option<mpsc::Receiver<SendableAndroidAutoMessage>> {
        self.message_rx.lock().await.take()
    }

    fn supports_navigation(&self) -> Option<&dyn AndroidAutoNavigationTrait> {
        Some(self)
    }
}

#[async_trait]
impl AndroidAutoVideoChannelTrait for PiHeadUnit {
    async fn receive_video(&self, data: Vec<u8>, _timestamp: Option<u64>) {
        let mut decoder = self.decoder.lock().await;
        match decoder.decode(&data) {
            Ok(Some(rgb565_frame)) => {
                let frame = rgb565_frame.to_vec();
                drop(decoder);
                let mut display = self.display.lock().await;
                if let Err(e) = display.send_frame(&frame) {
                    log::warn!("Failed to send frame to display: {}", e);
                }
            }
            Ok(None) => {}
            Err(e) => log::warn!("Video decode error: {}", e),
        }
    }

    async fn setup_video(&self) -> Result<(), ()> {
        log::info!("Video channel setup");
        Ok(())
    }

    async fn teardown_video(&self) {
        log::info!("Video channel teardown");
    }

    async fn wait_for_focus(&self) {
        self.focus_notify.notified().await;
    }

    async fn set_focus(&self, focus: bool) {
        self.has_focus
            .store(focus, std::sync::atomic::Ordering::Relaxed);
        if focus {
            self.focus_notify.notify_one();
        }
    }

    fn retrieve_video_configuration(&self) -> &VideoConfiguration {
        &self.video_config
    }
}

#[async_trait]
impl AndroidAutoInputChannelTrait for PiHeadUnit {
    async fn binding_request(&self, _scan_code: u32) -> Result<(), ()> {
        Ok(())
    }

    fn retrieve_input_configuration(&self) -> &InputConfiguration {
        &self.input_config
    }
}

#[async_trait]
impl AndroidAutoSensorTrait for PiHeadUnit {
    fn get_supported_sensors(&self) -> &SensorInformation {
        &self.sensor_info
    }

    async fn start_sensor(
        &self,
        _sensor: Wifi::sensor_type::Enum,
    ) -> Result<(), ()> {
        Ok(())
    }
}

#[async_trait]
impl AndroidAutoAudioOutputTrait for PiHeadUnit {
    async fn open_output_channel(&self, _channel: AudioChannelType) -> Result<(), ()> {
        Ok(())
    }
    async fn close_output_channel(&self, _channel: AudioChannelType) -> Result<(), ()> {
        Ok(())
    }
    async fn receive_output_audio(&self, _channel: AudioChannelType, _data: Vec<u8>) {
        // TODO: audio output via ALSA/PulseAudio
    }
    async fn start_output_audio(&self, _channel: AudioChannelType) {}
    async fn stop_output_audio(&self, _channel: AudioChannelType) {}
}

#[async_trait]
impl AndroidAutoAudioInputTrait for PiHeadUnit {
    async fn open_input_channel(&self) -> Result<(), ()> {
        Ok(())
    }
    async fn close_input_channel(&self) -> Result<(), ()> {
        Ok(())
    }
    async fn start_input_audio(&self) {}
    async fn stop_input_audio(&self) {}
    async fn audio_input_ack(
        &self,
        _session: u8,
        _ack: Wifi::AVMediaAckIndication,
    ) {
    }
}

#[async_trait]
impl AndroidAutoNavigationTrait for PiHeadUnit {
    async fn turn_indication(&self, _event: Wifi::NavigationTurnEvent) {}

    async fn distance_indication(&self, _event: Wifi::NavigationDistanceEvent) {}

    // Note: typo in the crate's trait definition ("nagivation")
    async fn nagivation_status(&self, _status: Wifi::NavigationStatus) {}
}

// --- Touch polling task ---

async fn touch_poll_task(
    display: Arc<Mutex<spi_display::DisplayLink>>,
    message_tx: mpsc::Sender<SendableAndroidAutoMessage>,
) {
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(20));

    loop {
        interval.tick().await;

        let touch = {
            let mut link = display.lock().await;
            link.poll_touch()
        };

        if let Ok(Some((action, x, y))) = touch {
            if action == TouchAction::None {
                continue;
            }

            // Scale touch from display space (480×320) to AA space (800×480)
            let aa_x = (x as u32 * 800 / 480).min(799);
            let aa_y = (y as u32 * 480 / 320).min(479);

            let touch_action = match action {
                TouchAction::Press => Wifi::touch_action::Enum::PRESS,
                TouchAction::Drag => Wifi::touch_action::Enum::DRAG,
                TouchAction::Release => Wifi::touch_action::Enum::RELEASE,
                TouchAction::None => continue,
            };

            let mut touch_location = Wifi::TouchLocation::new();
            touch_location.set_x(aa_x);
            touch_location.set_y(aa_y);
            touch_location.set_pointer_id(0);

            let mut touch_event = Wifi::TouchEvent::new();
            touch_event.touch_location.push(touch_location);
            touch_event.set_touch_action(touch_action);

            let mut input_indication = Wifi::InputEventIndication::new();
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64;
            input_indication.set_timestamp(timestamp);
            input_indication.touch_event = android_auto::protobuf::MessageField::some(touch_event);

            let msg = AndroidAutoMessage::Input(input_indication).sendable();

            if message_tx.send(msg).await.is_err() {
                log::warn!("Touch event send failed — channel closed");
                break;
            }
        }
    }
}

// --- Main ---

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    log::info!("=== Pi Zero 2 W Android Auto Head Unit ===");
    log::info!("Display: WT32-SC01 Plus (480×320) via SPI");

    // Retry loop for SPI device (it might not be ready immediately at boot)
    let display = loop {
        match spi_display::DisplayLink::new("/dev/spidev0.0") {
            Ok(d) => break d,
            Err(e) => {
                log::warn!("Waiting for /dev/spidev0.0: {}", e);
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            }
        }
    };

    log::info!("Waiting for ESP32 display...");
    if !display.wait_ready(5000) {
        log::warn!("ESP32 READY pin not detected — proceeding anyway");
    }
    log::info!("ESP32 display ready");

    let setup = android_auto::setup();

    let head_unit = PiHeadUnit::new(display);
    let display_clone = head_unit.display.clone();
    let message_tx = head_unit.message_tx.clone();

    let config = AndroidAutoConfiguration {
        unit: HeadUnitInfo {
            name: "Pi AA Head Unit".to_string(),
            car_model: "Pi Zero 2W + WT32-SC01".to_string(),
            car_year: "2024".to_string(),
            car_serial: "PI-ESP32-001".to_string(),
            left_hand: true,
            head_manufacturer: "DIY".to_string(),
            head_model: "PiHU-1".to_string(),
            sw_build: "1".to_string(),
            sw_version: "0.1.0".to_string(),
            native_media: false,
            hide_clock: None,
        },
        custom_certificate: None,
    };

    tokio::spawn(touch_poll_task(display_clone, message_tx));

    let mut js = tokio::task::JoinSet::new();
    log::info!("Starting Android Auto — waiting for phone connection...");

    if let Err(e) = Box::new(head_unit).run(config, &mut js, &setup).await {
        log::error!("Android Auto error: {:?}", e);
    }

    while let Some(result) = js.join_next().await {
        if let Err(e) = result {
            log::error!("Task error: {:?}", e);
        }
    }

    Ok(())
}
