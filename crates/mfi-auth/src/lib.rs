use core_traits::{MfiError, MfiProvider};
use p256::ecdsa::signature::hazmat::PrehashSigner;
use p256::ecdsa::{Signature as P256Signature, SigningKey as P256SigningKey};
use pkcs8::DecodePrivateKey;
use rsa::pkcs1v15::SigningKey as RsaSigningKey;
use rsa::RsaPrivateKey;
use sha1::Sha1;
use sha2::Sha256;
use signature::SignatureEncoding;
use std::path::Path;

const MAX_FILE_BYTES: usize = 32 * 1024;

enum KeyKind {
    /// MFi v3: NIST P-256 ECDSA key, signs 32-byte pre-hashed digest -> 64-byte raw r||s.
    EcP256(P256SigningKey),
    /// MFi v2: RSA key, PKCS#1 v1.5 signing over pre-hashed digest.
    Rsa(RsaPrivateKey),
}

/// Offline file-backed MFi provider reading user-supplied `identity.pk8` and `certificate.p7b`.
/// Automatically detects P-256 ECDSA (MFi v3) or RSA (MFi v2). Never bundles any keys.
pub struct OfflineFileMfi {
    key: KeyKind,
    certificate: Vec<u8>,
}

impl OfflineFileMfi {
    pub fn load_from_dir(dir: &Path) -> Result<Self, MfiError> {
        let key_path = dir.join("identity.pk8");
        let cert_path = dir.join("certificate.p7b");

        if !key_path.exists() || !cert_path.exists() {
            return Err(MfiError::MissingFiles(dir.display().to_string()));
        }

        let key_bytes = read_bounded(&key_path, "identity.pk8")?;
        let cert_bytes = read_bounded(&cert_path, "certificate.p7b")?;
        Self::from_bytes(&key_bytes, cert_bytes)
    }

    pub fn from_bytes(key_bytes: &[u8], certificate: Vec<u8>) -> Result<Self, MfiError> {
        if certificate.is_empty() {
            return Err(MfiError::InvalidFormat("certificate.p7b is empty".into()));
        }

        let is_pem = key_bytes.starts_with(b"-----BEGIN");
        let pem_str = if is_pem {
            Some(
                std::str::from_utf8(key_bytes)
                    .map_err(|e| MfiError::InvalidFormat(format!("invalid UTF-8 PEM: {e}")))?,
            )
        } else {
            None
        };

        // Try P-256 ECDSA first (MFi v3 standard for offline-mfi)
        let p256_res = match pem_str {
            Some(s) => P256SigningKey::from_pkcs8_pem(s),
            None => P256SigningKey::from_pkcs8_der(key_bytes),
        };
        if let Ok(ec_key) = p256_res {
            return Ok(Self {
                key: KeyKind::EcP256(ec_key),
                certificate,
            });
        }

        // Fallback to RSA (MFi v2)
        let rsa_res = match pem_str {
            Some(s) => RsaPrivateKey::from_pkcs8_pem(s),
            None => RsaPrivateKey::from_pkcs8_der(key_bytes),
        };
        if let Ok(rsa_key) = rsa_res {
            return Ok(Self {
                key: KeyKind::Rsa(rsa_key),
                certificate,
            });
        }

        Err(MfiError::InvalidFormat(
            "identity.pk8 is neither a valid P-256 ECDSA nor RSA PKCS#8 private key".into(),
        ))
    }
}

fn read_bounded(path: &Path, label: &str) -> Result<Vec<u8>, MfiError> {
    let data = std::fs::read(path)
        .map_err(|e| MfiError::InvalidFormat(format!("read {label}: {e}")))?;
    if data.is_empty() || data.len() > MAX_FILE_BYTES {
        return Err(MfiError::InvalidFormat(format!(
            "{label} size {} out of valid bounds (1..={MAX_FILE_BYTES})",
            data.len()
        )));
    }
    Ok(data)
}

impl MfiProvider for OfflineFileMfi {
    fn is_ready(&self) -> bool {
        true
    }

    fn protocol_major(&self) -> u8 {
        match self.key {
            KeyKind::EcP256(_) => 3,
            KeyKind::Rsa(_) => 2,
        }
    }

    fn certificate_der(&self) -> Result<&[u8], MfiError> {
        Ok(&self.certificate)
    }

    fn sign_prehash(&self, digest: &[u8]) -> Result<Vec<u8>, MfiError> {
        match &self.key {
            KeyKind::EcP256(sk) => {
                if digest.len() != 32 {
                    return Err(MfiError::SigningFailed(format!(
                        "MFi v3 P-256 expects 32-byte digest, got {}",
                        digest.len()
                    )));
                }
                let sig: P256Signature = sk
                    .sign_prehash(digest)
                    .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
                // Raw 64-byte r || s (exact format expected by Apple iAP2 & AirPlay /auth-setup)
                Ok(sig.to_bytes().to_vec())
            }
            KeyKind::Rsa(sk) => match digest.len() {
                20 => {
                    let signing = RsaSigningKey::<Sha1>::new(sk.clone());
                    let sig = signing
                        .sign_prehash(digest)
                        .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
                    Ok(sig.to_vec())
                }
                32 => {
                    let signing = RsaSigningKey::<Sha256>::new(sk.clone());
                    let sig = signing
                        .sign_prehash(digest)
                        .map_err(|e| MfiError::SigningFailed(e.to_string()))?;
                    Ok(sig.to_vec())
                }
                n => Err(MfiError::SigningFailed(format!(
                    "MFi v2 RSA expects 20 or 32-byte digest, got {n}"
                ))),
            },
        }
    }
}

/// Graceful placeholder when identity files have not yet been supplied by the user.
pub struct UnconfiguredMfi {
    dir: String,
}

impl UnconfiguredMfi {
    pub fn new(dir: impl Into<String>) -> Self {
        Self { dir: dir.into() }
    }
}

impl MfiProvider for UnconfiguredMfi {
    fn is_ready(&self) -> bool {
        false
    }

    fn protocol_major(&self) -> u8 {
        3
    }

    fn certificate_der(&self) -> Result<&[u8], MfiError> {
        Err(MfiError::MissingFiles(self.dir.clone()))
    }

    fn sign_prehash(&self, _digest: &[u8]) -> Result<Vec<u8>, MfiError> {
        Err(MfiError::MissingFiles(self.dir.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::hazmat::PrehashVerifier;
    use p256::ecdsa::VerifyingKey as P256VerifyingKey;
    use pkcs8::EncodePrivateKey;
    use rand_core::OsRng;

    #[test]
    fn ephemeral_p256_key_signs_prehash_into_raw_64_bytes() {
        let sk = P256SigningKey::random(&mut OsRng);
        let vk = P256VerifyingKey::from(&sk);
        let der = sk.to_pkcs8_der().expect("pkcs8 der");

        let provider =
            OfflineFileMfi::from_bytes(der.as_bytes(), vec![0x30, 0x82, 0x01, 0x00]).unwrap();
        assert!(provider.is_ready());
        assert_eq!(provider.protocol_major(), 3);

        let digest = [0x42u8; 32];
        let raw_sig = provider.sign_prehash(&digest).unwrap();
        assert_eq!(raw_sig.len(), 64);

        let parsed = P256Signature::from_slice(&raw_sig).unwrap();
        vk.verify_prehash(&digest, &parsed).unwrap();
    }

    #[test]
    fn ephemeral_rsa_key_signs_sha1_prehash() {
        let mut rng = OsRng;
        let priv_key = RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let der = priv_key.to_pkcs8_der().unwrap();

        let provider =
            OfflineFileMfi::from_bytes(der.as_bytes(), vec![0x30, 0x82, 0x01, 0x00]).unwrap();
        assert_eq!(provider.protocol_major(), 2);

        let digest20 = [0x11u8; 20];
        let sig = provider.sign_prehash(&digest20).unwrap();
        assert_eq!(sig.len(), 128);
    }
}
