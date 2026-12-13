use acme_dns::{configure_openwrt_dns_mapping, CertStatus, DuckDnsConfig};
use airplay_cp::bonjour::BonjourResponder;
use airplay_cp::info_plist::AirPlayServerConfig;
use airplay_cp::pairing::{AirPlayIdentity, PairingStore};
use airplay_cp::server::{run_airplay_server, AirPlayRuntime, AirPlaySessionEvent};
use airplay_cp::session::SessionCoordinator;
use airplay_cp::video_playback::VideoPlaybackState;
use anyhow::Result;
use board_hal::f50_bluetooth::{setup_private_bluez, start_f50_bluetooth};
use board_hal::f50_wifi::{self, ChannelAction};
use board_hal::{DevHostBoard, ZteF50Board, F50_BLUEZ_ROOT};
use clap::Parser;
use core_traits::{AudioMode, BoardHal, MfiProvider, ThermalAction, ThermalStatus, VehicleProfile};
use iap2_bt::bluez;
use iap2_bt::wireless::WirelessCarPlayInfo;
use mfi_auth::{OfflineFileMfi, UnconfiguredMfi};
use serde::Deserialize;
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex};
use tracing::{error, info, warn};
use vehicle_profiles::{GenericBrowserProfile, TeslaConfig, TeslaFullscreenPreset, TeslaProfile};
use web_stream::tls::{load_or_generate_tls, serve_https, NodelayTcpListener};
use web_stream::{build_router, GatewayState, UiPrefs};

#[derive(Debug, Parser)]
#[command(
    name = "dashplay-rust",
    version,
    about = "Ultra-fast pure-Rust CarPlay browser bridge for Tesla & OpenWrt (ZTE F50)"
)]
struct Cli {
    /// Path to optional TOML config file
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// One-shot helper: populate /opt/dashplay-rust-bluez on ZTE F50 via OpenWrt apk --no-scripts
    #[arg(long)]
    setup_f50_bluez: bool,

    /// Target vehicle profile: tesla | generic
    #[arg(long, default_value = "tesla")]
    profile: String,

    /// Target hardware board HAL: zte_f50 | dev
    #[arg(long, default_value = "dev")]
    board: String,

    /// HTTP settings & diagnostics bind address
    #[arg(long, default_value = "0.0.0.0:18080")]
    bind: SocketAddr,

    /// HTTPS/WSS CarPlay screen bind address (required for WebCodecs Secure Context)
    #[arg(long, default_value = "0.0.0.0:18443")]
    https_bind: SocketAddr,

    /// AirPlay RTSP bind port
    #[arg(long, default_value_t = 7000)]
    airplay_port: u16,

    /// Non-invasive CGNAT virtual IP mapped to Tesla browser (avoids modifying primary 192.168 LAN!)
    #[arg(long, default_value = "100.96.0.2")]
    tesla_vip: String,

    /// Persistent state directory (identity, pairings, certs, bdaddr, duckdns)
    #[arg(long, default_value = "/opt/dashplay-rust/state")]
    state_dir: PathBuf,

    /// Directory containing user-supplied identity.pk8 and certificate.p7b
    #[arg(long, default_value = "/opt/dashplay-rust/identity/offline-mfi")]
    identity_dir: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    server: Option<ServerSection>,
    vehicle: Option<VehicleSection>,
    board: Option<BoardSection>,
    wifi: Option<WifiSection>,
    mfi: Option<MfiSection>,
}

#[derive(Debug, Deserialize)]
struct ServerSection {
    bind_addr: Option<String>,
    https_bind_addr: Option<String>,
    airplay_port: Option<u16>,
    tesla_vip: Option<String>,
    custom_domain: Option<String>,
    session_hold_secs: Option<u64>,
    state_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct VehicleSection {
    profile: Option<String>,
    tesla: Option<TeslaSection>,
}

#[derive(Debug, Deserialize)]
struct TeslaSection {
    lan_cidr: Option<String>,
    wifi_country: Option<String>,
    wifi_channel_5g: Option<u8>,
    fullscreen_preset: Option<String>,
    custom_fullscreen_template: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BoardSection {
    kind: Option<String>,
    thermal_warn_c: Option<f32>,
    thermal_throttle_c: Option<f32>,
    manage_f50_bluetooth: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct WifiSection {
    ssid: Option<String>,
    passphrase: Option<String>,
    channel: Option<u8>,
    announce_ip: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MfiSection {
    identity_dir: Option<PathBuf>,
}

fn parse_mac(s: &str) -> [u8; 6] {
    let mut out = [0x02, 0x50, 0x74, 0xfc, 0x77, 0x01];
    let parts: Vec<u8> = s
        .split(':')
        .filter_map(|p| u8::from_str_radix(p, 16).ok())
        .collect();
    if parts.len() == 6 {
        out.copy_from_slice(&parts);
    }
    out
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,dashplay_rust=debug,airplay_cp=debug,iap2_bt=debug,acme_dns=debug,web_stream=debug".into()),
        )
        .init();

    let cli = Cli::parse();

    if cli.setup_f50_bluez {
        return setup_private_bluez(Path::new(F50_BLUEZ_ROOT)).await;
    }

    let file_cfg: FileConfig = if let Some(path) = &cli.config {
        let raw = std::fs::read_to_string(path)?;
        toml::from_str(&raw)?
    } else {
        FileConfig::default()
    };

    let bind_addr: SocketAddr = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.bind_addr.as_deref())
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(cli.bind);

    let https_bind_addr: SocketAddr = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.https_bind_addr.as_deref())
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(cli.https_bind);

    let airplay_port = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.airplay_port)
        .unwrap_or(cli.airplay_port);

    let tesla_vip = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.tesla_vip.clone())
        .unwrap_or(cli.tesla_vip);

    let session_hold_secs = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.session_hold_secs)
        .unwrap_or(10);

    let state_dir = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.state_dir.clone())
        .unwrap_or(cli.state_dir);
    let _ = std::fs::create_dir_all(&state_dir);

    let profile_name = file_cfg
        .vehicle
        .as_ref()
        .and_then(|v| v.profile.clone())
        .unwrap_or(cli.profile);

    let vehicle: Arc<dyn VehicleProfile> = match profile_name.as_str() {
        "generic" => Arc::new(GenericBrowserProfile),
        _ => {
            let mut tcfg = TeslaConfig {
                session_hold_secs,
                ..Default::default()
            };
            if let Some(ts) = file_cfg.vehicle.as_ref().and_then(|v| v.tesla.as_ref()) {
                if let Some(cidr) = &ts.lan_cidr {
                    tcfg.lan_cidr = cidr.clone();
                }
                if let Some(country) = &ts.wifi_country {
                    tcfg.wifi_country = country.clone();
                }
                if let Some(ch) = ts.wifi_channel_5g {
                    tcfg.wifi_channel_5g = ch;
                }
                if let Some(preset) = ts.fullscreen_preset.as_deref() {
                    tcfg.fullscreen_preset = match preset {
                        "global_youtube" => TeslaFullscreenPreset::GlobalYoutube,
                        "disabled" => TeslaFullscreenPreset::Disabled,
                        "custom" => TeslaFullscreenPreset::Custom(
                            ts.custom_fullscreen_template.clone().unwrap_or_default(),
                        ),
                        _ => TeslaFullscreenPreset::CnQq1905,
                    };
                }
            }
            Arc::new(TeslaProfile::new(tcfg))
        }
    };

    let board_kind = file_cfg
        .board
        .as_ref()
        .and_then(|b| b.kind.clone())
        .unwrap_or(cli.board);

    let manage_f50_bt = file_cfg
        .board
        .as_ref()
        .and_then(|b| b.manage_f50_bluetooth)
        .unwrap_or(board_kind == "zte_f50");

    let board: Arc<dyn BoardHal> = match board_kind.as_str() {
        "zte_f50" => {
            let warn_c = file_cfg
                .board
                .as_ref()
                .and_then(|b| b.thermal_warn_c)
                .unwrap_or(75.0);
            let throttle_c = file_cfg
                .board
                .as_ref()
                .and_then(|b| b.thermal_throttle_c)
                .unwrap_or(82.0);
            Arc::new(ZteF50Board::new(warn_c, throttle_c))
        }
        _ => Arc::new(DevHostBoard),
    };

    let mut _f50_bt_handle = None;
    let mut active_bt_mac = "02:50:74:FC:77:01".to_string();
    if board_kind == "zte_f50" && manage_f50_bt {
        match start_f50_bluetooth(&state_dir, "DashPlay-Rust").await {
            Ok(handle) => {
                active_bt_mac = handle.bdaddr.clone();
                _f50_bt_handle = Some(handle);
                tokio::time::sleep(Duration::from_secs(1)).await;
                let dbus = board.bluetooth_config().dbus_address;
                match bluez::power_on_adapter(dbus.as_deref()).await {
                    Ok(addr) => {
                        active_bt_mac = addr;
                        info!(%active_bt_mac, "F50 BlueZ adapter powered on");
                    }
                    Err(e) => warn!(%e, "BlueZ adapter power-on deferred"),
                }
                bluez::spawn_pairing_agent(dbus);
            }
            Err(err) => {
                warn!(%err, "F50 private BlueZ failed to start; HTTP/HTTPS & AirPlay still running");
            }
        }
    }

    let identity_dir = file_cfg
        .mfi
        .as_ref()
        .and_then(|m| m.identity_dir.clone())
        .unwrap_or(cli.identity_dir);

    let mfi: Arc<dyn MfiProvider> = match OfflineFileMfi::load_from_dir(&identity_dir) {
        Ok(provider) => {
            info!(
                dir = %identity_dir.display(),
                mfi_major = provider.protocol_major(),
                "loaded offline MFi identity"
            );
            Arc::new(provider)
        }
        Err(err) => {
            warn!(%err, "MFi identity not configured yet; place identity.pk8 & certificate.p7b to enable CarPlay auth");
            Arc::new(UnconfiguredMfi::new(identity_dir.display().to_string()))
        }
    };

    let airplay_identity = AirPlayIdentity::load_or_create(&state_dir.join("identity.json"));
    let pairings = PairingStore::load_or_create(state_dir.join("pairings.json"));
    let initial_prefs = UiPrefs::load(&state_dir.join("ui_prefs.json"));

    let airplay_cfg = AirPlayServerConfig {
        device_name: "DashPlay-Rust".into(),
        device_id: active_bt_mac.clone(),
        bt_mac: active_bt_mac.clone(),
        width_pixels: initial_prefs.last_stream_width.unwrap_or(1280).clamp(640, 1920),
        height_pixels: initial_prefs.last_stream_height.unwrap_or(720).clamp(480, 1080),
        width_physical_mm: initial_prefs.width_physical_mm.clamp(120, 420),
        disable_audio_output: vehicle.audio_mode() == AudioMode::NativeCarBluetoothOnly,
        ..Default::default()
    };

    let announce_ip: Ipv4Addr = file_cfg
        .wifi
        .as_ref()
        .and_then(|w| w.announce_ip.as_deref())
        .and_then(|s| s.parse().ok())
        .unwrap_or(Ipv4Addr::new(192, 168, 77, 1));

    let wifi_ssid = file_cfg
        .wifi
        .as_ref()
        .and_then(|w| w.ssid.clone())
        .unwrap_or_else(|| "DashPlay-Rust".into());
    let wifi_pass = file_cfg
        .wifi
        .as_ref()
        .and_then(|w| w.passphrase.clone())
        .unwrap_or_default();
    let wifi_ch = file_cfg
        .wifi
        .as_ref()
        .and_then(|w| w.channel)
        .unwrap_or(vehicle.network_policy().preferred_5g_channel);

    let wifi_info = WirelessCarPlayInfo {
        accessory_name: airplay_cfg.device_name.clone(),
        bt_mac: parse_mac(&active_bt_mac),
        ssid: wifi_ssid,
        passphrase: wifi_pass,
        channel: wifi_ch,
        security_type: 2,
        ip_address: announce_ip.to_string(),
        airplay_port,
        device_id: airplay_cfg.device_id.clone(),
        public_key_hex: airplay_identity.public_key_hex.clone(),
        source_version: airplay_cfg.source_version.clone(),
    };

    let (video_tx, _) = broadcast::channel(64);
    let (video_playback_tx, _) = broadcast::channel(32);
    let video_playback_state = Arc::new(AsyncMutex::new(VideoPlaybackState::default()));
    let (airplay_event_tx, mut airplay_event_rx) = broadcast::channel(32);
    let (airplay_cmd_tx, _) = broadcast::channel(128);

    let _bonjour = match BonjourResponder::start(
        airplay_cfg.clone(),
        airplay_identity.clone(),
        airplay_port,
        announce_ip,
    ) {
        Ok(b) => Some(b),
        Err(err) => {
            warn!(%err, "mDNS responder failed to bind :5353");
            None
        }
    };

    let airplay_connected = Arc::new(AtomicBool::new(false));
    let negotiated_size = Arc::new(Mutex::new((
        airplay_cfg.width_pixels,
        airplay_cfg.height_pixels,
    )));
    let (resize_reneg_tx, mut resize_reneg_rx) = mpsc::channel::<(u32, u32)>(8);

    let airplay_cfg_shared = Arc::new(AsyncMutex::new(airplay_cfg));
    let airplay_rt = Arc::new(AirPlayRuntime {
        config: airplay_cfg_shared.clone(),
        identity: airplay_identity,
        pairings,
        mfi: mfi.clone(),
        video_tx: video_tx.clone(),
        video_playback_tx: video_playback_tx.clone(),
        video_playback_state,
        event_tx: airplay_event_tx,
        cmd_tx: airplay_cmd_tx.clone(),
    });
    // Apply display size / DPI updates immediately, and trigger debounced renegotiation
    // if an active AirPlay session's viewport changed significantly (matching DashPlay behavior).
    let mut cfg_cmd_rx = airplay_cmd_tx.subscribe();
    let cfg_connected = airplay_connected.clone();
    let cfg_negotiated = negotiated_size.clone();
    let cfg_resize_tx = resize_reneg_tx.clone();
    tokio::spawn(async move {
        while let Ok(cmd) = cfg_cmd_rx.recv().await {
            match cmd {
                airplay_cp::server::AirPlayControlCommand::UpdateDisplaySize { width, height } => {
                    let mut cfg = airplay_cfg_shared.lock().await;
                    if cfg.width_pixels != width || cfg.height_pixels != height {
                        info!(width, height, "updated AirPlay target display dimensions from browser viewport");
                        cfg.width_pixels = width;
                        cfg.height_pixels = height;
                    }
                    if !cfg_connected.load(Ordering::Relaxed) {
                        *cfg_negotiated.lock().unwrap() = (width, height);
                    } else {
                        let (nw, nh) = *cfg_negotiated.lock().unwrap();
                        let dw = width.abs_diff(nw);
                        let dh = height.abs_diff(nh);
                        let old_r = (nw as f32) / (nh.max(1) as f32);
                        let new_r = (width as f32) / (height.max(1) as f32);
                        let ratio_diff = (new_r - old_r).abs() / old_r.max(0.01);
                        if dw >= 48 || dh >= 48 || ratio_diff > 0.05 {
                            let _ = cfg_resize_tx.try_send((width, height));
                        }
                    }
                }
                airplay_cp::server::AirPlayControlCommand::UpdatePhysicalWidth { width_mm } => {
                    let mut cfg = airplay_cfg_shared.lock().await;
                    let clamped = width_mm.clamp(120, 420);
                    if cfg.width_physical_mm != clamped {
                        info!(width_mm = clamped, "updated AirPlay physical width (DPI density)");
                        cfg.width_physical_mm = clamped;
                    }
                }
                _ => {}
            }
        }
    });
    let ap_bind: SocketAddr = format!("0.0.0.0:{airplay_port}").parse()?;
    tokio::spawn(async move {
        if let Err(err) = run_airplay_server(ap_bind, airplay_rt).await {
            error!(%err, "AirPlay RTSP server stopped");
        }
    });

    // Restore DuckDNS DNS mapping on boot if previously configured
    if let Some(dcfg) = DuckDnsConfig::load(&state_dir.join("duckdns.json")) {
        if let Ok((_, fqdn)) = dcfg.normalized() {
            configure_openwrt_dns_mapping(&fqdn, &tesla_vip);
        }
    }

    let extra_sans: Vec<String> = file_cfg
        .server
        .as_ref()
        .and_then(|s| s.custom_domain.clone())
        .into_iter()
        .collect();
    let cert_dir = state_dir.join("certs");
    let (hot_tls, ca_cert_pem) = load_or_generate_tls(&cert_dir, &extra_sans)?;
    let initial_cert_status: CertStatus = std::fs::read_to_string(cert_dir.join("cert_status.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(CertStatus::SelfSigned);

    let last_disconnect: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let (browser_opened_tx, mut browser_opened_rx) = mpsc::channel::<()>(8);

    let state = Arc::new(GatewayState {
        version: env!("CARGO_PKG_VERSION").to_string(),
        state_dir,
        tesla_vip: tesla_vip.clone(),
        vehicle: vehicle.clone(),
        board: board.clone(),
        mfi,
        hot_tls: hot_tls.clone(),
        cert_status: Mutex::new(initial_cert_status),
        prefs: Mutex::new(initial_prefs),
        airplay_connected: airplay_connected.clone(),
        browser_opened_tx: if board_kind == "zte_f50" && manage_f50_bt {
            Some(browser_opened_tx)
        } else {
            None
        },
        session: Mutex::new(SessionCoordinator::new(Duration::from_secs(
            session_hold_secs,
        ))),
        last_thermal: Mutex::new(ThermalStatus {
            temp_c: None,
            action: ThermalAction::Normal,
        }),
        last_viewport: Mutex::new(None),
        last_codec_config: Mutex::new(None),
        last_keyframe: Mutex::new(None),
        ca_cert_pem: Mutex::new(ca_cert_pem),
        wifi_info: Mutex::new(wifi_info),
        video_tx,
        video_playback_tx,
        airplay_cmd_tx,
    });

    let ev_state = state.clone();
    let ev_last_dc = last_disconnect.clone();
    tokio::spawn(async move {
        while let Ok(ev) = airplay_event_rx.recv().await {
            let mut coord = ev_state.session.lock().unwrap();
            match ev {
                AirPlaySessionEvent::Connected { peer } => {
                    ev_state.airplay_connected.store(true, Ordering::Relaxed);
                    info!(%peer, "AirPlay peer connected");
                }
                AirPlaySessionEvent::StreamingStarted => {
                    ev_state.airplay_connected.store(true, Ordering::Relaxed);
                    coord.on_iphone_stream_started();
                }
                AirPlaySessionEvent::Disconnected => {
                    ev_state.airplay_connected.store(false, Ordering::Relaxed);
                    coord.on_iphone_disconnected();
                    *ev_last_dc.lock().unwrap() = Some(Instant::now());
                    *ev_state.last_codec_config.lock().unwrap() = None;
                    *ev_state.last_keyframe.lock().unwrap() = None;
                }
            }
        }
    });

    // Page-lifecycle event-driven auto-invite (ZERO polling & NEVER connects when page is closed):
    // Only invites the paired iPhone when at least one browser WebSocket page is open:
    //  1) Browser page opens while no CarPlay session is active
    //  2) Paired iPhone connects Bluetooth while browser page is already open
    //  3) Phone joins F50 Wi-Fi while browser page is already open
    // When all browser pages close, SessionHold waits 10s (allowing refreshes/fullscreen jumps)
    // and then tears down the iPhone AirPlay session cleanly.
    if board_kind == "zte_f50" && manage_f50_bt {
        #[derive(Debug)]
        enum InviteTrigger {
            BrowserOpened,
            ViewportResized,
            BluetoothConnected(String),
            WifiClientJoined,
        }

        let (trigger_tx, mut trigger_rx) = mpsc::channel::<InviteTrigger>(16);

        // Debounced viewport-resize renegotiator: waits 1.2s for resize to settle, then
        // cleanly tears down & re-invites iPhone with the new exact resolution (keeping last frame on canvas).
        let r_state = state.clone();
        let r_neg = negotiated_size.clone();
        let r_trig = trigger_tx.clone();
        tokio::spawn(async move {
            let mut last_reneg_at: Option<Instant> = None;
            while let Some(mut latest) = resize_reneg_rx.recv().await {
                loop {
                    match tokio::time::timeout(Duration::from_millis(1200), resize_reneg_rx.recv()).await {
                        Ok(Some(newer)) => latest = newer,
                        _ => break,
                    }
                }
                if !r_state.airplay_connected.load(Ordering::Relaxed) {
                    continue;
                }
                // Avoid ping-ponging resolution when multiple differently sized browser tabs are open
                if r_state.session.lock().unwrap().active_clients() != 1 {
                    continue;
                }
                if let Some(prev) = last_reneg_at {
                    if prev.elapsed() < Duration::from_secs(12) {
                        continue;
                    }
                }
                let (nw, nh) = *r_neg.lock().unwrap();
                if latest == (nw, nh) {
                    continue;
                }
                last_reneg_at = Some(Instant::now());
                *r_neg.lock().unwrap() = latest;
                info!(
                    old_w = nw,
                    old_h = nh,
                    new_w = latest.0,
                    new_h = latest.1,
                    "browser viewport resized; renegotiating CarPlay resolution"
                );
                let _ = r_state
                    .airplay_cmd_tx
                    .send(airplay_cp::server::AirPlayControlCommand::Disconnect);
                tokio::time::sleep(Duration::from_millis(700)).await;
                let _ = r_trig.try_send(InviteTrigger::ViewportResized);
            }
        });

        // Trigger 1: BlueZ D-Bus Device1.Connected signal watcher
        let (bt_conn_tx, mut bt_conn_rx) = mpsc::channel::<String>(8);
        bluez::spawn_connect_watcher(state.board.bluetooth_config().dbus_address, bt_conn_tx);
        let t_bt = trigger_tx.clone();
        tokio::spawn(async move {
            while let Some(mac) = bt_conn_rx.recv().await {
                let _ = t_bt.try_send(InviteTrigger::BluetoothConnected(mac));
            }
        });

        // Trigger 2: OpenWrt dnsmasq /tmp/dhcp.leases mtime-gated Wi-Fi join watcher
        let t_wifi = trigger_tx.clone();
        tokio::spawn(async move {
            let lease_path = Path::new("/tmp/dhcp.leases");
            let mut last_mtime: Option<SystemTime> = None;
            let mut known_macs: HashSet<String> = read_dhcp_lease_macs(lease_path);
            let mut ticker = tokio::time::interval(Duration::from_secs(3));
            loop {
                ticker.tick().await;
                let Ok(meta) = std::fs::metadata(lease_path) else {
                    continue;
                };
                let mtime = meta.modified().ok();
                if mtime == last_mtime {
                    continue;
                }
                last_mtime = mtime;
                let current = read_dhcp_lease_macs(lease_path);
                if current.difference(&known_macs).next().is_some() {
                    let _ = t_wifi.try_send(InviteTrigger::WifiClientJoined);
                }
                known_macs = current;
            }
        });

        // Trigger 3: Browser WebSocket opened while CarPlay is idle
        let t_web = trigger_tx.clone();
        tokio::spawn(async move {
            while browser_opened_rx.recv().await.is_some() {
                let _ = t_web.try_send(InviteTrigger::BrowserOpened);
            }
        });

        let ar_state = state.clone();
        let ar_last_dc = last_disconnect.clone();
        tokio::spawn(async move {
            let mut last_invite_at: Option<Instant> = None;
            while let Some(trigger) = trigger_rx.recv().await {
                if ar_state.airplay_connected.load(Ordering::Relaxed) {
                    // Already active; reset debounce so next fresh session can trigger cleanly
                    last_invite_at = None;
                    continue;
                }
                // STRICT PAGE-LIFECYCLE GATE: never connect to iPhone if no browser page is open!
                let active_browsers = ar_state.session.lock().unwrap().active_clients();
                if active_browsers == 0 {
                    continue;
                }
                let (enabled, preferred_mac) = {
                    let p = ar_state.prefs.lock().unwrap();
                    (p.auto_reconnect, p.last_paired_mac.clone())
                };
                if !enabled {
                    continue;
                }
                // Respect manual disconnect cooldown for passive Wi-Fi triggers
                if matches!(trigger, InviteTrigger::WifiClientJoined) {
                    if let Some(dc) = *ar_last_dc.lock().unwrap() {
                        if dc.elapsed() < Duration::from_secs(15) {
                            continue;
                        }
                    }
                }
                // 20s anti-spam debounce across triggers (bypassed for intentional ViewportResized renegotiation)
                if !matches!(trigger, InviteTrigger::ViewportResized) {
                    if let Some(prev) = last_invite_at {
                        if prev.elapsed() < Duration::from_secs(20) {
                            continue;
                        }
                    }
                }
                let dbus = ar_state.board.bluetooth_config().dbus_address;
                let bt = bluez::get_status(dbus.as_deref()).await;
                if !bt.available || !bt.powered || bt.discovering {
                    continue;
                }
                let target_mac = match &trigger {
                    InviteTrigger::BluetoothConnected(mac) => bt
                        .devices
                        .iter()
                        .find(|d| d.paired && d.address.eq_ignore_ascii_case(mac))
                        .map(|d| d.address.clone()),
                    _ => preferred_mac
                        .as_deref()
                        .and_then(|pref| {
                            bt.devices
                                .iter()
                                .find(|d| d.paired && d.address.eq_ignore_ascii_case(pref))
                                .map(|d| d.address.clone())
                        })
                        .or_else(|| {
                            bt.devices
                                .iter()
                                .find(|d| d.paired)
                                .map(|d| d.address.clone())
                        }),
                };
                let Some(mac) = target_mac else {
                    continue;
                };
                last_invite_at = Some(Instant::now());
                let wifi_info = ar_state.wifi_info.lock().unwrap().clone();
                let mfi = ar_state.mfi.clone();
                info!(?trigger, %mac, active_browsers, "page-gated auto-invite: launching wireless CarPlay once");
                let _ = tokio::time::timeout(
                    Duration::from_secs(18),
                    bluez::invite_iphone(dbus.as_deref(), &mac, wifi_info, mfi),
                )
                .await;
            }
        });
    }

    // Single-radio Wi-Fi channel alignment for ZTE F50:
    // - When Wi-Fi repeater (`sta0`) is connected on 5GHz channel C, align AP (`wlan0`) to C
    //   so AP+STA share one channel with zero MCC Block-ACK timeouts.
    // - When repeater is disabled or disconnected >= 15s, unlock `wireless.radio0.channel` back to `auto`.
    // - Always keep `wifi_info.channel` synced to `wlan0`'s real live channel for faster iAP2 handoff.
    if board_kind == "zte_f50" {
        let wf_state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(8));
            let mut disconnected_since: Option<Instant> = None;
            loop {
                ticker.tick().await;
                let airplay_busy = wf_state.airplay_connected.load(Ordering::Relaxed);
                let prev_disc = disconnected_since;
                let res = tokio::task::spawn_blocking(move || {
                    let ap_live = f50_wifi::read_live_ap_channel("wlan0");
                    let sta_ch = f50_wifi::read_live_sta_5g_channel("sta0");
                    let rep_en = f50_wifi::is_repeater_enabled();
                    let uci_ch = f50_wifi::read_uci_radio0_channel().unwrap_or_else(|| "auto".into());
                    let next_disc = if sta_ch.is_some() {
                        None
                    } else {
                        Some(prev_disc.unwrap_or_else(Instant::now))
                    };
                    let disc_secs = next_disc.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                    let action = f50_wifi::decide_channel_action(
                        sta_ch,
                        rep_en,
                        &uci_ch,
                        ap_live,
                        disc_secs,
                    );
                    match action {
                        ChannelAction::AlignTo(ch) => {
                            info!(
                                sta_ch = ch,
                                ap_live = ?ap_live,
                                uci_ch = %uci_ch,
                                "Wi-Fi repeater active on 5GHz; aligning radio0 AP channel to eliminate MCC stutter"
                            );
                            let ch_str = ch.to_string();
                            f50_wifi::apply_radio0_channel(&ch_str, true);
                        }
                        ChannelAction::UnlockAuto => {
                            info!(
                                rep_en,
                                disc_secs,
                                uci_ch = %uci_ch,
                                reload_now = !airplay_busy,
                                "Wi-Fi repeater inactive; unlocking radio0 channel back to auto"
                            );
                            f50_wifi::apply_radio0_channel("auto", !airplay_busy);
                        }
                        ChannelAction::NoOp => {}
                    }
                    let final_ap = f50_wifi::read_live_ap_channel("wlan0").or(ap_live);
                    (final_ap, next_disc)
                })
                .await;

                if let Ok((live_ch, next_disc)) = res {
                    disconnected_since = next_disc;
                    if let Some(ch) = live_ch {
                        let mut wi = wf_state.wifi_info.lock().unwrap();
                        if wi.channel != ch {
                            info!(old_ch = wi.channel, new_ch = ch, "updated iAP2 advertised Wi-Fi channel to live wlan0 channel");
                            wi.channel = ch;
                        }
                    }
                }
            }
        });
    }

    let sup_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        loop {
            interval.tick().await;
            let thermal = sup_state.board.read_thermal().await;
            *sup_state.last_thermal.lock().unwrap() = thermal;

            let expired = {
                let mut coord = sup_state.session.lock().unwrap();
                coord.tick(Instant::now())
            };
            if expired {
                info!("no active browser page after SessionHold grace period; disconnecting iPhone CarPlay");
                let _ = sup_state
                    .airplay_cmd_tx
                    .send(airplay_cp::server::AirPlayControlCommand::Disconnect);
            }
        }
    });

    let app = build_router(state);

    let https_app = app.clone();
    tokio::spawn(async move {
        if let Err(err) = serve_https(https_bind_addr, hot_tls, https_app).await {
            error!(%err, "HTTPS gateway stopped");
        }
    });

    let listener = NodelayTcpListener(tokio::net::TcpListener::bind(bind_addr).await?);
    info!(
        http = %bind_addr,
        https = %https_bind_addr,
        airplay_port,
        %tesla_vip,
        vehicle = vehicle.id(),
        board = board.board_id(),
        "dashplay-rust fully started"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutting down dashplay-rust cleanly");
        })
        .await?;

    Ok(())
}

fn parse_dhcp_lease_macs(contents: &str) -> HashSet<String> {
    contents
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let _expiry = parts.next()?;
            let mac = parts.next()?;
            if mac.len() == 17 && mac.matches(':').count() == 5 {
                Some(mac.to_uppercase())
            } else {
                None
            }
        })
        .collect()
}

fn read_dhcp_lease_macs(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .map(|s| parse_dhcp_lease_macs(&s))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openwrt_dnsmasq_dhcp_lease_macs() {
        let sample = "1797200000 64:31:35:06:ac:88 192.168.77.152 iPhone *\n1797200010 aa:bb:cc:dd:ee:ff 192.168.77.200 MacBook *\n";
        let macs = parse_dhcp_lease_macs(sample);
        assert!(macs.contains("64:31:35:06:AC:88"));
        assert!(macs.contains("AA:BB:CC:DD:EE:FF"));
        assert_eq!(macs.len(), 2);
    }
}
