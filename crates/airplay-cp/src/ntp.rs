use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;
const PT_REQUEST: u8 = 210;
const PT_RESPONSE: u8 = 211;

pub fn ntp64_now() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    let secs = dur.as_secs().saturating_add(NTP_EPOCH_OFFSET);
    let frac = ((dur.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | (frac & 0xffff_ffff)
}

/// Async RTCP-style NTP timing server required during AirPlay CarPlay SETUP.
pub struct NtpClockServer {
    pub local_port: u16,
    task: JoinHandle<()>,
}

impl NtpClockServer {
    pub async fn start(peer: Option<SocketAddr>) -> std::io::Result<Self> {
        let sock = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
        let local_port = sock.local_addr()?.port();

        let rx_sock = sock.clone();
        let task = tokio::spawn(async move {
            let tx_sock = rx_sock.clone();
            let tx_handle = peer.map(|dest| {
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(1));
                    loop {
                        interval.tick().await;
                        let mut pkt = [0u8; 32];
                        pkt[0] = 0x80;
                        pkt[1] = PT_REQUEST;
                        pkt[2..4].copy_from_slice(&7u16.to_be_bytes());
                        pkt[24..32].copy_from_slice(&ntp64_now().to_be_bytes());
                        let _ = tx_sock.send_to(&pkt, dest).await;
                    }
                })
            });

            let mut buf = [0u8; 512];
            while let Ok((n, src)) = rx_sock.recv_from(&mut buf).await {
                if n >= 32 && buf[1] == PT_REQUEST {
                    let mut resp = [0u8; 32];
                    resp[0] = 0x80;
                    resp[1] = PT_RESPONSE;
                    resp[2..4].copy_from_slice(&7u16.to_be_bytes());
                    resp[8..16].copy_from_slice(&buf[24..32]);
                    let now = ntp64_now().to_be_bytes();
                    resp[16..24].copy_from_slice(&now);
                    resp[24..32].copy_from_slice(&now);
                    let _ = rx_sock.send_to(&resp, src).await;
                }
            }
            if let Some(h) = tx_handle {
                h.abort();
            }
        });

        Ok(Self { local_port, task })
    }
}

impl Drop for NtpClockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
