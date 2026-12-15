pub mod f50_bluetooth;

use core_traits::{BluetoothBackendConfig, BoardHal};

pub const F50_BLUEZ_ROOT: &str = "/opt/dashplay-rust-bluez";
pub const F50_DBUS_SOCKET: &str = "/var/run/dashplay-rust/bluetooth/system_bus_socket";

/// Hardware Abstraction Layer for the ZTE F50 (MU300, Unisoc T760, OpenWrt 25.12 on vendor 5.4 kernel).
pub struct ZteF50Board;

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
}

/// Development bench board for macOS / Linux PC testing.
pub struct DevHostBoard;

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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f50_board_metadata() {
        let board = ZteF50Board;
        assert_eq!(board.board_id(), "zte_f50");
        assert!(!board.supports_usb_host());
    }
}
