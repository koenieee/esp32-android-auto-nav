//! HDMI framebuffer display output.
//!
//! Mmaps /dev/fb0 and blits decoded video frames directly.
//! Supports 32bpp (XRGB8888) and 16bpp (RGB565) framebuffers.

use anyhow::{Context, Result};
use std::fs::OpenOptions;
use std::os::unix::io::AsRawFd;

// Android Auto 480p native resolution
pub const HDMI_VIDEO_W: u32 = 800;
pub const HDMI_VIDEO_H: u32 = 480;

// Linux framebuffer ioctl codes
const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;

pub struct HdmiDisplay {
    fb_width: u32,
    fb_height: u32,
    bpp: u32,
    line_length: u32,
    /// Top-left offset to center the video frame on the screen
    x_offset: u32,
    y_offset: u32,
    fb_ptr: *mut u8,
    fb_size: usize,
    /// Keep the file alive so the mmap stays valid
    _file: std::fs::File,
}

// Safe: we own the mmap exclusively and access it only from send_frame
unsafe impl Send for HdmiDisplay {}

impl HdmiDisplay {
    pub fn new(fb_path: &str) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(fb_path)
            .with_context(|| format!("opening framebuffer {}", fb_path))?;

        let fd = file.as_raw_fd();

        // Switch VT to graphics mode to stop the text console from overwriting fb
        // KD_GRAPHICS = 0x01, KDSETMODE = 0x4B3A
        if let Ok(tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty1") {
            unsafe {
                libc::ioctl(tty.as_raw_fd(), 0x4B3A, 0x01 as libc::c_int);
            }
            log::info!("Switched /dev/tty1 to graphics mode");
        }
        // Also hide the cursor: write ESC[?25l to tty1
        if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty1") {
            use std::io::Write;
            let _ = tty.write_all(b"\x1b[?25l");
        }

        // fb_var_screeninfo is 160 bytes; we only need the first few fields
        let mut vinfo = [0u8; 160];
        // fb_fix_screeninfo: id[16] + smem_start(8) + smem_len(4) + type(4) + type_aux(4) +
        //   visual(4) + x/y/ywrapstep(6) + pad(2) + line_length(4) = 52 bytes min, padded to 80
        let mut finfo = [0u8; 80];

        unsafe {
            libc::ioctl(fd, FBIOGET_VSCREENINFO, vinfo.as_mut_ptr() as *mut libc::c_void);
            libc::ioctl(fd, FBIOGET_FSCREENINFO, finfo.as_mut_ptr() as *mut libc::c_void);
        }

        // Parse fields at known byte offsets (all u32 little-endian on x86/ARM)
        let xres        = u32::from_ne_bytes(vinfo[0..4].try_into().unwrap());
        let yres        = u32::from_ne_bytes(vinfo[4..8].try_into().unwrap());
        let bpp         = u32::from_ne_bytes(vinfo[24..28].try_into().unwrap());
        // smem_len is at finfo[24] (after id[16] + smem_start usize[8])
        let smem_len    = u32::from_ne_bytes(finfo[24..28].try_into().unwrap());
        // line_length is at finfo[48]: after id(16)+smem_start(8)+smem_len(4)+type(4)+
        //   type_aux(4)+visual(4)+xpanstep(2)+ypanstep(2)+ywrapstep(2)+pad(2) = 48
        let line_length = u32::from_ne_bytes(finfo[48..52].try_into().unwrap());

        log::info!(
            "Framebuffer {}: {}×{} {}bpp, line_length={}",
            fb_path, xres, yres, bpp, line_length
        );

        let fb_size = smem_len as usize;
        let fb_ptr = unsafe {
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                fb_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if ptr == libc::MAP_FAILED {
                anyhow::bail!("mmap /dev/fb0 failed: {}", std::io::Error::last_os_error());
            }
            libc::memset(ptr, 0, fb_size); // clear to black
            ptr as *mut u8
        };

        // Center the video frame on the physical screen
        let x_offset = xres.saturating_sub(HDMI_VIDEO_W) / 2;
        let y_offset = yres.saturating_sub(HDMI_VIDEO_H) / 2;

        Ok(Self { fb_width: xres, fb_height: yres, bpp, line_length, x_offset, y_offset, fb_ptr, fb_size, _file: file })
    }

    /// Blit an RGB565 frame (HDMI_VIDEO_W × HDMI_VIDEO_H) onto the framebuffer.
    pub fn send_frame(&mut self, data: &[u8]) -> Result<()> {
        let w = HDMI_VIDEO_W.min(self.fb_width.saturating_sub(self.x_offset)) as usize;
        let h = HDMI_VIDEO_H.min(self.fb_height.saturating_sub(self.y_offset)) as usize;

        match self.bpp {
            32 => self.blit_to_32bpp(data, w, h),
            16 => self.blit_to_16bpp(data, w, h),
            _ => {
                log::warn!("Unsupported framebuffer bpp: {}", self.bpp);
            }
        }
        Ok(())
    }

    fn blit_to_32bpp(&mut self, data: &[u8], w: usize, h: usize) {
        let ll = self.line_length as usize;
        let xo = self.x_offset as usize;
        let yo = self.y_offset as usize;

        for y in 0..h {
            let src_row = y * HDMI_VIDEO_W as usize;
            let dst_row_base = (yo + y) * ll + xo * 4;

            for x in 0..w {
                let si = (src_row + x) * 2;
                if si + 1 >= data.len() { break; }

                let p = u16::from_le_bytes([data[si], data[si + 1]]);
                let r5 = ((p >> 11) & 0x1F) as u32;
                let g6 = ((p >> 5)  & 0x3F) as u32;
                let b5 = (p         & 0x1F) as u32;
                // Expand to 8-bit
                let r8 = (r5 << 3) | (r5 >> 2);
                let g8 = (g6 << 2) | (g6 >> 4);
                let b8 = (b5 << 3) | (b5 >> 2);

                let di = dst_row_base + x * 4;
                if di + 3 < self.fb_size {
                    unsafe {
                        // BGRA byte order for typical XRGB8888 little-endian framebuffer
                        *self.fb_ptr.add(di)     = b8 as u8;
                        *self.fb_ptr.add(di + 1) = g8 as u8;
                        *self.fb_ptr.add(di + 2) = r8 as u8;
                        *self.fb_ptr.add(di + 3) = 0xFF;
                    }
                }
            }
        }
    }

    fn blit_to_16bpp(&mut self, data: &[u8], w: usize, h: usize) {
        let ll = self.line_length as usize;
        let xo = self.x_offset as usize;
        let yo = self.y_offset as usize;

        for y in 0..h {
            let src_row_bytes = y * HDMI_VIDEO_W as usize * 2;
            let dst_row_bytes = (yo + y) * ll + xo * 2;
            let copy_len = w * 2;

            if src_row_bytes + copy_len <= data.len() && dst_row_bytes + copy_len <= self.fb_size {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr().add(src_row_bytes),
                        self.fb_ptr.add(dst_row_bytes),
                        copy_len,
                    );
                }
            }
        }
    }

    pub fn fill_color(&mut self, color: u16) {
        match self.bpp {
            32 => {
                let r5 = ((color >> 11) & 0x1F) as u32;
                let g6 = ((color >> 5)  & 0x3F) as u32;
                let b5 = (color         & 0x1F) as u32;
                let r8 = ((r5 << 3) | (r5 >> 2)) as u8;
                let g8 = ((g6 << 2) | (g6 >> 4)) as u8;
                let b8 = ((b5 << 3) | (b5 >> 2)) as u8;
                let pixel = [b8, g8, r8, 0xFF];
                let n = self.fb_size / 4;
                let ptr = self.fb_ptr as *mut [u8; 4];
                for i in 0..n {
                    unsafe { *ptr.add(i) = pixel; }
                }
            }
            16 => {
                let bytes = color.to_le_bytes();
                let n = self.fb_size / 2;
                let ptr = self.fb_ptr as *mut [u8; 2];
                for i in 0..n {
                    unsafe { *ptr.add(i) = bytes; }
                }
            }
            _ => {}
        }
    }

    pub fn wait_ready(&self, _timeout_ms: u64) -> bool { true }

    pub fn poll_touch(&mut self) -> anyhow::Result<Option<(spi_protocol::TouchAction, u16, u16)>> {
        Ok(None)
    }

    pub fn is_ready(&self) -> bool { true }
}

impl Drop for HdmiDisplay {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.fb_ptr as *mut libc::c_void, self.fb_size); }
    }
}
