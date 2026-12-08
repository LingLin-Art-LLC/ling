//! Device keys: ML-DSA-87, the HTMT device id, and the sealed key file.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use ling_crypto::hypertorus::HyperTorus;
use ling_crypto::lw::hash::h256;
use ling_crypto::lw::identity::IdentityKey;
use ling_crypto::lw::kdf::{password_key, PasswordParams};
use ling_crypto::lw::{aead, Zeroizing};

const MAGIC: &[u8; 5] = b"LDKY1";
const ID_SPACE: u64 = 1_000_000_000_000;
/// 19 MiB, 2 passes (OWASP's Argon2id floor): fits the LingOS kernel's largest block.
const ARGON: PasswordParams = PasswordParams { m_cost_kib: 19 * 1024, t_cost: 2, p_cost: 1 };
const HTMT_PASSES: u32 = 4;

/// The 12-digit device id: one 16 MiB HTMT walk over the public key, so making a
/// key whose id matches somebody else's costs a walk per guess.
pub fn device_id(public: &[u8]) -> u64 {
    let h = HyperTorus::new().hash(&h256("LingDesk/1/id", &[public]));
    let mut b = [0u8; 16];
    b.copy_from_slice(&h[..16]);
    (u128::from_le_bytes(b) % ID_SPACE as u128) as u64
}

/// `123 456 789 012`
pub fn show_id(id: u64) -> String {
    let s = format!("{id:012}");
    format!("{} {} {} {}", &s[..3], &s[3..6], &s[6..9], &s[9..])
}

/// An id typed with or without spaces / dashes.
pub fn parse_id(s: &str) -> Option<u64> {
    let d: String = s.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    if d.len() != 12 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    d.parse().ok()
}

/// Argon2id, then HTMT chained over its output. The final hash takes both, so the
/// key is at least as hard to guess as with Argon2id alone.
fn seal_key(pass: &str, salt: &[u8; 16]) -> Option<Zeroizing<[u8; 32]>> {
    let a = password_key(pass.as_bytes(), salt, ARGON).ok()?;
    let mut ht = HyperTorus::new();
    let mut t = Zeroizing::new(h256("LingDesk/1/htmt", &[&a[..], salt]));
    for _ in 0..HTMT_PASSES {
        *t = ht.hash(&t[..]);
    }
    Some(Zeroizing::new(h256("LingDesk/1/seal", &[&a[..], &t[..]])))
}

/// The key file. An empty passphrase stores the seed as is (flag 0): then only the
/// file's permissions (on LingOS the account's keyring) protect it.
pub fn seal(key: &IdentityKey, pass: &str) -> Option<Vec<u8>> {
    let mut out = MAGIC.to_vec();
    if pass.is_empty() {
        out.push(0);
        out.extend_from_slice(&key.seed()[..]);
        return Some(out);
    }
    out.push(1);
    let salt = ling_crypto::rng::random_bytes::<16>();
    let nonce = ling_crypto::rng::random_bytes::<24>();
    let k = seal_key(pass, &salt)?;
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&aead::seal(&k, &nonce, MAGIC, &key.seed()[..]));
    Some(out)
}

pub fn needs_pass(file: &[u8]) -> bool {
    file.len() > 5 && file[5] == 1
}

pub fn open(file: &[u8], pass: &str) -> Result<IdentityKey, &'static str> {
    const BAD: &str = "the key file is damaged";
    if file.len() < 38 || &file[..5] != MAGIC {
        return Err(BAD);
    }
    let seed = if file[5] == 0 {
        Zeroizing::new(file[6..].to_vec())
    } else {
        if file.len() != 6 + 16 + 24 + 32 + aead::TAG_LEN {
            return Err(BAD);
        }
        let salt: [u8; 16] = file[6..22].try_into().map_err(|_| BAD)?;
        let nonce: [u8; 24] = file[22..46].try_into().map_err(|_| BAD)?;
        let k = seal_key(pass, &salt).ok_or("not enough memory to unlock the key")?;
        Zeroizing::new(aead::open(&k, &nonce, MAGIC, &file[46..]).map_err(|_| "wrong passphrase")?)
    };
    let s: Zeroizing<[u8; 32]> = Zeroizing::new(seed[..].try_into().map_err(|_| BAD)?);
    Ok(IdentityKey::from_seed(&s))
}

/// A one-time password: 8 characters without look-alikes (39 bits).
pub fn one_time_password() -> String {
    const A: &[u8; 31] = b"abcdefghjkmnpqrstuvwxyz23456789";
    ling_crypto::rng::random_bytes::<8>().iter().map(|b| A[*b as usize % A.len()] as char).collect()
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && core::hint::black_box(a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y))) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_file_roundtrip() {
        let k = IdentityKey::generate();
        for p in ["", "tea and a bun"] {
            let f = seal(&k, p).unwrap();
            assert_eq!(needs_pass(&f), !p.is_empty());
            assert_eq!(open(&f, p).ok().unwrap().public(), k.public());
        }
        let mut f = seal(&k, "right").unwrap();
        assert_eq!(open(&f, "wrong").err(), Some("wrong passphrase"));
        assert!(open(&f, "").is_err());
        f[50] ^= 1;
        assert!(open(&f, "right").is_err());
        assert!(open(&f[..20], "right").is_err());
    }

    #[test]
    fn ids() {
        let k = IdentityKey::from_seed(&[7; 32]).public();
        let id = device_id(&k.0);
        assert_eq!(id, device_id(&k.0));
        assert_eq!(parse_id(&show_id(id)), Some(id));
        assert_eq!(parse_id("123"), None);
        assert_eq!(parse_id("12345678901x"), None);
    }
}
