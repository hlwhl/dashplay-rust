//! Native Rust ZTE F50 (MU300 OpenWrt 5.4 kernel) private BlueZ supervisor.
//! Replaces Python `board_zte_f50.py` completely:
//! 1. `--setup-f50-bluez` populates `/opt/dashplay-rust-bluez` using OpenWrt `apk --root ... --no-scripts`
//!    (never polluting system kmods with 6.12 bluetooth modules).
//! 2. At runtime: loads `sprdbt_tty`, power-cycles Marlin3 Bluetooth rfkill, runs `/opt/mu300/bin/mu300-bt-init`,
//!    spawns isolated `dbus-daemon`, `btattach -B /dev/ttyBT0 -P h4`, and `bluetoothd`, then unblocks rfkill.

use crate::{F50_BLUEZ_ROOT, F50_DBUS_SOCKET};
use anyhow::{bail, Context, Result};
use rand::Rng;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::{Child, Command};
use tracing::{info, warn};

const RUN_DIR: &str = "/var/run/dashplay-rust";
const BUS_DIR: &str = "/var/run/dashplay-rust/bluetooth";
const TTY_BT: &str = "/dev/ttyBT0";
const MU300_BT_INIT: &str = "/opt/mu300/bin/mu300-bt-init";

/// Generates a stable locally-administered unicast BD_ADDR (Marlin3 chip has no factory address).
pub fn generate_local_bdaddr() -> String {
    let mut rng = rand::thread_rng();
    let b0 = (rng.gen::<u8>() | 0x02) & 0xfe;
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b0,
        rng.gen::<u8>(),
        rng.gen::<u8>(),
        rng.gen::<u8>(),
        rng.gen::<u8>(),
        rng.gen::<u8>()
    )
}

/// Populates `/opt/dashplay-rust-bluez` from F50's official OpenWrt feeds without running package scripts.
/// Set `DASHPLAY_OPENWRT_MIRROR` (e.g. `https://mirrors.ustc.edu.cn/openwrt`) to accelerate downloads in China.
pub async fn setup_private_bluez(runtime_dir: &Path) -> Result<()> {
    let arch = std::fs::read_to_string("/etc/apk/arch")
        .unwrap_or_else(|_| "aarch64_generic".into())
        .split_whitespace()
        .next()
        .unwrap_or("aarch64_generic")
        .to_string();

    let default_feeds = "/etc/apk/repositories.d/distfeeds.list";
    let custom_feeds = "/tmp/dashplay-rust-feeds.list";
    let feeds_path = if let Ok(mirror) = std::env::var("DASHPLAY_OPENWRT_MIRROR") {
        let mirror = mirror.trim().trim_end_matches('/');
        if !mirror.is_empty() {
            let orig = std::fs::read_to_string(default_feeds).unwrap_or_default();
            let replaced = orig.replace("https://downloads.openwrt.org", mirror);
            std::fs::write(custom_feeds, replaced)?;
            custom_feeds
        } else {
            default_feeds
        }
    } else {
        default_feeds
    };

    std::fs::create_dir_all(runtime_dir)?;
    let status = Command::new("apk")
        .args([
            "add",
            "--root",
            runtime_dir.to_str().unwrap_or(F50_BLUEZ_ROOT),
            "--initdb",
            "--no-scripts",
            "--keys-dir",
            "/etc/apk/keys",
            "--repositories-file",
            feeds_path,
            "--arch",
            &arch,
            "bluez-daemon",
            "bluez-utils",
            "dbus",
        ])
        .status()
        .await
        .context("failed to execute apk")?;

    let _ = std::fs::remove_file(custom_feeds);
    if !status.success() {
        bail!("apk setup for private BlueZ failed with status {status}");
    }
    info!(dir = %runtime_dir.display(), "F50 private BlueZ runtime installed");
    Ok(())
}

/// Running handle owning the three isolated F50 Bluetooth daemons; kills them cleanly on drop.
pub struct F50BluetoothHandle {
    children: Vec<Child>,
    pub bdaddr: String,
}

impl Drop for F50BluetoothHandle {
    fn drop(&mut self) {
        for child in self.children.iter_mut().rev() {
            let _ = child.start_kill();
        }
    }
}

fn find_bt_rfkills() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/class/rfkill") {
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(t) = std::fs::read_to_string(p.join("type")) {
                if t.trim() == "bluetooth" {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

async fn wait_for_path(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bail!("timed out waiting for {}", path.display())
}

async fn run_mu300_bt_init(bdaddr: &str) -> bool {
    let status = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(MU300_BT_INIT)
            .args([
                "-d",
                TTY_BT,
                "-p",
                "/lib/firmware/bt_configure_pskey.ini",
                "-r",
                "/lib/firmware/bt_configure_rf.ini",
                "-a",
                bdaddr,
            ])
            .status(),
    )
    .await;
    matches!(status, Ok(Ok(s)) if s.success())
}

/// Brings up Marlin3 Bluetooth + private D-Bus + BlueZ on ZTE F50 without Python.
pub async fn start_f50_bluetooth(state_dir: &Path, device_name: &str) -> Result<F50BluetoothHandle> {
    let runtime = Path::new(F50_BLUEZ_ROOT);
    for rel in ["usr/bin/dbus-daemon", "usr/bin/btattach", "usr/bin/bluetoothd"] {
        if !runtime.join(rel).is_file() {
            bail!(
                "missing {}: run `dashplay-rust --setup-f50-bluez` first",
                runtime.join(rel).display()
            );
        }
    }

    std::fs::create_dir_all(BUS_DIR)?;
    std::fs::create_dir_all(state_dir.join("bluetooth"))?;

    // Persist stable BD_ADDR
    let bdaddr_path = state_dir.join("bdaddr");
    let bdaddr = match std::fs::read_to_string(&bdaddr_path) {
        Ok(s) if s.trim().len() == 17 => s.trim().to_string(),
        _ => {
            let fresh = generate_local_bdaddr();
            let _ = std::fs::write(&bdaddr_path, format!("{fresh}\n"));
            fresh
        }
    };

    // Symlink /var/lib/bluetooth -> persistent state/bluetooth
    let bt_lib = Path::new("/var/lib/bluetooth");
    if let Some(parent) = bt_lib.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !bt_lib.exists() && !bt_lib.is_symlink() {
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(state_dir.join("bluetooth"), bt_lib);
    }

    // 1. Load sprdbt_tty kernel driver
    let modprobe = Command::new("modprobe")
        .arg("sprdbt_tty")
        .status()
        .await
        .context("modprobe sprdbt_tty failed")?;
    if !modprobe.success() {
        bail!("modprobe sprdbt_tty returned {modprobe}");
    }
    wait_for_path(Path::new(TTY_BT), Duration::from_secs(15)).await?;

    // 2. Power-cycle Bluetooth rfkill and upload Marlin3 PSKey/RF config
    let rfkills = find_bt_rfkills();
    if let Some(radio) = rfkills.first() {
        let state_file = radio.join("state");
        let _ = std::fs::write(&state_file, "0\n");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = std::fs::write(&state_file, "1\n");
        if !run_mu300_bt_init(&bdaddr).await {
            warn!("quick Marlin3 BT init failed; retrying with vendor 1s/2s waits");
            let _ = std::fs::write(&state_file, "0\n");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _ = std::fs::write(&state_file, "1\n");
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !run_mu300_bt_init(&bdaddr).await {
                bail!("mu300-bt-init failed after retry");
            }
        }
        info!(%bdaddr, "Marlin3 Bluetooth initialized");
    }

    // 3. Write private dbus.conf & bluez.conf
    let dbus_conf = format!("{BUS_DIR}/dbus.conf");
    std::fs::write(
        &dbus_conf,
        format!(
            "<busconfig><type>system</type><listen>unix:path={F50_DBUS_SOCKET}</listen><auth>EXTERNAL</auth>\
             <policy user=\"root\"><allow own=\"*\"/><allow send_destination=\"*\"/><allow receive_sender=\"*\"/></policy></busconfig>\n"
        ),
    )?;
    let bluez_conf = format!("{BUS_DIR}/bluez.conf");
    std::fs::write(
        &bluez_conf,
        format!(
            "[General]\nName={device_name}\nControllerMode=dual\nDiscoverableTimeout=180\nPairableTimeout=180\n[Policy]\nAutoEnable=true\n"
        ),
    )?;

    let libs = format!("{F50_BLUEZ_ROOT}/usr/lib:{F50_BLUEZ_ROOT}/lib");
    let bus_env = format!("unix:path={F50_DBUS_SOCKET}");
    let _ = std::fs::remove_file(F50_DBUS_SOCKET);

    let mut children = Vec::new();

    // 4. Spawn private dbus-daemon
    let dbus_child = Command::new(runtime.join("usr/bin/dbus-daemon"))
        .args(["--nofork", &format!("--config-file={dbus_conf}")])
        .env("LD_LIBRARY_PATH", &libs)
        .spawn()
        .context("spawn private dbus-daemon")?;
    children.push(dbus_child);
    wait_for_path(Path::new(F50_DBUS_SOCKET), Duration::from_secs(10)).await?;

    // 5. Spawn btattach (H4 UART -> hci0)
    let btattach_child = Command::new(runtime.join("usr/bin/btattach"))
        .args(["-B", TTY_BT, "-P", "h4"])
        .env("LD_LIBRARY_PATH", &libs)
        .spawn()
        .context("spawn btattach")?;
    children.push(btattach_child);

    // 6. Spawn bluetoothd
    let bluetoothd_child = Command::new(runtime.join("usr/bin/bluetoothd"))
        .args(["-n", "-f", &bluez_conf])
        .env("LD_LIBRARY_PATH", &libs)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &bus_env)
        .spawn()
        .context("spawn bluetoothd")?;
    children.push(bluetoothd_child);

    wait_for_path(Path::new("/sys/class/bluetooth/hci0"), Duration::from_secs(15)).await?;

    // 7. Unblock all soft-blocked Bluetooth rfkills (including hci0's own rfkill)
    for radio in find_bt_rfkills() {
        if let Ok(soft) = std::fs::read_to_string(radio.join("soft")) {
            if soft.trim() != "0" {
                let _ = std::fs::write(radio.join("soft"), "0\n");
            }
        }
    }

    // Convenience bluetoothctl wrapper for SSH diagnostics
    let bin_dir = Path::new(RUN_DIR).join("bin");
    let _ = std::fs::create_dir_all(&bin_dir);
    if runtime.join("usr/bin/bluetoothctl").is_file() {
        let wrapper = bin_dir.join("bluetoothctl");
        let _ = std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nLD_LIBRARY_PATH=\"{libs}\" DBUS_SYSTEM_BUS_ADDRESS=\"{bus_env}\" exec \"{F50_BLUEZ_ROOT}/usr/bin/bluetoothctl\" \"$@\"\n"
            ),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
        }
    }

    info!(%bdaddr, "F50 private BlueZ hci0 ready");
    Ok(F50BluetoothHandle { children, bdaddr })
}
