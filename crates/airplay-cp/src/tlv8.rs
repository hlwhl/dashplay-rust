use std::collections::HashMap;

const SEPARATOR_TYPE: u8 = 0xff;
const MAX_FRAGMENT: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tlv8Item {
    pub tag: u8,
    pub value: Vec<u8>,
}

impl Tlv8Item {
    pub fn new(tag: u8, value: impl Into<Vec<u8>>) -> Self {
        Self {
            tag,
            value: value.into(),
        }
    }
}

pub fn encode(items: &[Tlv8Item]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev_tag: Option<u8> = None;
    for item in items {
        if prev_tag == Some(item.tag) {
            out.push(SEPARATOR_TYPE);
            out.push(0);
        }
        let mut offset = 0;
        loop {
            let chunk_len = MAX_FRAGMENT.min(item.value.len().saturating_sub(offset));
            out.push(item.tag);
            out.push(chunk_len as u8);
            out.extend_from_slice(&item.value[offset..offset + chunk_len]);
            offset += chunk_len;
            if offset >= item.value.len() {
                break;
            }
        }
        prev_tag = Some(item.tag);
    }
    out
}

pub fn decode(buf: &[u8]) -> HashMap<u8, Vec<u8>> {
    let mut out: HashMap<u8, Vec<u8>> = HashMap::new();
    let mut pos = 0;
    let mut last_tag: Option<u8> = None;
    let mut last_len: usize = 0;
    while pos + 2 <= buf.len() {
        let tag = buf[pos];
        let len = buf[pos + 1] as usize;
        pos += 2;
        if pos + len > buf.len() {
            break;
        }
        let val = &buf[pos..pos + len];
        pos += len;
        if last_tag == Some(tag) && last_len == MAX_FRAGMENT {
            out.entry(tag).or_default().extend_from_slice(val);
        } else {
            out.insert(tag, val.to_vec());
        }
        last_tag = Some(tag);
        last_len = len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tlv8_handles_fragmentation_above_255_bytes() {
        let big = vec![0xABu8; 400];
        let encoded = encode(&[Tlv8Item::new(0x06, vec![2]), Tlv8Item::new(0x03, big.clone())]);
        let decoded = decode(&encoded);
        assert_eq!(decoded.get(&0x06).unwrap(), &vec![2]);
        assert_eq!(decoded.get(&0x03).unwrap(), &big);
    }
}
