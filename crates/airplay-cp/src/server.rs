use crate::crypto::{hkdf_sha512, ControlCipher};
use crate::hid::{self, TouchContact, TouchEvent, TouchPhase};
use crate::info_plist::{
    build_info_plist, decode_bplist, encode_bplist, force_keyframe_command, hid_report_command,
    night_mode_command, AirPlayServerConfig, STREAM_TYPE_MAIN_SCREEN,
};
use crate::ntp::NtpClockServer;
use crate::pairing::{handle_auth_setup, AirPlayIdentity, PairSetup, PairVerify, PairingStore};
use crate::rtsp::{build_rtsp_response, RtspRequest};
use crate::screen_stream::{ScreenStreamServer, VideoBroadcast};
use core_traits::MfiProvider;
use plist::{Dictionary, Value};
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{broadcast, mpsc, Mutex};
use tracing::{debug, info, warn};

const CT_PLIST: &str = "application/x-apple-binary-plist";
const CT_PAIRING: &str = "application/pairing+tlv8";
const CT_OCTET: &str = "application/octet-stream";

/// Control commands pushed from the web gateway into the active AirPlay CarPlay session.
#[derive(Debug, Clone)]
pub enum AirPlayControlCommand {
    ForceKeyframe,
    Touch(TouchEvent),
    SetNightMode(bool),
    UpdateDisplaySize { width: u32, height: u32 },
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
    keepalive_task: Option<tokio::task::JoinHandle<()>>,
    event_cmd_tx: Option<mpsc::Sender<Value>>,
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
                        AirPlayControlCommand::ForceKeyframe => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let _ = tx.try_send(force_keyframe_command());
                            }
                        }
                        AirPlayControlCommand::SetNightMode(night) => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let _ = tx.try_send(night_mode_command(night));
                            }
                        }
                        AirPlayControlCommand::Touch(ev) => {
                            if let Some(tx) = &sess.event_cmd_tx {
                                let cfg = rt.config.lock().await;
                                let x = ev.x_norm.clamp(0.0, 1.0) * (cfg.width_pixels as f32);
                                let y = ev.y_norm.clamp(0.0, 1.0) * (cfg.height_pixels as f32);
                                let down = matches!(ev.phase, TouchPhase::Down | TouchPhase::Move);
                                let contact = TouchContact { x, y, down };
                                let report = hid::encode_touch_report(&[contact]);
                                if !first_touch_logged {
                                    first_touch_logged = true;
                                    info!(x = x.round() as u32, y = y.round() as u32, down, "AirPlay first HID touch report sent");
                                }
                                let _ = tx.try_send(hid_report_command(hid::TOUCH_HID_UID, report));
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
    debug!(method = %req.method, uri = %req.uri, body = req.body.len(), "AirPlay RTSP rx");

    match req.method.as_str() {
        "RECORD" => {
            let _ = rt.event_tx.send(AirPlaySessionEvent::StreamingStarted);
            build_rtsp_response(req, 200, None, &[])
        }
        "TEARDOWN" => {
            sess.screen = None;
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
            let plist_val = build_info_plist(&cfg);
            let body = encode_bplist(&plist_val);
            build_rtsp_response(req, 200, Some(CT_PLIST), &body)
        }
        _ if req.method == "POST" && path.ends_with("/command") => {
            if let Ok(Value::Dictionary(dict)) = decode_bplist(&req.body) {
                let cmd_type = dict.get("type").and_then(|v| v.as_string()).unwrap_or("unknown");
                info!(cmd_type, "AirPlay iPhone POST /command");
            }
            build_rtsp_response(req, 200, None, &[])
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
    let mut features = vec![
        Value::String("iAPChannel".into()),
        Value::String("viewAreas".into()),
    ];
    if cfg.hevc {
        features.push(Value::String("hevc".into()));
    }
    resp.insert("enabledFeatures".into(), Value::Array(features));

    let body = encode_bplist(&Value::Dictionary(resp));
    build_rtsp_response(req, 200, Some(CT_PLIST), &body)
}

async fn start_event_channel(
    shared_secret: Option<[u8; 32]>,
) -> (u16, mpsc::Sender<Value>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<Value>(64);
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
                Some(cmd_plist) = rx.recv() => {
                    cseq += 1;
                    let body = encode_bplist(&cmd_plist);
                    let head = format!(
                        "POST /command RTSP/1.0\r\nContent-Type: {CT_PLIST}\r\nContent-Length: {}\r\nCSeq: {cseq}\r\n\r\n",
                        body.len()
                    );
                    let mut wire = head.into_bytes();
                    wire.extend_from_slice(&body);
                    let encrypted = cipher.encrypt(&wire);
                    if stream.write_all(&encrypted).await.is_err() || stream.flush().await.is_err() {
                        break;
                    }
                }
                res = stream.read(&mut read_buf) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            enc_buf.extend_from_slice(&read_buf[..n]);
                            if let Ok((dec, rest)) = cipher.decrypt(&enc_buf) {
                                enc_buf = rest;
                                plain_buf.extend_from_slice(&dec);
                                let (msgs, tail) = RtspRequest::parse_all(&plain_buf);
                                plain_buf = tail;
                                for msg in msgs {
                                    if msg.method.starts_with("RTSP/") || msg.method.starts_with("HTTP/") {
                                        continue;
                                    }
                                    let resp = build_rtsp_response(&msg, 200, None, &[]);
                                    let enc = cipher.encrypt(&resp);
                                    let _ = stream.write_all(&enc).await;
                                    let _ = stream.flush().await;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    (port, tx, task)
}
