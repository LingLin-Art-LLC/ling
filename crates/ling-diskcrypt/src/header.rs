//! The volume header: four copies, each a 32 KiB block with a BLAKE3 checksum
//! at its end. The copy with the highest generation whose checksum holds is
//! the header; a new header is written copy by copy with a flush after each,
//! so a power cut at any point leaves at least one whole copy of either the
//! old or the new generation.
//!
//! Key slots wrap the 256-bit drive key (DK):
//! * `User`: a key from that account's keyring master key (the keyring opens
//!   at sign-in with the normal password, Argon2id), via HKDF.
//! * `Kem`: ML-KEM-1024 encapsulated to a user's keyring public key -- how an
//!   admin grants a drive to an account without knowing its password.
//! * `Recovery`: ML-KEM-1024 to the recovery code's key pair.
//!
//! Once unlocked, the header's ML-DSA-87 signature is checked against the
//! signing key derived from DK: only a holder of DK can have written it.
//! Before unlocking only the checksums can be checked (the public key in the
//! header is not yet trusted) -- see docs/disk-encryption.md.

use crate::layout::{Layout, HDR_SECTORS};
use crate::siv::{unwrap_key, wrap_key};
use crate::{hkdf, le32, le64, BlockDev, Error, SECTOR};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use ml_kem::array::Array;
use ml_kem::{Decapsulate, DecapsulationKey, EncapsulationKey, KeyExport, MlKem1024};

pub const MAGIC: &[u8; 8] = b"LINGCRY1";
pub const VERSION: u32 = 1;
pub const HDR_BYTES: usize = HDR_SECTORS as usize * SECTOR;
pub const CIPHER_GCM_SIV_512: u32 = 1;
pub const MAX_SLOTS: usize = 10;
pub const KEM_EK_LEN: usize = 1568;
pub const KEM_CT_LEN: usize = 1568;
pub const KEM_SEED_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum State {
    /// Converting plaintext to cipher: [0, boundary) is cipher.
    Encrypting = 1,
    Encrypted = 2,
    /// Converting back: [0, boundary) is plaintext again.
    Decrypting = 3,
    /// Decryption finished: the header is a tombstone being erased.
    Plain = 4,
}

impl State {
    pub fn from_u32(v: u32) -> Option<State> {
        Some(match v {
            1 => State::Encrypting,
            2 => State::Encrypted,
            3 => State::Decrypting,
            4 => State::Plain,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            State::Encrypting => "encrypting",
            State::Encrypted => "encrypted",
            State::Decrypting => "decrypting",
            State::Plain => "plain (finishing)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SlotKind {
    User = 1,
    Kem = 2,
    Recovery = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub kind: SlotKind,
    /// The account (User / Kem) or "recovery".
    pub name: String,
    pub salt: [u8; 16],
    /// ML-KEM-1024 ciphertext (Kem / Recovery), empty for User.
    pub ct: Vec<u8>,
    pub wrapped: [u8; 48],
}

fn slot_aad(uuid: &[u8; 16], kind: SlotKind, name: &str) -> Vec<u8> {
    let mut a = Vec::with_capacity(40 + name.len());
    a.extend_from_slice(b"lingos-diskcrypt slot");
    a.extend_from_slice(uuid);
    a.push(kind as u8);
    a.extend_from_slice(name.as_bytes());
    a
}

fn nonce_of(salt: &[u8; 16]) -> [u8; 12] {
    salt[..12].try_into().unwrap()
}

/// The KEK a user slot uses, from the account's keyring master key.
fn user_kek(master: &[u8; 32], uuid: &[u8; 16], salt: &[u8; 16]) -> [u8; 32] {
    let mut info = Vec::from(&b"lingos-diskcrypt user-slot "[..]);
    info.extend_from_slice(uuid);
    hkdf(master, salt, &info)
}

fn kem_kek(ss: &[u8], uuid: &[u8; 16], salt: &[u8; 16]) -> [u8; 32] {
    let mut info = Vec::from(&b"lingos-diskcrypt kem-slot "[..]);
    info.extend_from_slice(uuid);
    hkdf(ss, salt, &info)
}

/// A user's ML-KEM-1024 seed, from the keyring master (deterministic: the
/// public half can be republished at every sign-in).
pub fn user_kem_seed(master: &[u8; 32]) -> [u8; KEM_SEED_LEN] {
    let a = hkdf(master, b"lingos-diskcrypt", b"user ml-kem-1024 seed a");
    let b = hkdf(master, b"lingos-diskcrypt", b"user ml-kem-1024 seed b");
    let mut s = [0u8; 64];
    s[..32].copy_from_slice(&a);
    s[32..].copy_from_slice(&b);
    s
}

/// ML-KEM-1024 encapsulation (public) key for a seed.
pub fn kem_public(seed: &[u8; KEM_SEED_LEN]) -> Vec<u8> {
    let dk = DecapsulationKey::<MlKem1024>::from_seed(Array::from(*seed));
    dk.encapsulation_key().to_bytes().as_slice().to_vec()
}

impl Slot {
    pub fn user(name: &str, master: &[u8; 32], uuid: &[u8; 16], salt: [u8; 16], dk: &[u8; 32]) -> Slot {
        let kek = user_kek(master, uuid, &salt);
        let wrapped = wrap_key(&kek, &nonce_of(&salt), &slot_aad(uuid, SlotKind::User, name), dk);
        Slot { kind: SlotKind::User, name: String::from(name), salt, ct: Vec::new(), wrapped }
    }

    /// Wrap DK to an ML-KEM-1024 public key; `m` = 32 fresh random bytes.
    pub fn kem(kind: SlotKind, name: &str, ek: &[u8], m: [u8; 32], uuid: &[u8; 16], salt: [u8; 16], dk: &[u8; 32]) -> Result<Slot, Error> {
        let ek_arr = Array::try_from(ek).map_err(|_| Error::BadHeader("ML-KEM key length"))?;
        let ek = EncapsulationKey::<MlKem1024>::new(&ek_arr).map_err(|_| Error::BadHeader("ML-KEM key"))?;
        let (ct, ss) = ek.encapsulate_deterministic(&Array::from(m));
        let kek = kem_kek(ss.as_slice(), uuid, &salt);
        let wrapped = wrap_key(&kek, &nonce_of(&salt), &slot_aad(uuid, kind, name), dk);
        Ok(Slot { kind, name: String::from(name), salt, ct: ct.as_slice().to_vec(), wrapped })
    }

    pub fn open_user(&self, master: &[u8; 32], uuid: &[u8; 16]) -> Option<[u8; 32]> {
        if self.kind != SlotKind::User {
            return None;
        }
        let kek = user_kek(master, uuid, &self.salt);
        unwrap_key(&kek, &nonce_of(&self.salt), &slot_aad(uuid, self.kind, &self.name), &self.wrapped)
    }

    pub fn open_kem(&self, seed: &[u8; KEM_SEED_LEN], uuid: &[u8; 16]) -> Option<[u8; 32]> {
        if self.kind == SlotKind::User {
            return None;
        }
        let dk = DecapsulationKey::<MlKem1024>::from_seed(Array::from(*seed));
        let ss = dk.decapsulate_slice(&self.ct).ok()?;
        let kek = kem_kek(ss.as_slice(), uuid, &self.salt);
        unwrap_key(&kek, &nonce_of(&self.salt), &slot_aad(uuid, self.kind, &self.name), &self.wrapped)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind as u8);
        out.push(self.name.len() as u8);
        out.extend_from_slice(self.name.as_bytes());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&(self.ct.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.ct);
        out.extend_from_slice(&self.wrapped);
    }

    fn decode(b: &[u8], o: &mut usize) -> Option<Slot> {
        let take = |o: &mut usize, n: usize| -> Option<&[u8]> {
            let s = b.get(*o..*o + n)?;
            *o += n;
            Some(s)
        };
        let kind = match take(o, 1)?[0] {
            1 => SlotKind::User,
            2 => SlotKind::Kem,
            3 => SlotKind::Recovery,
            _ => return None,
        };
        let nl = take(o, 1)?[0] as usize;
        let name = String::from(core::str::from_utf8(take(o, nl)?).ok()?);
        let salt: [u8; 16] = take(o, 16)?.try_into().ok()?;
        let cl = u16::from_le_bytes(take(o, 2)?.try_into().ok()?) as usize;
        let ct = take(o, cl)?.to_vec();
        let wrapped: [u8; 48] = take(o, 48)?.try_into().ok()?;
        Some(Slot { kind, name, salt, ct, wrapped })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub generation: u64,
    pub uuid: [u8; 16],
    pub region: u64,
    pub logical: u64,
    pub state: State,
    /// Bit 0: system volume (has a pre-auth store).
    pub flags: u32,
    pub label: String,
    /// The filesystem's original geometry (restored when decrypting).
    pub fs_info: [u8; 64],
    pub slots: Vec<Slot>,
    /// ML-DSA-87 public key + signature (empty until signed).
    pub pk: Vec<u8>,
    pub sig: Vec<u8>,
}

pub const FLAG_SYSTEM: u32 = 1;
const FIXED: usize = 192;

impl Header {
    pub fn new(uuid: [u8; 16], lay: &Layout, label: &str, flags: u32) -> Header {
        Header {
            generation: 1,
            uuid,
            region: lay.n,
            logical: lay.l,
            state: State::Encrypting,
            flags,
            label: String::from(label),
            fs_info: [0; 64],
            slots: Vec::new(),
            pk: Vec::new(),
            sig: Vec::new(),
        }
    }

    /// Everything the signature covers.
    fn body(&self) -> Vec<u8> {
        let mut slots = Vec::new();
        for s in &self.slots {
            s.encode(&mut slots);
        }
        let mut b = vec![0u8; FIXED];
        b[0..8].copy_from_slice(MAGIC);
        b[8..12].copy_from_slice(&VERSION.to_le_bytes());
        b[16..24].copy_from_slice(&self.generation.to_le_bytes());
        b[24..40].copy_from_slice(&self.uuid);
        b[40..48].copy_from_slice(&self.region.to_le_bytes());
        b[48..56].copy_from_slice(&self.logical.to_le_bytes());
        b[56..60].copy_from_slice(&CIPHER_GCM_SIV_512.to_le_bytes());
        b[60..64].copy_from_slice(&(self.state as u32).to_le_bytes());
        b[64..68].copy_from_slice(&self.flags.to_le_bytes());
        let lb = self.label.as_bytes();
        let n = lb.len().min(32);
        b[72..72 + n].copy_from_slice(&lb[..n]);
        b[104..168].copy_from_slice(&self.fs_info);
        b[176..180].copy_from_slice(&(self.slots.len() as u32).to_le_bytes());
        b[180..184].copy_from_slice(&(self.sig.len() as u32).to_le_bytes());
        b[184..188].copy_from_slice(&(self.pk.len() as u32).to_le_bytes());
        b[188..192].copy_from_slice(&(slots.len() as u32).to_le_bytes());
        b.extend_from_slice(&slots);
        b.extend_from_slice(&self.pk);
        b
    }

    /// Sign with the DK-derived ML-DSA-87 key (`seed` = VolumeKeys::sign).
    pub fn sign(&mut self, seed: &[u8; 32]) {
        let kp = ling_crypto::pq_sig::MlDsa87Keypair::from_seed(*seed);
        self.pk = kp.public_key();
        self.sig = alloc::vec![0u8; 4627];
        let body = self.body();
        self.sig = kp.sign(&body);
    }

    /// The signature holds and was made by the key DK derives.
    pub fn verify_signature(&self, seed: &[u8; 32]) -> bool {
        if self.sig.is_empty() {
            return false;
        }
        let kp = ling_crypto::pq_sig::MlDsa87Keypair::from_seed(*seed);
        if kp.public_key() != self.pk {
            return false;
        }
        ling_crypto::pq_sig::MlDsa87Keypair::verify(&self.pk, &self.body(), &self.sig).is_ok()
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut b = self.body();
        b.extend_from_slice(&self.sig);
        if b.len() > HDR_BYTES - 32 || self.slots.len() > MAX_SLOTS {
            return Err(Error::BadHeader("too many key slots for the header"));
        }
        let used = b.len() as u32;
        b[12..16].copy_from_slice(&used.to_le_bytes());
        b.resize(HDR_BYTES - 32, 0);
        let sum = blake3::hash(&b);
        b.extend_from_slice(sum.as_bytes());
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Header, Error> {
        if b.len() != HDR_BYTES || &b[0..8] != MAGIC {
            return Err(Error::BadHeader("no header"));
        }
        if blake3::hash(&b[..HDR_BYTES - 32]).as_bytes() != &b[HDR_BYTES - 32..] {
            return Err(Error::BadHeader("checksum"));
        }
        if le32(b, 8) != VERSION || le32(b, 56) != CIPHER_GCM_SIV_512 {
            return Err(Error::BadHeader("unknown version or cipher"));
        }
        let state = State::from_u32(le32(b, 60)).ok_or(Error::BadHeader("state"))?;
        let nslots = le32(b, 176) as usize;
        let sig_len = le32(b, 180) as usize;
        let pk_len = le32(b, 184) as usize;
        let slots_len = le32(b, 188) as usize;
        if nslots > MAX_SLOTS || FIXED + slots_len + pk_len + sig_len > HDR_BYTES - 32 {
            return Err(Error::BadHeader("sizes"));
        }
        let mut slots = Vec::new();
        let sb = &b[FIXED..FIXED + slots_len];
        let mut o = 0;
        for _ in 0..nslots {
            slots.push(Slot::decode(sb, &mut o).ok_or(Error::BadHeader("slot"))?);
        }
        let pk = b[FIXED + slots_len..FIXED + slots_len + pk_len].to_vec();
        let sig = b[FIXED + slots_len + pk_len..FIXED + slots_len + pk_len + sig_len].to_vec();
        let lab = &b[72..104];
        let ln = lab.iter().position(|&c| c == 0).unwrap_or(32);
        Ok(Header {
            generation: le64(b, 16),
            uuid: b[24..40].try_into().unwrap(),
            region: le64(b, 40),
            logical: le64(b, 48),
            state,
            flags: le32(b, 64),
            label: String::from(core::str::from_utf8(&lab[..ln]).unwrap_or("")),
            fs_info: b[104..168].try_into().unwrap(),
            slots,
            pk,
            sig,
        })
    }

    /// Unwrap DK with a keyring master (a `User` slot named `user`).
    pub fn open_with_master(&self, user: &str, master: &[u8; 32]) -> Option<[u8; 32]> {
        self.slots.iter().filter(|s| s.kind == SlotKind::User && s.name == user).find_map(|s| s.open_user(master, &self.uuid))
    }

    /// Unwrap DK with an ML-KEM seed (a `Kem` slot for `name`, or `Recovery`).
    pub fn open_with_kem(&self, kind: SlotKind, name: Option<&str>, seed: &[u8; KEM_SEED_LEN]) -> Option<[u8; 32]> {
        self.slots
            .iter()
            .filter(|s| s.kind == kind && name.is_none_or(|n| s.name == n))
            .find_map(|s| s.open_kem(seed, &self.uuid))
    }

    /// Replace every slot of `kind` named `name` with `slot`.
    pub fn put_slot(&mut self, slot: Slot) {
        self.slots.retain(|s| !(s.kind == slot.kind && s.name == slot.name));
        self.slots.push(slot);
    }

    pub fn is_system(&self) -> bool {
        self.flags & FLAG_SYSTEM != 0
    }
}

/// What reading the four copies found.
pub struct Found {
    pub header: Header,
    /// Copies that hold this generation whole.
    pub good: [bool; 4],
}

/// Read all four copies; the highest whole generation wins. `n` = region size.
pub fn read_header<D: BlockDev>(dev: &mut D, n: u64) -> Result<Option<Found>, Error> {
    let Some(lay) = Layout::for_region(n) else { return Ok(None) };
    let mut best: Option<Header> = None;
    let mut gens = [0u64; 4];
    let mut buf = vec![0u8; HDR_BYTES];
    for (i, &at) in lay.hdr.iter().enumerate() {
        if dev.read(at, &mut buf).is_err() {
            continue;
        }
        if let Ok(h) = Header::decode(&buf) {
            if h.region != n || h.logical != lay.l {
                continue;
            }
            gens[i] = h.generation;
            if best.as_ref().is_none_or(|b| h.generation > b.generation) {
                best = Some(h);
            }
        }
    }
    Ok(best.map(|h| {
        let g = h.generation;
        Found { good: [gens[0] == g, gens[1] == g, gens[2] == g, gens[3] == g], header: h }
    }))
}

/// Write a new generation: each copy, then a flush, one at a time.
pub fn write_header<D: BlockDev>(dev: &mut D, lay: &Layout, h: &Header) -> Result<(), Error> {
    let b = h.encode()?;
    for &at in lay.hdr.iter() {
        dev.write(at, &b)?;
        dev.flush()?;
    }
    Ok(())
}

/// Erase every copy (decryption finished; the header was a tombstone).
pub fn erase_headers<D: BlockDev>(dev: &mut D, lay: &Layout) -> Result<(), Error> {
    let z = vec![0u8; HDR_BYTES];
    for &at in lay.hdr.iter().rev() {
        dev.write(at, &z)?;
        dev.flush()?;
    }
    Ok(())
}
