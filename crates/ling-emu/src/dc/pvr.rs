//! PowerVR2 (CLX2): registers, video memory, the Tile Accelerator's parameter
//! parser and video output. Rasterization lives in `raster.rs`.
//!
//! The TA's object lists are kept host-side (keyed by TA_ISP_BASE) instead of
//! being written to video memory; the region array is not interpreted.

use super::mem::CLOCK;
use super::raster;
use std::collections::HashMap;

pub const VRAM: usize = 8 << 20;

/// 32-bit-path address → offset in the interleaved 64-bit layout `vram` uses.
#[inline(always)]
pub fn map32(a: u32) -> u32 {
    (a & 0x3F_FFFC) << 1 | (a >> 22 & 1) << 2 | a & 3
}

#[derive(Clone, Copy, Default)]
pub struct Vtx {
    pub x: f32,
    pub y: f32,
    /// 1/W — larger is nearer.
    pub z: f32,
    pub u: f32,
    pub v: f32,
    /// A, R, G, B in 0..1.
    pub col: [f32; 4],
    pub ofs: [f32; 4],
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Head {
    pub isp: u32,
    pub tsp: u32,
    pub tcw: u32,
    /// User tile clip in pixels (x0, y0, x1, y1), inclusive-exclusive.
    pub clip: Option<[i32; 4]>,
}

#[derive(Clone, Copy)]
pub struct Tri {
    pub v: [Vtx; 3],
    pub head: u32,
}

/// One frame's geometry: opaque, its modifier volumes, translucent, its
/// modifier volumes, punch-through.
#[derive(Default, Clone)]
pub struct Scene {
    pub heads: Vec<Head>,
    /// Finished modifier volumes: 1 = inside, 2 = outside is affected. In the
    /// volume lists `Tri::head` is an index in here.
    pub vols: Vec<u32>,
    pub lists: [Vec<Tri>; 5],
}

#[derive(Default)]
struct Ta {
    key: u32,
    list: Option<usize>,
    pcw: u32,
    sprite: bool,
    modvol: bool,
    face: [f32; 4],
    face_ofs: [f32; 4],
    sprite_col: [u32; 2],
    strip: Vec<Vtx>,
    half: Option<[u32; 8]>,
    clip: Option<[i32; 4]>,
    /// Volume instruction of the current header; nonzero ends the volume.
    vol_mode: u32,
    /// Polygons with a second set of parameters; drawn with the first only.
    two_vol: bool,
}

pub struct Pvr {
    pub regs: Box<[u32; 0x800]>,
    pub vram: Box<[u8]>,
    /// Last generation that wrote each 4 KB page, for texture-cache validity.
    pub pages: Vec<u32>,
    pub gen: u32,
    pub scenes: HashMap<u32, Scene>,
    ta: Ta,
    gather: ([u32; 8], usize),
    yuv: Vec<u8>,
    yuv_mb: u32,
    pub tex: raster::TexCache,
    /// 24-bit colour behind each rendered 16-bit framebuffer pixel, indexed
    /// by 32-bit-path address / 2; used at scan-out while it still matches.
    pub hi: Vec<u32>,
    /// The picture being drawn on other threads, and where it goes.
    pub pending: Option<(std::thread::JoinHandle<Vec<u32>>, raster::Target)>,
    pub render_cycles: u64,
    pub renders: u64,
    pub last_tris: usize,
    pub render_ns: u128,
}

fn unpack(c: u32) -> [f32; 4] {
    let k = 1.0 / 255.0;
    [(c >> 24) as f32 * k, (c >> 16 & 255) as f32 * k, (c >> 8 & 255) as f32 * k, (c & 255) as f32 * k]
}

fn fl(w: u32) -> f32 {
    f32::from_bits(w)
}

fn uv16(w: u32) -> (f32, f32) {
    (fl(w & 0xFFFF_0000), fl(w << 16))
}

impl Default for Pvr {
    fn default() -> Self {
        Self::new()
    }
}

impl Pvr {
    pub fn new() -> Pvr {
        let mut regs = Box::new([0u32; 0x800]);
        regs[0x00 >> 2] = 0x17FD_11DB; // ID
        regs[0x04 >> 2] = 0x11; // revision
        regs[0xCC >> 2] = 0x0015_0208; // SPG_VBLANK_INT
        regs[0xC8 >> 2] = 0x031D_0000; // SPG_HBLANK_INT
        regs[0xD0 >> 2] = 0x100; // SPG_CONTROL: VGA
        regs[0xD8 >> 2] = 0x020C_0359; // SPG_LOAD
        regs[0xF4 >> 2] = 0x400; // SCALER_CTL
        Pvr {
            regs,
            vram: vec![0; VRAM].into_boxed_slice(),
            pages: vec![0; VRAM >> 12],
            gen: 1,
            scenes: HashMap::new(),
            ta: Ta::default(),
            gather: ([0; 8], 0),
            yuv: Vec::new(),
            yuv_mb: 0,
            tex: Default::default(),
            hi: vec![0; VRAM / 2],
            pending: None,
            render_cycles: 0,
            renders: 0,
            last_tris: 0,
            render_ns: 0,
        }
    }

    #[inline]
    pub fn reg(&self, a: usize) -> u32 {
        self.regs[a >> 2]
    }

    /// (scanlines per field, CPU cycles per scanline)
    pub fn line_timing(&self) -> (u32, u64) {
        let ctl = self.reg(0xD0);
        let mut lines = (self.reg(0xD8) >> 16 & 0x3FF) + 1;
        if ctl & 0x10 != 0 {
            lines /= 2;
        }
        let lines = lines.max(100);
        let hz = if ctl & 0x80 != 0 { 50 } else { 60 };
        (lines, CLOCK / hz / lines as u64)
    }

    pub fn set_spg_status(&mut self, line: u32, field: u32) {
        let vb = self.reg(0xDC); // SPG_VBLANK: start, end
        let (s, e) = (vb & 0x3FF, vb >> 16 & 0x3FF);
        let blank = if s > e { line >= s || line < e } else { line >= s && line < e };
        let b = blank as u32;
        self.regs[0x10C >> 2] = line | field << 10 | b << 11 | b << 13;
    }

    #[inline]
    pub fn vram32(&self, a: u32) -> u32 {
        let i = a as usize & (VRAM - 4);
        u32::from_le_bytes(self.vram[i..i + 4].try_into().unwrap())
    }

    #[inline]
    pub fn vram_write(&mut self, a: u32, v: u32, size: u32) {
        let n = size as usize;
        let i = a as usize & (VRAM - n);
        self.vram[i..i + n].copy_from_slice(&v.to_le_bytes()[..n]);
        self.pages[i >> 12] = self.gen;
    }

    pub fn read_reg(&self, a: u32) -> u32 {
        self.reg(a as usize)
    }

    /// Returns interrupt bits to raise once rendering "completes".
    pub fn write_reg(&mut self, a: u32, v: u32) -> u32 {
        match a {
            0x00 | 0x04 | 0x10C => return 0,
            0x14 => {
                self.render();
                return super::mem::irq::RENDER_DONE;
            },
            0x144 | 0x160 if v >> 31 != 0 => {
                // TA_LIST_INIT / TA_LIST_CONT
                let key = self.reg(0x128) & 0xFF_FFFF;
                if a == 0x144 {
                    if self.scenes.len() > 8 && !self.scenes.contains_key(&key) {
                        self.scenes.clear();
                    }
                    let s = self.scenes.entry(key).or_default();
                    s.heads.clear();
                    s.vols.clear();
                    s.lists.iter_mut().for_each(Vec::clear);
                    self.regs[0x138 >> 2] = self.reg(0x128); // TA_ITP_CURRENT
                    self.regs[0x134 >> 2] = self.reg(0x124);
                }
                self.ta = Ta { key, two_vol: self.ta.two_vol, ..Ta::default() };
                return 0;
            },
            0x148 => {
                self.yuv.clear();
                self.yuv_mb = 0;
            },
            _ => {},
        }
        self.regs[a as usize >> 2] = v;
        0
    }

    pub fn fifo_gather(&mut self, _a: u32, v: u32) -> Option<[u32; 8]> {
        self.gather.0[self.gather.1] = v;
        self.gather.1 += 1;
        if self.gather.1 == 8 {
            self.gather.1 = 0;
            return Some(self.gather.0);
        }
        None
    }

    // ---- Tile Accelerator --------------------------------------------------

    /// Feed one 32-byte parameter; returns list-complete interrupt bits.
    pub fn ta_write(&mut self, w: &[u32; 8]) -> u32 {
        if let Some(first) = self.ta.half.take() {
            let mut p = [0; 16];
            p[..8].copy_from_slice(&first);
            p[8..].copy_from_slice(w);
            self.ta_param(&p);
            return 0;
        }
        let kind = w[0] >> 29;
        let pcw = if kind == 7 { self.ta.pcw } else { w[0] };
        let (col, tex, ofs, vol) = (pcw >> 4 & 3, pcw >> 3 & 1, pcw >> 2 & 1, pcw >> 6 & 1);
        let long = match kind {
            7 if self.ta.modvol || self.ta.sprite => true,
            7 => (vol == 1 && tex == 1) || (vol == 0 && tex == 1 && col == 1),
            4 if !matches!(self.list_of(w[0]), 1 | 3) => col == 2 && (vol == 1 || (tex == 1 && ofs == 1)),
            _ => false,
        };
        if long {
            self.ta.half = Some(*w);
            return 0;
        }
        if kind == 0 {
            self.close_volume();
            let done = self.ta.list.take();
            self.ta.strip.clear();
            return match done {
                Some(4) => 1 << 21,
                Some(n) => 1 << (7 + n),
                None => 0,
            };
        }
        let mut p = [0; 16];
        p[..8].copy_from_slice(w);
        self.ta_param(&p);
        0
    }

    fn list_of(&self, pcw: u32) -> usize {
        self.ta.list.unwrap_or((pcw >> 24 & 7).min(4) as usize)
    }

    /// A volume ends with the triangles of its "last polygon" header.
    fn close_volume(&mut self) {
        let mode = std::mem::take(&mut self.ta.vol_mode);
        if self.ta.modvol && matches!(mode, 1 | 2) {
            self.scenes.entry(self.ta.key).or_default().vols.push(mode);
        }
    }

    fn ta_param(&mut self, p: &[u32; 16]) {
        let pcw = p[0];
        if matches!(pcw >> 29, 4 | 5) {
            self.close_volume();
        }
        let ta = &mut self.ta;
        match pcw >> 29 {
            1 => {
                let t = |i: usize, e: i32| ((p[i] & 0x3F) as i32 + e) * 32;
                ta.clip = Some([t(4, 0), t(5, 0), t(6, 1), t(7, 1)]);
            },
            kind @ (4 | 5) => {
                let list = ta.list.unwrap_or((pcw >> 24 & 7).min(4) as usize);
                ta.list = Some(list);
                ta.pcw = pcw;
                ta.strip.clear();
                ta.modvol = matches!(list, 1 | 3);
                ta.sprite = kind == 5;
                if ta.modvol {
                    ta.vol_mode = p[1] >> 29;
                    return;
                }
                ta.two_vol |= pcw >> 6 & 1 != 0;
                let full = pcw >> 4 & 3 == 2;
                if full {
                    let f4 = |i: usize| [fl(p[i]), fl(p[i + 1]), fl(p[i + 2]), fl(p[i + 3])];
                    let wide = pcw >> 6 & 1 == 1 || pcw & 0xC == 0xC;
                    ta.face = f4(if wide { 8 } else { 4 });
                    if pcw >> 6 & 1 == 0 && wide {
                        ta.face_ofs = f4(12);
                    }
                }
                ta.sprite_col = [p[4], p[5]];
                // texture / offset / gouraud / uv16 come from the control word
                // and bit 0 (unused) notes "affected by modifier volumes"
                let isp = p[1] & !0x03C0_0001 | (pcw & 15) << 22 | pcw >> 7 & 1;
                // group-enabled user clip: 2 = draw inside the rectangle
                let clip = if pcw >> 16 & 3 == 2 { ta.clip } else { None };
                let head = Head { isp, tsp: p[2], tcw: p[3], clip };
                let s = self.scenes.entry(ta.key).or_default();
                if s.heads.last() != Some(&head) {
                    s.heads.push(head);
                }
            },
            7 => self.ta_vertex(p),
            _ => {},
        }
    }

    fn ta_vertex(&mut self, p: &[u32; 16]) {
        let ta = &mut self.ta;
        let Some(list) = ta.list else { return };
        if ta.modvol {
            let scene = self.scenes.entry(ta.key).or_default();
            let v = |i: usize| Vtx { x: fl(p[i]), y: fl(p[i + 1]), z: fl(p[i + 2]), ..Vtx::default() };
            scene.lists[list].push(Tri { v: [v(1), v(4), v(7)], head: scene.vols.len() as u32 });
            return;
        }
        let Some(scene) = self.scenes.get_mut(&ta.key) else { return };
        let Some(head) = scene.heads.len().checked_sub(1) else { return };
        let head = head as u32;
        if ta.sprite {
            return sprite(&mut scene.lists[list], head, p, ta.sprite_col, ta.pcw);
        }
        let mut v = Vtx { x: fl(p[1]), y: fl(p[2]), z: fl(p[3]), ..Vtx::default() };
        let pcw = ta.pcw;
        let (col, tex, vol) = (pcw >> 4 & 3, pcw & 8 != 0, pcw & 0x40 != 0);
        if tex {
            (v.u, v.v) = if pcw & 1 != 0 { uv16(p[4]) } else { (fl(p[4]), fl(p[5])) };
        }
        let f4 = |i: usize| [fl(p[i]), fl(p[i + 1]), fl(p[i + 2]), fl(p[i + 3])];
        let lit = |f: [f32; 4], i: u32| {
            let k = fl(i).clamp(0.0, 1.0);
            [f[0], f[1] * k, f[2] * k, f[3] * k]
        };
        match (tex, col) {
            (true, 0) => (v.col, v.ofs) = (unpack(p[6]), unpack(p[7])),
            (true, 1) => (v.col, v.ofs) = (f4(8), f4(12)),
            (true, _) => (v.col, v.ofs) = (lit(ta.face, p[6]), lit(ta.face_ofs, p[7])),
            (false, 0) => v.col = unpack(p[if vol { 4 } else { 6 }]),
            (false, 1) => v.col = f4(4),
            (false, _) => v.col = lit(ta.face, p[if vol { 4 } else { 6 }]),
        }
        v.col = v.col.map(|c| c.clamp(0.0, 1.0));
        v.ofs = v.ofs.map(|c| c.clamp(0.0, 1.0));
        ta.strip.push(v);
        let n = ta.strip.len();
        if n >= 3 {
            let (a, b) = if n & 1 == 1 { (n - 3, n - 2) } else { (n - 2, n - 3) };
            let mut t = Tri { v: [ta.strip[a], ta.strip[b], v], head };
            if pcw & 2 == 0 {
                // flat shading takes the last vertex's colours
                for q in &mut t.v {
                    (q.col, q.ofs) = (v.col, v.ofs);
                }
            }
            scene.lists[list].push(t);
        }
        if p[0] >> 28 & 1 != 0 {
            ta.strip.clear();
        }
    }

    pub fn two_volume(&self) -> bool {
        self.ta.two_vol && self.reg(0x74) & 0x100 == 0
    }

    // ---- YUV converter -------------------------------------------------------

    /// YUV420/422 macroblocks → a YUV422 texture. True when the picture is done.
    pub fn yuv_write(&mut self, w: &[u32; 8]) -> bool {
        self.yuv.extend(w.iter().flat_map(|x| x.to_le_bytes()));
        let ctl = self.reg(0x14C);
        let is422 = ctl >> 24 & 1 != 0;
        let size = if is422 { 512 } else { 384 };
        if self.yuv.len() < size {
            return false;
        }
        let mb = std::mem::take(&mut self.yuv);
        let (nu, nv) = ((ctl & 63) + 1, (ctl >> 8 & 63) + 1);
        let (mx, my) = if ctl >> 16 & 1 != 0 { (0, 0) } else { (self.yuv_mb % nu, self.yuv_mb / nu) };
        let pitch = if ctl >> 16 & 1 != 0 { 32 } else { nu * 32 };
        let mut base = (self.reg(0x148) & 0xFF_FFF8) + my * 16 * pitch + mx * 32;
        if ctl >> 16 & 1 != 0 {
            base += self.yuv_mb * 512;
        }
        for y in 0..16usize {
            for x in (0..16usize).step_by(2) {
                // luma is four 8x8 blocks after the chroma blocks
                let (c, l0, l1);
                if is422 {
                    let h = (y / 8) * 256;
                    c = h + (y % 8) * 8 + x / 2;
                    l0 = h + 128 + (x / 8) * 64 + (y % 8) * 8 + x % 8;
                    l1 = 64;
                } else {
                    c = (y / 2) * 8 + x / 2;
                    l0 = 128 + (y / 8) * 128 + (x / 8) * 64 + (y % 8) * 8 + x % 8;
                    l1 = 64;
                }
                let (u, v) = (mb[c] as u32, mb[c + l1] as u32);
                let px = u | (mb[l0] as u32) << 8 | v << 16 | (mb[l0 + 1] as u32) << 24;
                self.vram_write(base + y as u32 * pitch + x as u32 * 2, px, 4);
            }
        }
        self.yuv_mb += 1;
        if self.yuv_mb >= nu * nv {
            self.yuv_mb = 0;
            return true;
        }
        false
    }

    // ---- video output ----------------------------------------------------------

    /// Read the displayed framebuffer into `out`; returns (width, height).
    pub fn scanout(&self, out: &mut Vec<u32>) -> (usize, usize) {
        let ctl = self.reg(0x44);
        let size = self.reg(0x5C);
        let words = (size & 0x3FF) as usize + 1;
        let lines = (size >> 10 & 0x3FF) as usize + 1;
        let modulus = (size >> 20 & 0x3FF) as usize;
        let depth = ctl >> 2 & 3;
        let bytes = [2, 2, 3, 4][depth as usize];
        let w = (words * 4 / bytes).clamp(1, 1280);
        let interlace = self.reg(0xD0) & 0x10 != 0;
        let fields = if interlace { 2 } else { 1 };
        let h = (lines * fields).min(1024);
        out.clear();
        out.resize(w * h, 0);
        if ctl & 1 == 0 || self.reg(0xE8) & 8 != 0 {
            return (w, h);
        }
        let stride = (words + modulus).saturating_sub(1) * 4;
        let cat = ctl >> 4 & 7;
        let line = |y: usize, out: &mut [u32]| {
            let sof = self.reg(if y % fields == 0 { 0x50 } else { 0x54 }) as usize & 0x7F_FFFC;
            let row = sof + (y / fields) * stride;
            for x in 0..w {
                let a = (row + x * bytes) as u32 & 0x7F_FFFF;
                let word = self.vram32(map32(a & !3));
                out[x] = match depth {
                    0 | 1 => {
                        let p = word >> ((a & 2) * 8) & 0xFFFF;
                        let hi = self.hi[a as usize >> 1];
                        if hi >> 24 != 0 && quant(depth, hi) == p & if depth == 0 { 0x7FFF } else { 0xFFFF } {
                            hi & 0xFF_FFFF
                        } else {
                            let (r, g, b) = if depth == 0 {
                                (p >> 10 & 31, (p >> 5 & 31) << 3 | cat, p & 31)
                            } else {
                                (p >> 11, (p >> 5 & 63) << 2 | cat >> 1, p & 31)
                            };
                            (r << 3 | cat) << 16 | g << 8 | b << 3 | cat
                        }
                    },
                    2 => {
                        let b = |k: u32| self.vram[map32((a + k) & 0x7F_FFFF) as usize] as u32;
                        b(2) << 16 | b(1) << 8 | b(0)
                    },
                    _ => word & 0xFF_FFFF,
                };
            }
        };
        let band = h.div_ceil(4);
        std::thread::scope(|s| {
            for (n, part) in out.chunks_mut(band * w).enumerate() {
                let line = &line;
                s.spawn(move || part.chunks_mut(w).enumerate().for_each(|(k, o)| line(n * band + k, o)));
            }
        });
        (w, h)
    }
}

/// Truncate RGB888 to the 0555 (depth 0) or 565 framebuffer format.
pub fn quant(depth: u32, c: u32) -> u32 {
    let (r, g, b) = (c >> 16 & 255, c >> 8 & 255, c & 255);
    if depth == 0 {
        (r >> 3) << 10 | (g >> 3) << 5 | b >> 3
    } else {
        (r >> 3) << 11 | (g >> 2) << 5 | b >> 3
    }
}

fn sprite(out: &mut Vec<Tri>, head: u32, p: &[u32; 16], col: [u32; 2], pcw: u32) {
    let mut q = [Vtx { col: unpack(col[0]), ofs: unpack(col[1]), ..Vtx::default() }; 4];
    for i in 0..3 {
        (q[i].x, q[i].y, q[i].z) = (fl(p[1 + i * 3]), fl(p[2 + i * 3]), fl(p[3 + i * 3]));
        if pcw & 8 != 0 {
            (q[i].u, q[i].v) = uv16(p[13 + i]);
        }
    }
    (q[3].x, q[3].y) = (fl(p[10]), fl(p[11]));
    // D lies on the plane through A, B, C: solve D = B + s(A-B) + t(C-B)
    let (ax, ay) = (q[0].x - q[1].x, q[0].y - q[1].y);
    let (cx, cy) = (q[2].x - q[1].x, q[2].y - q[1].y);
    let (dx, dy) = (q[3].x - q[1].x, q[3].y - q[1].y);
    let det = ax * cy - ay * cx;
    if det == 0.0 || !det.is_finite() {
        return;
    }
    let s = (dx * cy - dy * cx) / det;
    let t = (ax * dy - ay * dx) / det;
    let at = |f: fn(&Vtx) -> f32| f(&q[1]) + s * (f(&q[0]) - f(&q[1])) + t * (f(&q[2]) - f(&q[1]));
    let (z, u, v) = (at(|v| v.z), at(|v| v.u), at(|v| v.v));
    (q[3].z, q[3].u, q[3].v) = (z, u, v);
    out.push(Tri { v: [q[0], q[1], q[2]], head });
    out.push(Tri { v: [q[0], q[2], q[3]], head });
}
