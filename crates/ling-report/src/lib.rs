//! LingOS error reports on the wire.
//!
//! ```text
//! "LREP1" | device ML-DSA-87 key | X25519+ML-KEM-1024 ciphertext | nonce 24 | XChaCha20-Poly1305 text | pow u64 | signature
//! ```
//!
//! * sealed: only the holder of the server's secret key can read the text, whatever happens to the TLS around it;
//! * signed by a key made for reporting only, so a device can be blocked and nobody can send in its name;
//! * HTMT (`ling_crypto::hypertorus`, 16 MiB per try) makes each report cost a moment of memory-hard work. HTMT is an
//!   original function nobody outside has reviewed: it only slows spam down here, no secrecy rests on it.
//!
//! [`redact`] takes out the private things a log tends to hold. It is a filter, not a guarantee.
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use ling_crypto::hypertorus::HyperTorus;
use ling_crypto::lw::aead;
use ling_crypto::lw::hash::h256;
use ling_crypto::lw::identity::{self, IdentityKey, IdentityPublic, IdentitySignature};
use ling_crypto::lw::kem1024::{self, KemCiphertext, KemPublic, KemSecret};

mod redact;
pub use redact::redact;

const MAGIC: &[u8; 5] = b"LREP1";
const CTX: &str = "LingOS/report/1";
/// Leading zero bits the HTMT hash needs: 8 tries on average.
pub const POW_BITS: u32 = 3;
/// The longest report text.
pub const MAX_TEXT: usize = 128 * 1024;

const PK: usize = identity::PUBLIC_KEY_LEN;
const SIG: usize = identity::SIGNATURE_LEN;
const CT: usize = kem1024::CIPHERTEXT_LEN;
const HEAD: usize = 5 + PK + CT + 24;
const OVERHEAD: usize = HEAD + aead::TAG_LEN + 8 + SIG;

pub struct Report {
    /// The sender's reporting key as 16 hex digits.
    pub device: String,
    /// Names this exact report (a repeat has the same one).
    pub digest: String,
    pub text: String,
}

fn hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    b.iter().flat_map(|x| [H[(x >> 4) as usize] as char, H[(x & 15) as usize] as char]).collect()
}

fn pow_ok(ht: &mut HyperTorus, body: &[u8; 32], n: u64) -> bool {
    ht.hash(&h256("LingOS/report/1/pow", &[body, &n.to_le_bytes()]))[0] >> (8 - POW_BITS) == 0
}

/// Seal, work, sign. `pause` runs between HTMT tries (the kernel lets other tasks run there).
pub fn seal(key: &IdentityKey, server: &[u8], text: &str, pause: &mut dyn FnMut()) -> Result<Vec<u8>, &'static str> {
    if text.len() > MAX_TEXT {
        return Err("the report is too long");
    }
    let server = KemPublic::from_bytes(server).map_err(|_| "bad server key")?;
    let pk = key.public();
    let (ct, secret) = kem1024::try_encapsulate(&server, CTX.as_bytes()).map_err(|_| "bad server key")?;
    let nonce = ling_crypto::rng::random_bytes::<24>();
    let mut out = Vec::with_capacity(OVERHEAD + text.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&pk.0);
    out.extend_from_slice(&ct.0);
    out.extend_from_slice(&nonce);
    // the sender's key is authenticated with the text: nobody can re-sign somebody else's report as theirs
    let sealed = aead::seal(&secret, &nonce, &pk.0, text.as_bytes());
    out.extend_from_slice(&sealed);
    let body = h256("LingOS/report/1/body", &[&out]);
    let mut ht = HyperTorus::new();
    let mut n = 0u64;
    while !pow_ok(&mut ht, &body, n) {
        n += 1;
        pause();
    }
    out.extend_from_slice(&n.to_le_bytes());
    let sig = key.sign(CTX, &out);
    out.extend_from_slice(&sig.0);
    Ok(out)
}

/// Check and open a report: the signature first (cheap), then the work, then the text.
pub fn open(server: &KemSecret, blob: &[u8]) -> Result<Report, &'static str> {
    if blob.len() < OVERHEAD || blob.len() > OVERHEAD + MAX_TEXT || &blob[..5] != MAGIC {
        return Err("not a report");
    }
    let (signed, sig) = blob.split_at(blob.len() - SIG);
    let pk = IdentityPublic::from_bytes(&signed[5..5 + PK]).map_err(|_| "bad device key")?;
    let sig = IdentitySignature::from_bytes(sig).map_err(|_| "bad signature")?;
    if !pk.verify(CTX, signed, &sig) {
        return Err("bad signature");
    }
    let (sealed, n) = signed.split_at(signed.len() - 8);
    let body = h256("LingOS/report/1/body", &[sealed]);
    let n = u64::from_le_bytes(n.try_into().map_err(|_| "not a report")?);
    if !pow_ok(&mut HyperTorus::new(), &body, n) {
        return Err("no proof of work");
    }
    let ct = KemCiphertext::from_bytes(&sealed[5 + PK..5 + PK + CT]).map_err(|_| "not a report")?;
    let secret = server.decapsulate(&ct, CTX.as_bytes()).map_err(|_| "cannot open")?;
    let nonce: [u8; 24] = sealed[HEAD - 24..HEAD].try_into().map_err(|_| "not a report")?;
    let text = aead::open(&secret, &nonce, &pk.0, &sealed[HEAD..]).map_err(|_| "cannot open")?;
    Ok(Report {
        device: hex(&h256("LingOS/report/1/device", &[&pk.0])[..8]),
        // the sealed part, so the same report with fresh work or a fresh signature is still the same report
        digest: hex(&body),
        text: String::from_utf8(text).map_err(|_| "not text")?,
    })
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tampering() {
        let srv = KemSecret::generate();
        let key = IdentityKey::generate();
        let blob = seal(&key, srv.public().as_bytes(), "sound stops after a minute", &mut || {}).unwrap();
        let r = open(&srv, &blob).ok().unwrap();
        assert_eq!(r.text, "sound stops after a minute");
        assert_eq!(r.device.len(), 16);
        for at in [0, 9, 5 + PK + 3, HEAD + 2, blob.len() - SIG - 4, blob.len() - 9] {
            let mut b = blob.clone();
            b[at] ^= 1;
            assert!(open(&srv, &b).is_err(), "byte {at}");
        }
        assert!(open(&srv, &blob[..blob.len() - 1]).is_err());
        assert!(open(&srv, b"").is_err());
        assert_eq!(open(&KemSecret::generate(), &blob).err(), Some("cannot open"));
    }

    #[test]
    fn work_and_sender_are_bound() {
        let srv = KemSecret::generate();
        let (a, b) = (IdentityKey::generate(), IdentityKey::generate());
        let blob = seal(&a, srv.public().as_bytes(), "x", &mut || {}).unwrap();
        // properly signed, but no work done for it
        let mut m = blob[..blob.len() - SIG - 8].to_vec();
        let body = h256("LingOS/report/1/body", &[&m]);
        let mut ht = HyperTorus::new();
        let bad = (0..).find(|n| !pow_ok(&mut ht, &body, *n)).unwrap();
        m.extend_from_slice(&bad.to_le_bytes());
        let s = a.sign(CTX, &m);
        m.extend_from_slice(&s.0);
        assert_eq!(open(&srv, &m).err(), Some("no proof of work"));
        // another device's key over the same sealed text
        let mut m = blob[..blob.len() - SIG - 8].to_vec();
        m[5..5 + PK].copy_from_slice(&b.public().0);
        let body = h256("LingOS/report/1/body", &[&m]);
        let n = (0..).find(|n| pow_ok(&mut ht, &body, *n)).unwrap();
        m.extend_from_slice(&n.to_le_bytes());
        let s = b.sign(CTX, &m);
        m.extend_from_slice(&s.0);
        assert_eq!(open(&srv, &m).err(), Some("cannot open"));
    }
}
