//! SRP-6a client for AirPlay 2 transient pairing.
//!
//! This is the HomeKit variant: RFC 5054 3072-bit group, g = 5, SHA-512,
//! username `Pair-Setup` and the PIN `3939`. It differs from textbook SRP in
//! three ways: k and u hash values padded to 384 bytes, the session key is the
//! hash of S, and the proofs use minimal big-endian bytes.

use aws_lc_rs::digest::{self, SHA512};
use num_bigint::BigUint;

const USERNAME: &str = "Pair-Setup";
const PASSWORD: &str = "3939";
const N_LEN: usize = 384;

/// RFC 5054 3072-bit group prime, big-endian hex.
const N_HEX: &str = "\
FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B\
139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485\
B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1F\
E649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23\
DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32\
905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF69558\
17183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521\
ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D7\
1E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B1817\
7B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82\
D120A93AD2CAFFFFFFFFFFFFFFFF";

fn h(parts: &[&[u8]]) -> [u8; 64] {
    let mut ctx = digest::Context::new(&SHA512);
    for p in parts {
        ctx.update(p);
    }
    let mut out = [0u8; 64];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

/// Big-endian bytes, left-padded with zeros to 384 bytes.
fn pad(n: &BigUint) -> Vec<u8> {
    let bytes = n.to_bytes_be();
    let mut out = vec![0u8; N_LEN.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes);
    out
}

fn eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The client side of one pair-setup exchange.
pub struct SrpClient {
    n: BigUint,
    g: BigUint,
    a: BigUint,
    big_a: BigUint,
    session_key: Option<[u8; 64]>,
    /// The proof M1 and A, kept to check the receiver's HAMK.
    m1: Option<[u8; 64]>,
}

impl SrpClient {
    /// Start with a random 32-byte private exponent.
    pub fn new() -> SrpClient {
        let mut a = [0u8; 32];
        aws_lc_rs::rand::fill(&mut a).expect("system random source");
        SrpClient::with_secret(&a)
    }

    /// Start with a chosen private exponent. For tests.
    pub fn with_secret(a: &[u8]) -> SrpClient {
        let n = BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("valid N");
        let g = BigUint::from(5u32);
        let a = BigUint::from_bytes_be(a);
        let big_a = g.modpow(&a, &n);
        SrpClient {
            n,
            g,
            a,
            big_a,
            session_key: None,
            m1: None,
        }
    }

    /// The public value A as minimal big-endian bytes.
    pub fn public_a(&self) -> Vec<u8> {
        self.big_a.to_bytes_be()
    }

    /// Take the receiver's salt and public value B, derive the session key and
    /// return the client proof M1. Fails when B is a multiple of N.
    pub fn process(&mut self, salt: &[u8], b: &[u8]) -> Result<[u8; 64], String> {
        let big_b = BigUint::from_bytes_be(b);
        if &big_b % &self.n == BigUint::from(0u32) {
            return Err("SRP public value B is a multiple of N".to_string());
        }
        let k = BigUint::from_bytes_be(&h(&[&pad(&self.n), &pad(&self.g)]));
        let u = BigUint::from_bytes_be(&h(&[&pad(&self.big_a), &pad(&big_b)]));
        let inner = h(&[USERNAME.as_bytes(), b":", PASSWORD.as_bytes()]);
        let x = BigUint::from_bytes_be(&h(&[salt, &inner]));

        // S = (B - k * g^x) ^ (a + u * x) mod N
        let kgx = (&k * self.g.modpow(&x, &self.n)) % &self.n;
        let base = (&big_b + &self.n - kgx) % &self.n;
        let s = base.modpow(&(&self.a + &u * &x), &self.n);
        let key = h(&[&s.to_bytes_be()]);

        let h_n = h(&[&self.n.to_bytes_be()]);
        let h_g = h(&[&self.g.to_bytes_be()]);
        let mut h_xor = [0u8; 64];
        for i in 0..64 {
            h_xor[i] = h_n[i] ^ h_g[i];
        }
        let m1 = h(&[
            &h_xor,
            &h(&[USERNAME.as_bytes()]),
            salt,
            &self.big_a.to_bytes_be(),
            &big_b.to_bytes_be(),
            &key,
        ]);
        self.session_key = Some(key);
        self.m1 = Some(m1);
        Ok(m1)
    }

    /// Check the receiver's proof HAMK = H(A || M1 || K).
    pub fn verify_hamk(&self, hamk: &[u8]) -> bool {
        match (self.m1, self.session_key) {
            (Some(m1), Some(key)) => eq(&h(&[&self.big_a.to_bytes_be(), &m1, &key]), hamk),
            _ => false,
        }
    }

    /// The 64-byte session key, once `process` has succeeded.
    pub fn session_key(&self) -> Option<[u8; 64]> {
        self.session_key
    }
}

impl Default for SrpClient {
    fn default() -> Self {
        SrpClient::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openairplay2::srp::SrpServer;

    #[test]
    fn matches_openairplay2_server() {
        for _ in 0..200 {
            let mut server = SrpServer::new("3939");
            let mut client = SrpClient::new();
            let m1 = client.process(server.salt(), &server.public_b()).unwrap();
            let hamk = server
                .verify(&client.public_a(), &m1)
                .expect("server accepts M1");
            assert!(client.verify_hamk(&hamk));
            assert_eq!(server.session_key(), client.session_key().as_ref());
        }
    }

    #[test]
    fn wrong_hamk_is_rejected() {
        let mut server = SrpServer::new("3939");
        let mut client = SrpClient::with_secret(&[7u8; 32]);
        let m1 = client.process(server.salt(), &server.public_b()).unwrap();
        let mut hamk = server.verify(&client.public_a(), &m1).unwrap();
        hamk[0] ^= 1;
        assert!(!client.verify_hamk(&hamk));
        assert!(!client.verify_hamk(&[]));
        assert!(!SrpClient::new().verify_hamk(&hamk));
    }

    #[test]
    fn zero_b_is_error() {
        let mut client = SrpClient::new();
        assert!(client.process(&[0u8; 16], &[0u8]).is_err());
        assert!(client.process(&[0u8; 16], &[]).is_err());
    }
}
