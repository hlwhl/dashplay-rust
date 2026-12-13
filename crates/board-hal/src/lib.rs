pub mod f50_bluetooth;
pub mod f50_wifi;

use async_trait::async_trait;
use core_traits::{BluetoothBackendConfig, BoardHal, ThermalAction, ThermalStatus};
use std::path::Path;

pub const F50_BLUEZ_ROOT: &str = "/opt/dashplay-rust-bluez";
pub const F50_DBUS_SOCKET: &str = "/var/run/dashplay-rust/bluetooth/system_bus_socket";

/// Hardware Abstraction Layer for the ZTE F50 (MU300, Unisoc T760, OpenWrt 25.12 on vendor 5.4 kernel).
pub struct ZteF50Board {
    thermal_warn_c: f32,
    thermal_throttle_c: f32,
}

impl ZteF50Board {
    pub fn new(thermal_warn_c: f32, thermal_throttle_c: f32) -> Self {
        Self {
            thermal_warn_c,
            thermal_throttle_c,
        }
    }

    pub fn evaluate_temp(&self, temp_c: f32) -> ThermalAction {
        if temp_c >= self.thermal_throttle_c {
            ThermalAction::CriticalWarn
        } else if temp_c >= self.thermal_warn_c {
            ThermalAction::ThrottleFps { target_fps: 30 }
        } else {
            ThermalAction::Normal
        }
    }

    /// Scans `/sys/class/thermal/thermal_zone*` for Unisoc T760 CPU zones (`apcpu*` / `mid*` / `lit*`),
    /// returning the hottest CPU core temperature (avoiding `chg-thmzone` on zone0).
    async fn read_cpu_temp_c() -> Option<f32> {
        let thermal_root = Path::new("/sys/class/thermal");
        let mut entries = tokio::fs::read_dir(thermal_root).await.ok()?;
        let mut max_cpu: Option<f32> = None;
        let mut fallback_max: Option<f32> = None;

        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with("thermal_zone") {
                continue;
            }
            let zpath = entry.path();
            let ztype = tokio::fs::read_to_string(zpath.join("type"))
                .await
                .unwrap_or_default();
            let ztype = ztype.trim();
            let raw_temp = match tokio::fs::read_to_string(zpath.join("temp")).await {
                Ok(s) => s,
                Err(_) => continue,
            };
            let Ok(v) = raw_temp.trim().parse::<f32>() else {
                continue;
            };
            let c = if v > 1000.0 { v / 1000.0 } else { v };
            if !(0.0..=125.0).contains(&c) {
                continue;
            }
            fallback_max = Some(fallback_max.map_or(c, |m| m.max(c)));
            if ztype.contains("apcpu") || ztype.contains("mid") || ztype.contains("lit") {
                max_cpu = Some(max_cpu.map_or(c, |m| m.max(c)));
            }
        }
        max_cpu.or(fallback_max)
    }
}

#[async_trait]
impl BoardHal for ZteF50Board {
    fn board_id(&self) -> &'static str {
        "zte_f50"
    }

    fn supports_usb_host(&self) -> bool {
        false
    }

    fn bluetooth_config(&self) -> BluetoothBackendConfig {
        BluetoothBackendConfig {
            dbus_address: Some(format!("unix:path={F50_DBUS_SOCKET}")),
            bluez_dir: Some(F50_BLUEZ_ROOT.into()),
            uart_device: Some("/dev/ttyBT0".into()),
        }
    }

    async fn read_thermal(&self) -> ThermalStatus {
        let temp_c = Self::read_cpu_temp_c().await;
        let action = temp_c
            .map(|t| self.evaluate_temp(t))
            .unwrap_or(ThermalAction::Normal);
        ThermalStatus { temp_c, action }
    }
}

/// Development bench board for macOS / Linux PC testing.
pub struct DevHostBoard;

#[async_trait]
impl BoardHal for DevHostBoard {
    fn board_id(&self) -> &'static str {
        "dev_host"
    }

    fn supports_usb_host(&self) -> bool {
        true
    }

    fn bluetooth_config(&self) -> BluetoothBackendConfig {
        BluetoothBackendConfig {
            dbus_address: None,
            bluez_dir: None,
            uart_device: None,
        }
    }

    async fn read_thermal(&self) -> ThermalStatus {
        ThermalStatus {
            temp_c: Some(42.0),
            action: ThermalAction::Normal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f50_thermal_thresholds_behave_properly() {
        let board = ZteF50Board::new(75.0, 82.0);
        assert_eq!(board.evaluate_temp(60.0), ThermalAction::Normal);
        assert_eq!(
            board.evaluate_temp(76.5),
            ThermalAction::ThrottleFps { target_fps: 30 }
        );
        assert_eq!(board.evaluate_temp(85.0), ThermalAction::CriticalWarn);
        assert!(!board.supports_usb_host());
    }
}
