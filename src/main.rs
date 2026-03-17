//! ESP32 Android Auto Navigation Head Unit
//!
//! A navigation-focused Android Auto head unit for ESP32-S3 (WT32-SC01 Plus).
//!
//! Architecture:
//! 1. ESP32 starts WiFi AP (phone joins our network)
//! 2. Phone connects via TCP to our IP on port 5277
//! 3. TLS + protobuf protocol runs over TCP
//! 4. Navigation events are received and displayed on screen
//! 5. Video frames are decoded (esp_h264) and displayed
//!
//! Note: ESP32-S3 does NOT support Bluetooth Classic. The standard Android
//! Auto wireless pairing via BT SPP is not available. The phone must join
//! the ESP32's WiFi AP manually and connect directly.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use esp_idf_hal::peripherals::Peripherals;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::handle::RawHandle;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, BlockingWifi, Configuration, EspWifi,
};

mod bluetooth;
mod cert;
mod channels;
mod common;
mod config;
mod control;
#[cfg(not(feature = "nav-only"))]
mod decoder;
mod display;
mod frame;
mod mdns;
mod navigation;
mod session;
mod touch;

/// Protobuf-generated modules.
#[allow(missing_docs, clippy::missing_docs_in_private_items)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/protobuf/mod.rs"));
}

fn main() -> Result<()> {
    // Initialize ESP-IDF system
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    log::info!("=== ESP32 Android Auto Navigation Head Unit ===");
    #[cfg(feature = "nav-only")]
    log::info!("Mode: NAV-ONLY (turn-by-turn text, no video decode)");
    #[cfg(all(not(feature = "nav-only"), feature = "crop-video"))]
    log::info!("Mode: CROP VIDEO (center 480×320 from 800×480, no scaling)");
    #[cfg(all(not(feature = "nav-only"), not(feature = "crop-video")))]
    log::info!("Mode: FULL VIDEO (H.264 decode + downscale + display)");

    // Check PSRAM availability
    let free_psram = unsafe {
        esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM)
    };
    log::info!("PSRAM available: {} KB", free_psram / 1024);
    #[cfg(not(feature = "nav-only"))]
    if free_psram < 1024 * 1024 {
        log::error!("PSRAM too small or not detected! Need >= 1MB, got {} KB", free_psram / 1024);
    }

    // Take hardware peripherals (once, at startup)
    let peripherals = Peripherals::take().context("taking peripherals")?;

    // Initialize display (consumes reset + backlight pins)
    let lcd = display::Display::init(
        peripherals.pins.gpio4,
        peripherals.pins.gpio45,
    ).context("initializing display")?;
    lcd.fill_color(0x0000); // Black screen
    log::info!("Display ready — black screen");

    // Initialize touch controller (I2C0, SDA=GPIO6, SCL=GPIO5)
    let touch_driver = touch::Touch::new(
        peripherals.i2c0,
        peripherals.pins.gpio6,
        peripherals.pins.gpio5,
    ).context("initializing touch")?;
    let sys_loop = EspSystemEventLoop::take().context("taking event loop")?;
    let nvs = EspDefaultNvsPartition::take().context("taking NVS partition")?;

    let hu_config = config::HeadUnitConfig::default();
    let wifi_config = config::WifiConfig::default();

    // Start WiFi AP — persistent for entire runtime
    let wifi = init_wifi_ap(peripherals.modem, sys_loop, nvs, &wifi_config)?;

    // Read the actual AP IP from the network interface
    let local_ip = wifi
        .wifi()
        .ap_netif()
        .get_ip_info()
        .map(|info| info.ip.to_string())
        .unwrap_or_else(|_| "192.168.4.1".into());

    // Read MAC address from the WiFi driver
    let mac = get_ap_mac(&wifi);
    log::info!(
        "WiFi AP ready: SSID='{}', IP={}, MAC={}",
        wifi_config.ssid,
        local_ip,
        mac
    );

    // Note: ESP32-S3 does not support BT Classic — skip BT pairing
    log::warn!("ESP32-S3: No Bluetooth Classic — phone must join WiFi AP manually");

    // Advertise via mDNS so companion apps can discover us
    let _mdns = mdns::start_mdns_service(
        "esp32-aa-hu",
        "ESP32 Android Auto",
        wifi_config.listen_port,
        &mac,
    );
    match &_mdns {
        Ok(_) => log::info!("mDNS service registered"),
        Err(e) => log::warn!("mDNS failed (non-fatal): {:?}", e),
    }

    // Channel for navigation events → UI thread
    let (nav_tx, nav_rx) = mpsc::channel::<navigation::NavEvent>();

    // --- Video mode: decode+display thread owns LCD ---
    #[cfg(not(feature = "nav-only"))]
    let decode_tx = {
        // Channel for raw H.264 NAL data → decode+display thread.
        let (decode_tx, decode_rx) = mpsc::sync_channel::<Vec<u8>>(4);

        // Spawn navigation UI thread (log-only in video mode — LCD is owned by video)
        let _ui_thread = thread::Builder::new()
            .name("nav-ui".into())
            .stack_size(8192)
            .spawn(move || {
                nav_ui_loop(nav_rx);
            })
            .context("spawning UI thread")?;

        // Spawn decode+display thread — owns both H.264 decoder and LCD.
        let _decode_display_thread = thread::Builder::new()
            .name("decode-display".into())
            .stack_size(16384)
            .spawn(move || {
                decode_display_loop(decode_rx, lcd);
            })
            .context("spawning decode+display thread")?;

        decode_tx
    };

    // --- Nav-only mode: nav UI thread owns LCD, no video ---
    #[cfg(feature = "nav-only")]
    let decode_tx = {
        // Spawn nav UI thread — owns the LCD and renders turn-by-turn text
        let _ui_thread = thread::Builder::new()
            .name("nav-ui".into())
            .stack_size(16384)
            .spawn(move || {
                nav_ui_render_loop(nav_rx, lcd);
            })
            .context("spawning nav UI thread")?;

        // Dummy decode channel — session will skip video data
        let (decode_tx, _decode_rx) = mpsc::sync_channel::<Vec<u8>>(0);
        decode_tx
    };

    // Spawn touch polling thread — sends touch events to AA session
    let (touch_tx, touch_rx) = mpsc::channel::<touch::TouchEvent>();
    let _touch_thread = thread::Builder::new()
        .name("touch-poll".into())
        .stack_size(4096)
        .spawn(move || {
            touch_poll_loop(touch_driver, touch_tx);
        })
        .context("spawning touch thread")?;

    // Main loop: dual-mode connection
    // 1. Listen for incoming TCP connections (phone connects to us)
    // 2. Also try connecting to DHCP clients on port 5277 (phone's "head unit server" mode)
    loop {
        if let Err(e) = run_connection_cycle(
            &hu_config,
            &wifi_config,
            &local_ip,
            &mac,
            &nav_tx,
            &decode_tx,
            &touch_rx,
        ) {
            // Connection reset / broken pipe are normal when phone disconnects
            let msg = format!("{:?}", e);
            if msg.contains("os error 104") || msg.contains("os error 32") || msg.contains("Broken pipe") {
                log::info!("Phone disconnected (connection reset). Reconnecting...");
                thread::sleep(Duration::from_secs(2));
            } else {
                log::error!("Connection cycle failed: {}", msg);
                log::info!("Restarting in 5 seconds...");
                thread::sleep(Duration::from_secs(5));
            }
        }
    }
}

/// Initialize WiFi in Access Point mode.
///
/// The ESP32 hosts the WiFi network. The phone joins it and connects
/// via TCP to port 5277.
fn init_wifi_ap(
    modem: esp_idf_hal::modem::Modem<'static>,
    sys_loop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    config: &config::WifiConfig,
) -> Result<BlockingWifi<EspWifi<'static>>> {
    log::info!("Starting WiFi AP: SSID='{}'", config.ssid);

    let esp_wifi = EspWifi::new(modem, sys_loop.clone(), Some(nvs))
        .context("creating EspWifi")?;
    let mut wifi = BlockingWifi::wrap(esp_wifi, sys_loop)
        .context("wrapping BlockingWifi")?;

    let ap_config = AccessPointConfiguration {
        ssid: config
            .ssid
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("SSID too long"))?,
        password: config
            .password
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("Password too long"))?,
        auth_method: AuthMethod::WPA2Personal,
        max_connections: 1,
        ..Default::default()
    };

    wifi.set_configuration(&Configuration::AccessPoint(ap_config))
        .context("setting WiFi AP config")?;
    wifi.start().context("starting WiFi AP")?;

    // Tell the DHCP server NOT to advertise a gateway or DNS.
    // This makes the phone keep using 4G/mobile data for internet
    // while using this WiFi link only for Android Auto.
    disable_dhcp_gateway_dns(wifi.wifi().ap_netif());

    log::info!("WiFi AP started successfully");
    Ok(wifi)
}

/// Remove gateway and DNS from the AP's DHCP server so the phone keeps
/// using mobile data (4G/5G) for internet while connected to our AP.
fn disable_dhcp_gateway_dns(netif: &esp_idf_svc::netif::EspNetif) {
    unsafe {
        let handle = netif.handle();

        // Stop DHCP server to modify options
        let ret = esp_idf_sys::esp_netif_dhcps_stop(handle);
        log::info!("DHCP server stop: {}", ret);

        // Disable Router option (DHCP Option 3) — tells the DHCP server
        // to NOT include a gateway in offers.  Android sees no default route
        // on this WiFi and keeps using mobile data for internet.
        let router_off: u8 = 0; // 0 = don't offer router
        let ret = esp_idf_sys::esp_netif_dhcps_option(
            handle,
            esp_idf_sys::esp_netif_dhcp_option_mode_t_ESP_NETIF_OP_SET,
            esp_idf_sys::esp_netif_dhcp_option_id_t_ESP_NETIF_ROUTER_SOLICITATION_ADDRESS,
            &router_off as *const u8 as *mut core::ffi::c_void,
            core::mem::size_of::<u8>() as u32,
        );
        log::info!("DHCP disable router option: {}", ret);

        // Disable DNS option (DHCP Option 6) — no DNS server advertised.
        let dns_off: u8 = 0;
        let ret = esp_idf_sys::esp_netif_dhcps_option(
            handle,
            esp_idf_sys::esp_netif_dhcp_option_mode_t_ESP_NETIF_OP_SET,
            esp_idf_sys::esp_netif_dhcp_option_id_t_ESP_NETIF_DOMAIN_NAME_SERVER,
            &dns_off as *const u8 as *mut core::ffi::c_void,
            core::mem::size_of::<u8>() as u32,
        );
        log::info!("DHCP disable DNS option: {}", ret);

        // Restart DHCP server with new settings
        let ret = esp_idf_sys::esp_netif_dhcps_start(handle);
        log::info!("DHCP server restart: {}", ret);
    }
    log::info!("DHCP server: gateway and DNS disabled (phone keeps 4G for internet)");
}

/// Read the AP interface MAC address as a formatted string.
fn get_ap_mac(wifi: &BlockingWifi<EspWifi<'static>>) -> String {
    // Try to read MAC from the AP network interface
    if let Ok(info) = wifi.wifi().ap_netif().get_ip_info() {
        log::info!("AP IP info: {:?}", info);
    }
    // Get MAC via raw ESP-IDF call
    let mut mac = [0u8; 6];
    let ret = unsafe {
        esp_idf_sys::esp_wifi_get_mac(
            esp_idf_sys::wifi_interface_t_WIFI_IF_AP,
            mac.as_mut_ptr(),
        )
    };
    if ret == esp_idf_sys::ESP_OK as i32 {
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        )
    } else {
        log::warn!("Failed to read AP MAC address (err={})", ret);
        "00:00:00:00:00:00".into()
    }
}

/// One full connection cycle:
/// - Listen for incoming TCP on port 5277 (phone connects to us)
/// - Simultaneously try connecting to DHCP clients on port 5277
///   (phone's "Start head unit server" developer mode)
fn run_connection_cycle(
    hu_config: &config::HeadUnitConfig,
    wifi_config: &config::WifiConfig,
    local_ip: &str,
    mac: &str,
    nav_tx: &mpsc::Sender<navigation::NavEvent>,
    decode_tx: &mpsc::SyncSender<Vec<u8>>,
    touch_rx: &mpsc::Receiver<touch::TouchEvent>,
) -> Result<()> {
    log::info!(
        "Waiting for Android Auto connection (listen on :{} + scanning clients)...",
        wifi_config.listen_port
    );

    // Set up non-blocking listener
    let listener = std::net::TcpListener::bind(format!("0.0.0.0:{}", wifi_config.listen_port))
        .context("binding TCP listener")?;
    listener.set_nonblocking(true)?;

    // Scan DHCP range for phones with "head unit server" running
    // WT32-SC01 Plus DHCP range is typically .2-.15
    let client_ips: Vec<String> = (2..=15)
        .map(|i| {
            let base = local_ip.rsplit_once('.').map(|(b, _)| b).unwrap_or("192.168.71");
            format!("{}:{}", format!("{}.{}", base, i), wifi_config.listen_port)
        })
        .collect();

    loop {
        // Check for incoming connections (non-blocking)
        match listener.accept() {
            Ok((mut tcp_stream, peer_addr)) => {
                log::info!("Phone connected to us from {}", peer_addr);
                tcp_stream.set_nodelay(true)?;
                tcp_stream.set_nonblocking(false)?;
                // TCP keepalive: detect dead connections within ~30s
                // (phone might silently disappear e.g. screen off / WiFi roam)
                let _ = set_tcp_keepalive(&tcp_stream);
                log::info!("Starting Android Auto protocol session...");
                session::run_session(&mut tcp_stream, hu_config, nav_tx, decode_tx, touch_rx)?;
                log::info!("Session ended cleanly");
                return Ok(());
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // No incoming connection yet — try outbound
            }
            Err(e) => return Err(e).context("accepting TCP connection"),
        }

        // Try connecting to each potential client IP
        for addr in &client_ips {
            if let Ok(mut tcp_stream) = std::net::TcpStream::connect_timeout(
                &addr.parse().unwrap(),
                Duration::from_millis(100),
            ) {
                log::info!("Connected to phone's head unit server at {}", addr);
                tcp_stream.set_nodelay(true)?;
                let _ = set_tcp_keepalive(&tcp_stream);
                log::info!("Starting Android Auto protocol session...");
                session::run_session(&mut tcp_stream, hu_config, nav_tx, decode_tx, touch_rx)?;
                log::info!("Session ended cleanly");
                return Ok(());
            }
        }

        // Brief pause before next scan
        thread::sleep(Duration::from_millis(500));
    }
}

/// Enable TCP keepalive to detect dead connections.
/// ESP-IDF lwIP supports SOL_SOCKET + SO_KEEPALIVE and TCP keepalive options.
fn set_tcp_keepalive(stream: &std::net::TcpStream) -> Result<()> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    unsafe {
        let enable: i32 = 1;
        // Enable keepalive
        esp_idf_sys::lwip_setsockopt(
            fd, esp_idf_sys::SOL_SOCKET as i32, esp_idf_sys::SO_KEEPALIVE as i32,
            &enable as *const i32 as *const std::ffi::c_void, 4,
        );
        // Start probes after 10 seconds of idle
        let idle: i32 = 10;
        esp_idf_sys::lwip_setsockopt(
            fd, esp_idf_sys::IPPROTO_TCP as i32, esp_idf_sys::TCP_KEEPIDLE as i32,
            &idle as *const i32 as *const std::ffi::c_void, 4,
        );
        // Probe every 5 seconds
        let interval: i32 = 5;
        esp_idf_sys::lwip_setsockopt(
            fd, esp_idf_sys::IPPROTO_TCP as i32, esp_idf_sys::TCP_KEEPINTVL as i32,
            &interval as *const i32 as *const std::ffi::c_void, 4,
        );
        // Give up after 3 failed probes (dead after ~25s)
        let count: i32 = 3;
        esp_idf_sys::lwip_setsockopt(
            fd, esp_idf_sys::IPPROTO_TCP as i32, esp_idf_sys::TCP_KEEPCNT as i32,
            &count as *const i32 as *const std::ffi::c_void, 4,
        );
    }
    log::info!("TCP keepalive enabled (idle=10s, interval=5s, count=3)");
    Ok(())
}

/// Navigation UI loop — receives NavEvents and logs them (video mode).
/// In video mode, the LCD is owned by the decode+display thread.
#[cfg(not(feature = "nav-only"))]
fn nav_ui_loop(nav_rx: mpsc::Receiver<navigation::NavEvent>) {
    log::info!("Navigation UI thread started (log-only, LCD owned by video)");

    loop {
        match nav_rx.recv() {
            Ok(event) => {
                match &event {
                    navigation::NavEvent::StatusChanged(status) => {
                        log::info!("Nav status: {:?}", status);
                    }
                    navigation::NavEvent::TurnInstruction(turn) => {
                        log::info!(
                            "Turn: {} — {:?} {:?} (image: {} bytes)",
                            turn.street_name,
                            turn.direction,
                            turn.maneuver,
                            turn.turn_image.len()
                        );
                    }
                    navigation::NavEvent::DistanceUpdate(dist) => {
                        log::info!(
                            "Distance: {}m, {} {:?}, ETA: {}s",
                            dist.meters,
                            dist.distance_to_step_millis,
                            dist.unit,
                            dist.time_to_step_seconds
                        );
                    }
                }
            }
            Err(_) => {
                log::info!("Nav event channel closed, UI thread exiting");
                break;
            }
        }
    }
}

/// Navigation UI render loop — receives NavEvents and displays turn-by-turn
/// info directly on the LCD (nav-only mode, no video decode).
///
/// Uses strip-based rendering: builds each 480×40 strip in memory, then
/// flushes once via DMA. Avoids per-character DMA race conditions.
/// Decodes PNG turn arrow images and blits them alongside text.
#[cfg(feature = "nav-only")]
fn nav_ui_render_loop(nav_rx: mpsc::Receiver<navigation::NavEvent>, lcd: display::Display) {
    log::info!("Nav UI render thread started (nav-only, strip-based)");

    let mut state = NavDisplayState::default();

    // Show waiting screen
    render_nav_screen(&lcd, &state);

    loop {
        let event = nav_rx.recv_timeout(std::time::Duration::from_secs(5));

        match event {
            Ok(navigation::NavEvent::StatusChanged(status)) => {
                log::info!("Nav status: {:?}", status);
                match status {
                    navigation::NavStatus::Active => {
                        state.line_maneuver = "Navigating...".into();
                        state.line_street.clear();
                        state.needs_redraw = true;
                    }
                    navigation::NavStatus::Inactive => {
                        state = NavDisplayState::default();
                        state.line_maneuver = "Navigation".into();
                        state.line_street = "inactive".into();
                        state.needs_redraw = true;
                    }
                    navigation::NavStatus::Rerouting => {
                        state.line_maneuver = "Rerouting...".into();
                        state.line_street.clear();
                        state.line_distance.clear();
                        state.line_eta.clear();
                        state.needs_redraw = true;
                    }
                    _ => {}
                }
            }
            Ok(navigation::NavEvent::TurnInstruction(turn)) => {
                state.line_maneuver = format_maneuver(turn.maneuver, turn.direction);
                state.line_street = turn.street_name.clone();
                // Decode PNG turn image (256×256) → 64×64 RGB565
                if !turn.turn_image.is_empty() {
                    state.turn_icon = decode_png_to_rgb565(&turn.turn_image, 64, 64);
                    if state.turn_icon.is_some() {
                        log::info!("Turn icon decoded (64x64)");
                    }
                }
                state.needs_redraw = true;
                log::info!("Turn: {} {:?} {:?}", turn.street_name, turn.direction, turn.maneuver);
            }
            Ok(navigation::NavEvent::DistanceUpdate(dist)) => {
                state.line_distance = format_distance(dist.meters, dist.unit);
                state.line_eta = if dist.time_to_step_seconds > 0 {
                    format!("ETA: {}", format_eta(dist.time_to_step_seconds))
                } else {
                    String::new()
                };
                state.needs_redraw = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                log::info!("Nav channel closed, UI thread exiting");
                break;
            }
        }

        if state.needs_redraw {
            render_nav_screen(&lcd, &state);
            state.needs_redraw = false;
        }
    }
}

// ---------------------------------------------------------------------------
// Nav-only display state + rendering
// ---------------------------------------------------------------------------

#[cfg(feature = "nav-only")]
struct NavDisplayState {
    line_maneuver: String,
    line_street: String,
    line_distance: String,
    line_eta: String,
    /// 64×64 RGB565 decoded turn arrow (None if no image yet)
    turn_icon: Option<Vec<u16>>,
    needs_redraw: bool,
}

#[cfg(feature = "nav-only")]
impl Default for NavDisplayState {
    fn default() -> Self {
        Self {
            line_maneuver: "Waiting for".into(),
            line_street: "navigation...".into(),
            line_distance: String::new(),
            line_eta: String::new(),
            turn_icon: None,
            needs_redraw: true,
        }
    }
}

/// Strip-based full-screen compositing for the nav display.
///
/// Layout (480×320):
///   [64×64 icon at (16,8)]  maneuver text (y=16, scale 3)
///                            street name  (y=48, scale 3)
///   distance    (y=140, scale 5, centered)
///   ETA         (y=220, scale 3, centered)
///   distance_m  (y=280, scale 2, gray — raw meters for debug)
#[cfg(feature = "nav-only")]
fn render_nav_screen(lcd: &display::Display, state: &NavDisplayState) {
    use display::{DISPLAY_WIDTH, DISPLAY_HEIGHT, STRIP_LINES,
                  render_text_to_strip, render_text_centered_to_strip, render_image_to_strip};

    const W: u16 = DISPLAY_WIDTH;
    const STRIP: u16 = STRIP_LINES as u16;

    // Colors
    const WHITE: u16 = 0xFFFF;
    const CYAN: u16 = 0x07FF;
    const GREEN: u16 = 0x07E0;
    const GRAY: u16 = 0xC618;

    // Text X for lines next to the icon
    let text_x: u16 = if state.turn_icon.is_some() { 96 } else { 16 };

    let mut buf_idx: usize = 0;
    for strip_y in (0..DISPLAY_HEIGHT).step_by(STRIP as usize) {
        let h = STRIP.min(DISPLAY_HEIGHT - strip_y);
        let buf = lcd.dma_stage_mut(buf_idx);

        // Clear strip to black
        for p in &mut buf[..W as usize * h as usize] {
            *p = 0x0000;
        }

        // Turn icon (64×64 at position 16, 8)
        if let Some(ref icon) = state.turn_icon {
            render_image_to_strip(buf, W, strip_y, h, icon, 64, 64, 16, 8);
        }

        // Maneuver (e.g. "TURN RIGHT") — scale 3, white
        render_text_to_strip(buf, W, strip_y, h, &state.line_maneuver, text_x, 16, WHITE, 3);

        // Street name — scale 3, cyan
        render_text_to_strip(buf, W, strip_y, h, &state.line_street, text_x, 48, CYAN, 3);

        // Distance — scale 5, green, centered
        render_text_centered_to_strip(buf, W, strip_y, h, &state.line_distance, 140, GREEN, 5);

        // ETA — scale 3, gray, centered
        render_text_centered_to_strip(buf, W, strip_y, h, &state.line_eta, 220, GRAY, 3);

        lcd.flush_strip(strip_y, h, buf_idx);
        buf_idx ^= 1;
    }
}

// ---------------------------------------------------------------------------
// Nav-only helper functions
// ---------------------------------------------------------------------------

#[cfg(feature = "nav-only")]
fn format_distance(meters: u32, unit: navigation::DistanceUnit) -> String {
    match unit {
        navigation::DistanceUnit::Meters => format!("{}m", meters),
        navigation::DistanceUnit::Kilometers => format!("{:.1}km", meters as f32 / 1000.0),
        navigation::DistanceUnit::KilometersPartial => format!("{:.1}km", meters as f32 / 1000.0),
        navigation::DistanceUnit::Miles => format!("{:.1}mi", meters as f32 / 1609.0),
        navigation::DistanceUnit::MilesPartial => format!("{:.1}mi", meters as f32 / 1609.0),
        navigation::DistanceUnit::Feet => format!("{}ft", (meters as f32 * 3.281) as u32),
        navigation::DistanceUnit::Yards => format!("{}yd", (meters as f32 * 1.094) as u32),
        _ => format!("{}m", meters),
    }
}

#[cfg(feature = "nav-only")]
fn format_eta(seconds: u32) -> String {
    if seconds < 60 {
        "<1 min".into()
    } else if seconds < 3600 {
        format!("{} min", seconds / 60)
    } else {
        format!("{}h {}min", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[cfg(feature = "nav-only")]
fn format_maneuver(maneuver: navigation::ManeuverType, direction: navigation::ManeuverDirection) -> String {
    let dir = match direction {
        navigation::ManeuverDirection::Left => "LEFT",
        navigation::ManeuverDirection::Right => "RIGHT",
        _ => "",
    };
    let man = match maneuver {
        navigation::ManeuverType::Depart => "DEPART",
        navigation::ManeuverType::NameChange => "CONTINUE",
        navigation::ManeuverType::SlightTurn => "SLIGHT TURN",
        navigation::ManeuverType::Turn => "TURN",
        navigation::ManeuverType::SharpTurn => "SHARP TURN",
        navigation::ManeuverType::UTurn => "U-TURN",
        navigation::ManeuverType::OnRamp => "ON RAMP",
        navigation::ManeuverType::OffRamp => "EXIT",
        navigation::ManeuverType::Fork => "FORK",
        navigation::ManeuverType::Merge => "MERGE",
        navigation::ManeuverType::RoundaboutEnter => "ROUNDABOUT",
        navigation::ManeuverType::RoundaboutExit => "EXIT ROUNDABOUT",
        navigation::ManeuverType::RoundaboutEnterAndExit => "ROUNDABOUT",
        navigation::ManeuverType::Straight => "STRAIGHT",
        navigation::ManeuverType::FerryBoat => "FERRY",
        navigation::ManeuverType::FerryTrain => "FERRY",
        navigation::ManeuverType::Destination => "ARRIVE",
        _ => "",
    };
    if dir.is_empty() { man.to_string() } else { format!("{} {}", man, dir) }
}

// ---------------------------------------------------------------------------
// Minimal PNG decoder (RGB/RGBA 8-bit → downscaled RGB565)
//
// Handles the PNG subset that Android Auto sends for turn arrows:
// - 8-bit RGB or RGBA, non-interlaced
// - Applies PNG row filters (None, Sub, Up, Average, Paeth)
// - Downscales to target_w × target_h via nearest-neighbor
// - Uses miniz_oxide for zlib inflate (pure Rust, no C deps)
// ---------------------------------------------------------------------------

#[cfg(feature = "nav-only")]
fn decode_png_to_rgb565(png_data: &[u8], target_w: u32, target_h: u32) -> Option<Vec<u16>> {
    // Validate PNG signature
    if png_data.len() < 33 || &png_data[0..8] != b"\x89PNG\r\n\x1a\n" {
        log::warn!("PNG: invalid signature");
        return None;
    }

    // Parse IHDR (must be first chunk after signature)
    let ihdr_len = u32::from_be_bytes(png_data[8..12].try_into().ok()?) as usize;
    if &png_data[12..16] != b"IHDR" || ihdr_len != 13 {
        log::warn!("PNG: missing IHDR");
        return None;
    }
    let width = u32::from_be_bytes(png_data[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(png_data[20..24].try_into().ok()?);
    let bit_depth = png_data[24];
    let color_type = png_data[25];
    let _compression = png_data[26];
    let _filter = png_data[27];
    let interlace = png_data[28];

    if bit_depth != 8 || interlace != 0 {
        log::warn!("PNG: unsupported depth={} interlace={}", bit_depth, interlace);
        return None;
    }

    let channels: usize = match color_type {
        2 => 3,  // RGB
        6 => 4,  // RGBA
        _ => {
            log::warn!("PNG: unsupported color_type={}", color_type);
            return None;
        }
    };

    // Collect all IDAT chunk data
    let mut idat_data = Vec::new();
    let mut pos = 8; // after signature
    while pos + 12 <= png_data.len() {
        let chunk_len = u32::from_be_bytes(png_data[pos..pos + 4].try_into().ok()?) as usize;
        let chunk_type = &png_data[pos + 4..pos + 8];
        if pos + 8 + chunk_len + 4 > png_data.len() { break; }

        if chunk_type == b"IDAT" {
            idat_data.extend_from_slice(&png_data[pos + 8..pos + 8 + chunk_len]);
        } else if chunk_type == b"IEND" {
            break;
        }
        pos += 8 + chunk_len + 4; // header(8) + data + crc(4)
    }

    if idat_data.is_empty() {
        log::warn!("PNG: no IDAT data");
        return None;
    }

    // Inflate (zlib format)
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat_data).ok().or_else(|| {
        log::warn!("PNG: zlib inflate failed");
        None
    })?;

    let stride = width as usize * channels + 1; // filter byte + pixel data per row
    if raw.len() < stride * height as usize {
        log::warn!("PNG: inflated data too short ({} < {})", raw.len(), stride * height as usize);
        return None;
    }

    // Unfilter in-place (we need a mutable copy)
    let mut pixels = raw;
    png_unfilter(&mut pixels, width as usize, height as usize, channels);

    // Downscale + convert to RGB565
    let mut rgb565 = vec![0u16; (target_w * target_h) as usize];
    for dy in 0..target_h {
        let sy = (dy * height / target_h) as usize;
        let row_start = sy * stride + 1; // +1 to skip filter byte
        for dx in 0..target_w {
            let sx = (dx * width / target_w) as usize;
            let off = row_start + sx * channels;
            if off + 2 < pixels.len() {
                let r = pixels[off] as u16;
                let g = pixels[off + 1] as u16;
                let b = pixels[off + 2] as u16;
                rgb565[(dy * target_w + dx) as usize] = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
            }
        }
    }

    Some(rgb565)
}

/// Apply PNG row filters in-place.
/// Each row is: [filter_byte, pixel_data...] with `stride = width * channels + 1`.
#[cfg(feature = "nav-only")]
fn png_unfilter(data: &mut [u8], width: usize, height: usize, channels: usize) {
    let stride = width * channels + 1;
    let bpp = channels; // bytes per pixel (1 byte per channel at 8-bit)

    for y in 0..height {
        let row_start = y * stride;
        let filter = data[row_start];
        let data_start = row_start + 1;
        let data_end = data_start + width * channels;

        match filter {
            0 => {} // None
            1 => {
                // Sub: a[x] += a[x - bpp]
                for x in bpp..(data_end - data_start) {
                    data[data_start + x] = data[data_start + x].wrapping_add(data[data_start + x - bpp]);
                }
            }
            2 => {
                // Up: a[x] += b[x]
                if y > 0 {
                    let prev_start = (y - 1) * stride + 1;
                    for x in 0..(data_end - data_start) {
                        data[data_start + x] = data[data_start + x].wrapping_add(data[prev_start + x]);
                    }
                }
            }
            3 => {
                // Average: a[x] += floor((a[x-bpp] + b[x]) / 2)
                let prev_start = if y > 0 { (y - 1) * stride + 1 } else { 0 };
                for x in 0..(data_end - data_start) {
                    let left = if x >= bpp { data[data_start + x - bpp] as u16 } else { 0 };
                    let up = if y > 0 { data[prev_start + x] as u16 } else { 0 };
                    data[data_start + x] = data[data_start + x].wrapping_add(((left + up) / 2) as u8);
                }
            }
            4 => {
                // Paeth: a[x] += PaethPredictor(left, up, up_left)
                let prev_start = if y > 0 { (y - 1) * stride + 1 } else { 0 };
                for x in 0..(data_end - data_start) {
                    let a = if x >= bpp { data[data_start + x - bpp] as i32 } else { 0 };
                    let b = if y > 0 { data[prev_start + x] as i32 } else { 0 };
                    let c = if x >= bpp && y > 0 { data[prev_start + x - bpp] as i32 } else { 0 };
                    let p = a + b - c;
                    let pa = (p - a).abs();
                    let pb = (p - b).abs();
                    let pc = (p - c).abs();
                    let pred = if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c };
                    data[data_start + x] = data[data_start + x].wrapping_add(pred as u8);
                }
            }
            _ => {} // Unknown filter — leave as-is
        }
    }
}

/// Decode + display loop — owns both the H.264 decoder and the LCD.
///
/// Only compiled in video mode (not nav-only).
#[cfg(not(feature = "nav-only"))]
/// Work item sent to the converter helper thread.
/// Contains raw pointers to shared I420 input and DMA output buffers.
struct ConvertWork {
    i420_ptr: *const u8,
    i420_len: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst_y_start: u32,
    strip_h: u32,
    out_ptr: *mut u16,
    out_len: usize,
}

// SAFETY: Pointers are valid for the duration of the work item.
// The main thread waits for `done_rx` before touching the buffers again.
#[cfg(not(feature = "nav-only"))]
unsafe impl Send for ConvertWork {}

/// Converter worker thread — sits on core opposite to the decode thread.
/// Receives half-strip conversion jobs and signals completion.
#[cfg(not(feature = "nav-only"))]
fn converter_worker(
    rx: mpsc::Receiver<ConvertWork>,
    done_tx: mpsc::SyncSender<()>,
) {
    loop {
        let work = match rx.recv() {
            Ok(w) => w,
            Err(_) => return,
        };
        unsafe {
            let i420 = core::slice::from_raw_parts(work.i420_ptr, work.i420_len);
            let out = core::slice::from_raw_parts_mut(work.out_ptr, work.out_len);
            #[cfg(feature = "crop-video")]
            decoder::i420_to_rgb565_strip_crop(
                i420,
                work.src_w, work.src_h,
                work.dst_w, work.dst_h,
                work.dst_y_start, work.strip_h,
                out,
            );
            #[cfg(not(feature = "crop-video"))]
            decoder::i420_to_rgb565_strip(
                i420,
                work.src_w, work.src_h,
                work.dst_w, work.dst_h,
                work.dst_y_start, work.strip_h,
                out,
            );
        }
        let _ = done_tx.send(());
    }
}

#[cfg(not(feature = "nav-only"))]
fn decode_display_loop(decode_rx: mpsc::Receiver<Vec<u8>>, lcd: display::Display) {
    log::info!("Decode+display thread started (display every frame)");

    // Non-crop mode: spawn converter helper for dual-core strip splitting
    #[cfg(not(feature = "crop-video"))]
    let (work_tx, work_rx) = mpsc::sync_channel::<ConvertWork>(1);
    #[cfg(not(feature = "crop-video"))]
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    #[cfg(not(feature = "crop-video"))]
    let _converter = thread::Builder::new()
        .name("converter".into())
        .stack_size(4096)
        .spawn(move || converter_worker(work_rx, done_tx))
        .expect("converter thread");

    let mut dec: Option<decoder::H264Decoder> = None;
    let mut frame_count: u64 = 0;
    let mut display_count: u64 = 0;
    let mut skip_count: u64 = 0;
    let strip_h: u32 = display::STRIP_LINES as u32;

    loop {
        // Block for next NAL chunk
        let mut data = match decode_rx.recv() {
            Ok(d) => d,
            Err(_) => {
                log::info!("Decode channel closed, decode+display thread exiting");
                return;
            }
        };

        // Drain all queued chunks: discard older frames and keep only
        // the latest.  We do NOT decode discarded frames — each
        // esp_h264_dec_process call takes ~300ms for 800×480, so
        // decoding throwaway frames was the #1 bottleneck (0.9 fps!).
        // P-frames may glitch briefly until the next keyframe, but
        // that's far better than wasting 1+ second per iteration.
        loop {
            match decode_rx.try_recv() {
                Ok(next) => {
                    skip_count += 1;
                    data = next;
                }
                Err(_) => break,
            }
        }

        // Lazy init decoder on first data
        if dec.is_none() {
            match decoder::H264Decoder::new(decoder::DecoderConfig::default()) {
                Ok(d) => {
                    log::info!("H.264 decoder initialized on decode+display thread");
                    dec = Some(d);
                }
                Err(e) => {
                    log::error!("Failed to init H.264 decoder: {:?}", e);
                    continue;
                }
            }
        }
        let d = dec.as_mut().unwrap();

        // Decode the latest NAL → get raw I420 pointer
        let t0 = unsafe { esp_idf_sys::esp_timer_get_time() };
        match d.decode_raw(&data) {
            Ok(Some((i420_ptr, i420_len))) => {
                let t1 = unsafe { esp_idf_sys::esp_timer_get_time() };
                frame_count += 1;

                display_count += 1;
                if display_count % 30 == 1 {
                    let free_psram = unsafe {
                        esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM)
                    };
                    let free_dram = unsafe {
                        esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_INTERNAL)
                    };
                    log::info!(
                        "Display #{} (decoded {}, skipped {}, PSRAM {}KB, DRAM {}KB free)",
                        display_count, frame_count, skip_count, free_psram / 1024, free_dram / 1024,
                    );
                }

                // SAFETY: I420 data is component-owned, valid until next decode call.
                let i420 = unsafe { core::slice::from_raw_parts(i420_ptr, i420_len) };

                let src_w = d.source_width();
                let src_h = d.source_height();
                let (dst_w, dst_h) = d.output_dimensions();

                // Strip-by-strip rendering.
                // Crop mode: single-threaded 1:1 copy (trivially fast, ~2ms/strip).
                // Scale mode: dual-core split (worker + main process half each).
                // Double-buffered DMA pipeline overlaps transfer with computation.
                let mut buf_idx: usize = 0;
                for y in (0..dst_h).step_by(strip_h as usize) {
                    let h = strip_h.min(dst_h - y);
                    let dma_buf = lcd.dma_stage_mut(buf_idx);

                    #[cfg(feature = "crop-video")]
                    {
                        // Crop: simple 1:1 copy, no dual-core needed
                        decoder::i420_to_rgb565_strip_crop(
                            i420,
                            src_w, src_h,
                            dst_w, dst_h,
                            y, h,
                            &mut dma_buf[..(h * dst_w) as usize],
                        );
                    }

                    #[cfg(not(feature = "crop-video"))]
                    {
                        // Scale: split strip in half for dual-core
                        let half_h = h / 2;
                        let lower_h = h - half_h;

                        // Send top half to converter worker
                        let _ = work_tx.send(ConvertWork {
                            i420_ptr: i420.as_ptr(),
                            i420_len: i420.len(),
                            src_w, src_h,
                            dst_w, dst_h,
                            dst_y_start: y,
                            strip_h: half_h,
                            out_ptr: dma_buf.as_mut_ptr(),
                            out_len: (half_h * dst_w) as usize,
                        });

                        // Convert bottom half on this thread
                        let lower_offset = (half_h * dst_w) as usize;
                        decoder::i420_to_rgb565_strip(
                            i420,
                            src_w, src_h,
                            dst_w, dst_h,
                            y + half_h, lower_h,
                            &mut dma_buf[lower_offset..lower_offset + (lower_h * dst_w) as usize],
                        );

                        // Wait for worker to finish top half
                        let _ = done_rx.recv();
                    }

                    lcd.flush_strip(y as u16, h as u16, buf_idx);
                    buf_idx ^= 1;
                }

                let t2 = unsafe { esp_idf_sys::esp_timer_get_time() };
                if display_count % 30 == 1 {
                    let decode_ms = (t1 - t0) / 1000;
                    let render_ms = (t2 - t1) / 1000;
                    log::info!("⏱ decode={}ms render={}ms total={}ms", decode_ms, render_ms, decode_ms + render_ms);
                }

                // Yield to IDLE0 after each frame so the task watchdog
                // doesn't trigger (decode + convert can take 300ms+).
                unsafe { esp_idf_sys::vTaskDelay(1); }
            }
            Ok(None) => {} // SPS/PPS/SEI — no image data (normal at stream start)
            Err(e) => {
                log::warn!("H.264 decode error: {:?}", e);
            }
        }
    }
}

/// Touch polling loop — reads FT6336U at ~60Hz and sends events.
fn touch_poll_loop(mut touch: touch::Touch<'static>, tx: mpsc::Sender<touch::TouchEvent>) {
    log::info!("Touch polling thread started");
    loop {
        if let Some(event) = touch.poll() {
            log::debug!("👆 Touch: ({}, {}) pressed={}", event.x, event.y, event.pressed);
            let _ = tx.send(event);
        }
        std::thread::sleep(Duration::from_millis(16)); // ~60Hz
    }
}
