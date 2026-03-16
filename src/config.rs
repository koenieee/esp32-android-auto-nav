//! Head unit configuration.

/// Configuration for the Android Auto head unit identity.
#[derive(Debug, Clone)]
pub struct HeadUnitConfig {
    pub name: String,
    pub car_model: String,
    pub car_year: String,
    pub car_serial: String,
    pub left_hand: bool,
    pub manufacturer: String,
    pub model: String,
    pub sw_build: String,
    pub sw_version: String,
}

impl Default for HeadUnitConfig {
    fn default() -> Self {
        Self {
            name: "ESP32 Android Auto".into(),
            car_model: "WT32-SC01 Plus".into(),
            car_year: "2024".into(),
            car_serial: "ESP32S3-001".into(),
            left_hand: true,
            manufacturer: "ESP32 DIY".into(),
            model: "NavHUD-1".into(),
            sw_build: "1".into(),
            sw_version: "0.1.0".into(),
        }
    }
}

/// WiFi AP configuration for the Android Auto TCP connection.
#[derive(Debug, Clone)]
pub struct WifiConfig {
    pub ssid: String,
    pub password: String,
    /// TCP port to listen on for the Android Auto data connection.
    pub listen_port: u16,
}

impl Default for WifiConfig {
    fn default() -> Self {
        Self {
            ssid: "ESP32-AA-HU".into(),
            password: "androidauto123".into(),
            listen_port: 5277,
        }
    }
}
