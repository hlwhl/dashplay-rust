use crate::info_plist::{compute_features_bitmask, AirPlayServerConfig};
use crate::pairing::AirPlayIdentity;
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;

/// Pure-Rust zero-dependency mDNS responder advertising `_airplay._tcp.local.` with CarPlay TXT records.
pub struct BonjourResponder {
    task: JoinHandle<()>,
}

impl BonjourResponder {
    pub fn start(
        cfg: AirPlayServerConfig,
        identity: AirPlayIdentity,
        airplay_port: u16,
        announce_ip: Ipv4Addr,
    ) -> std::io::Result<Self> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_reuse_address(true)?;
        #[cfg(unix)]
        let _ = sock.set_reuse_port(true);
        sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
        let _ = sock.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED);
        sock.set_nonblocking(true)?;
        let udp = UdpSocket::from_std(sock.into())?;

        let response = build_airplay_mdns_response(&cfg, &identity, airplay_port, announce_ip);
        let dest = SocketAddr::V4(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));

        info!(
            name = %cfg.device_name,
            %announce_ip,
            airplay_port,
            "mDNS _airplay._tcp responder started"
        );

        let task = tokio::spawn(async move {
            // Send initial announcements (RFC 6762)
            for _ in 0..3 {
                let _ = udp.send_to(&response, dest).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }

            let mut buf = [0u8; 1500];
            let mut periodic = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = periodic.tick() => {
                        let _ = udp.send_to(&response, dest).await;
                    }
                    res = udp.recv_from(&mut buf) => {
                        match res {
                            Ok((n, src)) => {
                                if n >= 12 && (buf[2] & 0x80) == 0 && contains_airplay_query(&buf[..n]) {
                                    debug!(%src, "responding to mDNS _airplay._tcp query");
                                    let _ = udp.send_to(&response, dest).await;
                                }
                            }
                            Err(err) => {
                                warn!(%err, "mDNS socket recv error");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self { task })
    }
}

impl Drop for BonjourResponder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn contains_airplay_query(pkt: &[u8]) -> bool {
    pkt.windows(8)
        .any(|w| w.eq_ignore_ascii_case(b"_airplay") || w.eq_ignore_ascii_case(b"services"))
}

fn encode_dns_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        let bytes = label.as_bytes();
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
}

fn push_rr(out: &mut Vec<u8>, name: &str, rtype: u16, rclass: u16, ttl: u32, rdata: &[u8]) {
    encode_dns_name(out, name);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&rclass.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

pub fn build_airplay_mdns_response(
    cfg: &AirPlayServerConfig,
    identity: &AirPlayIdentity,
    port: u16,
    ip: Ipv4Addr,
) -> Vec<u8> {
    let service = "_airplay._tcp.local";
    let instance = format!("{}.{}", cfg.device_name, service);
    let host = format!("{}.local", cfg.device_name.to_ascii_lowercase().replace(' ', "-"));

    let mut pkt = Vec::with_capacity(512);
    // DNS Header: ID=0, Flags=0x8400 (Response + Authoritative), QD=0, AN=4, NS=0, AR=0
    pkt.extend_from_slice(&[0x00, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00]);

    // 1. PTR _airplay._tcp.local -> <instance>
    let mut ptr_rdata = Vec::new();
    encode_dns_name(&mut ptr_rdata, &instance);
    push_rr(&mut pkt, service, 12, 0x0001, 4500, &ptr_rdata);

    // 2. SRV <instance> -> <host>:<port>
    let mut srv_rdata = Vec::new();
    srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // priority
    srv_rdata.extend_from_slice(&0u16.to_be_bytes()); // weight
    srv_rdata.extend_from_slice(&port.to_be_bytes());
    encode_dns_name(&mut srv_rdata, &host);
    push_rr(&mut pkt, &instance, 33, 0x8001, 120, &srv_rdata);

    // 3. TXT <instance>
    let feats = compute_features_bitmask(cfg);
    let feats_lo = (feats & 0xffff_ffff) as u32;
    let feats_hi = (feats >> 32) as u32;
    let txt_pairs = [
        format!("deviceid={}", cfg.device_id),
        format!("features=0x{feats_lo:x},0x{feats_hi:x}"),
        "flags=0x4".to_string(),
        format!("model={}", cfg.model),
        format!("srcvers={}", cfg.source_version),
        "protovers=1.1".to_string(),
        format!("pi={}", identity.pairing_id),
        format!("pk={}", identity.public_key_hex),
    ];
    let mut txt_rdata = Vec::new();
    for entry in &txt_pairs {
        let b = entry.as_bytes();
        txt_rdata.push(b.len() as u8);
        txt_rdata.extend_from_slice(b);
    }
    push_rr(&mut pkt, &instance, 16, 0x8001, 4500, &txt_rdata);

    // 4. A <host> -> <ip>
    push_rr(&mut pkt, &host, 1, 0x8001, 120, &ip.octets());

    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_mdns_airplay_response() {
        let cfg = AirPlayServerConfig::default();
        let id = AirPlayIdentity::generate();
        let pkt = build_airplay_mdns_response(&cfg, &id, 7000, Ipv4Addr::new(100, 96, 0, 1));
        assert_eq!(&pkt[2..4], &[0x84, 0x00]); // QR=1, AA=1
        assert_eq!(&pkt[6..8], &[0x00, 0x04]); // 4 answers
        assert!(pkt.windows(8).any(|w| w == b"_airplay"));
    }
}
