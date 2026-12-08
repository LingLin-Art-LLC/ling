//! Where everything sits in an encrypted region of `n` sectors.
//!
//! ```text
//!  0            L        L+64     L+128                             n-128    n-64  n
//!  | data (L)   | hdr 0  | hdr 1  | tags  ... | progress | conv | journal | aux | hdr 2 | hdr 3 |
//! ```
//!
//! * The data stays where it was: logical sector `i` is physical sector `i`,
//!   so a filesystem keeps its own layout and only has to end before `L`.
//! * One 16-byte tag per data sector, 32 per tag sector: ~3.1 % of the region.
//! * Everything is a function of `n` alone (`L` is the largest multiple of a
//!   conversion chunk that leaves room for the rest), so a damaged header can
//!   be found again from the region size, and the last two header copies are
//!   always at `n-128` / `n-64`.
//! * The first two header copies sit right after the data and the last two at
//!   the very end -- the whole tag area apart -- so one bad patch of flash
//!   cannot take all four.

pub const HDR_SECTORS: u64 = 64;
pub const PROGRESS_SECTORS: u64 = 8;
pub const CONV_SECTORS: u64 = 64;
pub const JOURNAL_SECTORS: u64 = 2048;
/// Plaintext aux area: the boot-region patch journal (first 64 sectors) and,
/// on the system volume, the two halves of the pre-auth store.
pub const AUX_SECTORS: u64 = 8192;
pub const PATCH_SECTORS: u64 = 64;
/// In-place conversion works in 1 MiB chunks.
pub const CHUNK: u64 = 2048;
pub const TAGS_PER_SECTOR: u64 = 32;
/// The smallest region worth encrypting (32 MiB).
pub const MIN_REGION: u64 = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub n: u64,
    /// Logical (usable) sectors: the filesystem must end at or before this.
    pub l: u64,
    pub hdr: [u64; 4],
    pub tags: u64,
    pub tag_sectors: u64,
    pub progress: u64,
    pub conv: u64,
    pub journal: u64,
    pub aux: u64,
}

const TAIL: u64 = HDR_SECTORS * 2 + AUX_SECTORS + JOURNAL_SECTORS + CONV_SECTORS + PROGRESS_SECTORS;

fn fits(n: u64, l: u64) -> bool {
    l + 2 * HDR_SECTORS + l.div_ceil(TAGS_PER_SECTOR) + TAIL <= n
}

impl Layout {
    pub fn for_region(n: u64) -> Option<Layout> {
        if n < MIN_REGION {
            return None;
        }
        let mut l = (n - TAIL - 2 * HDR_SECTORS) * TAGS_PER_SECTOR / (TAGS_PER_SECTOR + 1);
        l -= l % CHUNK;
        while l > 0 && !fits(n, l) {
            l -= CHUNK;
        }
        if l < 4 * CHUNK {
            return None;
        }
        let tag_sectors = l / TAGS_PER_SECTOR;
        let hdr3 = n - HDR_SECTORS;
        let hdr2 = hdr3 - HDR_SECTORS;
        let aux = hdr2 - AUX_SECTORS;
        let journal = aux - JOURNAL_SECTORS;
        let conv = journal - CONV_SECTORS;
        let progress = conv - PROGRESS_SECTORS;
        let tags = l + 2 * HDR_SECTORS;
        debug_assert!(tags + tag_sectors <= progress);
        Some(Layout { n, l, hdr: [l, l + HDR_SECTORS, hdr2, hdr3], tags, tag_sectors, progress, conv, journal, aux })
    }

    /// Sectors given up to encryption.
    pub fn overhead(&self) -> u64 {
        self.n - self.l
    }

    /// The tag sector holding `lba`'s tag, and the tag's byte offset in it.
    pub fn tag_pos(&self, lba: u64) -> (u64, usize) {
        (self.tags + lba / TAGS_PER_SECTOR, (lba % TAGS_PER_SECTOR) as usize * 16)
    }

    /// The pre-auth store halves (system volume).
    pub fn preauth_halves(&self) -> [(u64, u64); 2] {
        let half = (AUX_SECTORS - PATCH_SECTORS) / 2;
        [(self.aux + PATCH_SECTORS, half), (self.aux + PATCH_SECTORS + half, half)]
    }
}
