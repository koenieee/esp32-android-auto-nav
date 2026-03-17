//! H.264 video decoder using OpenH264.
//!
//! Decodes H.264 NAL units to I420 (YUV420), then converts to RGB565
//! for the 480×320 display.

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use spi_protocol as proto;

const DISPLAY_W: usize = proto::DISPLAY_WIDTH as usize;
const DISPLAY_H: usize = proto::DISPLAY_HEIGHT as usize;

/// Video frame decoder + I420→RGB565 converter.
pub struct VideoDecoder {
    decoder: Decoder,
    /// Reusable RGB565 output buffer (480 × 320 × 2 bytes)
    rgb565_buf: Vec<u8>,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        let decoder = Decoder::new().context("creating OpenH264 decoder")?;
        let rgb565_buf = vec![0u8; DISPLAY_W * DISPLAY_H * 2];
        Ok(Self {
            decoder,
            rgb565_buf,
        })
    }

    /// Decode an H.264 NAL unit and return the RGB565 frame (480×320).
    ///
    /// Returns None if the NAL didn't produce a displayable frame
    /// (e.g. SPS/PPS parameter sets).
    pub fn decode(&mut self, nal_data: &[u8]) -> Result<Option<&[u8]>> {
        let yuv = match self.decoder.decode(nal_data) {
            Ok(Some(yuv)) => yuv,
            Ok(None) => return Ok(None),
            Err(e) => {
                log::warn!("H.264 decode error: {:?}", e);
                return Ok(None);
            }
        };

        let (width, height) = yuv.dimensions();
        if width == 0 || height == 0 {
            return Ok(None);
        }

        let y_plane = yuv.y();
        let u_plane = yuv.u();
        let v_plane = yuv.v();

        let (y_stride, u_stride, _v_stride) = yuv.strides();

        i420_to_rgb565_downscale(
            y_plane,
            u_plane,
            v_plane,
            y_stride,
            u_stride,
            width,
            height,
            &mut self.rgb565_buf,
        );

        Ok(Some(&self.rgb565_buf))
    }
}

/// Convert I420 (YUV420) to RGB565, downscaling from source to 480×320.
///
/// Uses nearest-neighbor sampling for speed.
fn i420_to_rgb565_downscale(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    y_stride: usize,
    u_stride: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
) {
    for dy in 0..DISPLAY_H {
        // Map display Y → source Y (nearest-neighbor)
        let sy = dy * src_h / DISPLAY_H;

        for dx in 0..DISPLAY_W {
            // Map display X → source X
            let sx = dx * src_w / DISPLAY_W;

            let y_val = y_plane[sy * y_stride + sx] as i32;
            let u_val = u_plane[(sy / 2) * u_stride + (sx / 2)] as i32 - 128;
            let v_val = v_plane[(sy / 2) * u_stride + (sx / 2)] as i32 - 128;

            // BT.601 YUV → RGB
            let r = (y_val + ((351 * v_val) >> 8)).clamp(0, 255) as u16;
            let g = (y_val - ((179 * v_val + 86 * u_val) >> 8)).clamp(0, 255) as u16;
            let b = (y_val + ((443 * u_val) >> 8)).clamp(0, 255) as u16;

            // RGB565: RRRRRGGG GGGBBBBB
            let pixel = ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3);

            let offset = (dy * DISPLAY_W + dx) * 2;
            dst[offset] = (pixel >> 8) as u8;
            dst[offset + 1] = (pixel & 0xFF) as u8;
        }
    }
}
