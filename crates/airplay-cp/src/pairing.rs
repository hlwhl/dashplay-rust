use crate::crypto::{
    aes128_ctr_apply, chacha_open, chacha_seal, ed25519_generate, ed25519_sign, ed25519_verify,
    hkdf_sha512, nonce_label, sha1_parts, sha256_parts, x25519_generate, x25519_shared,
};
use crate::srp6a::Srp6aSession;
use crate::tlv8::{self, Tlv8Item};
use core_traits::MfiProvider;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use uuid::Uuid;

const TAG_IDENTIFIER: u8 = 0x01;
const TAG_SALT: u8 = 0x02;
const TAG_PUBLIC_KEY: u8 = 0x03;
const TAG_PROOF: u8 = 0x04;
const TAG_ENCRYPTED_DATA: u8 = 0x05;
const TAG_STATE: u8 = 0x06;
const TAG_ERROR: u8 = 0x07;
const TAG_SIGNATURE: u8 = 0x0a;
const ERR_AUTHENTICATION: u8 = 0x02;

/// Persistent accessory Ed25519 identity + pairing UUID (`pi` / `pk` in mDNS and iAP2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AirPlayIdentity {
    pub pairing_id: String,
    pub private_key_hex: String,
    pub public_key_hex: String,
}

impl AirPlayIdentity {
    pub fn generate() -> Self {
        let (sk, pk) = ed25519_generate();
        Self {
            pairing_id: Uuid::new_v4().to_string(),
            private_key_hex: hex::encode(sk),
            public_key_hex: hex::encode(pk),
        }
    }

    pub fn load_or_create(path: &Path) -> Self {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(id) = serde_json::from_str::<Self>(&raw) {
                if id.private_key().is_some() && id.public_key().is_some() {
                    return id;
                }
            }
        }
        let id = Self::generate();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&id) {
            let _ = std::fs::write(path, json);
        }
        id
    }

    pub fn private_key(&self) -> Option<[u8; 32]> {
        hex::decode(&self.private_key_hex).ok()?.try_into().ok()
    }

    pub fn public_key(&self) -> Option<[u8; 32]> {
        hex::decode(&self.public_key_hex).ok()?.try_into().ok()
    }
}

/// Persistent store of paired iPhone controller long-term Ed25519 public keys.
#[derive(Debug, Clone)]
pub struct PairingStore {
    path: Option<PathBuf>,
    entries: Arc<RwLock<HashMap<String, Vec<u8>>>>,
}

impl PairingStore {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn load_or_create(path: PathBuf) -> Self {
        let mut map = HashMap::new();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(hex_map) = serde_json::from_str::<HashMap<String, String>>(&raw) {
                for (k, v) in hex_map {
                    if let Ok(bytes) = hex::decode(v) {
                        map.insert(k, bytes);
                    }
                }
            }
        }
        Self {
            path: Some(path),
            entries: Arc::new(RwLock::new(map)),
        }
    }

    pub fn save(&self, controller_id: String, ltpk: Vec<u8>) {
        let snapshot: HashMap<String, String> = {
            let mut guard = self.entries.write().unwrap();
            guard.insert(controller_id, ltpk);
            guard
                .iter()
                .map(|(k, v)| (k.clone(), hex::encode(v)))
                .collect()
        };
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
                let _ = std::fs::write(path, json);
            }
        }
    }

    pub fn get(&self, controller_id: &str) -> Option<Vec<u8>> {
        self.entries.read().unwrap().get(controller_id).cloned()
    }
}

fn tlv_err(state: u8) -> Vec<u8> {
    tlv8::encode(&[
        Tlv8Item::new(TAG_STATE, vec![state]),
        Tlv8Item::new(TAG_ERROR, vec![ERR_AUTHENTICATION]),
    ])
}

/// CarPlay `/pair-setup` responder (unauthenticated SRP-6a with fixed code "3939").
pub struct PairSetup {
    identity: AirPlayIdentity,
    pairings: PairingStore,
    srp: Option<Srp6aSession>,
    session_key: Option<[u8; 64]>,
    pub complete: bool,
}

impl PairSetup {
    pub fn new(identity: AirPlayIdentity, pairings: PairingStore) -> Self {
        Self {
            identity,
            pairings,
            srp: None,
            session_key: None,
            complete: false,
        }
    }

    pub fn handle(&mut self, body: &[u8]) -> Vec<u8> {
        let tlv = tlv8::decode(body);
        let state = tlv.get(&TAG_STATE).and_then(|v| v.first().copied()).unwrap_or(0);
        match state {
            1 => self.m2(),
            3 => self.m4(&tlv),
            5 => self.m6(&tlv),
            _ => tlv_err(state),
        }
    }

    fn m2(&mut self) -> Vec<u8> {
        let srp = Srp6aSession::start("Pair-Setup", "3939");
        let pub_b = srp.public_key_b();
        let salt = srp.salt.to_vec();
        self.srp = Some(srp);
        tlv8::encode(&[
            Tlv8Item::new(TAG_STATE, vec![2]),
            Tlv8Item::new(TAG_PUBLIC_KEY, pub_b),
            Tlv8Item::new(TAG_SALT, salt),
        ])
    }

    fn m4(&mut self, tlv: &HashMap<u8, Vec<u8>>) -> Vec<u8> {
        let (Some(srp), Some(pub_a), Some(proof)) = (
            self.srp.as_ref(),
            tlv.get(&TAG_PUBLIC_KEY),
            tlv.get(&TAG_PROOF),
        ) else {
            return tlv_err(4);
        };
        let Some(res) = srp.verify(pub_a, proof) else {
            return tlv_err(4);
        };
        self.session_key = Some(res.session_key);
        tlv8::encode(&[
            Tlv8Item::new(TAG_STATE, vec![4]),
            Tlv8Item::new(TAG_PROOF, res.server_proof.to_vec()),
        ])
    }

    fn m6(&mut self, tlv: &HashMap<u8, Vec<u8>>) -> Vec<u8> {
        let (Some(key), Some(encrypted)) = (self.session_key, tlv.get(&TAG_ENCRYPTED_DATA)) else {
            return tlv_err(6);
        };

        let enc_key = hkdf_sha512(&key, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info");
        let Ok(plain) = chacha_open(&enc_key, &nonce_label("PS-Msg05"), encrypted, &[]) else {
            return tlv_err(6);
        };
        let sub = tlv8::decode(&plain);
        let (Some(ctrl_id), Some(ctrl_ltpk), Some(ctrl_sig)) = (
            sub.get(&TAG_IDENTIFIER),
            sub.get(&TAG_PUBLIC_KEY),
            sub.get(&TAG_SIGNATURE),
        ) else {
            return tlv_err(6);
        };

        let ctrl_sign_key = hkdf_sha512(
            &key,
            b"Pair-Setup-Controller-Sign-Salt",
            b"Pair-Setup-Controller-Sign-Info",
        );
        let mut ctrl_msg = Vec::with_capacity(ctrl_sign_key.len() + ctrl_id.len() + ctrl_ltpk.len());
        ctrl_msg.extend_from_slice(&ctrl_sign_key);
        ctrl_msg.extend_from_slice(ctrl_id);
        ctrl_msg.extend_from_slice(ctrl_ltpk);
        if !ed25519_verify(ctrl_ltpk, &ctrl_msg, ctrl_sig) {
            return tlv_err(6);
        }

        let ctrl_id_str = String::from_utf8_lossy(ctrl_id).to_string();
        self.pairings.save(ctrl_id_str, ctrl_ltpk.clone());

        let (Some(acc_sk), Some(acc_pk)) = (self.identity.private_key(), self.identity.public_key()) else {
            return tlv_err(6);
        };
        let acc_id = self.identity.pairing_id.as_bytes();
        let acc_sign_key = hkdf_sha512(
            &key,
            b"Pair-Setup-Accessory-Sign-Salt",
            b"Pair-Setup-Accessory-Sign-Info",
        );
        let mut acc_msg = Vec::with_capacity(acc_sign_key.len() + acc_id.len() + acc_pk.len());
        acc_msg.extend_from_slice(&acc_sign_key);
        acc_msg.extend_from_slice(acc_id);
        acc_msg.extend_from_slice(&acc_pk);
        let acc_sig = ed25519_sign(acc_sk, &acc_msg);

        let sub_resp = tlv8::encode(&[
            Tlv8Item::new(TAG_IDENTIFIER, acc_id.to_vec()),
            Tlv8Item::new(TAG_PUBLIC_KEY, acc_pk.to_vec()),
            Tlv8Item::new(TAG_SIGNATURE, acc_sig.to_vec()),
        ]);
        let sealed = chacha_seal(&enc_key, &nonce_label("PS-Msg06"), &sub_resp, &[]);
        self.complete = true;
        tlv8::encode(&[
            Tlv8Item::new(TAG_STATE, vec![6]),
            Tlv8Item::new(TAG_ENCRYPTED_DATA, sealed),
        ])
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ControlKeys {
    pub read_key: [u8; 32],
    pub write_key: [u8; 32],
}

/// CarPlay `/pair-verify` responder (X25519 + Ed25519 -> Control/Event/DataStream keys).
pub struct PairVerify {
    identity: AirPlayIdentity,
    pairings: PairingStore,
    own_eph_pub: Option<[u8; 32]>,
    client_eph_pub: Option<[u8; 32]>,
    pub shared_secret: Option<[u8; 32]>,
    encryption_key: Option<[u8; 32]>,
    pub control_keys: Option<ControlKeys>,
    pub is_verified: bool,
    pub controller_id: Option<String>,
}

impl PairVerify {
    pub fn new(identity: AirPlayIdentity, pairings: PairingStore) -> Self {
        Self {
            identity,
            pairings,
            own_eph_pub: None,
            client_eph_pub: None,
            shared_secret: None,
            encryption_key: None,
            control_keys: None,
            is_verified: false,
            controller_id: None,
        }
    }

    pub fn handle(&mut self, body: &[u8]) -> Vec<u8> {
        let tlv = tlv8::decode(body);
        let state = tlv.get(&TAG_STATE).and_then(|v| v.first().copied()).unwrap_or(0);
        match state {
            1 => self.m2(&tlv),
            3 => self.m4(&tlv),
            _ => tlv_err(state),
        }
    }

    fn m2(&mut self, tlv: &HashMap<u8, Vec<u8>>) -> Vec<u8> {
        let Some(client_pub_vec) = tlv.get(&TAG_PUBLIC_KEY) else {
            return tlv_err(2);
        };
        let Ok(client_pub): Result<[u8; 32], _> = client_pub_vec.as_slice().try_into() else {
            return tlv_err(2);
        };
        let (own_sk, own_pk) = x25519_generate();
        let shared = x25519_shared(own_sk, client_pub);
        let enc_key = hkdf_sha512(&shared, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info");

        let Some(acc_sk) = self.identity.private_key() else {
            return tlv_err(2);
        };
        let acc_id = self.identity.pairing_id.as_bytes();
        let mut msg = Vec::with_capacity(32 + acc_id.len() + 32);
        msg.extend_from_slice(&own_pk);
        msg.extend_from_slice(acc_id);
        msg.extend_from_slice(&client_pub);
        let sig = ed25519_sign(acc_sk, &msg);

        let sub = tlv8::encode(&[
            Tlv8Item::new(TAG_IDENTIFIER, acc_id.to_vec()),
            Tlv8Item::new(TAG_SIGNATURE, sig.to_vec()),
        ]);
        let sealed = chacha_seal(&enc_key, &nonce_label("PV-Msg02"), &sub, &[]);

        self.own_eph_pub = Some(own_pk);
        self.client_eph_pub = Some(client_pub);
        self.shared_secret = Some(shared);
        self.encryption_key = Some(enc_key);

        tlv8::encode(&[
            Tlv8Item::new(TAG_STATE, vec![2]),
            Tlv8Item::new(TAG_PUBLIC_KEY, own_pk.to_vec()),
            Tlv8Item::new(TAG_ENCRYPTED_DATA, sealed),
        ])
    }

    fn m4(&mut self, tlv: &HashMap<u8, Vec<u8>>) -> Vec<u8> {
        let (Some(encrypted), Some(enc_key), Some(shared), Some(own_pub), Some(client_pub)) = (
            tlv.get(&TAG_ENCRYPTED_DATA),
            self.encryption_key,
            self.shared_secret,
            self.own_eph_pub,
            self.client_eph_pub,
        ) else {
            return tlv_err(4);
        };

        let Ok(plain) = chacha_open(&enc_key, &nonce_label("PV-Msg03"), encrypted, &[]) else {
            return tlv_err(4);
        };
        let sub = tlv8::decode(&plain);
        let (Some(ctrl_id), Some(ctrl_sig)) = (sub.get(&TAG_IDENTIFIER), sub.get(&TAG_SIGNATURE))
        else {
            return tlv_err(4);
        };
        let ctrl_id_str = String::from_utf8_lossy(ctrl_id).to_string();
        let Some(ctrl_ltpk) = self.pairings.get(&ctrl_id_str) else {
            return tlv_err(4);
        };

        let mut msg = Vec::with_capacity(32 + ctrl_id.len() + 32);
        msg.extend_from_slice(&client_pub);
        msg.extend_from_slice(ctrl_id);
        msg.extend_from_slice(&own_pub);
        if !ed25519_verify(&ctrl_ltpk, &msg, ctrl_sig) {
            return tlv_err(4);
        }

        let read_key = hkdf_sha512(&shared, b"Control-Salt", b"Control-Write-Encryption-Key");
        let write_key = hkdf_sha512(&shared, b"Control-Salt", b"Control-Read-Encryption-Key");
        self.control_keys = Some(ControlKeys { read_key, write_key });
        self.is_verified = true;
        self.controller_id = Some(ctrl_id_str);

        tlv8::encode(&[Tlv8Item::new(TAG_STATE, vec![4])])
    }
}

/// CarPlay `/auth-setup` MFiSAP responder (X25519 + AES-128-CTR encrypted MFi signature).
pub fn handle_auth_setup(body: &[u8], mfi: &dyn MfiProvider) -> Option<Vec<u8>> {
    if body.len() != 33 || body[0] != 0x01 || !mfi.is_ready() {
        return None;
    }
    let peer_pub: [u8; 32] = body[1..33].try_into().ok()?;
    let (own_sk, own_pk) = x25519_generate();
    let shared = x25519_shared(own_sk, peer_pub);
    if shared.iter().all(|&b| b == 0) {
        return None;
    }

    let aes_key_full = sha1_parts(&[b"AES-KEY", &shared]);
    let aes_iv_full = sha1_parts(&[b"AES-IV", &shared]);
    let aes_key: [u8; 16] = aes_key_full[..16].try_into().ok()?;
    let aes_iv: [u8; 16] = aes_iv_full[..16].try_into().ok()?;

    let cert = mfi.certificate_der().ok()?;
    let signature = if mfi.protocol_major() == 2 {
        let digest = sha1_parts(&[&own_pk, &peer_pub]);
        mfi.sign_prehash(&digest).ok()?
    } else {
        let digest = sha256_parts(&[&own_pk, &peer_pub]);
        mfi.sign_prehash(&digest).ok()?
    };

    let enc_sig = aes128_ctr_apply(&aes_key, &aes_iv, &signature);

    let mut out = Vec::with_capacity(32 + 4 + cert.len() + 4 + enc_sig.len());
    out.extend_from_slice(&own_pk);
    out.extend_from_slice(&(cert.len() as u32).to_be_bytes());
    out.extend_from_slice(cert);
    out.extend_from_slice(&(enc_sig.len() as u32).to_be_bytes());
    out.extend_from_slice(&enc_sig);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_verify_round_trip_derives_control_keys() {
        let acc_id = AirPlayIdentity::generate();
        let (ctrl_sk, ctrl_pk) = ed25519_generate();
        let store = PairingStore::in_memory();
        store.save("iphone-test-id".into(), ctrl_pk.to_vec());

        let mut verifier = PairVerify::new(acc_id.clone(), store);

        // Client M1
        let (cli_eph_sk, cli_eph_pk) = x25519_generate();
        let m1 = tlv8::encode(&[
            Tlv8Item::new(TAG_STATE, vec![1]),
            Tlv8Item::new(TAG_PUBLIC_KEY, cli_eph_pk.to_vec()),
        ]);
        let m2_raw = verifier.handle(&m1);
        let m2 = tlv8::decode(&m2_raw);
        assert_eq!(m2.get(&TAG_STATE).unwrap(), &vec![2]);
        let srv_eph_pk: [u8; 32] = m2.get(&TAG_PUBLIC_KEY).unwrap().as_slice().try_into().unwrap();

        // Client verifies M2 and sends M3
        let shared = x25519_shared(cli_eph_sk, srv_eph_pk);
        let enc_key = hkdf_sha512(&shared, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info");
        let sub_m2 = tlv8::decode(
            &chacha_open(&enc_key, &nonce_label("PV-Msg02"), m2.get(&TAG_ENCRYPTED_DATA).unwrap(), &[]).unwrap(),
        );
        assert_eq!(sub_m2.get(&TAG_IDENTIFIER).unwrap(), acc_id.pairing_id.as_bytes());

        let mut cli_msg = Vec::new();
        cli_msg.extend_from_slice(&cli_eph_pk);
        cli_msg.extend_from_slice(b"iphone-test-id");
        cli_msg.extend_from_slice(&srv_eph_pk);
        let cli_sig = ed25519_sign(ctrl_sk, &cli_msg);
        let sub_m3 = tlv8::encode(&[
            Tlv8Item::new(TAG_IDENTIFIER, b"iphone-test-id".to_vec()),
            Tlv8Item::new(TAG_SIGNATURE, cli_sig.to_vec()),
        ]);
        let sealed_m3 = chacha_seal(&enc_key, &nonce_label("PV-Msg03"), &sub_m3, &[]);
        let m3 = tlv8::encode(&[
            Tlv8Item::new(TAG_STATE, vec![3]),
            Tlv8Item::new(TAG_ENCRYPTED_DATA, sealed_m3),
        ]);
        let m4_raw = verifier.handle(&m3);
        let m4 = tlv8::decode(&m4_raw);
        assert_eq!(m4.get(&TAG_STATE).unwrap(), &vec![4]);
        assert!(verifier.is_verified);
        assert!(verifier.control_keys.is_some());
    }
}
