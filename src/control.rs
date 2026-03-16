//! Control channel handler for Android Auto.
//!
//! Handles: version handshake, TLS negotiation, service discovery,
//! ping/pong, audio focus, navigation focus, shutdown.

use protobuf::{Enum, Message};

use crate::frame::{self, ChannelId, Frame, FrameHeaderContents, FrameHeaderType, FrameHeader, VERSION};
use crate::proto::Wifi;

/// Parsed control channel messages.
#[derive(Debug)]
pub enum ControlMessage {
    VersionRequest,
    VersionResponse { major: u16, minor: u16, status: u16 },
    SslHandshake(Vec<u8>),
    SslAuthComplete(bool),
    ServiceDiscoveryRequest(Wifi::ServiceDiscoveryRequest),
    ServiceDiscoveryResponse(Wifi::ServiceDiscoveryResponse),
    AudioFocusRequest(Wifi::AudioFocusRequest),
    AudioFocusResponse(Wifi::AudioFocusResponse),
    PingRequest(Wifi::PingRequest),
    PingResponse(Wifi::PingResponse),
    ShutdownRequest(Wifi::ShutdownRequest),
    ShutdownResponse,
    NavigationFocusRequest(Wifi::NavigationFocusRequest),
    NavigationFocusResponse(Wifi::NavigationFocusResponse),
    VoiceSession(Wifi::VoiceSessionRequest),
}

impl ControlMessage {
    /// Try to parse a control message from a frame.
    pub fn try_from_frame(frame: &Frame) -> Result<Self, String> {
        if frame.header.frame.get_control() {
            return Err("This is a common/specific message, not control".into());
        }
        let mut ty = [0u8; 2];
        ty.copy_from_slice(&frame.data[0..2]);
        let ty = u16::from_be_bytes(ty);

        let Some(msg_type) = Wifi::ControlMessage::from_i32(ty as i32) else {
            return Err(format!("Unknown control message 0x{:x}", ty));
        };

        match msg_type {
            Wifi::ControlMessage::VERSION_RESPONSE => {
                if frame.data.len() >= 6 {
                    let major = u16::from_be_bytes([frame.data[2], frame.data[3]]);
                    let minor = u16::from_be_bytes([frame.data[4], frame.data[5]]);
                    // Status field is optional — absent means OK (0)
                    let status = if frame.data.len() >= 8 {
                        u16::from_be_bytes([frame.data[6], frame.data[7]])
                    } else {
                        0
                    };
                    Ok(Self::VersionResponse { major, minor, status })
                } else {
                    Err(format!("Invalid version response length: {}", frame.data.len()))
                }
            }
            Wifi::ControlMessage::SSL_HANDSHAKE => {
                Ok(Self::SslHandshake(frame.data[2..].to_vec()))
            }
            Wifi::ControlMessage::SERVICE_DISCOVERY_REQUEST => {
                let m = Wifi::ServiceDiscoveryRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid ServiceDiscoveryRequest: {}", e))?;
                Ok(Self::ServiceDiscoveryRequest(m))
            }
            Wifi::ControlMessage::PING_REQUEST => {
                let m = Wifi::PingRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid PingRequest: {}", e))?;
                Ok(Self::PingRequest(m))
            }
            Wifi::ControlMessage::PING_RESPONSE => {
                let m = Wifi::PingResponse::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid PingResponse: {}", e))?;
                Ok(Self::PingResponse(m))
            }
            Wifi::ControlMessage::AUDIO_FOCUS_REQUEST => {
                let m = Wifi::AudioFocusRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid AudioFocusRequest: {}", e))?;
                Ok(Self::AudioFocusRequest(m))
            }
            Wifi::ControlMessage::SHUTDOWN_REQUEST => {
                let m = Wifi::ShutdownRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid ShutdownRequest: {}", e))?;
                Ok(Self::ShutdownRequest(m))
            }
            Wifi::ControlMessage::NAVIGATION_FOCUS_REQUEST => {
                let m = Wifi::NavigationFocusRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid NavigationFocusRequest: {}", e))?;
                Ok(Self::NavigationFocusRequest(m))
            }
            Wifi::ControlMessage::VOICE_SESSION_REQUEST => {
                let m = Wifi::VoiceSessionRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid VoiceSessionRequest: {}", e))?;
                Ok(Self::VoiceSession(m))
            }
            _ => Err(format!("Unhandled control message 0x{:x}", ty as u32)),
        }
    }
}

// ---------------------------------------------------------------------------
// Frame builders for outgoing control messages
// ---------------------------------------------------------------------------

/// Build the VersionRequest frame.
pub fn version_request_frame() -> Frame {
    let mut data = Vec::with_capacity(6);
    let t = (Wifi::ControlMessage::VERSION_REQUEST as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&VERSION.0.to_be_bytes());
    data.extend_from_slice(&VERSION.1.to_be_bytes());
    Frame::new_control_unencrypted(data)
}

/// Build an SSL handshake frame with the given TLS data.
pub fn ssl_handshake_frame(tls_data: Vec<u8>) -> Frame {
    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::SSL_HANDSHAKE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&tls_data);
    Frame::new_control_unencrypted(data)
}

/// Build an SslAuthComplete frame.
pub fn ssl_auth_complete_frame(success: bool) -> Frame {
    let mut m = Wifi::AuthCompleteIndication::new();
    let status = if success {
        Wifi::AuthCompleteIndicationStatus::OK
    } else {
        Wifi::AuthCompleteIndicationStatus::FAIL
    };
    m.set_status(status);
    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::AUTH_COMPLETE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&m.write_to_bytes().unwrap());
    Frame::new_control_unencrypted(data)
}

/// Build a PingResponse frame.
pub fn ping_response_frame(timestamp: i64) -> Frame {
    let mut m = Wifi::PingResponse::new();
    m.set_timestamp(timestamp + 1);
    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::PING_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&m.write_to_bytes().unwrap());
    Frame::new_control_unencrypted(data)
}

/// Build an AudioFocusResponse frame.
pub fn audio_focus_response_frame(request: &Wifi::AudioFocusRequest) -> Frame {
    let mut m = Wifi::AudioFocusResponse::new();
    let s = if request.has_audio_focus_type() {
        match request.audio_focus_type() {
            Wifi::audio_focus_type::Enum::NONE => Wifi::audio_focus_state::Enum::NONE,
            Wifi::audio_focus_type::Enum::GAIN => Wifi::audio_focus_state::Enum::GAIN,
            Wifi::audio_focus_type::Enum::GAIN_TRANSIENT => Wifi::audio_focus_state::Enum::GAIN_TRANSIENT,
            Wifi::audio_focus_type::Enum::GAIN_NAVI => Wifi::audio_focus_state::Enum::GAIN,
            Wifi::audio_focus_type::Enum::RELEASE => Wifi::audio_focus_state::Enum::LOSS,
        }
    } else {
        Wifi::audio_focus_state::Enum::NONE
    };
    m.set_audio_focus_state(s);
    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::AUDIO_FOCUS_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&m.write_to_bytes().unwrap());
    Frame::new_control_encrypted(data)
}

/// Build a NavigationFocusResponse frame.
pub fn nav_focus_response_frame() -> Frame {
    let mut m = Wifi::NavigationFocusResponse::new();
    m.set_type(2); // Accept navigation focus
    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::NAVIGATION_FOCUS_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&m.write_to_bytes().unwrap());
    Frame::new_control_encrypted(data)
}

/// Build a ShutdownResponse frame.
pub fn shutdown_response_frame() -> Frame {
    let m = Wifi::ShutdownResponse::new();
    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::SHUTDOWN_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&m.write_to_bytes().unwrap());
    Frame::new_control_encrypted(data)
}

/// Build the ServiceDiscoveryResponse frame with our channel list.
pub fn service_discovery_response_frame(
    config: &crate::config::HeadUnitConfig,
    channels: &[Wifi::ChannelDescriptor],
) -> Frame {
    let mut m = Wifi::ServiceDiscoveryResponse::new();
    m.set_head_unit_name(config.name.clone());
    m.set_car_model(config.car_model.clone());
    m.set_car_year(config.car_year.clone());
    m.set_car_serial(config.car_serial.clone());
    m.set_left_hand_drive_vehicle(config.left_hand);
    m.set_headunit_manufacturer(config.manufacturer.clone());
    m.set_headunit_model(config.model.clone());
    m.set_sw_build(config.sw_build.clone());
    m.set_sw_version(config.sw_version.clone());
    m.set_can_play_native_media_during_vr(false);

    for chan in channels {
        m.channels.push(chan.clone());
    }

    let mut data = Vec::new();
    let t = (Wifi::ControlMessage::SERVICE_DISCOVERY_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&m.write_to_bytes().unwrap());
    Frame::new_control_encrypted(data)
}
