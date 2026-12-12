use crate::wire::{
    encode_sync_payload, CsmFrame, LinkPacket, ParamBuilder, CONTROL_ACK, CONTROL_RST, CONTROL_SYN,
    IAP2_MARKER, SESSION_CONTROL,
};
use anyhow::{bail, Result};
use core_traits::MfiProvider;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, info, warn};

// Standard iAP2 Message IDs for Wireless CarPlay bootstrap
const MSG_START_ID: u16 = 0x1d00;
const MSG_ID_INFO: u16 = 0x1d01;
const MSG_ID_ACCEPTED: u16 = 0x1d02;
const MSG_ID_REJECTED: u16 = 0x1d03;

const MSG_REQ_AUTH_CERT: u16 = 0xaa00;
const MSG_AUTH_CERT: u16 = 0xaa01;
const MSG_REQ_AUTH_CHALLENGE: u16 = 0xaa02;
const MSG_AUTH_RESPONSE: u16 = 0xaa03;
const MSG_AUTH_FAILED: u16 = 0xaa04;
const MSG_AUTH_SUCCEEDED: u16 = 0xaa05;

const MSG_CARPLAY_AVAILABILITY: u16 = 0x4300;
const MSG_CARPLAY_START_SESSION: u16 = 0x4301;
const MSG_WIRELESS_CARPLAY_UPDATE: u16 = 0x4e0d;
const MSG_DEVICE_TRANSPORT_ID: u16 = 0x4e0e;
const MSG_REQ_WIFI_CONFIG: u16 = 0x5702;
const MSG_WIFI_CONFIG: u16 = 0x5703;

#[derive(Debug, Clone)]
pub struct WirelessCarPlayInfo {
    pub accessory_name: String,
    pub bt_mac: [u8; 6],
    pub ssid: String,
    pub passphrase: String,
    pub channel: u8,
    pub security_type: u8, // 2 = WPA/WPA2
    pub ip_address: String,
    pub airplay_port: u16,
    pub device_id: String,
    pub public_key_hex: String,
    pub source_version: String,
}

pub fn build_wireless_identification(info: &WirelessCarPlayInfo) -> CsmFrame {
    let sent_msgs: &[u16] = &[
        MSG_AUTH_CERT,
        MSG_AUTH_RESPONSE,
        0x5000,
        0x5002,
        0x5200,
        0x5203,
        0xae00,
        0xae02,
        0x4157,
        0x4159,
        0x4154,
        0x4156,
        MSG_CARPLAY_START_SESSION,
        MSG_WIFI_CONFIG,
    ];
    let recv_msgs: &[u16] = &[
        MSG_REQ_AUTH_CERT,
        MSG_REQ_AUTH_CHALLENGE,
        MSG_AUTH_FAILED,
        MSG_AUTH_SUCCEEDED,
        0xea00,
        0xea01,
        0x5001,
        0x5201,
        0x5202,
        0xae01,
        0x4158,
        0x4155,
        MSG_CARPLAY_AVAILABILITY,
        MSG_WIRELESS_CARPLAY_UPDATE,
        MSG_DEVICE_TRANSPORT_ID,
        MSG_REQ_WIFI_CONFIG,
    ];

    let mut pb = ParamBuilder::new();
    pb.string(0, &info.accessory_name)
        .string(1, "DashPlay1,1")
        .string(2, "DashPlay")
        .string(3, "DP-RUST-0001")
        .string(4, "0.2.0")
        .string(5, "1.0")
        .u16_list(6, sent_msgs)
        .u16_list(7, recv_msgs)
        .u8(8, 0) // Power providing capability: none (wireless)
        .u16(9, 20)
        .group(10, |g| {
            g.u8(0, 1).string(1, "com.dashplay.rust").u8(2, 0);
        })
        .string(12, "en")
        .string(13, "en")
        // Group 17: BluetoothTransportComponent
        .group(17, |g| {
            g.u16(0, 0)
                .string(1, "blue")
                .void(2)
                .raw(3, &info.bt_mac)
                .string(4, "blue")
                .void(5);
        })
        // Group 24: WirelessCarPlayTransportComponent
        .group(24, |g| {
            g.u16(0, 1)
                .string(1, &info.ssid)
                .void(2)
                .u16(3, 1)
                .void(4)
                .void(5);
        });

    CsmFrame {
        message_id: MSG_ID_INFO,
        payload: pb.finish(),
    }
}

pub fn build_wifi_configuration(info: &WirelessCarPlayInfo) -> CsmFrame {
    let mut pb = ParamBuilder::new();
    pb.string(1, &info.ssid)
        .string(2, &info.passphrase)
        .u8(3, info.security_type)
        .u8(4, info.channel);
    CsmFrame {
        message_id: MSG_WIFI_CONFIG,
        payload: pb.finish(),
    }
}

pub fn build_carplay_start_session(info: &WirelessCarPlayInfo) -> CsmFrame {
    let mut pb = ParamBuilder::new();
    pb.group(1, |g| {
        g.string(0, &info.ssid)
            .string(1, &info.passphrase)
            .u8(2, info.channel)
            .string(3, &info.ip_address)
            .u8(4, info.security_type);
    })
    .u32(2, info.airplay_port as u32)
    .string(3, &info.device_id)
    .string(4, &info.public_key_hex)
    .string(5, &info.source_version);
    CsmFrame {
        message_id: MSG_CARPLAY_START_SESSION,
        payload: pb.finish(),
    }
}

/// Runs the complete wireless CarPlay iAP2 bootstrap over a Bluetooth RFCOMM stream.
pub async fn run_wireless_iap2_session<S>(
    mut stream: S,
    info: WirelessCarPlayInfo,
    mfi: Arc<dyn MfiProvider>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !mfi.is_ready() {
        bail!("MFi identity files missing; cannot authenticate wireless iAP2 session");
    }

    // 1. Send iAP2 marker and wait for marker echo / SYN
    stream.write_all(&IAP2_MARKER).await?;
    stream.flush().await?;
    info!("iAP2 Bluetooth marker sent");

    let mut rx_buf = Vec::with_capacity(4096);
    let mut csm_buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];

    let mut local_seq: u8 = 99;
    let mut synced = false;
    let mut syn_sent = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            info!("iAP2 Bluetooth bootstrap window completed");
            return Ok(());
        }

        let n = match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                info!("iAP2 RFCOMM closed by iPhone");
                return Ok(());
            }
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => {
                if !syn_sent {
                    let _ = stream.write_all(&IAP2_MARKER).await;
                    let _ = stream.flush().await;
                }
                continue;
            }
        };

        rx_buf.extend_from_slice(&tmp[..n]);

        // Detect marker echo -> send SYN
        if !syn_sent {
            if let Some(pos) = rx_buf.windows(6).position(|w| w == IAP2_MARKER) {
                rx_buf.drain(..pos + 6);
                let syn = LinkPacket {
                    control: CONTROL_SYN,
                    seq: local_seq,
                    ack: 0,
                    session_id: 0,
                    payload: encode_sync_payload(),
                };
                stream.write_all(&syn.encode()).await?;
                stream.flush().await?;
                syn_sent = true;
                debug!("iAP2 SYN sent");
            }
        }

        while let Some(pkt) = LinkPacket::decode_next(&mut rx_buf) {
            if (pkt.control & CONTROL_RST) != 0 {
                bail!("peer sent iAP2 link reset");
            }
            if (pkt.control & CONTROL_SYN) != 0 {
                let peer_seq = pkt.seq;
                synced = true;
                let ack = LinkPacket {
                    control: CONTROL_ACK,
                    seq: local_seq,
                    ack: peer_seq,
                    session_id: 0,
                    payload: Vec::new(),
                };
                stream.write_all(&ack.encode()).await?;
                stream.flush().await?;
                info!(peer_seq, "iAP2 link synchronized");
                continue;
            }
            if synced && pkt.session_id == SESSION_CONTROL && !pkt.payload.is_empty() {
                let peer_seq = pkt.seq;
                // Ack immediately
                let ack = LinkPacket {
                    control: CONTROL_ACK,
                    seq: local_seq,
                    ack: peer_seq,
                    session_id: 0,
                    payload: Vec::new(),
                };
                stream.write_all(&ack.encode()).await?;
                stream.flush().await?;

                csm_buf.extend_from_slice(&pkt.payload);
                for frame in CsmFrame::decode_all(&mut csm_buf) {
                    if let Some(reply) = handle_csm_frame(&frame, &info, mfi.as_ref())? {
                        let finish_soon = reply.message_id == MSG_CARPLAY_START_SESSION;
                        local_seq = local_seq.wrapping_add(1);
                        let data_pkt = LinkPacket {
                            control: CONTROL_ACK,
                            seq: local_seq,
                            ack: peer_seq,
                            session_id: SESSION_CONTROL,
                            payload: reply.encode(),
                        };
                        stream.write_all(&data_pkt.encode()).await?;
                        stream.flush().await?;
                        if finish_soon {
                            // Give iPhone 3 seconds to ACK 0x4301 and hand off cleanly to 5 GHz Wi-Fi AirPlay
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            info!("iAP2 CarPlayStartSession delivered; releasing Bluetooth bootstrap link");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

fn handle_csm_frame(
    frame: &CsmFrame,
    info: &WirelessCarPlayInfo,
    mfi: &dyn MfiProvider,
) -> Result<Option<CsmFrame>> {
    match frame.message_id {
        MSG_REQ_AUTH_CERT => {
            info!("iAP2 rx RequestAuthenticationCertificate -> sending MFi cert");
            let cert = mfi.certificate_der()?;
            let mut pb = ParamBuilder::new();
            pb.raw(0, cert);
            Ok(Some(CsmFrame {
                message_id: MSG_AUTH_CERT,
                payload: pb.finish(),
            }))
        }
        MSG_REQ_AUTH_CHALLENGE => {
            info!("iAP2 rx RequestAuthenticationChallengeResponse -> signing challenge");
            let challenge = frame
                .first_param(0)
                .ok_or_else(|| anyhow::anyhow!("missing challenge bytes in 0xAA02"))?;
            let sig = mfi.sign_prehash(challenge)?;
            let mut pb = ParamBuilder::new();
            pb.raw(0, &sig);
            Ok(Some(CsmFrame {
                message_id: MSG_AUTH_RESPONSE,
                payload: pb.finish(),
            }))
        }
        MSG_AUTH_SUCCEEDED => {
            info!("iAP2 MFi authentication SUCCEEDED");
            Ok(None)
        }
        MSG_AUTH_FAILED => {
            bail!("iAP2 MFi authentication FAILED (iPhone rejected certificate or signature)");
        }
        MSG_START_ID => {
            info!("iAP2 rx StartIdentification -> sending wireless CarPlay identification");
            Ok(Some(build_wireless_identification(info)))
        }
        MSG_ID_ACCEPTED => {
            info!("iAP2 Identification ACCEPTED");
            Ok(None)
        }
        MSG_ID_REJECTED => {
            warn!("iAP2 Identification REJECTED");
            Ok(None)
        }
        MSG_REQ_WIFI_CONFIG | MSG_DEVICE_TRANSPORT_ID => {
            info!(
                msg_id = format!("0x{:04x}", frame.message_id),
                ssid = %info.ssid,
                channel = info.channel,
                "iAP2 sending AccessoryWiFiConfiguration (0x5703)"
            );
            Ok(Some(build_wifi_configuration(info)))
        }
        MSG_CARPLAY_AVAILABILITY => {
            info!("iAP2 rx CarPlayAvailability -> sending CarPlayStartSession (0x4301)");
            Ok(Some(build_carplay_start_session(info)))
        }
        MSG_WIRELESS_CARPLAY_UPDATE => {
            debug!("iAP2 rx WirelessCarPlayUpdate");
            Ok(None)
        }
        other => {
            debug!(msg_id = format!("0x{:04x}", other), "iAP2 ignored message");
            Ok(None)
        }
    }
}
