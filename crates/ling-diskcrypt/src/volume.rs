//! The encrypted block device.
//!
//! **Sectors.** Each 512-byte data sector is sealed with AES-256-GCM-SIV under
//! the drive's sector key; nonce = the sector number, associated data = the
//! drive id + sector number (a sector copied to another place, or onto
//! another drive, fails its tag). The 16-byte tag lives in the tag area.
//!
//! **Torn writes.** A sector and its tag are two separate writes, so a power
//! cut can leave a new sector with an old tag or the other way round. Every
//! write therefore first appends `(sector, old tag, new tag)` to a small
//! journal ring and flushes; only then are the data and tag sectors written.
//! After a crash, recovery re-checks every sector the ring names and accepts
//! it if it matches its in-place tag or any tag the journal recorded for it
//! (old or new: disks write whole 512-byte sectors, so each sector holds one
//! of the versions), rewriting the tag sector to match. A sector that matches
//! none was not written by us: it is reported, never returned as data.
//!
//! The next write's journal flush also makes the previous write's data
//! durable before anything newer is issued, so the order in which a
//! filesystem's writes reach the disk is kept (lingfs's commit protocol and
//! the FAT drivers rely on it).
//!
//! **Conversion.** In-place encryption works 1 MiB chunk by chunk from the
//! start: the chunk's tags are written, then a conversion record holding a
//! keyed fingerprint of every plaintext sector, a flush, the ciphertext, a
//! flush, and the progress boundary (two alternating MAC'd sectors), a flush.
//! After a power cut the chunk at the boundary is redone sector by sector:
//! valid ciphertext stays, a sector matching its fingerprint is (re)encrypted
//! -- GCM-SIV is deterministic, so the result is bit-identical -- and anything
//! else stops the conversion untouched. Decryption runs the same way back.

use crate::header::{erase_headers, write_header, Header, State};
use crate::layout::{Layout, CHUNK, JOURNAL_SECTORS};
use crate::siv::Siv;
use crate::{le16, le32, le64, mac16, BlockDev, Error, VolumeKeys, SECTOR};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

/// Which part of the logical device is cipher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Cipher,
    /// [0, b) cipher, [b, L) still plaintext.
    Encrypting(u64),
    /// [0, b) plaintext again, [b, L) cipher.
    Decrypting(u64),
}

const J_MAGIC: &[u8; 4] = b"LDJ1";
const P_MAGIC: &[u8; 4] = b"LDP1";
const C_MAGIC: &[u8; 4] = b"LDV1";
const J_PER_SECTOR: usize = 12;
const J_ENTRY: usize = 40;
/// At most this many journal sectors per write batch (384 data sectors).
const J_BATCH_SECTORS: usize = 32;
const TAG_CACHE_MAX: usize = 8192;

pub struct Stats {
    pub reads: u64,
    pub writes: u64,
    pub journal_sectors: u64,
    pub repaired: u64,
}

pub struct Volume<D: BlockDev> {
    pub dev: D,
    pub lay: Layout,
    pub hdr: Header,
    keys: VolumeKeys,
    siv: Siv,
    pub mode: Mode,
    tagc: BTreeMap<u64, Box<[u8; SECTOR]>>,
    jpos: u64,
    jseq: u64,
    pseq: u64,
    cseq: u64,
    /// Sectors found matching none of their known tags (region-relative).
    pub bad: BTreeSet<u64>,
    pub stats: Stats,
}

fn nonce(lba: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..8].copy_from_slice(&lba.to_le_bytes());
    n[8..].copy_from_slice(b"LDC1");
    n
}

fn aad(uuid: &[u8; 16], lba: u64) -> [u8; 24] {
    let mut a = [0u8; 24];
    a[..16].copy_from_slice(uuid);
    a[16..].copy_from_slice(&lba.to_le_bytes());
    a
}

impl<D: BlockDev> Volume<D> {
    fn new(dev: D, hdr: Header, dk: &[u8; 32]) -> Result<Self, Error> {
        let lay = Layout::for_region(hdr.region).ok_or(Error::BadHeader("region size"))?;
        if lay.l != hdr.logical || dev.sectors() < lay.n {
            return Err(Error::BadHeader("layout does not match the device"));
        }
        let keys = VolumeKeys::derive(dk, &hdr.uuid);
        let siv = Siv::new(&keys.sector);
        Ok(Volume {
            dev,
            lay,
            hdr,
            keys,
            siv,
            mode: Mode::Cipher,
            tagc: BTreeMap::new(),
            jpos: 0,
            jseq: 1,
            pseq: 0,
            cseq: 0,
            bad: BTreeSet::new(),
            stats: Stats { reads: 0, writes: 0, journal_sectors: 0, repaired: 0 },
        })
    }

    /// Start converting a plaintext region: `hdr` describes it (state is set
    /// to Encrypting, slots already in it). The caller has checked that the
    /// filesystem ends before `L` and the tail is free.
    pub fn create(dev: D, mut hdr: Header, dk: &[u8; 32]) -> Result<Self, Error> {
        hdr.state = State::Encrypting;
        // the progress record goes first: a header without one never exists
        let mut v = Self::new(dev, hdr, dk)?;
        v.mode = Mode::Encrypting(0);
        v.write_progress(1, 0)?;
        v.dev.flush()?;
        let seed = v.keys.sign;
        v.hdr.sign(&seed);
        write_header(&mut v.dev, &v.lay, &v.hdr)?;
        Ok(v)
    }

    /// Unlock: `hdr` from `read_header`, `dk` from a key slot. Checks the
    /// signature, then finishes whatever a power cut interrupted.
    pub fn open(dev: D, hdr: Header, dk: &[u8; 32]) -> Result<Self, Error> {
        let mut v = Self::new(dev, hdr, dk)?;
        let seed = v.keys.sign;
        if !v.hdr.verify_signature(&seed) {
            return Err(Error::WrongKey);
        }
        let (pseq, op, b) = v.read_progress()?;
        v.pseq = pseq;
        v.mode = match v.hdr.state {
            State::Encrypted => Mode::Cipher,
            State::Encrypting if op == 1 => Mode::Encrypting(b),
            State::Decrypting if op == 2 => Mode::Decrypting(b),
            State::Decrypting => Mode::Decrypting(0),
            _ => return Err(Error::BadHeader("state and progress disagree")),
        };
        v.recover_conversion()?;
        v.recover_journal()?;
        Ok(v)
    }

    pub fn logical(&self) -> u64 {
        self.lay.l
    }

    pub fn boundary(&self) -> u64 {
        match self.mode {
            Mode::Cipher => self.lay.l,
            Mode::Encrypting(b) | Mode::Decrypting(b) => b,
        }
    }

    fn is_cipher(&self, lba: u64) -> bool {
        match self.mode {
            Mode::Cipher => true,
            Mode::Encrypting(b) => lba < b,
            Mode::Decrypting(b) => lba >= b,
        }
    }

    // ── tags ──────────────────────────────────────────────────────────────

    fn tag_sector(&mut self, ts: u64) -> Result<&mut Box<[u8; SECTOR]>, Error> {
        if !self.tagc.contains_key(&ts) {
            if self.tagc.len() >= TAG_CACHE_MAX {
                self.tagc.clear(); // every cached sector is already on disk
            }
            let mut b = Box::new([0u8; SECTOR]);
            self.dev.read(ts, &mut b[..])?;
            self.tagc.insert(ts, b);
        }
        Ok(self.tagc.get_mut(&ts).unwrap())
    }

    fn get_tag(&mut self, lba: u64) -> Result<[u8; 16], Error> {
        let (ts, off) = self.lay.tag_pos(lba);
        let s = self.tag_sector(ts)?;
        Ok(s[off..off + 16].try_into().unwrap())
    }

    fn set_tag(&mut self, lba: u64, tag: &[u8; 16]) -> Result<u64, Error> {
        let (ts, off) = self.lay.tag_pos(lba);
        let s = self.tag_sector(ts)?;
        s[off..off + 16].copy_from_slice(tag);
        Ok(ts)
    }

    fn write_tag_sectors(&mut self, set: &BTreeSet<u64>) -> Result<(), Error> {
        // consecutive tag sectors go out as one write
        let list: Vec<u64> = set.iter().copied().collect();
        let mut i = 0;
        while i < list.len() {
            let mut j = i + 1;
            while j < list.len() && list[j] == list[j - 1] + 1 {
                j += 1;
            }
            let mut buf = vec![0u8; (j - i) * SECTOR];
            for k in i..j {
                buf[(k - i) * SECTOR..(k - i + 1) * SECTOR].copy_from_slice(&self.tagc[&list[k]][..]);
            }
            self.dev.write(list[i], &buf)?;
            i = j;
        }
        Ok(())
    }

    fn open_sector(&self, lba: u64, ct: &[u8], tag: &[u8; 16], out: &mut [u8]) -> bool {
        self.siv.open_to(&nonce(lba), &aad(&self.hdr.uuid, lba), ct, tag, out)
    }

    fn seal_sector(&self, lba: u64, buf: &mut [u8]) -> [u8; 16] {
        self.siv.seal(&nonce(lba), &aad(&self.hdr.uuid, lba), buf)
    }

    // ── reads and writes ─────────────────────────────────────────────────

    /// Read `buf.len() / 512` logical sectors.
    pub fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error> {
        let n = (buf.len() / SECTOR) as u64;
        if lba + n > self.lay.l || buf.len() % SECTOR != 0 {
            return Err(Error::Range);
        }
        self.stats.reads += n;
        // runs of the same kind (cipher / plain) at a time
        let mut i = 0u64;
        while i < n {
            let c = self.is_cipher(lba + i);
            let mut j = i + 1;
            while j < n && self.is_cipher(lba + j) == c {
                j += 1;
            }
            let part = &mut buf[(i as usize) * SECTOR..(j as usize) * SECTOR];
            self.dev.read(lba + i, part)?;
            if c {
                let mut ct = [0u8; SECTOR];
                for k in 0..(j - i) {
                    let s = lba + i + k;
                    let tag = self.get_tag(s)?;
                    let sec = &mut part[k as usize * SECTOR..(k as usize + 1) * SECTOR];
                    ct.copy_from_slice(sec);
                    if !self.open_sector(s, &ct, &tag, sec) {
                        self.bad.insert(s);
                        return Err(Error::Tamper(s));
                    }
                }
            }
            i = j;
        }
        Ok(())
    }

    /// Write `buf.len() / 512` logical sectors.
    pub fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), Error> {
        let n = (buf.len() / SECTOR) as u64;
        if lba + n > self.lay.l || buf.len() % SECTOR != 0 {
            return Err(Error::Range);
        }
        self.stats.writes += n;
        let mut i = 0u64;
        while i < n {
            let c = self.is_cipher(lba + i);
            let mut j = i + 1;
            while j < n && self.is_cipher(lba + j) == c {
                j += 1;
            }
            let part = &buf[(i as usize) * SECTOR..(j as usize) * SECTOR];
            if c {
                for (k, chunk) in part.chunks(J_BATCH_SECTORS * J_PER_SECTOR * SECTOR).enumerate() {
                    self.write_cipher(lba + i + (k * J_BATCH_SECTORS * J_PER_SECTOR) as u64, chunk)?;
                }
            } else {
                self.dev.write(lba + i, part)?;
            }
            i = j;
        }
        // a write that returned is on the medium (as with the plain drivers)
        self.dev.flush()?;
        Ok(())
    }

    fn write_cipher(&mut self, lba: u64, pt: &[u8]) -> Result<(), Error> {
        let n = pt.len() / SECTOR;
        let mut ct = pt.to_vec();
        let mut entries: Vec<(u64, [u8; 16], [u8; 16])> = Vec::with_capacity(n);
        for k in 0..n {
            let s = lba + k as u64;
            let old = self.get_tag(s)?;
            let new = self.seal_sector(s, &mut ct[k * SECTOR..(k + 1) * SECTOR]);
            entries.push((s, old, new));
        }
        // 1. the journal, flushed
        self.append_journal(&entries)?;
        self.dev.flush()?;
        // 2. data, then the tag sectors
        self.dev.write(lba, &ct)?;
        let mut touched = BTreeSet::new();
        for (s, _, new) in &entries {
            touched.insert(self.set_tag(*s, new)?);
        }
        self.write_tag_sectors(&touched)?;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), Error> {
        self.dev.flush()?;
        Ok(())
    }

    // ── the tag journal ──────────────────────────────────────────────────

    fn journal_mac(&self, s: &[u8], pos: u64) -> [u8; 16] {
        mac16(&self.keys.mac, &[b"journal", &self.hdr.uuid, &pos.to_le_bytes(), &s[..496]])
    }

    fn append_journal(&mut self, entries: &[(u64, [u8; 16], [u8; 16])]) -> Result<(), Error> {
        for group in entries.chunks(J_PER_SECTOR) {
            let mut s = [0u8; SECTOR];
            s[0..4].copy_from_slice(J_MAGIC);
            s[4..12].copy_from_slice(&self.jseq.to_le_bytes());
            s[12..14].copy_from_slice(&(group.len() as u16).to_le_bytes());
            for (k, (lba, old, new)) in group.iter().enumerate() {
                let o = 16 + k * J_ENTRY;
                s[o..o + 8].copy_from_slice(&lba.to_le_bytes());
                s[o + 8..o + 24].copy_from_slice(old);
                s[o + 24..o + 40].copy_from_slice(new);
            }
            let pos = self.jpos % JOURNAL_SECTORS;
            let m = self.journal_mac(&s, pos);
            s[496..512].copy_from_slice(&m);
            self.dev.write(self.lay.journal + pos, &s)?;
            self.jpos = (self.jpos + 1) % JOURNAL_SECTORS;
            self.jseq += 1;
            self.stats.journal_sectors += 1;
        }
        Ok(())
    }

    /// After any shutdown (clean or not): re-check every sector the journal
    /// names and make its in-place tag the one its data matches.
    fn recover_journal(&mut self) -> Result<(), Error> {
        let mut ring = vec![0u8; JOURNAL_SECTORS as usize * SECTOR];
        self.dev.read(self.lay.journal, &mut ring)?;
        let mut cands: BTreeMap<u64, Vec<[u8; 16]>> = BTreeMap::new();
        let mut best: Option<(u64, u64)> = None; // (seq, pos)
        for pos in 0..JOURNAL_SECTORS {
            let s = &ring[pos as usize * SECTOR..(pos as usize + 1) * SECTOR];
            if &s[0..4] != J_MAGIC || !crate::ct_eq(&s[496..512], &self.journal_mac(s, pos)) {
                continue;
            }
            let seq = le64(s, 4);
            if best.is_none_or(|b| seq > b.0) {
                best = Some((seq, pos));
            }
            let cnt = (le16(s, 12) as usize).min(J_PER_SECTOR);
            for k in 0..cnt {
                let o = 16 + k * J_ENTRY;
                let lba = le64(s, o);
                if lba >= self.lay.l {
                    continue;
                }
                let e = cands.entry(lba).or_default();
                e.push(s[o + 8..o + 24].try_into().unwrap());
                e.push(s[o + 24..o + 40].try_into().unwrap());
            }
        }
        if let Some((seq, pos)) = best {
            self.jseq = seq + 1;
            self.jpos = (pos + 1) % JOURNAL_SECTORS;
        }
        let mut touched = BTreeSet::new();
        let mut ct = [0u8; SECTOR];
        let mut out = [0u8; SECTOR];
        for (lba, tags) in cands {
            if !self.is_cipher(lba) {
                continue; // decrypted since (or never encrypted)
            }
            self.dev.read(lba, &mut ct)?;
            let cur = self.get_tag(lba)?;
            if self.open_sector(lba, &ct, &cur, &mut out) {
                continue;
            }
            match tags.iter().find(|t| self.open_sector(lba, &ct, t, &mut out)) {
                Some(t) => {
                    let t = *t;
                    touched.insert(self.set_tag(lba, &t)?);
                    self.stats.repaired += 1;
                },
                None => {
                    self.bad.insert(lba);
                },
            }
        }
        if !touched.is_empty() {
            self.write_tag_sectors(&touched)?;
            self.dev.flush()?;
        }
        Ok(())
    }

    // ── progress + conversion ────────────────────────────────────────────

    fn progress_mac(&self, s: &[u8], pos: u64) -> [u8; 16] {
        mac16(&self.keys.mac, &[b"progress", &self.hdr.uuid, &pos.to_le_bytes(), &s[..24]])
    }

    fn write_progress(&mut self, seq: u64, b: u64) -> Result<(), Error> {
        let op: u32 = match self.mode {
            Mode::Decrypting(_) => 2,
            _ => 1,
        };
        let mut s = [0u8; SECTOR];
        s[0..4].copy_from_slice(P_MAGIC);
        s[4..12].copy_from_slice(&seq.to_le_bytes());
        s[12..16].copy_from_slice(&op.to_le_bytes());
        s[16..24].copy_from_slice(&b.to_le_bytes());
        let pos = seq % 2;
        let m = self.progress_mac(&s, pos);
        s[24..40].copy_from_slice(&m);
        self.dev.write(self.lay.progress + pos, &s)?;
        self.pseq = seq;
        Ok(())
    }

    /// (seq, op, boundary) of the newest valid progress record.
    fn read_progress(&mut self) -> Result<(u64, u32, u64), Error> {
        let mut best = (0u64, 0u32, 0u64);
        for pos in 0..2u64 {
            let mut s = [0u8; SECTOR];
            self.dev.read(self.lay.progress + pos, &mut s)?;
            if &s[0..4] != P_MAGIC || !crate::ct_eq(&s[24..40], &self.progress_mac(&s, pos)) {
                continue;
            }
            let seq = le64(&s, 4);
            let b = le64(&s, 16);
            if seq > best.0 && b <= self.lay.l && b % CHUNK == 0 {
                best = (seq, le32(&s, 12), b);
            }
        }
        if best.0 == 0 && self.hdr.state != State::Encrypted {
            return Err(Error::BadHeader("no progress record"));
        }
        Ok(best)
    }

    fn fingerprint(&self, lba: u64, data: &[u8]) -> [u8; 8] {
        mac16(&self.keys.conv, &[&lba.to_le_bytes(), data])[..8].try_into().unwrap()
    }

    fn conv_mac(&self, hdr: &[u8], fps: &[u8]) -> [u8; 16] {
        mac16(&self.keys.mac, &[b"conversion", &self.hdr.uuid, &hdr[..32], fps])
    }

    fn write_conv(&mut self, op: u32, s: u64, e: u64, fps: &[u8]) -> Result<(), Error> {
        self.cseq += 1;
        let mut rec = vec![0u8; SECTOR + fps.len().div_ceil(SECTOR) * SECTOR];
        rec[0..4].copy_from_slice(C_MAGIC);
        rec[4..12].copy_from_slice(&self.cseq.to_le_bytes());
        rec[12..16].copy_from_slice(&op.to_le_bytes());
        rec[16..24].copy_from_slice(&s.to_le_bytes());
        rec[24..32].copy_from_slice(&e.to_le_bytes());
        let m = self.conv_mac(&rec[..32], fps);
        rec[32..48].copy_from_slice(&m);
        rec[SECTOR..SECTOR + fps.len()].copy_from_slice(fps);
        self.dev.write(self.lay.conv, &rec)?;
        Ok(())
    }

    /// The conversion record, if whole: (op, start, end, fingerprints).
    fn read_conv(&mut self) -> Result<Option<(u32, u64, u64, Vec<u8>)>, Error> {
        let mut rec = vec![0u8; (1 + (CHUNK as usize * 8).div_ceil(SECTOR)) * SECTOR];
        self.dev.read(self.lay.conv, &mut rec)?;
        if &rec[0..4] != C_MAGIC {
            return Ok(None);
        }
        let (op, s, e) = (le32(&rec, 12), le64(&rec, 16), le64(&rec, 24));
        if e <= s || e - s > CHUNK || e > self.lay.l {
            return Ok(None);
        }
        let fps = rec[SECTOR..SECTOR + (e - s) as usize * 8].to_vec();
        if !crate::ct_eq(&rec[32..48], &self.conv_mac(&rec[..32], &fps)) {
            return Ok(None);
        }
        self.cseq = self.cseq.max(le64(&rec, 4));
        Ok(Some((op, s, e, fps)))
    }

    /// Convert one chunk at the boundary. Ok(true) = the whole device is done
    /// (call `finish_encrypt` / `finish_decrypt`).
    pub fn convert_step(&mut self) -> Result<bool, Error> {
        let (enc, b) = match self.mode {
            Mode::Cipher => return Ok(true),
            Mode::Encrypting(b) => (true, b),
            Mode::Decrypting(b) => (false, b),
        };
        if b >= self.lay.l {
            return Ok(true);
        }
        let e = (b + CHUNK).min(self.lay.l);
        let n = (e - b) as usize;
        let mut data = vec![0u8; n * SECTOR];
        self.dev.read(b, &mut data)?;
        let mut fps = vec![0u8; n * 8];
        if enc {
            let mut tags = vec![0u8; n * 16];
            for k in 0..n {
                let s = b + k as u64;
                let sec = &mut data[k * SECTOR..(k + 1) * SECTOR];
                fps[k * 8..k * 8 + 8].copy_from_slice(&self.fingerprint(s, sec));
                let t = self.seal_sector(s, sec);
                tags[k * 16..k * 16 + 16].copy_from_slice(&t);
            }
            // whole tag sectors (b and e are multiples of 32)
            let (ts, _) = self.lay.tag_pos(b);
            self.dev.write(ts, &tags)?;
            for (k, chunk) in tags.chunks(SECTOR).enumerate() {
                let mut sb = Box::new([0u8; SECTOR]);
                sb.copy_from_slice(chunk);
                self.tagc.insert(ts + k as u64, sb);
            }
            self.write_conv(1, b, e as u64, &fps)?;
            self.dev.flush()?;
            self.dev.write(b, &data)?;
            self.dev.flush()?;
            self.mode = Mode::Encrypting(e);
        } else {
            let mut ct = [0u8; SECTOR];
            for k in 0..n {
                let s = b + k as u64;
                let tag = self.get_tag(s)?;
                let sec = &mut data[k * SECTOR..(k + 1) * SECTOR];
                ct.copy_from_slice(sec);
                if !self.open_sector(s, &ct, &tag, sec) {
                    self.bad.insert(s);
                    return Err(Error::Tamper(s)); // nothing written for this chunk
                }
                fps[k * 8..k * 8 + 8].copy_from_slice(&self.fingerprint(s, sec));
            }
            self.write_conv(2, b, e, &fps)?;
            self.dev.flush()?;
            self.dev.write(b, &data)?;
            self.dev.flush()?;
            self.mode = Mode::Decrypting(e);
        }
        let seq = self.pseq + 1;
        self.write_progress(seq, e)?;
        self.dev.flush()?;
        Ok(e >= self.lay.l)
    }

    /// Redo the chunk at the boundary if a conversion record says it started.
    fn recover_conversion(&mut self) -> Result<(), Error> {
        let (enc, b) = match self.mode {
            Mode::Cipher => return Ok(()),
            Mode::Encrypting(b) => (true, b),
            Mode::Decrypting(b) => (false, b),
        };
        let Some((op, s, e, fps)) = self.read_conv()? else { return Ok(()) };
        if s != b || op != if enc { 1 } else { 2 } {
            return Ok(()); // an older chunk's record: the boundary chunk never started
        }
        let mut sec = [0u8; SECTOR];
        let mut out = [0u8; SECTOR];
        for k in 0..(e - s) as usize {
            let lba = s + k as u64;
            self.dev.read(lba, &mut sec)?;
            let tag = self.get_tag(lba)?;
            let fp: [u8; 8] = fps[k * 8..k * 8 + 8].try_into().unwrap();
            if enc {
                if self.open_sector(lba, &sec, &tag, &mut out) {
                    continue; // already cipher
                }
                if self.fingerprint(lba, &sec) != fp {
                    return Err(Error::ConvertMismatch(lba));
                }
                let t = self.seal_sector(lba, &mut sec);
                if t != tag {
                    return Err(Error::ConvertMismatch(lba));
                }
                self.dev.write(lba, &sec)?;
            } else {
                if self.fingerprint(lba, &sec) == fp {
                    continue; // already plain
                }
                if !self.open_sector(lba, &sec, &tag, &mut out) || self.fingerprint(lba, &out) != fp {
                    return Err(Error::ConvertMismatch(lba));
                }
                self.dev.write(lba, &out)?;
            }
        }
        self.dev.flush()?;
        self.mode = if enc { Mode::Encrypting(e) } else { Mode::Decrypting(e) };
        let seq = self.pseq + 1;
        self.write_progress(seq, e)?;
        self.dev.flush()?;
        Ok(())
    }

    // ── the header ───────────────────────────────────────────────────────

    /// Write a changed header (slots, state) as a new signed generation.
    pub fn commit_header(&mut self) -> Result<(), Error> {
        self.hdr.generation += 1;
        let seed = self.keys.sign;
        self.hdr.sign(&seed);
        write_header(&mut self.dev, &self.lay, &self.hdr)
    }

    /// The boundary reached the end: the drive is fully encrypted.
    pub fn finish_encrypt(&mut self) -> Result<(), Error> {
        if self.mode != Mode::Encrypting(self.lay.l) {
            return Err(Error::Refused(alloc::string::String::from("the conversion is not finished")));
        }
        self.hdr.state = State::Encrypted;
        self.commit_header()?;
        self.mode = Mode::Cipher;
        Ok(())
    }

    /// Start converting back to plaintext.
    pub fn begin_decrypt(&mut self) -> Result<(), Error> {
        if self.mode != Mode::Cipher {
            return Err(Error::Refused(alloc::string::String::from("a conversion is already running")));
        }
        self.mode = Mode::Decrypting(0);
        let seq = self.pseq + 1;
        self.write_progress(seq, 0)?;
        self.dev.flush()?;
        self.hdr.state = State::Decrypting;
        self.commit_header()
    }

    /// Decryption finished: a tombstone header (state Plain), then every copy
    /// erased. The filesystem's own geometry is the caller's to restore first.
    pub fn finish_decrypt(&mut self) -> Result<(), Error> {
        if self.mode != Mode::Decrypting(self.lay.l) {
            return Err(Error::Refused(alloc::string::String::from("the conversion is not finished")));
        }
        self.hdr.state = State::Plain;
        self.commit_header()?;
        erase_headers(&mut self.dev, &self.lay)?;
        Ok(())
    }

    /// The pre-auth store's MAC key (system volume).
    pub fn preauth_key(&self) -> [u8; 32] {
        self.keys.preauth
    }

    /// Re-check every sector of the logical device (a scrub): the bad ones.
    pub fn verify_all(&mut self, mut progress: impl FnMut(u64, u64)) -> Result<Vec<u64>, Error> {
        let mut found = Vec::new();
        let step = 256u64;
        let mut buf = vec![0u8; step as usize * SECTOR];
        let mut lba = 0;
        while lba < self.lay.l {
            let n = step.min(self.lay.l - lba);
            let part = &mut buf[..n as usize * SECTOR];
            if self.read(lba, part).is_err() {
                // narrow it down sector by sector
                for k in 0..n {
                    let mut one = [0u8; SECTOR];
                    if let Err(Error::Tamper(s)) = self.read(lba + k, &mut one) {
                        found.push(s);
                    }
                }
            }
            lba += n;
            progress(lba, self.lay.l);
        }
        Ok(found)
    }
}

