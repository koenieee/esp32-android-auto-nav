//! Android Auto frame protocol layer.
//!
//! This module implements the binary framing protocol used by Android Auto.
//! Rewritten from the upstream `android-auto` crate to use synchronous `std::io`
//! instead of `tokio::io`, making it compatible with ESP-IDF.

use std::io::{Read, Write};

use anyhow::{Context, Result, bail};

/// The Android Auto protocol version we support.
pub const VERSION: (u16, u16) = (1, 1);

/// Maximum payload size for a single frame.
pub const MAX_FRAME_DATA_SIZE: usize = 0x4000;

/// Channel identifier type — each channel gets a u8 ID.
pub type ChannelId = u8;

// ---------------------------------------------------------------------------
// Frame header
// ---------------------------------------------------------------------------

/// Specifies how a frame relates to a multi-frame packet.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum FrameHeaderType {
    Middle = 0,
    First = 1,
    Last = 2,
    Single = 3,
}

impl From<u8> for FrameHeaderType {
    fn from(value: u8) -> Self {
        match value & 3 {
            0 => Self::Middle,
            1 => Self::First,
            2 => Self::Last,
            _ => Self::Single,
        }
    }
}

impl From<FrameHeaderType> for u8 {
    fn from(value: FrameHeaderType) -> Self {
        value as u8
    }
}

#[allow(missing_docs)]
mod frame_header_bits {
    bitfield::bitfield! {
        #[derive(Copy, Clone)]
        pub struct FrameHeaderContents(u8);
        impl Debug;
        impl new;
        u8;
        /// True indicates the frame is encrypted.
        pub get_encryption, set_encryption: 3;
        /// The frame header type.
        pub from into super::FrameHeaderType, get_frame_type, set_frame_type: 1, 0;
        /// True when frame is for control (common), false when channel-specific.
        pub get_control, set_control: 2;
    }
}
pub use frame_header_bits::FrameHeaderContents;

/// A frame header: channel id + flags byte.
#[derive(Copy, Clone, Debug)]
pub struct FrameHeader {
    pub channel_id: ChannelId,
    pub frame: FrameHeaderContents,
}

impl FrameHeader {
    /// Serialize this header into the given buffer.
    pub fn write_to(&self, buf: &mut Vec<u8>) {
        buf.push(self.channel_id);
        buf.push(self.frame.0);
    }
}

// ---------------------------------------------------------------------------
// Frame
// ---------------------------------------------------------------------------

/// A reassembled Android Auto frame (multi-frame packets are combined).
#[derive(Debug)]
pub struct Frame {
    pub header: FrameHeader,
    pub data: Vec<u8>,
}

impl Frame {
    /// Build the raw bytes for this frame, ready to write to the wire.
    /// If `tls` is Some, the payload is encrypted first.
    pub fn to_wire_bytes(&self, tls: Option<&mut TlsState>) -> Vec<u8> {
        let mut buf = Vec::new();
        self.header.write_to(&mut buf);

        if self.header.frame.get_encryption() {
            if let Some(tls) = tls {
                let encrypted = tls.encrypt(&self.data);
                buf.extend_from_slice(&(encrypted.len() as u16).to_be_bytes());
                buf.extend_from_slice(&encrypted);
            } else {
                panic!("Frame requires encryption but no TLS state provided");
            }
        } else {
            buf.extend_from_slice(&(self.data.len() as u16).to_be_bytes());
            buf.extend_from_slice(&self.data);
        }
        buf
    }

    /// Create a simple single-frame (encrypted, channel-specific).
    pub fn new_encrypted(channel_id: ChannelId, data: Vec<u8>) -> Self {
        Self {
            header: FrameHeader {
                channel_id,
                frame: FrameHeaderContents::new(true, FrameHeaderType::Single, false),
            },
            data,
        }
    }

    /// Create a simple single-frame (unencrypted, control channel).
    pub fn new_control_unencrypted(data: Vec<u8>) -> Self {
        Self {
            header: FrameHeader {
                channel_id: 0,
                frame: FrameHeaderContents::new(false, FrameHeaderType::Single, false),
            },
            data,
        }
    }

    /// Create a simple single-frame (encrypted, control channel).
    pub fn new_control_encrypted(data: Vec<u8>) -> Self {
        Self {
            header: FrameHeader {
                channel_id: 0,
                frame: FrameHeaderContents::new(true, FrameHeaderType::Single, false),
            },
            data,
        }
    }

    /// Create a common (control-bit set) encrypted frame for a specific channel.
    pub fn new_common_response(channel_id: ChannelId, data: Vec<u8>) -> Self {
        Self {
            header: FrameHeader {
                channel_id,
                frame: FrameHeaderContents::new(true, FrameHeaderType::Single, true),
            },
            data,
        }
    }
}

// ---------------------------------------------------------------------------
// Frame reader — synchronous, works over any std::io::Read
// ---------------------------------------------------------------------------

/// Accumulates multi-frame packets into complete frames.
pub struct FrameReader {
    rx_sofar: Vec<Vec<u8>>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            rx_sofar: Vec::new(),
        }
    }

    /// Read one complete frame from the stream.
    /// Handles multi-frame reassembly transparently.
    /// The `tls` state is used to decrypt encrypted frames.
    pub fn read_frame<R: Read>(
        &mut self,
        stream: &mut R,
        tls: &mut TlsState,
    ) -> Result<Frame> {
        loop {
            // Read header (2 bytes)
            let mut hdr = [0u8; 2];
            stream.read_exact(&mut hdr).context("reading frame header")?;
            let channel_id = hdr[0];
            let mut flags = FrameHeaderContents::new(false, FrameHeaderType::Single, false);
            flags.0 = hdr[1];
            let header = FrameHeader {
                channel_id,
                frame: flags,
            };

            // Read length
            let frame_type = header.frame.get_frame_type();
            let len = if frame_type == FrameHeaderType::First {
                // First frame of multi-frame has 6-byte header (2 len + 4 total len)
                let mut p = [0u8; 6];
                stream.read_exact(&mut p).context("reading first-frame length")?;
                u16::from_be_bytes([p[0], p[1]])
            } else {
                let mut p = [0u8; 2];
                stream.read_exact(&mut p).context("reading frame length")?;
                u16::from_be_bytes(p)
            };

            // Read payload
            let mut payload = vec![0u8; len as usize];
            stream.read_exact(&mut payload).context("reading frame payload")?;

            // Decrypt if needed
            let plaintext = if header.frame.get_encryption() {
                tls.decrypt(&payload)?
            } else {
                payload
            };

            // Reassemble multi-frame packets
            match frame_type {
                FrameHeaderType::Single => {
                    return Ok(Frame {
                        header,
                        data: plaintext,
                    });
                }
                FrameHeaderType::First => {
                    self.rx_sofar.clear();
                    self.rx_sofar.push(plaintext);
                }
                FrameHeaderType::Middle => {
                    self.rx_sofar.push(plaintext);
                }
                FrameHeaderType::Last => {
                    self.rx_sofar.push(plaintext);
                    let data: Vec<u8> = self.rx_sofar.drain(..).flatten().collect();
                    return Ok(Frame { header, data });
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Frame writer — synchronous
// ---------------------------------------------------------------------------

/// Writes frames to the stream, encrypting as needed.
pub fn write_frame<W: Write>(
    stream: &mut W,
    frame: &Frame,
    tls: &mut TlsState,
) -> Result<()> {
    let bytes = frame.to_wire_bytes(Some(tls));
    stream.write_all(&bytes).context("writing frame")?;
    stream.flush().context("flushing frame")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TLS state — wraps ESP-IDF mbedtls for Android Auto encryption
// ---------------------------------------------------------------------------
//
// Android Auto tunnels TLS records inside its own frame protocol.
// The head unit acts as the TLS **client**; the phone is the TLS server.
// We use mbedtls with buffer-based I/O (no socket) so we can manually
// feed/drain TLS records to/from the AA frame layer.
//
// Key protocol details (from upstream crate analysis):
// - TLS 1.2 with ECDHE_RSA_AES_GCM ciphers
// - Mutual TLS: head unit presents client cert from cert.rs
// - Server cert verification is DISABLED (phone cert accepted blindly)
// - Certs are X.509 v1 (Google Automotive Link CA, 2014)

use std::ffi::c_void;

/// Buffer-based I/O context for mbedtls send/recv callbacks.
///
/// mbedtls calls our `bio_send` / `bio_recv` callbacks with a pointer
/// to this struct. We push outgoing TLS records to `tx` and feed
/// incoming TLS records via `rx`.
struct BioBuf {
    /// Incoming data (phone → mbedtls): fed by `process_handshake` / `decrypt`
    rx: Vec<u8>,
    rx_pos: usize,
    /// Outgoing data (mbedtls → phone): drained by `start_handshake` / `encrypt`
    tx: Vec<u8>,
}

impl BioBuf {
    fn new() -> Self {
        Self {
            rx: Vec::with_capacity(8192),
            rx_pos: 0,
            tx: Vec::with_capacity(8192),
        }
    }

    /// Feed incoming data that mbedtls will read via bio_recv.
    fn feed(&mut self, data: &[u8]) {
        // Compact if all previous data consumed
        if self.rx_pos > 0 && self.rx_pos == self.rx.len() {
            self.rx.clear();
            self.rx_pos = 0;
        }
        self.rx.extend_from_slice(data);
    }

    /// Drain all outgoing data produced by mbedtls via bio_send.
    fn drain_tx(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tx)
    }

    fn rx_available(&self) -> usize {
        self.rx.len() - self.rx_pos
    }
}

/// mbedtls send callback: stores outgoing TLS records in BioBuf.tx
unsafe extern "C" fn bio_send(
    ctx: *mut c_void,
    buf: *const u8,
    len: usize,
) -> i32 {
    let bio = &mut *(ctx as *mut BioBuf);
    let data = std::slice::from_raw_parts(buf, len);
    bio.tx.extend_from_slice(data);
    len as i32
}

/// mbedtls recv callback: reads incoming TLS records from BioBuf.rx
unsafe extern "C" fn bio_recv(
    ctx: *mut c_void,
    buf: *mut u8,
    len: usize,
) -> i32 {
    let bio = &mut *(ctx as *mut BioBuf);
    let available = bio.rx_available();
    if available == 0 {
        return esp_idf_sys::MBEDTLS_ERR_SSL_WANT_READ;
    }
    let to_copy = std::cmp::min(available, len);
    std::ptr::copy_nonoverlapping(
        bio.rx.as_ptr().add(bio.rx_pos),
        buf,
        to_copy,
    );
    bio.rx_pos += to_copy;
    to_copy as i32
}

/// Wraps TLS encryption/decryption state using ESP-IDF's mbedtls.
///
/// Uses buffer-based I/O so TLS records can be tunneled inside
/// Android Auto frames rather than operating on a raw socket.
pub struct TlsState {
    /// Whether the TLS handshake has completed successfully.
    pub handshake_complete: bool,
    /// The mbedtls state, initialized lazily on first handshake.
    inner: Option<TlsInner>,
}

/// Heap-allocated mbedtls contexts. Each is individually boxed to ensure
/// stable addresses (mbedtls stores internal self-referential pointers).
struct TlsInner {
    ssl: *mut esp_idf_sys::mbedtls_ssl_context,
    conf: *mut esp_idf_sys::mbedtls_ssl_config,
    cacert: *mut esp_idf_sys::mbedtls_x509_crt,
    clicert: *mut esp_idf_sys::mbedtls_x509_crt,
    pkey: *mut esp_idf_sys::mbedtls_pk_context,
    ctr_drbg: *mut esp_idf_sys::mbedtls_ctr_drbg_context,
    entropy: *mut esp_idf_sys::mbedtls_entropy_context,
    bio: *mut BioBuf,
}

impl TlsInner {
    /// Initialize all mbedtls contexts, load certs, configure as TLS client.
    fn new() -> Result<Self> {
        use crate::cert;
        unsafe {
            // Allocate all contexts individually on the heap
            let ssl = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_ssl_context>()));
            let conf = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_ssl_config>()));
            let cacert = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_x509_crt>()));
            let clicert = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_x509_crt>()));
            let pkey = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_pk_context>()));
            let ctr_drbg = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_ctr_drbg_context>()));
            let entropy = Box::into_raw(Box::new(std::mem::zeroed::<esp_idf_sys::mbedtls_entropy_context>()));
            let bio = Box::into_raw(Box::new(BioBuf::new()));

            // Initialize all contexts
            esp_idf_sys::mbedtls_ssl_init(ssl);
            esp_idf_sys::mbedtls_ssl_config_init(conf);
            esp_idf_sys::mbedtls_x509_crt_init(cacert);
            esp_idf_sys::mbedtls_x509_crt_init(clicert);
            esp_idf_sys::mbedtls_pk_init(pkey);
            esp_idf_sys::mbedtls_ctr_drbg_init(ctr_drbg);
            esp_idf_sys::mbedtls_entropy_init(entropy);

            // Seed the random number generator
            let pers = b"android_auto_tls";
            let ret = esp_idf_sys::mbedtls_ctr_drbg_seed(
                ctr_drbg,
                Some(esp_idf_sys::mbedtls_entropy_func),
                entropy as *mut c_void,
                pers.as_ptr(),
                pers.len(),
            );
            if ret != 0 {
                bail!("mbedtls_ctr_drbg_seed failed: -0x{:04X}", -ret);
            }

            // Load CA certificate (Google Automotive Link root)
            // mbedtls_x509_crt_parse expects null-terminated PEM
            let mut ca_pem = cert::AAUTO_CERT.to_vec();
            ca_pem.push(0);
            let ret = esp_idf_sys::mbedtls_x509_crt_parse(
                cacert,
                ca_pem.as_ptr(),
                ca_pem.len(),
            );
            if ret != 0 {
                log::warn!("CA cert parse returned {} (may be OK for v1 certs)", ret);
            }

            // Load client certificate
            let mut cli_pem = cert::CERTIFICATE.to_vec();
            cli_pem.push(0);
            let ret = esp_idf_sys::mbedtls_x509_crt_parse(
                clicert,
                cli_pem.as_ptr(),
                cli_pem.len(),
            );
            if ret != 0 {
                bail!("Client cert parse failed: -0x{:04X}", -ret);
            }

            // Load client private key
            let mut key_pem = cert::PRIVATE_KEY.to_vec();
            key_pem.push(0);
            let ret = esp_idf_sys::mbedtls_pk_parse_key(
                pkey,
                key_pem.as_ptr(),
                key_pem.len(),
                std::ptr::null(), // no password
                0,
                Some(esp_idf_sys::mbedtls_ctr_drbg_random),
                ctr_drbg as *mut c_void,
            );
            if ret != 0 {
                bail!("Private key parse failed: -0x{:04X}", -ret);
            }

            // Configure as TLS client, stream transport, default preset
            let ret = esp_idf_sys::mbedtls_ssl_config_defaults(
                conf,
                esp_idf_sys::MBEDTLS_SSL_IS_CLIENT as i32,
                esp_idf_sys::MBEDTLS_SSL_TRANSPORT_STREAM as i32,
                esp_idf_sys::MBEDTLS_SSL_PRESET_DEFAULT as i32,
            );
            if ret != 0 {
                bail!("mbedtls_ssl_config_defaults failed: -0x{:04X}", -ret);
            }

            // Force TLS 1.2 only (no TLS 1.3) — matches aa-proxy-rs behavior
            // mbedtls_ssl_conf_max/min_tls_version are static inline, so set fields directly
            (*conf).private_max_tls_version = esp_idf_sys::mbedtls_ssl_protocol_version_MBEDTLS_SSL_VERSION_TLS1_2;
            (*conf).private_min_tls_version = esp_idf_sys::mbedtls_ssl_protocol_version_MBEDTLS_SSL_VERSION_TLS1_2;

            // Skip server certificate verification (matches upstream behavior)
            esp_idf_sys::mbedtls_ssl_conf_authmode(
                conf,
                esp_idf_sys::MBEDTLS_SSL_VERIFY_NONE as i32,
            );

            // Set CA chain and client certificate
            esp_idf_sys::mbedtls_ssl_conf_ca_chain(conf, cacert, std::ptr::null_mut());
            let ret = esp_idf_sys::mbedtls_ssl_conf_own_cert(conf, clicert, pkey);
            if ret != 0 {
                bail!("mbedtls_ssl_conf_own_cert failed: -0x{:04X}", -ret);
            }

            // Set RNG
            esp_idf_sys::mbedtls_ssl_conf_rng(
                conf,
                Some(esp_idf_sys::mbedtls_ctr_drbg_random),
                ctr_drbg as *mut c_void,
            );

            // Apply config to SSL context
            let ret = esp_idf_sys::mbedtls_ssl_setup(ssl, conf);
            if ret != 0 {
                bail!("mbedtls_ssl_setup failed: -0x{:04X}", -ret);
            }

            // Set hostname (dummy — server cert not verified anyway)
            let hostname = std::ffi::CString::new("androidauto").unwrap();
            esp_idf_sys::mbedtls_ssl_set_hostname(ssl, hostname.as_ptr());

            // Set buffer-based I/O callbacks
            esp_idf_sys::mbedtls_ssl_set_bio(
                ssl,
                bio as *mut c_void,
                Some(bio_send),
                Some(bio_recv),
                None, // no recv_timeout
            );

            log::info!("mbedtls TLS client initialized (certs loaded, VERIFY_NONE)");

            Ok(TlsInner {
                ssl,
                conf,
                cacert,
                clicert,
                pkey,
                ctr_drbg,
                entropy,
                bio,
            })
        }
    }

    /// Run handshake steps until mbedtls needs more data or completes.
    /// Returns (output_bytes, is_complete).
    fn run_handshake_steps(&mut self) -> Result<(Vec<u8>, bool)> {
        unsafe {
            let mut step_count = 0u32;
            loop {
                let state_before = (*self.ssl).private_state;
                let ret = esp_idf_sys::mbedtls_ssl_handshake_step(self.ssl);
                let state_after = (*self.ssl).private_state;
                step_count += 1;
                log::debug!("TLS handshake step {}: state {} -> {}, ret={}", step_count, state_before, state_after, ret);

                if ret == 0 {
                    // Check if handshake is fully complete
                    if state_after == esp_idf_sys::mbedtls_ssl_states_MBEDTLS_SSL_HANDSHAKE_OVER as i32 {
                        let output = (*self.bio).drain_tx();
                        log::info!("TLS: handshake OVER after {} steps ({} bytes output)", step_count, output.len());
                        return Ok((output, true));
                    }
                    // Step succeeded but handshake not done — continue
                    continue;
                } else if ret == esp_idf_sys::MBEDTLS_ERR_SSL_WANT_READ {
                    // mbedtls needs more data from the phone
                    let output = (*self.bio).drain_tx();
                    log::info!("TLS: WANT_READ after {} steps, state={}, {} bytes output", step_count, state_after, output.len());
                    return Ok((output, false));
                } else {
                    log::error!("TLS handshake step failed at state {}: -0x{:04X}", state_after, -ret);
                    bail!("mbedtls_ssl_handshake_step failed: -0x{:04X}", -ret);
                }
            }
        }
    }
}

impl Drop for TlsInner {
    fn drop(&mut self) {
        unsafe {
            esp_idf_sys::mbedtls_ssl_free(self.ssl);
            esp_idf_sys::mbedtls_ssl_config_free(self.conf);
            esp_idf_sys::mbedtls_x509_crt_free(self.cacert);
            esp_idf_sys::mbedtls_x509_crt_free(self.clicert);
            esp_idf_sys::mbedtls_pk_free(self.pkey);
            esp_idf_sys::mbedtls_ctr_drbg_free(self.ctr_drbg);
            esp_idf_sys::mbedtls_entropy_free(self.entropy);
            // Reconstruct Boxes so they get freed
            let _ = Box::from_raw(self.ssl);
            let _ = Box::from_raw(self.conf);
            let _ = Box::from_raw(self.cacert);
            let _ = Box::from_raw(self.clicert);
            let _ = Box::from_raw(self.pkey);
            let _ = Box::from_raw(self.ctr_drbg);
            let _ = Box::from_raw(self.entropy);
            let _ = Box::from_raw(self.bio);
        }
        log::info!("mbedtls TLS context freed");
    }
}

impl TlsState {
    /// Create a new TLS state (not yet connected).
    pub fn new() -> Self {
        Self {
            handshake_complete: false,
            inner: None,
        }
    }

    /// Start the TLS handshake. Initializes mbedtls and generates the
    /// ClientHello. Returns the TLS records to send to the phone inside
    /// an SslHandshake control message.
    pub fn start_handshake(&mut self) -> Result<Option<Vec<u8>>> {
        log::info!("TLS: starting handshake (mbedtls client)");

        let inner = TlsInner::new()?;
        self.inner = Some(inner);

        let inner = self.inner.as_mut().unwrap();
        let (output, complete) = inner.run_handshake_steps()?;

        if complete {
            self.handshake_complete = true;
            log::info!("TLS: handshake completed in one step (unlikely but handled)");
        }

        if output.is_empty() {
            Ok(None)
        } else {
            log::info!("TLS: ClientHello generated ({} bytes)", output.len());
            Ok(Some(output))
        }
    }

    /// Process TLS handshake data received from the phone.
    /// Returns response TLS records to send back (if any).
    pub fn process_handshake(&mut self, incoming: &[u8]) -> Result<Option<Vec<u8>>> {
        let inner = self.inner.as_mut()
            .ok_or_else(|| anyhow::anyhow!("TLS not initialized — call start_handshake first"))?;

        // Feed incoming TLS records to mbedtls
        unsafe { (*inner.bio).feed(incoming); }

        let (output, complete) = inner.run_handshake_steps()?;

        if complete {
            self.handshake_complete = true;
            log::info!("TLS: handshake complete — encryption active");
        }

        if output.is_empty() {
            Ok(None)
        } else {
            log::info!("TLS: handshake response ({} bytes)", output.len());
            Ok(Some(output))
        }
    }

    /// Encrypt plaintext data for sending to the phone.
    /// Returns TLS records (ciphertext) to be sent in an encrypted AA frame.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let inner = match self.inner.as_mut() {
            Some(i) => i,
            None => {
                log::warn!("TLS encrypt called but not initialized — passing through");
                return plaintext.to_vec();
            }
        };

        if !self.handshake_complete {
            log::warn!("TLS encrypt called before handshake complete — passing through");
            return plaintext.to_vec();
        }

        unsafe {
            let ret = esp_idf_sys::mbedtls_ssl_write(
                inner.ssl,
                plaintext.as_ptr(),
                plaintext.len(),
            );
            if ret < 0 {
                log::error!("mbedtls_ssl_write failed: -0x{:04X}", -ret);
                return plaintext.to_vec(); // fallback: pass through
            }
            (*inner.bio).drain_tx()
        }
    }

    /// Decrypt ciphertext received from the phone.
    /// Feed TLS records and return the decrypted plaintext.
    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let inner = match self.inner.as_mut() {
            Some(i) => i,
            None => {
                log::warn!("TLS decrypt called but not initialized — passing through");
                return Ok(ciphertext.to_vec());
            }
        };

        if !self.handshake_complete {
            log::warn!("TLS decrypt called before handshake complete — passing through");
            return Ok(ciphertext.to_vec());
        }

        unsafe {
            // Feed ciphertext to mbedtls
            (*inner.bio).feed(ciphertext);

            // Read decrypted plaintext
            let mut plaintext = vec![0u8; ciphertext.len() + 1024]; // generous buffer
            let ret = esp_idf_sys::mbedtls_ssl_read(
                inner.ssl,
                plaintext.as_mut_ptr(),
                plaintext.len(),
            );
            if ret == esp_idf_sys::MBEDTLS_ERR_SSL_WANT_READ {
                // Not enough data for a complete TLS record yet
                return Ok(Vec::new());
            }
            if ret < 0 {
                bail!("mbedtls_ssl_read failed: -0x{:04X}", -ret);
            }
            plaintext.truncate(ret as usize);
            Ok(plaintext)
        }
    }
}
