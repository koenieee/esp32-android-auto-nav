//! Stub channel descriptors for channels required by Android Auto
//! but not used in navigation-only mode.
//!
//! The phone expects to see video, audio, sensor, and input channels
//! during service discovery. We advertise them but handle their data
//! minimally (ack and discard).

use protobuf::{Enum, Message};

use crate::frame::{ChannelId, Frame};
use crate::proto::Wifi;

// ---------------------------------------------------------------------------
// Video channel stub
// ---------------------------------------------------------------------------

/// Build a video channel descriptor (480p, 30fps).
/// Always advertise real config — the phone requires a valid video channel.
/// In nav-only mode, we accept setup but respond UNFOCUSED to prevent streaming.
pub fn build_video_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut video = Wifi::AVChannel::new();
    video.set_stream_type(Wifi::avstream_type::Enum::VIDEO);
    video.set_available_while_in_call(true);
    video.set_audio_type(Wifi::audio_type::Enum::SYSTEM);

    let mut config = Wifi::VideoConfig::new();
    config.set_video_resolution(Wifi::video_resolution::Enum::_480p);
    config.set_video_fps(Wifi::video_fps::Enum::_30);
    config.set_dpi(160);
    config.set_margin_height(0);
    config.set_margin_width(0);
    video.video_configs.push(config);

    chan.av_channel = ::protobuf::MessageField::some(video);
    chan
}

/// Build a video setup response frame.
pub fn video_setup_response_frame(channel_id: ChannelId) -> Frame {
    let mut resp = Wifi::AVChannelSetupResponse::new();
    resp.set_media_status(Wifi::avchannel_setup_status::Enum::OK);
    resp.set_max_unacked(2);
    resp.configs.push(0);

    let mut data = Vec::new();
    let t = (Wifi::avchannel_message::Enum::SETUP_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&resp.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build a video focus indication frame.
pub fn video_focus_frame(channel_id: ChannelId, focused: bool) -> Frame {
    let mut ind = Wifi::VideoFocusIndication::new();
    ind.set_focus_mode(if focused {
        Wifi::video_focus_mode::Enum::FOCUSED
    } else {
        Wifi::video_focus_mode::Enum::UNFOCUSED
    });
    ind.set_unrequested(false);

    let mut data = Vec::new();
    let t = (Wifi::avchannel_message::Enum::VIDEO_FOCUS_INDICATION as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&ind.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build an unsolicited VideoFocusIndication (unrequested=true).
/// Sent proactively after video setup to kick-start the phone's stream.
pub fn video_focus_frame_unrequested(channel_id: ChannelId, focused: bool) -> Frame {
    let mut ind = Wifi::VideoFocusIndication::new();
    ind.set_focus_mode(if focused {
        Wifi::video_focus_mode::Enum::FOCUSED
    } else {
        Wifi::video_focus_mode::Enum::UNFOCUSED
    });
    ind.set_unrequested(true);

    let mut data = Vec::new();
    let t = (Wifi::avchannel_message::Enum::VIDEO_FOCUS_INDICATION as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&ind.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build a video setup response frame that rejects the stream.
pub fn video_setup_fail_frame(channel_id: ChannelId) -> Frame {
    let mut resp = Wifi::AVChannelSetupResponse::new();
    resp.set_media_status(Wifi::avchannel_setup_status::Enum::FAIL);
    resp.set_max_unacked(0);

    let mut data = Vec::new();
    let t = (Wifi::avchannel_message::Enum::SETUP_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&resp.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build an audio setup response frame.
pub fn audio_setup_response_frame(channel_id: ChannelId) -> Frame {
    let mut resp = Wifi::AVChannelSetupResponse::new();
    resp.set_media_status(Wifi::avchannel_setup_status::Enum::OK);
    resp.set_max_unacked(2);
    resp.configs.push(0);

    let mut data = Vec::new();
    let t = (Wifi::avchannel_message::Enum::SETUP_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&resp.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build a media ack frame (acknowledges received video/audio packets).
pub fn media_ack_frame(channel_id: ChannelId, session: i32, value: u32) -> Frame {
    let mut ack = Wifi::AVMediaAckIndication::new();
    ack.set_session(session);
    ack.set_value(value);

    let mut data = Vec::new();
    let t = (Wifi::avchannel_message::Enum::AV_MEDIA_ACK_INDICATION as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&ack.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

// ---------------------------------------------------------------------------
// Audio channel stubs (media, system, speech)
// ---------------------------------------------------------------------------

/// Build the media audio channel descriptor (stereo, 48kHz).
pub fn build_media_audio_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut audio = Wifi::AVChannel::new();
    audio.set_audio_type(Wifi::audio_type::Enum::MEDIA);
    audio.set_available_while_in_call(true);
    audio.set_stream_type(Wifi::avstream_type::Enum::AUDIO);

    let mut config = Wifi::AudioConfig::new();
    config.set_sample_rate(48000);
    config.set_bit_depth(16);
    config.set_channel_count(2);
    audio.audio_configs.push(config);

    chan.av_channel = ::protobuf::MessageField::some(audio);
    chan
}

/// Build the speech audio channel descriptor (mono, 16kHz).
pub fn build_speech_audio_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut audio = Wifi::AVChannel::new();
    audio.set_audio_type(Wifi::audio_type::Enum::SPEECH);
    audio.set_available_while_in_call(true);
    audio.set_stream_type(Wifi::avstream_type::Enum::AUDIO);

    let mut config = Wifi::AudioConfig::new();
    config.set_sample_rate(16000);
    config.set_bit_depth(16);
    config.set_channel_count(1);
    audio.audio_configs.push(config);

    chan.av_channel = ::protobuf::MessageField::some(audio);
    chan
}

/// Build the system audio channel descriptor (mono, 16kHz).
pub fn build_system_audio_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut audio = Wifi::AVChannel::new();
    audio.set_audio_type(Wifi::audio_type::Enum::SYSTEM);
    audio.set_available_while_in_call(true);
    audio.set_stream_type(Wifi::avstream_type::Enum::AUDIO);

    let mut config = Wifi::AudioConfig::new();
    config.set_sample_rate(16000);
    config.set_bit_depth(16);
    config.set_channel_count(1);
    audio.audio_configs.push(config);

    chan.av_channel = ::protobuf::MessageField::some(audio);
    chan
}

/// Build the AV input (microphone) channel descriptor.
pub fn build_avinput_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut avinput = Wifi::AVInputChannel::new();
    avinput.set_stream_type(Wifi::avstream_type::Enum::AUDIO);
    let mut config = Wifi::AudioConfig::new();
    config.set_sample_rate(16000);
    config.set_bit_depth(16);
    config.set_channel_count(1);
    avinput.audio_config = ::protobuf::MessageField::some(config);

    chan.av_input_channel = ::protobuf::MessageField::some(avinput);
    chan
}

/// Build the media info/status channel descriptor.
pub fn build_media_info_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let media_info = Wifi::MediaInfoChannel::new();
    chan.media_infoChannel = ::protobuf::MessageField::some(media_info);
    chan
}

// ---------------------------------------------------------------------------
// Sensor channel stub
// ---------------------------------------------------------------------------

/// Build a sensor channel descriptor (night mode + driving status).
pub fn build_sensor_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut sensor = Wifi::SensorChannel::new();

    let mut night = Wifi::Sensor::new();
    night.set_type(Wifi::sensor_type::Enum::NIGHT_DATA);
    sensor.sensors.push(night);

    let mut driving = Wifi::Sensor::new();
    driving.set_type(Wifi::sensor_type::Enum::DRIVING_STATUS);
    sensor.sensors.push(driving);

    chan.sensor_channel = ::protobuf::MessageField::some(sensor);
    chan
}

/// Build a sensor start response frame (OK status).
pub fn sensor_start_response_frame(channel_id: ChannelId) -> Frame {
    let mut resp = Wifi::SensorStartResponseMessage::new();
    resp.set_status(Wifi::status::Enum::OK);

    let mut data = Vec::new();
    let t = (Wifi::sensor_channel_message::Enum::SENSOR_START_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&resp.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build a sensor event frame reporting driving status UNRESTRICTED.
/// Send this after responding to a DRIVING_STATUS sensor start request.
pub fn sensor_driving_status_frame(channel_id: ChannelId) -> Frame {
    let mut evt = Wifi::SensorEventIndication::new();
    let mut ds = Wifi::DrivingStatus::new();
    ds.set_status(0); // DrivingStatusEnum::UNRESTRICTED
    evt.driving_status.push(ds);

    let mut data = Vec::new();
    let t = (Wifi::sensor_channel_message::Enum::SENSOR_EVENT_INDICATION as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&evt.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build a sensor event frame reporting night mode off.
/// Send this after responding to a NIGHT_DATA sensor start request.
pub fn sensor_night_mode_frame(channel_id: ChannelId) -> Frame {
    let mut evt = Wifi::SensorEventIndication::new();
    let mut nm = Wifi::NightMode::new();
    nm.set_is_night(false);
    evt.night_mode.push(nm);

    let mut data = Vec::new();
    let t = (Wifi::sensor_channel_message::Enum::SENSOR_EVENT_INDICATION as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&evt.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

// ---------------------------------------------------------------------------
// Input channel stub
// ---------------------------------------------------------------------------

/// Build an input binding response frame (OK — accepts all keycodes/touch).
pub fn input_binding_response_frame(channel_id: ChannelId) -> Frame {
    let mut resp = Wifi::BindingResponse::new();
    resp.set_status(Wifi::status::Enum::OK);

    let mut data = Vec::new();
    let t = (Wifi::input_channel_message::Enum::BINDING_RESPONSE as u16).to_be_bytes();
    data.extend_from_slice(&t);
    data.extend_from_slice(&resp.write_to_bytes().unwrap());
    Frame::new_encrypted(channel_id, data)
}

/// Build an input channel descriptor (touch screen).
pub fn build_input_channel_descriptor(channel_id: ChannelId) -> Wifi::ChannelDescriptor {
    let mut chan = Wifi::ChannelDescriptor::new();
    chan.set_channel_id(channel_id as u32);

    let mut input = Wifi::InputChannel::new();
    let mut ts_config = Wifi::TouchConfig::new();
    ts_config.set_width(800);
    ts_config.set_height(480);
    input.touch_screen_config = ::protobuf::MessageField::some(ts_config);

    chan.input_channel = ::protobuf::MessageField::some(input);
    chan
}

// ---------------------------------------------------------------------------
// AV message parsing helpers (for acking)
// ---------------------------------------------------------------------------

/// The type of AV channel message received.
#[derive(Debug)]
pub enum AvMessage {
    SetupRequest { config_index: u32 },
    StartIndication { session: i32, config: u32 },
    StopIndication,
    MediaData { timestamp: Option<u64>, data: Vec<u8> },
    VideoFocusRequest { focused: bool },
    AckIndication { session: i32, value: u32 },
    InputOpenRequest,
}

/// Try to parse an AV channel frame.
pub fn parse_av_frame(frame: &Frame) -> Result<AvMessage, String> {
    let mut ty = [0u8; 2];
    ty.copy_from_slice(&frame.data[0..2]);
    let ty = u16::from_be_bytes(ty);

    let Some(msg_type) = Wifi::avchannel_message::Enum::from_i32(ty as i32) else {
        return Err(format!("Unknown AV message 0x{:x}", ty));
    };

    match msg_type {
        Wifi::avchannel_message::Enum::SETUP_REQUEST => {
            let m = Wifi::AVChannelSetupRequest::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid AVChannelSetupRequest: {}", e))?;
            Ok(AvMessage::SetupRequest {
                config_index: m.config_index(),
            })
        }
        Wifi::avchannel_message::Enum::START_INDICATION => {
            let m = Wifi::AVChannelStartIndication::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid AVChannelStartIndication: {}", e))?;
            Ok(AvMessage::StartIndication {
                session: m.session(),
                config: m.config(),
            })
        }
        Wifi::avchannel_message::Enum::STOP_INDICATION => Ok(AvMessage::StopIndication),
        Wifi::avchannel_message::Enum::AV_MEDIA_WITH_TIMESTAMP_INDICATION => {
            let ts = u64::from_be_bytes(
                frame.data[2..10]
                    .try_into()
                    .map_err(|_| "Short timestamp")?,
            );
            Ok(AvMessage::MediaData {
                timestamp: Some(ts),
                data: frame.data[10..].to_vec(),
            })
        }
        Wifi::avchannel_message::Enum::AV_MEDIA_INDICATION => Ok(AvMessage::MediaData {
            timestamp: None,
            data: frame.data[2..].to_vec(),
        }),
        Wifi::avchannel_message::Enum::VIDEO_FOCUS_REQUEST => {
            let m = Wifi::VideoFocusRequest::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid VideoFocusRequest: {}", e))?;
            let focused =
                m.focus_mode() == Wifi::video_focus_mode::Enum::FOCUSED;
            Ok(AvMessage::VideoFocusRequest { focused })
        }
        Wifi::avchannel_message::Enum::AV_MEDIA_ACK_INDICATION => {
            let m = Wifi::AVMediaAckIndication::parse_from_bytes(&frame.data[2..])
                .map_err(|e| format!("Invalid AVMediaAckIndication: {}", e))?;
            Ok(AvMessage::AckIndication {
                session: m.session(),
                value: m.value(),
            })
        }
        Wifi::avchannel_message::Enum::AV_INPUT_OPEN_REQUEST => {
            Ok(AvMessage::InputOpenRequest)
        }
        _ => Err(format!("Unhandled AV message 0x{:x}", ty as u32)),
    }
}
