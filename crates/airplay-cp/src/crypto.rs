use aes::Aes128;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    OsRng.fill_bytes(&mut out);
    out
}

pub fn x25519_generate() -> ([u8; 32], [u8; 32]) {
    let secret = X25519Secret::random_from_rng(OsRng);
    let public = X25519Public::from(&secret);
    (secret.to_bytes(), public.to_bytes())
}

pub fn x25519_shared(private_raw: [u8; 32], peer_public_raw: [u8; 32]) -> [u8; 32] {
    let secret = X25519Secret::from(private_raw);
    let peer = X25519Public::from(peer_public_raw);
    secret.diffie_hellman(&peer).to_bytes()
}

pub fn ed25519_generate() -> ([u8; 32], [u8; 32]) {
    let sk = SigningKey::generate(&mut OsRng);
    let vk = sk.verifying_key();
    (sk.to_bytes(), vk.to_bytes())
}

pub fn ed25519_sign(private_raw: [u8; 32], data: &[u8]) -> [u8; 64] {
    let sk = SigningKey::from_bytes(&private_raw);
    sk.sign(data).to_bytes()
}

pub fn ed25519_verify(public_raw: &[u8], data: &[u8], sig_raw: &[u8]) -> bool {
    let Ok(pk_arr): Result<[u8; 32], _> = public_raw.try_into() else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_raw.try_into() else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk_arr) else {
        return false;
    };
    let sig = Signature::from_bytes(&sig_arr);
    vk.verify(data, &sig).is_ok()
}

pub fn hkdf_sha512(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha512>::new(Some(salt), ikm);
    let mut okm = [0u8; 32];
    hk.expand(info, &mut okm)
        .expect("32-byte HKDF-SHA512 output is always valid");
    okm
}

pub fn sha512_parts(parts: &[&[u8]]) -> [u8; 64] {
    let mut hasher = Sha512::new();
    for p in parts {
        hasher.update(p);
    }
    hasher.finalize().into()
}

pub fn sha256_parts(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for p in parts {
        hasher.update(p);
    }
    hasher.finalize().into()
}

pub fn sha1_parts(parts: &[&[u8]]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    for p in parts {
        hasher.update(p);
    }
    hasher.finalize().into()
}

/// 12-byte HAP nonce: 4 zero bytes + 8-byte little-endian counter.
pub fn nonce64(counter: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[4..12].copy_from_slice(&counter.to_le_bytes());
    out
}

/// 12-byte HAP nonce: 4 zero bytes + up to 8 ASCII label bytes (e.g. "PS-Msg05").
pub fn nonce_label(label: &str) -> [u8; 12] {
    let mut out = [0u8; 12];
    let bytes = label.as_bytes();
    let n = bytes.len().min(8);
    out[4..4 + n].copy_from_slice(&bytes[..n]);
    out
}

pub fn chacha_seal(key: &[u8; 32], nonce: &[u8; 12], plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("ChaCha20Poly1305 seal failed")
}

pub fn chacha_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    ciphertext_and_tag: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext_and_tag,
                aad,
            },
        )
        .map_err(|_| "ChaCha20Poly1305 authentication failed")
}

pub fn aes128_ctr_apply(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let mut cipher = Aes128Ctr::new(key.into(), iv.into());
    cipher.apply_keystream(&mut out);
    out
}

/// ChaCha20-Poly1305 framing for the CarPlay RTSP control and reverse event channels.
/// Wire format: `[u16 le length][ciphertext][16-byte poly1305 tag]`, with the 2-byte length as AAD.
#[derive(Debug, Clone)]
pub struct ControlCipher {
    read_key: [u8; 32],
    write_key: [u8; 32],
    read_counter: u64,
    write_counter: u64,
}

impl ControlCipher {
    const HEADER_SIZE: usize = 2;
    const TAG_SIZE: usize = 16;
    const MAX_PAYLOAD: usize = 0x4000;

    pub fn new(read_key: [u8; 32], write_key: [u8; 32]) -> Self {
        Self {
            read_key,
            write_key,
            read_counter: 0,
            write_counter: 0,
        }
    }

    /// Decrypts as many complete frames as available in `buf`, returning `(plaintext, unconsumed_tail)`.
    pub fn decrypt(&mut self, buf: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
        let mut out = Vec::new();
        let mut offset = 0;
        while buf.len().saturating_sub(offset) >= Self::HEADER_SIZE {
            let len = u16::from_le_bytes([buf[offset], buf[offset + 1]]) as usize;
            let frame_end = offset + Self::HEADER_SIZE + len + Self::TAG_SIZE;
            if buf.len() < frame_end {
                break;
            }
            let aad = &buf[offset..offset + Self::HEADER_SIZE];
            let ct = &buf[offset + Self::HEADER_SIZE..frame_end];
            let plain = chacha_open(&self.read_key, &nonce64(self.read_counter), ct, aad)?;
            self.read_counter += 1;
            out.extend_from_slice(&plain);
            offset = frame_end;
        }
        Ok((out, buf[offset..].to_vec()))
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plaintext.len() + 32);
        let mut offset = 0;
        loop {
            let end = (offset + Self::MAX_PAYLOAD).min(plaintext.len());
            let chunk = &plaintext[offset..end];
            let header = (chunk.len() as u16).to_le_bytes();
            let sealed = chacha_seal(&self.write_key, &nonce64(self.write_counter), chunk, &header);
            self.write_counter += 1;
            out.extend_from_slice(&header);
            out.extend_from_slice(&sealed);
            offset = end;
            if offset >= plaintext.len() {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_cipher_round_trip_handles_fragmented_reads() {
        let k1 = [0x11u8; 32];
        let k2 = [0x22u8; 32];
        let mut server = ControlCipher::new(k1, k2);
        let mut client = ControlCipher::new(k2, k1);

        let wire = server.encrypt(b"GET /info RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        let split = wire.len() / 2;
        let (p1, rem1) = client.decrypt(&wire[..split]).unwrap();
        assert!(p1.is_empty());
        assert_eq!(rem1.len(), split);

        let mut combined = rem1;
        combined.extend_from_slice(&wire[split..]);
        let (p2, rem2) = client.decrypt(&combined).unwrap();
        assert_eq!(p2, b"GET /info RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        assert!(rem2.is_empty());
    }
}
