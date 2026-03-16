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

    // Check PSRAM availability
    let free_psram = unsafe {
        esp_idf_sys::heap_caps_get_free_size(esp_idf_sys::MALLOC_CAP_SPIRAM)
    };
    log::info!("PSRAM available: {} KB", free_psram / 1024);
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

    // Channel for decoded video frames → display thread
    // Bounded to 1: decoder blocks until display takes the frame.
    // Frames are 300KB each (PSRAM-backed), so we can't queue many.
    let (video_tx, video_rx) = mpsc::sync_channel::<session::VideoFrame>(1);

    // Spawn navigation UI thread
    let _ui_thread = thread::Builder::new()
        .name("nav-ui".into())
        .stack_size(8192)
        .spawn(move || {
            nav_ui_loop(nav_rx);
        })
        .context("spawning UI thread")?;

    // Spawn video display thread — owns the LCD
    let _video_thread = thread::Builder::new()
        .name("video-display".into())
        .stack_size(8192)
        .spawn(move || {
            video_display_loop(video_rx, lcd);
        })
        .context("spawning video display thread")?;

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
            &video_tx,
            &touch_rx,
        ) {
            log::error!("Connection cycle failed: {:?}", e);
            log::info!("Restarting in 5 seconds...");
            thread::sleep(Duration::from_secs(5));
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

    log::info!("WiFi AP started successfully");
    Ok(wifi)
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
    video_tx: &mpsc::SyncSender<session::VideoFrame>,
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
                log::info!("Starting Android Auto protocol session...");
                session::run_session(&mut tcp_stream, hu_config, nav_tx, video_tx, touch_rx)?;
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
                log::info!("Starting Android Auto protocol session...");
                session::run_session(&mut tcp_stream, hu_config, nav_tx, video_tx, touch_rx)?;
                log::info!("Session ended cleanly");
                return Ok(());
            }
        }

        // Brief pause before next scan
        thread::sleep(Duration::from_millis(500));
    }
}

/// Navigation UI loop — receives NavEvents and updates the display.
fn nav_ui_loop(nav_rx: mpsc::Receiver<navigation::NavEvent>) {
    log::info!("Navigation UI thread started");

    loop {
        match nav_rx.recv() {
            Ok(event) => {
                match &event {
                    navigation::NavEvent::StatusChanged(status) => {
                        log::info!("🧭 Nav status: {:?}", status);
                    }
                    navigation::NavEvent::TurnInstruction(turn) => {
                        log::info!(
                            "🔄 Turn: {} — {:?} {:?} (image: {} bytes)",
                            turn.street_name,
                            turn.direction,
                            turn.maneuver,
                            turn.turn_image.len()
                        );
                        // TODO: Render turn image + text on Slint UI
                    }
                    navigation::NavEvent::DistanceUpdate(dist) => {
                        log::info!(
                            "📏 Distance: {}m, {} {:?}, ETA: {}s",
                            dist.meters,
                            dist.distance_to_step_millis,
                            dist.unit,
                            dist.time_to_step_seconds
                        );
                        // TODO: Update distance display on Slint UI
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

/// Video display loop — receives decoded RGB565 frames and sends them to the LCD.
fn video_display_loop(video_rx: mpsc::Receiver<session::VideoFrame>, lcd: display::Display) {
    log::info!("Video display thread started");

    let mut frame_count: u64 = 0;

    loop {
        // Use timeout so this thread doesn't block forever when no frames arrive
        match video_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(mut frame) => {
                // Drain to latest frame — skip stale queued frames to reduce latency
                while let Ok(newer) = video_rx.try_recv() {
                    frame = newer;
                }

                frame_count += 1;

                // Log every frame for now (test pattern is infrequent)
                log::info!(
                    "🖥️ Display frame #{} ({} pixels)",
                    frame_count,
                    frame.pixels().len()
                );

                // Send RGB565 framebuffer to display
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        frame.pixels().as_ptr() as *const u8,
                        frame.pixels().len() * 2,
                    )
                };
                lcd.draw_rgb565(bytes);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                log::debug!("Video display: no frames for 10s (waiting...)");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                log::info!("Video frame channel closed, display thread exiting");
                break;
            }
        }
    }
}

/// Touch polling loop — reads FT6336U at ~30Hz and sends events.
fn touch_poll_loop(mut touch: touch::Touch<'static>, tx: mpsc::Sender<touch::TouchEvent>) {
    log::info!("Touch polling thread started");
    loop {
        if let Some(event) = touch.poll() {
            log::info!("👆 Touch: ({}, {}) pressed={}", event.x, event.y, event.pressed);
            let _ = tx.send(event);
        }
        std::thread::sleep(Duration::from_millis(33)); // ~30Hz
    }
}
