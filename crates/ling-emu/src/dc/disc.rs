//! Disc images (.gdi, .cue/.bin, .cdi, .chd), ISO 9660 boot-file lookup and the
//! GD-ROM system calls. Sectors are streamed from disk, never loaded whole.

use super::mem::Bus;
use super::sh4::Mem;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub struct Track {
    pub fad: u32,
    pub sectors: u32,
    pub data: bool,
    sector: u32,
    /// Offset of the 2048 user bytes inside a stored sector.
    user: u32,
    src: Src,
    offset: u64,
    session: u32,
}

enum Src {
    File(File),
    /// Offsets are then logical positions in the disc's shared [`ChdFile`].
    Chd,
}

/// Compressed disc image: 2448-byte frames packed into compressed hunks.
struct ChdFile {
    chd: chd::Chd<BufReader<File>>,
    hunk: Vec<u8>,
    packed: Vec<u8>,
    /// Number of the hunk currently decompressed in `hunk`.
    at: Option<u32>,
}

impl ChdFile {
    fn read(&mut self, pos: u64, out: &mut [u8]) -> Res<()> {
        let size = self.hunk.len() as u64;
        let (mut pos, mut done) = (pos, 0);
        while done < out.len() {
            let (n, off) = ((pos / size) as u32, (pos % size) as usize);
            if self.at != Some(n) {
                self.at = None;
                let e = |e| format!("chd hunk {n}: {e}");
                self.chd.hunk(n).map_err(e)?.read_hunk_in(&mut self.packed, &mut self.hunk).map_err(e)?;
                self.at = Some(n);
            }
            let k = (out.len() - done).min(self.hunk.len() - off);
            out[done..done + k].copy_from_slice(&self.hunk[off..off + k]);
            (pos, done) = (pos + k as u64, done + k);
        }
        Ok(())
    }
}

pub struct Disc {
    chd: Option<ChdFile>,
    pub tracks: Vec<Track>,
    /// A real GD-ROM layout (high-density area at FAD 45150).
    pub gd: bool,
    /// What the drive claims to hold: games built with Sega's SDK refuse
    /// anything but a GD-ROM, even when ripped to a CD image.
    as_gd: bool,
}

type Res<T> = Result<T, String>;

fn open(p: &Path) -> Res<(File, u64)> {
    let f = File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let n = f.metadata().map_err(|e| e.to_string())?.len();
    Ok((f, n))
}

impl Disc {
    pub fn open(path: &str) -> Res<Disc> {
        let p = Path::new(path);
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let d = match ext.as_str() {
            "gdi" => Self::gdi(p)?,
            "cue" => Self::cue(p)?,
            "cdi" => Self::cdi(p)?,
            "chd" => Self::chd(p)?,
            _ => return Err(format!("unsupported Dreamcast image .{ext}")),
        };
        if d.tracks.iter().any(|t| t.data) {
            Ok(d)
        } else {
            Err("disc image has no data track".into())
        }
    }

    fn gdi(p: &Path) -> Res<Disc> {
        let text = std::fs::read_to_string(p).map_err(|e| e.to_string())?;
        let mut tracks = Vec::new();
        for line in text.lines().skip(1) {
            // n lba type sector-size "file name" offset
            let (head, name, tail) = match line.split_once('"') {
                Some((h, r)) => {
                    let (n, t) = r.split_once('"').ok_or("bad .gdi quoting")?;
                    (h.to_string(), n.to_string(), t.to_string())
                },
                None => {
                    let f: Vec<&str> = line.split_whitespace().collect();
                    if f.len() < 6 {
                        continue;
                    }
                    (f[..4].join(" "), f[4].to_string(), f[5].to_string())
                },
            };
            let f: Vec<u32> = head.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            let [_, lba, kind, size] = f[..] else { return Err(format!("bad .gdi line: {line}")) };
            let offset: u64 = tail.trim().parse().unwrap_or(0);
            let (file, len) = open(&p.with_file_name(name))?;
            tracks.push(Track {
                fad: lba + 150,
                sectors: (len.saturating_sub(offset) / size.max(1) as u64) as u32,
                data: kind == 4,
                sector: size,
                user: if size == 2352 { 16 } else { 0 },
                src: Src::File(file),
                offset,
                session: (lba >= 45000) as u32,
            });
        }
        Ok(Disc { chd: None, as_gd: false, gd: tracks.iter().any(|t| t.fad >= 45150), tracks })
    }

    fn cue(p: &Path) -> Res<Disc> {
        let text = std::fs::read_to_string(p).map_err(|e| e.to_string())?;
        let (mut tracks, mut name): (Vec<Track>, String) = (Vec::new(), String::new());
        let (mut fad, mut high, mut mode) = (150, 0, (0, 0, false));
        for line in text.lines().map(str::trim) {
            if line.contains("HIGH-DENSITY AREA") {
                // redump GD-ROM cue sheets restart at the high-density area
                fad = 45150;
                high = 1;
            } else if let Some(r) = line.strip_prefix("FILE ") {
                name = r.split('"').nth(1).unwrap_or(r.split(' ').next().unwrap_or("")).to_string();
            } else if line.starts_with("TRACK ") {
                mode = match line.split_whitespace().nth(2).unwrap_or("") {
                    "MODE1/2048" => (2048, 0, true),
                    "MODE2/2336" => (2336, 8, true),
                    "MODE2/2352" => (2352, 24, true),
                    "MODE1/2352" => (2352, 16, true),
                    _ => (2352, 0, false),
                };
            } else if let Some(t) = line.strip_prefix("INDEX 01 ") {
                let v: Vec<u32> = t.split(':').filter_map(|x| x.parse().ok()).collect();
                let [m, s, f] = v[..] else { return Err("bad INDEX in .cue".into()) };
                let pre = (m * 60 + s) * 75 + f;
                let (file, len) = open(&p.with_file_name(&name))?;
                let total = (len / mode.0 as u64) as u32;
                tracks.push(Track {
                    fad: fad + pre,
                    sectors: total.saturating_sub(pre),
                    data: mode.2,
                    sector: mode.0,
                    user: mode.1,
                    src: Src::File(file),
                    offset: pre as u64 * mode.0 as u64,
                    session: high,
                });
                fad += total;
            }
        }
        Ok(Disc { chd: None, as_gd: false, gd: high == 1, tracks })
    }

    /// DiscJuggler: track descriptors sit at the end of the file.
    fn cdi(p: &Path) -> Res<Disc> {
        let (mut f, len) = open(p)?;
        let mut tail = [0u8; 8];
        f.seek(SeekFrom::End(-8)).and_then(|_| f.read_exact(&mut tail)).map_err(|e| e.to_string())?;
        let ver = u32::from_le_bytes(tail[..4].try_into().unwrap());
        let off = u32::from_le_bytes(tail[4..].try_into().unwrap()) as u64;
        if !(0x8000_0004..=0x8000_0006).contains(&ver) {
            return Err("not a DiscJuggler image".into());
        }
        let at = if ver == 0x8000_0006 { len.saturating_sub(off) } else { off };
        let mut h = Vec::new();
        f.seek(SeekFrom::Start(at)).and_then(|_| f.read_to_end(&mut h)).map_err(|e| e.to_string())?;
        let mut c = Cur { h: &h, p: 0 };
        let (mut tracks, mut pos) = (Vec::new(), 0u64);
        for session in 0..c.u16()? {
            for _ in 0..c.u16()? {
                if c.u32()? != 0 {
                    c.p += 8;
                }
                const MARK: [u8; 10] = [0, 0, 1, 0, 0, 0, 255, 255, 255, 255];
                for _ in 0..2 {
                    if c.take(10)? != MARK {
                        return Err("unexpected .cdi track header".into());
                    }
                }
                c.p += 4;
                let n = c.take(1)?[0] as usize;
                c.p += n + 19;
                if c.u32()? == 0x8000_0000 {
                    c.p += 8;
                }
                c.p += 2;
                let (pregap, length) = (c.u32()?, c.u32()?);
                c.p += 6;
                let mode = c.u32()?;
                c.p += 12;
                let (lba, total) = (c.u32()?, c.u32()?);
                c.p += 16;
                let size = match c.u32()? {
                    0 => 2048,
                    1 => 2336,
                    2 => 2352,
                    _ => 2448,
                };
                c.p += 29;
                if ver != 0x8000_0004 {
                    c.p += 5;
                    if c.u32()? == !0 {
                        c.p += 78;
                    }
                }
                tracks.push(Track {
                    fad: lba + pregap,
                    sectors: length,
                    data: mode != 0,
                    sector: size,
                    user: match (size, mode) {
                        (2048, _) => 0,
                        (2336, _) => 8,
                        (_, 1) => 16,
                        _ => 24,
                    },
                    src: Src::File(open(p)?.0),
                    offset: pos + pregap as u64 * size as u64,
                    session: session as u32,
                });
                pos += total as u64 * size as u64;
            }
            c.p += if ver == 0x8000_0004 { 12 } else { 13 };
        }
        Ok(Disc { chd: None, as_gd: false, gd: false, tracks })
    }

    /// MAME compressed GD-ROM image.
    fn chd(p: &Path) -> Res<Disc> {
        let bad = |e: chd::Error| format!("{}: {e}", p.display());
        let mut c = chd::Chd::open(BufReader::new(open(p)?.0), None).map_err(bad)?;
        let refs: Vec<_> = c.metadata_refs().collect();
        let mut tracks = Vec::new();
        let (mut lba, mut pos) = (0u32, 0u64);
        for m in refs {
            let m = m.map_err(bad)?.read(c.inner()).map_err(bad)?;
            if &m.metatag.to_be_bytes() != b"CHGD" {
                continue;
            }
            let text = String::from_utf8_lossy(&m.value).to_string();
            let text = text.trim_end_matches(' ');
            let get = |k: &str| text.split_whitespace().find_map(|f| f.split_once(':').filter(|f| f.0 == k).map(|f| f.1));
            let num = |k: &str| get(k).and_then(|v| v.parse::<u32>().ok());
            let frames = num("FRAMES").ok_or("bad .chd track metadata")?;
            let (data, user) = match get("TYPE").unwrap_or("") {
                "AUDIO" => (false, 0),
                "MODE1" | "MODE2_FORM1" => (true, 0),
                "MODE1_RAW" => (true, 16),
                "MODE2_RAW" => (true, 24),
                t => return Err(format!("unsupported .chd track type {t}")),
            };
            tracks.push(Track {
                fad: lba + 150,
                // the gap up to the next track is counted in FRAMES
                sectors: frames.saturating_sub(num("PAD").unwrap_or(0)),
                data,
                sector: 2448,
                user,
                src: Src::Chd,
                offset: pos,
                session: (lba >= 45000) as u32,
            });
            lba += frames;
            pos += frames.next_multiple_of(4) as u64 * 2448;
        }
        if tracks.is_empty() {
            return Err("not a Dreamcast GD-ROM .chd".into());
        }
        let hunk = vec![0; c.header().hunk_size() as usize];
        let gd = tracks.iter().any(|t| t.fad >= 45150);
        Ok(Disc { chd: Some(ChdFile { chd: c, hunk, packed: Vec::new(), at: None }), as_gd: false, tracks, gd })
    }

    pub fn read(&mut self, fad: u32, out: &mut [u8; 2048]) -> bool {
        out.fill(0);
        let Some(t) = self.tracks.iter_mut().rev().find(|t| fad >= t.fad) else { return false };
        if fad - t.fad >= t.sectors {
            return false;
        }
        let at = t.offset + (fad - t.fad) as u64 * t.sector as u64 + t.user as u64;
        match (&mut t.src, &mut self.chd) {
            (Src::File(f), _) => f.seek(SeekFrom::Start(at)).and_then(|_| f.read_exact(out)).is_ok(),
            (Src::Chd, Some(c)) => c.read(at, out).is_ok(),
            _ => false,
        }
    }

    fn read_n(&mut self, fad: u32, bytes: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(bytes + 2048);
        let mut s = [0; 2048];
        for i in 0..bytes.div_ceil(2048) as u32 {
            self.read(fad + i, &mut s);
            v.extend(s);
        }
        v.truncate(bytes);
        v
    }

    /// (IP.BIN, boot executable) from the bootable data track.
    pub fn boot(&mut self) -> Res<(Vec<u8>, Vec<u8>)> {
        let start = if self.gd {
            self.tracks.iter().find(|t| t.data && t.fad >= 45150)
        } else {
            self.tracks.iter().rev().find(|t| t.data)
        }
        .ok_or("no bootable data track")?
        .fad;
        let ip = self.read_n(start, 16 * 2048);
        if !ip.starts_with(b"SEGA SEGAKATANA") {
            return Err("no Dreamcast boot sector (IP.BIN) on the disc".into());
        }
        let name = String::from_utf8_lossy(&ip[0x60..0x70]).trim().to_uppercase();
        let pvd = self.read_n(start + 16, 2048);
        if &pvd[1..6] != b"CD001" {
            return Err("no ISO 9660 filesystem on the disc".into());
        }
        let le = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let dir = self.read_n(le(&pvd, 158) + 150, (le(&pvd, 166) as usize).min(1 << 20));
        let mut i = 0;
        while i + 33 < dir.len() {
            let n = dir[i] as usize;
            if n < 34 {
                i = (i / 2048 + 1) * 2048; // records never cross a sector
                continue;
            }
            let Some(rec) = dir.get(i..i + n) else { break };
            let id = rec.get(33..33 + rec[32] as usize).unwrap_or(&[]);
            let id = String::from_utf8_lossy(id).to_uppercase();
            if id.split(';').next() == Some(name.as_str()) {
                let (lba, len) = (le(rec, 2), le(rec, 10) as usize);
                if len > super::mem::RAM_SIZE - 0x10000 {
                    return Err("boot file too large".into());
                }
                let mut exe = self.read_n(lba + 150, len);
                if !self.gd {
                    // most CD-R images store it scrambled, some rips do not
                    let plain = descramble(&exe);
                    if code_score(&plain) >= code_score(&exe) {
                        exe = plain;
                    }
                }
                let sdk = b"Shinobi Library for Dreamcast";
                self.as_gd = self.gd || exe.windows(sdk.len()).any(|w| w == sdk);
                return Ok((ip, exe));
            }
            i += n;
        }
        Err(format!("boot file {name} not found on the disc"))
    }

    fn toc(&self, session: u32) -> [u32; 102] {
        let mut t = [!0u32; 102];
        let area: Vec<(usize, &Track)> =
            self.tracks.iter().enumerate().filter(|(_, t)| !self.gd || t.session == session).collect();
        let ctl = |t: &Track| if t.data { 0x4100_0000 } else { 0x0100_0000 };
        for (i, k) in area.iter().filter(|(i, _)| *i < 99) {
            t[*i] = ctl(k) | k.fad;
        }
        if let (Some(a), Some(z)) = (area.first(), area.last()) {
            t[99] = ctl(a.1) | (a.0 as u32 + 1) << 16;
            t[100] = ctl(z.1) | (z.0 as u32 + 1) << 16;
            t[101] = ctl(z.1) | (z.1.fad + z.1.sectors);
        }
        t
    }
}

struct Cur<'a> {
    h: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        let s = self.h.get(self.p..self.p + n).ok_or("truncated .cdi header")?;
        self.p += n;
        Ok(s)
    }
    fn u16(&mut self) -> Res<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Res<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
}

/// How much this looks like SH-4 code in the right order: PC-relative loads
/// (`mov.l @(disp,PC),Rn`) that land on a pointer into main RAM.
fn code_score(b: &[u8]) -> usize {
    let hit = |i: usize| {
        let at = (i & !3) + 4 + b[i] as usize * 4;
        b[i + 1] >> 4 == 0xD && b.get(at + 2..at + 4).is_some_and(|p| p[1] & 0xDF == 0x8C)
    };
    (0..b.len().saturating_sub(1)).step_by(2).filter(|&i| hit(i)).count()
}

/// CD-R boot files are stored with their 32-byte slices shuffled; the drive
/// order is a fixed pseudo-random permutation seeded by the file size.
fn descramble(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; src.len()];
    let mut seed = src.len() as u32 & 0xFFFF;
    let mut rand = || {
        seed = seed.wrapping_mul(2109).wrapping_add(9273) & 0x7FFF;
        (seed + 0xC000) & 0xFFFF
    };
    let (mut at, mut left, mut chunk) = (0, src.len(), 2048 * 1024);
    while chunk >= 32 {
        while left >= chunk {
            let n = chunk / 32;
            let mut idx: Vec<usize> = (0..n).collect();
            let base = out.len() - left;
            for i in (0..n).rev() {
                let x = (rand() as usize * i) >> 16;
                idx.swap(i, x);
                out[base + idx[i] * 32..][..32].copy_from_slice(&src[at..at + 32]);
                at += 32;
            }
            left -= chunk;
        }
        chunk /= 2;
    }
    let n = out.len();
    out[n - left..].copy_from_slice(&src[at..]);
    out
}

// ---- GD-ROM system calls ------------------------------------------------------

#[derive(Default)]
pub struct Gdrom {
    pub disc: Option<Disc>,
    next: u32,
    /// Queued command: (handle, command, parameters).
    queue: Option<(u32, u32, [u32; 4])>,
    /// Last finished command: (handle, bytes transferred, ok).
    done: Option<(u32, u32, bool)>,
    mode: [u32; 4],
    pub unknown: Option<u32>,
}

impl Gdrom {
    pub fn new() -> Gdrom {
        Gdrom { next: 1, mode: [0, 0x2000, 0x400, 0x800], ..Default::default() }
    }

    pub fn alt_status(&self) -> u32 {
        0x50
    }
}

pub fn syscall(b: &mut Bus, r4: u32, r5: u32, func: u32) -> u32 {
    match func {
        0 => {
            let p = if r5 == 0 { [0; 4] } else { std::array::from_fn(|i| b.r32(r5 + i as u32 * 4)) };
            let h = b.gd.next;
            b.gd.next = (h + 1) & 0x7FFF_FFFF;
            b.gd.queue = Some((h, r4, p));
            h
        },
        1 => {
            if b.gd.queue.is_some_and(|q| q.0 == r4) {
                return 1;
            }
            let Some((h, n, ok)) = b.gd.done else { return 0 };
            if h != r4 {
                return 0;
            }
            b.gd.done = None;
            if r5 != 0 {
                // error code 2 = no disc
                for (i, v) in [if ok { 0 } else { 2 }, 0, n, 0].into_iter().enumerate() {
                    b.w32(r5 + i as u32 * 4, v);
                }
            }
            if ok { 2 } else { !0 }
        },
        2 => {
            if let Some((h, cmd, p)) = b.gd.queue.take() {
                let r = command(b, cmd, p);
                b.gd.done = Some((h, r.unwrap_or(0), r.is_some()));
            }
            0
        },
        4 => {
            let (st, kind) = match &b.gd.disc {
                Some(d) => (1, if d.as_gd { 0x80 } else { 0x20 }),
                None => (7, 0),
            };
            b.w32(r4, st);
            b.w32(r4 + 4, kind);
            0
        },
        8 => {
            b.gd.queue = None;
            0
        },
        10 => {
            if b.r32(r4) == 1 {
                for i in 1..4 {
                    let v = b.gd.mode[i as usize];
                    b.w32(r4 + i * 4, v);
                }
            } else {
                for i in 1..4 {
                    b.gd.mode[i as usize] = b.r32(r4 + i * 4);
                }
            }
            0
        },
        _ => 0,
    }
}

fn command(b: &mut Bus, cmd: u32, p: [u32; 4]) -> Option<u32> {
    match cmd {
        16 | 17 => {
            let [fad, n, dest, _] = p;
            let mut d = b.gd.disc.take()?;
            let mut s = [0u8; 2048];
            let mut ok = true;
            for i in 0..n {
                ok &= d.read((fad & 0xFF_FFFF) + i, &mut s);
                for (k, w) in s.chunks(4).enumerate() {
                    let a = dest.wrapping_add(i * 2048 + k as u32 * 4);
                    b.w32(a, u32::from_le_bytes(w.try_into().unwrap()));
                }
            }
            b.gd.disc = Some(d);
            ok.then_some(n * 2048)
        },
        18 | 19 => {
            let t = b.gd.disc.as_ref()?.toc(p[0]);
            for (i, v) in t.into_iter().enumerate() {
                b.w32(p[1] + i as u32 * 4, v);
            }
            Some(408)
        },
        24 => b.gd.disc.is_some().then_some(0),
        20..=23 | 27 | 30 | 31 | 33 | 34 | 35 | 36 => Some(0),
        40 => {
            for (i, c) in b"GDC Version 1.10 1999-03-31\x02".iter().enumerate() {
                b.w8(p[0] + i as u32, *c);
            }
            Some(0)
        },
        _ => {
            b.gd.unknown.get_or_insert(cmd);
            Some(0)
        },
    }
}
