//! The recovery code: 32 random bytes plus a 2-byte checksum, written as 55
//! Crockford base32 characters in groups of five. It opens the drives'
//! `Recovery` slots through a KDF chain -- Argon2id (16 MiB, t=3), then the
//! HyperTorus memory-hard walk as an extra stage, then HKDF -- to a 64-byte
//! ML-KEM-1024 seed. The code alone carries 256 bits, so the chain is
//! defence in depth, not what the security rests on. One code (one ML-KEM
//! key pair) serves every drive: its public key is kept, so a new drive can
//! get a recovery slot without showing the code again.

use crate::hkdf;
use alloc::string::String;
use alloc::vec::Vec;

const ALPHA: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const SALT: &[u8; 16] = b"lingos-recovery1";

fn check(b: &[u8; 32]) -> [u8; 2] {
    let mut h = blake3::Hasher::new();
    h.update(b"lingos-diskcrypt recovery code");
    h.update(b);
    let d = h.finalize();
    [d.as_bytes()[0], d.as_bytes()[1]]
}

pub fn encode(code: &[u8; 32]) -> String {
    let mut bytes = Vec::from(&code[..]);
    bytes.extend_from_slice(&check(code));
    let mut out = String::new();
    let (mut acc, mut bits, mut n) = (0u32, 0u32, 0usize);
    for b in bytes {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            if n > 0 && n % 5 == 0 {
                out.push('-');
            }
            out.push(ALPHA[((acc >> bits) & 31) as usize] as char);
            n += 1;
        }
        acc &= (1 << bits) - 1;
    }
    if bits > 0 {
        if n % 5 == 0 {
            out.push('-');
        }
        out.push(ALPHA[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Parse a typed code (any case, dashes / spaces ignored, I and L read as 1,
/// O as 0). None if it is malformed or its checksum is wrong.
pub fn decode(text: &str) -> Option<[u8; 32]> {
    let mut acc = 0u64;
    let mut bits = 0;
    let mut bytes = Vec::new();
    for c in text.chars() {
        let c = match c.to_ascii_uppercase() {
            '-' | ' ' => continue,
            'I' | 'L' => '1',
            'O' => '0',
            c => c,
        };
        let v = ALPHA.iter().position(|&a| a as char == c)? as u64;
        acc = ((acc << 5) | v) & 0xFFFF;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    if bytes.len() != 34 {
        return None;
    }
    let code: [u8; 32] = bytes[..32].try_into().ok()?;
    (check(&code) == bytes[32..34]).then_some(code)
}

/// Argon2id(16 MiB, t=3, p=1) -- the same cost as the keyring's.
pub fn argon2id(password: &[u8], salt: &[u8]) -> Option<[u8; 32]> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(16 * 1024, 3, 1, Some(32)).ok()?;
    let mut out = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into(password, salt, &mut out).ok()?;
    Some(out)
}

/// The recovery code's ML-KEM-1024 seed: Argon2id, then HyperTorus, then
/// HKDF. `argon` lets the kernel use its own Argon2id (same parameters).
pub fn seed(code: &[u8; 32], argon: impl Fn(&[u8], &[u8]) -> Option<[u8; 32]>) -> Option<[u8; 64]> {
    let a = argon(code, SALT)?;
    let mut ht = ling_crypto::hypertorus::HyperTorus::new();
    let mut input = Vec::from(&b"lingos-diskcrypt recovery kdf"[..]);
    input.extend_from_slice(&a);
    let t = ht.hash(&input);
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(&a);
    ikm[32..].copy_from_slice(&t);
    let mut s = [0u8; 64];
    s[..32].copy_from_slice(&hkdf(&ikm, SALT, b"recovery ml-kem-1024 seed a"));
    s[32..].copy_from_slice(&hkdf(&ikm, SALT, b"recovery ml-kem-1024 seed b"));
    Some(s)
}
