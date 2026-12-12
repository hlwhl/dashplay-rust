use core_traits::{AudioMode, FullscreenStrategy, NetworkPolicy, VehicleProfile};
use serde::{Deserialize, Serialize};

/// Preset redirect chains for Tesla Theater fullscreen mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeslaFullscreenPreset {
    /// Mainland China default: Tencent Video -> 1905 -> target page.
    CnQq1905,
    /// Overseas default: YouTube redirect -> target page.
    GlobalYoutube,
    /// User-defined redirect URL template containing `{url}`.
    Custom(String),
    /// Disable redirect-based fullscreen.
    Disabled,
}

impl Default for TeslaFullscreenPreset {
    fn default() -> Self {
        Self::CnQq1905
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeslaConfig {
    pub lan_cidr: String,
    pub wifi_country: String,
    pub wifi_channel_5g: u8,
    pub fullscreen_preset: TeslaFullscreenPreset,
    pub session_hold_secs: u64,
}

impl Default for TeslaConfig {
    fn default() -> Self {
        Self {
            lan_cidr: "100.96.0.1/24".to_string(),
            wifi_country: "CN".to_string(),
            wifi_channel_5g: 149,
            fullscreen_preset: TeslaFullscreenPreset::CnQq1905,
            session_hold_secs: 10,
        }
    }
}

/// First-class profile tailored for Tesla Chromium head-unit browsers (MCU3 Ryzen / MCU2 Atom).
pub struct TeslaProfile {
    cfg: TeslaConfig,
}

impl TeslaProfile {
    pub fn new(cfg: TeslaConfig) -> Self {
        Self { cfg }
    }
}

impl VehicleProfile for TeslaProfile {
    fn id(&self) -> &'static str {
        "tesla"
    }

    fn display_name(&self) -> &'static str {
        "Tesla Browser (MCU3/MCU2)"
    }

    fn audio_mode(&self) -> AudioMode {
        AudioMode::NativeCarBluetoothOnly
    }

    fn network_policy(&self) -> NetworkPolicy {
        NetworkPolicy {
            lan_cidr: self.cfg.lan_cidr.clone(),
            wifi_country: self.cfg.wifi_country.clone(),
            preferred_5g_channel: self.cfg.wifi_channel_5g,
            requires_internet_probe_reply: true,
            probe_domains: vec![
                "connectivitycheck.tesla.com".to_string(),
                "connectivitycheck.tesla.cn".to_string(),
                "clients3.google.com".to_string(),
            ],
        }
    }

    fn fullscreen_strategy(&self) -> FullscreenStrategy {
        let caveat = "驻车 P 挡可进入影院无地址栏全屏；挂入 D 挡行驶时受特斯拉系统限制可能自动退回普通宽屏窗口。跳转期间 CarPlay 会话将保持连接以实现秒恢复。".to_string();

        match &self.cfg.fullscreen_preset {
            TeslaFullscreenPreset::Disabled => FullscreenStrategy::Disabled,
            TeslaFullscreenPreset::CnQq1905 => FullscreenStrategy::RedirectChain {
                preset_name: "cn_qq_1905".to_string(),
                redirect_template: "https://v.qq.com/search_redirect.html?url=https://www.1905.com/api/redirec.html?redirect_url={url}?www.1905.com".to_string(),
                hold_session_secs: self.cfg.session_hold_secs,
                caveat_note: caveat,
            },
            TeslaFullscreenPreset::GlobalYoutube => FullscreenStrategy::RedirectChain {
                preset_name: "global_youtube".to_string(),
                redirect_template: "https://www.youtube.com/redirect?q={url}".to_string(),
                hold_session_secs: self.cfg.session_hold_secs,
                caveat_note: caveat,
            },
            TeslaFullscreenPreset::Custom(tpl) => FullscreenStrategy::RedirectChain {
                preset_name: "custom".to_string(),
                redirect_template: tpl.clone(),
                hold_session_secs: self.cfg.session_hold_secs,
                caveat_note: caveat,
            },
        }
    }

    fn suppress_virtual_keyboard(&self) -> bool {
        true
    }
}

/// Extensibility scaffold for non-Tesla vehicles with Chromium/WebView browsers.
pub struct GenericBrowserProfile;

impl VehicleProfile for GenericBrowserProfile {
    fn id(&self) -> &'static str {
        "generic"
    }

    fn display_name(&self) -> &'static str {
        "Generic Head-Unit Browser"
    }

    fn audio_mode(&self) -> AudioMode {
        AudioMode::WebAudioBrowser
    }

    fn network_policy(&self) -> NetworkPolicy {
        NetworkPolicy {
            lan_cidr: "192.168.1.1/24".to_string(),
            wifi_country: "CN".to_string(),
            preferred_5g_channel: 149,
            requires_internet_probe_reply: false,
            probe_domains: Vec::new(),
        }
    }

    fn fullscreen_strategy(&self) -> FullscreenStrategy {
        FullscreenStrategy::NativeApi
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tesla_profile_builds_cn_fullscreen_redirect() {
        let profile = TeslaProfile::new(TeslaConfig::default());
        let url = profile
            .build_fullscreen_url("https://car.example.com/")
            .expect("should produce redirect URL");
        assert!(url.starts_with("https://v.qq.com/search_redirect.html?url="));
        assert!(url.contains("https://car.example.com/"));
        assert_eq!(profile.audio_mode(), AudioMode::NativeCarBluetoothOnly);
    }

    #[test]
    fn tesla_profile_supports_custom_redirect_template() {
        let cfg = TeslaConfig {
            fullscreen_preset: TeslaFullscreenPreset::Custom(
                "https://custom.jump/?next={url}".to_string(),
            ),
            ..Default::default()
        };
        let profile = TeslaProfile::new(cfg);
        assert_eq!(
            profile.build_fullscreen_url("https://my.car/").as_deref(),
            Some("https://custom.jump/?next=https://my.car/")
        );
    }
}
