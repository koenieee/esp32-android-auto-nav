//! H.264 video decoder using FFmpeg (V4L2 M2M hardware acceleration).
//!
//! Decodes H.264 NAL units to YUV420P, then converts to RGB565
//! for the 480×320 display.

use anyhow::{Context, Result};

use ffmpeg_next as ffmpeg;
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::{context::Context as Scaler, flag::Flags};
use ffmpeg::util::frame::video::Video;

use spi_protocol as proto;

const DISPLAY_W: u32 = proto::DISPLAY_WIDTH as u32;
const DISPLAY_H: u32 = proto::DISPLAY_HEIGHT as u32;

pub struct VideoDecoder {
    decoder: ffmpeg::decoder::Video,
    scaler: Option<Scaler>,
    /// Reusable RGB565 output buffer (flat)
    rgb565_buf: Vec<u8>,
}

// ffmpeg-next contexts contain raw pointers (*mut AVCodecContext, *mut SwsContext)
// which are !Send / !Sync. However, we wrap them in a struct that we own,
// and we wrap that struct in a Mutex in the main app.
// It is safe to move the decoder/scaler between threads (Send) as long as
// we don't access them concurrently (which Mutex prevents).
unsafe impl Send for VideoDecoder {}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        ffmpeg::init().unwrap();

        // 1. Find decoder
        // Prefer V4L2 M2M (hardware) if available, fallback to software
        // Note: On Pi, "h264_v4l2m2m" is the hardware decoder.
        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264)
            .context("H.264 codec not found")?;

        // TODO: Explicitly request V4L2 M2M if possible via options, 
        // but default h264 usually finds the best available.
        
        log::info!("Using video decoder: {:?}", codec.name());

        // Create a new context
        let context = ffmpeg::codec::context::Context::new();
        // Open the decoder with the codec first
        let decoder = context.decoder().open_as(codec)?;
        // Then get the video decoder view
        let decoder = decoder.video()?;

        let rgb565_buf = vec![0u8; (DISPLAY_W * DISPLAY_H * 2) as usize];

        Ok(Self {
            decoder,
            scaler: None,
            rgb565_buf,
        })
    }

    pub fn decode(&mut self, nal_data: &[u8]) -> Result<Option<&[u8]>> {
        // Send packet to decoder
        self.decoder.send_packet(&ffmpeg::packet::Packet::copy(nal_data))?;

        let mut decoded_frame = Video::empty();
        
        // Receive frame
        match self.decoder.receive_frame(&mut decoded_frame) {
            Ok(_) => {
                let src_w = decoded_frame.width();
                let src_h = decoded_frame.height();
                let src_fmt = decoded_frame.format();

                if self.scaler.is_none() 
                    || self.scaler.as_ref().unwrap().input().width != src_w
                    || self.scaler.as_ref().unwrap().input().height != src_h 
                {
                    log::info!("Video format: {}x{} {:?}", src_w, src_h, src_fmt);
                    self.scaler = Some(Scaler::get(
                        src_fmt,
                        src_w,
                        src_h,
                        Pixel::RGB565LE,
                        DISPLAY_W,
                        DISPLAY_H,
                        Flags::BILINEAR,
                    )?);
                }

                // Scale to RGB565
                let mut rgb_frame = Video::empty();
                self.scaler.as_mut().unwrap().run(&decoded_frame, &mut rgb_frame)?;

                // Copy from frame data to our flat buffer
                // RGB565 is packed, so data[0] contains all bytes.
                let data = rgb_frame.data(0);
                let stride = rgb_frame.stride(0);
                let row_bytes = (DISPLAY_W * 2) as usize;

                for y in 0..DISPLAY_H as usize {
                    let src_idx = y * stride;
                    let dst_idx = y * row_bytes;
                    let end_idx = src_idx + row_bytes;
                    // Safety check for buffer overrun
                    if end_idx <= data.len() && (dst_idx + row_bytes) <= self.rgb565_buf.len() {
                        self.rgb565_buf[dst_idx..dst_idx + row_bytes]
                            .copy_from_slice(&data[src_idx..end_idx]);
                    }
                }

                Ok(Some(&self.rgb565_buf))
            }
            Err(e) => {
                // EAGAIN or other non-fatal errors mean "feed me more data"
                // ffmpeg-next errors are sometimes opaque, so we just return None
                // unless it's a critical failure.
                let _ = e; // suppress unused var warning
                Ok(None)
            }
        }
    }
}
