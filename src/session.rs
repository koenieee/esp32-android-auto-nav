//! Android Auto protocol session handler.
//!
//! This module runs the main protocol loop after a TCP connection is
//! established from the phone. It handles:
//! 1. Version handshake
//! 2. TLS negotiation
//! 3. Service discovery
//! 4. Channel message dispatching (navigation, video stub, audio stub, etc.)

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use protobuf::{Enum, Message};

use crate::channels;
use crate::common::CommonMessage;
use crate::config::HeadUnitConfig;
use crate::control::{self, ControlMessage};
use crate::frame::{self, Frame, FrameReader, TlsState};
use crate::navigation::{self, NavEvent};
use crate::proto::Wifi;
use crate::touch::TouchEvent;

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
/// `decode_tx` sends raw H.264 NAL data to the long-lived decode+display thread.
/// `touch_rx` receives touch events from the touch polling thread.
pub fn run_session(
    stream: &mut TcpStream,
    config: &HeadUnitConfig,
    nav_tx: &mpsc::Sender<NavEvent>,
    decode_tx: &mpsc::SyncSender<Vec<u8>>,
    touch_rx: &mpsc::Receiver<TouchEvent>,
) -> Result<()> {
    #[cfg(feature = "nav-only")]
    let _ = &decode_tx; // suppress unused warning in nav-only mode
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
    // Touch state for ACTION_DOWN/DRAG/UP sequencing
    let mut touch_pressed: bool = false;
    let mut touch_event_count: u64 = 0;
    let mut loop_count: u32 = 0;
    let mut last_focus_kick_us: u64 = 0;

    // Set read timeout for peek polling — allows us to drain touch
    // events every ~50ms even when the phone isn't sending data.
    stream.set_read_timeout(Some(Duration::from_millis(50)))?;

    loop {
        // Yield every 10 iterations so IDLE0 can run (prevents task WDT)
        loop_count += 1;
        if loop_count % 10 == 0 {
            std::thread::yield_now();
        }

        // Drain any pending touch events BEFORE blocking on read.
        // This ensures touch events are sent promptly even when
        // the phone isn't sending data.
        let mut sent_touch = false;
        while let Ok(te) = touch_rx.try_recv() {
            send_touch_event(stream, &mut tls, ch.input, te, &mut touch_pressed, &mut touch_event_count)?;
            sent_touch = true;
        }

        // If touch events were sent while phone may be idle, send
        // VideoFocusIndication to prompt it to render and send fresh frames.
        if sent_touch && video_session.is_some() {
            let now_us = unsafe { esp_idf_sys::esp_timer_get_time() } as u64;
            if now_us.wrapping_sub(last_focus_kick_us) > 500_000 {
                let kick = channels::video_focus_frame_unrequested(ch.video, true);
                if let Err(e) = frame::write_frame(stream, &kick, &mut tls) {
                    log::warn!("Video focus kick failed: {:?}", e);
                }
                last_focus_kick_us = now_us;
            }
        }

        // Peek to check if data is available (blocks up to 50ms).
        // peek() doesn't consume data, so partial-read corruption is impossible.
        let mut peek_buf = [0u8; 1];
        match stream.peek(&mut peek_buf) {
            Ok(_) => {} // Data available — proceed to read frame
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                       || e.kind() == std::io::ErrorKind::TimedOut => {
                continue; // No data — loop back to drain touch events
            }
            Err(e) => return Err(e).context("peeking socket for data"),
        }

        // Data is on the socket — read the full frame with generous timeout
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let frame = reader.read_frame(stream, &mut tls)?;
        stream.set_read_timeout(Some(Duration::from_millis(50)))?;

        let channel_id = frame.header.channel_id;
        let is_control_bit = frame.header.frame.get_control();
        let is_encrypted = frame.header.frame.get_encryption();

        // Log incoming frames at debug level (very high volume)
        log::debug!(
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

        // Video channel
        if channel_id == ch.video {
            if let Ok(av) = channels::parse_av_frame(&frame) {
                match av {
                    channels::AvMessage::SetupRequest { .. } => {
                        // Always accept setup — phone requires it for session.
                        log::info!("Video setup request");
                        let resp = channels::video_setup_response_frame(channel_id);
                        frame::write_frame(stream, &resp, &mut tls)?;
                        // Proactively tell the phone we're ready for video.
                        // The phone won't send StartIndication until the HU
                        // sends an unsolicited VideoFocusIndication.
                        let kick = channels::video_focus_frame_unrequested(channel_id, true);
                        frame::write_frame(stream, &kick, &mut tls)?;
                        log::info!("Sent unsolicited VideoFocusIndication (FOCUSED)");
                    }
                    channels::AvMessage::StartIndication { session, .. } => {
                        log::info!("Video start (session={})", session);
                        video_session = Some(session);
                        video_ack_counter = 0;
                    }
                    channels::AvMessage::StopIndication => {
                        log::info!("Video stop");
                        video_session = None;
                    }
                    channels::AvMessage::MediaData { data, .. } => {
                        video_ack_counter += 1;

                        // Forward to decode thread (video mode) or discard (nav-only)
                        #[cfg(not(feature = "nav-only"))]
                        { let _ = decode_tx.try_send(data); }
                        #[cfg(feature = "nav-only")]
                        drop(data);

                        // Ack so phone doesn't stall — non-fatal on error
                        if let Some(session) = video_session {
                            let ack = channels::media_ack_frame(
                                channel_id,
                                session,
                                video_ack_counter,
                            );
                            if let Err(e) = frame::write_frame(stream, &ack, &mut tls) {
                                log::warn!("Video ack write failed: {:?}", e);
                            }
                        }
                    }
                    channels::AvMessage::VideoFocusRequest { focused } => {
                        log::info!("Video focus request: {}", focused);
                        // Always respond FOCUSED — phone won't send nav data
                        // unless video is active.  In nav-only we just drop the
                        // H.264 frames (acks are non-fatal).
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

        // Input channel — handle binding and phone is now ready for touch events
        if channel_id == ch.input {
            if frame.data.len() >= 2 {
                let msg_type = u16::from_be_bytes([frame.data[0], frame.data[1]]);
                if let Some(t) = Wifi::input_channel_message::Enum::from_i32(msg_type as i32) {
                    match t {
                        Wifi::input_channel_message::Enum::BINDING_REQUEST => {
                            log::info!("Input binding request");
                            let resp = channels::input_binding_response_frame(channel_id);
                            frame::write_frame(stream, &resp, &mut tls)?;
                        }
                        _ => {}
                    }
                }
            }
            continue;
        }

        // Sensor channel — respond to SENSOR_START_REQUEST and send initial values
        if channel_id == ch.sensor {
            if frame.data.len() >= 2 {
                let msg_type = u16::from_be_bytes([frame.data[0], frame.data[1]]);
                if let Some(Wifi::sensor_channel_message::Enum::SENSOR_START_REQUEST) =
                    Wifi::sensor_channel_message::Enum::from_i32(msg_type as i32)
                {
                    if let Ok(req) = Wifi::SensorStartRequestMessage::parse_from_bytes(&frame.data[2..]) {
                        log::info!("Sensor start request: {:?}", req.sensor_type());
                        // Acknowledge the request
                        let resp = channels::sensor_start_response_frame(channel_id);
                        frame::write_frame(stream, &resp, &mut tls)?;
                        // Send an initial event matching what was requested
                        match req.sensor_type() {
                            Wifi::sensor_type::Enum::DRIVING_STATUS => {
                                let evt = channels::sensor_driving_status_frame(channel_id);
                                frame::write_frame(stream, &evt, &mut tls)?;
                            }
                            Wifi::sensor_type::Enum::NIGHT_DATA => {
                                let evt = channels::sensor_night_mode_frame(channel_id);
                                frame::write_frame(stream, &evt, &mut tls)?;
                            }
                            _ => {}
                        }
                    }
                }
            }
            continue;
        }

        // Media status channel — ignore for now
        if channel_id == ch.media_status {
            log::debug!("Media status channel data (ignoring)");
            continue;
        }

        // Input / other unhandled channels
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
        // Always advertise video — phone requires it for the session to stay alive.
        // In nav-only mode we reject setup with FAIL and respond UNFOCUSED.
        channels::build_video_channel_descriptor(ch.video),
        channels::build_media_audio_channel_descriptor(ch.media_audio),
        channels::build_speech_audio_channel_descriptor(ch.speech_audio),
        channels::build_system_audio_channel_descriptor(ch.system_audio),
        channels::build_avinput_channel_descriptor(ch.avinput),
        navigation::build_nav_channel_descriptor(ch.navigation),
        channels::build_media_info_channel_descriptor(ch.media_status),
    ]
}

/// Encode and send one touch event to Android Auto on the input channel.
///
/// Handles the DOWN → DRAG → UP state machine:
/// - First event with `pressed=true` sends PRESS.
/// - Subsequent pressed events send DRAG.
/// - `pressed=false` sends RELEASE.
///
/// Coordinates from the 480×320 display are scaled to the 800×480 video
/// source that Android Auto expects on the input channel.
fn send_touch_event<S: Read + Write>(
    stream: &mut S,
    tls: &mut TlsState,
    channel_id: u8,
    te: TouchEvent,
    touch_pressed: &mut bool,
    count: &mut u64,
) -> Result<()> {
    // FT6336U on WT32-SC01 Plus with MADCTL MV|MY (landscape):
    //   raw_x: 0..319 maps to display Y (top→bottom)
    //   raw_y: 0..479 maps to display X (right→left, inverted)
    //
    // In crop mode, the display shows the center 480×320 of the 800×480 frame,
    // so we add the crop offset (160, 80) to map from display to AA coordinates.
    // In downscale mode, the display shows the full 800×480 scaled to 480×320.
    #[cfg(feature = "crop-video")]
    let (aa_x, aa_y) = {
        let disp_x = 479u32.saturating_sub(te.y as u32);
        let disp_y = te.x as u32;
        // Crop offset: (800-480)/2 = 160, (480-320)/2 = 80
        (disp_x + 160, disp_y + 80)
    };
    #[cfg(not(feature = "crop-video"))]
    let (aa_x, aa_y) = {
        let aa_x = (479u32.saturating_sub(te.y as u32)) * 800 / 480;
        let aa_y = (te.x as u32) * 480 / 320;
        (aa_x, aa_y)
    };

    let action = if te.pressed {
        if *touch_pressed {
            Wifi::touch_action::Enum::DRAG
        } else {
            *touch_pressed = true;
            log::info!("👆 Sending PRESS ({},{}) → AA ({},{})", te.x, te.y, aa_x, aa_y);
            Wifi::touch_action::Enum::PRESS
        }
    } else {
        if !*touch_pressed {
            return Ok(()); // spurious release — ignore
        }
        *touch_pressed = false;
        log::info!("👆 Sending RELEASE ({},{}) → AA ({},{})", te.x, te.y, aa_x, aa_y);
        Wifi::touch_action::Enum::RELEASE
    };

    *count += 1;
    // Use ESP high-resolution timer for microsecond-accurate timestamps
    let timestamp_us = unsafe { esp_idf_sys::esp_timer_get_time() } as u64;

    let mut loc = Wifi::TouchLocation::new();
    loc.set_x(aa_x);
    loc.set_y(aa_y);
    loc.set_pointer_id(0);

    let mut touch = Wifi::TouchEvent::new();
    touch.touch_location.push(loc);
    touch.set_touch_action(action);

    let mut evt = Wifi::InputEventIndication::new();
    evt.set_timestamp(timestamp_us);
    evt.touch_event = protobuf::MessageField::some(touch);

    let mut data = Vec::new();
    let t = (Wifi::input_channel_message::Enum::INPUT_EVENT_INDICATION as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&evt.write_to_bytes().unwrap());

    let frame = crate::frame::Frame::new_encrypted(channel_id, data);
    frame::write_frame(stream, &frame, tls)?;
    Ok(())
}
