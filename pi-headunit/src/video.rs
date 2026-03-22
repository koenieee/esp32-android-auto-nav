//! H.264 video decoder using FFmpeg (V4L2 M2M hardware acceleration).
//!
//! Decodes H.264 NAL units to YUV420P, then converts to RGB565
//! for the display (ESP32 SPI or HDMI framebuffer).

use anyhow::{Context, Result};

use ffmpeg_next as ffmpeg;
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::{context::Context as Scaler, flag::Flags};
use ffmpeg::util::frame::video::Video;

use spi_protocol as proto;

pub struct VideoDecoder {
    decoder: ffmpeg::decoder::Video,
    scaler: Option<Scaler>,
    out_width: u32,
    out_height: u32,
    /// Reusable RGB565 output buffer (flat)
    rgb565_buf: Vec<u8>,
}

// ffmpeg-next contexts contain raw pointers which are !Send / !Sync.
// We wrap them in a Mutex in the main app, preventing concurrent access.
unsafe impl Send for VideoDecoder {}

impl VideoDecoder {
    /// Create a decoder targeting the ESP32 display dimensions (480×320).
    pub fn new() -> Result<Self> {
        Self::new_with_size(
            proto::DISPLAY_WIDTH as u32,
            proto::DISPLAY_HEIGHT as u32,
        )
    }

    /// Create a decoder targeting a specific output resolution.
    pub fn new_with_size(out_width: u32, out_height: u32) -> Result<Self> {
        ffmpeg::init().unwrap();

        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264)
            .context("H.264 codec not found")?;

        log::info!("Video decoder: {:?} → {}×{} RGB565", codec.name(), out_width, out_height);

        let context = ffmpeg::codec::context::Context::new();
        let decoder = context.decoder().open_as(codec)?;
        let decoder = decoder.video()?;

        let rgb565_buf = vec![0u8; (out_width * out_height * 2) as usize];

        Ok(Self { decoder, scaler: None, out_width, out_height, rgb565_buf })
    }

    pub fn decode(&mut self, nal_data: &[u8]) -> Result<Option<&[u8]>> {
        self.decoder.send_packet(&ffmpeg::packet::Packet::copy(nal_data))?;

        let mut decoded_frame = Video::empty();

        match self.decoder.receive_frame(&mut decoded_frame) {
            Ok(_) => {
                let src_w = decoded_frame.width();
                let src_h = decoded_frame.height();
                let src_fmt = decoded_frame.format();

                if self.scaler.is_none()
                    || self.scaler.as_ref().unwrap().input().width != src_w
                    || self.scaler.as_ref().unwrap().input().height != src_h
                {
                    log::info!("Video input: {}×{} {:?}", src_w, src_h, src_fmt);
                    self.scaler = Some(Scaler::get(
                        src_fmt, src_w, src_h,
                        Pixel::RGB565LE, self.out_width, self.out_height,
                        Flags::BILINEAR,
                    )?);
                }

                let mut rgb_frame = Video::empty();
                self.scaler.as_mut().unwrap().run(&decoded_frame, &mut rgb_frame)?;

                let data = rgb_frame.data(0);
                let stride = rgb_frame.stride(0);
                let row_bytes = (self.out_width * 2) as usize;

                for y in 0..self.out_height as usize {
                    let src_idx = y * stride;
                    let dst_idx = y * row_bytes;
                    if src_idx + row_bytes <= data.len() && dst_idx + row_bytes <= self.rgb565_buf.len() {
                        self.rgb565_buf[dst_idx..dst_idx + row_bytes]
                            .copy_from_slice(&data[src_idx..src_idx + row_bytes]);
                    }
                }

                Ok(Some(&self.rgb565_buf))
            }
            Err(_) => Ok(None),
        }
    }
}
