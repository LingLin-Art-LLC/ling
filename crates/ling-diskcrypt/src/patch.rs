//! A redo journal for a handful of sector rewrites that must land together
//! -- shrinking a FAT32 / exFAT volume rewrites its boot sector, the exFAT
//! boot checksum sector and the backup boot region. It is written before any
//! key exists, so it is checksummed, not keyed: record, flush, the writes, a
//! flush, then the record is erased. Finding a whole record at the next probe
//! means the writes may be half done: they are simply written again.

use crate::{le32, le64, BlockDev, Error, SECTOR};
use alloc::vec;
use alloc::vec::Vec;

const MAGIC: &[u8; 4] = b"LDPT";
pub const MAX_WRITES: usize = 48;

fn sum(head: &[u8], body: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"lingos-diskcrypt patch");
    h.update(&head[..480]);
    h.update(body);
    *h.finalize().as_bytes()
}

/// Rewrite `writes` (region-relative sector, new content) crash-safely using
/// the journal at `at` (64 sectors).
pub fn apply<D: BlockDev>(dev: &mut D, at: u64, writes: &[(u64, [u8; SECTOR])]) -> Result<(), Error> {
    if writes.is_empty() || writes.len() > MAX_WRITES {
        return Err(Error::Refused(alloc::string::String::from("patch: bad size")));
    }
    let mut rec = vec![0u8; (1 + writes.len()) * SECTOR];
    rec[0..4].copy_from_slice(MAGIC);
    rec[4..8].copy_from_slice(&(writes.len() as u32).to_le_bytes());
    for (i, (lba, data)) in writes.iter().enumerate() {
        rec[8 + i * 8..16 + i * 8].copy_from_slice(&lba.to_le_bytes());
        rec[(1 + i) * SECTOR..(2 + i) * SECTOR].copy_from_slice(data);
    }
    let s = sum(&rec[..SECTOR], &rec[SECTOR..]);
    rec[480..512].copy_from_slice(&s);
    dev.write(at, &rec)?;
    dev.flush()?;
    for (lba, data) in writes {
        dev.write(*lba, data)?;
    }
    dev.flush()?;
    dev.write(at, &[0u8; SECTOR])?;
    dev.flush()?;
    Ok(())
}

/// Finish a patch a power cut interrupted. Ok(true) = one was redone.
pub fn recover<D: BlockDev>(dev: &mut D, at: u64) -> Result<bool, Error> {
    let mut head = [0u8; SECTOR];
    dev.read(at, &mut head)?;
    if &head[0..4] != MAGIC {
        return Ok(false);
    }
    let n = le32(&head, 4) as usize;
    if n == 0 || n > MAX_WRITES {
        return Ok(false);
    }
    let mut body = vec![0u8; n * SECTOR];
    dev.read(at + 1, &mut body)?;
    if sum(&head, &body) != head[480..512] {
        return Ok(false);
    }
    let writes: Vec<(u64, [u8; SECTOR])> =
        (0..n).map(|i| (le64(&head, 8 + i * 8), body[i * SECTOR..(i + 1) * SECTOR].try_into().unwrap())).collect();
    for (lba, data) in &writes {
        dev.write(*lba, data)?;
    }
    dev.flush()?;
    dev.write(at, &[0u8; SECTOR])?;
    dev.flush()?;
    Ok(true)
}
