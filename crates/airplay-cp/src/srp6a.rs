use crate::crypto::{random_bytes, sha512_parts};
use num_bigint::BigUint;
use std::sync::OnceLock;

/// RFC 5054 3072-bit prime modulus N used by Apple AirPlay/HomeKit Pair-Setup.
const N_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183",
    "995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A",
    "85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7AB",
    "F5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D8",
    "7602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208",
    "E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF"
);

const N_BYTES: usize = 384;

fn modulus() -> &'static BigUint {
    static N: OnceLock<BigUint> = OnceLock::new();
    N.get_or_init(|| BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("valid N"))
}

fn generator() -> &'static BigUint {
    static G: OnceLock<BigUint> = OnceLock::new();
    G.get_or_init(|| BigUint::from(5u32))
}

fn pad(val: &BigUint) -> Vec<u8> {
    let bytes = val.to_bytes_be();
    if bytes.len() >= N_BYTES {
        return bytes;
    }
    let mut out = vec![0u8; N_BYTES];
    out[N_BYTES - bytes.len()..].copy_from_slice(&bytes);
    out
}

fn multiplier_k() -> &'static BigUint {
    static K: OnceLock<BigUint> = OnceLock::new();
    K.get_or_init(|| {
        let n_bytes = modulus().to_bytes_be();
        let g_pad = pad(generator());
        BigUint::from_bytes_be(&sha512_parts(&[&n_bytes, &g_pad]))
    })
}

pub struct Srp6aVerifyResult {
    pub session_key: [u8; 64],
    pub server_proof: [u8; 64],
}

pub struct Srp6aSession {
    pub salt: [u8; 16],
    public_b: BigUint,
    identifier: Vec<u8>,
    verifier: BigUint,
    private_b: BigUint,
}

impl Srp6aSession {
    pub fn start(username: &str, password: &str) -> Self {
        let salt = random_bytes::<16>();
        let identifier = username.as_bytes().to_vec();
        let inner = sha512_parts(&[&identifier, b":", password.as_bytes()]);
        let x = BigUint::from_bytes_be(&sha512_parts(&[&salt, &inner]));
        let n = modulus();
        let g = generator();
        let verifier = g.modpow(&x, n);

        let b_bytes = random_bytes::<32>();
        let private_b = BigUint::from_bytes_be(&b_bytes);
        let gb = g.modpow(&private_b, n);
        let kv = (multiplier_k() * &verifier) % n;
        let public_b = (kv + gb) % n;

        Self {
            salt,
            public_b,
            identifier,
            verifier,
            private_b,
        }
    }

    pub fn public_key_b(&self) -> Vec<u8> {
        pad(&self.public_b)
    }

    pub fn verify(&self, public_a_bytes: &[u8], client_proof: &[u8]) -> Option<Srp6aVerifyResult> {
        let a = BigUint::from_bytes_be(public_a_bytes);
        let n = modulus();
        if (&a % n) == BigUint::from(0u32) {
            return None;
        }

        let a_pad = pad(&a);
        let b_pad = pad(&self.public_b);
        let u = BigUint::from_bytes_be(&sha512_parts(&[&a_pad, &b_pad]));

        let vu = self.verifier.modpow(&u, n);
        let avu = (&a * vu) % n;
        let s = avu.modpow(&self.private_b, n);

        // Must hash PAD(S) to match iPhone's SRP-6a computation!
        let session_key = sha512_parts(&[&pad(&s)]);

        let hash_n = sha512_parts(&[&n.to_bytes_be()]);
        let hash_g = sha512_parts(&[&generator().to_bytes_be()]);
        let mut hash_xor = [0u8; 64];
        for i in 0..64 {
            hash_xor[i] = hash_n[i] ^ hash_g[i];
        }
        let hash_id = sha512_parts(&[&self.identifier]);
        let expected_m1 = sha512_parts(&[
            &hash_xor,
            &hash_id,
            &self.salt,
            &a_pad,
            &b_pad,
            &session_key,
        ]);

        if expected_m1.as_slice() != client_proof {
            return None;
        }

        let server_proof = sha512_parts(&[&a_pad, client_proof, &session_key]);
        Some(Srp6aVerifyResult {
            session_key,
            server_proof,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srp6a_server_verifies_valid_client_exchange() {
        let server = Srp6aSession::start("Pair-Setup", "3939");
        let n = modulus();
        let g = generator();

        // Simulate iPhone client side
        let a_priv = BigUint::from_bytes_be(&random_bytes::<32>());
        let a_pub = g.modpow(&a_priv, n);
        let a_pad = pad(&a_pub);
        let b_pad = server.public_key_b();
        let b_pub = BigUint::from_bytes_be(&b_pad);

        let u = BigUint::from_bytes_be(&sha512_parts(&[&a_pad, &b_pad]));
        let inner = sha512_parts(&[b"Pair-Setup", b":", b"3939"]);
        let x = BigUint::from_bytes_be(&sha512_parts(&[&server.salt, &inner]));
        let gx = g.modpow(&x, n);
        let kgx = (multiplier_k() * gx) % n;
        let base = if b_pub >= kgx {
            &b_pub - &kgx
        } else {
            (&b_pub + n) - &kgx
        };
        let exp = &a_priv + (&u * &x);
        let s = base.modpow(&exp, n);
        let k_client = sha512_parts(&[&pad(&s)]);

        let hn = sha512_parts(&[&n.to_bytes_be()]);
        let hg = sha512_parts(&[&g.to_bytes_be()]);
        let mut hxor = [0u8; 64];
        for i in 0..64 {
            hxor[i] = hn[i] ^ hg[i];
        }
        let hid = sha512_parts(&[b"Pair-Setup"]);
        let m1 = sha512_parts(&[&hxor, &hid, &server.salt, &a_pad, &b_pad, &k_client]);

        let res = server
            .verify(&a_pad, &m1)
            .expect("SRP-6a proof should verify");
        assert_eq!(res.session_key, k_client);
        let expected_m2 = sha512_parts(&[&a_pad, &m1, &k_client]);
        assert_eq!(res.server_proof, expected_m2);
    }
}
