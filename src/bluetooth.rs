//! Bluetooth RFCOMM service for Android Auto wireless setup.
//!
//! **ESP32-S3 Limitation**: The ESP32-S3 SoC only supports Bluetooth Low
//! Energy (BLE), NOT Bluetooth Classic. Android Auto wireless pairing
//! requires Bluetooth Classic SPP (Serial Port Profile) for the initial
//! handshake where WiFi credentials are exchanged.
//!
//! Since BT Classic is unavailable on ESP32-S3, this module provides:
//! - The wire protocol implementation (generic over Read+Write) for
//!   future use with an external BT Classic module or different SoC.
//! - A `start_bluetooth_service()` that cleanly skips BT pairing.
//!
//! Current workaround: The phone must manually join the ESP32's WiFi AP
//! and connect to the advertised TCP port directly.
//!
//! Future options:
//! - BLE advertising of WiFi AP credentials for companion app
//! - mDNS/DNS-SD service discovery (`_androidauto._tcp`)
//! - External BT Classic module via UART (e.g., RN42, HC-05)
//! - Use original ESP32 (which has BT Classic) instead of ESP32-S3

use anyhow::{Context, Result, bail};
use protobuf::Message;

/// The Android Auto Bluetooth UUID (SPP profile).
pub const ANDROID_AUTO_UUID: &str = "4de17a00-52cb-11e6-bdf4-0800200c9a66";

/// RFCOMM channel for Android Auto.
pub const RFCOMM_CHANNEL: u8 = 22;

/// WiFi network information to relay to the phone.
#[derive(Debug, Clone)]
pub struct WifiCredentials {
    pub ssid: String,
    pub password: String,
    pub mac_addr: String,
    pub ip_addr: String,
    pub port: u16,
}

/// Handle a Bluetooth client connection.
///
/// Protocol (from upstream analysis):
/// 1. We send SocketInfoRequest (our IP + port)
/// 2. Phone sends NetworkInfoRequest
/// 3. We reply with NetworkInfoMessage (WiFi SSID + password)
/// 4. Phone sends SocketInfoResponse (status)
/// 5. Connection ends, phone connects via WiFi
pub fn handle_bluetooth_client<S: std::io::Read + std::io::Write>(
    stream: &mut S,
    wifi_creds: &WifiCredentials,
) -> Result<()> {
    use crate::proto::Bluetooth;
    use protobuf::Enum;

    log::info!("Android Auto: Bluetooth client connected");

    // Step 1: Send SocketInfoRequest with our TCP listen address
    let mut socket_req = Bluetooth::SocketInfoRequest::new();
    socket_req.set_ip_address(wifi_creds.ip_addr.clone());
    socket_req.set_port(wifi_creds.port as u32);

    let msg_bytes = socket_req.write_to_bytes().context("serializing SocketInfoRequest")?;
    let msg_type = Bluetooth::MessageId::BLUETOOTH_SOCKET_INFO_REQUEST as u16;
    send_bt_message(stream, msg_type, &msg_bytes)?;

    // Step 2-4: Message loop
    loop {
        let (msg_type, msg_data) = recv_bt_message(stream)?;

        let Some(msg_id) = Bluetooth::MessageId::from_i32(msg_type as i32) else {
            log::warn!("Unknown Bluetooth message type: 0x{:x}", msg_type);
            continue;
        };

        match msg_id {
            Bluetooth::MessageId::BLUETOOTH_NETWORK_INFO_REQUEST => {
                log::info!("Phone requests network info, sending WiFi credentials");
                let mut net_info = Bluetooth::NetworkInfo::new();
                net_info.set_ssid(wifi_creds.ssid.clone());
                net_info.set_psk(wifi_creds.password.clone());
                net_info.set_mac_addr(wifi_creds.mac_addr.clone());
                net_info.set_security_mode(Bluetooth::SecurityMode::WPA2_PERSONAL);
                net_info.set_ap_type(Bluetooth::AccessPointType::STATIC);

                let msg_bytes = net_info.write_to_bytes().context("serializing NetworkInfo")?;
                let msg_type = Bluetooth::MessageId::BLUETOOTH_NETWORK_INFO_MESSAGE as u16;
                send_bt_message(stream, msg_type, &msg_bytes)?;
            }
            Bluetooth::MessageId::BLUETOOTH_SOCKET_INFO_RESPONSE => {
                let resp = Bluetooth::SocketInfoResponse::parse_from_bytes(&msg_data)
                    .context("parsing SocketInfoResponse")?;
                log::info!("Phone responded with status: {:?}", resp.status());
                if resp.status() == Bluetooth::Status::STATUS_SUCCESS {
                    log::info!("Bluetooth handshake complete, phone will connect via WiFi");
                    return Ok(());
                }
                // Phone reported an error — keep waiting for retry
                log::warn!("Phone reported non-success status, waiting...");
            }
            Bluetooth::MessageId::BLUETOOTH_SOCKET_INFO_REQUEST => {
                log::info!("Got socket info request from phone, handshake done");
                return Ok(());
            }
            _ => {
                log::warn!("Unhandled Bluetooth message: {:?}", msg_id);
            }
        }

        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Send a Bluetooth protocol message: [len: u16] [type: u16] [payload...]
fn send_bt_message<W: std::io::Write>(
    stream: &mut W,
    msg_type: u16,
    payload: &[u8],
) -> Result<()> {
    let len = payload.len() as u16;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(&msg_type.to_be_bytes())?;
    stream.write_all(payload)?;
    stream.flush()?;
    Ok(())
}

/// Receive a Bluetooth protocol message. Returns (msg_type, payload).
fn recv_bt_message<R: std::io::Read>(stream: &mut R) -> Result<(u16, Vec<u8>)> {
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf)?;
    let len = u16::from_be_bytes(len_buf);

    let mut type_buf = [0u8; 2];
    stream.read_exact(&mut type_buf)?;
    let msg_type = u16::from_be_bytes(type_buf);

    let mut payload = vec![0u8; len as usize];
    stream.read_exact(&mut payload)?;

    Ok((msg_type, payload))
}

// ---------------------------------------------------------------------------
// ESP-IDF Bluetooth — ESP32-S3 does NOT support BT Classic
// ---------------------------------------------------------------------------

/// Initialize Bluetooth service for Android Auto pairing.
///
/// **ESP32-S3**: Bluetooth Classic SPP is not supported by the hardware.
/// This function logs the limitation and returns Ok immediately.
/// The connection cycle proceeds directly to TCP listening.
///
/// On original ESP32 (which supports BT Classic), this would:
/// 1. Initialize Bluedroid in Classic mode
/// 2. Register SPP service with `ANDROID_AUTO_UUID`
/// 3. Accept incoming RFCOMM connection
/// 4. Call `handle_bluetooth_client()` to exchange WiFi credentials
pub fn start_bluetooth_service(wifi_creds: &WifiCredentials) -> Result<()> {
    log::warn!("ESP32-S3 does not support Bluetooth Classic (SPP)");
    log::warn!("Android Auto wireless BT pairing is not available");
    log::info!(
        "Phone must join WiFi AP '{}' and connect to {}:{} directly",
        wifi_creds.ssid, wifi_creds.ip_addr, wifi_creds.port
    );
    Ok(())
}
