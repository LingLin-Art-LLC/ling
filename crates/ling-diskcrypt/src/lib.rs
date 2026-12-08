//! LingOS drive encryption, the part that does not depend on the kernel.
//!
//! * [`siv`]: AES-256-GCM-SIV (RFC 8452), the per-sector AEAD.
//! * [`layout`]: where the tags, headers, journals and the plaintext aux area
//!   sit in an encrypted region -- all computed from the region's size alone.
//! * [`header`]: the replicated, checksummed, ML-DSA-87-signed volume header
//!   and its key slots (keyring-derived user slots, ML-KEM-1024 slots for the
//!   recovery code and for admin grants).
//! * [`volume`]: the encrypted block device itself -- read / write / flush
//!   with a crash-safe tag journal, journal recovery, and the resumable
//!   in-place conversion (encrypt and decrypt) between plaintext and cipher.
//! * [`patch`]: a tiny redo journal for rewriting a filesystem's boot region
//!   (shrinking FAT32 / exFAT by the space the tags need) crash-safely.
//! * [`preauth`]: the small plaintext store of files sign-in needs before the
//!   system volume can be unlocked.
//! * [`recovery`]: the recovery code (text form, KDF chain to an ML-KEM seed).
//!
//! Everything is written against [`BlockDev`]; the kernel supplies real disks,
//! the tests an in-memory disk that loses unflushed writes at a "power cut".

#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod header;
pub mod layout;
pub mod patch;
pub mod preauth;
pub mod recovery;
pub mod siv;
pub mod volume;
#[cfg(any(test, feature = "memdev"))]
pub mod memdev;
#[cfg(test)]
mod tests;

pub const SECTOR: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoErr {
    Io,
    Range,
    /// Simulated power cut (memdev): nothing more reaches the disk.
    PowerCut,
}

/// A run of 512-byte sectors, addressed from 0 (the region's first sector).
pub trait BlockDev {
    fn sectors(&self) -> u64;
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoErr>;
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoErr>;
    /// Everything written before this call is on the medium.
    fn flush(&mut self) -> Result<(), IoErr>;
}

impl<T: BlockDev + ?Sized> BlockDev for &mut T {
    fn sectors(&self) -> u64 {
        (**self).sectors()
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoErr> {
        (**self).read(lba, buf)
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoErr> {
        (**self).write(lba, buf)
    }
    fn flush(&mut self) -> Result<(), IoErr> {
        (**self).flush()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io(IoErr),
    /// A sector whose tag matches no version ever written there: tampering or
    /// media corruption (the sector number is region-relative).
    Tamper(u64),
    /// Outside the logical device.
    Range,
    BadHeader(&'static str),
    WrongKey,
    /// A conversion chunk holds a sector that is neither the expected
    /// plaintext nor valid ciphertext; conversion stops, nothing is written.
    ConvertMismatch(u64),
    Refused(alloc::string::String),
}

impl From<IoErr> for Error {
    fn from(e: IoErr) -> Self {
        Error::Io(e)
    }
}

/// HKDF-SHA256 with the volume id as salt.
pub fn hkdf(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(Some(salt), ikm).expand(info, &mut out).expect("32 bytes");
    out
}

/// The keys one drive key (DK) expands to.
#[derive(Clone)]
pub struct VolumeKeys {
    /// The GCM-SIV key-generating key for sectors.
    pub sector: [u8; 32],
    /// Keyed-BLAKE3 MACs on journal / progress / conversion records.
    pub mac: [u8; 32],
    /// Keyed-BLAKE3 plaintext fingerprints in the conversion journal.
    pub conv: [u8; 32],
    /// ML-DSA-87 header-signing seed.
    pub sign: [u8; 32],
    /// MAC over the pre-auth store (written while unlocked).
    pub preauth: [u8; 32],
}

impl VolumeKeys {
    pub fn derive(dk: &[u8; 32], uuid: &[u8; 16]) -> Self {
        VolumeKeys {
            sector: hkdf(dk, uuid, b"lingos-diskcrypt v1 sector gcm-siv"),
            mac: hkdf(dk, uuid, b"lingos-diskcrypt v1 record mac"),
            conv: hkdf(dk, uuid, b"lingos-diskcrypt v1 conversion fingerprint"),
            sign: hkdf(dk, uuid, b"lingos-diskcrypt v1 header ml-dsa-87"),
            preauth: hkdf(dk, uuid, b"lingos-diskcrypt v1 preauth mac"),
        }
    }
}

impl Drop for VolumeKeys {
    fn drop(&mut self) {
        for k in [&mut self.sector, &mut self.mac, &mut self.conv, &mut self.sign, &mut self.preauth] {
            for b in k.iter_mut() {
                unsafe { core::ptr::write_volatile(b, 0) };
            }
        }
    }
}

/// 16-byte keyed BLAKE3 MAC.
pub fn mac16(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 16] {
    let mut h = blake3::Hasher::new_keyed(key);
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b) {
        d |= x ^ y;
    }
    d == 0
}

pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
