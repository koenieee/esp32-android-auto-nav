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
use std::thread;

use anyhow::{Context, Result, bail};
use protobuf::{Enum, Message};

use crate::channels;
use crate::common::CommonMessage;
use crate::config::HeadUnitConfig;
use crate::control::{self, ControlMessage};
use crate::decoder::{DecoderConfig, H264Decoder, DISPLAY_WIDTH, DISPLAY_HEIGHT};
use crate::frame::{self, Frame, FrameReader, TlsState};
use crate::navigation::{self, NavEvent};
use crate::proto::Wifi;
use crate::touch::TouchEvent;

/// A decoded video frame ready for display (RGB565).
/// Pixel data is allocated in PSRAM (not DRAM) to avoid OOM —
/// each frame is 480×320×2 = 300KB, far too large for ~300KB DRAM heap.
pub struct VideoFrame {
    /// PSRAM-allocated RGB565 pixel buffer.
    ptr: *mut u16,
    /// Number of pixels (DISPLAY_WIDTH × DISPLAY_HEIGHT).
    len: usize,
    /// Monotonic frame number.
    pub frame_number: u64,
}

// SAFETY: VideoFrame is only sent between threads via channel, never shared.
unsafe impl Send for VideoFrame {}

impl VideoFrame {
    /// Allocate a new frame buffer in PSRAM.
    pub fn new(frame_number: u64) -> anyhow::Result<Self> {
        let len = (DISPLAY_WIDTH * DISPLAY_HEIGHT) as usize;
        let ptr = unsafe {
            esp_idf_sys::heap_caps_malloc(
                len * 2,
                esp_idf_sys::MALLOC_CAP_SPIRAM,
            ) as *mut u16
        };
        if ptr.is_null() {
            anyhow::bail!("Failed to allocate VideoFrame in PSRAM ({} KB)", len * 2 / 1024);
        }
        Ok(Self { ptr, len, frame_number })
    }

    /// Read the pixel data.
    pub fn pixels(&self) -> &[u16] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// Copy decoded RGB565 data into this frame.
    pub fn copy_from(&mut self, src: &[u16]) {
        debug_assert_eq!(src.len(), self.len);
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr, self.len);
        }
    }
}

impl Drop for VideoFrame {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { esp_idf_sys::heap_caps_free(self.ptr as *mut std::ffi::c_void); }
        }
    }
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
/// `touch_rx` receives touch events from the touch polling thread.
pub fn run_session<S: Read + Write>(
    stream: &mut S,
    config: &HeadUnitConfig,
    nav_tx: &mpsc::Sender<NavEvent>,
    video_tx: &mpsc::SyncSender<VideoFrame>,
    touch_rx: &mpsc::Receiver<TouchEvent>,
) -> Result<()> {
    let ch = ChannelMap::default();
    let mut tls = TlsState::new();
    let mut reader = FrameReader::new();

    // Build channel descriptors for service discovery
    let channel_descs = build_channel_descriptors(&ch);

    // Dual-core H.264 decode pipeline:
    // Session thread feeds raw H.264 chunks via `decode_tx`.
    // Decoder thread (pinned to core 1) decodes and sends RGB565 via `video_tx`.
    let (decode_tx, decode_rx) = mpsc::sync_channel::<Vec<u8>>(2);
    let video_tx_dec = video_tx.clone();
    let _decoder_thread = thread::Builder::new()
        .name("h264-decode".into())
        .stack_size(16384)
        .spawn(move || {
            decoder_loop(decode_rx, video_tx_dec);
        })
        .context("spawning decoder thread")?;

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

    loop {
        let frame = reader.read_frame(stream, &mut tls)?;
        let channel_id = frame.header.channel_id;
        let is_control_bit = frame.header.frame.get_control();
        let is_encrypted = frame.header.frame.get_encryption();

        // Yield every 50 iterations so IDLE0 can run (prevents task WDT)
        loop_count += 1;
        if loop_count % 50 == 0 {
            std::thread::yield_now();
        }

        // Drain any pending touch events every iteration (video arrives ~30fps,
        // so touch latency is at most ~33ms — good enough for interaction).
        while let Ok(te) = touch_rx.try_recv() {
            send_touch_event(stream, &mut tls, ch.input, te, &mut touch_pressed, &mut touch_event_count)?;
        }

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

        // Video channel — forward raw H.264 data to the decode thread
        if channel_id == ch.video {
            if let Ok(av) = channels::parse_av_frame(&frame) {
                match av {
                    channels::AvMessage::SetupRequest { .. } => {
                        log::info!("Video setup request");
                        let resp = channels::video_setup_response_frame(channel_id);
                        frame::write_frame(stream, &resp, &mut tls)?;
                        // VideoFocusIndication is sent only after VideoFocusRequest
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

                        // Forward to decode thread (non-blocking, drop if full)
                        let _ = decode_tx.try_send(data);

                        // Ack every frame so phone keeps sending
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
    // FT6336U reports in portrait (native panel) coords: x ∈ [0,319], y ∈ [0,479].
    // Display is landscape via MADCTL MV|MY (swap_xy + mirror_y):
    //   landscape_x = 479 - touch_y  (raw_y=0 → right edge, raw_y=479 → left edge)
    //   landscape_y = touch_x        (raw_x=0 → top, raw_x=319 → bottom)
    // Then scale landscape coords to AA video source (800×480).
    let disp_x = 479u32.saturating_sub(te.y as u32);       // 0..479
    let disp_y = te.x as u32;                               // 0..319
    let aa_x = disp_x * 800 / DISPLAY_WIDTH;
    let aa_y = disp_y * 480 / DISPLAY_HEIGHT;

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

/// H.264 decode loop — runs on a dedicated thread (core 1 on ESP32-S3).
///
/// Receives raw H.264 NAL chunks from the session thread, decodes them,
/// and sends RGB565 frames to the display thread.  This offloads the
/// heavy SW decode from the session/protocol thread (core 0).
///
/// IMPORTANT: We must feed EVERY NAL unit to the decoder — H.264 is a
/// stateful codec where P-frames reference the previous decoded frame.
/// Skipping NALs corrupts the decoder state and causes visual artifacts.
/// Frame dropping happens AFTER decode, at the output stage.
fn decoder_loop(
    decode_rx: mpsc::Receiver<Vec<u8>>,
    video_tx: mpsc::SyncSender<VideoFrame>,
) {
    let mut decoder: Option<H264Decoder> = None;
    let mut chunk_count: u32 = 0;
    let mut drop_count: u32 = 0;

    loop {
        let data = match decode_rx.recv() {
            Ok(d) => d,
            Err(_) => {
                log::info!("🎬 Decode thread: channel closed, exiting");
                return;
            }
        };

        // Lazy init: create decoder on first data received
        if decoder.is_none() {
            match H264Decoder::new(DecoderConfig::default()) {
                Ok(dec) => {
                    log::info!("🎬 H.264 decoder initialized on decode thread");
                    decoder = Some(dec);
                }
                Err(e) => {
                    log::error!("Failed to init H.264 decoder: {:?}", e);
                    continue;
                }
            }
        }

        let dec = decoder.as_mut().unwrap();
        chunk_count += 1;

        if chunk_count % 30 == 1 {
            log::info!(
                "📹 Video data: frame #{}, chunk {} bytes, total NAL {}",
                chunk_count, data.len(), dec.nal_len()
            );
        }

        let frame_num = dec.frames_decoded();
        match dec.decode(&data) {
            Ok(Some(rgb565)) => {
                match VideoFrame::new(frame_num + 1) {
                    Ok(mut vf) => {
                        vf.copy_from(rgb565);
                        // Non-blocking: drop frame if display is still busy
                        // rather than stalling the decoder pipeline
                        match video_tx.try_send(vf) {
                            Ok(_) => {}
                            Err(mpsc::TrySendError::Full(_)) => {
                                drop_count += 1;
                                if drop_count % 30 == 1 {
                                    log::info!("⏩ Dropped {} decoded frames (display busy)", drop_count);
                                }
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => return,
                        }
                    }
                    Err(e) => log::warn!("Frame alloc failed: {:?}", e),
                }
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("H.264 decode error: {:?}", e);
            }
        }
    }
}
