use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Physical or CSS viewport reported by the head-unit browser.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewportSize {
    pub css_width: u32,
    pub css_height: u32,
    pub device_pixel_ratio: f32,
    pub screen_width: u32,
    pub screen_height: u32,
}

impl ViewportSize {
    /// Physical stream pixel dimensions aligned to even numbers (required by H.264/H.265).
    pub fn stream_dimensions(&self) -> (u32, u32) {
        let w = ((self.css_width as f32) * self.device_pixel_ratio).round() as u32;
        let h = ((self.css_height as f32) * self.device_pixel_ratio).round() as u32;
        ((w & !1).max(640), (h & !1).max(360))
    }

    /// Heuristic check for Tesla borderless / theater fullscreen state.
    pub fn is_borderless_fullscreen(&self) -> bool {
        if self.screen_width == 0 {
            return false;
        }
        let ratio = (self.css_width as f32 * self.device_pixel_ratio)
            / (self.screen_width as f32 * self.device_pixel_ratio);
        ratio >= 0.94
    }
}

/// How audio is routed between iPhone and the vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// Do not advertise any CarPlay audio streams; all audio stays on native car Bluetooth.
    /// Mandatory on Tesla to prevent Drive-mode audio banners and renegotiation loops.
    NativeCarBluetoothOnly,
    /// Future extension: stream navigation/media audio via WSS to browser WebAudio.
    WebAudioBrowser,
}

/// Strategy used to enter browser fullscreen on head units that restrict `requestFullscreen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FullscreenStrategy {
    Disabled,
    /// Standard HTML5 Fullscreen API (for generic head units).
    NativeApi,
    /// Redirect through an allowlisted streaming site (e.g., Tesla CN v.qq.com -> 1905.com).
    RedirectChain {
        preset_name: String,
        /// Template containing `{url}` placeholder for the percent-encoded target page URL.
        redirect_template: String,
        /// Whether to hold the active CarPlay session while the browser reloads through the chain.
        hold_session_secs: u64,
        /// User-facing hint explaining Tesla Drive vs Park behavior.
        caveat_note: String,
    },
}

/// Network constraints enforced by the target vehicle head unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicy {
    pub lan_cidr: String,
    pub wifi_country: String,
    pub preferred_5g_channel: u8,
    pub requires_internet_probe_reply: bool,
    pub probe_domains: Vec<String>,
}

/// Extensible capability & behavior profile for a target vehicle head unit.
pub trait VehicleProfile: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn audio_mode(&self) -> AudioMode;
    fn network_policy(&self) -> NetworkPolicy;
    fn fullscreen_strategy(&self) -> FullscreenStrategy;

    /// Build a concrete fullscreen redirect URL for a given current page URL, if applicable.
    fn build_fullscreen_url(&self, current_url: &str) -> Option<String> {
        match self.fullscreen_strategy() {
            FullscreenStrategy::RedirectChain {
                redirect_template, ..
            } => {
                if redirect_template.is_empty() {
                    return None;
                }
                Some(redirect_template.replace("{url}", current_url))
            }
            _ => None,
        }
    }

    /// Whether the frontend must suppress canvas focus to avoid popping up the car's virtual keyboard.
    fn suppress_virtual_keyboard(&self) -> bool {
        true
    }
}

/// Thermal telemetry and throttling recommendation from the hardware board.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ThermalStatus {
    pub temp_c: Option<f32>,
    pub action: ThermalAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalAction {
    Normal,
    /// Mildly hot: drop target FPS (e.g. 60 -> 30) to reduce SoC load.
    ThrottleFps { target_fps: u8 },
    /// Critically hot: warn driver and pause non-essential work.
    CriticalWarn,
}

/// Bluetooth backend integration parameters for a specific board/kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothBackendConfig {
    /// Custom D-Bus socket path (required on ZTE F50's vendor 5.4 kernel private BlueZ).
    pub dbus_address: Option<String>,
    /// Optional path to isolated BlueZ runtime directory.
    pub bluez_dir: Option<String>,
    /// Optional UART device for btattach (e.g. `/dev/ttyBT0` on ZTE F50).
    pub uart_device: Option<String>,
}

/// Hardware Abstraction Layer (HAL) for ZTE F50, generic OpenWrt routers, N1/OneCloud, or dev PCs.
#[async_trait]
pub trait BoardHal: Send + Sync {
    fn board_id(&self) -> &'static str;
    fn supports_usb_host(&self) -> bool;
    fn bluetooth_config(&self) -> BluetoothBackendConfig;
    async fn read_thermal(&self) -> ThermalStatus;
}

/// Errors returned by MFi accessory authentication providers.
#[derive(Debug, Error)]
pub enum MfiError {
    #[error("MFi identity files are missing in {0}")]
    MissingFiles(String),
    #[error("invalid MFi key or certificate format: {0}")]
    InvalidFormat(String),
    #[error("signing operation failed: {0}")]
    SigningFailed(String),
}

/// Accessory authentication provider (offline P-256/RSA files now, hardware I2C MFi chip in future).
pub trait MfiProvider: Send + Sync {
    fn is_ready(&self) -> bool;
    /// MFi protocol major version: 3 for P-256 ECDSA (32-byte digest), 2 for RSA (20-byte SHA-1 digest).
    fn protocol_major(&self) -> u8;
    fn certificate_der(&self) -> Result<&[u8], MfiError>;
    /// Sign a pre-hashed digest (32 bytes for MFi v3 P-256 returning 64-byte raw r||s,
    /// or 20/32 bytes for MFi v2 RSA). Do NOT re-hash the digest.
    fn sign_prehash(&self, digest: &[u8]) -> Result<Vec<u8>, MfiError>;
}

/// Audio output abstraction (no-op for Tesla Bluetooth passthrough; WebAudio sink for generic cars).
#[async_trait]
pub trait AudioSink: Send + Sync {
    fn mode(&self) -> AudioMode;
    async fn push_audio_frame(&self, _payload: Bytes) -> Result<(), String> {
        Ok(())
    }
}

/// Transport abstraction for wireless (BT+Wi-Fi) vs future wired (USB iAP2) CarPlay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    WirelessBtWifi,
    WiredUsb,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TransportEvent {
    PhoneNearby { name: String, address: String },
    WifiCredentialsSent { ssid: String, channel: u8 },
    Disconnected { reason: String },
}

#[async_trait]
pub trait Transport: Send + Sync {
    fn kind(&self) -> TransportKind;
    async fn start(&self) -> Result<(), String>;
    async fn invite_device(&self, address: &str) -> Result<(), String>;
}

/// Unified status snapshot exposed at `/status.json` for frontend HUD & diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemStatus {
    pub version: String,
    pub vehicle_profile: String,
    pub board_id: String,
    pub audio_mode: AudioMode,
    pub mfi_ready: bool,
    pub session_state: String,
    pub active_clients: usize,
    pub thermal: ThermalStatus,
    pub fullscreen: FullscreenStrategy,
}
