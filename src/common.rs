//! Messages common to all Android Auto channels.
//!
//! Ported from the upstream `android-auto` crate — same wire format,
//! but using our synchronous Frame type instead of tokio-based async.

use protobuf::{Enum, Message};

use crate::frame::{ChannelId, Frame};
use crate::proto::Wifi;

/// Messages that can appear on any channel (channel-open handshake).
#[derive(Debug)]
pub enum CommonMessage {
    ChannelOpenRequest(Wifi::ChannelOpenRequest),
    ChannelOpenResponse(ChannelId, Wifi::ChannelOpenResponse),
}

impl CommonMessage {
    /// Try to parse a common message from a frame.
    pub fn try_from_frame(frame: &Frame) -> Result<Self, String> {
        if !frame.header.frame.get_control() {
            return Err("Not a control/common message".into());
        }
        let mut ty = [0u8; 2];
        ty.copy_from_slice(&frame.data[0..2]);
        let ty = u16::from_be_bytes(ty);

        let Some(msg_type) = Wifi::CommonMessage::from_i32(ty as i32) else {
            return Err(format!("Unknown common message type 0x{:x}", ty));
        };

        match msg_type {
            Wifi::CommonMessage::CHANNEL_OPEN_REQUEST => {
                let m = Wifi::ChannelOpenRequest::parse_from_bytes(&frame.data[2..])
                    .map_err(|e| format!("Invalid ChannelOpenRequest: {}", e))?;
                Ok(Self::ChannelOpenRequest(m))
            }
            Wifi::CommonMessage::CHANNEL_OPEN_RESPONSE => {
                Err("Unexpected ChannelOpenResponse from phone".into())
            }
        }
    }

    /// Serialize a ChannelOpenResponse into a frame.
    pub fn open_response_frame(channel_id: ChannelId, status: Wifi::status::Enum) -> Frame {
        let mut resp = Wifi::ChannelOpenResponse::new();
        resp.set_status(status);
        let mut data = Vec::new();
        let t = (Wifi::CommonMessage::CHANNEL_OPEN_RESPONSE as u16).to_be_bytes();
        data.extend_from_slice(&t);
        data.extend_from_slice(&resp.write_to_bytes().unwrap());
        Frame::new_common_response(channel_id, data)
    }
}
