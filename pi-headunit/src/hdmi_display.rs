//! HDMI framebuffer display output with on-screen log overlay.
//!
//! Mmaps /dev/fb0 and blits decoded video frames directly.
//! Supports 32bpp (XRGB8888) and 16bpp (RGB565) framebuffers.
//! Log messages are rendered below the video area using a built-in 8×8 font.

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::os::unix::io::AsRawFd;
use std::sync::Mutex;

// Android Auto 480p native resolution
pub const HDMI_VIDEO_W: u32 = 800;
pub const HDMI_VIDEO_H: u32 = 480;

// Linux framebuffer ioctl codes
const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;

// OSD font: 8×8 pixels per glyph, ASCII 32..127
const FONT_W: usize = 8;
const FONT_H: usize = 8;
const OSD_LINE_H: usize = FONT_H + 2; // 1px padding top+bottom
const OSD_MAX_LINES: usize = 12;

/// Global log buffer — written by the custom log sink, read by HdmiDisplay.
static OSD_LOG: Mutex<Option<VecDeque<String>>> = Mutex::new(None);

/// Initialize the global OSD log buffer and install the log sink.
pub fn init_osd_logger() {
    {
        let mut buf = OSD_LOG.lock().unwrap();
        *buf = Some(VecDeque::with_capacity(OSD_MAX_LINES + 1));
    }
    // We don't replace the env_logger — instead we add an OSD sink
    // by storing lines via push_osd_line() called from a log wrapper.
}

/// Push a line to the OSD log buffer (called from the log wrapper in main).
pub fn push_osd_line(line: &str) {
    if let Ok(mut buf) = OSD_LOG.lock() {
        if let Some(ref mut q) = *buf {
            // Truncate very long lines
            let s: String = line.chars().take(120).collect();
            q.push_back(s);
            while q.len() > OSD_MAX_LINES {
                q.pop_front();
            }
        }
    }
}

/// Read the current OSD lines.
fn read_osd_lines() -> Vec<String> {
    if let Ok(buf) = OSD_LOG.lock() {
        if let Some(ref q) = *buf {
            return q.iter().cloned().collect();
        }
    }
    Vec::new()
}

/// Cheap check: how many lines are buffered (no allocation).
fn osd_line_count() -> usize {
    if let Ok(buf) = OSD_LOG.lock() {
        if let Some(ref q) = *buf {
            return q.len();
        }
    }
    0
}

// Instead of a massive const table, render each character from a procedural match.
// This covers the printable ASCII range with readable glyphs.

/// Render character `ch` into an 8×8 bitmap (8 bytes, MSB=left pixel).
fn glyph(ch: u8) -> [u8; 8] {
    // Minimal hand-coded font for common chars; fallback = filled block
    match ch {
        b' '  => [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00],
        b'!'  => [0x18,0x18,0x18,0x18,0x18,0x00,0x18,0x00],
        b'"'  => [0x6C,0x6C,0x00,0x00,0x00,0x00,0x00,0x00],
        b'#'  => [0x6C,0x6C,0xFE,0x6C,0xFE,0x6C,0x6C,0x00],
        b'('  => [0x0C,0x18,0x30,0x30,0x30,0x18,0x0C,0x00],
        b')'  => [0x30,0x18,0x0C,0x0C,0x0C,0x18,0x30,0x00],
        b'*'  => [0x00,0x66,0x3C,0xFF,0x3C,0x66,0x00,0x00],
        b'+'  => [0x00,0x18,0x18,0x7E,0x18,0x18,0x00,0x00],
        b','  => [0x00,0x00,0x00,0x00,0x00,0x18,0x18,0x30],
        b'-'  => [0x00,0x00,0x00,0x7E,0x00,0x00,0x00,0x00],
        b'.'  => [0x00,0x00,0x00,0x00,0x00,0x18,0x18,0x00],
        b'/'  => [0x06,0x0C,0x18,0x30,0x60,0xC0,0x80,0x00],
        b'0'  => [0x7C,0xC6,0xCE,0xD6,0xE6,0xC6,0x7C,0x00],
        b'1'  => [0x18,0x38,0x18,0x18,0x18,0x18,0x7E,0x00],
        b'2'  => [0x7C,0xC6,0x06,0x1C,0x30,0x60,0xFE,0x00],
        b'3'  => [0x7C,0xC6,0x06,0x3C,0x06,0xC6,0x7C,0x00],
        b'4'  => [0x1C,0x3C,0x6C,0xCC,0xFE,0x0C,0x0C,0x00],
        b'5'  => [0xFE,0xC0,0xFC,0x06,0x06,0xC6,0x7C,0x00],
        b'6'  => [0x38,0x60,0xC0,0xFC,0xC6,0xC6,0x7C,0x00],
        b'7'  => [0xFE,0x06,0x0C,0x18,0x30,0x30,0x30,0x00],
        b'8'  => [0x7C,0xC6,0xC6,0x7C,0xC6,0xC6,0x7C,0x00],
        b'9'  => [0x7C,0xC6,0xC6,0x7E,0x06,0x0C,0x78,0x00],
        b':'  => [0x00,0x18,0x18,0x00,0x00,0x18,0x18,0x00],
        b'='  => [0x00,0x00,0x7E,0x00,0x7E,0x00,0x00,0x00],
        b'<'  => [0x0C,0x18,0x30,0x60,0x30,0x18,0x0C,0x00],
        b'>'  => [0x60,0x30,0x18,0x0C,0x18,0x30,0x60,0x00],
        b'?'  => [0x7C,0xC6,0x0C,0x18,0x18,0x00,0x18,0x00],
        b'@'  => [0x7C,0xC6,0xDE,0xDE,0xDC,0xC0,0x7E,0x00],
        b'A'  => [0x38,0x6C,0xC6,0xFE,0xC6,0xC6,0xC6,0x00],
        b'B'  => [0xFC,0xC6,0xC6,0xFC,0xC6,0xC6,0xFC,0x00],
        b'C'  => [0x7C,0xC6,0xC0,0xC0,0xC0,0xC6,0x7C,0x00],
        b'D'  => [0xF8,0xCC,0xC6,0xC6,0xC6,0xCC,0xF8,0x00],
        b'E'  => [0xFE,0xC0,0xC0,0xFC,0xC0,0xC0,0xFE,0x00],
        b'F'  => [0xFE,0xC0,0xC0,0xFC,0xC0,0xC0,0xC0,0x00],
        b'G'  => [0x7C,0xC6,0xC0,0xCE,0xC6,0xC6,0x7E,0x00],
        b'H'  => [0xC6,0xC6,0xC6,0xFE,0xC6,0xC6,0xC6,0x00],
        b'I'  => [0x7E,0x18,0x18,0x18,0x18,0x18,0x7E,0x00],
        b'J'  => [0x06,0x06,0x06,0x06,0xC6,0xC6,0x7C,0x00],
        b'K'  => [0xC6,0xCC,0xD8,0xF0,0xD8,0xCC,0xC6,0x00],
        b'L'  => [0xC0,0xC0,0xC0,0xC0,0xC0,0xC0,0xFE,0x00],
        b'M'  => [0xC6,0xEE,0xFE,0xD6,0xC6,0xC6,0xC6,0x00],
        b'N'  => [0xC6,0xE6,0xF6,0xDE,0xCE,0xC6,0xC6,0x00],
        b'O'  => [0x7C,0xC6,0xC6,0xC6,0xC6,0xC6,0x7C,0x00],
        b'P'  => [0xFC,0xC6,0xC6,0xFC,0xC0,0xC0,0xC0,0x00],
        b'Q'  => [0x7C,0xC6,0xC6,0xC6,0xD6,0xCC,0x76,0x00],
        b'R'  => [0xFC,0xC6,0xC6,0xFC,0xD8,0xCC,0xC6,0x00],
        b'S'  => [0x7C,0xC6,0xC0,0x7C,0x06,0xC6,0x7C,0x00],
        b'T'  => [0xFE,0x18,0x18,0x18,0x18,0x18,0x18,0x00],
        b'U'  => [0xC6,0xC6,0xC6,0xC6,0xC6,0xC6,0x7C,0x00],
        b'V'  => [0xC6,0xC6,0xC6,0xC6,0x6C,0x38,0x10,0x00],
        b'W'  => [0xC6,0xC6,0xC6,0xD6,0xFE,0xEE,0xC6,0x00],
        b'X'  => [0xC6,0xC6,0x6C,0x38,0x6C,0xC6,0xC6,0x00],
        b'Y'  => [0xC6,0xC6,0x6C,0x38,0x18,0x18,0x18,0x00],
        b'Z'  => [0xFE,0x06,0x0C,0x18,0x30,0x60,0xFE,0x00],
        b'['  => [0x3C,0x30,0x30,0x30,0x30,0x30,0x3C,0x00],
        b']'  => [0x3C,0x0C,0x0C,0x0C,0x0C,0x0C,0x3C,0x00],
        b'_'  => [0x00,0x00,0x00,0x00,0x00,0x00,0xFE,0x00],
        b'a'  => [0x00,0x00,0x7C,0x06,0x7E,0xC6,0x7E,0x00],
        b'b'  => [0xC0,0xC0,0xFC,0xC6,0xC6,0xC6,0xFC,0x00],
        b'c'  => [0x00,0x00,0x7C,0xC6,0xC0,0xC6,0x7C,0x00],
        b'd'  => [0x06,0x06,0x7E,0xC6,0xC6,0xC6,0x7E,0x00],
        b'e'  => [0x00,0x00,0x7C,0xC6,0xFE,0xC0,0x7C,0x00],
        b'f'  => [0x1C,0x30,0x7C,0x30,0x30,0x30,0x30,0x00],
        b'g'  => [0x00,0x00,0x7E,0xC6,0xC6,0x7E,0x06,0x7C],
        b'h'  => [0xC0,0xC0,0xFC,0xC6,0xC6,0xC6,0xC6,0x00],
        b'i'  => [0x18,0x00,0x38,0x18,0x18,0x18,0x3C,0x00],
        b'j'  => [0x0C,0x00,0x0C,0x0C,0x0C,0x0C,0xCC,0x78],
        b'k'  => [0xC0,0xC0,0xCC,0xD8,0xF0,0xD8,0xCC,0x00],
        b'l'  => [0x38,0x18,0x18,0x18,0x18,0x18,0x3C,0x00],
        b'm'  => [0x00,0x00,0xEC,0xFE,0xD6,0xC6,0xC6,0x00],
        b'n'  => [0x00,0x00,0xFC,0xC6,0xC6,0xC6,0xC6,0x00],
        b'o'  => [0x00,0x00,0x7C,0xC6,0xC6,0xC6,0x7C,0x00],
        b'p'  => [0x00,0x00,0xFC,0xC6,0xC6,0xFC,0xC0,0xC0],
        b'q'  => [0x00,0x00,0x7E,0xC6,0xC6,0x7E,0x06,0x06],
        b'r'  => [0x00,0x00,0xDC,0xE6,0xC0,0xC0,0xC0,0x00],
        b's'  => [0x00,0x00,0x7E,0xC0,0x7C,0x06,0xFC,0x00],
        b't'  => [0x30,0x30,0x7C,0x30,0x30,0x30,0x1C,0x00],
        b'u'  => [0x00,0x00,0xC6,0xC6,0xC6,0xC6,0x7E,0x00],
        b'v'  => [0x00,0x00,0xC6,0xC6,0xC6,0x6C,0x38,0x00],
        b'w'  => [0x00,0x00,0xC6,0xC6,0xD6,0xFE,0x6C,0x00],
        b'x'  => [0x00,0x00,0xC6,0x6C,0x38,0x6C,0xC6,0x00],
        b'y'  => [0x00,0x00,0xC6,0xC6,0xC6,0x7E,0x06,0x7C],
        b'z'  => [0x00,0x00,0xFE,0x0C,0x38,0x60,0xFE,0x00],
        b'{'  => [0x0E,0x18,0x18,0x70,0x18,0x18,0x0E,0x00],
        b'|'  => [0x18,0x18,0x18,0x18,0x18,0x18,0x18,0x00],
        b'}'  => [0x70,0x18,0x18,0x0E,0x18,0x18,0x70,0x00],
        _     => [0xAA,0x55,0xAA,0x55,0xAA,0x55,0xAA,0x55], // checkerboard fallback
    }
}

pub struct HdmiDisplay {
    fb_width: u32,
    fb_height: u32,
    bpp: u32,
    line_length: u32,
    x_offset: u32,
    y_offset: u32,
    fb_ptr: *mut u8,
    fb_size: usize,
    _file: std::fs::File,
    /// Frame counter for OSD throttling
    frame_count: u64,
    /// Last OSD line count (detect changes)
    last_osd_len: usize,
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

        Ok(Self { fb_width: xres, fb_height: yres, bpp, line_length, x_offset, y_offset, fb_ptr, fb_size, _file: file, frame_count: 0, last_osd_len: 0 })
    }

    /// Blit an RGB565 frame (HDMI_VIDEO_W × HDMI_VIDEO_H) onto the framebuffer,
    /// then periodically draw log overlay below the video area.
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

        // Throttle OSD: redraw every 60 frames (~2s) or when new log lines appear
        self.frame_count += 1;
        let cur_len = osd_line_count();
        if self.frame_count % 60 == 0 || cur_len != self.last_osd_len {
            self.last_osd_len = cur_len;
            self.draw_osd();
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

    /// Force-redraw the OSD (useful before video starts, to show boot logs).
    pub fn redraw_osd(&mut self) {
        self.draw_osd();
    }

    pub fn poll_touch(&mut self) -> anyhow::Result<Option<(spi_protocol::TouchAction, u16, u16)>> {
        Ok(None)
    }

    pub fn is_ready(&self) -> bool { true }

    /// Draw OSD log text below the video area, or overlaid at the bottom if no space.
    fn draw_osd(&mut self) {
        if self.bpp != 32 {
            return; // only 32bpp supported for OSD
        }

        let lines = read_osd_lines();
        if lines.is_empty() {
            return;
        }

        let osd_h = OSD_MAX_LINES * OSD_LINE_H;
        let video_bottom = (self.y_offset + HDMI_VIDEO_H) as usize;
        // If screen has space below video, draw there; otherwise overlay bottom of video
        let osd_top = if video_bottom + osd_h <= self.fb_height as usize {
            video_bottom
        } else {
            (self.fb_height as usize).saturating_sub(osd_h)
        };
        let osd_left = self.x_offset as usize;
        let max_chars = ((self.fb_width as usize).saturating_sub(osd_left)) / FONT_W;
        let ll = self.line_length as usize;

        // Clear OSD region with fast row-fill
        let row_bytes = max_chars * FONT_W * 4;
        // Pre-build one row of dark background pixels
        let mut bg_row = vec![0u8; row_bytes];
        for i in (0..row_bytes).step_by(4) {
            bg_row[i]     = 0x20; // B
            bg_row[i + 1] = 0x10; // G
            bg_row[i + 2] = 0x10; // R
            bg_row[i + 3] = 0xFF; // A
        }
        for row in 0..osd_h {
            let y = osd_top + row;
            if y >= self.fb_height as usize {
                break;
            }
            let off = y * ll + osd_left * 4;
            if off + row_bytes <= self.fb_size {
                unsafe {
                    std::ptr::copy_nonoverlapping(bg_row.as_ptr(), self.fb_ptr.add(off), row_bytes);
                }
            }
        }

        // Render each log line
        for (line_idx, line) in lines.iter().enumerate() {
            let base_y = osd_top + line_idx * OSD_LINE_H + 1; // 1px top padding
            for (ch_idx, ch) in line.bytes().enumerate() {
                if ch_idx >= max_chars {
                    break;
                }
                self.draw_char_32bpp(
                    osd_left + ch_idx * FONT_W,
                    base_y,
                    ch,
                    [0x00, 0xFF, 0x00, 0xFF], // green text (BGRA)
                );
            }
        }
    }

    /// Draw a single 8×8 character at (px, py) in 32bpp framebuffer.
    fn draw_char_32bpp(&mut self, px: usize, py: usize, ch: u8, color: [u8; 4]) {
        let bitmap = glyph(ch);
        let ll = self.line_length as usize;

        for row in 0..FONT_H {
            let y = py + row;
            if y >= self.fb_height as usize {
                break;
            }
            let bits = bitmap[row];
            for col in 0..FONT_W {
                if bits & (0x80 >> col) != 0 {
                    let x = px + col;
                    let off = y * ll + x * 4;
                    if off + 4 <= self.fb_size {
                        unsafe {
                            std::ptr::copy_nonoverlapping(color.as_ptr(), self.fb_ptr.add(off), 4);
                        }
                    }
                }
            }
        }
    }
}

impl Drop for HdmiDisplay {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.fb_ptr as *mut libc::c_void, self.fb_size); }
    }
}
