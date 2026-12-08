//! MAME CHD v5 disc images (the `chd` crate needs std): same calls as that crate where `dc/disc.rs` uses it.
//! Codecs cdlz, cdzl, cdfl and uncompressed hunks, no parent files. Only the 2352 sector bytes are restored: subcode,
//! sync and error-correction bytes stay zero (the Dreamcast core reads none of them).

use crate::flac;
use crate::os::fs::File;
use crate::os::io::BufReader;
use crate::os::prelude::*;
use alloc::collections::BTreeSet;
use lzma_rust2::{Action, LzmaStream};

pub type Error = String;
type Res<T> = Result<T, Error>;

const FRAME: usize = 2448;
const SECTOR: usize = 2352;

#[derive(Clone, Copy)]
struct Entry {
    kind: u8,
    len: u32,
    off: u64,
}

pub struct Chd<R> {
    r: R,
    codecs: [[u8; 4]; 4],
    hunk: usize,
    meta: u64,
    map: Vec<Entry>,
}

pub struct Header(u32);
impl Header {
    pub fn hunk_size(&self) -> u32 {
        self.0
    }
}

pub struct Metadata {
    pub metatag: u32,
    pub value: Vec<u8>,
}
pub struct MetaRef(u64);

struct Bits<'a> {
    d: &'a [u8],
    at: usize,
}
impl Bits<'_> {
    /// Up to 32 bits, zeroes past the end (as MAME reads them).
    fn peek(&self, n: u32) -> u32 {
        let v = (0..8).fold(0u64, |v, i| v << 8 | *self.d.get(self.at / 8 + i).unwrap_or(&0) as u64);
        if n == 0 {
            0
        } else {
            (v << (self.at % 8) >> (64 - n)) as u32
        }
    }
    fn get(&mut self, n: u32) -> Res<u32> {
        let v = self.peek(n);
        self.at += n as usize;
        if self.at > self.d.len() * 8 + 64 {
            Err("damaged .chd map".into())
        } else {
            Ok(v)
        }
    }
}

fn be(b: &[u8]) -> u64 {
    b.iter().fold(0, |v, &x| v << 8 | x as u64)
}

/// The map's 16-symbol Huffman table: 8 bits -> (symbol, length).
fn tree(b: &mut Bits) -> Res<[(u8, u8); 256]> {
    let (mut len, mut i) = ([0u8; 16], 0);
    while i < 16 {
        let n = b.get(4)? as u8;
        let (n, rep) = if n != 1 {
            (n, 1)
        } else {
            match b.get(4)? as u8 {
                1 => (1, 1),
                n => (n, b.get(4)? as usize + 3),
            }
        };
        if n > 8 || i + rep > 16 {
            return Err("damaged .chd map".into());
        }
        len[i..i + rep].fill(n);
        i += rep;
    }
    // canonical codes, longest first
    let (mut t, mut code) = ([(0, 0); 256], 0usize);
    for l in (1..=8u8).rev() {
        for s in (0..16).filter(|&s| len[s] == l) {
            let w = 1 << (8 - l);
            t.get_mut(code * w..(code + 1) * w).ok_or("damaged .chd map")?.fill((s as u8, l));
            code += 1;
        }
        code >>= 1;
    }
    Ok(t)
}

impl Chd<BufReader<File>> {
    pub fn open(r: BufReader<File>, _parent: Option<()>) -> Res<Self> {
        let mut h = [0u8; 124];
        let mut c = Chd { r, codecs: [[0; 4]; 4], hunk: 0, meta: 0, map: Vec::new() };
        c.at(0, &mut h)?;
        if &h[..8] != b"MComprHD" || be(&h[12..16]) != 5 {
            return Err("not a version 5 .chd".into());
        }
        if h[104..124].iter().any(|&b| b != 0) {
            return Err("this .chd needs its parent file".into());
        }
        for i in 0..4 {
            c.codecs[i].copy_from_slice(&h[16 + i * 4..20 + i * 4]);
        }
        let (bytes, map) = (be(&h[32..40]), be(&h[40..48]));
        c.meta = be(&h[48..56]);
        c.hunk = be(&h[56..60]) as usize;
        if c.hunk == 0 || c.hunk % FRAME != 0 || c.hunk > 1 << 20 {
            return Err("not a CD .chd".into());
        }
        let n = bytes.div_ceil(c.hunk as u64) as usize;
        if n > 4 << 20 {
            return Err("damaged .chd header".into());
        }
        c.map = if c.codecs[0] == [0; 4] { c.plain_map(map, n)? } else { c.packed_map(map, n)? };
        Ok(c)
    }

    fn at(&self, pos: u64, buf: &mut [u8]) -> Res<()> {
        let f = &self.r.0.raw;
        let inside = pos.checked_add(buf.len() as u64).is_some_and(|e| e <= f.size());
        if inside && f.read_at(pos, buf) {
            Ok(())
        } else {
            Err("read error in the .chd".into())
        }
    }

    fn plain_map(&self, at: u64, n: usize) -> Res<Vec<Entry>> {
        let mut b = vec![0; n * 4];
        self.at(at, &mut b)?;
        Ok(b.chunks(4).map(|e| Entry { kind: 4, len: self.hunk as u32, off: be(e) * self.hunk as u64 }).collect())
    }

    fn packed_map(&self, at: u64, n: usize) -> Res<Vec<Entry>> {
        let mut h = [0u8; 16];
        self.at(at, &mut h)?;
        let (size, mut next) = (be(&h[..4]) as usize, be(&h[4..10]));
        let (lbits, sbits) = (h[12] as u32, h[13] as u32);
        if size > 32 << 20 || lbits > 32 || sbits > 32 {
            return Err("damaged .chd map".into());
        }
        let mut d = vec![0; size];
        self.at(at + 16, &mut d)?;
        let mut b = Bits { d: &d, at: 0 };
        let t = tree(&mut b)?;
        let one = |b: &mut Bits| -> Res<u32> {
            let (s, l) = t[b.peek(8) as usize];
            b.get(l as u32)?;
            Ok(s as u32)
        };
        let (mut kinds, mut last) = (Vec::with_capacity(n), 0u8);
        while kinds.len() < n {
            let rep = match one(&mut b)? {
                7 => 3 + one(&mut b)?,
                8 => 19 + (one(&mut b)? << 4) + one(&mut b)?,
                k => {
                    last = k as u8;
                    1
                },
            };
            for _ in 0..rep.min((n - kinds.len()) as u32) {
                kinds.push(last);
            }
        }
        let (mut own, mut out) = (0u64, Vec::with_capacity(n));
        for k in kinds {
            out.push(match k {
                0..=4 => {
                    let len = if k == 4 { self.hunk as u32 } else { b.get(lbits)? };
                    b.get(16)?; // checksum
                    next += len as u64;
                    Entry { kind: k, len, off: next - len as u64 }
                },
                5 | 9 | 10 => {
                    own = match k {
                        5 => b.get(sbits)? as u64,
                        9 => own,
                        _ => own + 1,
                    };
                    Entry { kind: 5, len: 0, off: own }
                },
                _ => return Err("this .chd needs its parent file".into()),
            });
        }
        Ok(out)
    }

    pub fn header(&self) -> Header {
        Header(self.hunk as u32)
    }

    pub fn inner(&mut self) -> &mut BufReader<File> {
        &mut self.r
    }

    pub fn metadata_refs(&mut self) -> alloc::vec::IntoIter<Res<MetaRef>> {
        let (mut v, mut p, mut seen) = (Vec::new(), self.meta, BTreeSet::new());
        while p != 0 && seen.len() < 1000 && seen.insert(p) {
            let mut h = [0u8; 16];
            if let Err(e) = self.at(p, &mut h) {
                v.push(Err(e));
                break;
            }
            v.push(Ok(MetaRef(p)));
            p = be(&h[8..]);
        }
        v.into_iter()
    }

    pub fn hunk(&mut self, n: u32) -> Res<Hunk<'_>> {
        if (n as usize) < self.map.len() {
            Ok(Hunk { c: self, n: n as usize })
        } else {
            Err("past the end".into())
        }
    }
}

impl MetaRef {
    pub fn read(&self, r: &mut BufReader<File>) -> Res<Metadata> {
        let (f, bad) = (&r.0.raw, "read error in the .chd");
        let mut h = [0u8; 16];
        if !f.read_at(self.0, &mut h) {
            return Err(bad.into());
        }
        let n = be(&h[5..8]);
        if self.0 + 16 + n > f.size() {
            return Err(bad.into());
        }
        let mut value = vec![0; n as usize];
        if !f.read_at(self.0 + 16, &mut value) {
            return Err(bad.into());
        }
        Ok(Metadata { metatag: be(&h[..4]) as u32, value })
    }
}

pub struct Hunk<'a> {
    c: &'a Chd<BufReader<File>>,
    n: usize,
}

impl Hunk<'_> {
    pub fn read_hunk_in(&mut self, packed: &mut Vec<u8>, out: &mut [u8]) -> Res<usize> {
        let c = self.c;
        let mut e = c.map[self.n];
        for _ in 0..8 {
            if e.kind == 5 {
                e = *c.map.get(e.off as usize).ok_or("damaged .chd map")?;
            }
        }
        match e.kind {
            4 => c.at(e.off, out)?,
            0..=3 => {
                if e.len as usize > 2 * c.hunk {
                    return Err("damaged .chd map".into());
                }
                packed.clear();
                packed.resize(e.len as usize, 0);
                c.at(e.off, packed)?;
                unpack(&c.codecs[e.kind as usize], packed, out)?;
            },
            _ => return Err("damaged .chd map".into()),
        }
        Ok(out.len())
    }
}

fn unpack(codec: &[u8; 4], d: &[u8], out: &mut [u8]) -> Res<()> {
    let bad = "damaged .chd hunk";
    let frames = out.len() / FRAME;
    let mut raw = vec![0u8; frames * SECTOR];
    if codec == b"cdfl" {
        let info = flac::StreamInfo { rate: 44100, channels: 2, bps: 16, ..Default::default() };
        let pcm = flac::raw_frames(d, &info, raw.len() / 4).ok_or(bad)?;
        for (o, s) in raw.chunks_mut(2).zip(pcm) {
            o.copy_from_slice(&s.to_be_bytes());
        }
    } else {
        // error-correction flags, then the packed length
        let flags = frames.div_ceil(8);
        let head = flags + if out.len() < 65536 { 2 } else { 3 };
        let n = be(d.get(flags..head).ok_or(bad)?) as usize;
        let d = d.get(head..head + n).ok_or(bad)?;
        match codec {
            b"cdzl" => {
                use miniz_oxide::inflate::core::{decompress, inflate_flags, DecompressorOxide};
                let mut z = Box::<DecompressorOxide>::default();
                let r = decompress(&mut z, d, &mut raw, 0, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF);
                if r.2 != raw.len() {
                    return Err(bad.into());
                }
            },
            b"cdlz" => {
                // the dictionary only has to cover the hunk
                let dict = (raw.len() as u32).next_power_of_two().max(4096);
                let mut z = LzmaStream::new(raw.len() as u64, 3, 0, 2, dict, None).map_err(|_| bad)?;
                let (mut i, mut o) = (0, 0);
                while o < raw.len() {
                    let r = z.process(&d[i..], &mut raw[o..], Action::Finish).map_err(|_| bad)?;
                    if r.bytes_consumed + r.bytes_produced == 0 {
                        return Err(bad.into());
                    }
                    i += r.bytes_consumed;
                    o += r.bytes_produced;
                }
            },
            _ => return Err(format!("unsupported .chd codec {}", String::from_utf8_lossy(codec))),
        }
    }
    for (o, s) in out.chunks_mut(FRAME).zip(raw.chunks(SECTOR)) {
        o[..SECTOR].copy_from_slice(s);
        o[SECTOR..].fill(0);
    }
    Ok(())
}
