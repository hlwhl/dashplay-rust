/// Pure-Rust iAP2 Link Layer (0xFF5A) and Control Session Message (0x4040) codec.

pub const IAP2_MARKER: [u8; 6] = [0xff, 0x55, 0x02, 0x00, 0xee, 0x10];
pub const LINK_START: [u8; 2] = [0xff, 0x5a];
pub const CSM_START: u16 = 0x4040;

pub const CONTROL_SYN: u8 = 0x80;
pub const CONTROL_ACK: u8 = 0x40;
pub const CONTROL_EAK: u8 = 0x20;
pub const CONTROL_RST: u8 = 0x10;

pub const SESSION_CONTROL: u8 = 10;
pub const SESSION_EA: u8 = 11;
pub const SESSION_FILE: u8 = 12;

pub fn checksum(bytes: &[u8]) -> u8 {
    let sum: u8 = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

pub fn checksum_valid(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)) == 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkPacket {
    pub control: u8,
    pub seq: u8,
    pub ack: u8,
    pub session_id: u8,
    pub payload: Vec<u8>,
}

impl LinkPacket {
    pub fn encode(&self) -> Vec<u8> {
        let len: u16 = if self.payload.is_empty() {
            9
        } else {
            (9 + self.payload.len() + 1) as u16
        };
        let mut hdr = [
            0xff,
            0x5a,
            (len >> 8) as u8,
            (len & 0xff) as u8,
            self.control,
            self.seq,
            self.ack,
            self.session_id,
            0,
        ];
        hdr[8] = checksum(&hdr[..8]);
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&hdr);
        if !self.payload.is_empty() {
            out.extend_from_slice(&self.payload);
            out.push(checksum(&self.payload));
        }
        out
    }

    /// Try to extract one complete LinkPacket from `buf`, advancing past leading junk.
    pub fn decode_next(buf: &mut Vec<u8>) -> Option<Self> {
        loop {
            let pos = buf.windows(2).position(|w| w == LINK_START)?;
            if pos > 0 {
                buf.drain(..pos);
            }
            if buf.len() < 9 {
                return None;
            }
            if !checksum_valid(&buf[..9]) {
                buf.drain(..1);
                continue;
            }
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if len < 9 {
                buf.drain(..1);
                continue;
            }
            if buf.len() < len {
                return None;
            }
            let raw: Vec<u8> = buf.drain(..len).collect();
            let payload = if len > 9 {
                let p_with_csum = &raw[9..];
                if !checksum_valid(p_with_csum) {
                    continue;
                }
                p_with_csum[..p_with_csum.len() - 1].to_vec()
            } else {
                Vec::new()
            };
            return Some(Self {
                control: raw[4],
                seq: raw[5],
                ack: raw[6],
                session_id: raw[7],
                payload,
            });
        }
    }
}

/// Builds the standard accessory SYN payload declaring Control(10), EA(11), FileTransfer(12).
pub fn encode_sync_payload() -> Vec<u8> {
    let mut out = Vec::with_capacity(19);
    out.push(1); // Link Version 1
    out.push(30); // Max Outstanding Packets
    out.extend_from_slice(&0xffffu16.to_be_bytes()); // Max Packet Length
    out.extend_from_slice(&4000u16.to_be_bytes()); // Retransmission Timeout ms
    out.extend_from_slice(&500u16.to_be_bytes()); // Cumulative Ack Timeout ms
    out.push(4); // Max Retransmissions
    out.push(3); // Max Cumulative Acks
    // Sessions: (id, type, version)
    out.extend_from_slice(&[SESSION_CONTROL, 0, 1]);
    out.extend_from_slice(&[SESSION_EA, 2, 1]);
    out.extend_from_slice(&[SESSION_FILE, 1, 2]);
    out
}

/// One iAP2 Control Session Message (`0x4040 | u16 len | u16 msg_id | params`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsmFrame {
    pub message_id: u16,
    pub payload: Vec<u8>,
}

impl CsmFrame {
    pub fn encode(&self) -> Vec<u8> {
        let len = (6 + self.payload.len()) as u16;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&CSM_START.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&self.message_id.to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode_all(buf: &mut Vec<u8>) -> Vec<Self> {
        let mut out = Vec::new();
        loop {
            let Some(pos) = buf.windows(2).position(|w| w == [0x40, 0x40]) else {
                if buf.len() > 1 {
                    let keep = buf[buf.len() - 1];
                    buf.clear();
                    buf.push(keep);
                }
                break;
            };
            if pos > 0 {
                buf.drain(..pos);
            }
            if buf.len() < 6 {
                break;
            }
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if len < 6 {
                buf.drain(..1);
                continue;
            }
            if buf.len() < len {
                break;
            }
            let raw: Vec<u8> = buf.drain(..len).collect();
            let message_id = u16::from_be_bytes([raw[4], raw[5]]);
            out.push(Self {
                message_id,
                payload: raw[6..].to_vec(),
            });
        }
        out
    }

    pub fn first_param(&self, param_id: u16) -> Option<&[u8]> {
        let mut pos = 0;
        while pos + 4 <= self.payload.len() {
            let len = u16::from_be_bytes([self.payload[pos], self.payload[pos + 1]]) as usize;
            let id = u16::from_be_bytes([self.payload[pos + 2], self.payload[pos + 3]]);
            if len < 4 || pos + len > self.payload.len() {
                break;
            }
            if id == param_id {
                return Some(&self.payload[pos + 4..pos + len]);
            }
            pos += len;
        }
        None
    }
}

/// Builder for iAP2 CSM parameter lists (`u16 len | u16 id | value`).
#[derive(Default)]
pub struct ParamBuilder {
    buf: Vec<u8>,
}

impl ParamBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn raw(&mut self, id: u16, value: &[u8]) -> &mut Self {
        let len = (4 + value.len()) as u16;
        self.buf.extend_from_slice(&len.to_be_bytes());
        self.buf.extend_from_slice(&id.to_be_bytes());
        self.buf.extend_from_slice(value);
        self
    }

    pub fn void(&mut self, id: u16) -> &mut Self {
        self.raw(id, &[])
    }

    pub fn u8(&mut self, id: u16, v: u8) -> &mut Self {
        self.raw(id, &[v])
    }

    pub fn u16(&mut self, id: u16, v: u16) -> &mut Self {
        self.raw(id, &v.to_be_bytes())
    }

    pub fn u32(&mut self, id: u16, v: u32) -> &mut Self {
        self.raw(id, &v.to_be_bytes())
    }

    pub fn string(&mut self, id: u16, s: &str) -> &mut Self {
        let mut b = s.as_bytes().to_vec();
        b.push(0); // iAP2 strings are NUL-terminated UTF-8
        self.raw(id, &b)
    }

    pub fn u16_list(&mut self, id: u16, vals: &[u16]) -> &mut Self {
        let mut b = Vec::with_capacity(vals.len() * 2);
        for &v in vals {
            b.extend_from_slice(&v.to_be_bytes());
        }
        self.raw(id, &b)
    }

    pub fn group(&mut self, id: u16, f: impl FnOnce(&mut ParamBuilder)) -> &mut Self {
        let mut sub = ParamBuilder::new();
        f(&mut sub);
        self.raw(id, &sub.finish())
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_and_csm_round_trip() {
        let mut pb = ParamBuilder::new();
        pb.string(1, "TeslaNet").u8(3, 2).u8(4, 149);
        let csm = CsmFrame {
            message_id: 0x5703,
            payload: pb.finish(),
        };
        let pkt = LinkPacket {
            control: CONTROL_ACK,
            seq: 100,
            ack: 1,
            session_id: SESSION_CONTROL,
            payload: csm.encode(),
        };
        let mut wire = pkt.encode();
        let decoded_pkt = LinkPacket::decode_next(&mut wire).unwrap();
        assert_eq!(decoded_pkt.session_id, SESSION_CONTROL);
        let mut payload = decoded_pkt.payload;
        let frames = CsmFrame::decode_all(&mut payload);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].message_id, 0x5703);
        assert_eq!(frames[0].first_param(1).unwrap(), b"TeslaNet\0");
        assert_eq!(frames[0].first_param(4).unwrap(), &[149]);
    }
}
