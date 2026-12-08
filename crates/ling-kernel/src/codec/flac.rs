//! FLAC decoding (RFC 9639 / xiph.org/flac/format.html), no_std + alloc only.
//!
//! * Any number of ID3v2 tags in front of `fLaC` (taggers that treat FLAC like MP3).
//! * Metadata of any size: STREAMINFO is read, a SEEKTABLE kept for seeking, everything
//!   else (a multi-MiB cover PICTURE, PADDING, VORBIS_COMMENT) skipped by its length.
//! * Frames: fixed and variable block size, every block-size / sample-rate / sample-size
//!   code, header CRC-8 and frame CRC-16 checked (a damaged frame is skipped and the decoder
//!   finds the next sync), CONSTANT / VERBATIM / FIXED (orders 0-4) / LPC (orders 1-32)
//!   subframes, Rice and Rice2 residuals with any partition order and escape partitions,
//!   wasted bits, independent / left-side / right-side / mid-side stereo, 1-8 channels,
//!   4-32 bits per sample (a 32-bit stream's 33-bit side channel included).
//! * Streaming: [`Reader`] pulls the file through a [`Source`] a window at a time, so a
//!   long file never has to be in memory whole -- the kernel heap's largest block is 64 MiB.
//!
//! Output is per channel, at the stream's own bit depth (`Reader::chans`); [`decode`] is
//! the whole-file helper (interleaved 16-bit, at most two channels).

use alloc::vec;
use alloc::vec::Vec;

/// Where the file's bytes come from.
pub trait Source {
    fn size(&self) -> u64;
    /// The bytes at `off..off + buf.len()` (all inside the file), false on a read error.
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> bool;
}

impl<S: Source + ?Sized> Source for &mut S {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> bool {
        (**self).read_at(off, buf)
    }
}

/// A file already in memory.
pub struct SliceSource<'a>(pub &'a [u8]);

impl Source for SliceSource<'_> {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> bool {
        let o = off as usize;
        match self.0.get(o..o + buf.len()) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            },
            None => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamInfo {
    pub min_block: u32,
    pub max_block: u32,
    pub max_frame: u32,
    pub rate: u32,
    pub channels: u32,
    pub bps: u32,
    /// Samples per channel (0: unknown).
    pub total: u64,
}

/// Bytes of ID3v2 tags at the start of `d` (0 when there are none).
pub fn id3_len(d: &[u8]) -> usize {
    let mut off = 0usize;
    while d.len() >= off + 10 && &d[off..off + 3] == b"ID3" {
        let s = &d[off + 6..off + 10];
        if s.iter().any(|&b| b & 0x80 != 0) {
            break;
        }
        let size = ((s[0] as usize) << 21) | ((s[1] as usize) << 14) | ((s[2] as usize) << 7) | s[3] as usize;
        let footer = if d[off + 5] & 0x10 != 0 { 10 } else { 0 };
        off += 10 + size + footer;
    }
    off
}

/// Is this a FLAC file (with or without ID3v2 tags in front)?
pub fn is_flac(d: &[u8]) -> bool {
    let o = id3_len(d);
    d.get(o..o + 4) == Some(b"fLaC")
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum E {
    /// Ran off the end of the bytes at hand (more of the file may fix it).
    More,
    /// Not a valid frame.
    Bad,
}

type R<T> = Result<T, E>;

/// MSB-first bit reader over a byte slice; reads past `d` fail with `More`.
struct Bits<'a> {
    d: &'a [u8],
    pos: usize, // bit position
    lim: usize, // bits available
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Self {
        Bits { d, pos: 0, lim: d.len() * 8 }
    }

    /// The next 64 bits from `pos` (zeros past the end).
    #[inline(always)]
    fn peek(&self) -> u64 {
        let i = self.pos >> 3;
        let w = if i + 8 <= self.d.len() {
            u64::from_be_bytes([self.d[i], self.d[i + 1], self.d[i + 2], self.d[i + 3], self.d[i + 4], self.d[i + 5], self.d[i + 6], self.d[i + 7]])
        } else {
            let mut w = 0u64;
            for k in 0..8 {
                w = (w << 8) | *self.d.get(i + k).unwrap_or(&0) as u64;
            }
            w
        };
        w << (self.pos & 7)
    }

    /// `n` (0..=56) bits.
    #[inline(always)]
    fn bits(&mut self, n: u32) -> R<u64> {
        if n == 0 {
            return Ok(0);
        }
        if self.pos + n as usize > self.lim {
            return Err(E::More);
        }
        let v = self.peek() >> (64 - n);
        self.pos += n as usize;
        Ok(v)
    }

    #[inline(always)]
    fn u(&mut self, n: u32) -> R<u32> {
        Ok(self.bits(n)? as u32)
    }

    /// A two's-complement `n`-bit number (n <= 33).
    #[inline(always)]
    fn signed(&mut self, n: u32) -> R<i64> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.bits(n)?;
        Ok(((v << (64 - n)) as i64) >> (64 - n))
    }

    /// Zeros before the next one bit (the one is consumed).
    #[inline(always)]
    fn unary(&mut self) -> R<u32> {
        let mut q = 0u32;
        loop {
            let w = self.peek();
            let avail = 64 - (self.pos & 7) as u32;
            let lz = w.leading_zeros();
            if lz < avail {
                if self.pos + lz as usize + 1 > self.lim {
                    return Err(E::More);
                }
                self.pos += lz as usize + 1;
                return Ok(q + lz);
            }
            q += avail;
            self.pos += avail as usize;
            if self.pos > self.lim {
                return Err(E::More);
            }
            if q > 1 << 26 {
                return Err(E::Bad);
            }
        }
    }

    fn align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }

    fn byte_pos(&self) -> usize {
        self.pos >> 3
    }
}

const fn crc8_table() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn crc16_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC8: [u8; 256] = crc8_table();
static CRC16: [u16; 256] = crc16_table();

fn crc8(d: &[u8]) -> u8 {
    d.iter().fold(0u8, |c, &b| CRC8[(c ^ b) as usize])
}

fn crc16(d: &[u8]) -> u16 {
    d.iter().fold(0u16, |c, &b| (c << 8) ^ CRC16[((c >> 8) as u8 ^ b) as usize])
}

/// Residual of a FIXED / LPC subframe into `out[order..block]`.
fn residual(b: &mut Bits, order: usize, block: usize, out: &mut [i32]) -> R<()> {
    let (pbits, escape) = match b.u(2)? {
        0 => (4, 15),
        1 => (5, 31),
        _ => return Err(E::Bad),
    };
    let porder = b.u(4)?;
    let parts = 1usize << porder;
    if porder > 0 && block % parts != 0 {
        return Err(E::Bad);
    }
    let per = block >> porder;
    if per < order {
        return Err(E::Bad);
    }
    let mut i = order;
    for p in 0..parts {
        let param = b.u(pbits)?;
        let n = if p == 0 { per - order } else { per };
        if param == escape {
            let raw = b.u(5)?;
            for s in out[i..i + n].iter_mut() {
                *s = b.signed(raw)? as i32;
            }
        } else {
            for s in out[i..i + n].iter_mut() {
                let q = b.unary()?;
                let r = b.bits(param)? as u32;
                let u = (q.wrapping_shl(param)) | r;
                *s = ((u >> 1) as i32) ^ -((u & 1) as i32);
            }
        }
        i += n;
    }
    Ok(())
}

/// One subframe of `block` samples at `bps` bits into `out` (as i64 so a 33-bit side channel fits).
fn subframe(b: &mut Bits, bps: u32, block: usize, out: &mut [i64], tmp: &mut [i32]) -> R<()> {
    if b.u(1)? != 0 {
        return Err(E::Bad);
    }
    let kind = b.u(6)?;
    let mut wasted = 0;
    if b.u(1)? == 1 {
        wasted = b.unary()? + 1;
    }
    if wasted >= bps {
        return Err(E::Bad);
    }
    let bps = bps - wasted;
    let out = &mut out[..block];
    match kind {
        0 => {
            let v = b.signed(bps)?;
            out.iter_mut().for_each(|s| *s = v);
        },
        1 => {
            for s in out.iter_mut() {
                *s = b.signed(bps)?;
            }
        },
        8..=12 => {
            let order = (kind - 8) as usize;
            if order > block {
                return Err(E::Bad);
            }
            for s in out[..order].iter_mut() {
                *s = b.signed(bps)?;
            }
            residual(b, order, block, tmp)?;
            for i in order..block {
                let r = tmp[i] as i64;
                // wrapping: a damaged frame (its CRC-16 is checked after the subframes) can
                // carry any numbers, and must not trap
                let p = match order {
                    0 => 0,
                    1 => out[i - 1],
                    2 => out[i - 1].wrapping_mul(2).wrapping_sub(out[i - 2]),
                    3 => out[i - 1].wrapping_sub(out[i - 2]).wrapping_mul(3).wrapping_add(out[i - 3]),
                    _ => out[i - 1]
                        .wrapping_mul(4)
                        .wrapping_sub(out[i - 2].wrapping_mul(6))
                        .wrapping_add(out[i - 3].wrapping_mul(4))
                        .wrapping_sub(out[i - 4]),
                };
                out[i] = p.wrapping_add(r);
            }
        },
        32..=63 => {
            let order = (kind - 31) as usize;
            if order > block {
                return Err(E::Bad);
            }
            for s in out[..order].iter_mut() {
                *s = b.signed(bps)?;
            }
            let precision = b.u(4)? + 1;
            if precision == 16 {
                return Err(E::Bad); // 0b1111 is reserved
            }
            let shift = b.signed(5)?;
            if shift < 0 {
                return Err(E::Bad);
            }
            let mut coefs = [0i64; 32];
            for c in coefs[..order].iter_mut() {
                *c = b.signed(precision)?;
            }
            residual(b, order, block, tmp)?;
            let coefs = &coefs[..order];
            for i in order..block {
                let hist = &out[i - order..i];
                let mut sum: i64 = 0;
                for (c, h) in coefs.iter().zip(hist.iter().rev()) {
                    sum = sum.wrapping_add(c.wrapping_mul(*h));
                }
                out[i] = (sum >> shift).wrapping_add(tmp[i] as i64);
            }
        },
        _ => return Err(E::Bad),
    }
    if wasted > 0 {
        out.iter_mut().for_each(|s| *s <<= wasted);
    }
    Ok(())
}

/// The scratch a frame decode needs (kept across frames).
#[derive(Default)]
struct Work {
    sub: Vec<Vec<i64>>,
    tmp: Vec<i32>,
}

/// One frame at the start of `d`: (bytes used, block size, channels); the samples in `chans`.
fn frame(d: &[u8], info: &StreamInfo, w: &mut Work, chans: &mut Vec<Vec<i32>>) -> R<(usize, usize, usize)> {
    if d.len() < 2 {
        return Err(E::More);
    }
    if d[0] != 0xFF || d[1] & 0xFE != 0xF8 {
        return Err(E::Bad);
    }
    let mut b = Bits::new(d);
    b.pos = 16;
    let bs_code = b.u(4)?;
    let sr_code = b.u(4)?;
    let ch_code = b.u(4)?;
    let ss_code = b.u(3)?;
    if b.u(1)? != 0 {
        return Err(E::Bad);
    }
    // UTF-8-style frame / sample number
    let first = b.u(8)? as u8;
    let extra = match first.leading_ones() {
        0 => 0,
        n @ 2..=7 => n - 1,
        _ => return Err(E::Bad),
    };
    for _ in 0..extra {
        if b.u(8)? & 0xC0 != 0x80 {
            return Err(E::Bad);
        }
    }
    let block = match bs_code {
        1 => 192,
        2..=5 => 576 << (bs_code - 2),
        6 => b.u(8)? as usize + 1,
        7 => b.u(16)? as usize + 1,
        8..=15 => 256 << (bs_code - 8),
        _ => return Err(E::Bad),
    };
    match sr_code {
        12 => {
            b.u(8)?;
        },
        13 | 14 => {
            b.u(16)?;
        },
        15 => return Err(E::Bad),
        _ => {},
    }
    let hdr_len = b.byte_pos();
    let crc = b.u(8)? as u8;
    if crc8(&d[..hdr_len]) != crc {
        return Err(E::Bad);
    }
    let bps = match ss_code {
        0 => info.bps,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => return Err(E::Bad),
    };
    let nch = match ch_code {
        0..=7 => ch_code as usize + 1,
        8..=10 => 2,
        _ => return Err(E::Bad),
    };
    if !(4..=32).contains(&bps) {
        return Err(E::Bad);
    }
    while w.sub.len() < nch {
        w.sub.push(Vec::new());
    }
    if w.tmp.len() < block {
        w.tmp.resize(block, 0);
    }
    for c in 0..nch {
        if w.sub[c].len() < block {
            w.sub[c].resize(block, 0);
        }
        // the side channel carries one more bit
        let extra_bit = match (ch_code, c) {
            (8, 1) | (9, 0) | (10, 1) => 1,
            _ => 0,
        };
        subframe(&mut b, bps + extra_bit, block, &mut w.sub[c], &mut w.tmp)?;
    }
    b.align();
    let end = b.byte_pos();
    let want = b.u(16)? as u16;
    if crc16(&d[..end]) != want {
        return Err(E::Bad);
    }
    // stereo decorrelation, into the output channels
    while chans.len() < nch {
        chans.push(Vec::new());
    }
    for ch in chans.iter_mut().take(nch) {
        ch.clear();
        ch.resize(block, 0);
    }
    let (s0, s1) = if nch >= 2 {
        let (a, bb) = w.sub.split_at(1);
        (&a[0][..block], &bb[0][..block])
    } else {
        (&w.sub[0][..block], &w.sub[0][..block])
    };
    match ch_code {
        8 => {
            for i in 0..block {
                chans[0][i] = s0[i] as i32;
                chans[1][i] = (s0[i] - s1[i]) as i32;
            }
        },
        9 => {
            for i in 0..block {
                chans[0][i] = (s0[i] + s1[i]) as i32;
                chans[1][i] = s1[i] as i32;
            }
        },
        10 => {
            for i in 0..block {
                let mid = (s0[i] << 1) | (s1[i] & 1);
                let side = s1[i];
                chans[0][i] = ((mid + side) >> 1) as i32;
                chans[1][i] = ((mid - side) >> 1) as i32;
            }
        },
        _ => {
            for c in 0..nch {
                for (o, &v) in chans[c].iter_mut().zip(w.sub[c][..block].iter()) {
                    *o = v as i32;
                }
            }
        },
    }
    Ok((end + 2, block, nch))
}

/// How much of the file is read at a time (grows for a frame that does not fit).
const WINDOW: usize = 256 * 1024;

/// A FLAC file decoded frame by frame.
pub struct Reader<S: Source> {
    src: S,
    pub info: StreamInfo,
    /// Seek points: (sample, byte offset from the first frame).
    seek: Vec<(u64, u64)>,
    /// File offset of the first frame.
    audio: u64,
    size: u64,
    buf: Vec<u8>,
    /// File offset of `buf[0]`.
    buf_at: u64,
    /// Read position in `buf`.
    pos: usize,
    win: usize,
    work: Work,
    /// The last frame's samples, per channel, at `info.bps` bits.
    pub chans: Vec<Vec<i32>>,
    /// Its length and channel count.
    pub block: usize,
    pub nch: usize,
    /// Samples (per channel) decoded before the last frame.
    pub sample: u64,
    /// After [`Reader::seek`]: samples of the next frame that lie before the target.
    pub skip: u64,
    /// Damaged frames skipped so far.
    pub bad: u32,
    failed: bool,
}

impl<S: Source> Reader<S> {
    /// Read the metadata; None when it is not FLAC (or STREAMINFO is unreadable).
    pub fn open(mut src: S) -> Option<Self> {
        let size = src.size();
        // ID3v2 tags in front
        let mut off = 0u64;
        loop {
            let mut h = [0u8; 10];
            if off + 10 > size || !src.read_at(off, &mut h) || &h[..3] != b"ID3" || h[6..10].iter().any(|&b| b & 0x80 != 0) {
                break;
            }
            let n = ((h[6] as u64) << 21) | ((h[7] as u64) << 14) | ((h[8] as u64) << 7) | h[9] as u64;
            off += 10 + n + if h[5] & 0x10 != 0 { 10 } else { 0 };
        }
        let mut m = [0u8; 4];
        if off + 4 > size || !src.read_at(off, &mut m) || &m != b"fLaC" {
            return None;
        }
        off += 4;
        let mut info: Option<StreamInfo> = None;
        let mut seek = Vec::new();
        loop {
            let mut h = [0u8; 4];
            if off + 4 > size || !src.read_at(off, &mut h) {
                return None;
            }
            let last = h[0] & 0x80 != 0;
            let kind = h[0] & 0x7F;
            let len = ((h[1] as u64) << 16) | ((h[2] as u64) << 8) | h[3] as u64;
            let body = off + 4;
            if body + len > size {
                return None;
            }
            if kind == 0 && len >= 34 {
                let mut s = [0u8; 34];
                if !src.read_at(body, &mut s) {
                    return None;
                }
                let mut b = Bits::new(&s);
                let mut rd = |n| b.bits(n).ok();
                let min_block = rd(16)? as u32;
                let max_block = rd(16)? as u32;
                rd(24)?;
                let max_frame = rd(24)? as u32;
                let rate = rd(20)? as u32;
                let channels = rd(3)? as u32 + 1;
                let bps = rd(5)? as u32 + 1;
                let total = rd(36)?;
                info = Some(StreamInfo { min_block, max_block, max_frame, rate, channels, bps, total });
            } else if kind == 3 && len <= 18 * 65536 {
                let mut t = vec![0u8; len as usize];
                if src.read_at(body, &mut t) {
                    for p in t.chunks_exact(18) {
                        let smp = u64::from_be_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]]);
                        let at = u64::from_be_bytes([p[8], p[9], p[10], p[11], p[12], p[13], p[14], p[15]]);
                        if smp != u64::MAX {
                            seek.push((smp, at));
                        }
                    }
                }
            }
            off = body + len;
            if last {
                break;
            }
        }
        let info = info?;
        if info.rate == 0 || !(4..=32).contains(&info.bps) {
            return None;
        }
        let win = (info.max_frame as usize * 2 + 64).max(WINDOW);
        Some(Reader {
            src,
            info,
            seek,
            audio: off,
            size,
            buf: Vec::new(),
            buf_at: off,
            pos: 0,
            win,
            work: Work::default(),
            chans: Vec::new(),
            block: 0,
            nch: 0,
            sample: 0,
            skip: 0,
            bad: 0,
            failed: false,
        })
    }

    fn file_pos(&self) -> u64 {
        self.buf_at + self.pos as u64
    }

    /// Make sure `buf[pos..]` holds `self.win` bytes (or the rest of the file).
    fn fill(&mut self) -> bool {
        let have = self.buf.len() - self.pos;
        let at = self.file_pos();
        let left = self.size.saturating_sub(at);
        let want = (self.win as u64).min(left) as usize;
        if have >= want {
            return true;
        }
        self.buf.drain(..self.pos);
        self.buf_at = at;
        self.pos = 0;
        let old = self.buf.len();
        if self.buf.capacity() < want && self.buf.try_reserve_exact(want - old).is_err() {
            return false;
        }
        self.buf.resize(want, 0);
        if !self.src.read_at(at + old as u64, &mut self.buf[old..]) {
            self.buf.truncate(old);
            return false;
        }
        true
    }

    /// Decode the next frame into `chans` / `block` / `nch`; false at the end of the stream.
    pub fn next_frame(&mut self) -> bool {
        if self.failed {
            return false;
        }
        self.sample += self.block as u64;
        self.block = 0;
        loop {
            if !self.fill() {
                self.failed = true;
                return false;
            }
            let rest = &self.buf[self.pos..];
            if rest.len() < 2 {
                return false;
            }
            match frame(rest, &self.info, &mut self.work, &mut self.chans) {
                Ok((used, block, nch)) => {
                    self.pos += used;
                    self.block = block;
                    self.nch = nch;
                    return true;
                },
                Err(E::More) if self.file_pos() + (rest.len() as u64) < self.size && self.win < 64 << 20 => {
                    // a frame bigger than the window: read more at once
                    self.win *= 2;
                },
                Err(_) => {
                    // damaged (or junk / an ID3v1 tag at the end): find the next frame sync
                    if rest[0] == 0xFF && rest[1] & 0xFE == 0xF8 {
                        self.bad += 1;
                    }
                    match rest[1..].windows(2).position(|w| w[0] == 0xFF && w[1] & 0xFE == 0xF8) {
                        Some(p) => self.pos += 1 + p,
                        None => {
                            // keep the last byte: it may start a sync split across the window
                            self.pos += rest.len() - 1;
                            if self.file_pos() + 1 >= self.size {
                                return false;
                            }
                        },
                    }
                },
            }
        }
    }

    /// Go to sample `target` (per channel): the next `next_frame` returns the frame holding
    /// it, and `skip` says how many of its samples lie before it. Uses the SEEKTABLE when there
    /// is one, else decodes forward from the start.
    pub fn seek(&mut self, target: u64) -> bool {
        let (smp, at) = self.seek.iter().filter(|p| p.0 <= target).max_by_key(|p| p.0).copied().unwrap_or((0, 0));
        self.buf.clear();
        self.pos = 0;
        self.buf_at = self.audio + at;
        self.sample = smp;
        self.block = 0;
        self.skip = 0;
        self.failed = false;
        loop {
            // where the coming frame starts, and its first sample
            let (frame_at, frame_sample) = (self.file_pos(), self.sample + self.block as u64);
            if !self.next_frame() {
                return false;
            }
            if self.sample + self.block as u64 > target {
                // step back onto it
                self.buf.clear();
                self.pos = 0;
                self.buf_at = frame_at;
                self.sample = frame_sample;
                self.block = 0;
                self.skip = target - frame_sample;
                return true;
            }
        }
    }
}

/// FLAC frames one packet at a time: a FLAC track in MKV / MP4 (the stream header from the
/// codec private data, then one or more frames per packet).
pub struct Packets {
    pub info: StreamInfo,
    work: Work,
    chans: Vec<Vec<i32>>,
}

impl Packets {
    /// `header`: "fLaC" + metadata blocks (STREAMINFO first).
    pub fn new(header: &[u8]) -> Option<Self> {
        let r = Reader::open(SliceSource(header))?;
        Some(Packets { info: r.info, work: Work::default(), chans: Vec::new() })
    }

    /// The frames in `pkt` appended to `out` as interleaved -1..1 (every channel of the stream);
    /// the channel count, None when no frame in it decoded.
    pub fn decode_f32(&mut self, pkt: &[u8], out: &mut Vec<f32>) -> Option<usize> {
        let mut at = 0;
        let mut got = None;
        while at + 2 <= pkt.len() {
            match frame(&pkt[at..], &self.info, &mut self.work, &mut self.chans) {
                Ok((used, block, nch)) => {
                    let scale = 1.0 / (1u64 << (self.info.bps.clamp(4, 32) - 1)) as f32;
                    for i in 0..block {
                        for c in 0..nch {
                            out.push(self.chans[c][i] as f32 * scale);
                        }
                    }
                    got = Some(nch);
                    at += used;
                },
                Err(_) => match pkt[at + 1..].windows(2).position(|w| w[0] == 0xFF && w[1] & 0xFE == 0xF8) {
                    Some(p) => at += 1 + p,
                    None => break,
                },
            }
        }
        got
    }
}

/// Bare frames without a file header (CHD disc images): `samples` 16-bit stereo samples from the start of `d`, interleaved.
pub fn raw_frames(d: &[u8], info: &StreamInfo, samples: usize) -> Option<Vec<i16>> {
    let (mut w, mut chans, mut at) = (Work::default(), Vec::new(), 0);
    let mut out = Vec::with_capacity(samples * 2);
    while out.len() < samples * 2 {
        let (used, block, nch) = frame(d.get(at..)?, info, &mut w, &mut chans).ok()?;
        if nch != 2 || used == 0 {
            return None;
        }
        out.extend((0..block).flat_map(|i| [chans[0][i] as i16, chans[1][i] as i16]));
        at += used;
    }
    out.truncate(samples * 2);
    Some(out)
}

/// A whole FLAC file (in memory) to interleaved 16-bit PCM: (rate, channels 1-2, samples).
/// More than two channels keep the first two. None when the file is not FLAC, nothing decodes,
/// or the PCM would not fit one allocation (the sound store streams long files instead).
pub fn decode(d: &[u8]) -> Option<(u32, u8, Vec<i16>)> {
    let mut r = Reader::open(SliceSource(d))?;
    let out_ch = r.info.channels.min(2) as usize;
    let mut out: Vec<i16> = Vec::new();
    // room for the stream's length -- but no more than the bytes at hand can hold (a FLAC
    // packet from a container carries the whole stream's STREAMINFO)
    let cap = (r.info.total as usize).min(d.len().saturating_mul(8)).saturating_mul(out_ch);
    out.try_reserve_exact(cap).ok()?;
    while r.next_frame() {
        let bps = r.info.bps;
        let n = r.block;
        if out.try_reserve(n * out_ch).is_err() {
            return None;
        }
        for i in 0..n {
            out.push(to_i16(r.chans[0][i], bps));
            if out_ch == 2 {
                out.push(to_i16(if r.nch > 1 { r.chans[1][i] } else { r.chans[0][i] }, bps));
            }
        }
    }
    if out.is_empty() {
        return None;
    }
    Some((r.info.rate, out_ch as u8, out))
}

/// A `bps`-bit sample as 16-bit (rounded, clamped).
#[inline(always)]
pub fn to_i16(v: i32, bps: u32) -> i16 {
    if bps > 16 {
        let sh = bps - 16;
        (((v as i64) + (1i64 << (sh - 1))) >> sh).clamp(i16::MIN as i64, i16::MAX as i64) as i16
    } else {
        (v << (16 - bps)) as i16
    }
}

/// A `bps`-bit sample as -1..1.
#[inline(always)]
pub fn to_f32(v: i32, bps: u32) -> f32 {
    v as f32 / (1u64 << (bps - 1)) as f32
}
