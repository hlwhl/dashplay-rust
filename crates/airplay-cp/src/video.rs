use bytes::Bytes;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    H265,
}

/// Zero-copy encoded video frame forwarded directly from iPhone AirPlay to WebCodecs clients.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: VideoCodec,
    pub timestamp_us: u64,
    pub is_keyframe: bool,
    pub payload: Bytes,
}

/// Inspect either AVCC (4-byte BE length-prefixed) or Annex-B NAL units to determine whether
/// an H.264/H.265 access unit contains an IDR keyframe (or SPS/VPS).
pub fn is_video_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    if data.len() >= 4 && data[..4] == [0, 0, 0, 1] {
        return is_annex_b_keyframe(codec, data);
    }
    let mut offset = 0;
    let mut parsed_any = false;
    while offset + 4 <= data.len() {
        let len = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if len == 0 || len > data.len() - offset {
            break;
        }
        parsed_any = true;
        let nal_byte = data[offset];
        match codec {
            VideoCodec::H264 => {
                let nal_type = nal_byte & 0x1F;
                if nal_type == 5 || nal_type == 7 {
                    return true;
                }
            }
            VideoCodec::H265 => {
                let nal_type = (nal_byte >> 1) & 0x3F;
                if matches!(nal_type, 19 | 20 | 32 | 33) {
                    return true;
                }
            }
        }
        offset += len;
    }
    if parsed_any {
        false
    } else {
        is_annex_b_keyframe(codec, data)
    }
}

/// Inspect Annex-B NAL units to determine whether an H.264/H.265 access unit contains an IDR keyframe
/// (or SPS/VPS parameter sets needed to bootstrap WebCodecs after a disconnect/fullscreen reload).
pub fn is_annex_b_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        let start_code_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };

        let nal_pos = i + start_code_len;
        if nal_pos < data.len() {
            let nal_byte = data[nal_pos];
            match codec {
                VideoCodec::H264 => {
                    let nal_type = nal_byte & 0x1F;
                    // 5 = IDR slice, 7 = SPS
                    if nal_type == 5 || nal_type == 7 {
                        return true;
                    }
                }
                VideoCodec::H265 => {
                    let nal_type = (nal_byte >> 1) & 0x3F;
                    // 19/20 = IDR_W_RADL / IDR_N_LP, 32 = VPS, 33 = SPS
                    if matches!(nal_type, 19 | 20 | 32 | 33) {
                        return true;
                    }
                }
            }
        }
        i = nal_pos + 1;
    }
    false
}

/// LagGate protects the Tesla browser WebCodecs decoder from frame queue buildup.
/// When a client falls behind or reconnects after fullscreen redirect, LagGate drops
/// non-keyframes until a clean IDR keyframe arrives and signals a Force Keyframe request.
#[derive(Debug)]
pub struct LagGate {
    awaiting_keyframe: bool,
    dropped_frames: u64,
}

impl Default for LagGate {
    fn default() -> Self {
        Self::new()
    }
}

impl LagGate {
    pub fn new() -> Self {
        Self {
            awaiting_keyframe: true,
            dropped_frames: 0,
        }
    }

    /// Triggered on fresh WebSocket attach, fullscreen redirect resume, or send backpressure.
    pub fn request_resync(&mut self) {
        self.awaiting_keyframe = true;
    }

    pub fn is_awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Returns true if the frame should be delivered to the WebCodecs client.
    pub fn accept(&mut self, frame: &EncodedVideoFrame) -> bool {
        if self.awaiting_keyframe {
            if frame.is_keyframe {
                self.awaiting_keyframe = false;
                true
            } else {
                self.dropped_frames += 1;
                false
            }
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_h264_and_h265_keyframes() {
        let h264_idr = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84];
        let h264_p = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01];
        assert!(is_annex_b_keyframe(VideoCodec::H264, &h264_idr));
        assert!(!is_annex_b_keyframe(VideoCodec::H264, &h264_p));

        // H.265 IDR_W_RADL (nal_type = 19 -> 19 << 1 = 0x26)
        let h265_idr = [0x00, 0x00, 0x01, 0x26, 0x01];
        assert!(is_annex_b_keyframe(VideoCodec::H265, &h265_idr));
    }

    #[test]
    fn lag_gate_drops_until_idr_then_streams() {
        let mut gate = LagGate::new();
        let p_frame = EncodedVideoFrame {
            codec: VideoCodec::H264,
            timestamp_us: 1000,
            is_keyframe: false,
            payload: Bytes::from_static(&[0, 0, 0, 1, 0x41]),
        };
        let idr_frame = EncodedVideoFrame {
            codec: VideoCodec::H264,
            timestamp_us: 2000,
            is_keyframe: true,
            payload: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
        };

        assert!(!gate.accept(&p_frame));
        assert_eq!(gate.dropped_frames(), 1);
        assert!(gate.accept(&idr_frame));
        assert!(!gate.is_awaiting_keyframe());
        assert!(gate.accept(&p_frame));
    }
}
