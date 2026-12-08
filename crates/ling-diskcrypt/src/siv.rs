//! AES-256-GCM-SIV (RFC 8452) on the RustCrypto `aes` (AES-NI when the CPU has
//! it, picked at run time) and `polyval` (PCLMULQDQ) block primitives.
//!
//! Why GCM-SIV for sectors: a disk sector is rewritten in place many times and
//! there is nowhere safe to keep a never-repeating nonce. GCM-SIV is
//! nonce-misuse resistant -- with the nonce fixed per sector, encrypting the
//! same plaintext again gives the same ciphertext (that much leaks: "this
//! sector did not change"), and different plaintext gives an unrelated
//! ciphertext and tag. Plain AES-GCM with a repeated nonce would leak the XOR
//! of plaintexts and let anyone forge tags; AES-XTS leaks which 16-byte blocks
//! of a sector changed and carries no tag at all.

use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use aes::Aes256;
use polyval::universal_hash::UniversalHash;
use polyval::Polyval;

pub type Block = GenericArray<u8, aes::cipher::consts::U16>;

/// A key-generating key: one per drive (from the drive key).
pub struct Siv {
    kgk: Aes256,
}

impl Siv {
    pub fn new(key: &[u8; 32]) -> Self {
        Siv { kgk: Aes256::new(GenericArray::from_slice(key)) }
    }

    /// RFC 8452 section 4: the per-nonce authentication and encryption keys.
    fn derive(&self, nonce: &[u8; 12]) -> ([u8; 16], Aes256) {
        let mut blocks = [Block::default(); 6];
        for (i, b) in blocks.iter_mut().enumerate() {
            b[0..4].copy_from_slice(&(i as u32).to_le_bytes());
            b[4..16].copy_from_slice(nonce);
        }
        self.kgk.encrypt_blocks(&mut blocks);
        let mut auth = [0u8; 16];
        auth[0..8].copy_from_slice(&blocks[0][0..8]);
        auth[8..16].copy_from_slice(&blocks[1][0..8]);
        let mut enc = [0u8; 32];
        for k in 0..4 {
            enc[k * 8..k * 8 + 8].copy_from_slice(&blocks[2 + k][0..8]);
        }
        (auth, Aes256::new(GenericArray::from_slice(&enc)))
    }

    fn tag(auth: &[u8; 16], enc: &Aes256, nonce: &[u8; 12], aad: &[u8], pt: &[u8]) -> [u8; 16] {
        let mut p = Polyval::new(GenericArray::from_slice(auth));
        p.update_padded(aad);
        p.update_padded(pt);
        let mut len = Block::default();
        len[0..8].copy_from_slice(&((aad.len() as u64) * 8).to_le_bytes());
        len[8..16].copy_from_slice(&((pt.len() as u64) * 8).to_le_bytes());
        p.update(&[len]);
        let mut s: [u8; 16] = p.finalize().into();
        for i in 0..12 {
            s[i] ^= nonce[i];
        }
        s[15] &= 0x7f;
        let mut b = Block::from(s);
        enc.encrypt_block(&mut b);
        b.into()
    }

    fn ctr(enc: &Aes256, tag: &[u8; 16], buf: &mut [u8]) {
        let mut cb = *tag;
        cb[15] |= 0x80;
        let base = u32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        let mut ks = [Block::default(); 8];
        let mut j: u32 = 0;
        let mut off = 0;
        while off < buf.len() {
            let n = ((buf.len() - off).div_ceil(16)).min(8);
            for (k, b) in ks[..n].iter_mut().enumerate() {
                let mut c = cb;
                c[0..4].copy_from_slice(&base.wrapping_add(j + k as u32).to_le_bytes());
                *b = Block::from(c);
            }
            enc.encrypt_blocks(&mut ks[..n]);
            for k in 0..n {
                let s = off + k * 16;
                let e = (s + 16).min(buf.len());
                for (x, y) in buf[s..e].iter_mut().zip(ks[k].iter()) {
                    *x ^= *y;
                }
            }
            off += n * 16;
            j += n as u32;
        }
    }

    /// Encrypt `buf` in place; returns the 16-byte tag.
    pub fn seal(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
        let (auth, enc) = self.derive(nonce);
        let tag = Self::tag(&auth, &enc, nonce, aad, buf);
        Self::ctr(&enc, &tag, buf);
        tag
    }

    /// Decrypt `ct` into `out` (same length). False -- and `out` zeroed --
    /// when the tag does not match (tampering, a wrong key, a torn sector).
    pub fn open_to(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8], tag: &[u8; 16], out: &mut [u8]) -> bool {
        let (auth, enc) = self.derive(nonce);
        out.copy_from_slice(ct);
        Self::ctr(&enc, tag, out);
        let want = Self::tag(&auth, &enc, nonce, aad, out);
        let mut diff = 0u8;
        for i in 0..16 {
            diff |= want[i] ^ tag[i];
        }
        if diff != 0 {
            out.fill(0);
            return false;
        }
        true
    }

    /// Decrypt in place; on failure the buffer is zeroed.
    pub fn open(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> bool {
        let ct = alloc::vec::Vec::from(&buf[..]);
        self.open_to(nonce, aad, &ct, tag, buf)
    }
}

/// Wrap a 32-byte key under `kek` (GCM-SIV, `nonce` random per wrap): 48 bytes.
pub fn wrap_key(kek: &[u8; 32], nonce: &[u8; 12], aad: &[u8], key: &[u8; 32]) -> [u8; 48] {
    let mut out = [0u8; 48];
    out[..32].copy_from_slice(key);
    let tag = Siv::new(kek).seal(nonce, aad, &mut out[..32]);
    out[32..].copy_from_slice(&tag);
    out
}

pub fn unwrap_key(kek: &[u8; 32], nonce: &[u8; 12], aad: &[u8], wrapped: &[u8; 48]) -> Option<[u8; 32]> {
    let tag: [u8; 16] = wrapped[32..].try_into().ok()?;
    let mut out = [0u8; 32];
    Siv::new(kek).open_to(nonce, aad, &wrapped[..32], &tag, &mut out).then_some(out)
}
