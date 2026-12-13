//! Repeater-aware 5GHz Wi-Fi channel alignment for single-radio boards (e.g. ZTE F50 / Marlin3).
//!
//! When a single-radio OpenWrt router runs AP (`wlan0`) + STA repeater (`sta0`) simultaneously on
//! different 5GHz channels, Multi-Channel Concurrency (MCC) triggers frequent 802.11 Block-ACK
//! reorder timeouts (`reorder_ba_timeout`) and severe CarPlay video stutter.
//!
//! Policy:
//! - When `sta0` is connected to an upstream 5GHz AP on channel `C`: align `wireless.radio0.channel`
//!   to `C` so AP + STA share a single channel with zero MCC switching overhead.
//! - When repeater is disabled or `sta0` is disconnected (after a 15s hysteresis window): restore
//!   `wireless.radio0.channel` to `auto` so the channel is never locked unnecessarily.

use std::process::Command;
use tracing::{debug, info, warn};

/// Desired OpenWrt `wireless.radio0.channel` reconciliation action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelAction {
    /// Already aligned or unlocked; do nothing.
    NoOp,
    /// Align AP radio to match upstream 5GHz STA channel `ch` (eliminates MCC hopping).
    AlignTo(u8),
    /// Restore `channel='auto'` so AP is not locked when repeater is inactive.
    UnlockAuto,
}

/// Converts a 5GHz Wi-Fi center frequency in MHz (e.g. `5180`) to its IEEE 802.11 channel (`36`).
/// Returns `None` for 2.4GHz or out-of-range frequencies.
pub fn freq_mhz_to_5g_channel(freq_mhz: u32) -> Option<u8> {
    if !(5180..=5885).contains(&freq_mhz) || (freq_mhz - 5000) % 5 != 0 {
        return None;
    }
    let ch = (freq_mhz - 5000) / 5;
    u8::try_from(ch).ok()
}

/// Parses `iw dev <sta> link` output and returns the upstream 5GHz channel if connected on 5GHz.
pub fn parse_sta_5g_channel(iw_link_out: &str) -> Option<u8> {
    if !iw_link_out.contains("Connected to ") {
        return None;
    }
    for line in iw_link_out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("freq:") {
            let num_str = rest.trim().split_whitespace().next()?;
            let freq_f: f32 = num_str.parse().ok()?;
            return freq_mhz_to_5g_channel(freq_f.round() as u32);
        }
    }
    None
}

/// Parses `iw dev <ap> info` output and returns the current live channel number (e.g. `36`, `149`).
pub fn parse_ap_channel(iw_info_out: &str) -> Option<u8> {
    for line in iw_info_out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("channel ") {
            let ch_str = rest.split_whitespace().next()?;
            return ch_str.parse::<u8>().ok();
        }
    }
    None
}

/// Pure decision function for AP channel alignment vs `auto` unlock.
pub fn decide_channel_action(
    sta_5g_channel: Option<u8>,
    repeater_enabled: bool,
    uci_channel: &str,
    ap_live_channel: Option<u8>,
    disconnected_secs: u64,
) -> ChannelAction {
    let uci_trim = uci_channel.trim();
    if let Some(ch) = sta_5g_channel {
        let ch_str = ch.to_string();
        if ap_live_channel != Some(ch) || uci_trim != ch_str {
            return ChannelAction::AlignTo(ch);
        }
        return ChannelAction::NoOp;
    }

    // Repeater not connected on 5GHz: unlock back to `auto` immediately if disabled,
    // or after 15s hysteresis if temporarily disconnected (avoids reload loops).
    if (!repeater_enabled || disconnected_secs >= 15) && uci_trim != "auto" {
        return ChannelAction::UnlockAuto;
    }
    ChannelAction::NoOp
}

fn run_stdout(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Reads the live 5GHz channel currently used by `wlan0` (falls back to `None` on non-OpenWrt hosts).
pub fn read_live_ap_channel(ap_iface: &str) -> Option<u8> {
    let out = run_stdout("iw", &["dev", ap_iface, "info"])?;
    parse_ap_channel(&out)
}

/// Reads the live upstream 5GHz channel of the repeater STA interface (`sta0`), if connected on 5GHz.
pub fn read_live_sta_5g_channel(sta_iface: &str) -> Option<u8> {
    let out = run_stdout("iw", &["dev", sta_iface, "link"])?;
    parse_sta_5g_channel(&out)
}

/// Reads whether OpenWrt's `wifi_repeater.main.enabled` is `"1"`.
pub fn is_repeater_enabled() -> bool {
    run_stdout("uci", &["-q", "get", "wifi_repeater.main.enabled"])
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// Reads the configured `wireless.radio0.channel` UCI value (e.g. `"auto"`, `"36"`, `"149"`).
pub fn read_uci_radio0_channel() -> Option<String> {
    run_stdout("uci", &["-q", "get", "wireless.radio0.channel"]).map(|s| s.trim().to_string())
}

/// Applies a channel policy change to OpenWrt `wireless.radio0.channel`.
/// When `reload_wifi` is `false` (e.g. unlocking to `auto` while CarPlay is actively streaming),
/// the UCI config is updated immediately without interrupting the active stream.
pub fn apply_radio0_channel(target: &str, reload_wifi: bool) -> bool {
    let set_arg = format!("wireless.radio0.channel={target}");
    let ok_set = Command::new("uci")
        .args(["set", &set_arg])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok_set {
        warn!(target, "failed to run uci set wireless.radio0.channel");
        return false;
    }
    let ok_commit = Command::new("uci")
        .args(["commit", "wireless"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok_commit {
        warn!(target, "failed to commit wireless UCI config");
        return false;
    }
    if reload_wifi {
        info!(channel = target, "reloading OpenWrt radio0 Wi-Fi to apply channel alignment");
        let _ = Command::new("wifi").arg("reload").status();
    } else {
        debug!(channel = target, "updated wireless.radio0.channel without interrupting active stream");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sta_5g_and_ignores_2g_or_disconnected() {
        let sample_5g = "Connected to 04:d4:c4:47:4d:b4 (on sta0)\n\tSSID: ASUS_B0_5G\n\tfreq: 5180.0\n\tsignal: -65 dBm\n";
        assert_eq!(parse_sta_5g_channel(sample_5g), Some(36));

        let sample_149 = "Connected to aa:bb:cc:dd:ee:ff (on sta0)\n\tfreq: 5745\n";
        assert_eq!(parse_sta_5g_channel(sample_149), Some(149));

        let sample_2g = "Connected to aa:bb:cc:dd:ee:ff (on sta0)\n\tfreq: 2437.0\n";
        assert_eq!(parse_sta_5g_channel(sample_2g), None);

        assert_eq!(parse_sta_5g_channel("Not connected.\n"), None);
    }

    #[test]
    fn parses_ap_live_channel() {
        let sample = "Interface wlan0\n\tchannel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n";
        assert_eq!(parse_ap_channel(sample), Some(36));
    }

    #[test]
    fn decides_align_vs_unlock_with_hysteresis() {
        // Repeater active on ch 36 while AP is on 149 -> align to 36
        assert_eq!(
            decide_channel_action(Some(36), true, "149", Some(149), 0),
            ChannelAction::AlignTo(36)
        );
        // Already aligned on ch 36 -> NoOp
        assert_eq!(
            decide_channel_action(Some(36), true, "36", Some(36), 0),
            ChannelAction::NoOp
        );
        // Repeater temporarily disconnected (<15s) while enabled -> hold (NoOp)
        assert_eq!(
            decide_channel_action(None, true, "36", Some(36), 8),
            ChannelAction::NoOp
        );
        // Repeater disconnected >= 15s -> unlock back to auto
        assert_eq!(
            decide_channel_action(None, true, "36", Some(36), 15),
            ChannelAction::UnlockAuto
        );
        // Repeater disabled -> unlock immediately
        assert_eq!(
            decide_channel_action(None, false, "36", Some(36), 0),
            ChannelAction::UnlockAuto
        );
        // Already auto when repeater off -> NoOp
        assert_eq!(
            decide_channel_action(None, false, "auto", Some(149), 60),
            ChannelAction::NoOp
        );
    }
}
