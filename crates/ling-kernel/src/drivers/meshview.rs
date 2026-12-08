//! LingModeler's native viewport on LingOS: the host builtins its `p_native3d()`
//! path calls (`ling/src/runtime/mod.rs` + `gpuview.rs` + `glb.rs`, ported to
//! no_std into the app window surface):
//!
//! - `mesh3d_project(vx, vy, vz, m12, persp, f_or_s, cx, cy)` -> [px, py, pd, pcx, pcy, pcz, hash]
//! - `mesh3d_fill(fi, fs, fc, px, py, pcx, pcy, pcz, pd, fcol, fsel, base, flags, sel_col, red_col, o [, gpu])`
//!   -> [face_ids, depths, object_ids]; flags 1 cull, 2 x-ray, 4 edit-mode face tint, 8 object-selected tint.
//!   Painter's order + hard / anti-aliased polygon fill, or (gpu = 1) faces queued for the z-buffer batch.
//! - `gpu_raster_begin()` / `gpu_raster_end(x, y, w, h)`: one depth-buffered pass over the batch inside the
//!   rectangle and px_clip. On LingOS this is a CPU z-buffer split over the cores in row bands (`par`); a GPU
//!   rasterizer can be plugged in with [`set_gpu_backend`] (it falls back to the CPU when the hook says no).
//! - `gpu_raster_name()`: the rasterizer in use (LingModeler's Settings line when `gpu_name()` is empty).
//! - `glb_read(path)` / `glb_error()`: .glb / .gltf to ready object lists (world-space positions, triangles,
//!   one colour per triangle from the base-colour texture / vertex colours / factor, UVs).
//!
//! `px_lines` / `px_dots` live in lingapp.rs next to `px_line` / `px_rect`.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::lingrt::{boolean, list_from, list_items, mk_str, num, to_f64, to_string};

fn fl(args: &[u64], i: usize) -> Vec<f64> {
    match args.get(i) {
        Some(&v) => list_items(v).iter().map(|&x| to_f64(x)).map(|x| if x.is_nan() { 0.0 } else { x }).collect(),
        None => Vec::new(),
    }
}

/// A Ling number list read in place (no copy: the viewport hands over every vertex list each frame).
#[derive(Clone, Copy)]
struct Nl(&'static [u64]);
impl Nl {
    fn of(args: &[u64], i: usize) -> Nl {
        Nl(args.get(i).map(|&v| list_items(v)).unwrap_or(&[]))
    }
    #[inline(always)]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline(always)]
    fn at(&self, i: usize) -> f64 {
        let x = to_f64(self.0[i]);
        if x.is_nan() {
            0.0
        } else {
            x
        }
    }
}

fn arg(args: &[u64], i: usize, d: f64) -> f64 {
    args.get(i).map(|&v| to_f64(v)).unwrap_or(d)
}

pub fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    Some(match name {
        b"mesh3d_project" => project(args),
        b"mesh3d_fill" => fill(args),
        b"gpu_raster_begin" => {
            begin();
            boolean(true)
        },
        b"gpu_raster_end" => num(end(arg(args, 0, 0.0) as i32, arg(args, 1, 0.0) as i32, arg(args, 2, 0.0) as i32, arg(args, 3, 0.0) as i32) as f64),
        b"gpu_raster_name" => mk_str(&raster_name()),
        b"glb_read" => glb_read(args),
        b"glb_error" => mk_str(unsafe { &*(&raw const GLB_ERR) }),
        b"lmesh_bin_read" => lmesh_bin_read(args),
        _ => return None,
    })
}

// ── mesh3d_project ───────────────────────────────────────────────────────────

fn project(args: &[u64]) -> u64 {
    let (vx, vy, vz, m) = (Nl::of(args, 0), Nl::of(args, 1), Nl::of(args, 2), fl(args, 3));
    let n = vx.len().min(vy.len()).min(vz.len());
    if m.len() < 12 {
        return list_from(Vec::new());
    }
    let persp = arg(args, 4, 1.0) > 0.5;
    let fs = arg(args, 5, 500.0);
    let (cx, cy) = (arg(args, 6, 0.0), arg(args, 7, 0.0));
    let cap = || Vec::<u64>::with_capacity(n);
    let (mut px, mut py, mut pd, mut pcx, mut pcy, mut pcz) = (cap(), cap(), cap(), cap(), cap(), cap());
    let mut vh = n as f64 * 7919.0;
    for k in 0..n {
        let (x, y, z) = (vx.at(k), vy.at(k), vz.at(k));
        vh += (x * 1.31 + y * 2.17 + z * 3.07) * (((k % 13) + 1) as f64);
        let xc = m[0] * x + m[1] * y + m[2] * z + m[3];
        let yc = m[4] * x + m[5] * y + m[6] * z + m[7];
        let zc = m[8] * x + m[9] * y + m[10] * z + m[11];
        let d = -zc;
        if persp {
            let dd = d.max(0.0001);
            px.push(num(cx + xc * fs / dd));
            py.push(num(cy - yc * fs / dd));
        } else {
            px.push(num(cx + xc * fs));
            py.push(num(cy - yc * fs));
        }
        pd.push(num(d));
        pcx.push(num(xc));
        pcy.push(num(yc));
        pcz.push(num(zc));
    }
    list_from(vec![list_from(px), list_from(py), list_from(pd), list_from(pcx), list_from(pcy), list_from(pcz), num(vh)])
}

// ── mesh3d_fill ──────────────────────────────────────────────────────────────

#[inline]
fn unpack(c: u32) -> (u32, u32, u32) {
    ((c >> 16) & 255, (c >> 8) & 255, c & 255)
}
#[inline]
fn pack(r: f64, g: f64, b: f64) -> u32 {
    ((r.clamp(0.0, 255.0) as u32) << 16) | ((g.clamp(0.0, 255.0) as u32) << 8) | (b.clamp(0.0, 255.0) as u32)
}
fn tint(c: u32, k: f64) -> u32 {
    let (r, g, b) = unpack(c);
    pack((r as f64 * k).min(255.0), (g as f64 * k).min(255.0), (b as f64 * k).min(255.0))
}
fn mix(a: u32, b: u32, t: f64) -> u32 {
    let (ar, ag, ab) = unpack(a);
    let (br, bg, bb) = unpack(b);
    pack(ar as f64 + (br as f64 - ar as f64) * t, ag as f64 + (bg as f64 - ag as f64) * t, ab as f64 + (bb as f64 - ab as f64) * t)
}

fn fill(args: &[u64]) -> u64 {
    let (fi, fs, fc) = (Nl::of(args, 0), Nl::of(args, 1), Nl::of(args, 2));
    let (px, py) = (Nl::of(args, 3), Nl::of(args, 4));
    let (pcx, pcy, pcz, pd) = (Nl::of(args, 5), Nl::of(args, 6), Nl::of(args, 7), Nl::of(args, 8));
    let (fcol, fsel) = (Nl::of(args, 9), Nl::of(args, 10));
    let base = arg(args, 11, 0.0) as u32;
    let flags = arg(args, 12, 0.0) as u32;
    let (sel_col, red_col) = (arg(args, 13, 0.0) as u32, arg(args, 14, 0.0) as u32);
    let oid = arg(args, 15, 0.0);
    let gpu_mode = arg(args, 16, 0.0) > 0.5;
    let (cull, xray, edit, osel) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0, flags & 8 != 0);
    // drawable faces (every corner in front of the near plane, a usable normal, not culled) with their
    // average depth and camera-space normal (turned toward the camera); culling before the sort keeps it small
    let nf = fc.len().min(fs.len());
    let mut faces: Vec<(usize, f64, [f64; 3], bool)> = Vec::with_capacity(nf);
    for f in 0..nf {
        let (s, c) = (fs.at(f) as usize, fc.at(f) as usize);
        if c < 3 || s + c > fi.len() {
            continue;
        }
        let mut z = 0.0;
        let mut ok = true;
        for k in 0..c {
            let v = fi.at(s + k) as usize;
            if v >= pd.len() || v >= px.len() || v >= py.len() || v >= pcx.len() || v >= pcy.len() || v >= pcz.len() || pd.at(v) < 0.05 {
                ok = false;
                break;
            }
            z += pd.at(v);
        }
        if !ok {
            continue;
        }
        let (mut nx, mut ny, mut nz) = (0.0f64, 0.0f64, 0.0f64);
        for k in 0..c {
            let va = fi.at(s + k) as usize;
            let vb = fi.at(s + (k + 1) % c) as usize;
            let (ax, ay, az) = (pcx.at(va), pcy.at(va), pcz.at(va));
            let (bx, by, bz) = (pcx.at(vb), pcy.at(vb), pcz.at(vb));
            nx += (ay - by) * (az + bz);
            ny += (az - bz) * (ax + bx);
            nz += (ax - bx) * (ay + by);
        }
        let nl = libm::sqrt(nx * nx + ny * ny + nz * nz);
        if nl <= 1e-9 {
            continue;
        }
        let (mut nx, mut ny, mut nz) = (nx / nl, ny / nl, nz / nl);
        let a0 = fi.at(s) as usize;
        let facing = nx * pcx.at(a0) + ny * pcy.at(a0) + nz * pcz.at(a0) < 0.0;
        if !facing {
            if cull {
                continue;
            }
            nx = -nx;
            ny = -ny;
            nz = -nz;
        }
        faces.push((f, z / c as f64, [nx, ny, nz], facing));
    }
    // far to near (the pick lists rely on it; in the z-buffer batch it decides exact depth ties)
    faces.sort_unstable_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(core::cmp::Ordering::Equal));
    let clip = crate::lingapp::surface_clip();
    let mut out_f: Vec<u64> = Vec::with_capacity(faces.len());
    let mut out_z: Vec<u64> = Vec::with_capacity(faces.len());
    let mut out_o: Vec<u64> = Vec::with_capacity(faces.len());
    let mut pts: Vec<[f32; 2]> = Vec::with_capacity(16);
    let mut zs: Vec<f32> = Vec::with_capacity(16);
    let mut tmp: Vec<[f32; 2]> = Vec::with_capacity(16);
    let mut scratch = FillScratch::default();
    let batch = unsafe { &mut *(&raw mut BATCH) };
    for &(f, z, [nx, ny, nz], facing) in &faces {
        let (s, c) = (fs.at(f) as usize, fc.at(f) as usize);
        let mut col = base;
        if f < fcol.len() && fcol.at(f) >= 0.0 {
            col = fcol.at(f) as u32;
        }
        let l = nx * 0.35 + ny * 0.5 + nz * 0.8;
        let inten = 0.32 + 0.68 * l.max(0.0) + 0.08 * (-ny).max(0.0);
        col = tint(col, inten.min(1.35));
        if edit && f < fsel.len() && fsel.at(f) > 0.5 {
            col = mix(col, sel_col, 0.45);
        } else if osel {
            col = mix(col, sel_col, 0.08);
        }
        if !facing {
            col = mix(col, red_col, 0.25);
        }
        pts.clear();
        for k in 0..c {
            let v = fi.at(s + k) as usize;
            pts.push([px.at(v) as f32, py.at(v) as f32]);
        }
        if gpu_mode {
            // z-buffer batch: no sorting, painting or clipping here
            zs.clear();
            for k in 0..c {
                zs.push((1.0 / pd.at(fi.at(s + k) as usize)) as f32);
            }
            batch.push_poly(&pts, &zs, col);
            out_f.push(num(f as f64));
            out_z.push(num(z));
            out_o.push(num(oid));
            continue;
        }
        let Some((buf, w, h)) = crate::lingapp::surface() else { break };
        pts.push(pts[0]);
        let (x0, y0, x1, y1) = (clip[0] as f32, clip[1] as f32, clip[2] as f32, clip[3] as f32);
        let (mut lo_x, mut lo_y, mut hi_x, mut hi_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &pts {
            lo_x = lo_x.min(p[0]);
            hi_x = hi_x.max(p[0]);
            lo_y = lo_y.min(p[1]);
            hi_y = hi_y.max(p[1]);
        }
        if hi_x < x0 || lo_x > x1 || hi_y < y0 || lo_y > y1 {
            continue;
        }
        if lo_x < x0 || hi_x > x1 || lo_y < y0 || hi_y > y1 {
            // Sutherland-Hodgman against the clip rectangle
            for (axis, edge, sign) in [(0usize, x0, 1.0f32), (0, x1, -1.0), (1, y0, 1.0), (1, y1, -1.0)] {
                core::mem::swap(&mut tmp, &mut pts);
                pts.clear();
                let n = tmp.len();
                for i in 0..n {
                    let (a, b) = (tmp[i], tmp[(i + 1) % n]);
                    let (da, db) = (sign * (a[axis] - edge), sign * (b[axis] - edge));
                    if da >= 0.0 {
                        pts.push(a);
                    }
                    if (da >= 0.0) != (db >= 0.0) {
                        let t = da / (da - db);
                        pts.push([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
                    }
                }
                if pts.len() < 3 {
                    break;
                }
            }
            if pts.len() < 3 {
                continue;
            }
            let p0 = pts[0];
            pts.push(p0);
        }
        let (color, add) = if xray { (tint(col, 0.45), true) } else { (col, false) };
        // tiny faces: a hard-edged fill tiles without seams (anti-aliased edges of neighbours let the
        // background show through as a dark net)
        let (mut bx0, mut by0, mut bx1, mut by1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &pts {
            bx0 = bx0.min(p[0]);
            bx1 = bx1.max(p[0]);
            by0 = by0.min(p[1]);
            by1 = by1.max(p[1]);
        }
        if !xray && (bx1 - bx0).max(by1 - by0) < 14.0 {
            fill_contour(buf, w, h, color, add, &pts, &mut scratch);
        } else {
            fill_contour_aa(buf, w, h, color, add, &pts, &mut scratch);
        }
        out_f.push(num(f as f64));
        out_z.push(num(z));
        out_o.push(num(oid));
    }
    list_from(vec![list_from(out_f), list_from(out_z), list_from(out_o)])
}

// ── polygon fills (host gfx::raster::fill_contours / fill_contours_aa, one contour) ──

#[derive(Clone, Copy)]
struct Edge {
    y_lo: f32,
    y_hi: f32,
    x_at_lo: f32,
    dxdy: f32,
    dir: i32,
}

#[derive(Default)]
struct FillScratch {
    edges: Vec<Edge>,
    xs: Vec<(f32, i32)>,
    cov: Vec<f32>,
    active: Vec<usize>,
}

#[inline]
fn add_sat(dst: u32, src: u32) -> u32 {
    let r = (((dst >> 16) & 0xFF) + ((src >> 16) & 0xFF)).min(255);
    let g = (((dst >> 8) & 0xFF) + ((src >> 8) & 0xFF)).min(255);
    let b = ((dst & 0xFF) + (src & 0xFF)).min(255);
    (r << 16) | (g << 8) | b
}

#[inline]
fn blend_value(dst: u32, color: u32, cov: f32, additive: bool) -> Option<u32> {
    if !(cov > 0.0) {
        return None;
    }
    let a = if cov >= 1.0 { 256 } else { (cov * 256.0) as u32 };
    if a == 0 {
        return None;
    }
    let dst = dst & 0x00FF_FFFF;
    let color = color & 0x00FF_FFFF;
    Some(if additive {
        let src = ((((color & 0x00FF_00FF) * a) >> 8) & 0x00FF_00FF) | ((((color & 0x0000_FF00) * a) >> 8) & 0x0000_FF00);
        add_sat(dst, src)
    } else {
        let ia = 256 - a;
        let rb = (((color & 0x00FF_00FF) * a + (dst & 0x00FF_00FF) * ia) >> 8) & 0x00FF_00FF;
        let g = (((color & 0x0000_FF00) * a + (dst & 0x0000_FF00) * ia) >> 8) & 0x0000_FF00;
        rb | g
    })
}

#[inline]
fn blend_pixel(buf: &mut [u32], w: usize, h: usize, x: i32, y: i32, color: u32, cov: f32, additive: bool) {
    if x < 0 || y < 0 || x as usize >= w || y as usize >= h {
        return;
    }
    let i = y as usize * w + x as usize;
    if let Some(v) = blend_value(buf[i], color, cov, additive) {
        buf[i] = v;
    }
}

/// Edges of a closed polyline; returns (ymin, ymax, xmin, xmax).
fn build_edges(pl: &[[f32; 2]], edges: &mut Vec<Edge>) -> (f32, f32, f32, f32) {
    edges.clear();
    let (mut ymin, mut ymax, mut xmin, mut xmax) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
    for seg in pl.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        if !a[0].is_finite() || !a[1].is_finite() || !b[0].is_finite() || !b[1].is_finite() {
            continue;
        }
        xmin = xmin.min(a[0]).min(b[0]);
        xmax = xmax.max(a[0]).max(b[0]);
        ymin = ymin.min(a[1]).min(b[1]);
        ymax = ymax.max(a[1]).max(b[1]);
        if libm::fabsf(a[1] - b[1]) < 1e-9 {
            continue;
        }
        let dir = if b[1] > a[1] { 1 } else { -1 };
        let (lo, hi) = if a[1] < b[1] { (a, b) } else { (b, a) };
        let dxdy = (hi[0] - lo[0]) / (hi[1] - lo[1]);
        edges.push(Edge { y_lo: lo[1], y_hi: hi[1], x_at_lo: lo[0], dxdy, dir });
    }
    (ymin, ymax, xmin, xmax)
}

fn sort_xs(xs: &mut [(f32, i32)]) {
    // a handful of crossings: insertion sort (stable, no allocation)
    for i in 1..xs.len() {
        let mut j = i;
        while j > 0 && xs[j - 1].0 > xs[j].0 {
            xs.swap(j - 1, j);
            j -= 1;
        }
    }
}

fn fill_contour(buf: &mut [u32], w: usize, h: usize, color: u32, additive: bool, pl: &[[f32; 2]], sc: &mut FillScratch) {
    if w == 0 || h == 0 {
        return;
    }
    let (ymin, ymax, _, _) = build_edges(pl, &mut sc.edges);
    if sc.edges.is_empty() {
        return;
    }
    let y_start = libm::floorf(ymin).max(0.0) as i32;
    let y_end = libm::ceilf(ymax).min(h as f32) as i32;
    for py in y_start..y_end {
        let sy = py as f32 + 0.5;
        sc.xs.clear();
        for e in &sc.edges {
            if sy >= e.y_lo && sy < e.y_hi {
                sc.xs.push((e.x_at_lo + (sy - e.y_lo) * e.dxdy, e.dir));
            }
        }
        if sc.xs.len() < 2 {
            continue;
        }
        sort_xs(&mut sc.xs);
        let mut wind = 0;
        for i in 0..sc.xs.len() - 1 {
            wind += sc.xs[i].1;
            if wind != 0 {
                let xa = libm::roundf(sc.xs[i].0).max(0.0) as i32;
                let xb = (libm::roundf(sc.xs[i + 1].0) as i32).min(w as i32);
                for px in xa..xb {
                    blend_pixel(buf, w, h, px, py, color, 1.0, additive);
                }
            }
        }
    }
}

#[inline]
fn add_span(cov: &mut [f32], x0: i32, xa: f32, xb: f32, weight: f32) {
    if xb <= xa {
        return;
    }
    let n = cov.len() as f32;
    let xa = (xa - x0 as f32).max(0.0);
    let xb = (xb - x0 as f32).min(n);
    if xb <= xa {
        return;
    }
    let ia = libm::floorf(xa) as usize;
    let ib = (libm::ceilf(xb) as usize).min(cov.len());
    if ia >= cov.len() {
        return;
    }
    if ib - ia == 1 {
        cov[ia] += (xb - xa) * weight;
        return;
    }
    cov[ia] += ((ia + 1) as f32 - xa) * weight;
    for c in cov.iter_mut().take(ib.saturating_sub(1)).skip(ia + 1) {
        *c += weight;
    }
    let last = ib - 1;
    if last > ia {
        cov[last] += (xb - last as f32) * weight;
    }
}

fn fill_contour_aa(buf: &mut [u32], w: usize, h: usize, color: u32, additive: bool, pl: &[[f32; 2]], sc: &mut FillScratch) {
    if w == 0 || h == 0 {
        return;
    }
    let (ymin, ymax, xmin, xmax) = build_edges(pl, &mut sc.edges);
    if sc.edges.is_empty() {
        return;
    }
    let y_start = libm::floorf(ymin).max(0.0) as i32;
    let y_end = libm::ceilf(ymax).min(h as f32) as i32;
    let x_start = libm::floorf(xmin).max(0.0) as i32;
    let x_end = libm::ceilf(xmax).min(w as f32) as i32;
    if x_end <= x_start || y_end <= y_start {
        return;
    }
    let row_w = (x_end - x_start) as usize;
    const SS: usize = 4;
    let sub_w = 1.0 / SS as f32;
    sc.cov.clear();
    sc.cov.resize(row_w, 0.0);
    sc.edges.sort_by(|a, b| a.y_lo.partial_cmp(&b.y_lo).unwrap_or(core::cmp::Ordering::Equal));
    sc.active.clear();
    let mut next = 0usize;
    for py in y_start..y_end {
        for c in sc.cov.iter_mut() {
            *c = 0.0;
        }
        for s in 0..SS {
            let sy = py as f32 + (s as f32 + 0.5) * sub_w;
            while next < sc.edges.len() && sc.edges[next].y_lo <= sy {
                sc.active.push(next);
                next += 1;
            }
            let edges = &sc.edges;
            sc.active.retain(|&i| sy < edges[i].y_hi);
            sc.xs.clear();
            for &i in &sc.active {
                let e = &sc.edges[i];
                if sy >= e.y_lo {
                    sc.xs.push((e.x_at_lo + (sy - e.y_lo) * e.dxdy, e.dir));
                }
            }
            if sc.xs.len() < 2 {
                continue;
            }
            sort_xs(&mut sc.xs);
            let mut wind = 0;
            for i in 0..sc.xs.len() - 1 {
                wind += sc.xs[i].1;
                if wind != 0 {
                    add_span(&mut sc.cov, x_start, sc.xs[i].0, sc.xs[i + 1].0, sub_w);
                }
            }
        }
        for (i, c) in sc.cov.iter().enumerate() {
            if *c > 0.0 {
                blend_pixel(buf, w, h, x_start + i as i32, py, color, *c, additive);
            }
        }
    }
}

// ── the z-buffer batch (gpu_raster_*) ────────────────────────────────────────

struct Batch {
    /// per triangle 3 x (screen x, screen y, 1/depth)
    tris: Vec<f32>,
    colors: Vec<u32>,
}

impl Batch {
    /// fan-triangulate one polygon: screen points + 1/depth per corner, one flat colour
    fn push_poly(&mut self, pts: &[[f32; 2]], zs: &[f32], color: u32) {
        if pts.len() < 3 || zs.len() < pts.len() {
            return;
        }
        for i in 1..pts.len() - 1 {
            for &k in &[0usize, i, i + 1] {
                self.tris.push(pts[k][0]);
                self.tris.push(pts[k][1]);
                self.tris.push(zs[k]);
            }
            self.colors.push(color);
        }
    }
}

static mut BATCH: Batch = Batch { tris: Vec::new(), colors: Vec::new() };
static mut DEPTH: Vec<f32> = Vec::new();
static mut SETUP: Vec<Setup> = Vec::new();
static mut BIN_START: Vec<u32> = Vec::new();
static mut BIN_IDX: Vec<u32> = Vec::new();
/// microseconds the last gpu_raster_end took (perf readout)
pub static mut LAST_US: u64 = 0;

/// A plugged-in GPU rasterizer: (x0, y0, width, height, tris, colors, out) with the host ling-gpu
/// `RasterScene` meaning; writes `0xFF000000 | rgb` per covered pixel and 0 elsewhere into `out`
/// (width * height). Returns false to let the CPU z-buffer draw this frame instead.
pub type GpuRaster = fn(f32, f32, usize, usize, &[f32], &[u32], &mut [u32]) -> bool;
static mut GPU: Option<(&'static str, GpuRaster)> = None;
static mut GPU_OUT: Vec<u32> = Vec::new();

/// For a GPU driver: route gpu_raster_end through `f` (None = back to the CPU z-buffer).
#[allow(dead_code)]
pub fn set_gpu_backend(b: Option<(&'static str, GpuRaster)>) {
    unsafe { GPU = b };
}

pub fn raster_name() -> String {
    match unsafe { GPU } {
        Some((n, _)) => String::from(n),
        None => {
            let c = crate::par::cores();
            if c > 1 {
                format!("LingOS z-buffer (CPU, {c} cores)")
            } else {
                String::from("LingOS z-buffer (CPU)")
            }
        },
    }
}

pub fn begin() {
    let b = unsafe { &mut *(&raw mut BATCH) };
    b.tris.clear();
    b.colors.clear();
}

#[derive(Clone, Copy)]
struct Setup {
    // corners relative to the target's top-left
    ax: f32,
    ay: f32,
    az: f32,
    bx: f32,
    by: f32,
    bz: f32,
    cx: f32,
    cy: f32,
    cz: f32,
    inv: f32,
    x0: i32,
    x1: i32,
    y0: i32,
    y1: i32,
    color: u32,
}

/// Rasterise the batch inside (x, y, w, h) ∩ px_clip ∩ window; returns the triangle count.
pub fn end(x: i32, y: i32, w: i32, h: i32) -> usize {
    let t0 = crate::arch::timer::now_us();
    let n = end_inner(x, y, w, h);
    unsafe { LAST_US = crate::arch::timer::now_us().saturating_sub(t0) };
    n
}

fn end_inner(x: i32, y: i32, w: i32, h: i32) -> usize {
    let clip = crate::lingapp::surface_clip();
    let Some((buf, bw, bh)) = crate::lingapp::surface() else { return 0 };
    let x0 = x.max(0).max(clip[0]);
    let y0 = y.max(0).max(clip[1]);
    let x1 = (x + w).min(bw as i32).min(clip[2]);
    let y1 = (y + h).min(bh as i32).min(clip[3]);
    let batch = unsafe { &*(&raw const BATCH) };
    let nt = batch.colors.len().min(batch.tris.len() / 9);
    if x1 <= x0 || y1 <= y0 || nt == 0 {
        return 0;
    }
    let (rw, rh) = ((x1 - x0) as usize, (y1 - y0) as usize);
    if let Some((_, f)) = unsafe { GPU } {
        let out = unsafe { &mut *(&raw mut GPU_OUT) };
        out.clear();
        out.resize(rw * rh, 0);
        if f(x0 as f32, y0 as f32, rw, rh, &batch.tris[..nt * 9], &batch.colors[..nt], out) {
            for ry in 0..rh {
                let row = &out[ry * rw..(ry + 1) * rw];
                let d0 = (y0 as usize + ry) * bw + x0 as usize;
                for (d, &s) in buf[d0..d0 + rw].iter_mut().zip(row.iter()) {
                    if s != 0 {
                        *d = s & 0x00FF_FFFF;
                    }
                }
            }
            return nt;
        }
    }
    // triangle setup (on this core: the jobs below must not allocate)
    let setup = unsafe { &mut *(&raw mut SETUP) };
    setup.clear();
    let (fx0, fy0) = (x0 as f32, y0 as f32);
    for t in 0..nt {
        let p = &batch.tris[t * 9..t * 9 + 9];
        let (ax, ay, az) = (p[0] - fx0, p[1] - fy0, p[2]);
        let (bx, by, bz) = (p[3] - fx0, p[4] - fy0, p[5]);
        let (cx, cy, cz) = (p[6] - fx0, p[7] - fy0, p[8]);
        if !(ax.is_finite() && ay.is_finite() && bx.is_finite() && by.is_finite() && cx.is_finite() && cy.is_finite()) {
            continue;
        }
        let area = (bx - ax) * (cy - ay) - (cx - ax) * (by - ay);
        if libm::fabsf(area) < 1e-12 {
            continue;
        }
        let tx0 = libm::floorf(ax.min(bx).min(cx) - 0.5).max(0.0) as i32;
        let ty0 = libm::floorf(ay.min(by).min(cy) - 0.5).max(0.0) as i32;
        let tx1 = libm::ceilf(ax.max(bx).max(cx) - 0.5).min(rw as f32 - 1.0).max(-1.0) as i32;
        let ty1 = libm::ceilf(ay.max(by).max(cy) - 0.5).min(rh as f32 - 1.0).max(-1.0) as i32;
        if tx1 < tx0 || ty1 < ty0 || tx0 >= rw as i32 || ty0 >= rh as i32 {
            continue;
        }
        setup.push(Setup { ax, ay, az, bx, by, bz, cx, cy, cz, inv: 1.0 / area, x0: tx0, x1: tx1, y0: ty0, y1: ty1, color: batch.colors[t] & 0x00FF_FFFF });
    }
    // bands of rows, each with the triangles that reach it (in batch order: a later one wins a tie)
    let (chunks, per) = crate::par::row_chunks(rh, 16);
    let starts = unsafe { &mut *(&raw mut BIN_START) };
    let idx = unsafe { &mut *(&raw mut BIN_IDX) };
    starts.clear();
    starts.resize(chunks + 1, 0);
    for s in setup.iter() {
        let (b0, b1) = (s.y0 as usize / per, (s.y1 as usize / per).min(chunks - 1));
        for b in b0..=b1 {
            starts[b + 1] += 1;
        }
    }
    for b in 0..chunks {
        starts[b + 1] += starts[b];
    }
    idx.clear();
    idx.resize(starts[chunks] as usize, 0);
    {
        let mut fillp: Vec<u32> = starts[..chunks].to_vec();
        for (t, s) in setup.iter().enumerate() {
            let (b0, b1) = (s.y0 as usize / per, (s.y1 as usize / per).min(chunks - 1));
            for b in b0..=b1 {
                idx[fillp[b] as usize] = t as u32;
                fillp[b] += 1;
            }
        }
    }
    let depth = unsafe { &mut *(&raw mut DEPTH) };
    if depth.len() < rw * rh {
        depth.resize(rw * rh, 0.0);
    }
    let dp = crate::par::Shared(depth.as_mut_ptr());
    let bp = crate::par::Shared(buf.as_mut_ptr());
    let blen = buf.len();
    let (setup, starts, idx) = (&*setup, &*starts, &*idx);
    let (ox, oy) = (x0 as usize, y0 as usize);
    crate::par::for_each(chunks, &|c: usize| {
        let r0 = c * per;
        let r1 = ((c + 1) * per).min(rh);
        if r0 >= r1 {
            return;
        }
        let depth = unsafe { core::slice::from_raw_parts_mut(dp.get().add(r0 * rw), (r1 - r0) * rw) };
        depth.fill(0.0);
        let buf = unsafe { core::slice::from_raw_parts_mut(bp.get(), blen) };
        for &ti in &idx[starts[c] as usize..starts[c + 1] as usize] {
            let s = &setup[ti as usize];
            raster_tri(s, r0 as i32, r1 as i32, rw, depth, buf, bw, ox, oy);
        }
    });
    nt
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn raster_tri(s: &Setup, r0: i32, r1: i32, rw: usize, depth: &mut [f32], buf: &mut [u32], bw: usize, ox: usize, oy: usize) {
    let ya = s.y0.max(r0);
    let yb = s.y1.min(r1 - 1);
    if yb < ya {
        return;
    }
    let inv = s.inv;
    // barycentrics are linear in px: w(px) = w(0) + px * dw
    let dw0 = (s.by - s.cy) * inv;
    let dw1 = (s.cy - s.ay) * inv;
    const EPS: f32 = -1e-4;
    for y in ya..=yb {
        let py = y as f32 + 0.5;
        let px0 = s.x0 as f32 + 0.5;
        let w0s = ((s.bx - px0) * (s.cy - py) - (s.cx - px0) * (s.by - py)) * inv;
        let w1s = ((s.cx - px0) * (s.ay - py) - (s.ax - px0) * (s.cy - py)) * inv;
        let w2s = 1.0 - w0s - w1s;
        let dw2 = -(dw0 + dw1);
        // the row's span from the three edge constraints w(k) = ws + k * dw >= EPS
        let (mut klo, mut khi) = (0.0f32, (s.x1 - s.x0) as f32);
        let mut empty = false;
        for (ws, d) in [(w0s, dw0), (w1s, dw1), (w2s, dw2)] {
            if d > 1e-12 {
                klo = klo.max((EPS - ws) / d);
            } else if d < -1e-12 {
                khi = khi.min((EPS - ws) / d);
            } else if ws < EPS {
                empty = true;
            }
        }
        if empty || !(khi >= klo) {
            continue;
        }
        // one pixel of slack each side; the exact test below decides
        let ka = (libm::floorf(klo) as i32 - 1).max(0);
        let kb = (libm::ceilf(khi) as i32 + 1).min(s.x1 - s.x0);
        // the band's depth slice starts at row r0
        let drow = (y - r0) as usize * rw;
        let brow = (oy + y as usize) * bw + ox;
        for k in ka..=kb {
            let kf = k as f32;
            let w0 = w0s + kf * dw0;
            let w1 = w1s + kf * dw1;
            let w2 = 1.0 - w0 - w1;
            if w0 < EPS || w1 < EPS || w2 < EPS {
                continue;
            }
            let z = w0 * s.az + w1 * s.bz + w2 * s.cz;
            if !(z > 0.0) {
                continue;
            }
            let x = (s.x0 + k) as usize;
            let di = drow + x;
            if z >= depth[di] {
                depth[di] = z;
                buf[brow + x] = s.color;
            }
        }
    }
}

// ── lmesh_bin_read ───────────────────────────────────────────────────────────

/// lmesh_bin_read(path) -> [height, vx, vy, vz, tri_indices, tri_rgb], or [] when the file is not a binary
/// .lmesh ("LMSH", height f32, triangle count, then 39-byte triangles: 3 x xyz f32 + rgb). Corners with the
/// same position bits are welded (host runtime/mod.rs).
fn lmesh_bin_read(args: &[u64]) -> u64 {
    let path = args.first().map(|&v| to_string(v)).unwrap_or_default().replace('\\', "/");
    let b = crate::vfs::read(&path).unwrap_or_default();
    if b.len() < 16 || &b[0..4] != b"LMSH" {
        return list_from(Vec::new());
    }
    let rd = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let ntri = (rd(12) as usize).min((b.len() - 16) / 39);
    let height = f32::from_bits(rd(8));
    let mut map: alloc::collections::BTreeMap<[u32; 3], usize> = alloc::collections::BTreeMap::new();
    let (mut vx, mut vy, mut vz) = (Vec::new(), Vec::new(), Vec::new());
    let (mut idx, mut rgb) = (Vec::with_capacity(ntri * 3), Vec::with_capacity(ntri));
    for t in 0..ntri {
        let o = 16 + t * 39;
        for c in 0..3 {
            let k = [rd(o + c * 12), rd(o + c * 12 + 4), rd(o + c * 12 + 8)];
            let n = map.len();
            let i = *map.entry(k).or_insert_with(|| {
                vx.push(num(f32::from_bits(k[0]) as f64));
                vy.push(num(f32::from_bits(k[1]) as f64));
                vz.push(num(f32::from_bits(k[2]) as f64));
                n
            });
            idx.push(num(i as f64));
        }
        rgb.push(num(b[o + 36] as f64 * 65536.0 + b[o + 37] as f64 * 256.0 + b[o + 38] as f64));
    }
    list_from(vec![num(height as f64), list_from(vx), list_from(vy), list_from(vz), list_from(idx), list_from(rgb)])
}

// ── glb_read / glb_error ─────────────────────────────────────────────────────

static mut GLB_ERR: String = String::new();

fn glb_read(args: &[u64]) -> u64 {
    let path = args.first().map(|&v| to_string(v)).unwrap_or_default().replace('\\', "/");
    match glb::read(&path) {
        Ok(objs) => {
            let mut res = Vec::with_capacity(objs.len());
            for o in objs {
                let nf = o.fcol.len();
                let f32s = |v: &[f32]| list_from(v.iter().map(|&x| num(x as f64)).collect());
                res.push(list_from(vec![
                    mk_str(&o.name),
                    f32s(&o.vx),
                    f32s(&o.vy),
                    f32s(&o.vz),
                    list_from(o.fi.iter().map(|&x| num(x as f64)).collect()),
                    list_from((0..nf).map(|i| num((i * 3) as f64)).collect()),
                    list_from((0..nf).map(|_| num(3.0)).collect()),
                    list_from(o.fcol.iter().map(|&x| num(x as f64)).collect()),
                    f32s(&o.uv),
                ]));
            }
            list_from(res)
        },
        Err(e) => {
            unsafe { *(&raw mut GLB_ERR) = e };
            list_from(Vec::new())
        },
    }
}

mod glb {
    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;
    use base64::Engine as _;
    use serde_json::Value as J;

    pub struct Obj {
        pub name: String,
        pub vx: Vec<f32>,
        pub vy: Vec<f32>,
        pub vz: Vec<f32>,
        pub fi: Vec<u32>,
        pub fcol: Vec<u32>,
        pub uv: Vec<f32>,
    }

    type M4 = [f64; 16]; // column-major, as in glTF

    fn ident() -> M4 {
        let mut m = [0.0; 16];
        m[0] = 1.0;
        m[5] = 1.0;
        m[10] = 1.0;
        m[15] = 1.0;
        m
    }
    fn mul(a: &M4, b: &M4) -> M4 {
        let mut r = [0.0; 16];
        for c in 0..4 {
            for row in 0..4 {
                let mut s = 0.0;
                for k in 0..4 {
                    s += a[k * 4 + row] * b[c * 4 + k];
                }
                r[c * 4 + row] = s;
            }
        }
        r
    }
    fn node_matrix(n: &J) -> M4 {
        if let Some(a) = n["matrix"].as_array() {
            if a.len() == 16 {
                let mut m = [0.0; 16];
                for (i, v) in a.iter().enumerate() {
                    m[i] = v.as_f64().unwrap_or(0.0);
                }
                return m;
            }
        }
        let arr = |k: &str, d: &[f64]| -> Vec<f64> {
            match n[k].as_array() {
                Some(a) if a.len() == d.len() => a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect(),
                _ => d.to_vec(),
            }
        };
        let t = arr("translation", &[0.0, 0.0, 0.0]);
        let r = arr("rotation", &[0.0, 0.0, 0.0, 1.0]);
        let s = arr("scale", &[1.0, 1.0, 1.0]);
        let (x, y, z, w) = (r[0], r[1], r[2], r[3]);
        let rot = [
            [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y + z * w), 2.0 * (x * z - y * w)],
            [2.0 * (x * y - z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z + x * w)],
            [2.0 * (x * z + y * w), 2.0 * (y * z - x * w), 1.0 - 2.0 * (x * x + y * y)],
        ];
        let mut m = ident();
        for c in 0..3 {
            for row in 0..3 {
                m[c * 4 + row] = rot[c][row] * s[c];
            }
        }
        m[12] = t[0];
        m[13] = t[1];
        m[14] = t[2];
        m
    }

    fn load_uri(uri: &str, dir: &str) -> Vec<u8> {
        if let Some(p) = uri.find("base64,") {
            return base64::engine::general_purpose::STANDARD.decode(uri[p + 7..].trim()).unwrap_or_default();
        }
        let rel = uri.replace("%20", " ");
        crate::vfs::read(&format!("{}/{}", dir, rel)).unwrap_or_default()
    }

    fn accessor(root: &J, bufs: &[Vec<u8>], ai: usize) -> Result<(Vec<f64>, usize), String> {
        let acc = &root["accessors"][ai];
        if acc.is_null() {
            return Err(format!("accessor {} missing", ai));
        }
        let count = acc["count"].as_u64().unwrap_or(0) as usize;
        let ctype = acc["componentType"].as_u64().unwrap_or(5126);
        let nc = match acc["type"].as_str().unwrap_or("SCALAR") {
            "SCALAR" => 1,
            "VEC2" => 2,
            "VEC3" => 3,
            "VEC4" | "MAT2" => 4,
            "MAT3" => 9,
            "MAT4" => 16,
            _ => 1,
        };
        let norm = acc["normalized"].as_bool().unwrap_or(false);
        let mut out = vec![0.0f64; count * nc];
        if let Some(vi) = acc["bufferView"].as_u64() {
            let view = &root["bufferViews"][vi as usize];
            let bi = view["buffer"].as_u64().unwrap_or(0) as usize;
            let buf = bufs.get(bi).ok_or_else(|| "buffer missing".to_string())?;
            let off = view["byteOffset"].as_u64().unwrap_or(0) as usize + acc["byteOffset"].as_u64().unwrap_or(0) as usize;
            let cs = match ctype {
                5120 | 5121 => 1,
                5122 | 5123 => 2,
                _ => 4,
            };
            let stride = view["byteStride"].as_u64().map(|s| s as usize).filter(|&s| s > 0).unwrap_or(cs * nc);
            for i in 0..count {
                for c in 0..nc {
                    let p = off + i * stride + c * cs;
                    if p + cs > buf.len() {
                        continue;
                    }
                    let b = &buf[p..p + cs];
                    let mut v = match ctype {
                        5126 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
                        5125 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
                        5123 => u16::from_le_bytes([b[0], b[1]]) as f64,
                        5122 => i16::from_le_bytes([b[0], b[1]]) as f64,
                        5121 => b[0] as f64,
                        _ => (b[0] as i8) as f64,
                    };
                    if norm {
                        v = match ctype {
                            5121 => v / 255.0,
                            5123 => v / 65535.0,
                            5120 => (v / 127.0).max(-1.0),
                            5122 => (v / 32767.0).max(-1.0),
                            _ => v,
                        };
                    }
                    out[i * nc + c] = v;
                }
            }
        }
        Ok((out, nc))
    }

    /// 0xAARRGGBB texels
    struct Img {
        w: usize,
        h: usize,
        px: Vec<u32>,
    }

    fn load_image(root: &J, bufs: &[Vec<u8>], dir: &str, tex: usize, cache: &mut BTreeMap<usize, Option<Img>>) {
        if cache.contains_key(&tex) {
            return;
        }
        let mut img = None;
        if let Some(src) = root["textures"][tex]["source"].as_u64() {
            let im = &root["images"][src as usize];
            let bytes: Vec<u8> = if let Some(vi) = im["bufferView"].as_u64() {
                let v = &root["bufferViews"][vi as usize];
                let bi = v["buffer"].as_u64().unwrap_or(0) as usize;
                let off = v["byteOffset"].as_u64().unwrap_or(0) as usize;
                let len = v["byteLength"].as_u64().unwrap_or(0) as usize;
                bufs.get(bi).and_then(|b| b.get(off..off + len)).map(|s| s.to_vec()).unwrap_or_default()
            } else if let Some(u) = im["uri"].as_str() {
                load_uri(u, dir)
            } else {
                Vec::new()
            };
            if let Some(d) = crate::drivers::image::decode_web(&bytes) {
                if d.w > 0 && d.h > 0 {
                    img = Some(Img { w: d.w as usize, h: d.h as usize, px: d.px });
                }
            }
        }
        cache.insert(tex, img);
    }

    fn pack(r: f64, g: f64, b: f64) -> u32 {
        let q = |v: f64| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        (q(r) << 16) | (q(g) << 8) | q(b)
    }

    fn world_of(i: usize, nodes: &[J], parent: &[usize], world: &mut Vec<Option<M4>>, depth: usize) -> M4 {
        if let Some(m) = world[i] {
            return m;
        }
        let local = node_matrix(&nodes[i]);
        let m = if parent[i] != usize::MAX && depth < 256 { mul(&world_of(parent[i], nodes, parent, world, depth + 1), &local) } else { local };
        world[i] = Some(m);
        m
    }

    pub fn read(path: &str) -> Result<Vec<Obj>, String> {
        let raw = crate::vfs::read(path).ok_or_else(|| format!("cannot read {}", path))?;
        let dir = match path.rfind('/') {
            Some(i) => String::from(&path[..i]),
            None => String::from("."),
        };
        let mut bin_chunk: Vec<u8> = Vec::new();
        let json_text: String;
        if raw.len() >= 20 && &raw[0..4] == b"glTF" {
            let mut o = 12usize;
            let mut js = String::new();
            while o + 8 <= raw.len() {
                let cl = u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]) as usize;
                let ct = u32::from_le_bytes([raw[o + 4], raw[o + 5], raw[o + 6], raw[o + 7]]);
                let end = (o + 8 + cl).min(raw.len());
                if ct == 0x4E4F534A {
                    js = String::from_utf8_lossy(&raw[o + 8..end]).to_string();
                } else if ct == 0x004E4942 && bin_chunk.is_empty() {
                    bin_chunk = raw[o + 8..end].to_vec();
                }
                o += 8 + cl;
            }
            json_text = js;
        } else {
            json_text = String::from_utf8_lossy(&raw).to_string();
        }
        drop(raw);
        let root: J = serde_json::from_str(&json_text).map_err(|e| format!("not a glTF file: {}", e))?;
        drop(json_text);
        let mut bufs: Vec<Vec<u8>> = Vec::new();
        for b in root["buffers"].as_array().cloned().unwrap_or_default() {
            match b["uri"].as_str() {
                Some(u) => bufs.push(load_uri(u, &dir)),
                None => bufs.push(core::mem::take(&mut bin_chunk)),
            }
        }
        let nodes = root["nodes"].as_array().cloned().unwrap_or_default();
        let nn = nodes.len();
        let mut parent = vec![usize::MAX; nn];
        for (i, n) in nodes.iter().enumerate() {
            for c in n["children"].as_array().cloned().unwrap_or_default() {
                if let Some(ci) = c.as_u64() {
                    if (ci as usize) < nn {
                        parent[ci as usize] = i;
                    }
                }
            }
        }
        let mut world: Vec<Option<M4>> = vec![None; nn];
        struct Mat {
            factor: [f64; 4],
            tex: Option<(usize, usize)>,
            opaque: bool,
            name: String,
        }
        let mut mats: Vec<Mat> = Vec::new();
        for m in root["materials"].as_array().cloned().unwrap_or_default() {
            let pbr = &m["pbrMetallicRoughness"];
            let mut f = [1.0, 1.0, 1.0, 1.0];
            if let Some(a) = pbr["baseColorFactor"].as_array() {
                for (i, v) in a.iter().take(4).enumerate() {
                    f[i] = v.as_f64().unwrap_or(1.0);
                }
            }
            let tex = pbr["baseColorTexture"]["index"].as_u64().map(|t| (t as usize, pbr["baseColorTexture"]["texCoord"].as_u64().unwrap_or(0) as usize));
            let name = m["name"].as_str().unwrap_or("material").replace(" (Instance)", "");
            mats.push(Mat { factor: f, tex, opaque: m["alphaMode"].as_str().unwrap_or("OPAQUE") == "OPAQUE", name });
        }
        let mut imgs: BTreeMap<usize, Option<Img>> = BTreeMap::new();
        let meshes = root["meshes"].as_array().cloned().unwrap_or_default();
        let mut out: Vec<Obj> = Vec::new();
        for i in 0..nn {
            let node = &nodes[i];
            let mi = match node["mesh"].as_u64() {
                Some(m) => m as usize,
                None => continue,
            };
            let mesh = match meshes.get(mi) {
                Some(m) => m,
                None => continue,
            };
            let wm = if node["skin"].is_null() { world_of(i, &nodes, &parent, &mut world, 0) } else { ident() };
            let det = wm[0] * (wm[5] * wm[10] - wm[6] * wm[9]) - wm[4] * (wm[1] * wm[10] - wm[2] * wm[9]) + wm[8] * (wm[1] * wm[6] - wm[2] * wm[5]);
            let prims = mesh["primitives"].as_array().cloned().unwrap_or_default();
            for prim in &prims {
                if prim["mode"].as_u64().unwrap_or(4) != 4 {
                    continue;
                }
                let pos_acc = match prim["attributes"]["POSITION"].as_u64() {
                    Some(a) => a as usize,
                    None => continue,
                };
                let (pos, _) = accessor(&root, &bufs, pos_acc)?;
                let nv = pos.len() / 3;
                let idx: Vec<usize> = match prim["indices"].as_u64() {
                    Some(a) => accessor(&root, &bufs, a as usize)?.0.iter().map(|&v| v as usize).collect(),
                    None => (0..nv).collect(),
                };
                let mat = prim["material"].as_u64().and_then(|m| mats.get(m as usize));
                let factor = mat.map(|m| m.factor).unwrap_or([1.0, 1.0, 1.0, 1.0]);
                let opaque = mat.map(|m| m.opaque).unwrap_or(true);
                let texcoord = mat.and_then(|m| m.tex).map(|t| t.1).unwrap_or(0);
                let uv_acc = prim["attributes"][format!("TEXCOORD_{}", texcoord).as_str()].as_u64().or_else(|| prim["attributes"]["TEXCOORD_0"].as_u64());
                let uvs = match uv_acc {
                    Some(a) => accessor(&root, &bufs, a as usize).map(|r| r.0).unwrap_or_default(),
                    None => Vec::new(),
                };
                let (cols, cn) = match prim["attributes"]["COLOR_0"].as_u64() {
                    Some(a) => accessor(&root, &bufs, a as usize).unwrap_or((Vec::new(), 4)),
                    None => (Vec::new(), 4),
                };
                let has_tex = mat.and_then(|m| m.tex);
                if let Some((t, _)) = has_tex {
                    load_image(&root, &bufs, &dir, t, &mut imgs);
                }
                let img = has_tex.and_then(|(t, _)| imgs.get(&t)).and_then(|o| o.as_ref());
                let mut wp: Vec<[f32; 3]> = Vec::with_capacity(nv);
                for v in 0..nv {
                    let (x, y, z) = (pos[v * 3], pos[v * 3 + 1], pos[v * 3 + 2]);
                    wp.push([
                        (wm[0] * x + wm[4] * y + wm[8] * z + wm[12]) as f32,
                        (wm[1] * x + wm[5] * y + wm[9] * z + wm[13]) as f32,
                        (wm[2] * x + wm[6] * y + wm[10] * z + wm[14]) as f32,
                    ]);
                }
                let mut remap: BTreeMap<usize, u32> = BTreeMap::new();
                let mut ob = Obj { name: String::new(), vx: Vec::new(), vy: Vec::new(), vz: Vec::new(), fi: Vec::new(), fcol: Vec::new(), uv: Vec::new() };
                for t in 0..idx.len() / 3 {
                    let (a, b, c) = (idx[t * 3], idx[t * 3 + 1], idx[t * 3 + 2]);
                    if a >= nv || b >= nv || c >= nv {
                        continue;
                    }
                    let mut rgba = factor;
                    if let (Some(im), true) = (img, uvs.len() >= nv * 2) {
                        let u = (uvs[a * 2] + uvs[b * 2] + uvs[c * 2]) / 3.0;
                        let v = (uvs[a * 2 + 1] + uvs[b * 2 + 1] + uvs[c * 2 + 1]) / 3.0;
                        let x = (libm::round((u - libm::floor(u)) * (im.w as f64 - 1.0)) as usize).min(im.w - 1);
                        let y = (libm::round((v - libm::floor(v)) * (im.h as f64 - 1.0)) as usize).min(im.h - 1);
                        let p = im.px[y * im.w + x];
                        let ch = [(p >> 16) & 255, (p >> 8) & 255, p & 255, p >> 24];
                        for k in 0..4 {
                            rgba[k] *= ch[k] as f64 / 255.0;
                        }
                    } else if cols.len() >= nv * cn && cn >= 3 {
                        for k in 0..3 {
                            rgba[k] *= (cols[a * cn + k] + cols[b * cn + k] + cols[c * cn + k]) / 3.0;
                        }
                    }
                    if !opaque && rgba[3] < 0.35 {
                        continue;
                    }
                    let mut tri = [a, b, c];
                    if det < 0.0 {
                        tri.swap(1, 2);
                    }
                    for &v in &tri {
                        let nid = remap.len() as u32;
                        let id = *remap.entry(v).or_insert_with(|| {
                            ob.vx.push(wp[v][0]);
                            ob.vy.push(wp[v][1]);
                            ob.vz.push(wp[v][2]);
                            nid
                        });
                        ob.fi.push(id);
                        if uvs.len() >= nv * 2 {
                            ob.uv.push(uvs[v * 2] as f32);
                            ob.uv.push(1.0 - uvs[v * 2 + 1] as f32);
                        } else {
                            ob.uv.push(0.0);
                            ob.uv.push(0.0);
                        }
                    }
                    ob.fcol.push(pack(rgba[0], rgba[1], rgba[2]));
                }
                if ob.fcol.is_empty() {
                    continue;
                }
                let nname = node["name"].as_str().or_else(|| mesh["name"].as_str()).unwrap_or("Mesh");
                ob.name = if prims.len() > 1 { mat.map(|m| m.name.clone()).unwrap_or_else(|| nname.to_string()) } else { nname.to_string() };
                out.push(ob);
            }
        }
        if out.is_empty() {
            return Err("the file has no triangle meshes".into());
        }
        Ok(out)
    }
}
