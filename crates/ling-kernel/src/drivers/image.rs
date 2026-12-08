//! Image decoding for the kernel. PNG (8-bit truecolor RGB/RGBA and grayscale,
//! non-interlaced) via miniz_oxide inflate + in-tree chunk parse and scanline
//! unfiltering; plus a small subset-SVG rasterizer (basic shapes). Output is a
//! row-major buffer of 0x00RRGGBB pixels the framebuffer can blit.

use crate::drivers::framebuffer;
use alloc::vec;
use alloc::vec::Vec;

pub struct Image {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>, // row-major 0x00RRGGBB
}

fn be32(b: &[u8], i: usize) -> u32 {
    ((b[i] as u32) << 24) | ((b[i + 1] as u32) << 16) | ((b[i + 2] as u32) << 8) | b[i + 3] as u32
}

fn paeth(a: i32, b: i32, c: i32) -> i32 {
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Decode a PNG: every colour type (grey, RGB, palette, grey+alpha, RGBA), bit
/// depths 1-16, tRNS transparency, Adam7 interlacing.
pub fn decode_png(data: &[u8]) -> Option<Image> {
    decode_png_impl(data, false)
}

/// `decode_png` keeping the alpha channel in the top byte (`0xAARRGGBB`;
/// opaque colour types read as 0xFF). For textures.
pub fn decode_png_rgba(data: &[u8]) -> Option<Image> {
    decode_png_impl(data, true)
}

fn decode_png_impl(data: &[u8], keep_alpha: bool) -> Option<Image> {
    if data.len() < 8 || data[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
        return None;
    }
    let mut pos = 8;
    let (mut w, mut h, mut depth, mut color, mut interlace) = (0u32, 0u32, 0u8, 0u8, 0u8);
    let mut idat: Vec<u8> = Vec::new();
    let mut plte: &[u8] = &[];
    let mut trns: &[u8] = &[];
    while pos + 8 <= data.len() {
        let len = be32(data, pos) as usize;
        let ctype = &data[pos + 4..pos + 8];
        let cstart = pos + 8;
        if cstart + len + 4 > data.len() {
            break;
        }
        let cdata = &data[cstart..cstart + len];
        match ctype {
            b"IHDR" if len >= 13 => {
                w = be32(cdata, 0);
                h = be32(cdata, 4);
                depth = cdata[8];
                color = cdata[9];
                interlace = cdata[12];
            },
            b"PLTE" => plte = cdata,
            b"tRNS" => trns = cdata,
            b"IDAT" => idat.extend_from_slice(cdata),
            b"IEND" => break,
            _ => {},
        }
        pos = cstart + len + 4;
    }
    // every colour type / bit depth pair PNG allows
    let channels: usize = match (color, depth) {
        (0, 1 | 2 | 4 | 8 | 16) => 1,
        (3, 1 | 2 | 4 | 8) => 1,
        (2, 8 | 16) => 3,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => return None,
    };
    if w == 0 || h == 0 || interlace > 1 || (color == 3 && plte.len() < 3) {
        return None;
    }
    let bits = channels * depth as usize;
    let fbpp = bits.div_ceil(8).max(1); // the filters' "bytes per pixel"
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat).ok()?;
    let (wu, hu) = (w as usize, h as usize);
    let mut out: Vec<u32> = vec![0; wu * hu];
    let maxv = ((1u32 << depth.min(8)) - 1).max(1);
    // tRNS for grey / RGB: the one colour that is transparent (raw sample values)
    let t_grey = if color == 0 && trns.len() >= 2 { Some(((trns[0] as u32) << 8) | trns[1] as u32) } else { None };
    let t_rgb = if color == 2 && trns.len() >= 6 {
        Some([((trns[0] as u32) << 8) | trns[1] as u32, ((trns[2] as u32) << 8) | trns[3] as u32, ((trns[4] as u32) << 8) | trns[5] as u32])
    } else {
        None
    };
    // passes: (x0, y0, dx, dy); Adam7 when interlaced
    const ADAM7: [(usize, usize, usize, usize); 7] = [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)];
    let single = [(0usize, 0usize, 1usize, 1usize)];
    let passes: &[(usize, usize, usize, usize)] = if interlace == 1 { &ADAM7 } else { &single };
    let mut ri = 0usize;
    for &(x0, y0, dx, dy) in passes {
        if wu <= x0 || hu <= y0 {
            continue;
        }
        let pw = (wu - x0).div_ceil(dx);
        let ph = (hu - y0).div_ceil(dy);
        let stride = (pw * bits).div_ceil(8);
        let mut prev = vec![0u8; stride];
        let mut cur = vec![0u8; stride];
        for row in 0..ph {
            if ri + 1 + stride > raw.len() {
                return Some(Image { w, h, px: out }); // truncated: what arrived
            }
            let filter = raw[ri];
            ri += 1;
            for x in 0..stride {
                let rb = raw[ri + x] as i32;
                let a = if x >= fbpp { cur[x - fbpp] as i32 } else { 0 };
                let b = prev[x] as i32;
                let c = if x >= fbpp { prev[x - fbpp] as i32 } else { 0 };
                let v = match filter {
                    1 => rb + a,
                    2 => rb + b,
                    3 => rb + (a + b) / 2,
                    4 => rb + paeth(a, b, c),
                    _ => rb,
                } & 0xff;
                cur[x] = v as u8;
            }
            ri += stride;
            // sample k of pixel i, as the raw value (16-bit samples whole)
            let sample = |i: usize, k: usize| -> u32 {
                match depth {
                    16 => {
                        let o = (i * channels + k) * 2;
                        ((cur[o] as u32) << 8) | cur[o + 1] as u32
                    },
                    8 => cur[i * channels + k] as u32,
                    d => {
                        let bit = i * d as usize;
                        ((cur[bit / 8] >> (8 - d as usize - bit % 8)) as u32) & ((1u32 << d) - 1)
                    },
                }
            };
            let to8 = |v: u32| -> u32 {
                if depth == 16 {
                    v >> 8
                } else if depth == 8 {
                    v
                } else {
                    v * 255 / maxv
                }
            };
            let y = y0 + row * dy;
            for i in 0..pw {
                let (r, g, b, a) = match color {
                    0 => {
                        let v = sample(i, 0);
                        let g = to8(v);
                        (g, g, g, if t_grey == Some(v) { 0 } else { 255 })
                    },
                    2 => {
                        let (r, g, b) = (sample(i, 0), sample(i, 1), sample(i, 2));
                        let a = if t_rgb == Some([r, g, b]) { 0 } else { 255 };
                        (to8(r), to8(g), to8(b), a)
                    },
                    3 => {
                        let idx = sample(i, 0) as usize;
                        let p = idx * 3;
                        let (r, g, b) = if p + 2 < plte.len() { (plte[p] as u32, plte[p + 1] as u32, plte[p + 2] as u32) } else { (0, 0, 0) };
                        (r, g, b, trns.get(idx).map(|&t| t as u32).unwrap_or(255))
                    },
                    4 => {
                        let g = to8(sample(i, 0));
                        (g, g, g, to8(sample(i, 1)))
                    },
                    _ => (to8(sample(i, 0)), to8(sample(i, 1)), to8(sample(i, 2)), to8(sample(i, 3))),
                };
                let a = if keep_alpha { a } else { 0 };
                out[y * wu + x0 + i * dx] = (a << 24) | (r << 16) | (g << 8) | b;
            }
            core::mem::swap(&mut prev, &mut cur);
        }
    }
    Some(Image { w, h, px: out })
}

// ── Subset SVG rasterizer ───────────────────────────────────────────────────
// Honest scope: solid fills/strokes of rect/circle/ellipse/line/polygon/
// polyline/path (M/L/H/V/C/Q/Z, curves sampled to segments); hex/rgb()/named
// colors; canvas from viewBox or width/height. NO gradients, filters, text,
// transforms, or CSS -- so a complex illustration (e.g. ling_country.svg)
// won't render faithfully, but icons/logos/diagrams do.

pub fn looks_svg(b: &[u8]) -> bool {
    b.windows(4).take(512).any(|w| w == b"<svg")
}

fn svg_num(s: &str) -> f64 {
    // Parse a leading float (optional sign, digits, '.', exponent).
    let b = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        neg = b[i] == b'-';
        i += 1;
    }
    let mut intp = 0f64;
    while i < b.len() && b[i].is_ascii_digit() {
        intp = intp * 10.0 + (b[i] - b'0') as f64;
        i += 1;
    }
    let mut frac = 0f64;
    let mut scale = 1f64;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            frac = frac * 10.0 + (b[i] - b'0') as f64;
            scale *= 10.0;
            i += 1;
        }
    }
    let v = intp + frac / scale;
    if neg {
        -v
    } else {
        v
    }
}

/// Value of attribute `name` within tag text `tag` (name="value").
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let key = name.as_bytes();
    let mut i = 0;
    while i + key.len() + 1 < bytes.len() {
        let boundary = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r');
        if boundary && &bytes[i..i + key.len()] == key {
            let mut j = i + key.len();
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'"' || bytes[j] == b'\'') {
                    j += 1;
                }
                let start = j;
                while j < bytes.len() && bytes[j] != b'"' && bytes[j] != b'\'' {
                    j += 1;
                }
                return core::str::from_utf8(&bytes[start..j]).ok();
            }
        }
        i += 1;
    }
    None
}

/// An attribute, or the same property inside `style="..."` (what Inkscape
/// and most editors write for fill, stroke, opacity and stroke-width).
fn prop<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    if let Some(v) = attr(tag, name) {
        return Some(v);
    }
    let style = attr(tag, "style")?;
    for decl in style.split(';') {
        let mut kv = decl.splitn(2, ':');
        let k = kv.next()?.trim();
        if k == name {
            return kv.next().map(|v| v.trim());
        }
    }
    None
}

/// gzip (an .svgz) -> the bytes inside; None when it is not gzip or is broken.
pub fn gunzip(d: &[u8]) -> Option<Vec<u8>> {
    if d.len() < 18 || d[0] != 0x1f || d[1] != 0x8b || d[2] != 8 {
        return None;
    }
    let flg = d[3];
    let mut p = 10usize;
    if flg & 4 != 0 {
        let xl = u16::from_le_bytes([*d.get(p)?, *d.get(p + 1)?]) as usize;
        p += 2 + xl;
    }
    if flg & 8 != 0 {
        while *d.get(p)? != 0 {
            p += 1;
        }
        p += 1;
    }
    if flg & 16 != 0 {
        while *d.get(p)? != 0 {
            p += 1;
        }
        p += 1;
    }
    if flg & 2 != 0 {
        p += 2;
    }
    if p + 8 >= d.len() {
        return None;
    }
    miniz_oxide::inflate::decompress_to_vec(&d[p..d.len() - 8]).ok()
}

/// `src` over `dst` with coverage `a` (0..1), per channel.
fn blend(dst: u32, src: u32, a: f32) -> u32 {
    if a >= 1.0 {
        return src;
    }
    let a = a.clamp(0.0, 1.0);
    let ch = |shift: u32| -> u32 {
        let d = ((dst >> shift) & 0xFF) as f32;
        let s = ((src >> shift) & 0xFF) as f32;
        ((d + (s - d) * a) as u32).min(255) << shift
    };
    ch(16) | ch(8) | ch(0)
}

fn hex1(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a' + 10) as u32),
        b'A'..=b'F' => Some((c - b'A' + 10) as u32),
        _ => None,
    }
}

/// Parse an SVG color; None for "none"/unparseable (shape skipped).
fn parse_color(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() || s == "none" {
        return None;
    }
    if let Some(h) = s.strip_prefix('#') {
        let hb = h.as_bytes();
        if hb.len() >= 6 {
            let mut v = 0u32;
            for k in 0..6 {
                v = (v << 4) | hex1(hb[k])?;
            }
            return Some(v);
        }
        if hb.len() >= 3 {
            let (r, g, b) = (hex1(hb[0])?, hex1(hb[1])?, hex1(hb[2])?);
            return Some((r * 17) << 16 | (g * 17) << 8 | (b * 17));
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix("rgb(") {
        let inner = inner.trim_end_matches(')');
        let mut it = inner.split(|c| c == ',' || c == ' ').filter(|x| !x.is_empty());
        let r = svg_num(it.next()?) as u32 & 0xff;
        let g = svg_num(it.next()?) as u32 & 0xff;
        let b = svg_num(it.next()?) as u32 & 0xff;
        return Some((r << 16) | (g << 8) | b);
    }
    Some(match s {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x008000,
        "lime" => 0x00ff00,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "cyan" | "aqua" => 0x00ffff,
        "magenta" | "fuchsia" => 0xff00ff,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "navy" => 0x000080,
        "teal" => 0x008080,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        _ => return None,
    })
}

/// Scanline even-odd fill of a polygon into the pixel buffer.
fn fill_poly(px: &mut [u32], w: u32, h: u32, verts: &[(f64, f64)], color: u32) {
    fill_poly_a(px, w, h, verts, color, 1.0)
}

fn fill_poly_a(px: &mut [u32], w: u32, h: u32, verts: &[(f64, f64)], color: u32, alpha: f32) {
    if verts.len() < 3 || alpha <= 0.0 {
        return;
    }
    let mut ys = h as i32;
    let mut ye = 0i32;
    for &(_, y) in verts {
        ys = ys.min(y as i32);
        ye = ye.max(y as i32 + 1);
    }
    ys = ys.max(0);
    ye = ye.min(h as i32);
    let mut xs = [0f64; 64];
    let mut y = ys;
    while y < ye {
        let yc = y as f64 + 0.5;
        let mut n = 0;
        let mut j = verts.len() - 1;
        for i in 0..verts.len() {
            let (xi, yi) = verts[i];
            let (xj, yj) = verts[j];
            if (yi <= yc && yj > yc) || (yj <= yc && yi > yc) {
                let t = (yc - yi) / (yj - yi);
                if n < xs.len() {
                    xs[n] = xi + t * (xj - xi);
                    n += 1;
                }
            }
            j = i;
        }
        // sort intersections
        for a in 0..n {
            for b in a + 1..n {
                if xs[b] < xs[a] {
                    xs.swap(a, b);
                }
            }
        }
        let mut k = 0;
        while k + 1 < n {
            let x0 = xs[k].max(0.0) as u32;
            let x1 = (xs[k + 1] as i32).min(w as i32) as u32;
            let mut x = x0;
            while x < x1 {
                let idx = (y as u32 * w + x) as usize;
                px[idx] = if alpha >= 1.0 { color } else { blend(px[idx], color, alpha) };
                x += 1;
            }
            k += 2;
        }
        y += 1;
    }
}

/// Parse a path `d` string into filled polygons (subpaths), sampling curves.
// ── Affine transforms (SVG transform= + viewBox mapping) ────────────────────
// A 2x3 affine matrix [a,b,c,d,e,f]: x' = a*x + c*y + e, y' = b*x + d*y + f.
type Mat = [f64; 6];
const MAT_ID: Mat = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Compose `m` after `n` (apply n first, then m): result = m * n.
fn mat_mul(m: Mat, n: Mat) -> Mat {
    [
        m[0] * n[0] + m[2] * n[1],
        m[1] * n[0] + m[3] * n[1],
        m[0] * n[2] + m[2] * n[3],
        m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4],
        m[1] * n[4] + m[3] * n[5] + m[5],
    ]
}

fn mat_apply(m: &Mat, x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

/// Parse an SVG `transform` attribute (translate/scale/rotate/matrix, possibly
/// several, applied left to right) into a single matrix.
fn parse_transform(s: &str) -> Mat {
    let mut m = MAT_ID;
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // function name
        while i < b.len() && !(b[i] as char).is_ascii_alphabetic() {
            i += 1;
        }
        let ns = i;
        while i < b.len() && (b[i] as char).is_ascii_alphabetic() {
            i += 1;
        }
        if i >= b.len() || ns == i {
            break;
        }
        let name = &s[ns..i];
        // args in ( ... )
        while i < b.len() && b[i] != b'(' {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        i += 1;
        let as_ = i;
        while i < b.len() && b[i] != b')' {
            i += 1;
        }
        let args = &s[as_..i.min(b.len())];
        if i < b.len() {
            i += 1;
        }
        let mut nums = [0f64; 6];
        let mut n = 0;
        for tok in args.split(|c| c == ' ' || c == ',' || c == '\t' || c == '\n').filter(|x| !x.is_empty()) {
            if n < 6 {
                nums[n] = svg_num(tok);
                n += 1;
            }
        }
        let t = match name {
            "translate" => [1.0, 0.0, 0.0, 1.0, nums[0], if n > 1 { nums[1] } else { 0.0 }],
            "scale" => [nums[0], 0.0, 0.0, if n > 1 { nums[1] } else { nums[0] }, 0.0, 0.0],
            "rotate" => {
                let a = nums[0] * 0.017453292519943295;
                let (c, s) = (cos(a), sin(a));
                if n >= 3 {
                    // rotate(a, cx, cy) = translate(cx,cy) rot translate(-cx,-cy)
                    let (cx, cy) = (nums[1], nums[2]);
                    let rot = [c, s, -s, c, 0.0, 0.0];
                    let t1 = [1.0, 0.0, 0.0, 1.0, cx, cy];
                    let t2 = [1.0, 0.0, 0.0, 1.0, -cx, -cy];
                    mat_mul(mat_mul(t1, rot), t2)
                } else {
                    [c, s, -s, c, 0.0, 0.0]
                }
            },
            "matrix" => [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]],
            _ => MAT_ID,
        };
        m = mat_mul(m, t);
    }
    m
}

/// Find the element with `id="wanted"` and return its full text span (open tag
/// through matching close, or the self-closing tag). For `<use>` resolution.
fn find_element_by_id<'a>(text: &'a str, wanted: &str) -> Option<&'a str> {
    let b = text.as_bytes();
    // Look for id="wanted" or id='wanted'.
    let mut search = 0usize;
    let idpos = loop {
        let rest = text.get(search..)?;
        let p = rest.find("id=")? + search;
        let after = &b[p + 3..];
        let q = *after.first()?;
        let val = if q == b'"' || q == b'\'' {
            let end = after[1..].iter().position(|&c| c == q)? + 1;
            core::str::from_utf8(&after[1..end]).ok()?
        } else {
            ""
        };
        if val == wanted {
            break p;
        }
        search = p + 3;
    };
    // Back up to the enclosing '<'.
    let mut lt = idpos;
    while lt > 0 && b[lt] != b'<' {
        lt -= 1;
    }
    if b[lt] != b'<' {
        return None;
    }
    // Tag name.
    let name_start = lt + 1;
    let mut ne = name_start;
    while ne < b.len() && !(b[ne] == b' ' || b[ne] == b'\t' || b[ne] == b'\n' || b[ne] == b'>' || b[ne] == b'/') {
        ne += 1;
    }
    let name = &text[name_start..ne];
    // End of the open tag.
    let gt = text[lt..].find('>')? + lt;
    if gt > 0 && b[gt - 1] == b'/' {
        return Some(&text[lt..=gt]); // self-closing
    }
    // Find matching close, honoring nesting of same-name tags.
    let mut depth = 1i32;
    let mut j = gt + 1;
    let mut close_buf = [0u8; 32];
    let cl = name.len().min(30);
    close_buf[0] = b'<';
    close_buf[1] = b'/';
    close_buf[2..2 + cl].copy_from_slice(&name.as_bytes()[..cl]);
    let open0 = name.as_bytes()[0];
    while j < b.len() && depth > 0 {
        if b[j] == b'<' {
            if b.get(j + 1) == Some(&b'/') && text[j..].as_bytes().get(2..2 + cl) == Some(&close_buf[2..2 + cl]) {
                depth -= 1;
                if depth == 0 {
                    let end = text[j..].find('>')? + j;
                    return Some(&text[lt..=end]);
                }
            } else if b.get(j + 1) == Some(&open0) && text[j + 1..].starts_with(name) {
                depth += 1;
            }
        }
        j += 1;
    }
    None
}

fn path_polys(d: &str, out: &mut Vec<Vec<(f64, f64)>>) {
    let b = d.as_bytes();
    let mut i = 0;
    let (mut cx, mut cy) = (0f64, 0f64);
    let (mut sx, mut sy) = (0f64, 0f64);
    let mut cur: Vec<(f64, f64)> = Vec::new();
    let mut nums = [0f64; 8];
    // The last curve's control point (for S / T reflection) and the last command.
    let (mut lcx, mut lcy) = (0f64, 0f64);
    let mut last_cmd = 0u8;
    let read_nums = |b: &[u8], i: &mut usize, nums: &mut [f64], count: usize| -> bool {
        let mut got = 0;
        while got < count {
            while *i < b.len() && (b[*i] == b' ' || b[*i] == b',' || b[*i] == b'\n' || b[*i] == b'\t' || b[*i] == b'\r') {
                *i += 1;
            }
            let start = *i;
            if *i < b.len() && (b[*i] == b'-' || b[*i] == b'+') {
                *i += 1;
            }
            while *i < b.len() && (b[*i].is_ascii_digit() || b[*i] == b'.') {
                *i += 1;
            }
            if *i == start {
                return false;
            }
            nums[got] = svg_num(core::str::from_utf8(&b[start..*i]).unwrap_or("0"));
            got += 1;
        }
        true
    };
    while i < b.len() {
        let c = b[i];
        if c == b' ' || c == b',' || c == b'\n' || c == b'\t' || c == b'\r' {
            i += 1;
            continue;
        }
        let rel = c.is_ascii_lowercase();
        let cmd = c.to_ascii_uppercase();
        i += 1;
        let prev_cmd = last_cmd;
        last_cmd = cmd;
        match cmd {
            b'M' => {
                if !read_nums(b, &mut i, &mut nums, 2) {
                    break;
                }
                if cur.len() >= 3 {
                    out.push(core::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                cx = if rel { cx + nums[0] } else { nums[0] };
                cy = if rel { cy + nums[1] } else { nums[1] };
                sx = cx;
                sy = cy;
                cur.push((cx, cy));
            },
            b'L' => {
                if !read_nums(b, &mut i, &mut nums, 2) {
                    break;
                }
                cx = if rel { cx + nums[0] } else { nums[0] };
                cy = if rel { cy + nums[1] } else { nums[1] };
                cur.push((cx, cy));
            },
            b'H' => {
                if !read_nums(b, &mut i, &mut nums, 1) {
                    break;
                }
                cx = if rel { cx + nums[0] } else { nums[0] };
                cur.push((cx, cy));
            },
            b'V' => {
                if !read_nums(b, &mut i, &mut nums, 1) {
                    break;
                }
                cy = if rel { cy + nums[0] } else { nums[0] };
                cur.push((cx, cy));
            },
            b'C' => {
                if !read_nums(b, &mut i, &mut nums, 6) {
                    break;
                }
                let (x1, y1) = (if rel { cx + nums[0] } else { nums[0] }, if rel { cy + nums[1] } else { nums[1] });
                let (x2, y2) = (if rel { cx + nums[2] } else { nums[2] }, if rel { cy + nums[3] } else { nums[3] });
                let (ex, ey) = (if rel { cx + nums[4] } else { nums[4] }, if rel { cy + nums[5] } else { nums[5] });
                let mut t = 1;
                while t <= 8 {
                    let u = t as f64 / 8.0;
                    let mv = 1.0 - u;
                    let x = mv * mv * mv * cx + 3.0 * mv * mv * u * x1 + 3.0 * mv * u * u * x2 + u * u * u * ex;
                    let y = mv * mv * mv * cy + 3.0 * mv * mv * u * y1 + 3.0 * mv * u * u * y2 + u * u * u * ey;
                    cur.push((x, y));
                    t += 1;
                }
                lcx = x2;
                lcy = y2;
                cx = ex;
                cy = ey;
            },
            b'S' => {
                if !read_nums(b, &mut i, &mut nums, 4) {
                    break;
                }
                let (x1, y1) = if prev_cmd == b'C' || prev_cmd == b'S' { (2.0 * cx - lcx, 2.0 * cy - lcy) } else { (cx, cy) };
                let (x2, y2) = (if rel { cx + nums[0] } else { nums[0] }, if rel { cy + nums[1] } else { nums[1] });
                let (ex, ey) = (if rel { cx + nums[2] } else { nums[2] }, if rel { cy + nums[3] } else { nums[3] });
                let mut t = 1;
                while t <= 8 {
                    let u = t as f64 / 8.0;
                    let mv = 1.0 - u;
                    let x = mv * mv * mv * cx + 3.0 * mv * mv * u * x1 + 3.0 * mv * u * u * x2 + u * u * u * ex;
                    let y = mv * mv * mv * cy + 3.0 * mv * mv * u * y1 + 3.0 * mv * u * u * y2 + u * u * u * ey;
                    cur.push((x, y));
                    t += 1;
                }
                lcx = x2;
                lcy = y2;
                cx = ex;
                cy = ey;
            },
            b'T' => {
                if !read_nums(b, &mut i, &mut nums, 2) {
                    break;
                }
                let (x1, y1) = if prev_cmd == b'Q' || prev_cmd == b'T' { (2.0 * cx - lcx, 2.0 * cy - lcy) } else { (cx, cy) };
                let (ex, ey) = (if rel { cx + nums[0] } else { nums[0] }, if rel { cy + nums[1] } else { nums[1] });
                let mut t = 1;
                while t <= 8 {
                    let u = t as f64 / 8.0;
                    let mv = 1.0 - u;
                    cur.push((mv * mv * cx + 2.0 * mv * u * x1 + u * u * ex, mv * mv * cy + 2.0 * mv * u * y1 + u * u * ey));
                    t += 1;
                }
                lcx = x1;
                lcy = y1;
                cx = ex;
                cy = ey;
            },
            b'A' => {
                if !read_nums(b, &mut i, &mut nums, 7) {
                    break;
                }
                let (ex, ey) = (if rel { cx + nums[5] } else { nums[5] }, if rel { cy + nums[6] } else { nums[6] });
                arc_points(cx, cy, nums[0], nums[1], nums[2], nums[3] != 0.0, nums[4] != 0.0, ex, ey, &mut cur);
                cx = ex;
                cy = ey;
            },
            b'Q' => {
                if !read_nums(b, &mut i, &mut nums, 4) {
                    break;
                }
                let (x1, y1) = (if rel { cx + nums[0] } else { nums[0] }, if rel { cy + nums[1] } else { nums[1] });
                let (ex, ey) = (if rel { cx + nums[2] } else { nums[2] }, if rel { cy + nums[3] } else { nums[3] });
                let mut t = 1;
                while t <= 8 {
                    let u = t as f64 / 8.0;
                    let mv = 1.0 - u;
                    let x = mv * mv * cx + 2.0 * mv * u * x1 + u * u * ex;
                    let y = mv * mv * cy + 2.0 * mv * u * y1 + u * u * ey;
                    cur.push((x, y));
                    t += 1;
                }
                lcx = x1;
                lcy = y1;
                cx = ex;
                cy = ey;
            },
            b'Z' => {
                cx = sx;
                cy = sy;
                if cur.len() >= 3 {
                    out.push(core::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            },
            _ => {
                // Not a path command we know -- stop reading this path.
                break;
            },
        }
    }
    if cur.len() >= 3 {
        out.push(cur);
    }
}

/// An SVG elliptical arc (F.6.5 of the spec: endpoint to centre form), sampled
/// into `out` as 16 points ending at (ex, ey).
#[allow(clippy::too_many_arguments)]
fn arc_points(x1: f64, y1: f64, rx: f64, ry: f64, rot_deg: f64, large: bool, sweep: bool, x2: f64, y2: f64, out: &mut Vec<(f64, f64)>) {
    let (mut rx, mut ry) = (libm::fabs(rx), libm::fabs(ry));
    if rx < 1e-9 || ry < 1e-9 || (x1 == x2 && y1 == y2) {
        out.push((x2, y2));
        return;
    }
    let phi = rot_deg * core::f64::consts::PI / 180.0;
    let (cp, sp) = (libm::cos(phi), libm::sin(phi));
    let (dx, dy) = ((x1 - x2) / 2.0, (y1 - y2) / 2.0);
    let x1p = cp * dx + sp * dy;
    let y1p = -sp * dx + cp * dy;
    let lambda = x1p * x1p / (rx * rx) + y1p * y1p / (ry * ry);
    if lambda > 1.0 {
        let s = libm::sqrt(lambda);
        rx *= s;
        ry *= s;
    }
    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut coef = if den > 0.0 { libm::sqrt((num / den).max(0.0)) } else { 0.0 };
    if large == sweep {
        coef = -coef;
    }
    let cxp = coef * rx * y1p / ry;
    let cyp = -coef * ry * x1p / rx;
    let ccx = cp * cxp - sp * cyp + (x1 + x2) / 2.0;
    let ccy = sp * cxp + cp * cyp + (y1 + y2) / 2.0;
    let ang = |ux: f64, uy: f64, vx: f64, vy: f64| -> f64 {
        let dot = ux * vx + uy * vy;
        let len = libm::sqrt((ux * ux + uy * uy) * (vx * vx + vy * vy));
        let mut a = libm::acos((dot / len.max(1e-12)).clamp(-1.0, 1.0));
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let (ux, uy) = ((x1p - cxp) / rx, (y1p - cyp) / ry);
    let (vx, vy) = ((-x1p - cxp) / rx, (-y1p - cyp) / ry);
    let theta1 = ang(1.0, 0.0, ux, uy);
    let mut dtheta = ang(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= 2.0 * core::f64::consts::PI;
    } else if sweep && dtheta < 0.0 {
        dtheta += 2.0 * core::f64::consts::PI;
    }
    let steps = 16;
    for k in 1..=steps {
        let th = theta1 + dtheta * k as f64 / steps as f64;
        let (ct, st) = (libm::cos(th), libm::sin(th));
        out.push((ccx + rx * ct * cp - ry * st * sp, ccy + rx * ct * sp + ry * st * cp));
    }
}

/// Decode a subset of SVG to a raster Image (white ground).
pub fn decode_svg(data: &[u8]) -> Option<Image> {
    decode_svg_capped(data, 1024)
}

/// Decode a subset SVG, rasterizing at a canvas capped to `cap` px on its
/// longest side. Inline browser thumbnails pass a small cap so a complex
/// coat-of-arms doesn't rasterize at full resolution (scanline fill is
/// O(canvas x paths) -- a 1024px canvas can take seconds).
pub fn decode_svg_capped(data: &[u8], cap: u32) -> Option<Image> {
    decode_svg_bg(data, cap, 0xff_ffff)
}

/// An SVG as a texture: `0xAARRGGBB` with the drawing's coverage as alpha.
/// The rasterizer composites onto a solid canvas, so the picture is rendered
/// over black and over white and the difference gives the alpha (exact for
/// normal source-over blending); a small probe render first tells whether the
/// picture is opaque, in which case one render on black is enough.
pub fn decode_svg_alpha(data: &[u8], cap: u32) -> Option<Image> {
    let probe = 48.min(cap);
    let (pb, pw) = (decode_svg_bg(data, probe, 0)?, decode_svg_bg(data, probe, 0xff_ffff)?);
    let opaque = pb.px.iter().zip(pw.px.iter()).all(|(&b, &w)| {
        let d = |s: u32| ((w >> s) & 255).abs_diff((b >> s) & 255);
        d(16) + d(8) + d(0) < 6
    });
    let mut black = decode_svg_bg(data, cap, 0)?;
    if opaque {
        for p in &mut black.px {
            *p |= 0xff00_0000;
        }
        return Some(black);
    }
    let white = decode_svg_bg(data, cap, 0xff_ffff)?;
    for (p, &w) in black.px.iter_mut().zip(white.px.iter()) {
        let b = *p;
        let ch = |s: u32| (((w >> s) & 255) as i32 - ((b >> s) & 255) as i32).clamp(0, 255);
        let a = (255 - (ch(16) + ch(8) + ch(0)) / 3).clamp(0, 255) as u32;
        let un = |s: u32| -> u32 {
            if a == 0 {
                0
            } else {
                ((((b >> s) & 255) * 255 + a / 2) / a).min(255)
            }
        };
        *p = (a << 24) | (un(16) << 16) | (un(8) << 8) | un(0);
    }
    Some(black)
}

/// A BMP (24 / 32 bpp) keeping the 32-bpp alpha byte (`0xAARRGGBB`).
pub fn decode_bmp_rgba(b: &[u8]) -> Option<Image> {
    let rd32 = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if b.len() < 54 || &b[0..2] != b"BM" {
        return None;
    }
    let off = rd32(10) as usize;
    let sw = rd32(18) as i32;
    let sh_raw = rd32(22) as i32;
    let bpp = u16::from_le_bytes([b[28], b[29]]) as usize;
    if sw <= 0 || sh_raw == 0 || (bpp != 24 && bpp != 32) {
        return None;
    }
    let (sw, sh) = (sw as usize, sh_raw.unsigned_abs() as usize);
    let stride = (sw * bpp / 8 + 3) & !3;
    let mut px = vec![0u32; sw * sh];
    for y in 0..sh {
        let row = if sh_raw < 0 { y } else { sh - 1 - y };
        for x in 0..sw {
            let p = off + row * stride + x * bpp / 8;
            if p + 2 < b.len() {
                let a = if bpp == 32 && p + 3 < b.len() { b[p + 3] as u32 } else { 255 };
                px[y * sw + x] = (a << 24) | ((b[p + 2] as u32) << 16) | ((b[p + 1] as u32) << 8) | b[p] as u32;
            }
        }
    }
    Some(Image { w: sw as u32, h: sh as u32, px })
}

fn decode_svg_bg(data: &[u8], cap: u32, bg: u32) -> Option<Image> {
    let text = core::str::from_utf8(data).ok()?;
    let svg_pos = text.find("<svg")?;
    let svg_tag_end = text[svg_pos..].find('>')? + svg_pos;
    let svg_tag = &text[svg_pos..svg_tag_end];
    // The user-space rect: viewBox if present, else width/height at origin.
    let (mut vx, mut vy, mut vw, mut vh) = (0f64, 0f64, 0f64, 0f64);
    if let Some(vb) = attr(svg_tag, "viewBox") {
        let mut it = vb.split(|c| c == ' ' || c == ',').filter(|x| !x.is_empty());
        if let (Some(a), Some(b), Some(c), Some(d)) = (it.next(), it.next(), it.next(), it.next()) {
            vx = svg_num(a);
            vy = svg_num(b);
            vw = svg_num(c);
            vh = svg_num(d);
        }
    }
    if vw <= 0.0 || vh <= 0.0 {
        if let (Some(ws), Some(hs)) = (attr(svg_tag, "width"), attr(svg_tag, "height")) {
            vw = svg_num(ws);
            vh = svg_num(hs);
            vx = 0.0;
            vy = 0.0;
        }
    }
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }
    // Output size follows the viewBox aspect, capped on the long side.
    let (mut w, mut h) = (vw as u32, vh as u32);
    if w == 0 || h == 0 {
        return None;
    }
    if w > cap || h > cap {
        let s = if w >= h { cap as f64 / w as f64 } else { cap as f64 / h as f64 };
        w = ((w as f64 * s) as u32).max(1);
        h = ((h as f64 * s) as u32).max(1);
    }
    // Anti-aliasing: rasterize at SSx and box-downsample to (w,h). The whole
    // document renders through one affine transform (viewBox -> canvas), so
    // shapes, groups, and <use>d symbols land in the right place at the right
    // size -- and coordinates are baked into canvas space once, up front,
    // rather than re-scaled per shape.
    // Small pictures (icons, badges, presence markers) get 4x4 samples a
    // pixel: 2x2 leaves only five steps of edge coverage, visibly stepped on
    // a diagonal edge at icon size.
    let SS: u32 = if w * h <= 96 * 96 { 4 } else { 2 };
    let (cw, ch) = (w * SS, h * SS);
    let mut buf = vec![bg; (cw * ch) as usize];
    let sx = cw as f64 / vw;
    let sy = ch as f64 / vh;
    let root: Mat = [sx, 0.0, 0.0, sy, -vx * sx, -vy * sy];

    // Wall-clock budget: a complex real-world SVG can accumulate enough
    // rasterization work to stall the UI. Bail out with a partial render
    // rather than hang.
    let deadline = crate::arch::timer::now_us() + 1_500_000;

    let content = &text[svg_tag_end + 1..];
    svg_render(content, text, root, &mut buf, cw, ch, 0, deadline);

    // Box-downsample SSxSS -> (w,h) for anti-aliased edges.
    let mut px = vec![0u32; (w * h) as usize];
    let n = SS * SS;
    for oy in 0..h {
        for ox in 0..w {
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            for dy in 0..SS {
                for dx in 0..SS {
                    let c = buf[(((oy * SS + dy) * cw) + (ox * SS + dx)) as usize];
                    r += (c >> 16) & 0xff;
                    g += (c >> 8) & 0xff;
                    b += c & 0xff;
                }
            }
            px[(oy * w + ox) as usize] = ((r / n) << 16) | ((g / n) << 8) | (b / n);
        }
    }
    Some(Image { w, h, px })
}

/// Resolve a shape's `fill` attribute to a color, following `url(#grad)`
/// gradient references (approximated as the average of their stops).
fn shape_fill(full: &str, fill_attr: Option<&str>) -> Option<u32> {
    let f = fill_attr?.trim();
    if let Some(rest) = f.strip_prefix("url(") {
        let id = rest.trim_start_matches(|c| c == '#' || c == ' ');
        let id = id.split(|c| c == ')' || c == ' ').next()?.trim_start_matches('#');
        return gradient_color(full, id);
    }
    parse_color(f)
}

/// Average the stop colors of the gradient with `id` (a linear/radial gradient
/// rendered as a representative flat color -- we don't do real gradients).
fn gradient_color(full: &str, id: &str) -> Option<u32> {
    let el = find_element_by_id(full, id)?;
    let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
    let mut rest = el;
    while let Some(p) = rest.find("stop-color") {
        let after = &rest[p + "stop-color".len()..];
        // Value follows a ':' (style) or '="' (attribute).
        let mut i = 0;
        let ab = after.as_bytes();
        while i < ab.len() && (ab[i] == b':' || ab[i] == b'=' || ab[i] == b'"' || ab[i] == b'\'' || ab[i] == b' ') {
            i += 1;
        }
        let vs = i;
        while i < ab.len() && !(ab[i] == b'"' || ab[i] == b'\'' || ab[i] == b';' || ab[i] == b' ' || ab[i] == b'>') {
            i += 1;
        }
        if let Some(c) = parse_color(&after[vs..i]) {
            r += (c >> 16) & 0xff;
            g += (c >> 8) & 0xff;
            b += c & 0xff;
            n += 1;
        }
        rest = &after[i..];
    }
    if n > 0 {
        Some(((r / n) << 16) | ((g / n) << 8) | (b / n))
    } else {
        None
    }
}

/// Recursively rasterize an SVG fragment `text` (part of the whole `full`
/// document, used for id lookups) under transform `base`, into `buf` (w x h).
/// Handles nested `<g transform>` via a matrix stack, skips `<defs>`/`<symbol>`
/// content, expands `<use>` by rendering the referenced element, and bakes
/// every coordinate through the current transform before filling.
fn svg_render(text: &str, full: &str, base: Mat, buf: &mut [u32], w: u32, h: u32, depth: u32, deadline: u64) {
    if depth > 6 {
        return;
    }
    let _ = deadline;
    let mut gstack = [MAT_ID; 24];
    gstack[0] = base;
    let mut gtop = 0usize;
    let mut skip = 0i32;
    let mut rest = text;
    let mut guard = 0u32;
    loop {
        guard += 1;
        if guard > 12000 {
            break;
        }
        #[cfg(target_arch = "x86_64")]
        if crate::arch::timer::now_us() > deadline {
            break;
        }
        let Some(lt) = rest.find('<') else { break };
        let after = &rest[lt + 1..];
        let Some(gt) = after.find('>') else { break };
        let tag = &after[..gt];
        let self_close = tag.ends_with('/');
        rest = &after[gt + 1..];
        if tag.starts_with("!--") || tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        let closing = tag.starts_with('/');
        let name_part = if closing { &tag[1..] } else { tag };
        let name_end = name_part
            .find(|c: char| c == ' ' || c == '\t' || c == '\n' || c == '/' || c == '>')
            .unwrap_or(name_part.len());
        let name = &name_part[..name_end];
        if closing {
            match name {
                "g" => {
                    if gtop > 0 {
                        gtop -= 1;
                    }
                },
                "defs" | "symbol" | "clipPath" | "mask" => {
                    if skip > 0 {
                        skip -= 1;
                    }
                },
                _ => {},
            }
            continue;
        }
        match name {
            "defs" | "symbol" | "clipPath" | "mask" => {
                if !self_close {
                    skip += 1;
                }
                continue;
            },
            "g" => {
                let t = attr(tag, "transform").map(parse_transform).unwrap_or(MAT_ID);
                let m = mat_mul(gstack[gtop], t);
                if !self_close && gtop + 1 < gstack.len() {
                    gstack[gtop + 1] = m;
                    gtop += 1;
                }
                continue;
            },
            _ => {},
        }
        if skip > 0 {
            continue;
        }
        let own = attr(tag, "transform").map(parse_transform).unwrap_or(MAT_ID);
        let ctm = mat_mul(gstack[gtop], own);
        let fill = shape_fill(full, prop(tag, "fill"));
        let stroke = prop(tag, "stroke").and_then(parse_color);
        let op = prop(tag, "opacity").map(svg_num).unwrap_or(1.0);
        let alpha = (op * prop(tag, "fill-opacity").map(svg_num).unwrap_or(1.0)).clamp(0.0, 1.0) as f32;
        let salpha = (op * prop(tag, "stroke-opacity").map(svg_num).unwrap_or(1.0)).clamp(0.0, 1.0) as f32;
        let sw = prop(tag, "stroke-width").map(svg_num).unwrap_or(1.0) * libm::sqrt(libm::fabs(ctm[0] * ctm[3] - ctm[1] * ctm[2]));
        match name {
            "use" => {
                let href = attr(tag, "href").or_else(|| attr(tag, "xlink:href"));
                if let Some(href) = href {
                    let id = href.trim_start_matches('#');
                    let ux = attr(tag, "x").map(svg_num).unwrap_or(0.0);
                    let uy = attr(tag, "y").map(svg_num).unwrap_or(0.0);
                    let ctm2 = mat_mul(ctm, [1.0, 0.0, 0.0, 1.0, ux, uy]);
                    if let Some(el) = find_element_by_id(full, id) {
                        // If the target is a container the walker would skip
                        // (symbol/svg) or descend (g), render its inner content
                        // directly under the use's transform.
                        let inner = container_inner(el).unwrap_or(el);
                        svg_render(inner, full, ctm2, buf, w, h, depth + 1, deadline);
                    }
                }
            },
            "rect" => {
                if let Some(col) = fill {
                    let x = attr(tag, "x").map(svg_num).unwrap_or(0.0);
                    let y = attr(tag, "y").map(svg_num).unwrap_or(0.0);
                    let rw = attr(tag, "width").map(svg_num).unwrap_or(0.0);
                    let rh = attr(tag, "height").map(svg_num).unwrap_or(0.0);
                    let mut v = [(x, y), (x + rw, y), (x + rw, y + rh), (x, y + rh)];
                    for p in v.iter_mut() {
                        *p = mat_apply(&ctm, p.0, p.1);
                    }
                    fill_poly_a(buf, w, h, &v, col, alpha);
                }
            },
            "circle" | "ellipse" => {
                if let Some(col) = fill {
                    let cx = attr(tag, "cx").map(svg_num).unwrap_or(0.0);
                    let cy = attr(tag, "cy").map(svg_num).unwrap_or(0.0);
                    let (rx, ry) = if name == "circle" {
                        let r = attr(tag, "r").map(svg_num).unwrap_or(0.0);
                        (r, r)
                    } else {
                        (attr(tag, "rx").map(svg_num).unwrap_or(0.0), attr(tag, "ry").map(svg_num).unwrap_or(0.0))
                    };
                    let mut verts: Vec<(f64, f64)> = Vec::with_capacity(48);
                    let mut a = 0;
                    while a < 48 {
                        let t = a as f64 / 48.0 * 6.2831853;
                        verts.push(mat_apply(&ctm, cx + rx * cos(t), cy + ry * sin(t)));
                        a += 1;
                    }
                    fill_poly_a(buf, w, h, &verts, col, alpha);
                }
            },
            "polygon" | "polyline" => {
                if let Some(pts) = attr(tag, "points") {
                    let mut it = pts.split(|c| c == ' ' || c == ',' || c == '\n').filter(|x| !x.is_empty());
                    let mut verts: Vec<(f64, f64)> = Vec::new();
                    while let (Some(a), Some(b)) = (it.next(), it.next()) {
                        verts.push(mat_apply(&ctm, svg_num(a), svg_num(b)));
                    }
                    if let Some(col) = fill {
                        fill_poly_a(buf, w, h, &verts, col, alpha);
                    }
                    if let Some(col) = stroke {
                        stroke_a(buf, w, h, &verts, col, sw, salpha);
                    }
                }
            },
            "line" => {
                if let Some(col) = stroke {
                    let verts = [
                        mat_apply(&ctm, attr(tag, "x1").map(svg_num).unwrap_or(0.0), attr(tag, "y1").map(svg_num).unwrap_or(0.0)),
                        mat_apply(&ctm, attr(tag, "x2").map(svg_num).unwrap_or(0.0), attr(tag, "y2").map(svg_num).unwrap_or(0.0)),
                    ];
                    stroke_a(buf, w, h, &verts, col, sw, salpha);
                }
            },
            "path" => {
                if let Some(d) = attr(tag, "d") {
                    let mut polys: Vec<Vec<(f64, f64)>> = Vec::new();
                    path_polys(d, &mut polys);
                    for p in polys.iter_mut() {
                        for pt in p.iter_mut() {
                            *pt = mat_apply(&ctm, pt.0, pt.1);
                        }
                        if let Some(col) = fill {
                            fill_poly_a(buf, w, h, p, col, alpha);
                        }
                        if let Some(col) = stroke {
                            stroke_a(buf, w, h, p, col, sw, salpha);
                        }
                    }
                }
            },
            _ => {},
        }
    }
}

/// If `el` is a container (`<g>`, `<symbol>`, `<svg>`), return its inner
/// content (between the open tag's `>` and its closing tag); else None.
fn container_inner(el: &str) -> Option<&str> {
    let nb = el.as_bytes();
    if nb.first() != Some(&b'<') {
        return None;
    }
    let name_end = el[1..].find(|c: char| c == ' ' || c == '\t' || c == '\n' || c == '>' || c == '/')? + 1;
    let name = &el[1..name_end];
    if name != "g" && name != "symbol" && name != "svg" {
        return None;
    }
    let open_end = el.find('>')?;
    if el.as_bytes().get(open_end.wrapping_sub(1)) == Some(&b'/') {
        return Some(""); // self-closing container: nothing inside
    }
    let close = el.rfind("</")?;
    if close > open_end + 1 {
        Some(&el[open_end + 1..close])
    } else {
        Some("")
    }
}

fn stroke_path(px: &mut [u32], w: u32, h: u32, verts: &[(f64, f64)], color: u32) {
    stroke_a(px, w, h, verts, color, 1.0, 1.0)
}

/// A stroke `width` pixels wide: hairlines for thin ones, a filled quad per
/// segment with round joins otherwise.
fn stroke_a(px: &mut [u32], w: u32, h: u32, verts: &[(f64, f64)], color: u32, width: f64, alpha: f32) {
    if width <= 1.5 {
        for seg in verts.windows(2) {
            draw_line_a(px, w, h, seg[0], seg[1], color, alpha);
        }
        return;
    }
    let hw = width / 2.0;
    for seg in verts.windows(2) {
        let (ax, ay) = seg[0];
        let (bx, by) = seg[1];
        let (dx, dy) = (bx - ax, by - ay);
        let len = libm::sqrt(dx * dx + dy * dy);
        if len < 1e-6 {
            continue;
        }
        let (nx, ny) = (-dy / len * hw, dx / len * hw);
        fill_poly_a(px, w, h, &[(ax + nx, ay + ny), (bx + nx, by + ny), (bx - nx, by - ny), (ax - nx, ay - ny)], color, alpha);
    }
    if width >= 3.0 {
        for &(x, y) in verts {
            let mut ring: Vec<(f64, f64)> = Vec::with_capacity(12);
            for k in 0..12 {
                let a = k as f64 / 12.0 * 6.2831853;
                ring.push((x + hw * cos(a), y + hw * sin(a)));
            }
            fill_poly_a(px, w, h, &ring, color, alpha);
        }
    }
}

fn draw_line(px: &mut [u32], w: u32, h: u32, a: (f64, f64), b: (f64, f64), color: u32) {
    draw_line_a(px, w, h, a, b, color, 1.0)
}

fn draw_line_a(px: &mut [u32], w: u32, h: u32, a: (f64, f64), b: (f64, f64), color: u32, alpha: f32) {
    let dx = (b.0 - a.0).abs();
    let dy = (b.1 - a.1).abs();
    // Cap steps: a stroke coordinate far outside the (already small) canvas
    // would otherwise spin this loop millions of times. Anything past the
    // canvas is clipped anyway, so a generous cap costs nothing.
    let steps = dx.max(dy).max(1.0).min(8192.0) as i32;
    let mut t = 0;
    while t <= steps {
        let u = t as f64 / steps as f64;
        let x = (a.0 + (b.0 - a.0) * u) as i32;
        let y = (a.1 + (b.1 - a.1) * u) as i32;
        if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
            let idx = (y as u32 * w + x as u32) as usize;
            px[idx] = if alpha >= 1.0 { color } else { blend(px[idx], color, alpha) };
        }
        t += 1;
    }
}

// Small trig for the ellipse tessellation (range-reduced Taylor, like tls/ling).
fn sin(x: f64) -> f64 {
    let mut t = x % 6.2831853;
    if t > 3.14159265 {
        t -= 6.2831853;
    } else if t < -3.14159265 {
        t += 6.2831853;
    }
    let t2 = t * t;
    t * (1.0 - t2 * (1.0 / 6.0 - t2 * (1.0 / 120.0 - t2 * (1.0 / 5040.0 - t2 / 362880.0))))
}
fn cos(x: f64) -> f64 {
    sin(x + 1.5707963)
}

/// Blit an image to the framebuffer, scaled to fit and centered, on a dark
/// ground (nearest-neighbor). Writes the visible buffer directly.
pub fn show_fullscreen(img: &Image) {
    let fw = framebuffer::width();
    let fh = framebuffer::height();
    if fw == 0 || fh == 0 || img.w == 0 || img.h == 0 {
        return;
    }
    framebuffer::fill_rect(0, 0, fw, fh, 0x0a0a18);
    // Fit within (fw, fh) preserving aspect ratio.
    let mut tw = fw;
    let mut th = img.h * fw / img.w;
    if th > fh {
        th = fh;
        tw = img.w * fh / img.h;
    }
    let ox = (fw - tw) / 2;
    let oy = (fh - th) / 2;
    let mut dy = 0;
    while dy < th {
        let sy = dy * img.h / th;
        let row = (sy * img.w) as usize;
        let mut dx = 0;
        while dx < tw {
            let sx = dx * img.w / tw;
            framebuffer::set_pixel(ox + dx, oy + dy, img.px[row + sx as usize]);
            dx += 1;
        }
        dy += 1;
    }
}

/// A JPEG (baseline or progressive, grey / YCbCr / CMYK) as opaque `0xFFRRGGBB`
/// (zune-jpeg, no_std). Pictures over `max_side` px on a side are refused
/// before decoding (a 2560 px photo is already ~26 MB of pixels here).
pub fn decode_jpeg(data: &[u8], max_side: usize) -> Option<Image> {
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let opts = DecoderOptions::default()
        .set_max_width(max_side)
        .set_max_height(max_side)
        .set_strict_mode(false)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(data, opts);
    let rgb = dec.decode().ok()?;
    let info = dec.info()?;
    let (w, h) = (info.width as usize, info.height as usize);
    // grey pictures stay one byte a pixel whatever colour space is asked for
    let comps = if w == 0 || h == 0 { 0 } else { rgb.len() / (w * h) };
    if comps == 0 {
        return None;
    }
    let mut px = Vec::with_capacity(w * h);
    for p in rgb.chunks_exact(comps).take(w * h) {
        px.push(if comps >= 3 {
            0xFF00_0000 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32
        } else {
            0xFF00_0000 | (p[0] as u32) * 0x01_0101
        });
    }
    Some(Image { w: w as u32, h: h as u32, px })
}

/// A picture from the web by its bytes (PNG, JPEG, SVG, BMP), `0xAARRGGBB`.
pub fn decode_web(data: &[u8]) -> Option<Image> {
    // a web picture of tens of megapixels would not fit the heap's largest block: refused unread
    let fits = |w: u32, h: u32| w > 0 && h > 0 && (w as u64) * (h as u64) <= 8_000_000;
    if data.len() >= 8 && data[..8] == [137, 80, 78, 71, 13, 10, 26, 10] {
        if data.len() < 24 || !fits(be32(data, 16), be32(data, 20)) {
            return None;
        }
        decode_png_rgba(data)
    } else if data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 {
        decode_jpeg(data, 2800)
    } else if data.len() >= 2 && &data[..2] == b"BM" {
        let le = |o: usize| i32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]).unsigned_abs();
        if data.len() < 26 || !fits(le(18), le(22)) {
            return None;
        }
        decode_bmp_rgba(data)
    } else if looks_svg(data) {
        decode_svg_alpha(data, 1024)
    } else {
        None
    }
}

/// The source pixels (and their weights, summing to 1) behind each output
/// pixel along one axis: exact area coverage when shrinking (a pixel half in
/// the box counts half), bilinear between the two nearest when growing.
/// `start[o]..start[o + 1]` indexes `taps` for output `o`.
fn resize_taps(src: u32, dst: u32) -> (Vec<u32>, Vec<(u32, f32)>) {
    let mut start = Vec::with_capacity(dst as usize + 1);
    let mut taps = Vec::with_capacity(dst as usize * 3);
    let r = src as f32 / dst as f32;
    for o in 0..dst {
        start.push(taps.len() as u32);
        if r > 1.0 {
            let (a, b) = (o as f32 * r, (o as f32 + 1.0) * r);
            let i0 = (libm::floorf(a) as u32).min(src - 1);
            let i1 = (libm::ceilf(b) as u32).min(src).max(i0 + 1);
            for i in i0..i1 {
                let wt = (b.min(i as f32 + 1.0) - a.max(i as f32)) / r;
                if wt > 0.0 {
                    taps.push((i, wt));
                }
            }
        } else {
            let c = ((o as f32 + 0.5) * r - 0.5).max(0.0);
            let i = (libm::floorf(c) as u32).min(src - 1);
            let f = if i + 1 < src { (c - i as f32).clamp(0.0, 1.0) } else { 0.0 };
            taps.push((i, 1.0 - f));
            if f > 0.0 {
                taps.push((i + 1, f));
            }
        }
    }
    start.push(taps.len() as u32);
    (start, taps)
}

/// A smoothly scaled copy, alpha kept: area-averaged when shrinking, bilinear
/// when growing. Colours are weighted by their alpha (premultiplied), so the
/// colour of a fully transparent pixel -- usually black -- never bleeds into
/// an icon's edge as a dark fringe.
pub fn resize_rgba(src: &Image, w: u32, h: u32) -> Image {
    let (w, h) = (w.max(1), h.max(1));
    if src.w == 0 || src.h == 0 {
        return Image { w, h, px: vec![0; (w * h) as usize] };
    }
    if (src.w, src.h) == (w, h) {
        return Image { w, h, px: src.px.clone() };
    }
    let (xs, xt) = resize_taps(src.w, w);
    let (ys, yt) = resize_taps(src.h, h);
    // Output rows are independent: bands of them over the cores. The buffer
    // is allocated here, before the jobs.
    let mut px = vec![0u32; (w * h) as usize];
    let out = crate::par::Shared(px.as_mut_ptr());
    let (chunks, per) = crate::par::row_chunks(h as usize, 8);
    crate::par::for_each(chunks, &|c: usize| {
        for y in (c * per) as u32..(((c + 1) * per) as u32).min(h) {
            let dst = unsafe { core::slice::from_raw_parts_mut(out.get().add((y * w) as usize), w as usize) };
            let yr = &yt[ys[y as usize] as usize..ys[y as usize + 1] as usize];
            for x in 0..w {
                let xr = &xt[xs[x as usize] as usize..xs[x as usize + 1] as usize];
                let (mut a, mut r, mut g, mut b) = (0f32, 0f32, 0f32, 0f32);
                for &(sy, wy) in yr {
                    let row = (sy * src.w) as usize;
                    for &(sx, wx) in xr {
                        let p = src.px[row + sx as usize];
                        let pa = (p >> 24) as f32 * wy * wx;
                        if pa <= 0.0 {
                            continue;
                        }
                        a += pa;
                        r += ((p >> 16) & 255) as f32 * pa;
                        g += ((p >> 8) & 255) as f32 * pa;
                        b += (p & 255) as f32 * pa;
                    }
                }
                dst[x as usize] = if a < 0.5 {
                    0
                } else {
                    let ch = |v: f32| ((v / a + 0.5) as u32).min(255);
                    ((a + 0.5) as u32).min(255) << 24 | ch(r) << 16 | ch(g) << 8 | ch(b)
                };
            }
        }
    });
    Image { w, h, px }
}

/// Rounds the corners of `img` in place: an anti-aliased rounded-rectangle
/// alpha mask of corner radius `rad` px (half the side or more: a circle /
/// pill), the edge coverage worked out per pixel the way `px_rrect` draws.
pub fn round_corners(img: &mut Image, rad: f64) {
    let (hx, hy) = (img.w as f64 * 0.5, img.h as f64 * 0.5);
    let rad = rad.min(hx).min(hy);
    if !(rad > 0.0) {
        return;
    }
    for y in 0..img.h {
        let qy = libm::fabs(y as f64 + 0.5 - hy) - (hy - rad);
        if qy <= -1.0 {
            continue;
        }
        for x in 0..img.w {
            let qx = libm::fabs(x as f64 + 0.5 - hx) - (hx - rad);
            if qx <= -1.0 {
                continue;
            }
            let (mx, my) = (qx.max(0.0), qy.max(0.0));
            let d = libm::sqrt(mx * mx + my * my) + qx.max(qy).min(0.0) - rad;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                continue;
            }
            let p = &mut img.px[(y * img.w + x) as usize];
            let a = (((*p >> 24) as f64) * cov + 0.5) as u32;
            *p = if a == 0 { 0 } else { (a.min(255) << 24) | (*p & 0xFF_FFFF) };
        }
    }
}
