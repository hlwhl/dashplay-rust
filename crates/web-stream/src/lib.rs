pub mod tls;

use airplay_cp::hid::TouchEvent;
use airplay_cp::screen_stream::VideoBroadcast;
use airplay_cp::server::AirPlayControlCommand;
use airplay_cp::session::SessionCoordinator;
use airplay_cp::video::{LagGate, VideoCodec};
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
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLE_CSS: &str = include_str!("../web/style.css");

/// Shared runtime state passed into both HTTP (:18080) and HTTPS (:18443) axum servers.
pub struct GatewayState {
    pub version: String,
    pub vehicle: Arc<dyn VehicleProfile>,
    pub board: Arc<dyn BoardHal>,
    pub mfi: Arc<dyn MfiProvider>,
    pub session: Mutex<SessionCoordinator>,
    pub last_thermal: Mutex<ThermalStatus>,
    pub last_viewport: Mutex<Option<ViewportSize>>,
    pub last_codec_config: Mutex<Option<(VideoCodec, bytes::Bytes)>>,
    pub ca_cert_pem: Vec<u8>,
    pub wifi_info: Mutex<WirelessCarPlayInfo>,
    /// Zero-copy broadcast channel of codec configs & H.264/H.265 frames.
    pub video_tx: broadcast::Sender<VideoBroadcast>,
    /// Upstream control signals wired straight into `airplay-cp` server.
    pub airplay_cmd_tx: broadcast::Sender<AirPlayControlCommand>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Viewport(ViewportSize),
    Touch(TouchEvent),
    NightMode { night: bool },
    FullscreenIntent,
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

pub fn build_router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_js))
        .route("/style.css", get(serve_css))
        .route("/status.json", get(serve_status))
        .route("/api/ca.crt", get(serve_ca_cert))
        .route("/api/fullscreen-url", get(serve_fullscreen_url))
        .route("/api/bluetooth/status", get(serve_bt_status))
        .route("/api/bluetooth/scan", post(serve_bt_scan))
        .route("/api/bluetooth/pair", post(serve_bt_pair))
        .route("/api/bluetooth/invite", post(serve_bt_invite))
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
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"dashplay-rust-ca.crt\"",
            ),
        ],
        state.ca_cert_pem.clone(),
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

async fn serve_bt_pair(
    State(state): State<Arc<GatewayState>>,
    Json(body): Json<MacBody>,
) -> Json<ApiResult> {
    let dbus = state.board.bluetooth_config().dbus_address;
    match bluez::pair_and_trust(dbus.as_deref(), &body.address).await {
        Ok(_) => Json(ApiResult {
            ok: true,
            message: format!("Paired {}", body.address),
        }),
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
    // Wire header: bit7=1 indicates CodecConfig packet (avcC/hvcC), bit1=is_h265
    let mut pkt = Vec::with_capacity(1 + data.len());
    let mut flags: u8 = 0x80;
    if codec == VideoCodec::H265 {
        flags |= 0x02;
    }
    pkt.push(flags);
    pkt.extend_from_slice(data);
    pkt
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

    // Immediately push cached avcC/hvcC config if a stream is already active (critical for instant resume after Tesla fullscreen redirect!)
    let cached_cfg = state.last_codec_config.lock().unwrap().clone();
    if let Some((codec, data)) = cached_cfg {
        let _ = ws_tx
            .send(Message::Binary(pack_codec_config(codec, &data).into()))
            .await;
    }

    let mut video_rx = state.video_tx.subscribe();
    let mut lag_gate = LagGate::new();
    let state_for_send = state.clone();

    let send_task = tokio::spawn(async move {
        loop {
            match video_rx.recv().await {
                Ok(VideoBroadcast::Config { codec, codec_data }) => {
                    *state_for_send.last_codec_config.lock().unwrap() =
                        Some((codec, codec_data.clone()));
                    let pkt = pack_codec_config(codec, &codec_data);
                    if ws_tx.send(Message::Binary(pkt.into())).await.is_err() {
                        break;
                    }
                }
                Ok(VideoBroadcast::Frame(frame)) => {
                    if !lag_gate.accept(&frame) {
                        continue;
                    }
                    // Wire header: bit7=0 (video frame), bit0=is_keyframe, bit1=is_h265 + 8-byte LE ts + Annex-B bytes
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
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        if let Message::Text(text) = msg {
            match serde_json::from_str::<ClientMessage>(&text) {
                Ok(ClientMessage::Viewport(vp)) => {
                    debug!(?vp, "received browser viewport update");
                    *state.last_viewport.lock().unwrap() = Some(vp);
                }
                Ok(ClientMessage::Touch(ev)) => {
                    let _ = state.airplay_cmd_tx.send(AirPlayControlCommand::Touch(ev));
                }
                Ok(ClientMessage::NightMode { night }) => {
                    let _ = state
                        .airplay_cmd_tx
                        .send(AirPlayControlCommand::SetNightMode(night));
                }
                Ok(ClientMessage::FullscreenIntent) => {
                    info!("received Tesla fullscreen redirect intent; holding session alive");
                    let mut coord = state.session.lock().unwrap();
                    coord.on_fullscreen_redirect_intent();
                }
                Ok(ClientMessage::Ping) => {}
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
