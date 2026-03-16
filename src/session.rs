//! Android Auto protocol session handler.
//!
//! This module runs the main protocol loop after a TCP connection is
//! established from the phone. It handles:
//! 1. Version handshake
//! 2. TLS negotiation
//! 3. Service discovery
//! 4. Channel message dispatching (navigation, video stub, audio stub, etc.)

use std::io::{Read, Write};
use std::sync::mpsc;

use anyhow::{Context, Result, bail};

use crate::channels;
use crate::common::CommonMessage;
use crate::config::HeadUnitConfig;
use crate::control::{self, ControlMessage};
use crate::decoder::{DecoderConfig, H264Decoder, DISPLAY_WIDTH, DISPLAY_HEIGHT};
use crate::frame::{self, Frame, FrameReader, TlsState};
use crate::navigation::{self, NavEvent};
use crate::proto::Wifi;

/// A decoded video frame ready for display (RGB565).
pub struct VideoFrame {
    /// RGB565 pixel data, DISPLAY_WIDTH × DISPLAY_HEIGHT pixels.
    pub pixels: Vec<u16>,
    /// Monotonic frame number.
    pub frame_number: u64,
}

/// The channel IDs we assign during service discovery.
/// These must match the order we build channel descriptors.
#[derive(Debug, Clone, Copy)]
pub struct ChannelMap {
    pub control: u8,       // 0 — always
    pub input: u8,         // 1
    pub sensor: u8,        // 2
    pub video: u8,         // 3
    pub media_audio: u8,   // 4
    pub speech_audio: u8,  // 5
    pub system_audio: u8,  // 6
    pub avinput: u8,       // 7 — microphone input
    pub navigation: u8,    // 8
    pub media_status: u8,  // 9
}

impl Default for ChannelMap {
    fn default() -> Self {
        Self {
            control: 0,
            input: 1,
            sensor: 2,
            video: 3,
            media_audio: 4,
            speech_audio: 5,
            system_audio: 6,
            avinput: 7,
            navigation: 8,
            media_status: 9,
        }
    }
}

/// Run the Android Auto protocol session over an established TCP stream.
///
/// `nav_tx` sends navigation events to the UI thread.
/// `video_tx` sends decoded RGB565 frames to the display thread.
pub fn run_session<S: Read + Write>(
    stream: &mut S,
    config: &HeadUnitConfig,
    nav_tx: &mpsc::Sender<NavEvent>,
    video_tx: &mpsc::Sender<VideoFrame>,
) -> Result<()> {
    let ch = ChannelMap::default();
    let mut tls = TlsState::new();
    let mut reader = FrameReader::new();

    // Build channel descriptors for service discovery
    let channel_descs = build_channel_descriptors(&ch);

    // Step 1: Send version request
    log::info!("Sending version request");
    let version_frame = control::version_request_frame();
    let wire = version_frame.to_wire_bytes(None);
    stream.write_all(&wire).context("sending version request")?;
    stream.flush()?;

    // Step 2: Main message loop
    let mut video_session: Option<i32> = None;
    let mut video_ack_counter: u32 = 0;
    let mut decoder: Option<H264Decoder> = None;

    loop {
        let frame = reader.read_frame(stream, &mut tls)?;
        let channel_id = frame.header.channel_id;
        let is_control_bit = frame.header.frame.get_control();
        let is_encrypted = frame.header.frame.get_encryption();

        // Log every incoming frame for debugging
        log::info!(
            "⬅️  ch={} ctrl={} enc={} len={} data={:02x?}",
            channel_id, is_control_bit, is_encrypted,
            frame.data.len(),
            &frame.data[..frame.data.len().min(16)]
        );

        // Control channel (channel 0)
        if channel_id == ch.control {
            // Try control message first (non-specific)
            if let Ok(ctrl) = ControlMessage::try_from_frame(&frame) {
                match ctrl {
                    ControlMessage::VersionResponse { major, minor, status } => {
                        if status == 0xFFFF {
                            bail!("Version mismatch: phone reports incompatible ({}.{})", major, minor);
                        }
                        log::info!("Phone version: {}.{}", major, minor);

                        // Start TLS handshake
                        if let Some(tls_data) = tls.start_handshake()? {
                            let hs_frame = control::ssl_handshake_frame(tls_data);
                            let wire = hs_frame.to_wire_bytes(None);
                            stream.write_all(&wire)?;
                            stream.flush()?;
                        }
                    }
                    ControlMessage::SslHandshake(data) => {
                        if let Some(response) = tls.process_handshake(&data)? {
                            let hs_frame = control::ssl_handshake_frame(response);
                            let wire = hs_frame.to_wire_bytes(None);
                            stream.write_all(&wire)?;
                            stream.flush()?;
                        }
                        if tls.handshake_complete {
                            log::info!("TLS handshake complete");
                            let auth_frame = control::ssl_auth_complete_frame(true);
                            let wire = auth_frame.to_wire_bytes(None);
                            stream.write_all(&wire)?;
                            stream.flush()?;
                        }
                    }
                    ControlMessage::ServiceDiscoveryRequest(_) => {
                        log::info!("Service discovery — advertising {} channels", channel_descs.len());
                        let resp = control::service_discovery_response_frame(config, &channel_descs);
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    ControlMessage::PingRequest(ref ping) => {
                        let resp = control::ping_response_frame(ping.timestamp());
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    ControlMessage::PingResponse(_) => { /* ignore */ }
                    ControlMessage::AudioFocusRequest(ref req) => {
                        let resp = control::audio_focus_response_frame(req);
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    ControlMessage::NavigationFocusRequest(_) => {
                        log::info!("Navigation focus requested");
                        let resp = control::nav_focus_response_frame();
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    ControlMessage::ShutdownRequest(ref req) => {
                        log::info!("Shutdown requested: {:?}", req.reason());
                        let resp = control::shutdown_response_frame();
                        frame::write_frame(stream, &resp, &mut tls)?;
                        return Ok(());
                    }
                    ControlMessage::VoiceSession(_) => {
                        log::info!("Voice session request (ignoring — nav only)");
                    }
                    _ => {
                        log::warn!("Unhandled control message: {:?}", ctrl);
                    }
                }
                continue;
            }

            // Try common message (channel open)
            if let Ok(common) = CommonMessage::try_from_frame(&frame) {
                match common {
                    CommonMessage::ChannelOpenRequest(req) => {
                        log::info!("Channel open request for channel {}", req.channel_id());
                        let resp = CommonMessage::open_response_frame(
                            channel_id,
                            Wifi::status::Enum::OK,
                        );
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    _ => {}
                }
                continue;
            }

            log::warn!("Unhandled control frame: {:02x?}", &frame.data[..frame.data.len().min(16)]);
            continue;
        }

        // Try common channel-open messages on any channel
        if let Ok(common) = CommonMessage::try_from_frame(&frame) {
            match common {
                CommonMessage::ChannelOpenRequest(_) => {
                    let resp = CommonMessage::open_response_frame(
                        channel_id,
                        Wifi::status::Enum::OK,
                    );
                    frame::write_frame(stream, &resp, &mut tls)?;
                }
                _ => {}
            }
            continue;
        }

        // Navigation channel
        if channel_id == ch.navigation {
            match navigation::parse_nav_frame(&frame) {
                Ok(event) => {
                    log::info!("Nav event: {:?}", event);
                    let _ = nav_tx.send(event);
                }
                Err(e) => log::warn!("Nav parse error: {}", e),
            }
            continue;
        }

        // Video channel — decode H.264 and send RGB565 frames to display
        if channel_id == ch.video {
            if let Ok(av) = channels::parse_av_frame(&frame) {
                match av {
                    channels::AvMessage::SetupRequest { .. } => {
                        log::info!("Video setup request");
                        let resp = channels::video_setup_response_frame(channel_id);
                        frame::write_frame(stream, &resp, &mut tls)?;

                        // Don't send unsolicited VideoFocusIndication here.
                        // Wait for the phone to send VideoFocusRequest first.

                        // Initialize H.264 decoder (800×480 → 480×320)
                        if decoder.is_none() {
                            match H264Decoder::new(DecoderConfig::default()) {
                                Ok(dec) => {
                                    log::info!("H.264 decoder initialized");
                                    decoder = Some(dec);
                                }
                                Err(e) => {
                                    log::error!("Failed to init H.264 decoder: {:?}", e);
                                }
                            }
                        }
                    }
                    channels::AvMessage::StartIndication { session, .. } => {
                        log::info!("Video start (session={})", session);
                        video_session = Some(session);
                        video_ack_counter = 0;
                        // Don't send premature ACK — wait for actual data
                    }
                    channels::AvMessage::StopIndication => {
                        log::info!("Video stop");
                        video_session = None;
                    }
                    channels::AvMessage::MediaData { data, .. } => {
                        video_ack_counter += 1;

                        // Log periodically to confirm data is flowing
                        if video_ack_counter % 30 == 1 {
                            log::info!(
                                "📹 Video data: frame #{}, chunk {} bytes, total NAL {}",
                                video_ack_counter, data.len(),
                                decoder.as_ref().map(|d| d.nal_len()).unwrap_or(0)
                            );
                        }

                        // Feed H.264 data to decoder
                        if let Some(ref mut dec) = decoder {
                            match dec.decode(&data) {
                                Ok(Some(rgb565)) => {
                                    // Send decoded frame to display thread
                                    let frame = VideoFrame {
                                        pixels: rgb565.to_vec(),
                                        frame_number: dec.frames_decoded(),
                                    };
                                    // Non-blocking send — drop frame if display is behind
                                    let _ = video_tx.send(frame);
                                }
                                Ok(None) => { /* accumulating NAL data */ }
                                Err(e) => {
                                    log::warn!("H.264 decode error: {:?}", e);
                                }
                            }
                        }

                        // Ack EVERY frame — max_unacked=2 means the phone
                        // stops sending after 2 unacked frames
                        if let Some(session) = video_session {
                            let ack = channels::media_ack_frame(
                                channel_id,
                                session,
                                video_ack_counter,
                            );
                            frame::write_frame(stream, &ack, &mut tls)?;
                        }
                    }
                    channels::AvMessage::VideoFocusRequest { focused } => {
                        log::info!("Video focus request: {}", focused);
                        let focus = channels::video_focus_frame(channel_id, true);
                        frame::write_frame(stream, &focus, &mut tls)?;
                    }
                    _ => {}
                }
            }
            continue;
        }

        // Audio channels (stub — ack and discard)
        if channel_id == ch.media_audio
            || channel_id == ch.speech_audio
            || channel_id == ch.system_audio
        {
            if let Ok(av) = channels::parse_av_frame(&frame) {
                match av {
                    channels::AvMessage::SetupRequest { .. } => {
                        let resp = channels::audio_setup_response_frame(channel_id);
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    channels::AvMessage::StartIndication { .. } => {
                        log::debug!("Audio start on channel {} (discarding)", channel_id);
                    }
                    channels::AvMessage::StopIndication => {
                        log::debug!("Audio stop on channel {}", channel_id);
                    }
                    channels::AvMessage::MediaData { .. } => {
                        // Discard audio data silently
                    }
                    _ => {}
                }
            }
            continue;
        }

        // AV Input channel (microphone) — stub: ack setup requests
        if channel_id == ch.avinput {
            if let Ok(av) = channels::parse_av_frame(&frame) {
                match av {
                    channels::AvMessage::SetupRequest { .. } => {
                        let resp = channels::audio_setup_response_frame(channel_id);
                        frame::write_frame(stream, &resp, &mut tls)?;
                    }
                    _ => {}
                }
            }
            continue;
        }

        // Media status channel — ignore for now
        if channel_id == ch.media_status {
            log::debug!("Media status channel data (ignoring)");
            continue;
        }

        // Sensor / Input channels — just handle open requests (already handled above)
        log::debug!(
            "Unhandled frame on channel {}: {:02x?}",
            channel_id,
            &frame.data[..frame.data.len().min(8)]
        );
    }
}

/// Build all channel descriptors for service discovery.
fn build_channel_descriptors(ch: &ChannelMap) -> Vec<Wifi::ChannelDescriptor> {
    vec![
        // ch.control = 0 (no descriptor needed, implicit)
        channels::build_input_channel_descriptor(ch.input),
        channels::build_sensor_channel_descriptor(ch.sensor),
        channels::build_video_channel_descriptor(ch.video),
        channels::build_media_audio_channel_descriptor(ch.media_audio),
        channels::build_speech_audio_channel_descriptor(ch.speech_audio),
        channels::build_system_audio_channel_descriptor(ch.system_audio),
        channels::build_avinput_channel_descriptor(ch.avinput),
        navigation::build_nav_channel_descriptor(ch.navigation),
        channels::build_media_info_channel_descriptor(ch.media_status),
    ]
}
