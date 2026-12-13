pub mod tls;
pub mod video_proxy;

use acme_dns::{configure_openwrt_dns_mapping, issue_duckdns_cert, CertStatus, DuckDnsConfig};
use airplay_cp::hid::{MultiTouchContact, TouchEvent};
use airplay_cp::screen_stream::VideoBroadcast;
use airplay_cp::server::AirPlayControlCommand;
use airplay_cp::session::SessionCoordinator;
use airplay_cp::video::{LagGate, VideoCodec};
use airplay_cp::video_playback::{VideoPlaybackCommand, VideoPlayerReport};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use core_traits::{
    BoardHal, MfiProvider, SystemStatus, ThermalStatus, VehicleProfile, ViewportSize,
};
use futures_util::{SinkExt, StreamExt};
use iap2_bt::bluez::{self, BluetoothAdapterStatus};
use iap2_bt::wireless::WirelessCarPlayInfo;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tls::HotReloadTls;
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLE_CSS: &str = include_str!("../web/style.css");

/// Persisted user preferences (stored in `<state_dir>/ui_prefs.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default = "default_auto_reconnect")]
    pub auto_reconnect: bool,
    /// Physical display width in millimeters reported to CarPlay `/info` (controls icon/text DPI scale).
    /// Smaller mm = higher DPI = bigger icons; larger mm = lower DPI = wider map & more icons.
    #[serde(default = "default_width_physical_mm")]
    pub width_physical_mm: u32,
    #[serde(default)]
    pub last_paired_mac: Option<String>,
    /// Last browser viewport stream resolution (persisted so manual connects match Tesla aspect ratio).
    #[serde(default)]
    pub last_stream_width: Option<u32>,
    #[serde(default)]
    pub last_stream_height: Option<u32>,
}

fn default_auto_reconnect() -> bool {
    true
}

fn default_width_physical_mm() -> u32 {
    240
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            width_physical_mm: 240,
            last_paired_mac: None,
            last_stream_width: None,
            last_stream_height: None,
        }
    }
}

impl UiPrefs {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

/// Shared runtime state passed into both HTTP (:18080) and HTTPS (:18443 / VIP :443) axum servers.
pub struct GatewayState {
    pub version: String,
    pub state_dir: PathBuf,
    pub tesla_vip: String,
    pub vehicle: Arc<dyn VehicleProfile>,
    pub board: Arc<dyn BoardHal>,
    pub mfi: Arc<dyn MfiProvider>,
    pub hot_tls: HotReloadTls,
    pub cert_status: Mutex<CertStatus>,
    pub prefs: Mutex<UiPrefs>,
    pub airplay_connected: Arc<AtomicBool>,
    pub browser_opened_tx: Option<mpsc::Sender<()>>,
    pub session: Mutex<SessionCoordinator>,
    pub last_thermal: Mutex<ThermalStatus>,
    pub last_viewport: Mutex<Option<ViewportSize>>,
    pub last_codec_config: Mutex<Option<(VideoCodec, bytes::Bytes)>>,
    pub last_keyframe: Mutex<Option<airplay_cp::video::EncodedVideoFrame>>,
    pub ca_cert_pem: Mutex<Vec<u8>>,
    pub wifi_info: Mutex<WirelessCarPlayInfo>,
    pub video_tx: broadcast::Sender<VideoBroadcast>,
    pub video_playback_tx: broadcast::Sender<VideoPlaybackCommand>,
    pub airplay_cmd_tx: broadcast::Sender<AirPlayControlCommand>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Viewport(ViewportSize),
    Touch(TouchEvent),
    MultiTouch { contacts: Vec<MultiTouchContact> },
    NightMode { night: bool },
    RequestKeyframe,
    FullscreenIntent,
    VideoReport(VideoPlayerReport),
    SetVideoAllowed { allowed: bool },
    Ping,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Hello {
        version: String,
        vehicle_profile: String,
        suppress_virtual_keyboard: bool,
        fullscreen: core_traits::FullscreenStrategy,
    },
    VideoPlayback(VideoPlaybackCommand),
    Pong,
}

#[derive(Debug, Deserialize)]
struct FullscreenQuery {
    current_url: String,
}

#[derive(Debug, Serialize)]
struct FullscreenUrlResponse {
    supported: bool,
    redirect_url: Option<String>,
    strategy: core_traits::FullscreenStrategy,
}

#[derive(Debug, Deserialize)]
struct MacBody {
    address: String,
}

#[derive(Debug, Deserialize)]
struct ScanBody {
    enable: bool,
}

#[derive(Debug, Serialize)]
struct ApiResult {
    ok: bool,
    message: String,
}

#[derive(Debug, Deserialize)]
struct UpdatePrefsBody {
    auto_reconnect: Option<bool>,
    width_physical_mm: Option<u32>,
}

#[derive(Debug, Serialize)]
struct TlsStatusResponse {
    cert_status: CertStatus,
    tesla_vip: String,
    configured_subdomain: Option<String>,
}

pub fn build_router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_js))
        .route("/style.css", get(serve_css))
        .route("/status.json", get(serve_status))
        .route("/api/ca.crt", get(serve_ca_cert))
        .route("/api/fullscreen-url", get(serve_fullscreen_url))
        .route("/api/prefs", get(serve_get_prefs).post(serve_set_prefs))
        .route("/api/tls/status", get(serve_tls_status))
        .route("/api/tls/duckdns", post(serve_tls_duckdns))
        .route("/api/bluetooth/status", get(serve_bt_status))
        .route("/api/bluetooth/scan", post(serve_bt_scan))
        .route("/api/bluetooth/pair", post(serve_bt_pair))
        .route("/api/bluetooth/invite", post(serve_bt_invite))
        .route("/api/video/proxy", get(video_proxy::serve_video_proxy))
        .route("/ws", get(ws_upgrade))
        .with_state(state)
}

async fn serve_index() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")],
        Html(INDEX_HTML),
    )
}

async fn serve_js() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        APP_JS,
    )
}

async fn serve_css() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        STYLE_CSS,
    )
}

async fn serve_ca_cert(State(state): State<Arc<GatewayState>>) -> impl IntoResponse {
    let pem = state.ca_cert_pem.lock().unwrap().clone();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"dashplay-rust-ca.crt\"",
            ),
        ],
        pem,
    )
}

async fn serve_status(State(state): State<Arc<GatewayState>>) -> Json<SystemStatus> {
    let (session_state, active_clients) = {
        let coord = state.session.lock().unwrap();
        (coord.state().as_str().to_string(), coord.active_clients())
    };
    let thermal = *state.last_thermal.lock().unwrap();

    Json(SystemStatus {
        version: state.version.clone(),
        vehicle_profile: state.vehicle.id().to_string(),
        board_id: state.board.board_id().to_string(),
        audio_mode: state.vehicle.audio_mode(),
        mfi_ready: state.mfi.is_ready(),
        session_state,
        active_clients,
        thermal,
        fullscreen: state.vehicle.fullscreen_strategy(),
    })
}

async fn serve_tls_status(State(state): State<Arc<GatewayState>>) -> Json<TlsStatusResponse> {
    let cert_status = state.cert_status.lock().unwrap().clone();
    let configured_subdomain =
        DuckDnsConfig::load(&state.state_dir.join("duckdns.json")).map(|c| c.subdomain);
    Json(TlsStatusResponse {
        cert_status,
        tesla_vip: state.tesla_vip.clone(),
        configured_subdomain,
    })
}

async fn serve_tls_duckdns(
    State(state): State<Arc<GatewayState>>,
    Json(cfg): Json<DuckDnsConfig>,
) -> Json<ApiResult> {
    let (_, fqdn) = match cfg.normalized() {
        Ok(pair) => pair,
        Err(e) => {
            return Json(ApiResult {
                ok: false,
                message: e.to_string(),
            })
        }
    };
    if cfg.token.trim().is_empty() {
        return Json(ApiResult {
            ok: false,
            message: "DuckDNS Token 不能为空".into(),
        });
    }
    if let Err(e) = cfg.save(&state.state_dir.join("duckdns.json")) {
        return Json(ApiResult {
            ok: false,
            message: format!("保存配置失败: {e}"),
        });
    }

    // Immediately map DNS locally to VIP so user can test resolution right away
    configure_openwrt_dns_mapping(&fqdn, &state.tesla_vip);

    {
        *state.cert_status.lock().unwrap() = CertStatus::Issuing {
            domain: fqdn.clone(),
            step: "正在启动 Let's Encrypt DNS-01 流程...".into(),
        };
    }

    let bg = state.clone();
    let fqdn_bg = fqdn.clone();
    tokio::spawn(async move {
        let state_dir = bg.state_dir.clone();
        let res = issue_duckdns_cert(&cfg, &state_dir, |step| {
            *bg.cert_status.lock().unwrap() = CertStatus::Issuing {
                domain: fqdn_bg.clone(),
                step: step.to_string(),
            };
        })
        .await;

        match res {
            Ok((cert_pem, key_pem)) => {
                match bg.hot_tls.reload_from_pem(&cert_pem, &key_pem) {
                    Ok(_) => {
                        *bg.ca_cert_pem.lock().unwrap() = cert_pem;
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        *bg.cert_status.lock().unwrap() = CertStatus::Issued {
                            domain: fqdn_bg.clone(),
                            issued_at_epoch: now,
                        };
                        configure_openwrt_dns_mapping(&fqdn_bg, &bg.tesla_vip);
                        info!(domain = %fqdn_bg, "DuckDNS Let's Encrypt cert live and active");
                    }
                    Err(err) => {
                        error!(%err, "failed to hot-reload newly issued TLS cert");
                        *bg.cert_status.lock().unwrap() = CertStatus::Failed {
                            domain: fqdn_bg,
                            reason: format!("证书热加载失败: {err}"),
                        };
                    }
                }
            }
            Err(err) => {
                error!(%err, domain = %fqdn_bg, "DuckDNS ACME issuance failed");
                *bg.cert_status.lock().unwrap() = CertStatus::Failed {
                    domain: fqdn_bg,
                    reason: err.to_string(),
                };
            }
        }
    });

    Json(ApiResult {
        ok: true,
        message: format!("已开始为 {fqdn} 申请 Let's Encrypt 正式证书（约需 20–30 秒）"),
    })
}

async fn serve_fullscreen_url(
    State(state): State<Arc<GatewayState>>,
    Query(q): Query<FullscreenQuery>,
) -> Json<FullscreenUrlResponse> {
    let strategy = state.vehicle.fullscreen_strategy();
    let redirect_url = state.vehicle.build_fullscreen_url(&q.current_url);
    Json(FullscreenUrlResponse {
        supported: !matches!(strategy, core_traits::FullscreenStrategy::Disabled),
        redirect_url,
        strategy,
    })
}

async fn serve_bt_status(State(state): State<Arc<GatewayState>>) -> Json<BluetoothAdapterStatus> {
    let dbus = state.board.bluetooth_config().dbus_address;
    Json(bluez::get_status(dbus.as_deref()).await)
}

async fn serve_bt_scan(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<ScanBody>,
) -> Json<ApiResult> {
    let dbus = state.board.bluetooth_config().dbus_address;
    match bluez::set_discovery(dbus.as_deref(), body.enable).await {
        Ok(_) => Json(ApiResult {
            ok: true,
            message: if body.enable {
                "Bluetooth discovery started".into()
            } else {
                "Bluetooth discovery stopped".into()
            },
        }),
        Err(e) => Json(ApiResult {
            ok: false,
            message: e.to_string(),
        }),
    }
}

async fn serve_get_prefs(State(state): State<Arc<GatewayState>>) -> Json<UiPrefs> {
    Json(state.prefs.lock().unwrap().clone())
}

async fn serve_set_prefs(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<UpdatePrefsBody>,
) -> Json<UiPrefs> {
    let updated = {
        let mut p = state.prefs.lock().unwrap();
        if let Some(ar) = body.auto_reconnect {
            p.auto_reconnect = ar;
        }
        if let Some(w) = body.width_physical_mm {
            let clamped = w.clamp(120, 420);
            p.width_physical_mm = clamped;
            let _ = state
                .airplay_cmd_tx
                .send(AirPlayControlCommand::UpdatePhysicalWidth { width_mm: clamped });
        }
        p.save(&state.state_dir.join("ui_prefs.json"));
        p.clone()
    };
    info!(
        auto_reconnect = updated.auto_reconnect,
        width_physical_mm = updated.width_physical_mm,
        "updated user preferences"
    );
    Json(updated)
}

async fn serve_bt_pair(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<MacBody>,
) -> Json<ApiResult> {
    let dbus = state.board.bluetooth_config().dbus_address;
    match bluez::pair_and_trust(dbus.as_deref(), &body.address).await {
        Ok(_) => {
            {
                let mut p = state.prefs.lock().unwrap();
                p.last_paired_mac = Some(body.address.to_uppercase());
                p.save(&state.state_dir.join("ui_prefs.json"));
            }
            Json(ApiResult {
                ok: true,
                message: format!("Paired {}", body.address),
            })
        }
        Err(e) => Json(ApiResult {
            ok: false,
            message: e.to_string(),
        }),
    }
}

async fn serve_bt_invite(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<MacBody>,
) -> Json<ApiResult> {
    let dbus = state.board.bluetooth_config().dbus_address;
    let info = state.wifi_info.lock().unwrap().clone();
    let mfi = state.mfi.clone();
    let addr = body.address.clone();
    {
        let mut p = state.prefs.lock().unwrap();
        p.last_paired_mac = Some(addr.to_uppercase());
        p.save(&state.state_dir.join("ui_prefs.json"));
    }

    tokio::spawn(async move {
        if let Err(err) = bluez::invite_iphone(dbus.as_deref(), &addr, info, mfi).await {
            warn!(%addr, %err, "Bluetooth iAP2 invite ended with error");
        }
    });

    Json(ApiResult {
        ok: true,
        message: format!("Invited {} over iAP2 Bluetooth", body.address),
    })
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<GatewayState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

fn pack_codec_config(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(1 + data.len());
    let mut flags: u8 = 0x80;
    if codec == VideoCodec::H265 {
        flags |= 0x02;
    }
    pkt.push(flags);
    pkt.extend_from_slice(data);
    pkt
}

fn pack_video_frame(frame: &airplay_cp::video::EncodedVideoFrame) -> Vec<u8> {
    let mut packet = Vec::with_capacity(9 + frame.payload.len());
    let mut flags: u8 = 0;
    if frame.is_keyframe {
        flags |= 0x01;
    }
    if frame.codec == VideoCodec::H265 {
        flags |= 0x02;
    }
    packet.push(flags);
    packet.extend_from_slice(&frame.timestamp_us.to_le_bytes());
    packet.extend_from_slice(&frame.payload);
    packet
}

async fn handle_socket(socket: WebSocket, state: Arc<GatewayState>) {
    let should_force_kf = {
        let mut coord = state.session.lock().unwrap();
        coord.on_client_connected()
    };
    if should_force_kf {
        let _ = state
            .airplay_cmd_tx
            .send(AirPlayControlCommand::ForceKeyframe);
    }
    info!("browser WebSocket client connected");

    let (mut ws_tx, mut ws_rx) = socket.split();

    let hello = ServerMessage::Hello {
        version: state.version.clone(),
        vehicle_profile: state.vehicle.id().to_string(),
        suppress_virtual_keyboard: state.vehicle.suppress_virtual_keyboard(),
        fullscreen: state.vehicle.fullscreen_strategy(),
    };
    if let Ok(text) = serde_json::to_string(&hello) {
        let _ = ws_tx.send(Message::Text(text.into())).await;
    }

    // Immediately push cached avcC/hvcC config + latest IDR keyframe so newly attached / fullscreen-reloaded
    // browser tabs render CarPlay instantly even when the screen is static!
    let cached_cfg = state.last_codec_config.lock().unwrap().clone();
    let cached_kf = state.last_keyframe.lock().unwrap().clone();
    let mut lag_gate = LagGate::new();
    if let Some((codec, data)) = cached_cfg {
        let _ = ws_tx
            .send(Message::Binary(pack_codec_config(codec, &data).into()))
            .await;
        if let Some(kf) = cached_kf {
            if lag_gate.accept(&kf) {
                let _ = ws_tx
                    .send(Message::Binary(pack_video_frame(&kf).into()))
                    .await;
            }
        }
    }

    let mut video_rx = state.video_tx.subscribe();
    let mut vp_rx = state.video_playback_tx.subscribe();
    let (pong_tx, mut pong_rx) = mpsc::channel::<()>(8);
    let state_for_send = state.clone();

    let send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(()) = pong_rx.recv() => {
                    if let Ok(text) = serde_json::to_string(&ServerMessage::Pong) {
                        if ws_tx.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                }
                vp_res = vp_rx.recv() => {
                    match vp_res {
                        Ok(cmd) => {
                            if let Ok(text) = serde_json::to_string(&ServerMessage::VideoPlayback(cmd)) {
                                if ws_tx.send(Message::Text(text.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                v_res = video_rx.recv() => {
                    match v_res {
                        Ok(VideoBroadcast::Config { codec, codec_data }) => {
                            *state_for_send.last_codec_config.lock().unwrap() =
                                Some((codec, codec_data.clone()));
                            let pkt = pack_codec_config(codec, &codec_data);
                            if ws_tx.send(Message::Binary(pkt.into())).await.is_err() {
                                break;
                            }
                        }
                        Ok(VideoBroadcast::Frame(frame)) => {
                            if frame.is_keyframe {
                                *state_for_send.last_keyframe.lock().unwrap() = Some(frame.clone());
                            }
                            if !lag_gate.accept(&frame) {
                                continue;
                            }
                            let packet = pack_video_frame(&frame);
                            if ws_tx.send(Message::Binary(packet.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "WebSocket client lagged; engaging LagGate and requesting IDR");
                            lag_gate.request_resync();
                            let _ = state_for_send
                                .airplay_cmd_tx
                                .send(AirPlayControlCommand::ForceKeyframe);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let mut invited_for_socket = false;
    while let Some(Ok(msg)) = ws_rx.next().await {
        if let Message::Text(text) = msg {
            match serde_json::from_str::<ClientMessage>(&text) {
                Ok(ClientMessage::Viewport(vp)) => {
                    let (w, h) = compute_stream_dimensions(vp);
                    info!(?vp, stream_w = w, stream_h = h, "received browser viewport update");
                    *state.last_viewport.lock().unwrap() = Some(vp);
                    {
                        let mut p = state.prefs.lock().unwrap();
                        if p.last_stream_width != Some(w) || p.last_stream_height != Some(h) {
                            p.last_stream_width = Some(w);
                            p.last_stream_height = Some(h);
                            p.save(&state.state_dir.join("ui_prefs.json"));
                        }
                    }
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::UpdateDisplaySize { width: w, height: h });

                    // Only trigger page-gated auto-invite AFTER we have applied the browser's real
                    // viewport aspect ratio so iPhone /info never defaults to 1280x720 (16:9)!
                    if !invited_for_socket {
                        invited_for_socket = true;
                        if !state.airplay_connected.load(Ordering::Relaxed) {
                            if let Some(tx) = state.browser_opened_tx.clone() {
                                tokio::spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                                    let _ = tx.try_send(());
                                });
                            }
                        }
                    }
                }
                Ok(ClientMessage::Touch(ev)) => {
                    let _ = state.airplay_cmd_tx.send(AirPlayControlCommand::Touch(ev));
                }
                Ok(ClientMessage::MultiTouch { contacts }) => {
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::MultiTouch(contacts));
                }
                Ok(ClientMessage::NightMode { night }) => {
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::SetNightMode(night));
                }
                Ok(ClientMessage::RequestKeyframe) => {
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::ForceKeyframe);
                }
                Ok(ClientMessage::FullscreenIntent) => {
                    info!("received Tesla fullscreen redirect intent; holding session alive");
                    let mut coord = state.session.lock().unwrap();
                    coord.on_fullscreen_redirect_intent();
                }
                Ok(ClientMessage::VideoReport(report)) => {
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::VideoPlayerReport(report));
                }
                Ok(ClientMessage::SetVideoAllowed { allowed }) => {
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::SetVideoPlaybackAllowed(allowed));
                }
                Ok(ClientMessage::Ping) => {
                    let _ = pong_tx.try_send(());
                }
                Err(err) => {
                    debug!(%err, "ignored unknown client message");
                }
            }
        }
    }

    send_task.abort();
    {
        let mut coord = state.session.lock().unwrap();
        coord.on_client_disconnected();
    }
    info!("browser WebSocket client disconnected");
}

/// Computes crisp Retina-grade H.264 stream dimensions preserving the browser's exact aspect ratio.
/// Targets ~2.16M pixels (safely within H.264 Level 4.2's 8704-macroblock 60fps ceiling) so even
/// dpr=1.0 browsers (such as Tesla MCU2/MCU3) trigger Apple CarPlay's @2x HiDPI UI rendering.
pub fn compute_stream_dimensions(vp: ViewportSize) -> (u32, u32) {
    let css_w = vp.css_width.max(320) as f32;
    let css_h = vp.css_height.max(240) as f32;
    let aspect = css_w / css_h;

    const TARGET_AREA: f32 = 2_160_000.0;
    const MAX_W: f32 = 1920.0;
    const MAX_H: f32 = 1408.0;

    let mut w = (TARGET_AREA * aspect).sqrt();
    let mut h = (TARGET_AREA / aspect).sqrt();
    let clamp_scale = (MAX_W / w).min(MAX_H / h).min(1.0);
    w *= clamp_scale;
    h *= clamp_scale;

    let w_aligned = ((w.round() as u32) & !7).clamp(640, 1920);
    let h_aligned = ((h.round() as u32) & !7).clamp(480, 1408);
    (w_aligned, h_aligned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_retina_stream_dimensions_preserving_aspect_ratio() {
        // Tesla fullscreen 16:9 -> exact 1920x1080
        let (w1, h1) = compute_stream_dimensions(ViewportSize {
            css_width: 1920,
            css_height: 1080,
            device_pixel_ratio: 1.0,
            screen_width: 1920,
            screen_height: 1080,
        });
        assert_eq!((w1, h1), (1920, 1080));

        // Near-square dpr=1.0 viewport scales up to crisp HiDPI (>160 PPI at 240mm) within H.264 L4.2
        let (w2, h2) = compute_stream_dimensions(ViewportSize {
            css_width: 1024,
            css_height: 932,
            device_pixel_ratio: 1.0,
            screen_width: 2560,
            screen_height: 1440,
        });
        assert_eq!((w2, h2), (1536, 1400));
        assert!((w2 / 16) * (h2 / 16) <= 8704);
    }
}
