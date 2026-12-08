//! PowerVR2 software renderer: 32x32 tiles on several threads, deferred
//! shading for opaque geometry and per-pixel depth-sorted translucency.
//!
//! Modifier volumes darken what they cover (the "cheap shadow" mode).
//!
//! Not implemented: two-parameter volumes, bump maps, trilinear filtering.

use super::pvr::{map32, quant, Pvr, Scene, Tri, Vtx, VRAM};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const TILE: usize = 32;

// ---- textures ---------------------------------------------------------------

pub struct Tex {
    w: usize,
    h: usize,
    /// ARGB8888
    px: Vec<u32>,
}

struct Cached {
    tex: Arc<Tex>,
    gen: u32,
    range: (usize, usize),
    pal: u64,
    used: u64,
}

/// Decoded textures, keyed by (TCW, size bits, stride, mip side).
#[derive(Default)]
pub struct TexCache(HashMap<(u32, u32, u32, u32), Cached>);

fn spread(v: usize) -> usize {
    let mut v = v & 0x3FF;
    v = (v | v << 8) & 0x300FF;
    v = (v | v << 4) & 0x30F0F;
    v = (v | v << 2) & 0x33333;
    (v | v << 1) & 0x55555
}

/// Twiddled index; rectangles are rows of squares along the longer side.
fn twiddle(x: usize, y: usize, w: usize, h: usize) -> usize {
    let s = w.min(h);
    let t = spread(y & (s - 1)) | spread(x & (s - 1)) << 1;
    t + if w > h { x / s } else { y / s } * s * s
}

fn px16(fmt: u32, p: u32) -> u32 {
    let e5 = |v: u32| (v & 31) << 3 | (v & 31) >> 2;
    let e4 = |v: u32| (v & 15) * 17;
    match fmt {
        0 => (p >> 15) * 0xFF00_0000 | e5(p >> 10) << 16 | e5(p >> 5) << 8 | e5(p),
        1 => {
            let g = p >> 5 & 63;
            0xFF00_0000 | e5(p >> 11) << 16 | (g << 2 | g >> 4) << 8 | e5(p)
        },
        _ => e4(p >> 12) << 24 | e4(p >> 8) << 16 | e4(p >> 4) << 8 | e4(p),
    }
}

fn yuv(y: u32, u: u32, v: u32) -> u32 {
    let (y, u, v) = (y as f32, u as f32 - 128.0, v as f32 - 128.0);
    let c = |x: f32| x.clamp(0.0, 255.0) as u32;
    0xFF00_0000 | c(y + 1.375 * v) << 16 | c(y - 0.34375 * u - 0.6875 * v) << 8 | c(y + 1.71875 * u)
}

impl Pvr {
    fn pal_entry(&self, i: usize) -> u32 {
        let p = self.regs[0x400 + (i & 1023)];
        match self.reg(0x108) & 3 {
            3 => p,
            f => px16(f, p & 0xFFFF),
        }
    }

    /// Fetch (decoding if stale) one mip level of a texture.
    fn texture(&mut self, tsp: u32, tcw: u32, side: Option<usize>) -> Arc<Tex> {
        let mip = tcw >> 31 != 0 && tcw >> 26 & 1 == 0 || tcw >> 31 != 0 && matches!(tcw >> 27 & 7, 5 | 6);
        let fmt = tcw >> 27 & 7;
        let pal = matches!(fmt, 5 | 6);
        let linear = !pal && tcw >> 26 & 1 != 0;
        let strided = linear && tcw >> 25 & 1 != 0;
        let full_w = 8usize << (tsp >> 3 & 7);
        let full_h = if mip { full_w } else { 8 << (tsp & 7) };
        let (w, h) = side.map_or((full_w, full_h), |s| (s, s));
        let pitch = if strided { ((self.reg(0xE4) & 31) as usize * 32).max(32) } else { w };
        let key = (tcw, tsp & 63, if strided { pitch as u32 } else { 0 }, w as u32);
        // palette contents are part of a paletted texture's identity
        let (pal_base, pal_n) = match fmt {
            5 => ((tcw >> 21 & 63) as usize * 16, 16),
            6 => ((tcw >> 25 & 3) as usize * 256, 256),
            _ => (0, 0),
        };
        let hash = (0..pal_n).fold(self.reg(0x108) as u64 & 3, |h, i| {
            (h ^ self.regs[0x400 + pal_base + i] as u64).wrapping_mul(0x100_0000_01B3).rotate_left(23)
        });
        if let Some(c) = self.tex.0.get_mut(&key) {
            if c.pal == hash && self.pages[c.range.0..=c.range.1].iter().all(|&g| g <= c.gen) {
                c.used = self.renders;
                return c.tex.clone();
            }
        }

        let vq = tcw >> 30 & 1 != 0;
        let base = (tcw as usize & 0x1F_FFFF) << 3;
        let off = if !mip {
            0
        } else if vq {
            if w < 2 { 0 } else { 1 + (w * w / 4 - 1) / 3 }
        } else {
            let t = 3 + (w * w - 1) / 3;
            match fmt {
                5 => t / 2,
                6 => t,
                _ => t * 2,
            }
        };
        let data = base + off + if vq { 2048 } else { 0 };
        let b = |a: usize| self.vram[a & (VRAM - 1)] as u32;
        let hw = |a: usize| b(a) | b(a + 1) << 8;
        // raw 16-bit texel at (x, y)
        let raw = |x: usize, y: usize| -> u32 {
            if vq {
                let (bw, bh) = ((w / 2).max(1), (h / 2).max(1));
                let i = if linear { (y / 2) * (pitch / 2) + x / 2 } else { twiddle(x / 2, y / 2, bw, bh) };
                hw(base + b(data + i) as usize * 8 + ((x & 1) * 2 + (y & 1)) * 2)
            } else {
                hw(data + if linear { y * pitch + x } else { twiddle(x, y, w, h) } * 2)
            }
        };
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                px.push(match fmt {
                    5 => {
                        let i = twiddle(x, y, w, h);
                        self.pal_entry(pal_base + (b(data + i / 2) >> ((i & 1) * 4) & 15) as usize)
                    },
                    6 => self.pal_entry(pal_base + b(data + twiddle(x, y, w, h)) as usize),
                    3 if w > 1 => {
                        let (p, q) = (raw(x & !1, y), raw(x | 1, y));
                        yuv(if x & 1 == 0 { p } else { q } >> 8, p & 255, q & 255)
                    },
                    4 => 0,
                    f => px16(f, raw(x, y)),
                });
            }
        }
        let bytes = match (vq, fmt) {
            (true, _) => pitch * h / 4,
            (_, 5) => w * h / 2,
            (_, 6) => w * h,
            _ => pitch * h * 2,
        };
        let page = |a: usize| (a >> 12).min((VRAM >> 12) - 1);
        let tex = Arc::new(Tex { w, h, px });
        if self.tex.0.len() > 2048 {
            let old = self.renders.saturating_sub(60);
            self.tex.0.retain(|_, c| c.used > old);
        }
        // writes after this point carry a newer generation
        let gen = self.gen;
        self.tex.0.insert(
            key,
            Cached { tex: tex.clone(), gen, range: (page(base), page(data + bytes)), pal: hash, used: self.renders },
        );
        tex
    }
}

// ---- triangle setup -----------------------------------------------------------

/// a*x + b*y + c, relative to the triangle's first vertex.
#[derive(Clone, Copy, Default)]
struct Plane(f32, f32, f32);

struct Setup {
    /// Non-horizontal edges: y range, x at the top, dx/dy.
    edges: [(f32, f32, f32, f32); 3],
    org: (f32, f32),
    z: Plane,
    /// u, v, col×4, ofs×4 — all divided by W.
    attr: [Plane; 10],
    mat: u32,
    bbox: [i32; 4],
}

struct Mat {
    isp: u32,
    tsp: u32,
    tex: Vec<Arc<Tex>>,
}

fn setup(t: &Tri, isp: u32, clip: Option<[i32; 4]>, w: i32, h: i32, cull_val: f32) -> Option<Setup> {
    let [a, b, c] = t.v;
    if !t.v.iter().all(|v| v.x.is_finite() && v.y.is_finite() && v.z.is_finite()) {
        return None;
    }
    let (x1, y1) = ((b.x - a.x) as f64, (b.y - a.y) as f64);
    let (x2, y2) = ((c.x - a.x) as f64, (c.y - a.y) as f64);
    let det = x1 * y2 - x2 * y1;
    let cull = isp >> 27 & 3;
    if det == 0.0
        || (cull != 0 && det.abs() < cull_val as f64)
        || (cull == 2 && det < 0.0)
        || (cull == 3 && det > 0.0)
    {
        return None;
    }
    let lo = |f: fn(&Vtx) -> f32| f(&a).min(f(&b)).min(f(&c));
    let hi = |f: fn(&Vtx) -> f32| f(&a).max(f(&b)).max(f(&c));
    let mut bbox = [
        (lo(|v| v.x).floor() as i32).max(0),
        (lo(|v| v.y).floor() as i32).max(0),
        (hi(|v| v.x).ceil().min(1e6) as i32).min(w),
        (hi(|v| v.y).ceil().min(1e6) as i32).min(h),
    ];
    if let Some(k) = clip {
        bbox = [bbox[0].max(k[0]), bbox[1].max(k[1]), bbox[2].min(k[2]), bbox[3].min(k[3])];
    }
    if bbox[0] >= bbox[2] || bbox[1] >= bbox[3] {
        return None;
    }
    let inv = 1.0 / det;
    let plane = |p: f32, q: f32, r: f32| {
        let (d1, d2) = (q as f64 - p as f64, r as f64 - p as f64);
        Plane(((d1 * y2 - d2 * y1) * inv) as f32, ((d2 * x1 - d1 * x2) * inv) as f32, p)
    };
    let w3 = |f: &dyn Fn(&Vtx) -> f32| plane(f(&a) * a.z, f(&b) * b.z, f(&c) * c.z);
    let mut attr = [Plane::default(); 10];
    if isp >> 25 & 1 != 0 {
        attr[0] = w3(&|v| v.u);
        attr[1] = w3(&|v| v.v);
    }
    for i in 0..4 {
        attr[2 + i] = w3(&|v| v.col[i]);
        attr[6 + i] = w3(&|v| v.ofs[i]);
    }
    let edge = |p: &Vtx, q: &Vtx| {
        // order endpoints the same way for both triangles sharing the edge
        let (p, q) = if (p.y, p.x) <= (q.y, q.x) { (p, q) } else { (q, p) };
        (p.y, q.y, p.x, if q.y > p.y { (q.x - p.x) / (q.y - p.y) } else { 0.0 })
    };
    Some(Setup {
        edges: [edge(&a, &b), edge(&b, &c), edge(&c, &a)],
        org: (a.x, a.y),
        z: plane(a.z, b.z, c.z),
        attr,
        mat: t.head,
        bbox,
    })
}

impl Setup {
    /// Visit each covered pixel row inside the tile: (y, x0, x1, z at x0).
    #[inline(always)]
    fn spans(&self, tx: i32, ty: i32, mut f: impl FnMut(usize, usize, usize, f32)) {
        let b = self.bbox;
        let t = TILE as i32;
        let (cx0, cx1) = (b[0].max(tx), b[2].min(tx + t));
        for y in b[1].max(ty)..b[3].min(ty + t) {
            let yc = y as f32 + 0.5;
            let (mut l, mut r) = (f32::MAX, f32::MIN);
            for e in &self.edges {
                if e.0 <= yc && yc < e.1 {
                    let x = e.2 + (yc - e.0) * e.3;
                    l = l.min(x);
                    r = r.max(x);
                }
            }
            if l >= r {
                continue;
            }
            // pixel centres with l <= x + 0.5 < r
            let x0 = ((l - 0.5).ceil().max(cx0 as f32)) as i32;
            let x1 = ((r - 0.5).ceil().min(cx1 as f32)) as i32;
            if x0 < x1 {
                let z = self.at(self.z, x0 as f32 + 0.5, yc);
                f((y - ty) as usize, (x0 - tx) as usize, (x1 - tx) as usize, z);
            }
        }
    }

    #[inline(always)]
    fn at(&self, p: Plane, x: f32, y: f32) -> f32 {
        p.2 + p.0 * (x - self.org.0) + p.1 * (y - self.org.1)
    }
}

// ---- shading --------------------------------------------------------------------

struct Ctx<'a> {
    mats: &'a [Mat],
    tris: &'a [Setup],
    fog: &'a [u32],
    fog_density: f32,
    fog_col: [f32; 4],
    fog_vert: [f32; 4],
    pt_ref: f32,
    clamp: ([f32; 4], [f32; 4]),
    vols: &'a [u32],
    /// Brightness inside a modifier volume.
    shadow: f32,
}

/// The modifier-volume faces over each pixel of a tile.
struct Volumes<'a> {
    modes: &'a [u32],
    head: Vec<u32>,
    /// depth, volume, next
    faces: Vec<(f32, u32, u32)>,
}

impl Volumes<'_> {
    /// Is a surface at depth `z` in the affected area? It lies inside a closed
    /// volume when an odd number of the volume's faces are in front of it.
    fn cover(&self, i: usize, z: f32) -> bool {
        let Some(&(mut p)) = self.head.get(i) else { return false };
        let mut odd = [0u64; 16];
        while p != u32::MAX {
            let (fz, v, next) = self.faces[p as usize];
            if fz >= z {
                odd[v as usize / 64] ^= 1 << (v % 64);
            }
            p = next;
        }
        // inclusion volumes add to the area, exclusion volumes cut out of it
        let mut area = self.modes.first() == Some(&2);
        for (v, mode) in self.modes.iter().enumerate() {
            let inside = odd[v / 64] >> (v % 64) & 1 != 0;
            area = if *mode == 2 { area && !inside } else { area || inside };
        }
        area
    }
}

#[inline(always)]
fn argb(c: u32) -> [f32; 4] {
    let k = 1.0 / 255.0;
    [(c >> 24) as f32 * k, (c >> 16 & 255) as f32 * k, (c >> 8 & 255) as f32 * k, (c & 255) as f32 * k]
}

#[inline(always)]
fn wrap(i: i32, n: usize, clamp: bool, flip: bool) -> usize {
    let n = n as i32;
    if clamp {
        i.clamp(0, n - 1) as usize
    } else if flip && i & n != 0 {
        (n - 1 - (i & (n - 1))) as usize
    } else {
        (i & (n - 1)) as usize
    }
}

fn sample(t: &Tex, tsp: u32, u: f32, v: f32) -> [f32; 4] {
    let (cu, cv) = (tsp >> 16 & 1 != 0, tsp >> 15 & 1 != 0);
    let (fu, fv) = (tsp >> 18 & 1 != 0, tsp >> 17 & 1 != 0);
    let (x, y) = (u * t.w as f32, v * t.h as f32);
    let get = |x: i32, y: i32| t.px[wrap(y, t.h, cv, fv) * t.w + wrap(x, t.w, cu, fu)];
    if tsp >> 13 & 3 == 0 {
        return argb(get(x.floor() as i32, y.floor() as i32));
    }
    let (x, y) = (x - 0.5, y - 0.5);
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let (xi, yi) = (x0 as i32, y0 as i32);
    let (a, b) = (argb(get(xi, yi)), argb(get(xi + 1, yi)));
    let (c, d) = (argb(get(xi, yi + 1)), argb(get(xi + 1, yi + 1)));
    std::array::from_fn(|i| {
        let p = a[i] + (b[i] - a[i]) * fx;
        let q = c[i] + (d[i] - c[i]) * fx;
        p + (q - p) * fy
    })
}

impl Ctx<'_> {
    /// Final A,R,G,B of a fragment, before blending.
    fn shade(&self, tri: u32, x: f32, y: f32, shadow: bool) -> [f32; 4] {
        let t = &self.tris[tri as usize];
        let m = &self.mats[t.mat as usize];
        let z = t.at(t.z, x, y);
        let w = 1.0 / z;
        let g = |i: usize| t.at(t.attr[i], x, y) * w;
        let mut c: [f32; 4] = std::array::from_fn(|i| g(2 + i).clamp(0.0, 1.0));
        if m.tsp >> 20 & 1 == 0 {
            c[0] = 1.0;
        }
        let dim = if shadow { self.shadow } else { 1.0 };
        for v in &mut c[1..] {
            *v *= dim;
        }
        let has_ofs = m.isp >> 24 & 1 != 0;
        let textured = !m.tex.is_empty();
        if textured {
            let (u, v) = (g(0), g(1));
            let mut tex = &m.tex[0];
            if m.tex.len() > 1 {
                let d = |p: Plane, q: f32| ((p.0 - q * t.z.0) * w, (p.1 - q * t.z.1) * w);
                let ((ux, uy), (vx, vy)) = (d(t.attr[0], u), d(t.attr[1], v));
                let rho = (ux * ux + vx * vx).max(uy * uy + vy * vy).sqrt() * tex.w as f32;
                // mip D adjust is 2.2 fixed point: 4 = 1.0
                let lod = (rho * (m.tsp >> 8 & 15) as f32 * 0.25).max(1.0).log2();
                tex = &m.tex[((lod + 0.5) as usize).min(m.tex.len() - 1)];
            }
            let mut s = sample(tex, m.tsp, u, v);
            if m.tsp >> 19 & 1 != 0 {
                s[0] = 1.0;
            }
            c = match m.tsp >> 6 & 3 {
                0 => s,
                1 => [s[0], s[1] * c[1], s[2] * c[2], s[3] * c[3]],
                2 => {
                    let k = |i: usize| c[i] + (s[i] - c[i]) * s[0];
                    [c[0], k(1), k(2), k(3)]
                },
                _ => [s[0] * c[0], s[1] * c[1], s[2] * c[2], s[3] * c[3]],
            };
            if has_ofs {
                for i in 1..4 {
                    c[i] = (c[i] + g(6 + i) * dim).min(1.0);
                }
            }
        }
        if m.tsp >> 21 & 1 != 0 {
            for i in 0..4 {
                c[i] = c[i].min(self.clamp.1[i]).max(self.clamp.0[i]);
            }
        }
        match m.tsp >> 22 & 3 {
            0 => {
                let k = self.fog_at(z);
                for i in 1..4 {
                    c[i] += (self.fog_col[i] - c[i]) * k;
                }
            },
            1 if has_ofs => {
                let k = g(6).clamp(0.0, 1.0);
                for i in 1..4 {
                    c[i] += (self.fog_vert[i] - c[i]) * k;
                }
            },
            3 => c = [self.fog_at(z), self.fog_col[1], self.fog_col[2], self.fog_col[3]],
            _ => {},
        }
        c
    }

    fn fog_at(&self, z: f32) -> f32 {
        let v = (z * self.fog_density).clamp(1.0, 255.999);
        let e = v.log2() as u32;
        let m = (v / (1 << e) as f32 - 1.0) * 16.0;
        let i = (e * 16 + m as u32).min(127) as usize;
        let (a, b) = ((self.fog[i] >> 8 & 255) as f32, (self.fog[i] & 255) as f32);
        (a + (b - a) * m.fract()) / 255.0
    }

    /// Collect the volume faces of one list over a tile.
    fn volumes(&self, bin: &[u32], tx: i32, ty: i32) -> Volumes<'_> {
        let mut v = Volumes { modes: self.vols, head: Vec::new(), faces: Vec::new() };
        if self.shadow < 1.0 && !bin.is_empty() {
            v.head = vec![u32::MAX; TILE * TILE];
            for &k in bin {
                let t = &self.tris[k as usize];
                t.spans(tx, ty, |y, x0, x1, mut z| {
                    for i in y * TILE + x0..y * TILE + x1 {
                        v.faces.push((z, t.mat, v.head[i]));
                        v.head[i] = v.faces.len() as u32 - 1;
                        z += t.z.0;
                    }
                });
            }
        }
        v
    }

    fn tile(&self, bins: [&[u32]; 5], bg: &dyn Fn(f32, f32) -> [f32; 4], bg_z: f32, sort: bool, tx: i32, ty: i32) -> [u32; TILE * TILE] {
        const N: usize = TILE * TILE;
        const NONE: u32 = u32::MAX;
        let mut depth = [bg_z; N];
        let mut id = [NONE; N];
        let pos = |i: usize| ((tx + (i % TILE) as i32) as f32 + 0.5, (ty + (i / TILE) as i32) as f32 + 0.5);
        for &k in bins[0] {
            let t = &self.tris[k as usize];
            let isp = self.mats[t.mat as usize].isp;
            let (mode, zw) = (isp >> 29, isp >> 26 & 1 == 0);
            t.spans(tx, ty, |y, x0, x1, mut z| {
                let r = y * TILE;
                for i in r + x0..r + x1 {
                    if pass(mode, z, depth[i]) {
                        id[i] = k;
                        if zw {
                            depth[i] = z;
                        }
                    }
                    z += t.z.0;
                }
            });
        }
        // punch-through: alpha-tested, then treated as opaque
        for &k in bins[1] {
            let t = &self.tris[k as usize];
            t.spans(tx, ty, |y, x0, x1, mut z| {
                let r = y * TILE;
                for i in r + x0..r + x1 {
                    if z >= depth[i] {
                        let (x, y) = pos(i);
                        if self.shade(k, x, y, false)[0] >= self.pt_ref {
                            id[i] = k;
                            depth[i] = z;
                        }
                    }
                    z += t.z.0;
                }
            });
        }
        let marked = |k: u32| self.mats[self.tris[k as usize].mat as usize].isp & 1 != 0;
        let vol = self.volumes(bins[3], tx, ty);
        let mut col = [[0f32; 4]; N];
        for i in 0..N {
            let (x, y) = pos(i);
            col[i] = if id[i] == NONE { bg(x, y) } else { self.shade(id[i], x, y, marked(id[i]) && vol.cover(i, depth[i])) };
            if id[i] != NONE {
                col[i][0] = 1.0;
            }
        }
        if !bins[2].is_empty() {
            let mut acc2 = [[0f32; 4]; N];
            let vol = self.volumes(bins[4], tx, ty);
            if sort {
                // per-pixel fragment lists: (z, triangle, next)
                let mut frag: Vec<(f32, u32, u32)> = Vec::with_capacity(4096);
                let mut head = [NONE; N];
                for &k in bins[2] {
                    let t = &self.tris[k as usize];
                    t.spans(tx, ty, |y, x0, x1, mut z| {
                        let r = y * TILE;
                        for i in r + x0..r + x1 {
                            if z >= depth[i] {
                                frag.push((z, k, head[i]));
                                head[i] = frag.len() as u32 - 1;
                            }
                            z += t.z.0;
                        }
                    });
                }
                let mut list: Vec<(f32, u32)> = Vec::new();
                for i in 0..N {
                    list.clear();
                    let mut p = head[i];
                    while p != NONE {
                        let f = frag[p as usize];
                        list.push((f.0, f.1));
                        p = f.2;
                    }
                    // far to near; equal depths keep submission order
                    list.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                    let (x, y) = pos(i);
                    for &(z, k) in &list {
                        let s = self.shade(k, x, y, marked(k) && vol.cover(i, z));
                        blend(self.mats[self.tris[k as usize].mat as usize].tsp, s, &mut col[i], &mut acc2[i]);
                    }
                }
            } else {
                for &k in bins[2] {
                    let t = &self.tris[k as usize];
                    let m = &self.mats[t.mat as usize];
                    let (mode, zw) = (m.isp >> 29, m.isp >> 26 & 1 == 0);
                    t.spans(tx, ty, |y, x0, x1, mut z| {
                        let r = y * TILE;
                        for i in r + x0..r + x1 {
                            if pass(mode, z, depth[i]) {
                                let (x, y) = pos(i);
                                blend(m.tsp, self.shade(k, x, y, m.isp & 1 != 0 && vol.cover(i, z)), &mut col[i], &mut acc2[i]);
                                if zw {
                                    depth[i] = z;
                                }
                            }
                            z += t.z.0;
                        }
                    });
                }
            }
        }
        col.map(|c| {
            let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            b(c[0]) << 24 | b(c[1]) << 16 | b(c[2]) << 8 | b(c[3])
        })
    }
}

#[inline(always)]
fn pass(mode: u32, z: f32, d: f32) -> bool {
    match mode {
        0 => false,
        1 => z < d,
        2 => z == d,
        3 => z <= d,
        4 => z > d,
        5 => z != d,
        6 => z >= d,
        _ => true,
    }
}

fn blend(tsp: u32, src: [f32; 4], acc: &mut [f32; 4], acc2: &mut [f32; 4]) {
    let s = if tsp >> 25 & 1 != 0 { *acc2 } else { src };
    let d = if tsp >> 24 & 1 != 0 { *acc2 } else { *acc };
    let factor = |k: u32, other: &[f32; 4], i: usize| match k {
        0 => 0.0,
        1 => 1.0,
        2 => other[i],
        3 => 1.0 - other[i],
        4 => s[0],
        5 => 1.0 - s[0],
        6 => d[0],
        _ => 1.0 - d[0],
    };
    let out = std::array::from_fn(|i| {
        (s[i] * factor(tsp >> 29, &d, i) + d[i] * factor(tsp >> 26 & 7, &s, i)).min(1.0)
    });
    if tsp >> 24 & 1 != 0 {
        *acc2 = out;
    } else {
        *acc = out;
    }
}

/// Where and how a finished picture goes into video memory.
pub struct Target {
    w: usize,
    h: usize,
    hx: usize,
    vs: f32,
    sof: u32,
    to_tex: bool,
    ctl: u32,
    stride: u32,
    x0: usize,
    y0: usize,
}

/// Triangles per tile: opaque, punch-through, translucent, and the modifier
/// volumes for opaque and translucent surfaces.
type Bins = [Vec<Vec<u32>>; 5];

/// Everything needed to draw one picture without touching the machine.
struct Job {
    mats: Vec<Mat>,
    tris: Vec<Setup>,
    bins: Bins,
    vols: Vec<u32>,
    shadow: u32,
    fog: [u32; 128],
    /// width, height, tiles across, tiles down
    size: [usize; 4],
    density: u32,
    /// table fog, vertex fog, punch-through reference, clamp min, clamp max
    cols: [u32; 5],
    bg_z: f32,
    sort: bool,
}

impl Job {
    fn run(&self) -> Vec<u32> {
        let [w, h, tw, th] = self.size;
        let fd = self.density;
        let ctx = Ctx {
            mats: &self.mats,
            tris: &self.tris,
            fog: &self.fog,
            fog_density: (fd >> 8 & 255) as f32 / 128.0 * 2f32.powi(fd as u8 as i8 as i32),
            fog_col: argb(self.cols[0]),
            fog_vert: argb(self.cols[1]),
            pt_ref: (self.cols[2] & 255) as f32 / 255.0,
            clamp: (argb(self.cols[3]), argb(self.cols[4])),
            vols: &self.vols,
            shadow: if self.shadow >> 8 & 1 != 0 { (self.shadow & 255) as f32 / 256.0 } else { 1.0 },
        };
        // the background plane is always the last triangle
        let bg_tri = (self.tris.len() - 1) as u32;
        let bg = |x: f32, y: f32| {
            let mut c = ctx.shade(bg_tri, x, y, false);
            c[0] = 1.0;
            c
        };
        let next = AtomicUsize::new(0);
        let done: Mutex<Vec<(usize, [u32; TILE * TILE])>> = Mutex::new(Vec::with_capacity(tw * th));
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 13) - 1;
        std::thread::scope(|s| {
            let work = || {
                let mut mine = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= tw * th {
                        break;
                    }
                    let b = std::array::from_fn(|k| &self.bins[k][i][..]);
                    let (tx, ty) = ((i % tw * TILE) as i32, (i / tw * TILE) as i32);
                    mine.push((i, ctx.tile(b, &bg, self.bg_z, self.sort, tx, ty)));
                }
                done.lock().unwrap().extend(mine);
            };
            for _ in 1..threads {
                s.spawn(work);
            }
            work();
        });
        let mut img = vec![0u32; w * h];
        for (i, t) in done.into_inner().unwrap() {
            let (tx, ty) = (i % tw * TILE, i / tw * TILE);
            for y in 0..TILE.min(h - ty) {
                let n = TILE.min(w - tx);
                img[(ty + y) * w + tx..][..n].copy_from_slice(&t[y * TILE..][..n]);
            }
        }
        img
    }
}

// ---- frame ------------------------------------------------------------------------

impl Pvr {
    /// STARTRENDER: draw the scene at PARAM_BASE into the write framebuffer.
    pub fn render(&mut self) {
        let t0 = std::time::Instant::now();
        self.finish();
        self.renders += 1;
        let key = self.reg(0x20) & 0xFF_FFFF;
        let scene = self.scenes.remove(&key).unwrap_or_default();

        let sof = self.reg(0x60);
        let to_tex = sof >> 24 & 1 != 0;
        let scaler = self.reg(0xF4);
        let hx = if scaler >> 16 & 1 != 0 { 2 } else { 1 };
        let vs = (scaler & 0xFFFF).max(0x100) as f32 / 1024.0;
        let vs = if (0.99..1.01).contains(&vs) || to_tex { 1.0 } else { vs };
        let (cx, cy) = (self.reg(0x68), self.reg(0x6C));
        let (ow, oh) = ((cx >> 16 & 0x7FF) as usize + 1, (cy >> 16 & 0x3FF) as usize + 1);
        let tiles = self.reg(0x13C);
        let (gw, gh) = ((tiles & 63) as usize * 32 + 32, (tiles >> 16 & 15) as usize * 32 + 32);
        let w = (ow * hx).min(gw).max(1);
        let h = ((oh as f32 * vs).ceil() as usize).min(gh).max(1);

        let (mats, tris, bins, tw, th) = self.prepare(&scene, w, h);
        self.last_tris = tris.len();
        let mut fog = [0; 128];
        fog.copy_from_slice(&self.regs[0x80..0x100]);
        let job = Job {
            mats,
            tris,
            bins,
            // `cover` tracks 1024 volumes per picture
            vols: scene.vols[..scene.vols.len().min(1024)].to_vec(),
            shadow: self.reg(0x74),
            fog,
            size: [w, h, tw, th],
            density: self.reg(0xB8),
            cols: [0xB0, 0xB4, 0x11C, 0xC0, 0xBC].map(|r| self.reg(r)),
            bg_z: f32::from_bits(self.reg(0x88) & !15),
            sort: self.reg(0x98) & 1 == 0,
        };
        let out = Target {
            w,
            h,
            hx,
            vs,
            sof,
            to_tex,
            ctl: self.reg(0x48),
            stride: (self.reg(0x4C) & 0x1FF) * 8,
            x0: (cx & 0x7FF) as usize,
            y0: (cy & 0x3FF) as usize,
        };
        // the emulated CPU keeps running; `finish` collects the picture
        self.pending = Some((std::thread::spawn(move || job.run()), out));
        if to_tex {
            self.finish();
        }
        self.scenes.insert(key, scene);
        // rough GPU time: ~100 Mpixel/s plus per-triangle cost, so the
        // render-done interrupt lands well inside one frame
        self.render_cycles = (w * h) as u64 * 2 + self.last_tris as u64 * 30 + 20_000;
        self.render_ns += t0.elapsed().as_nanos();
    }

    /// Wait for the picture being drawn, if any, and store it in video memory.
    pub fn finish(&mut self) {
        if let Some((thread, out)) = self.pending.take() {
            if let Ok(img) = thread.join() {
                self.store(&img, &out);
            }
        }
    }

    /// Before scan-out: only wait when the unfinished picture is on screen.
    pub fn finish_if_shown(&mut self) {
        let Some((thread, out)) = &self.pending else { return };
        let sof = out.sof & 0x7F_FFFC;
        let shown = [0x50, 0x54].iter().any(|&r| (self.reg(r) & 0x7F_FFFC).abs_diff(sof) < 0x2000);
        if shown || thread.is_finished() {
            self.finish();
        }
    }

    fn prepare(&mut self, scene: &Scene, w: usize, h: usize) -> (Vec<Mat>, Vec<Setup>, Bins, usize, usize) {
        let (tw, th) = (w.div_ceil(TILE), h.div_ceil(TILE));
        let mut mats = Vec::with_capacity(scene.heads.len() + 1);
        for d in &scene.heads {
            mats.push(self.material(d.isp, d.tsp, d.tcw));
        }
        let cull = f32::from_bits(self.reg(0x78));
        let mut tris = Vec::new();
        let mut bins: Bins = std::array::from_fn(|_| vec![Vec::new(); tw * th]);
        for (b, l) in [(0, 0), (1, 4), (2, 2), (3, 1), (4, 3)] {
            for t in &scene.lists[l] {
                let (isp, clip) = if b < 3 {
                    let d = &scene.heads[t.head as usize];
                    (d.isp, d.clip)
                } else if (t.head as usize) < scene.vols.len().min(1024) {
                    (0, None)
                } else {
                    continue; // never finished
                };
                let Some(s) = setup(t, isp, clip, w as i32, h as i32, cull) else { continue };
                let k = tris.len() as u32;
                let q = s.bbox.map(|v| v as usize);
                for ty in q[1] / TILE..=(q[3] - 1) / TILE {
                    for tx in q[0] / TILE..=(q[2] - 1) / TILE {
                        bins[b][ty * tw + tx].push(k);
                    }
                }
                tris.push(s);
            }
        }
        let bg = self.background(&mut mats);
        tris.push(bg);
        self.gen += 1;
        (mats, tris, bins, tw, th)
    }

    fn material(&mut self, isp: u32, tsp: u32, tcw: u32) -> Mat {
        let mut tex = Vec::new();
        if isp >> 25 & 1 != 0 {
            let pal = matches!(tcw >> 27 & 7, 5 | 6);
            if tcw >> 31 != 0 && (pal || tcw >> 26 & 1 == 0) {
                let mut s = 8usize << (tsp >> 3 & 7);
                while s >= 1 {
                    tex.push(self.texture(tsp, tcw, Some(s)));
                    s /= 2;
                }
            } else {
                tex.push(self.texture(tsp, tcw, None));
            }
        }
        Mat { isp, tsp, tex }
    }

    /// The background plane's parameters live in video memory (ISP_BACKGND_T).
    fn background(&mut self, mats: &mut Vec<Mat>) -> Setup {
        let tag = self.reg(0x8C);
        let base = (self.reg(0x20) & 0xF0_0000) + ((tag >> 3 & 0x1F_FFFF) << 2);
        let rd = |p: &Pvr, i: u32| p.vram32(map32((base + i * 4) & 0x7F_FFFF));
        let (isp, tsp, tcw) = (rd(self, 0), rd(self, 1), rd(self, 2));
        let skip = (tag >> 24 & 7) + 3;
        let first = 3 + (tag & 7) * skip;
        let mut v = [Vtx::default(); 3];
        for (i, q) in v.iter_mut().enumerate() {
            let mut a = first + i as u32 * skip;
            let mut next = || {
                a += 1;
                rd(self, a - 1)
            };
            (q.x, q.y, q.z) = (f32::from_bits(next()), f32::from_bits(next()), f32::from_bits(next()));
            if isp >> 25 & 1 != 0 {
                if isp >> 22 & 1 != 0 {
                    let w = next();
                    (q.u, q.v) = (f32::from_bits(w & 0xFFFF_0000), f32::from_bits(w << 16));
                } else {
                    (q.u, q.v) = (f32::from_bits(next()), f32::from_bits(next()));
                }
            }
            q.col = argb(next());
            if isp >> 24 & 1 != 0 {
                q.ofs = argb(next());
            }
        }
        let mat = self.material(isp & !1, tsp, tcw);
        let head = mats.len() as u32;
        mats.push(mat);
        let flat = v[2].col;
        let t = Tri { v, head };
        // degenerate planes still supply a flat colour
        setup(&t, isp & !(3 << 27), None, i32::MAX, i32::MAX, 0.0).unwrap_or_else(|| {
            let mut attr = [Plane::default(); 10];
            for i in 0..4 {
                attr[2 + i].2 = flat[i];
            }
            mats[head as usize].tex.clear();
            mats[head as usize].tsp = 2 << 22 | 1 << 20;
            Setup { edges: [(0.0, 0.0, 0.0, 0.0); 3], org: (0.0, 0.0), z: Plane(0.0, 0.0, 1.0), attr, mat: head, bbox: [0; 4] }
        })
    }

    /// Scale and pack the finished picture into video memory.
    fn store(&mut self, img: &[u32], t: &Target) {
        let &Target { w, h, hx, vs, sof, to_tex, ctl, stride, x0, y0 } = t;
        let fmt = ctl & 7;
        let (ow, oh) = (w / hx, (h as f32 / vs) as usize);
        let bpp = [2, 2, 2, 2, 3, 4, 4, 4][fmt as usize];
        for y in y0..oh {
            let sy = ((y as f32 * vs) as usize).min(h - 1);
            let sy2 = if vs > 1.5 { (sy + 1).min(h - 1) } else { sy };
            let row = (sof & 0xFF_FFFC) + y as u32 * stride;
            for x in x0..ow {
                let mut c = img[sy * w + x * hx];
                if hx == 2 || sy2 != sy {
                    let o = img[sy2 * w + x * hx + hx - 1];
                    // per-byte average without overflow
                    c = (c & o) + ((c ^ o) >> 1 & 0x7F7F_7F7F);
                }
                let (r, g, b, a) = (c >> 16 & 255, c >> 8 & 255, c & 255, c >> 24);
                let at = row + x as u32 * bpp;
                let (v, size) = match fmt {
                    0 => (quant(0, c) | (ctl >> 8 & 0x80) << 8, 2),
                    1 => (quant(1, c), 2),
                    2 => ((a >> 4) << 12 | (r >> 4) << 8 | (g >> 4) << 4 | b >> 4, 2),
                    3 => (((a >= (ctl >> 16 & 255)) as u32) << 15 | quant(0, c), 2),
                    4 => (c & 0xFF_FFFF, 3),
                    _ => (c, 4),
                };
                if size == 3 {
                    for k in 0..3 {
                        let a = (at + k) & 0x7F_FFFF;
                        self.vram_write(if to_tex { a } else { map32(a) }, v >> (k * 8) & 255, 1);
                    }
                } else if to_tex {
                    self.vram_write(at, v, size);
                } else {
                    let at = at & 0x7F_FFFF;
                    self.vram_write(map32(at), v, size);
                    if size == 2 {
                        self.hi[at as usize >> 1] = 0xFF00_0000 | c & 0xFF_FFFF;
                    }
                }
            }
        }
    }
}
