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
    AndroidAutoAudioInputTrait, AndroidAutoAudioOutputTrait, AndroidAutoBluetoothTrait,
    AndroidAutoConfiguration, AndroidAutoInputChannelTrait, AndroidAutoMainTrait,
    AndroidAutoMessage, AndroidAutoNavigationTrait, AndroidAutoSensorTrait,
    AndroidAutoVideoChannelTrait, AndroidAutoWirelessTrait, AudioChannelType,
    BluetoothInformation, HeadUnitInfo, InputConfiguration, NetworkInformation,
    SendableAndroidAutoMessage, SensorInformation, VideoConfiguration, Wifi,
};
use bluetooth_rust::{BluetoothAdapterTrait, MessageToBluetoothHost};

mod spi_display;
mod video;

use spi_protocol::TouchAction;

/// The head unit implementation.
#[derive(Clone)]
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
    message_rx: Arc<Mutex<Option<mpsc::Receiver<SendableAndroidAutoMessage>>>>,
    /// Bluetooth adapter for wireless Android Auto
    bluetooth: Arc<bluetooth_rust::BluetoothAdapter>,
    /// Bluetooth adapter info (MAC address)
    bt_info: BluetoothInformation,
    /// WiFi network details for wireless Android Auto
    network: Arc<NetworkInformation>,
}

impl PiHeadUnit {
    fn new(
        display: spi_display::DisplayLink,
        bluetooth: Arc<bluetooth_rust::BluetoothAdapter>,
        bt_address: String,
        network: NetworkInformation,
    ) -> Self {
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
            message_rx: Arc::new(Mutex::new(Some(message_rx))),
            bluetooth,
            bt_info: BluetoothInformation {
                address: bt_address,
            },
            network: Arc::new(network),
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

    fn supports_bluetooth(&self) -> Option<&dyn AndroidAutoBluetoothTrait> {
        Some(self)
    }

    fn supports_wireless(&self) -> Option<Arc<dyn AndroidAutoWirelessTrait>> {
        Some(Arc::new(self.clone()))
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

// --- Bluetooth + Wireless trait implementations ---

#[async_trait]
impl AndroidAutoBluetoothTrait for PiHeadUnit {
    async fn do_stuff(&self) {}

    fn get_config(&self) -> &BluetoothInformation {
        &self.bt_info
    }
}

#[async_trait]
impl AndroidAutoWirelessTrait for PiHeadUnit {
    async fn setup_bluetooth_profile(
        &self,
        suggestions: &bluetooth_rust::BluetoothRfcommProfileSettings,
    ) -> Result<bluetooth_rust::BluetoothRfcommProfile, String> {
        let mut settings = suggestions.clone();
        settings.authorize = Some(false);
        // Provide explicit SDP record — BlueZ auto-generated records lack the
        // BrowseGroupList (0x0005), making the service invisible to SDP browsing.
        // The phone's Android Auto app won't find the RFCOMM service without it.
        settings.sdp_record = Some(format!(
            r#"<?xml version="1.0" encoding="UTF-8" ?>
<record>
  <attribute id="0x0001">
    <sequence>
      <uuid value="{uuid}"/>
    </sequence>
  </attribute>
  <attribute id="0x0004">
    <sequence>
      <sequence>
        <uuid value="0x0100"/>
      </sequence>
      <sequence>
        <uuid value="0x0003"/>
        <uint8 value="{channel:#04x}"/>
      </sequence>
    </sequence>
  </attribute>
  <attribute id="0x0005">
    <sequence>
      <uuid value="0x1002"/>
    </sequence>
  </attribute>
  <attribute id="0x0009">
    <sequence>
      <sequence>
        <uuid value="0x1101"/>
        <uint16 value="0x0102"/>
      </sequence>
    </sequence>
  </attribute>
  <attribute id="0x0100">
    <text value="Android Auto Wireless"/>
  </attribute>
</record>"#,
            uuid = settings.uuid,
            channel = settings.channel.unwrap_or(22),
        ));
        log::info!(
            "Registering BT RFCOMM profile: UUID={}, channel={:?}, with explicit SDP record",
            settings.uuid,
            settings.channel
        );
        self.bluetooth
            .register_rfcomm_profile(settings)
            .await
    }

    fn get_wifi_details(&self) -> NetworkInformation {
        self.network.as_ref().to_owned()
    }
}

// --- WiFi P2P info reader ---

/// Read P2P WiFi details written by S50wifi-p2p init script.
/// Returns (ssid, passphrase) or None if file is missing or credentials are empty.
fn read_p2p_wifi_info() -> Option<(String, String)> {
    let content = std::fs::read_to_string("/tmp/p2p-wifi-info").ok()?;
    let mut ssid = None;
    let mut psk = None;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("P2P_SSID=") {
            if !val.is_empty() {
                ssid = Some(val.to_string());
            }
        } else if let Some(val) = line.strip_prefix("P2P_PSK=") {
            if !val.is_empty() {
                psk = Some(val.to_string());
            }
        }
    }
    Some((ssid?, psk?))
}

/// Wait for P2P WiFi info file to appear with valid credentials.
/// S50wifi-p2p writes this file atomically (via mv) before pi-headunit starts,
/// but we retry in case of race conditions.
fn wait_for_p2p_wifi_info() -> Option<(String, String)> {
    for attempt in 0..30 {
        if let Some(info) = read_p2p_wifi_info() {
            return Some(info);
        }
        if attempt == 0 {
            log::info!("Waiting for P2P WiFi info (/tmp/p2p-wifi-info)...");
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    None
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

    let args: Vec<String> = std::env::args().collect();
    let use_dummy = args.iter().any(|arg| arg == "--dummy");

    log::info!("=== Pi Zero 2 W Android Auto Head Unit ===");
    if use_dummy {
        log::info!("Display: DUMMY MODE (logging only, no SPI)");
    } else {
        log::info!("Display: WT32-SC01 Plus (480×320) via SPI");
    }

    // --- Bluetooth adapter setup ---
    // First, use bluer directly to power on + set pairable + set alias.
    // bluetooth-rust's set_discoverable() alone isn't enough — the adapter must
    // also be powered and pairable for phones to find and pair with us.
    log::info!("Initializing Bluetooth adapter...");
    let bluer_session = bluer::Session::new().await.context("Failed to create BlueZ session")?;
    let bluer_adapter = bluer_session.default_adapter().await.context("No Bluetooth adapter found")?;
    bluer_adapter.set_powered(true).await.context("Failed to power on Bluetooth adapter")?;
    bluer_adapter.set_pairable(true).await.context("Failed to set adapter pairable")?;
    bluer_adapter.set_discoverable(true).await.context("Failed to set adapter discoverable")?;
    bluer_adapter
        .set_alias("Android Auto".to_string())
        .await
        .context("Failed to set adapter alias")?;
    log::info!(
        "Bluetooth adapter powered on, pairable, discoverable, alias='Android Auto'"
    );

    // Auto-trust any paired device so RFCOMM profile connections work.
    // BlueZ sets Paired=true after passkey exchange but NOT Trusted=true.
    // Without trust, profile connections may be rejected.
    let trust_adapter = bluer_adapter.clone();
    tokio::spawn(async move {
        use futures::StreamExt;
        // First, trust all already-paired devices
        if let Ok(addrs) = trust_adapter.device_addresses().await {
            for addr in addrs {
                if let Ok(device) = trust_adapter.device(addr) {
                    if device.is_paired().await.unwrap_or(false)
                        && !device.is_trusted().await.unwrap_or(true)
                    {
                        log::info!("Auto-trusting already-paired device: {}", addr);
                        let _ = device.set_trusted(true).await;
                    }
                }
            }
        }
        // Then watch for new device events
        match trust_adapter.events().await {
            Ok(mut events) => {
                while let Some(event) = events.next().await {
                    if let bluer::AdapterEvent::DeviceAdded(addr) = event {
                        if let Ok(device) = trust_adapter.device(addr) {
                            // Wait briefly for pairing to complete
                            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                            if device.is_paired().await.unwrap_or(false) {
                                log::info!("Auto-trusting newly paired device: {}", addr);
                                let _ = device.set_trusted(true).await;
                            }
                        }
                    }
                }
            }
            Err(e) => log::warn!("Could not watch adapter events for auto-trust: {}", e),
        }
    });

    // Now build the bluetooth-rust adapter (registers agent + profile support)
    let (bt_host_tx, mut bt_host_rx) = mpsc::channel::<MessageToBluetoothHost>(5);
    let mut bt_builder = bluetooth_rust::BluetoothAdapterBuilder::new();
    bt_builder.with_sender(bt_host_tx);
    let bluetooth = Arc::new(
        bt_builder
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to open Bluetooth adapter: {}", e))?,
    );
    log::info!("Bluetooth adapter ready");

    // Get adapter MAC address
    let bt_addresses = bluetooth.addresses().await;
    let bt_address = bt_addresses
        .first()
        .map(|b| {
            format!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                b[0], b[1], b[2], b[3], b[4], b[5]
            )
        })
        .context("No Bluetooth adapter found")?;
    log::info!("Bluetooth address: {}", bt_address);

    // Handle passkey requests automatically (auto-accept for head unit use)
    tokio::spawn(async move {
        loop {
            match bt_host_rx.recv().await {
                Some(MessageToBluetoothHost::DisplayPasskey(key, sender)) => {
                    log::info!("BT Passkey: {}", key);
                    let _ = sender.send(bluetooth_rust::ResponseToPasskey::Yes).await;
                }
                Some(MessageToBluetoothHost::ConfirmPasskey(key, sender)) => {
                    log::info!("BT Confirm passkey: {} — auto-accepting", key);
                    match sender.send(bluetooth_rust::ResponseToPasskey::Yes).await {
                        Ok(_) => log::info!("BT passkey confirmed successfully"),
                        Err(_) => log::error!("BT passkey confirmation failed — channel closed"),
                    }
                }
                Some(MessageToBluetoothHost::CancelDisplayPasskey) => {
                    log::info!("BT passkey display cancelled");
                }
                None => break,
            }
        }
    });

    // WiFi P2P details — read from /tmp/p2p-wifi-info written by S50wifi-p2p init script.
    // The P2P Group Owner creates a DIRECT-xx SSID with a random passphrase.
    // We wait up to 30s for the file to appear (handles race with S50wifi-p2p).
    let (p2p_ssid, p2p_psk) = wait_for_p2p_wifi_info().unwrap_or_else(|| {
        log::warn!("P2P WiFi info not available after 30s — using defaults. Phone may not connect!");
        ("DIRECT-PiAA".to_string(), "androidauto".to_string())
    });
    log::info!("P2P credentials loaded: SSID={}", p2p_ssid);
    let network = NetworkInformation {
        ssid: p2p_ssid.clone(),
        psk: p2p_psk,
        mac_addr: bt_address.clone(),
        ip: "192.168.4.1".to_string(),
        port: 5277,
        security_mode: android_auto::Bluetooth::SecurityMode::WPA2_PERSONAL,
        ap_type: android_auto::Bluetooth::AccessPointType::DYNAMIC,
    };
    log::info!("WiFi P2P: SSID={} IP={}:{}", network.ssid, network.ip, network.port);

    // Retry loop for SPI device (it might not be ready immediately at boot)
    let display = if use_dummy {
        spi_display::DisplayLink::new_mock()
    } else {
        loop {
            match spi_display::DisplayLink::new_spi("/dev/spidev0.0") {
                Ok(d) => break d,
                Err(e) => {
                    log::warn!("Waiting for /dev/spidev0.0: {}", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    };

    log::info!("Waiting for ESP32 display...");
    if !display.wait_ready(5000) {
        log::warn!("ESP32 READY pin not detected — proceeding anyway");
    }
    log::info!("ESP32 display ready");

    let setup = android_auto::setup();

    let head_unit = PiHeadUnit::new(display, bluetooth, bt_address, network);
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
