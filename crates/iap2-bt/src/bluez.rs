#[cfg(target_os = "linux")]
use crate::wireless::run_wireless_iap2_session;
use crate::wireless::WirelessCarPlayInfo;
use anyhow::Result;
use core_traits::MfiProvider;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const IAP2_UUID: &str = "00000000-deca-fade-deca-deafdecacafe";

/// Extracts `AA:BB:CC:DD:EE:FF` from a BlueZ device object path like `/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF`.
pub fn mac_from_bluez_path(path: &str) -> Option<String> {
    let last = path.rsplit('/').next()?;
    let hex_part = last.strip_prefix("dev_")?;
    let mac = hex_part.replace('_', ":").to_uppercase();
    if mac.len() == 17 && mac.matches(':').count() == 5 {
        Some(mac)
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BluetoothDeviceInfo {
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BluetoothAdapterStatus {
    pub available: bool,
    pub powered: bool,
    pub discovering: bool,
    pub address: Option<String>,
    pub devices: Vec<BluetoothDeviceInfo>,
    pub error: Option<String>,
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use futures_util::StreamExt;
    use std::collections::HashMap;
    use std::os::fd::{IntoRawFd, OwnedFd};
    use std::os::unix::net::UnixStream as StdUnixStream;
    use tokio::net::UnixStream;
    use tokio::sync::oneshot;
    use tracing::{info, warn};
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
    use zbus::{interface, Connection};

    type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

    pub async fn connect_bus(dbus_address: Option<&str>) -> Result<Connection> {
        let conn = if let Some(addr) = dbus_address {
            zbus::connection::Builder::address(addr)?.build().await?
        } else {
            Connection::system().await?
        };
        Ok(conn)
    }

    async fn get_managed_objects(conn: &Connection) -> Result<ManagedObjects> {
        let reply = conn
            .call_method(
                Some("org.bluez"),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .await?;
        Ok(reply.body().deserialize()?)
    }

    fn prop_str(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
        props
            .get(key)
            .and_then(|v| <&str>::try_from(v).ok().map(|s| s.to_string()))
    }

    fn prop_bool(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
        props
            .get(key)
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
    }

    pub async fn get_status(dbus_address: Option<&str>) -> BluetoothAdapterStatus {
        let Ok(conn) = connect_bus(dbus_address).await else {
            return BluetoothAdapterStatus {
                available: false,
                powered: false,
                discovering: false,
                address: None,
                devices: Vec::new(),
                error: Some("D-Bus / BlueZ unavailable".into()),
            };
        };

        let Ok(objects) = get_managed_objects(&conn).await else {
            return BluetoothAdapterStatus {
                available: false,
                powered: false,
                discovering: false,
                address: None,
                devices: Vec::new(),
                error: Some("org.bluez GetManagedObjects failed".into()),
            };
        };

        let mut adapter_path: Option<String> = None;
        let mut powered = false;
        let mut discovering = false;
        let mut address: Option<String> = None;

        for (path, ifaces) in &objects {
            if let Some(aprops) = ifaces.get("org.bluez.Adapter1") {
                adapter_path = Some(path.as_str().to_string());
                powered = prop_bool(aprops, "Powered");
                discovering = prop_bool(aprops, "Discovering");
                address = prop_str(aprops, "Address");
                break;
            }
        }

        let mut devices = Vec::new();
        for (_path, ifaces) in &objects {
            if let Some(dprops) = ifaces.get("org.bluez.Device1") {
                if let Some(addr) = prop_str(dprops, "Address") {
                    let paired = prop_bool(dprops, "Paired");
                    let raw_name = prop_str(dprops, "Name")
                        .or_else(|| prop_str(dprops, "Alias"))
                        .unwrap_or_default();
                    let dashed_addr = addr.replace(':', "-");
                    // Hide unnamed random BLE beacons unless already paired
                    if !paired && (raw_name.is_empty() || raw_name.eq_ignore_ascii_case(&dashed_addr)) {
                        continue;
                    }
                    let name = if raw_name.is_empty() { addr.clone() } else { raw_name };
                    devices.push(BluetoothDeviceInfo {
                        address: addr.to_uppercase(),
                        name,
                        paired,
                        connected: prop_bool(dprops, "Connected"),
                        trusted: prop_bool(dprops, "Trusted"),
                    });
                }
            }
        }
        devices.sort_by(|a, b| b.paired.cmp(&a.paired).then_with(|| a.name.cmp(&b.name)));

        BluetoothAdapterStatus {
            available: adapter_path.is_some(),
            powered,
            discovering,
            address,
            devices,
            error: if adapter_path.is_none() {
                Some("no hci adapter registered in BlueZ".into())
            } else {
                None
            },
        }
    }

    pub async fn power_on_adapter(dbus_address: Option<&str>) -> Result<String> {
        let conn = connect_bus(dbus_address).await?;
        let objects = get_managed_objects(&conn).await?;
        let adapter_path = objects
            .iter()
            .find(|(_, ifaces)| ifaces.contains_key("org.bluez.Adapter1"))
            .map(|(p, _)| p.as_str().to_string())
            .ok_or_else(|| anyhow::anyhow!("no BlueZ adapter found"))?;

        for (prop, val) in [
            ("Powered", Value::from(true)),
            ("Pairable", Value::from(true)),
            ("Discoverable", Value::from(true)),
        ] {
            let _ = conn
                .call_method(
                    Some("org.bluez"),
                    adapter_path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Set",
                    &("org.bluez.Adapter1", prop, val),
                )
                .await;
        }
        let status = get_status(dbus_address).await;
        Ok(status
            .address
            .unwrap_or_else(|| "02:50:74:FC:77:01".to_string()))
    }

    pub async fn set_discovery(dbus_address: Option<&str>, enable: bool) -> Result<()> {
        let conn = connect_bus(dbus_address).await?;
        let objects = get_managed_objects(&conn).await?;
        let adapter_path = objects
            .iter()
            .find(|(_, ifaces)| ifaces.contains_key("org.bluez.Adapter1"))
            .map(|(p, _)| p.as_str().to_string())
            .ok_or_else(|| anyhow::anyhow!("no BlueZ adapter found"))?;

        let method = if enable {
            // Refresh Discoverable/Pairable so iPhone can also initiate pairing directly to DashPlay-Rust
            for (prop, val) in [
                ("Discoverable", Value::from(true)),
                ("Pairable", Value::from(true)),
            ] {
                let _ = conn
                    .call_method(
                        Some("org.bluez"),
                        adapter_path.as_str(),
                        Some("org.freedesktop.DBus.Properties"),
                        "Set",
                        &("org.bluez.Adapter1", prop, val),
                    )
                    .await;
            }
            // Scan Classic Bluetooth (BR/EDR) specifically so iPhones in Settings -> Bluetooth
            // appear quickly with their real names instead of nameless random BLE beacons.
            let mut filter: HashMap<&str, Value<'_>> = HashMap::new();
            filter.insert("Transport", Value::from("bredr"));
            let _ = conn
                .call_method(
                    Some("org.bluez"),
                    adapter_path.as_str(),
                    Some("org.bluez.Adapter1"),
                    "SetDiscoveryFilter",
                    &(filter,),
                )
                .await;
            "StartDiscovery"
        } else {
            "StopDiscovery"
        };
        let _ = conn
            .call_method(
                Some("org.bluez"),
                adapter_path.as_str(),
                Some("org.bluez.Adapter1"),
                method,
                &(),
            )
            .await;
        Ok(())
    }

    pub async fn pair_and_trust(dbus_address: Option<&str>, mac: &str) -> Result<()> {
        let conn = connect_bus(dbus_address).await?;
        let target = find_device_path(&conn, mac).await?;
        let _ = conn
            .call_method(
                Some("org.bluez"),
                target.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &("org.bluez.Device1", "Trusted", Value::from(true)),
            )
            .await;
        conn.call_method(
            Some("org.bluez"),
            target.as_str(),
            Some("org.bluez.Device1"),
            "Pair",
            &(),
        )
        .await?;
        Ok(())
    }

    async fn find_device_path(conn: &Connection, mac: &str) -> Result<String> {
        let objects = get_managed_objects(conn).await?;
        let want = mac.to_uppercase();
        objects
            .iter()
            .find_map(|(path, ifaces)| {
                let dprops = ifaces.get("org.bluez.Device1")?;
                let addr = prop_str(dprops, "Address")?;
                if addr.to_uppercase() == want {
                    Some(path.as_str().to_string())
                } else {
                    None
                }
            })
            .ok_or_else(|| anyhow::anyhow!("Bluetooth device {want} not found in BlueZ"))
    }

    struct AutoConfirmAgent {
        conn: Connection,
    }

    #[interface(name = "org.bluez.Agent1")]
    impl AutoConfirmAgent {
        fn release(&self) {}

        async fn request_confirmation(
            &self,
            device: OwnedObjectPath,
            passkey: u32,
        ) -> zbus::fdo::Result<()> {
            info!(device = %device, passkey = format!("{passkey:06}"), "BlueZ Agent1 auto-confirming SSP passkey");
            let _ = self
                .conn
                .call_method(
                    Some("org.bluez"),
                    device.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Set",
                    &("org.bluez.Device1", "Trusted", Value::from(true)),
                )
                .await;
            Ok(())
        }

        async fn request_authorization(&self, device: OwnedObjectPath) -> zbus::fdo::Result<()> {
            info!(device = %device, "BlueZ Agent1 auto-authorizing device");
            Ok(())
        }

        async fn authorize_service(
            &self,
            device: OwnedObjectPath,
            uuid: &str,
        ) -> zbus::fdo::Result<()> {
            info!(device = %device, %uuid, "BlueZ Agent1 authorizing service");
            Ok(())
        }

        fn cancel(&self) {}
    }

    /// Registers a long-lived `org.bluez.Agent1` (DisplayYesNo auto-confirm) so both phone-initiated
    /// and box-initiated SSP pairing succeed seamlessly.
    pub fn spawn_pairing_agent(dbus_address: Option<String>) {
        tokio::spawn(async move {
            loop {
                match connect_bus(dbus_address.as_deref()).await {
                    Ok(conn) => {
                        let agent_path = match ObjectPath::try_from("/com/dashplay/rust/Agent") {
                            Ok(p) => p,
                            Err(_) => return,
                        };
                        let agent = AutoConfirmAgent { conn: conn.clone() };
                        if conn.object_server().at(agent_path.clone(), agent).await.is_ok() {
                            let reg = conn
                                .call_method(
                                    Some("org.bluez"),
                                    "/org/bluez",
                                    Some("org.bluez.AgentManager1"),
                                    "RegisterAgent",
                                    &(agent_path.clone(), "DisplayYesNo"),
                                )
                                .await;
                            let def = conn
                                .call_method(
                                    Some("org.bluez"),
                                    "/org/bluez",
                                    Some("org.bluez.AgentManager1"),
                                    "RequestDefaultAgent",
                                    &(agent_path,),
                                )
                                .await;
                            if reg.is_ok() && def.is_ok() {
                                info!("BlueZ DisplayYesNo pairing Agent1 registered as default");
                                // Hold connection open until process exits or bus drops
                                std::future::pending::<()>().await;
                            } else {
                                warn!(?reg, ?def, "BlueZ RegisterAgent failed; retrying in 5s");
                            }
                        }
                    }
                    Err(err) => {
                        warn!(%err, "BlueZ Agent1 D-Bus connect failed; retrying in 5s");
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });
    }

    struct Iap2ProfileHandler {
        fd_tx: std::sync::Mutex<Option<oneshot::Sender<OwnedFd>>>,
    }

    #[interface(name = "org.bluez.Profile1")]
    impl Iap2ProfileHandler {
        fn new_connection(
            &self,
            _device: OwnedObjectPath,
            fd: zbus::zvariant::OwnedFd,
            _props: HashMap<String, OwnedValue>,
        ) {
            if let Some(tx) = self.fd_tx.lock().unwrap().take() {
                let _ = tx.send(fd.into());
            }
        }

        fn request_disconnection(&self, _device: OwnedObjectPath) {}
        fn release(&self) {}
    }

    /// Invites a paired iPhone over BlueZ RFCOMM iAP2 and delivers Wi-Fi + CarPlayStartSession.
    pub async fn invite_iphone(
        dbus_address: Option<&str>,
        mac: &str,
        info: WirelessCarPlayInfo,
        mfi: Arc<dyn MfiProvider>,
    ) -> Result<()> {
        let conn = connect_bus(dbus_address).await?;
        let target = find_device_path(&conn, mac).await?;
        let profile_path = ObjectPath::try_from("/com/dashplay/rust/Iap2Profile")?;

        let (fd_tx, fd_rx) = oneshot::channel::<OwnedFd>();
        conn.object_server()
            .at(
                profile_path.clone(),
                Iap2ProfileHandler {
                    fd_tx: std::sync::Mutex::new(Some(fd_tx)),
                },
            )
            .await?;

        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("Name", Value::from("DashPlay Rust iAP2"));
        opts.insert("Role", Value::from("client"));
        opts.insert("RequireAuthentication", Value::from(true));
        opts.insert("AutoConnect", Value::from(false));

        conn.call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.ProfileManager1"),
            "RegisterProfile",
            &(profile_path.clone(), IAP2_UUID, opts),
        )
        .await?;

        info!(%mac, "inviting paired iPhone via BlueZ ConnectProfile (iAP2)");
        let connect_res = conn
            .call_method(
                Some("org.bluez"),
                target.as_str(),
                Some("org.bluez.Device1"),
                "ConnectProfile",
                &(IAP2_UUID,),
            )
            .await;

        let rfcomm_res = match connect_res {
            Ok(_) => match tokio::time::timeout(std::time::Duration::from_secs(15), fd_rx).await {
                Ok(Ok(owned_fd)) => {
                    let raw = owned_fd.into_raw_fd();
                    // Set nonblocking for Tokio UnixStream wrapper (RFCOMM socket supports stream read/write)
                    unsafe {
                        let flags = libc::fcntl(raw, libc::F_GETFL);
                        libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                    let std_stream = unsafe {
                        <StdUnixStream as std::os::fd::FromRawFd>::from_raw_fd(raw)
                    };
                    let tokio_stream = UnixStream::from_std(std_stream)?;
                    run_wireless_iap2_session(tokio_stream, info, mfi).await
                }
                _ => Err(anyhow::anyhow!("timed out waiting for BlueZ RFCOMM fd")),
            },
            Err(e) => {
                warn!(%mac, %e, "ConnectProfile failed");
                Err(e.into())
            }
        };

        let _ = conn
            .call_method(
                Some("org.bluez"),
                target.as_str(),
                Some("org.bluez.Device1"),
                "DisconnectProfile",
                &(IAP2_UUID,),
            )
            .await;
        let _ = conn
            .call_method(
                Some("org.bluez"),
                "/org/bluez",
                Some("org.bluez.ProfileManager1"),
                "UnregisterProfile",
                &(profile_path,),
            )
            .await;

        rfcomm_res
    }

    /// Subscribes to BlueZ D-Bus `PropertiesChanged` signals on `org.bluez.Device1` and emits
    /// the device MAC whenever a paired phone transitions to `Connected = true`. Zero polling!
    pub fn spawn_connect_watcher(
        dbus_address: Option<String>,
        on_connected: tokio::sync::mpsc::Sender<String>,
    ) {
        tokio::spawn(async move {
            loop {
                let conn = match connect_bus(dbus_address.as_deref()).await {
                    Ok(c) => c,
                    Err(err) => {
                        warn!(%err, "BlueZ connect watcher waiting for D-Bus");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                };
                let rule = match zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface("org.freedesktop.DBus.Properties")
                    .and_then(|b| b.member("PropertiesChanged"))
                    .and_then(|b| b.arg(0, "org.bluez.Device1"))
                    .map(|b| b.build())
                {
                    Ok(r) => r,
                    Err(err) => {
                        warn!(%err, "failed to build BlueZ PropertiesChanged match rule");
                        return;
                    }
                };
                match zbus::MessageStream::for_match_rule(rule, &conn, Some(32)).await {
                    Ok(mut stream) => {
                        info!("BlueZ D-Bus Device1 connect watcher active (event-driven)");
                        while let Some(item) = stream.next().await {
                            let Ok(msg) = item else { continue };
                            let hdr = msg.header();
                            let Some(path) = hdr.path() else { continue };
                            let Ok((iface, changed, _invalidated)) = msg
                                .body()
                                .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                            else {
                                continue;
                            };
                            if iface == "org.bluez.Device1" && prop_bool(&changed, "Connected") {
                                if let Some(mac) = mac_from_bluez_path(path.as_str()) {
                                    info!(%mac, "BlueZ D-Bus event: device Connected=true");
                                    let _ = on_connected.try_send(mac);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(%err, "BlueZ PropertiesChanged stream failed; retrying");
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
mod stub_impl {
    use super::*;

    pub async fn get_status(_dbus_address: Option<&str>) -> BluetoothAdapterStatus {
        BluetoothAdapterStatus {
            available: false,
            powered: false,
            discovering: false,
            address: Some("02:50:74:FC:77:01".into()),
            devices: Vec::new(),
            error: Some("BlueZ D-Bus is only active on Linux / ZTE F50".into()),
        }
    }

    pub async fn power_on_adapter(_dbus_address: Option<&str>) -> Result<String> {
        Ok("02:50:74:FC:77:01".into())
    }

    pub fn spawn_pairing_agent(_dbus_address: Option<String>) {}

    pub fn spawn_connect_watcher(
        _dbus_address: Option<String>,
        _on_connected: tokio::sync::mpsc::Sender<String>,
    ) {
    }

    pub async fn set_discovery(_dbus_address: Option<&str>, _enable: bool) -> Result<()> {
        Ok(())
    }

    pub async fn pair_and_trust(_dbus_address: Option<&str>, _mac: &str) -> Result<()> {
        anyhow::bail!("BlueZ pairing only supported on Linux / ZTE F50")
    }

    pub async fn invite_iphone(
        _dbus_address: Option<&str>,
        _mac: &str,
        _info: WirelessCarPlayInfo,
        _mfi: Arc<dyn MfiProvider>,
    ) -> Result<()> {
        anyhow::bail!("BlueZ iAP2 invitation only supported on Linux / ZTE F50")
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::*;
#[cfg(not(target_os = "linux"))]
pub use stub_impl::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mac_from_bluez_device_path() {
        assert_eq!(
            mac_from_bluez_path("/org/bluez/hci0/dev_64_31_35_06_AC_88").as_deref(),
            Some("64:31:35:06:AC:88")
        );
        assert_eq!(mac_from_bluez_path("/org/bluez/hci0"), None);
    }
}
