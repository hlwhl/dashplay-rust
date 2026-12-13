use crate::crypto::{hkdf_sha512, ControlCipher};
use crate::hid::{self, MultiTouchContact, TouchContact, TouchEvent, TouchPhase};
use crate::info_plist::{
    build_info_plist, decode_bplist, encode_bplist, force_keyframe_command, hid_report_command,
    night_mode_command, AirPlayServerConfig, STREAM_TYPE_MAIN_SCREEN,
};
use crate::ntp::NtpClockServer;
use crate::pairing::{handle_auth_setup, AirPlayIdentity, PairSetup, PairVerify, PairingStore};
use crate::rtsp::{build_rtsp_response, RtspRequest};
use crate::screen_stream::{ScreenStreamServer, VideoBroadcast};
use crate::video_playback::{
    build_error_response, build_playback_info_response, build_playback_state_event,
    build_set_video_playback_allowed, extract_seconds, parse_insert_play_queue_item,
    unpack_stream130_command, VideoPlaybackCommand, VideoPlaybackState, VideoPlayerReport,
    STREAM_TYPE_VIDEO_PLAYBACK, VIDEO_PLAYBACK_CLIENT_UUID,
};
use core_traits::MfiProvider;
use plist::{Dictionary, Value};
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, Mutex};
use tracing::{debug, info, trace, warn};

const CT_PLIST: &str = "application/x-apple-binary-plist";
const CT_PAIRING: &str = "application/pairing+tlv8";
const CT_OCTET: &str = "application/octet-stream";

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(13001);

/// Control commands pushed from the web gateway into the active AirPlay CarPlay session.
#[derive(Debug, Clone)]
pub enum AirPlayControlCommand {
    ForceKeyframe,
    Disconnect,
    Touch(TouchEvent),
    MultiTouch(Vec<MultiTouchContact>),
    SetNightMode(bool),
    UpdateDisplaySize { width: u32, height: u32 },
    UpdatePhysicalWidth { width_mm: u32 },
    VideoPlayerReport(VideoPlayerReport),
    SetVideoPlaybackAllowed(bool),
}

/// Outbound message on the reverse RTSP event channel (with optional `X-Apple-StreamID` for stream 130).
struct EventChannelMsg {
    stream_id: Option<u64>,
    payload: Value,
}

impl EventChannelMsg {
    fn session(payload: Value) -> Self {
        Self {
            stream_id: None,
            payload,
        }
    }

    fn stream(stream_id: u64, payload: Value) -> Self {
        Self {
            stream_id: Some(stream_id),
            payload,
        }
    }
}

/// Callbacks emitted by the AirPlay TCP `:7000` server to update session state.
#[derive(Debug, Clone)]
pub enum AirPlaySessionEvent {
    Connected { peer: SocketAddr },
    StreamingStarted,
    Disconnected,
}

pub struct AirPlayRuntime {
    pub config: Arc<Mutex<AirPlayServerConfig>>,
    pub identity: AirPlayIdentity,
    pub pairings: PairingStore,
    pub mfi: Arc<dyn MfiProvider>,
    pub video_tx: broadcast::Sender<VideoBroadcast>,
    pub video_playback_tx: broadcast::Sender<VideoPlaybackCommand>,
    pub video_playback_state: Arc<Mutex<VideoPlaybackState>>,
    pub event_tx: broadcast::Sender<AirPlaySessionEvent>,
    pub cmd_tx: broadcast::Sender<AirPlayControlCommand>,
}

/// Starts the TCP `:7000` AirPlay RTSP server.
pub async fn run_airplay_server(bind_addr: SocketAddr, runtime: Arc<AirPlayRuntime>) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    info!(%bind_addr, "AirPlay CarPlay RTSP server listening");
    loop {
        let (stream, peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let rt = runtime.clone();
        tokio::spawn(async move {
            info!(%peer, "AirPlay control connection accepted");
            let _ = rt.event_tx.send(AirPlaySessionEvent::Connected { peer });
            if let Err(err) = handle_control_connection(stream, peer, rt.clone()).await {
                warn!(%peer, %err, "AirPlay control session ended");
            }
            let _ = rt.event_tx.send(AirPlaySessionEvent::Disconnected);
        });
    }
}

struct ActiveSession {
    pair_setup: PairSetup,
    pair_verify: PairVerify,
    cipher: Option<ControlCipher>,
    ntp: Option<NtpClockServer>,
    screen: Option<ScreenStreamServer>,
    video_stream_id: Option<u64>,
    negotiated_width: u32,
    negotiated_height: u32,
    last_modes_body: Vec<u8>,
    keepalive_task: Option<tokio::task::JoinHandle<()>>,
    event_cmd_tx: Option<mpsc::Sender<EventChannelMsg>>,
    event_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        if let Some(t) = self.keepalive_task.take() {
            t.abort();
        }
        if let Some(t) = self.event_task.take() {
            t.abort();
        }
    }
}

fn needs_pairing(method: &str, uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    method == "SETUP"
        || method == "RECORD"
        || (method == "POST" && (lower.ends_with("/command") || lower.ends_with("/feedback")))
}

async fn handle_control_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    rt: Arc<AirPlayRuntime>,
) -> std::io::Result<()> {
    let mut sess = ActiveSession {
        pair_setup: PairSetup::new(rt.identity.clone(), rt.pairings.clone()),
        pair_verify: PairVerify::new(rt.identity.clone(), rt.pairings.clone()),
        cipher: None,
        ntp: None,
        screen: None,
        video_stream_id: None,
        negotiated_width: 1280,
        negotiated_height: 720,
        last_modes_body: Vec::new(),
        keepalive_task: None,
        event_cmd_tx: None,
        event_task: None,
    };

    let mut enc_buf: Vec<u8> = Vec::new();
    let mut plain_buf: Vec<u8> = Vec::new();
    let mut read_buf = [0u8; 16 * 1024];
    let mut cmd_rx = rt.cmd_tx.subscribe();
    let mut first_touch_logged = false;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                if let Ok(cmd) = cmd {
                    match cmd {
                        AirPlayControlCommand::UpdateDisplaySize { width, height } => {
                            let mut cfg = rt.config.lock().await;
                            cfg.width_pixels = width;
                            cfg.height_pixels = height;
                        }
                        AirPlayControlCommand::UpdatePhysicalWidth { width_mm } => {
                            let mut cfg = rt.config.lock().await;
                            cfg.width_physical_mm = width_mm.clamp(120, 420);
                        }
                        AirPlayControlCommand::ForceKeyframe => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let _ = tx.try_send(EventChannelMsg::session(force_keyframe_command()));
                            }
                        }
                        AirPlayControlCommand::Disconnect => {
                            info!(%peer, "closing active AirPlay CarPlay session on Disconnect command");
                            break;
                        }
                        AirPlayControlCommand::SetNightMode(night) => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let _ = tx.try_send(EventChannelMsg::session(night_mode_command(night)));
                            }
                        }
                        AirPlayControlCommand::Touch(ev) => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let x = ev.x_norm.clamp(0.0, 1.0) * (sess.negotiated_width as f32);
                                let y = ev.y_norm.clamp(0.0, 1.0) * (sess.negotiated_height as f32);
                                let down = matches!(ev.phase, TouchPhase::Down | TouchPhase::Move);
                                let contact = TouchContact { slot: 0, x, y, down };
                                let report = hid::encode_touch_report(&[contact]);
                                if !first_touch_logged {
                                    first_touch_logged = true;
                                    info!(x = x.round() as u32, y = y.round() as u32, down, "AirPlay first HID touch report sent");
                                }
                                if let Err(err) = tx.try_send(EventChannelMsg::session(hid_report_command(hid::TOUCH_HID_UID, report))) {
                                    warn!(%err, "failed to enqueue HID touch report to reverse event channel");
                                }
                            }
                        }
                        AirPlayControlCommand::MultiTouch(contacts) => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let mapped: Vec<TouchContact> = contacts
                                    .iter()
                                    .take(2)
                                    .map(|c| TouchContact {
                                        slot: c.slot,
                                        x: c.x_norm.clamp(0.0, 1.0) * (sess.negotiated_width as f32),
                                        y: c.y_norm.clamp(0.0, 1.0) * (sess.negotiated_height as f32),
                                        down: c.down,
                                    })
                                    .collect();
                                let report = hid::encode_touch_report(&mapped);
                                if !first_touch_logged {
                                    first_touch_logged = true;
                                    info!(
                                        fingers = mapped.len(),
                                        neg_w = sess.negotiated_width,
                                        neg_h = sess.negotiated_height,
                                        "AirPlay first HID multi-touch report sent"
                                    );
                                }
                                if let Err(err) = tx.try_send(EventChannelMsg::session(hid_report_command(hid::TOUCH_HID_UID, report))) {
                                    warn!(%err, "failed to enqueue HID multi-touch report to reverse event channel");
                                }
                            }
                        }
                        AirPlayControlCommand::VideoPlayerReport(report) => {
                            let (st_snapshot, stream_id) = {
                                let mut st = rt.video_playback_state.lock().await;
                                st.apply_report(&report);
                                (st.clone(), sess.video_stream_id.or(st.stream_id))
                            };
                            if let (Some(tx), Some(sid)) = (&sess.event_cmd_tx, stream_id) {
                                let ev_plist = build_playback_state_event(
                                    &st_snapshot,
                                    &report.state,
                                    report.reason.as_deref(),
                                );
                                let _ = tx.try_send(EventChannelMsg::stream(sid, ev_plist));
                            }
                        }
                        AirPlayControlCommand::SetVideoPlaybackAllowed(allowed) => {
                            {
                                let mut st = rt.video_playback_state.lock().await;
                                st.allowed = allowed;
                            }
                            if let Some(tx) = &sess.event_cmd_tx {
                                info!(allowed, "sending setVideoPlaybackAllowed to iPhone");
                                let _ = tx.try_send(EventChannelMsg::session(
                                    build_set_video_playback_allowed(allowed),
                                ));
                            }
                        }
                    }
                }
            }
            read_res = stream.read(&mut read_buf) => {
                let n = read_res?;
                if n == 0 {
                    break;
                }
                if let Some(cipher) = sess.cipher.as_mut() {
                    enc_buf.extend_from_slice(&read_buf[..n]);
                    let (decrypted, rest) = cipher
                        .decrypt(&enc_buf)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    enc_buf = rest;
                    plain_buf.extend_from_slice(&decrypted);
                } else {
                    plain_buf.extend_from_slice(&read_buf[..n]);
                }

                let (requests, rest) = RtspRequest::parse_all(&plain_buf);
                plain_buf = rest;

                for req in requests {
                    let wire = dispatch_request(&req, peer, &mut sess, &rt).await;
                    if let Some(cipher) = sess.cipher.as_mut() {
                        let encrypted = cipher.encrypt(&wire);
                        stream.write_all(&encrypted).await?;
                    } else {
                        stream.write_all(&wire).await?;
                        if let Some(keys) = sess.pair_verify.control_keys {
                            sess.cipher = Some(ControlCipher::new(keys.read_key, keys.write_key));
                            info!(%peer, "AirPlay control encryption enabled");
                        }
                    }
                }
                stream.flush().await?;
            }
        }
    }
    Ok(())
}

async fn dispatch_request(
    req: &RtspRequest,
    peer: SocketAddr,
    sess: &mut ActiveSession,
    rt: &Arc<AirPlayRuntime>,
) -> Vec<u8> {
    if !sess.pair_verify.is_verified && needs_pairing(&req.method, &req.uri) {
        warn!(method = %req.method, uri = %req.uri, "rejected request before pair-verify");
        return build_rtsp_response(req, 470, None, &[]);
    }

    let path = req.uri.to_ascii_lowercase();
    if path.ends_with("/feedback") {
        trace!(method = %req.method, uri = %req.uri, body = req.body.len(), "AirPlay RTSP rx");
    } else {
        debug!(method = %req.method, uri = %req.uri, body = req.body.len(), "AirPlay RTSP rx");
    }

    match req.method.as_str() {
        "RECORD" => {
            let _ = rt.event_tx.send(AirPlaySessionEvent::StreamingStarted);
            build_rtsp_response(req, 200, None, &[])
        }
        "TEARDOWN" => {
            if let Ok(Value::Dictionary(dict)) = decode_bplist(&req.body) {
                if let Some(Value::Array(streams)) = dict.get("streams") {
                    for s in streams {
                        let stype = s
                            .as_dictionary()
                            .and_then(|d| d.get("type"))
                            .and_then(|v| v.as_signed_integer())
                            .unwrap_or(-1);
                        if stype == STREAM_TYPE_MAIN_SCREEN {
                            sess.screen = None;
                        } else if stype == STREAM_TYPE_VIDEO_PLAYBACK {
                            sess.video_stream_id = None;
                            let _ = rt.video_playback_tx.send(VideoPlaybackCommand::Stop);
                        }
                    }
                    return build_rtsp_response(req, 200, None, &[]);
                }
            }
            sess.screen = None;
            sess.video_stream_id = None;
            let _ = rt.video_playback_tx.send(VideoPlaybackCommand::Stop);
            build_rtsp_response(req, 200, None, &[])
        }
        "SETUP" => handle_setup(req, peer, sess, rt).await,
        _ if path.ends_with("/pair-setup") => {
            let body = sess.pair_setup.handle(&req.body);
            build_rtsp_response(req, 200, Some(CT_PAIRING), &body)
        }
        _ if path.ends_with("/pair-verify") => {
            let body = sess.pair_verify.handle(&req.body);
            build_rtsp_response(req, 200, Some(CT_PAIRING), &body)
        }
        _ if path.ends_with("/auth-setup") => match handle_auth_setup(&req.body, rt.mfi.as_ref()) {
            Some(body) => build_rtsp_response(req, 200, Some(CT_OCTET), &body),
            None => build_rtsp_response(req, 400, None, &[]),
        },
        _ if path.ends_with("/info") => {
            let cfg = rt.config.lock().await.clone();
            sess.negotiated_width = cfg.width_pixels;
            sess.negotiated_height = cfg.height_pixels;
            info!(
                width = cfg.width_pixels,
                height = cfg.height_pixels,
                width_mm = cfg.width_physical_mm,
                "AirPlay GET /info served"
            );
            let plist_val = build_info_plist(&cfg);
            let body = encode_bplist(&plist_val);
            build_rtsp_response(req, 200, Some(CT_PLIST), &body)
        }
        _ if req.method == "POST" && path.ends_with("/command") => {
            handle_post_command(req, sess, rt).await
        }
        _ => build_rtsp_response(req, 200, None, &[]),
    }
}

async fn handle_setup(
    req: &RtspRequest,
    peer: SocketAddr,
    sess: &mut ActiveSession,
    rt: &Arc<AirPlayRuntime>,
) -> Vec<u8> {
    let Ok(Value::Dictionary(dict)) = decode_bplist(&req.body) else {
        return build_rtsp_response(req, 400, None, &[]);
    };

    // Case 2: Stream SETUP (`streams` array)
    if let Some(Value::Array(streams)) = dict.get("streams") {
        let mut resp_streams = Vec::new();
        for entry in streams {
            let Value::Dictionary(sdict) = entry else {
                continue;
            };
            let stype = sdict
                .get("type")
                .and_then(|v| v.as_signed_integer())
                .unwrap_or(-1);
            if stype == STREAM_TYPE_MAIN_SCREEN {
                if let Some(shared) = sess.pair_verify.shared_secret {
                    let conn_id = sdict
                        .get("streamConnectionID")
                        .and_then(|v| v.as_unsigned_integer().or_else(|| v.as_signed_integer().map(|i| i as u64)))
                        .unwrap_or(0);
                    let salt = format!("DataStream-Salt{conn_id}");
                    let key = hkdf_sha512(&shared, salt.as_bytes(), b"DataStream-Output-Encryption-Key");
                    if let Ok(screen) = ScreenStreamServer::start(key, rt.video_tx.clone()).await {
                        let port = screen.local_port;
                        sess.screen = Some(screen);
                        let mut out_s = Dictionary::new();
                        out_s.insert("type".into(), Value::Integer(STREAM_TYPE_MAIN_SCREEN.into()));
                        out_s.insert("dataPort".into(), Value::Integer((port as i64).into()));
                        resp_streams.push(Value::Dictionary(out_s));
                        info!(data_port = port, conn_id, "AirPlay main screen stream ready");
                    }
                }
            } else if stype == STREAM_TYPE_VIDEO_PLAYBACK {
                let client_type_uuid = sdict
                    .get("clientTypeUUID")
                    .and_then(|v| v.as_string())
                    .unwrap_or("");
                let client_uuid = sdict
                    .get("clientUUID")
                    .and_then(|v| v.as_string())
                    .unwrap_or("");
                let stream_id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
                let is_video_rc = client_type_uuid.eq_ignore_ascii_case(VIDEO_PLAYBACK_CLIENT_UUID);
                if is_video_rc {
                    sess.video_stream_id = Some(stream_id);
                    let mut st = rt.video_playback_state.lock().await;
                    st.stream_id = Some(stream_id);
                }
                let mut out_s = Dictionary::new();
                out_s.insert(
                    "type".into(),
                    Value::Integer(STREAM_TYPE_VIDEO_PLAYBACK.into()),
                );
                out_s.insert("streamID".into(), Value::Integer((stream_id as i64).into()));
                resp_streams.push(Value::Dictionary(out_s));
                info!(
                    stream_id,
                    is_video_rc,
                    client_type_uuid,
                    client_uuid,
                    "AirPlay stream type 130 ready"
                );
            }
        }
        let mut resp = Dictionary::new();
        resp.insert("streams".into(), Value::Array(resp_streams));
        let body = encode_bplist(&Value::Dictionary(resp));
        return build_rtsp_response(req, 200, Some(CT_PLIST), &body);
    }

    // Case 1: Initial Session SETUP
    let peer_timing_port = dict
        .get("timingPort")
        .and_then(|v| v.as_unsigned_integer())
        .unwrap_or(0) as u16;
    let timing_dest = if peer_timing_port > 0 {
        Some(SocketAddr::new(peer.ip(), peer_timing_port))
    } else {
        None
    };

    let timing_port = match NtpClockServer::start(timing_dest).await {
        Ok(ntp) => {
            let p = ntp.local_port;
            sess.ntp = Some(ntp);
            p
        }
        Err(_) => 0,
    };

    let (event_port, event_cmd_tx, event_task) = start_event_channel(sess.pair_verify.shared_secret).await;
    sess.event_cmd_tx = Some(event_cmd_tx);
    sess.event_task = Some(event_task);

    let mut resp = Dictionary::new();
    resp.insert("timingPort".into(), Value::Integer((timing_port as i64).into()));
    resp.insert("eventPort".into(), Value::Integer((event_port as i64).into()));

    if dict.get("keepAliveLowPower").and_then(|v| v.as_boolean()).unwrap_or(false) {
        if let Ok(std_sock) = StdUdpSocket::bind("0.0.0.0:0") {
            let ka_port = std_sock.local_addr().map(|a| a.port()).unwrap_or(0);
            let _ = std_sock.set_nonblocking(true);
            if let Ok(udp) = UdpSocket::from_std(std_sock) {
                sess.keepalive_task = Some(tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    while udp.recv_from(&mut buf).await.is_ok() {}
                }));
                resp.insert("keepAlivePort".into(), Value::Integer((ka_port as i64).into()));
            }
        }
    }

    let cfg = rt.config.lock().await;
    let proposed: Vec<String> = dict
        .get("features")
        .or_else(|| dict.get("proposedFeatures"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_string().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let setup_keys: Vec<&str> = dict.keys().map(|k| k.as_str()).collect();
    let os_ver = dict.get("osVersion").and_then(|v| v.as_string()).unwrap_or("-");
    let os_build = dict.get("osBuildVersion").and_then(|v| v.as_string()).unwrap_or("-");
    let model = dict.get("model").and_then(|v| v.as_string()).unwrap_or("-");
    info!(os_ver, os_build, model, ?setup_keys, ?proposed, "AirPlay initial SETUP received");

    let mut features = vec![
        Value::String("iAPChannel".into()),
        Value::String("viewAreas".into()),
    ];
    if cfg.hevc {
        features.push(Value::String("hevc".into()));
    }
    // CRITICAL: Only echo `videoPlayback` when the iPhone actually proposed it; echoing unproposed
    // causes older iOS Activate to fail with -6735.
    if cfg.video_playback && proposed.iter().any(|f| f == "videoPlayback") {
        info!("negotiated CarPlay videoPlayback feature with iPhone!");
        features.push(Value::String("videoPlayback".into()));
    }
    resp.insert("enabledFeatures".into(), Value::Array(features));

    let body = encode_bplist(&Value::Dictionary(resp));
    build_rtsp_response(req, 200, Some(CT_PLIST), &body)
}

async fn handle_post_command(
    req: &RtspRequest,
    sess: &mut ActiveSession,
    rt: &Arc<AirPlayRuntime>,
) -> Vec<u8> {
    let Ok(Value::Dictionary(dict)) = decode_bplist(&req.body) else {
        let sid = req.headers.get("x-apple-streamid").map(|s| s.as_str()).unwrap_or("-");
        let ct = req.headers.get("content-type").map(|s| s.as_str()).unwrap_or("-");
        if let Some((bplist_slice, tail_slice)) = extract_opack_bplist(&req.body) {
            match decode_bplist(bplist_slice) {
                Ok(embedded) => {
                    info!(
                        stream_id = sid,
                        bplist_len = bplist_slice.len(),
                        tail_hex = %hex::encode(tail_slice),
                        embedded = ?embedded,
                        "AirPlay POST /command (OPACK-wrapped bplist)"
                    );
                }
                Err(err) => {
                    info!(
                        stream_id = sid,
                        content_type = ct,
                        %err,
                        bplist_len = bplist_slice.len(),
                        "AirPlay POST /command (OPACK bplist decode failed)"
                    );
                }
            }
        } else {
            let preview_len = req.body.len().min(256);
            let ascii: String = req.body[..preview_len]
                .iter()
                .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
                .collect();
            info!(
                stream_id = sid,
                content_type = ct,
                len = req.body.len(),
                ascii = %ascii,
                hex = %hex::encode(&req.body[..preview_len]),
                "AirPlay POST /command (OPACK raw)"
            );
        }
        return build_rtsp_response(req, 200, None, &[]);
    };

    let stream_id_hdr = req
        .headers
        .get("x-apple-streamid")
        .and_then(|s| s.parse::<u64>().ok());

    let is_stream130 = stream_id_hdr.is_some()
        || (sess.video_stream_id.is_some()
            && dict
                .get("params")
                .and_then(|v| v.as_dictionary())
                .and_then(|p| p.get("data"))
                .is_some());

    if is_stream130 {
        if let Some((msg_id, inner)) = unpack_stream130_command(&dict) {
            let inner_type = inner
                .get("type")
                .and_then(|v| v.as_string())
                .unwrap_or("unknown");
            let inner_keys: Vec<&str> = inner.keys().map(|k| k.as_str()).collect();
            info!(
                stream_id = ?stream_id_hdr,
                inner_type,
                ?inner_keys,
                "CarPlay Video stream-130 command"
            );

            match inner_type {
                "insertPlayQueueItem" => {
                    if let Some(cmd) = parse_insert_play_queue_item(&inner) {
                        if let VideoPlaybackCommand::InsertItem {
                            ref uuid,
                            ref url,
                            start_position,
                            is_tls_enabled,
                            audio_only,
                            ..
                        } = cmd
                        {
                            info!(
                                %uuid,
                                %url,
                                start_position,
                                is_tls_enabled,
                                audio_only,
                                "CarPlay Video insertPlayQueueItem"
                            );
                            let mut st = rt.video_playback_state.lock().await;
                            st.item_uuid = uuid.clone();
                            st.url = url.clone();
                            st.position = start_position;
                            st.state = "loading".to_string();
                            st.ready_to_play = false;
                        }
                        let _ = rt.video_playback_tx.send(cmd);
                    } else {
                        warn!("insertPlayQueueItem missing item/Content-Location");
                    }
                    return build_rtsp_response(req, 200, None, &[]);
                }
                "removePlayQueueItem" => {
                    let uuid = inner
                        .get("item")
                        .and_then(|v| v.as_dictionary())
                        .and_then(|d| d.get("uuid"))
                        .or_else(|| inner.get("uuid"))
                        .and_then(|v| v.as_string())
                        .unwrap_or("")
                        .to_string();
                    let _ = rt
                        .video_playback_tx
                        .send(VideoPlaybackCommand::RemoveItem { uuid });
                    return build_rtsp_response(req, 200, None, &[]);
                }
                "setRate" => {
                    let rate = inner
                        .get("rate")
                        .or_else(|| inner.get("value"))
                        .and_then(extract_seconds)
                        .unwrap_or(1.0);
                    {
                        let mut st = rt.video_playback_state.lock().await;
                        st.rate = rate;
                        st.state = if rate > 0.0 { "playing" } else { "paused" }.to_string();
                    }
                    let _ = rt
                        .video_playback_tx
                        .send(VideoPlaybackCommand::SetRate { rate });
                    return build_rtsp_response(req, 200, None, &[]);
                }
                "seek" => {
                    let position = inner
                        .get("position")
                        .or_else(|| inner.get("time"))
                        .and_then(extract_seconds)
                        .unwrap_or(0.0);
                    {
                        let mut st = rt.video_playback_state.lock().await;
                        st.position = position;
                    }
                    let _ = rt
                        .video_playback_tx
                        .send(VideoPlaybackCommand::Seek { position });
                    return build_rtsp_response(req, 200, None, &[]);
                }
                "stop" => {
                    {
                        let mut st = rt.video_playback_state.lock().await;
                        st.state = "stopped".to_string();
                        st.rate = 0.0;
                    }
                    let _ = rt.video_playback_tx.send(VideoPlaybackCommand::Stop);
                    return build_rtsp_response(req, 200, None, &[]);
                }
                "playbackInfo" => {
                    let st = rt.video_playback_state.lock().await.clone();
                    let reply = build_playback_info_response(msg_id.as_deref(), &st);
                    let body = encode_bplist(&reply);
                    return build_rtsp_response(req, 200, Some(CT_PLIST), &body);
                }
                "streamingKey" | "authorizeItem" => {
                    warn!(
                        inner_type,
                        "DRM FairPlay content is unsupported on non-Apple receivers; returning fast error"
                    );
                    let reply = build_error_response(msg_id.as_deref(), "NSOSStatusErrorDomain", -6709);
                    let body = encode_bplist(&reply);
                    return build_rtsp_response(req, 200, Some(CT_PLIST), &body);
                }
                _ => {
                    return build_rtsp_response(req, 200, None, &[]);
                }
            }
        }
    }

    let cmd_type = dict
        .get("type")
        .and_then(|v| v.as_string())
        .unwrap_or("unknown");
    if cmd_type == "modesChanged" {
        if sess.last_modes_body != req.body {
            sess.last_modes_body = req.body.clone();
            info!(cmd_type, payload = ?dict, "AirPlay iPhone modesChanged (updated)");
        } else {
            debug!(cmd_type, "AirPlay iPhone POST /command");
        }
    } else {
        info!(cmd_type, payload = ?dict, "AirPlay iPhone POST /command");
    }
    if cmd_type == "changeVideoPlaybackToAudioOnly" {
        let _ = rt
            .video_playback_tx
            .send(VideoPlaybackCommand::AudioOnly { enabled: true });
    }
    build_rtsp_response(req, 200, None, &[])
}

/// Extracts an exact `bplist00` slice inside an Apple OPACK `data` field (`0x91 <u8 len>` or `0x92 <u16 le len>`).
fn extract_opack_bplist(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let pos = body.windows(8).position(|w| w == b"bplist00")?;
    if pos >= 2 && body[pos - 2] == 0x91 {
        let len = body[pos - 1] as usize;
        if pos + len <= body.len() {
            return Some((&body[pos..pos + len], &body[pos + len..]));
        }
    }
    if pos >= 3 && body[pos - 3] == 0x92 {
        let len = u16::from_le_bytes([body[pos - 2], body[pos - 1]]) as usize;
        if pos + len <= body.len() {
            return Some((&body[pos..pos + len], &body[pos + len..]));
        }
    }
    if pos >= 5 && body[pos - 5] == 0x93 {
        let len = u32::from_le_bytes([body[pos - 4], body[pos - 3], body[pos - 2], body[pos - 1]]) as usize;
        if pos + len <= body.len() {
            return Some((&body[pos..pos + len], &body[pos + len..]));
        }
    }
    Some((&body[pos..], &[]))
}

async fn start_event_channel(
    shared_secret: Option<[u8; 32]>,
) -> (u16, mpsc::Sender<EventChannelMsg>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<EventChannelMsg>(64);
    let listener = TcpListener::bind("0.0.0.0:0")
        .await
        .expect("bind event port");
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);

    let task = tokio::spawn(async move {
        let Some(shared) = shared_secret else {
            return;
        };
        let Ok((mut stream, peer)) = listener.accept().await else {
            return;
        };
        let _ = stream.set_nodelay(true);
        info!(%peer, port, "AirPlay reverse event channel connected");

        let write_key = hkdf_sha512(&shared, b"Events-Salt", b"Events-Write-Encryption-Key");
        let read_key = hkdf_sha512(&shared, b"Events-Salt", b"Events-Read-Encryption-Key");
        let mut cipher = ControlCipher::new(read_key, write_key);
        let mut cseq: u32 = 0;
        let mut enc_buf = Vec::new();
        let mut plain_buf = Vec::new();
        let mut read_buf = [0u8; 8192];

        loop {
            tokio::select! {
                Some(ev_msg) = rx.recv() => {
                    cseq += 1;
                    let body = encode_bplist(&ev_msg.payload);
                    let stream_hdr = match ev_msg.stream_id {
                        Some(sid) => format!("X-Apple-StreamID: {sid}\r\n"),
                        None => String::new(),
                    };
                    let head = format!(
                        "POST /command RTSP/1.0\r\nContent-Type: {CT_PLIST}\r\n{stream_hdr}Content-Length: {}\r\nCSeq: {cseq}\r\n\r\n",
                        body.len()
                    );
                    let mut wire = head.into_bytes();
                    wire.extend_from_slice(&body);
                    let encrypted = cipher.encrypt(&wire);
                    if let Err(err) = stream.write_all(&encrypted).await {
                        warn!(%err, "AirPlay reverse event channel write failed");
                        break;
                    }
                    if let Err(err) = stream.flush().await {
                        warn!(%err, "AirPlay reverse event channel flush failed");
                        break;
                    }
                }
                res = stream.read(&mut read_buf) => {
                    match res {
                        Ok(0) => {
                            warn!("AirPlay reverse event channel closed by peer (EOF)");
                            break;
                        }
                        Err(err) => {
                            warn!(%err, "AirPlay reverse event channel read error");
                            break;
                        }
                        Ok(n) => {
                            enc_buf.extend_from_slice(&read_buf[..n]);
                            match cipher.decrypt(&enc_buf) {
                                Ok((dec, rest)) => {
                                    enc_buf = rest;
                                    plain_buf.extend_from_slice(&dec);
                                    let (msgs, tail) = RtspRequest::parse_all(&plain_buf);
                                    plain_buf = tail;
                                    for msg in msgs {
                                        if msg.method.starts_with("RTSP/") || msg.method.starts_with("HTTP/") {
                                            trace!(method = %msg.method, uri = %msg.uri, body_len = msg.body.len(), "AirPlay reverse event response");
                                            continue;
                                        }
                                        info!(method = %msg.method, uri = %msg.uri, body_len = msg.body.len(), "AirPlay reverse event request");
                                        let resp = build_rtsp_response(&msg, 200, None, &[]);
                                        let enc = cipher.encrypt(&resp);
                                        let _ = stream.write_all(&enc).await;
                                        let _ = stream.flush().await;
                                    }
                                }
                                Err(err) => {
                                    warn!(%err, "AirPlay reverse event channel decrypt failed");
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    (port, tx, task)
}
