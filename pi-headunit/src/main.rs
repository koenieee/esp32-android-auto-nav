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
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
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
mod hdmi_display;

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
    network: Arc<RwLock<NetworkInformation>>,
}

impl PiHeadUnit {
    fn new(
        display: spi_display::DisplayLink,
        bluetooth: Arc<bluetooth_rust::BluetoothAdapter>,
        bt_address: String,
        network: Arc<RwLock<NetworkInformation>>,
    ) -> Self {
        let (message_tx, message_rx) = mpsc::channel(64);

        let mut sensors = HashSet::new();
        sensors.insert(Wifi::sensor_type::Enum::DRIVING_STATUS);
        sensors.insert(Wifi::sensor_type::Enum::NIGHT_DATA);

        let (out_w, out_h) = display.dimensions();
        let decoder = video::VideoDecoder::new_with_size(out_w, out_h)
            .expect("creating video decoder");

        Self {
            display: Arc::new(Mutex::new(display)),
            decoder: Arc::new(Mutex::new(decoder)),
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
            network,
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
        static FRAME_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = FRAME_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 5 || n % 300 == 0 {
            log::info!("Video data #{}: {} bytes", n, data.len());
        }

        let mut decoder = self.decoder.lock().await;
        match decoder.decode(&data) {
            Ok(Some(rgb565_frame)) => {
                if n < 5 || n % 300 == 0 {
                    log::info!("Decoded frame #{}: {} bytes RGB565", n, rgb565_frame.len());
                }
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
        log::info!("Video channel setup — signalling focus ready");
        // Pre-signal focus so the crate's wait_for_focus() unblocks immediately.
        // The phone expects VideoFocusIndication right after SetupResponse.
        self.has_focus.store(true, std::sync::atomic::Ordering::Relaxed);
        self.focus_notify.notify_one();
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
        sensor: Wifi::sensor_type::Enum,
    ) -> Result<(), ()> {
        log::info!("Sensor start requested: {:?}", sensor);

        let mut indication = Wifi::SensorEventIndication::new();

        match sensor {
            Wifi::sensor_type::Enum::DRIVING_STATUS => {
                // UNRESTRICTED = 0 allows video, keyboard, voice, full UI
                let mut ds = Wifi::DrivingStatus::new();
                ds.set_status(0); // DrivingStatusEnum::UNRESTRICTED
                indication.driving_status.push(ds);
                log::info!("Sending DRIVING_STATUS = UNRESTRICTED (video + full input allowed)");
            }
            Wifi::sensor_type::Enum::NIGHT_DATA => {
                // Report day mode (is_night = false)
                let mut nm = Wifi::NightMode::new();
                nm.set_is_night(false);
                indication.night_mode.push(nm);
                log::info!("Sending NIGHT_DATA = day mode");
            }
            _ => {
                log::info!("Unhandled sensor type: {:?}", sensor);
                return Ok(());
            }
        }

        let msg = AndroidAutoMessage::Sensor(indication).sendable();
        if self.message_tx.send(msg).await.is_err() {
            log::warn!("Failed to send sensor event — channel closed");
        }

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
    async fn turn_indication(&self, event: Wifi::NavigationTurnEvent) {
        let dir = format!("{:?}", event.maneuverDirection());
        let typ = format!("{:?}", event.maneuverType());
        let street = event.street_name();
        log::info!("🧭 Turn: {} {} onto \"{}\"", dir, typ, street);
    }

    async fn distance_indication(&self, event: Wifi::NavigationDistanceEvent) {
        let meters = event.meters();
        let secs   = event.timeToStepSeconds();
        let unit   = format!("{:?}", event.distanceUnit());
        log::info!("🧭 Distance: {}m to next step (~{}s) [unit: {}]", meters, secs, unit);
    }

    // Note: typo in the crate's trait definition ("nagivation")
    async fn nagivation_status(&self, status: Wifi::NavigationStatus) {
        log::info!("🧭 Nav status: {:?}", status.status());
    }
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
        settings.authenticate = Some(true);
        // Don't provide custom SDP record — BlueZ will auto-generate one
        // now that bluetooth-rust sets Role::Server. BlueZ handles the
        // BrowseGroupList and ProtocolDescriptorList correctly for server profiles.
        log::info!(
            "Registering BT RFCOMM profile: UUID={}, channel={:?}, auth={:?}, role=server",
            settings.uuid,
            settings.channel,
            settings.authenticate,
        );
        match self.bluetooth.register_rfcomm_profile(settings).await {
            Ok(profile) => {
                log::info!("BT RFCOMM profile registered successfully!");
                Ok(profile)
            }
            Err(e) => {
                log::error!("BT RFCOMM profile registration FAILED: {}", e);
                Err(e)
            }
        }
    }

    fn get_wifi_details(&self) -> NetworkInformation {
        self.network.read().unwrap().clone()
    }
}

// --- WiFi AP info reader ---

/// Read WiFi AP details written by S50wifi-p2p init script.
/// Returns (ssid, passphrase, bssid) or None if file is missing or credentials are empty.
fn read_wifi_ap_info() -> Option<(String, String, String)> {
    let content = std::fs::read_to_string("/tmp/wifi-ap-info").ok()?;
    let mut ssid = None;
    let mut psk = None;
    let mut bssid = None;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("SSID=") {
            if !val.is_empty() {
                ssid = Some(val.to_string());
            }
        } else if let Some(val) = line.strip_prefix("PSK=") {
            if !val.is_empty() {
                psk = Some(val.to_string());
            }
        } else if let Some(val) = line.strip_prefix("BSSID=") {
            if !val.is_empty() {
                bssid = Some(val.to_string());
            }
        }
    }
    Some((ssid?, psk?, bssid.unwrap_or_default()))
}

// --- Touch polling task ---

/// HSP Headset UUID — we register this so Android recognizes us as a car device.
const HSP_HS_UUID: u128 = 0x00001108_0000_1000_8000_00805f9b34fb;
/// HSP Audio Gateway UUID — we connect to this on the phone to trigger AA discovery.
const HSP_AG_UUID: u128 = 0x00001112_0000_1000_8000_00805f9b34fb;

/// Head unit client certificate signed by Google Automotive Link CA.
/// From: https://github.com/borconi/headunit/blob/master/jni/hu_ssl.h
/// Used by openauto, crankshaft, and other AA implementations.
/// Must be CA-signed (not self-signed) so the phone's TLS verifier accepts it.
const HU_CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----\n\
MIIDJTCCAg0CAnZTMA0GCSqGSIb3DQEBCwUAMFsxCzAJBgNVBAYTAlVTMRMwEQYD\n\
VQQIDApDYWxpZm9ybmlhMRYwFAYDVQQHDA1Nb3VudGFpbiBWaWV3MR8wHQYDVQQK\n\
DBZHb29nbGUgQXV0b21vdGl2ZSBMaW5rMB4XDTE0MDcwODIyNDkxOFoXDTQ0MDcw\n\
NzIyNDkxOFowVTELMAkGA1UEBhMCVVMxCzAJBgNVBAgMAkNBMRYwFAYDVQQHDA1N\n\
b3VudGFpbiBWaWV3MSEwHwYDVQQKDBhHb29nbGUtQW5kcm9pZC1SZWZlcmVuY2Uw\n\
ggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCpqQmvoDW/XsREoj20dRcM\n\
qJGWh8RlUoHB8CpBpsoqV4nAuvNngkyrdpCf1yg0fVAp2Ugj5eOtzbiN6BxoNHpP\n\
giZ64pc+JRlwjmyHpssDaHzP+zHZM7acwMcroNVyynSzpiydEDyx/KPtEz5AsKi7\n\
c7AYYEtnCmAnK/waN1RT5KdZ9f97D9NeF7Ljdk+IKFROJh7Nv/YGiv9GdPZh/ezS\n\
m2qhD3gzdh9PYs2cu0u+N17PYpSYB7vXPcYa/gmIVipIJ5RuMQVBWrCgtfzwKPqb\n\
nJQVykm8LnysK+8RCgmPLN3uhsZx6Whax2TVXb1q68DoiaFPhvMfPr2i/9IKaC69\n\
AgMBAAEwDQYJKoZIhvcNAQELBQADggEBAIpfjQriEtbpUyWLoOOfJsjFN04+ajq9\n\
1XALCPd+2ixWHZIBJiucrrf0H7OgY7eFnNbU0cRqiDZHI8BtvzFxNi/JgXqCmSHR\n\
rlaoIsITfqo8KHwcAMs4qWTeLQmkTXBZYz0M3HwC7N1vOGjAJJN5qENIm1Jq+/3c\n\
fxVg2zhHPKY8qtdgl73YIXb9Xx3WmPCBeRBCKJncj0Rq14uaOjWXRyBgbmdzMXJz\n\
FGPHx3wN04JqGyfPFlDazXExFQwuAryjoYBRdxPxGufeQCp3am4xxI2oxNIzR+4L\n\
nOcDhgU1B7sbkVzbKj5gjdOQAmxnKCfBtUNB63a7yzGPYGPIwlBsm54=\n\
-----END CERTIFICATE-----\n";

const HU_PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCpqQmvoDW/XsRE\n\
oj20dRcMqJGWh8RlUoHB8CpBpsoqV4nAuvNngkyrdpCf1yg0fVAp2Ugj5eOtzbiN\n\
6BxoNHpPgiZ64pc+JRlwjmyHpssDaHzP+zHZM7acwMcroNVyynSzpiydEDyx/KPt\n\
Ez5AsKi7c7AYYEtnCmAnK/waN1RT5KdZ9f97D9NeF7Ljdk+IKFROJh7Nv/YGiv9G\n\
dPZh/ezSm2qhD3gzdh9PYs2cu0u+N17PYpSYB7vXPcYa/gmIVipIJ5RuMQVBWrCg\n\
tfzwKPqbnJQVykm8LnysK+8RCgmPLN3uhsZx6Whax2TVXb1q68DoiaFPhvMfPr2i\n\
/9IKaC69AgMBAAECggEAbBoW3963IG6jpA+0PW11+EzYJw/u5ZiCsS3z3s0Fd6E7\n\
VqBIQyXU8FOlpxMSvQ8zqtaVjroGLlIsS88feo4leM+28Qm70I8W/I7jPDPcmxlS\n\
nbqycnDu5EY5IeVi27eAUI+LUbBs3APb900Rl2p4uKfoBkAlC0yjI5J1GcczZhf7\n\
RDh1wGgFWZI+ljiSrfpdiA4XmcZ9c7FlO5+NTotZzYeNx1iZprajV1/dlDy8UWEk\n\
woWtppeGzUf3HHgl8yay62ub2vo5I1Z7Z98Roq8KC1o7k2IXOrHztCl3X03gMwlI\n\
F4WQ6Fx5LZDU9dfaPhzkutekVgbtO9SzHgb3NXCZwQKBgQDcSS/OLll18ssjBwc7\n\
PsdaIFIPlF428Tk8qezEnDmHS6xeztkGnpOlilk9jYSsVUbQmq8MwBSjfMVH95B0\n\
w0yyfOYqjgTocg4lRCoPuBdnuBY/lU1Lws4FoGsGMNFkHWjHzl622mavkJiDzWA+\n\
CORPUllS/DnPKJnZk2n0zZRKaQKBgQDFKqvePMx/a/ayQ09UZYxov0vwRyNkHevm\n\
wEGQjOiHKozWvLqWhCvFtwo+VqHqmCw95cYUpg1GvppB6Lnw2uHgWAWxr3ugDjaR\n\
YSqG/L7FG6FDF+1sPvBuxNpBmto59TI1fBFmU9VBGLDnr1M27qH3KTWlA3lCsovV\n\
6Dbk7D+vNQKBgE6GgFYdS6KyFBu+a6OA84t7LgWDvDoVr3Oil1ZW4mMKZL2/OroT\n\
WUqPkNRSWFMeawn9uhzvc+v7lE/dPk+BNxwBTgMpcTJzRfue2ueTljRQ+Q1daZpy\n\
LQLwdnZUfLAVk752IGlKXYSEJPoHAiHbBZgJIPJmGy1vqbhXxlOP3SbRAoGBAJoA\n\
Q2/5gy0/sdf5FRxxmOM0D+dkWTNY36pDnrJ+LR1uUcVkckUghWQQHRMl7aBkLaJH\n\
N5lnPdV1CN3UHnAPNwBZIFFyJJiWoW6aO3JmNceVVjcmmE7FNlz+qw81GaDNcOMv\n\
vhN0BYyr8Xl1iwTMDXwVFw6FkRBUjz6L+1yBXxjFAoGAJZcU+tEM1+gHPCqHK2bP\n\
kfYOCyEAro4zY/VWXZKHgCoPau8Uc9+vFu2QVMb5kVyLTdyRLQKpooR6f8En6utS\n\
/G15YuqRYqzSTrMBzpRrqIwbgKI9RHNPAvhtVAmXnwsYDPIQ1rrELK6WzTjUySRd\n\
7gyCoq+DlY7ZKDa7FUz05Ek=\n\
-----END PRIVATE KEY-----\n";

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

/// Register HSP Headset profile and handle incoming HSP connections.
/// This makes the phone recognize us as a car/headset device.
/// The ProfileHandle must be kept alive — dropping it unregisters the profile.
async fn register_hsp_profile(session: &bluer::Session) -> Result<bluer::rfcomm::ProfileHandle> {
    let hsp_profile = bluer::rfcomm::Profile {
        uuid: bluer::Uuid::from_u128(HSP_HS_UUID),
        name: Some("HSP HS".to_string()),
        role: Some(bluer::rfcomm::Role::Server),
        require_authentication: Some(true),
        auto_connect: Some(true),
        ..Default::default()
    };

    let handle = session
        .register_profile(hsp_profile)
        .await
        .context("Failed to register HSP HS profile")?;

    log::info!("HSP Headset profile registered (phone will see us as car device)");
    Ok(handle)
}

/// Background task: accept HSP connections (just log, no real audio).
async fn hsp_accept_task(mut handle: bluer::rfcomm::ProfileHandle) {
    loop {
        match handle.next().await {
            Some(req) => {
                log::info!("HSP: incoming connection from phone (accepting)");
                match req.accept() {
                    Ok(_stream) => log::info!("HSP: connection accepted"),
                    Err(e) => log::warn!("HSP: accept failed: {}", e),
                }
            }
            None => {
                log::info!("HSP: profile handle closed");
                break;
            }
        }
    }
}

/// Background task: periodically try connecting to paired phones' HSP AG.
/// This triggers the phone to check our SDP records and discover the AA RFCOMM service.
async fn device_connector_task(adapter: bluer::Adapter) {
    let hsp_ag_uuid = bluer::Uuid::from_u128(HSP_AG_UUID);

    // Wait for profiles to be fully registered and BT to stabilize
    tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
    log::info!("Device connector: starting paired-device connection loop");

    let mut attempt = 0u32;
    loop {
        attempt += 1;
        if let Ok(addrs) = adapter.device_addresses().await {
            for addr in addrs {
                if let Ok(device) = adapter.device(addr) {
                    let paired = device.is_paired().await.unwrap_or(false);
                    if !paired {
                        continue;
                    }

                    let connected = device.is_connected().await.unwrap_or(false);

                    if !connected {
                        // Only try connecting on first few attempts, then back off
                        if attempt <= 3 {
                            log::info!("Device connector: connecting to paired device {}", addr);
                            match tokio::time::timeout(
                                tokio::time::Duration::from_secs(5),
                                device.connect(),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    log::info!("Device connector: connected to {}", addr);
                                }
                                Ok(Err(e)) => {
                                    log::debug!("Device connector: connect {} failed: {}", addr, e);
                                    continue;
                                }
                                Err(_) => {
                                    log::debug!("Device connector: connect {} timed out", addr);
                                    continue;
                                }
                            }
                        } else {
                            continue;
                        }
                    }

                    // Device is connected — try HSP AG to trigger AA discovery
                    match tokio::time::timeout(
                        tokio::time::Duration::from_secs(5),
                        device.connect_profile(&hsp_ag_uuid),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            log::info!(
                                "Device connector: HSP AG connected to {} (AA discovery triggered)",
                                addr
                            );
                        }
                        Ok(Err(e)) => {
                            log::debug!("Device connector: HSP AG {} — {}", addr, e);
                        }
                        Err(_) => {
                            log::debug!("Device connector: HSP AG {} timed out", addr);
                        }
                    }
                }
            }
        }

        // Exponential backoff: 20s, 20s, 20s, 40s, 60s, 60s...
        let delay = if attempt <= 3 { 20 } else { 60.min(20 * (attempt - 2)) };
        tokio::time::sleep(tokio::time::Duration::from_secs(delay as u64)).await;
    }
}

/// Background task: try connecting to WiFi Direct clients on port 5277.
/// This is the "developer mode" fallback — phone runs "Head Unit Server"
/// and listens on TCP 5277. We connect directly, bypassing Bluetooth.
async fn developer_mode_probe_task() {
    // Wait for WiFi P2P to be fully up and a client to connect
    tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;
    log::info!("Developer mode probe: watching for WiFi Direct clients");

    loop {
        // Read DHCP leases to find connected clients
        if let Ok(content) = tokio::fs::read_to_string("/var/lib/misc/dnsmasq.leases").await {
            for line in content.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    let ip = parts[2];
                    // Try connecting to phone's head unit server
                    match tokio::time::timeout(
                        tokio::time::Duration::from_secs(2),
                        tokio::net::TcpStream::connect(format!("{}:5277", ip)),
                    )
                    .await
                    {
                        Ok(Ok(_stream)) => {
                            log::info!(
                                "Developer mode: phone head unit server found at {}:5277!",
                                ip
                            );
                            // TODO: hand off to android-auto TCP transport
                        }
                        Ok(Err(_)) | Err(_) => {}
                    }
                }
            }
        }

        tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
    }
}

// --- Main ---

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format(|buf, record| {
            use std::io::Write;
            let ts = buf.timestamp_seconds();
            let line = format!("[{} {}] {}", ts, record.level(), record.args());
            hdmi_display::push_osd_line(&line);
            writeln!(buf, "{}", line)
        })
        .init();
    hdmi_display::init_osd_logger();

    let args: Vec<String> = std::env::args().collect();
    let use_dummy = args.iter().any(|arg| arg == "--dummy");
    let use_hdmi  = args.iter().any(|arg| arg == "--hdmi");

    log::info!("=== Pi Zero 2 W Android Auto Head Unit ===");
    if use_dummy {
        log::info!("Display: DUMMY MODE (logging only, no SPI)");
    } else if use_hdmi {
        log::info!("Display: HDMI framebuffer (/dev/fb0) — 800×480 debug output");
    } else {
        log::info!("Display: WT32-SC01 Plus (480×320) via SPI");
    }

    // --- Bluetooth adapter setup ---
    // Use bluer directly to power on + set pairable + set alias + trust paired devices.
    // bluetooth-rust's set_discoverable() alone isn't enough — the adapter must
    // also be powered and pairable for phones to find and pair with us.
    // IMPORTANT: We create a temporary bluer session, configure the adapter,
    // then DROP it before bluetooth-rust creates its own session. Having two
    // concurrent bluer sessions causes D-Bus agent conflicts.
    log::info!("Initializing Bluetooth adapter...");
    {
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

        // Auto-trust all already-paired devices so RFCOMM connections work.
        // BlueZ sets Paired=true after passkey exchange but NOT Trusted=true.
        // Without trust, profile connections may require extra authorization.
        if let Ok(addrs) = bluer_adapter.device_addresses().await {
            for addr in addrs {
                if let Ok(device) = bluer_adapter.device(addr) {
                    if device.is_paired().await.unwrap_or(false)
                        && !device.is_trusted().await.unwrap_or(true)
                    {
                        log::info!("Auto-trusting already-paired device: {}", addr);
                        let _ = device.set_trusted(true).await;
                    }
                }
            }
        }
        // Adapter settings persist in BlueZ across D-Bus sessions.
        log::info!("Dropping temporary bluer session before bluetooth-rust init");
    }

    // Now build the bluetooth-rust adapter (registers its own bluer session + agent)
    // This MUST be the only active bluer session to avoid D-Bus agent conflicts.
    let (bt_host_tx, mut bt_host_rx) = mpsc::channel::<MessageToBluetoothHost>(5);
    let mut bt_builder = bluetooth_rust::BluetoothAdapterBuilder::new();
    bt_builder.with_sender(bt_host_tx);
    let bluetooth = Arc::new(
        bt_builder
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to open Bluetooth adapter: {}", e))?,
    );
    log::info!("Bluetooth adapter ready (agent registered)");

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

    // --- HSP Headset profile + device connector ---
    // Create a persistent bluer session (NO agent — bluetooth-rust owns the agent).
    // This session registers HSP HS so phones recognize us as a car, and
    // actively connects HSP AG to trigger Android Auto discovery.
    let persist_session = bluer::Session::new()
        .await
        .context("Failed to create persistent BlueZ session")?;
    let persist_adapter = persist_session
        .default_adapter()
        .await
        .context("No Bluetooth adapter for HSP")?;

    // Register HSP Headset profile
    match register_hsp_profile(&persist_session).await {
        Ok(hsp_handle) => {
            tokio::spawn(hsp_accept_task(hsp_handle));
        }
        Err(e) => {
            log::warn!("HSP profile registration failed (non-fatal): {}", e);
        }
    }

    // Start device connector (connects HSP AG to trigger AA on paired phones)
    tokio::spawn(device_connector_task(persist_adapter));

    // Start developer mode probe (checks WiFi clients for phone head unit server)
    tokio::spawn(developer_mode_probe_task());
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

    // WiFi credentials — read from /tmp/wifi-ap-info written by S50wifi-p2p init script.
    // WiFi Direct P2P GO creates a DIRECT-xx SSID with a random passphrase.
    // We start with placeholder credentials, then update asynchronously.
    let network_info = Arc::new(RwLock::new(NetworkInformation {
        ssid: "DIRECT-AAHead".to_string(),
        psk: "placeholder".to_string(),
        mac_addr: bt_address.clone(),
        ip: "192.168.4.1".to_string(),
        port: 5277,
        security_mode: android_auto::Bluetooth::SecurityMode::WPA2_PERSONAL,
        ap_type: android_auto::Bluetooth::AccessPointType::DYNAMIC,
    }));

    let network_update = network_info.clone();
    tokio::spawn(async move {
        log::info!("Waiting for WiFi AP info (/tmp/wifi-ap-info)...");
        loop {
            if let Some((ssid, psk, bssid)) = read_wifi_ap_info() {
                if let Ok(mut lock) = network_update.write() {
                    lock.ssid = ssid.clone();
                    lock.psk = psk;
                    if !bssid.is_empty() {
                        lock.mac_addr = bssid;
                    }
                    log::info!("WiFi AP credentials loaded: SSID={}", ssid);
                }
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
        }
    });

    // Retry loop for SPI device (it might not be ready immediately at boot)
    let display = if use_dummy {
        spi_display::DisplayLink::new_mock()
    } else if use_hdmi {
        spi_display::DisplayLink::new_fb("/dev/fb0")
            .context("Failed to open /dev/fb0")?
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

    if use_hdmi {
        log::info!("HDMI framebuffer ready");
    } else {
        log::info!("Waiting for ESP32 display...");
        if !display.wait_ready(5000) {
            log::warn!("ESP32 READY pin not detected — proceeding anyway");
        }
        log::info!("ESP32 display ready");
    }

    let setup = android_auto::setup();

    let head_unit = PiHeadUnit::new(display, bluetooth, bt_address, network_info);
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
        custom_certificate: Some((
            HU_CERTIFICATE.as_bytes().to_vec(),
            HU_PRIVATE_KEY.as_bytes().to_vec(),
        )),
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
