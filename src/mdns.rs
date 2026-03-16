//! mDNS service advertisement for Android Auto discovery.
//!
//! Since ESP32-S3 does not support Bluetooth Classic (no BT SPP),
//! we cannot use the standard Android Auto wireless pairing flow
//! (UUID `4de17a00-52cb-11e6-bdf4-0800200c9a66` over RFCOMM).
//!
//! Instead, we advertise an `_androidauto._tcp` mDNS service so that
//! companion apps or modified AA clients on the phone can discover
//! the head unit on the local network.
//!
//! Service details:
//! - Type: `_androidauto._tcp`
//! - Port: 5277 (Android Auto TCP port)
//! - TXT records: device name, version, MAC address

use anyhow::{Context, Result};
use esp_idf_svc::mdns::EspMdns;

/// Advertise the Android Auto head unit via mDNS.
///
/// This registers a `_androidauto._tcp` service on the given port
/// with TXT records describing the head unit.
///
/// The returned `EspMdns` must be kept alive for the duration of
/// the advertisement — dropping it stops mDNS.
pub fn start_mdns_service(
    hostname: &str,
    instance_name: &str,
    port: u16,
    mac: &str,
) -> Result<EspMdns> {
    let mut mdns = EspMdns::take().context("initializing mDNS")?;

    mdns.set_hostname(hostname)
        .context("setting mDNS hostname")?;

    mdns.set_instance_name(instance_name)
        .context("setting mDNS instance name")?;

    // Advertise _androidauto._tcp on the AA listen port
    let txt_records: &[(&str, &str)] = &[
        ("name", instance_name),
        ("ver", "1.0"),
        ("mac", mac),
        ("proto", "aa-tcp"),
    ];

    mdns.add_service(
        Some(instance_name),
        "_androidauto",
        "_tcp",
        port,
        txt_records,
    )
    .context("adding _androidauto._tcp mDNS service")?;

    log::info!(
        "mDNS: advertising _androidauto._tcp on port {} (hostname={})",
        port,
        hostname
    );

    Ok(mdns)
}
