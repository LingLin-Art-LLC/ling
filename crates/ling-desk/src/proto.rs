//! The wire: handshake and records.
//!
//! ```text
//! viewer -> host   "LDSK1" || ephemeral X25519+ML-KEM-1024 public key
//! host -> viewer   KEM ciphertext, then record 0: host key || signature(th)
//! viewer -> host   record 0: viewer key || signature(H(th, host key)) || password proof || name
//! ```
//! `th` hashes the hello and the ciphertext. The viewer checks the host's id (and
//! its pinned key) before it sends anything about itself. Records are
//! `u32 length || XChaCha20-Poly1305`, one key per direction, counter nonces.

use alloc::vec::Vec;

use ling_crypto::lw::hash::{h256, xof};
use ling_crypto::lw::identity::{IdentityKey, IdentityPublic, IdentitySignature, PUBLIC_KEY_LEN as PK, SIGNATURE_LEN as SIG};
use ling_crypto::lw::kem1024::{self, KemCiphertext, KemPublic, KemSecret};
use ling_crypto::lw::{aead, Zeroizing};

pub const MAGIC: &[u8; 5] = b"LDSK1";
pub const HELLO: usize = 5 + kem1024::PUBLIC_KEY_LEN;
pub const CT: usize = kem1024::CIPHERTEXT_LEN;
const KEM_CTX: &[u8] = b"LingDesk/1/kem";
/// Largest record before / after the peer is authenticated.
pub const SMALL: usize = 16 * 1024;
pub const LARGE: usize = 16 << 20;

pub struct Sealed {
    tx: Zeroizing<[u8; 32]>,
    rx: Zeroizing<[u8; 32]>,
    txn: u64,
    rxn: u64,
    pub th: [u8; 32],
}

fn nonce(n: u64) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[..8].copy_from_slice(&n.to_le_bytes());
    b
}

impl Sealed {
    fn new(ss: [u8; 32], th: [u8; 32], host: bool) -> Sealed {
        let ss = Zeroizing::new(ss);
        let mut k = Zeroizing::new([0u8; 64]);
        xof("LingDesk/1/keys", &[&ss[..], &th], &mut k[..]);
        let (mut a, mut b) = (Zeroizing::new([0u8; 32]), Zeroizing::new([0u8; 32]));
        a.copy_from_slice(&k[..32]);
        b.copy_from_slice(&k[32..]);
        let (tx, rx) = if host { (a, b) } else { (b, a) };
        Sealed { tx, rx, txn: 0, rxn: 0, th }
    }

    pub fn put(&mut self, kind: u8, body: &[u8], out: &mut Vec<u8>) {
        let mut pt = Vec::with_capacity(body.len() + 1);
        pt.push(kind);
        pt.extend_from_slice(body);
        let ct = aead::seal(&self.tx, &nonce(self.txn), b"", &pt);
        self.txn += 1;
        out.extend_from_slice(&(ct.len() as u32).to_le_bytes());
        out.extend_from_slice(&ct);
    }

    /// The next whole record in `buf` (removed from it): `Ok(None)` = not there yet.
    pub fn take(&mut self, buf: &mut Vec<u8>, max: usize) -> Result<Option<(u8, Vec<u8>)>, &'static str> {
        if buf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if n <= aead::TAG_LEN || n > max {
            return Err("bad record");
        }
        if buf.len() < 4 + n {
            return Ok(None);
        }
        let mut pt = aead::open(&self.rx, &nonce(self.rxn), b"", &buf[4..4 + n]).map_err(|_| "bad record")?;
        self.rxn += 1;
        buf.drain(..4 + n);
        let kind = pt.remove(0);
        Ok(Some((kind, pt)))
    }
}

pub fn hello(k: &KemSecret) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.extend_from_slice(&k.public().0);
    v
}

/// Host: answer a hello.
pub fn answer(hello: &[u8], key: &IdentityKey, out: &mut Vec<u8>) -> Result<Sealed, &'static str> {
    if hello.len() != HELLO || &hello[..5] != MAGIC {
        return Err("not a LingDesk viewer");
    }
    let pk = KemPublic::from_bytes(&hello[5..]).map_err(|_| "bad hello")?;
    let (ct, ss) = kem1024::try_encapsulate(&pk, KEM_CTX).map_err(|_| "bad hello")?;
    let th = h256("LingDesk/1/th", &[hello, &ct.0]);
    let mut s = Sealed::new(ss, th, true);
    out.extend_from_slice(&ct.0);
    let mut b = key.public().0;
    b.extend_from_slice(&key.sign("lingdesk-host", &th).0);
    s.put(0, &b, out);
    Ok(s)
}

/// Viewer: the host's ciphertext arrived.
pub fn agree(k: &KemSecret, ct: &[u8]) -> Result<Sealed, &'static str> {
    let th = h256("LingDesk/1/th", &[&hello(k), ct]);
    let ct = KemCiphertext::from_bytes(ct).map_err(|_| "bad answer")?;
    Ok(Sealed::new(k.decapsulate(&ct, KEM_CTX).map_err(|_| "bad answer")?, th, false))
}

/// Viewer: the host's record 0 -> its public key, signature checked.
pub fn check_host(b: &[u8], th: &[u8; 32]) -> Result<Vec<u8>, &'static str> {
    signed(b, "lingdesk-host", th)
}

pub struct Login {
    pub public: Vec<u8>,
    pub proof: [u8; 32],
    pub name: Vec<u8>,
}

fn bind(th: &[u8; 32], host_pk: &[u8]) -> [u8; 32] {
    h256("LingDesk/1/login", &[th, host_pk])
}

pub fn pass_proof(th: &[u8; 32], pass: &str) -> [u8; 32] {
    h256("LingDesk/1/pass", &[th, pass.as_bytes()])
}

pub fn login(key: &IdentityKey, th: &[u8; 32], host_pk: &[u8], pass: &str, name: &str) -> Vec<u8> {
    let mut b = key.public().0;
    b.extend_from_slice(&key.sign("lingdesk-view", &bind(th, host_pk)).0);
    // all zero = no password given: ask the person at the screen
    b.extend_from_slice(&if pass.is_empty() { [0; 32] } else { pass_proof(th, pass) });
    b.extend_from_slice(name.as_bytes());
    b
}

pub fn check_login(b: &[u8], th: &[u8; 32], host_pk: &[u8]) -> Result<Login, &'static str> {
    if b.len() < PK + SIG + 32 {
        return Err("bad login");
    }
    let public = signed(&b[..PK + SIG], "lingdesk-view", &bind(th, host_pk))?;
    let mut proof = [0u8; 32];
    proof.copy_from_slice(&b[PK + SIG..PK + SIG + 32]);
    Ok(Login { public, proof, name: b[PK + SIG + 32..].to_vec() })
}

/// `public key || signature` over `msg`.
pub fn signed(b: &[u8], context: &str, msg: &[u8; 32]) -> Result<Vec<u8>, &'static str> {
    if b.len() != PK + SIG {
        return Err("bad signature");
    }
    let (pk, sig) = (IdentityPublic(b[..PK].to_vec()), IdentitySignature(b[PK..].to_vec()));
    if !pk.verify(context, msg, &sig) {
        return Err("bad signature");
    }
    Ok(pk.0)
}

// -- the relay ----------------------------------------------------------------
// A host registers with "LDRH1", signs the relay's 32-byte nonce and waits on the
// socket; a viewer sends "LDRV1" || id. The relay answers both with 'G' and from
// then on only copies bytes: it sees nothing but the encrypted session.

pub const RELAY_HOST: &[u8; 5] = b"LDRH1";
pub const RELAY_VIEW: &[u8; 5] = b"LDRV1";
pub const RELAY_REG: usize = PK + SIG;

pub fn relay_sign(key: &IdentityKey, nonce: &[u8; 32]) -> Vec<u8> {
    let mut b = key.public().0;
    b.extend_from_slice(&key.sign("lingdesk-relay", nonce).0);
    b
}

pub fn relay_check(b: &[u8], nonce: &[u8; 32]) -> Result<Vec<u8>, &'static str> {
    signed(b, "lingdesk-relay", nonce)
}
