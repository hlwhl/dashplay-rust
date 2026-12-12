use crate::crypto::{chacha_open, nonce64};
use crate::video::{is_video_keyframe, EncodedVideoFrame, VideoCodec};
use bytes::Bytes;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const HEADER_LEN: usize = 128;
const OPCODE_OFFSET: usize = 4;
const OP_VIDEO_FRAME: u8 = 0;
const OP_VIDEO_CONFIG: u8 = 1;
const OP_HEARTBEAT: u8 = 2;
const MAX_BODY: usize = 8 * 1024 * 1024;
const PACKET_TIMEOUT: Duration = Duration::from_secs(10);

/// Decoded video packet delivered over zero-copy broadcast to WebSocket clients.
#[derive(Debug, Clone)]
pub enum VideoBroadcast {
    Config {
        codec: VideoCodec,
        codec_data: Bytes,
    },
    Frame(EncodedVideoFrame),
}

pub struct ScreenStreamServer {
    pub local_port: u16,
    task: JoinHandle<()>,
}

impl ScreenStreamServer {
    pub async fn start(
        key: [u8; 32],
        video_tx: broadcast::Sender<VideoBroadcast>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("0.0.0.0:0").await?;
        let local_port = listener.local_addr()?.port();

        let task = tokio::spawn(async move {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let _ = stream.set_nodelay(true);
                    info!(%peer, local_port, "AirPlay ScreenStream TCP connected");
                    if let Err(err) = run_stream(stream, key, video_tx).await {
                        warn!(%err, "AirPlay ScreenStream ended");
                    }
                }
                Err(err) => warn!(%err, "AirPlay ScreenStream accept failed"),
            }
        });

        Ok(Self { local_port, task })
    }
}

impl Drop for ScreenStreamServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_exact_deadline(
    stream: &mut TcpStream,
    buf: &mut [u8],
    idle_before_first: bool,
) -> std::io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let mut offset = 0;
    if idle_before_first {
        let n = stream.read(&mut buf[..1]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "screen stream EOF",
            ));
        }
        offset = n;
    }
    if offset < buf.len() {
        tokio::time::timeout(PACKET_TIMEOUT, stream.read_exact(&mut buf[offset..]))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "screen packet incomplete after 10s",
                )
            })??;
    }
    Ok(())
}

async fn run_stream(
    mut stream: TcpStream,
    key: [u8; 32],
    video_tx: broadcast::Sender<VideoBroadcast>,
) -> std::io::Result<()> {
    let mut frame_counter: u64 = 0;
    let mut active_codec = VideoCodec::H264;
    let mut header = [0u8; HEADER_LEN];

    loop {
        read_exact_deadline(&mut stream, &mut header, true).await?;
        let body_size = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if body_size > MAX_BODY {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("screen body too large: {body_size}"),
            ));
        }

        let mut body = vec![0u8; body_size];
        read_exact_deadline(&mut stream, &mut body, false).await?;

        match header[OPCODE_OFFSET] {
            OP_VIDEO_CONFIG => {
                let (codec, codec_data) = detect_codec_config(&body);
                active_codec = codec;
                info!(?codec, config_len = codec_data.len(), "AirPlay VideoConfig received");
                let _ = video_tx.send(VideoBroadcast::Config {
                    codec,
                    codec_data: Bytes::from(codec_data),
                });
            }
            OP_VIDEO_FRAME => {
                let plain = if body.len() >= 16 {
                    let decrypted = chacha_open(&key, &nonce64(frame_counter), &body, &header)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    frame_counter += 1;
                    decrypted
                } else {
                    body
                };
                // Keep native AVCC (4-byte BE length-prefixed) for WebCodecs with `description: avcC/hvcC`!
                let is_keyframe = is_video_keyframe(active_codec, &plain);
                if frame_counter <= 3 || frame_counter % 120 == 0 {
                    info!(
                        frame = frame_counter,
                        bytes = plain.len(),
                        is_keyframe,
                        "AirPlay decrypted video frame (AVCC)"
                    );
                }
                let timestamp_us = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_micros() as u64)
                    .unwrap_or(0);
                let _ = video_tx.send(VideoBroadcast::Frame(EncodedVideoFrame {
                    codec: active_codec,
                    timestamp_us,
                    is_keyframe,
                    payload: Bytes::from(plain),
                }));
            }
            OP_HEARTBEAT => {
                // 1 Hz AirPlay screen keepalive heartbeat; ignore silently.
            }
            op => {
                debug!(op, body_size, "ignored unknown screen stream opcode");
            }
        }
    }
}

/// Converts 4-byte big-endian length-prefixed NALUs into Annex-B (`00 00 00 01`) in place.
pub fn length_prefixed_to_annex_b(payload: &mut [u8]) {
    if payload.len() < 4 || payload[..4] == [0, 0, 0, 1] {
        return;
    }
    let mut offset = 0;
    while offset + 4 <= payload.len() {
        let len = u32::from_be_bytes([
            payload[offset],
            payload[offset + 1],
            payload[offset + 2],
            payload[offset + 3],
        ]) as usize;
        offset += 4;
        if len == 0 || len > payload.len() - offset {
            return;
        }
        offset += len;
    }
    if offset != payload.len() {
        return;
    }

    offset = 0;
    while offset + 4 <= payload.len() {
        let len = u32::from_be_bytes([
            payload[offset],
            payload[offset + 1],
            payload[offset + 2],
            payload[offset + 3],
        ]) as usize;
        payload[offset..offset + 4].copy_from_slice(&[0, 0, 0, 1]);
        offset += 4 + len;
    }
}

/// Extracts raw `avcC` or `hvcC` bytes from an AirPlay VideoConfig body.
pub fn detect_codec_config(payload: &[u8]) -> (VideoCodec, Vec<u8>) {
    if payload.len() >= 8 {
        for i in 4..=payload.len() - 4 {
            if &payload[i..i + 4] == b"hvcC" {
                return (VideoCodec::H265, payload[i + 4..].to_vec());
            }
            if &payload[i..i + 4] == b"avcC" {
                return (VideoCodec::H264, payload[i + 4..].to_vec());
            }
        }
    }
    if payload.len() >= 9 && (payload[5] & 0x1f) >= 1 {
        let sps_len = u16::from_be_bytes([payload[6], payload[7]]) as usize;
        if 8 + sps_len <= payload.len() && (payload[8] & 0x1f) == 7 {
            return (VideoCodec::H264, payload.to_vec());
        }
    }
    (VideoCodec::H264, payload.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::chacha_seal;

    #[test]
    fn converts_length_prefixed_nalus_in_place_to_annex_b() {
        let mut buf = vec![
            0x00, 0x00, 0x00, 0x03, 0x65, 0x88, 0x84, // NAL 1 (len 3)
            0x00, 0x00, 0x00, 0x02, 0x41, 0x9A, // NAL 2 (len 2)
        ];
        length_prefixed_to_annex_b(&mut buf);
        assert_eq!(
            buf,
            vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 1, 0x41, 0x9A]
        );
    }

    #[test]
    fn screen_frame_chacha_decrypt_matches_header_aad() {
        let key = [0x33u8; 32];
        let header = [0x01u8; HEADER_LEN];
        let plain = vec![0x00, 0x00, 0x00, 0x02, 0x65, 0x88];
        let sealed = chacha_seal(&key, &nonce64(0), &plain, &header);
        let opened = chacha_open(&key, &nonce64(0), &sealed, &header).unwrap();
        assert_eq!(opened, plain);
    }
}
