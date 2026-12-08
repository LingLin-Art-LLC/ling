//! The pre-auth store: the few files sign-in needs while the system volume
//! is still locked (account records, keyrings, two-factor and security-key
//! state, SSH host key, locale, network settings ...). They are already
//! password-sealed or public, so the store is plaintext; it lives in two
//! halves of the aux area and is rewritten whole (it is small), the half
//! with the higher generation and a good checksum winning.

use crate::layout::Layout;
use crate::{le32, le64, BlockDev, Error, SECTOR};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const MAGIC: &[u8; 4] = b"LDPA";

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Store {
    pub gen: u64,
    pub files: BTreeMap<String, Vec<u8>>,
}

fn encode(s: &Store) -> Vec<u8> {
    let mut b = vec![0u8; 24];
    b[0..4].copy_from_slice(MAGIC);
    b[4..12].copy_from_slice(&s.gen.to_le_bytes());
    b[12..16].copy_from_slice(&(s.files.len() as u32).to_le_bytes());
    for (p, d) in &s.files {
        b.extend_from_slice(&(p.len() as u16).to_le_bytes());
        b.extend_from_slice(p.as_bytes());
        b.extend_from_slice(&(d.len() as u32).to_le_bytes());
        b.extend_from_slice(d);
    }
    let used = b.len() as u32;
    b[16..20].copy_from_slice(&used.to_le_bytes());
    let sum = blake3::hash(&b);
    b.extend_from_slice(sum.as_bytes());
    b.resize(b.len().div_ceil(SECTOR) * SECTOR, 0);
    b
}

fn decode(b: &[u8]) -> Option<Store> {
    if b.len() < 56 || &b[0..4] != MAGIC {
        return None;
    }
    let used = le32(b, 16) as usize;
    if used < 24 || used + 32 > b.len() || blake3::hash(&b[..used]).as_bytes() != &b[used..used + 32] {
        return None;
    }
    let n = le32(b, 12) as usize;
    let mut files = BTreeMap::new();
    let mut o = 24;
    for _ in 0..n {
        let pl = u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as usize;
        o += 2;
        let p = String::from(core::str::from_utf8(b.get(o..o + pl)?).ok()?);
        o += pl;
        let dl = le32(b.get(o..o + 4)?, 0) as usize;
        o += 4;
        files.insert(p, b.get(o..o + dl)?.to_vec());
        o += dl;
    }
    (o == used).then_some(Store { gen: le64(b, 4), files })
}

/// The newest whole store (an empty one when neither half holds one).
pub fn load<D: BlockDev>(dev: &mut D, lay: &Layout) -> Result<Store, Error> {
    let mut best: Option<Store> = None;
    for (at, len) in lay.preauth_halves() {
        let mut head = [0u8; SECTOR];
        if dev.read(at, &mut head).is_err() || &head[0..4] != MAGIC {
            continue;
        }
        let used = le32(&head, 16) as u64;
        let secs = (used + 32).div_ceil(SECTOR as u64);
        if secs > len {
            continue;
        }
        let mut b = vec![0u8; secs as usize * SECTOR];
        dev.read(at, &mut b)?;
        if let Some(s) = decode(&b) {
            if best.as_ref().is_none_or(|x| s.gen > x.gen) {
                best = Some(s);
            }
        }
    }
    Ok(best.unwrap_or_default())
}

/// Write `s` as the next generation into the older half, then flush.
pub fn save<D: BlockDev>(dev: &mut D, lay: &Layout, s: &mut Store) -> Result<(), Error> {
    s.gen += 1;
    let b = encode(s);
    let (at, len) = lay.preauth_halves()[(s.gen % 2) as usize];
    if (b.len() / SECTOR) as u64 > len {
        s.gen -= 1;
        return Err(Error::Refused(String::from("the pre-sign-in store is full")));
    }
    dev.write(at, &b)?;
    dev.flush()?;
    Ok(())
}
