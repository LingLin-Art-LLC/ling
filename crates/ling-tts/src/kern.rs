//! The cores the caller lends, and the inner loops.
use alloc::vec;
use alloc::vec::Vec;
#[cfg(target_arch = "x86_64")]
use ling_llm::quant::{simd, SIMD_AVX2, SIMD_VNNI};

/// How the engine uses more than one core. Jobs never allocate, print or wait (they need about 10 KB of stack): they read the inputs
/// and write their own part of the output.
pub trait Par {
    /// Run `f(0) .. f(n-1)`, in any order on any cores; return when all are done.
    fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync));
    /// How many cores `run` uses (it sets how finely work is cut).
    fn cores(&self) -> usize;
    /// Called on the calling core between rounds of jobs (under a millisecond apart on a desktop): a kernel may yield here.
    fn pump(&self) {}
    /// Nobody wants the result any more: the work under way is dropped, and [`crate::Session::step`] returns `None`.
    fn stop(&self) -> bool {
        false
    }
}

/// Everything on the calling core.
pub struct Serial;
impl Par for Serial {
    fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        (0..n).for_each(f)
    }
    fn cores(&self) -> usize {
        1
    }
}

pub(crate) fn run(par: &dyn Par, n: usize, f: &(dyn Fn(usize) + Sync)) {
    par.pump();
    if n <= 1 {
        (0..n).for_each(f)
    } else {
        par.run(n, f)
    }
}

/// A pointer the jobs share; each touches only its own part.
#[derive(Clone, Copy)]
pub(crate) struct Ptr(*mut f32);
unsafe impl Sync for Ptr {}
unsafe impl Send for Ptr {}
impl Ptr {
    pub fn new(s: &mut [f32]) -> Ptr {
        Ptr(s.as_mut_ptr())
    }
    /// SAFETY: the caller keeps the ranges of concurrent jobs disjoint and in bounds
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slice(&self, at: usize, n: usize) -> &mut [f32] {
        core::slice::from_raw_parts_mut(self.0.add(at), n)
    }
    fn add(&self, at: usize) -> *mut f32 {
        self.0.wrapping_add(at)
    }
}

/// Split `x` into rows of `c` floats and run `f` over them, `cost` ~ nanoseconds a row.
pub(crate) fn each_row(par: &dyn Par, x: &mut [f32], c: usize, cost: usize, f: &(dyn Fn(&mut [f32]) + Sync)) {
    let rows = x.len() / c;
    let jobs = (rows * cost / 8000).clamp(1, par.cores() * 2);
    let per = rows.div_ceil(jobs).max(1);
    let p = Ptr::new(x);
    run(par, rows.div_ceil(per), &|j| {
        for r in j * per..((j + 1) * per).min(rows) {
            // SAFETY: every row belongs to one job
            f(unsafe { p.slice(r * c, c) })
        }
    });
}

// ── quantized matrices ──────────────────────────────────────────────────────────

/// A matrix of Q8_0 (f16 scale + 32 bytes) or Q4_0 (f16 scale + 16 bytes: values 0-15 in the low nibbles, 16-31 in the high) blocks.
#[derive(Clone, Copy)]
pub struct Mat<'a> {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) q4: bool,
    pub(crate) row_bytes: usize,
    pub(crate) data: &'a [u8],
}

#[inline(always)]
fn half(h: u16) -> f32 {
    // Both cases are computed and one picked, so loops over this vectorize. No step touches an f32 subnormal: the one-multiply
    // version of this conversion does, and small weights then cost a 150-cycle microcode assist each
    let m = (h & 0x7fff) as u32;
    let small = m as i32 as f32 * 5.960_464_5e-8;
    let v = if m < 0x400 { small.to_bits() } else { (m << 13) + (112 << 23) };
    f32::from_bits(v | ((h & 0x8000) as u32) << 16)
}

#[inline(always)]
fn scale(b: &[u8]) -> f32 {
    half(u16::from_le_bytes([b[0], b[1]]))
}

impl Mat<'_> {
    #[inline]
    fn row(&self, r: usize) -> &[u8] {
        &self.data[r * self.row_bytes..(r + 1) * self.row_bytes]
    }
    /// out += row r
    pub fn add_row(&self, r: usize, out: &mut [f32]) {
        if self.q4 {
            for (b, o) in self.row(r).chunks_exact(18).zip(out.chunks_exact_mut(32)) {
                let d = scale(b);
                for i in 0..16 {
                    o[i] += d * ((b[2 + i] & 15) as f32 - 8.0);
                    o[16 + i] += d * ((b[2 + i] >> 4) as f32 - 8.0);
                }
            }
        } else {
            for (b, o) in self.row(r).chunks_exact(34).zip(out.chunks_exact_mut(32)) {
                let d = scale(b);
                for i in 0..32 {
                    o[i] += d * (b[2 + i] as i8) as f32;
                }
            }
        }
    }
}

/// Vectors of `n` floats and their Q8_0 form.
pub struct Batch {
    n: usize,
    pub x: Vec<f32>,
    q: Vec<i8>,
    d: Vec<f32>,
}

impl Batch {
    pub fn new(max: usize, n: usize) -> Batch {
        Batch { n, x: vec![0.0; max * n], q: vec![0; max * n], d: vec![0.0; max * n / 32] }
    }
    fn quantize(&mut self, b: usize) {
        for ((x, q), d) in self.x[..b * self.n].chunks_exact(32).zip(self.q.chunks_exact_mut(32)).zip(&mut self.d) {
            let mut m = [0.0f32; 4];
            for c in x.chunks_exact(4) {
                for i in 0..4 {
                    let a = f32::from_bits(c[i].to_bits() & 0x7fff_ffff);
                    m[i] = if a > m[i] { a } else { m[i] };
                }
            }
            let a = m[0].max(m[1]).max(m[2]).max(m[3]);
            *d = a / 127.0;
            let id = if a > 1e-30 { 127.0 / a } else { 0.0 };
            for i in 0..32 {
                // adding 1.5 * 2^23 leaves the rounded integer in the low bits
                q[i] = (x[i] * id + 12582912.0).to_bits() as i8;
            }
        }
    }
}

fn dot_portable(row: &[u8], q4: bool, x: &[i8], dx: &[f32]) -> f32 {
    let mut sum = 0.0;
    for ((b, x), dx) in row.chunks_exact(if q4 { 18 } else { 34 }).zip(x.chunks_exact(32)).zip(dx) {
        let mut acc = 0i32;
        if q4 {
            for i in 0..16 {
                acc += ((b[2 + i] & 15) as i32 - 8) * x[i] as i32 + ((b[2 + i] >> 4) as i32 - 8) * x[16 + i] as i32;
            }
        } else {
            for i in 0..32 {
                acc += (b[2 + i] as i8 as i16 * x[i] as i16) as i32;
            }
        }
        sum += scale(b) * dx * acc as f32;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
macro_rules! dot_x86 {
    ($name:ident, $feat:literal, |$ax:ident, $sw:ident| $sum:expr) => {
        #[target_feature(enable = $feat)]
        unsafe fn $name<const Q4: bool>(row: &[u8], x: &[i8], dx: &[f32]) -> f32 {
            use core::arch::x86_64::*;
            let bb = if Q4 { 18 } else { 34 };
            let nb = (row.len() / bb).min(x.len() / 32).min(dx.len());
            let (mut acc, mut acc1) = (_mm256_setzero_ps(), _mm256_setzero_ps());
            for b in 0..nb {
                let p = row.as_ptr().add(b * bb);
                let w = if Q4 {
                    let v = _mm_loadu_si128(p.add(2) as *const __m128i);
                    let v = _mm256_set_m128i(_mm_srli_epi16::<4>(v), v);
                    _mm256_sub_epi8(_mm256_and_si256(v, _mm256_set1_epi8(15)), _mm256_set1_epi8(8))
                } else {
                    _mm256_loadu_si256(p.add(2) as *const __m256i)
                };
                let x = _mm256_loadu_si256(x.as_ptr().add(b * 32) as *const __m256i);
                // unsigned x signed bytes: |x| times w with x's sign; |x|, |w| <= 127, so the i16 pair sums hold
                let ($ax, $sw) = (_mm256_sign_epi8(x, x), _mm256_sign_epi8(w, x));
                let s = _mm256_cvtepi32_ps($sum);
                // In asm because LLVM loads the scale by vpinsrw into the accumulator's register, a false dependency that makes every
                // block wait for the one before (20 cycles a block instead of 3)
                let h: __m128;
                core::arch::asm!("vmovd {h}, {r:e}", "vcvtph2ps {h}, {h}", r = in(reg) (p as *const u16).read_unaligned() as u32, h = out(xmm_reg) h, options(pure, nomem, nostack, preserves_flags));
                let d = _mm_cvtss_f32(h) * *dx.get_unchecked(b);
                // two sums, taking turns
                (acc, acc1) = (acc1, _mm256_fmadd_ps(_mm256_set1_ps(d), s, acc));
            }
            let acc = _mm256_add_ps(acc, acc1);
            let s = _mm_add_ps(_mm256_castps256_ps128(acc), _mm256_extractf128_ps::<1>(acc));
            let s = _mm_add_ps(s, _mm_movehl_ps(s, s));
            _mm_cvtss_f32(_mm_add_ss(s, _mm_movehdup_ps(s)))
        }
    };
}
#[cfg(target_arch = "x86_64")]
dot_x86!(dot_avx2, "avx2,fma,f16c", |ax, sw| _mm256_madd_epi16(_mm256_maddubs_epi16(ax, sw), _mm256_set1_epi16(1)));
#[cfg(target_arch = "x86_64")]
dot_x86!(dot_vnni, "avx512f,avx512vl,avx512bw,avx512vnni,avx2,fma,f16c", |ax, sw| _mm256_dpbusd_epi32(_mm256_setzero_si256(), ax, sw));

#[inline]
fn dot(row: &[u8], q4: bool, x: &[i8], dx: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: set_simd's caller checked the CPU and the OS state
    unsafe {
        match (simd(), q4) {
            (SIMD_VNNI, true) => return dot_vnni::<true>(row, x, dx),
            (SIMD_VNNI, false) => return dot_vnni::<false>(row, x, dx),
            (SIMD_AVX2, true) => return dot_avx2::<true>(row, x, dx),
            (SIMD_AVX2, false) => return dot_avx2::<false>(row, x, dx),
            _ => {}
        }
    }
    dot_portable(row, q4, x, dx)
}

/// For every matrix `w` with its output `o`: `o[t * w.rows + r] = w[r] . x[t]`, `t < b`. One round of jobs for all of them (up to 3).
pub fn mul(par: &dyn Par, x: &mut Batch, b: usize, ws: &mut [(&Mat, &mut [f32])]) {
    x.quantize(b);
    let (n, nb) = (x.n, x.n / 32);
    let total: usize = ws.iter().map(|w| w.0.rows).sum();
    let per = total.div_ceil(par.cores() * 4).max(16);
    let mut outs = [(0usize, 0usize, None::<(&Mat, Ptr)>); 3];
    let mut at = 0;
    assert!(ws.len() <= outs.len());
    for (slot, (w, o)) in outs.iter_mut().zip(ws.iter_mut()) {
        assert!(o.len() >= b * w.rows && w.cols == n);
        *slot = (at, at + w.rows, Some((*w, Ptr::new(o))));
        at += w.rows;
    }
    let (q, d) = (&x.q, &x.d);
    run(par, total.div_ceil(per), &|j| {
        for (w0, w1, w) in &outs {
            let Some((w, o)) = w else { continue };
            for r in (j * per).max(*w0)..((j + 1) * per).min(*w1) {
                let r = r - w0;
                let row = w.row(r);
                for t in 0..b {
                    let v = dot(row, w.q4, &q[t * n..(t + 1) * n], &d[t * nb..(t + 1) * nb]);
                    // SAFETY: one job per row
                    unsafe { *o.add(t * w.rows + r) = v };
                }
            }
        }
    });
}

// ── f16-panel convolutions ──────────────────────────────────────────────────────

/// A 1-D convolution's weights, `[panel of 16 outputs][tap, oldest first][input][16]`.
#[derive(Clone, Copy)]
pub struct Panels<'a> {
    pub(crate) w: &'a [u16],
    pub(crate) panels: usize,
    pub(crate) taps: usize,
    pub(crate) ci: usize,
}

/// inputs per widened block
const KC: usize = 128;

/// `R` rows: c[r][0..16] += sum_k a[r][k] * b[k][0..16]
#[inline(always)]
unsafe fn tile_portable<const R: usize>(k: usize, a: &[*const f32; 6], b: *const f32, c: &[*mut f32; 6]) {
    let mut acc = [[0.0f32; 16]; R];
    for i in 0..k {
        for r in 0..R {
            let v = *a[r].add(i);
            for l in 0..16 {
                acc[r][l] += v * *b.add(i * 16 + l);
            }
        }
    }
    for r in 0..R {
        for l in 0..16 {
            *c[r].add(l) += acc[r][l];
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn tile_avx2<const R: usize>(k: usize, a: &[*const f32; 6], b: *const f32, c: &[*mut f32; 6]) {
    use core::arch::x86_64::*;
    let mut acc = [[_mm256_setzero_ps(); 2]; R];
    for i in 0..k {
        let (b0, b1) = (_mm256_loadu_ps(b.add(i * 16)), _mm256_loadu_ps(b.add(i * 16 + 8)));
        for r in 0..R {
            let v = _mm256_broadcast_ss(&*a[r].add(i));
            acc[r][0] = _mm256_fmadd_ps(v, b0, acc[r][0]);
            acc[r][1] = _mm256_fmadd_ps(v, b1, acc[r][1]);
        }
    }
    for r in 0..R {
        _mm256_storeu_ps(c[r], _mm256_add_ps(_mm256_loadu_ps(c[r]), acc[r][0]));
        _mm256_storeu_ps(c[r].add(8), _mm256_add_ps(_mm256_loadu_ps(c[r].add(8)), acc[r][1]));
    }
}

macro_rules! tiles {
    ($f:ident, $rows:expr, $k:expr, $a:expr, $b:expr, $c:expr) => {
        match $rows {
            6 => $f::<6>($k, $a, $b, $c),
            5 => $f::<5>($k, $a, $b, $c),
            4 => $f::<4>($k, $a, $b, $c),
            3 => $f::<3>($k, $a, $b, $c),
            2 => $f::<2>($k, $a, $b, $c),
            _ => $f::<1>($k, $a, $b, $c),
        }
    };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn widen_avx2(s: &[u16], d: &mut [f32]) {
    use core::arch::x86_64::*;
    for (s, d) in s.chunks_exact(8).zip(d.chunks_exact_mut(8)) {
        _mm256_storeu_ps(d.as_mut_ptr(), _mm256_cvtph_ps(_mm_loadu_si128(s.as_ptr() as *const __m128i)));
    }
}

fn avx() -> bool {
    #[cfg(target_arch = "x86_64")]
    return simd() >= SIMD_AVX2;
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// f16 to f32 (a multiple of 8 values)
fn widen(avx: bool, s: &[u16], d: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    if avx {
        // SAFETY: set_simd's caller checked the CPU and the OS state
        return unsafe { widen_avx2(s, d) };
    }
    let _ = avx;
    d.iter_mut().zip(s).for_each(|(d, s)| *d = half(*s));
}

/// `out` row `t * ws.len() + j` += convolution `ws[j]` (dilation `dil`) over the `rows` newest rows of `x`, whose older rows come first
/// (all the convolutions have one shape; a transposed convolution is one of them per output phase). `out` rows are `16 * panels` wide.
pub fn conv(par: &dyn Par, ws: &[Panels], x: &[f32], rows: usize, dil: usize, out: &mut [f32]) {
    let Panels { panels, taps, ci, .. } = ws[0];
    let (np, width) = (ws.len(), panels * 16);
    let hist = (taps - 1) * dil;
    assert!(x.len() >= (hist + rows) * ci && out.len() >= rows * np * width);
    assert!(ws.iter().all(|w| w.panels == panels && w.taps == taps && w.ci == ci));
    let x = &x[x.len() - (hist + rows) * ci..];
    // cut by rows while a job keeps enough of them to pay for widening the weights, then by panels
    let jobs = ((rows * taps * ci * width * np) >> 17).clamp(1, par.cores() * 3).div_ceil(np);
    let rg = jobs.min(rows / 24).max(1);
    let rper = rows.div_ceil(rg).next_multiple_of(6);
    let pper = panels.div_ceil(jobs.div_ceil(rg));
    let pg = panels.div_ceil(pper);
    let o = Ptr::new(out);
    let avx = avx();
    run(par, np * rg * pg, &|j| {
        let (ph, rj, pj) = (j / (rg * pg), j / pg % rg, j % pg);
        let (r0, r1) = ((rj * rper).min(rows), ((rj + 1) * rper).min(rows));
        let mut b = [0.0f32; KC * 16];
        for p in pj * pper..((pj + 1) * pper).min(panels) {
            for tap in 0..taps {
                for k0 in (0..ci).step_by(KC) {
                    let k = KC.min(ci - k0);
                    let at = ((p * taps + tap) * ci + k0) * 16;
                    widen(avx, &ws[ph].w[at..at + k * 16], &mut b);
                    for t in (r0..r1).step_by(6) {
                        let n = (r1 - t).min(6);
                        let mut a = [core::ptr::null(); 6];
                        let mut c = [core::ptr::null_mut(); 6];
                        // SAFETY: the rows lie inside `x` and `out` (asserted above); each (phase, row, panel) belongs to one job
                        unsafe {
                            for r in 0..n {
                                a[r] = x.as_ptr().add((t + r + tap * dil) * ci + k0);
                                c[r] = o.add(((t + r) * np + ph) * width + p * 16);
                            }
                            #[cfg(target_arch = "x86_64")]
                            if avx {
                                tiles!(tile_avx2, n, k, &a, b.as_ptr(), &c);
                                continue;
                            }
                            tiles!(tile_portable, n, k, &a, b.as_ptr(), &c);
                        }
                    }
                }
            }
        }
    });
}

// ── element-wise functions, written so the compiler vectorizes them ─────────────

/// the nearest integer, as a float and as bits with the integer at the bottom (|x| < 2^22)
#[inline(always)]
fn nearest(x: f32) -> (f32, u32) {
    let t = x + 12582912.0;
    (t - 12582912.0, t.to_bits())
}

/// e^x, clamped to [-87, 88]
#[inline(always)]
pub fn exp(x: f32) -> f32 {
    let x = if x < -87.0 { -87.0 } else { x };
    let x = if x > 88.0 { 88.0 } else { x };
    let (n, i) = nearest(x * core::f32::consts::LOG2_E);
    let r = x - n * 0.693_359_4 + n * 2.121_944_4e-4;
    let p = 1.0 + r * (1.0 + r * (0.5 + r * (0.166_666_67 + r * (0.041_666_67 + r * (0.008_333_33 + r * 0.001_388_89)))));
    p * f32::from_bits((i.wrapping_add(127)) << 23)
}

/// sin(x)^2 (period pi)
#[inline(always)]
pub fn sin2(x: f32) -> f32 {
    let (n, _) = nearest(x * core::f32::consts::FRAC_1_PI);
    let r = x - n * 3.140_625 - n * 9.676_536e-4;
    let z = r * r;
    let s = r * (1.0 + z * (-0.166_666_67 + z * (0.008_333_33 + z * (-1.984_127e-4 + z * (2.755_73e-6 - z * 2.505_2e-8)))));
    s * s
}

#[inline(always)]
fn snake_body(x: &mut [f32], a: &[f32], r: &[f32]) {
    for ((x, a), r) in x.iter_mut().zip(a).zip(r) {
        *x += r * sin2(*x * a);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn snake_avx2(x: &mut [f32], a: &[f32], r: &[f32]) {
    snake_body(x, a, r)
}

/// x += r sin(a x)^2
pub fn snake(x: &mut [f32], a: &[f32], r: &[f32]) {
    #[cfg(target_arch = "x86_64")]
    if avx() {
        // SAFETY: set_simd's caller checked the CPU and the OS state
        return unsafe { snake_avx2(x, a, r) };
    }
    snake_body(x, a, r)
}

/// g = silu(g) * u
pub fn silu_gate(g: &mut [f32], u: &[f32]) {
    for (g, u) in g.iter_mut().zip(u) {
        *g = *g / (1.0 + exp(-*g)) * u;
    }
}

pub fn softmax(x: &mut [f32]) {
    let m = x.iter().fold(f32::NEG_INFINITY, |a, b| if *b > a { *b } else { a });
    x.iter_mut().for_each(|v| *v = exp(*v - m));
    let inv = 1.0 / x.iter().sum::<f32>();
    x.iter_mut().for_each(|v| *v *= inv);
}

pub fn rmsnorm(x: &[f32], w: &[f32], eps: f32, out: &mut [f32]) {
    let inv = 1.0 / libm::sqrtf(ling_llm::quant::dot_f32(x, x) / x.len() as f32 + eps);
    for ((o, x), w) in out.iter_mut().zip(x).zip(w) {
        *o = x * inv * w;
    }
}

/// Append one position's rotary embedding angles: (cos, sin) per pair (i, i + half).
pub fn rope_table(pos: usize, base: f32, half: usize, out: &mut Vec<(f32, f32)>) {
    out.extend((0..half).map(|i| {
        let a = pos as f32 * libm::powf(base, -(i as f32) / half as f32);
        (libm::cosf(a), libm::sinf(a))
    }));
}

pub fn rope(v: &mut [f32], cs: &[(f32, f32)]) {
    let (a, b) = v.split_at_mut(cs.len());
    for ((a, b), (c, s)) in a.iter_mut().zip(b).zip(cs) {
        (*a, *b) = (*a * c - *b * s, *a * s + *b * c);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn functions_match_std() {
        for i in -8000..8000 {
            let x = i as f32 * 0.01;
            assert!((exp(x) / x.exp() - 1.0).abs() < 1e-5, "exp {x}");
            let s = (x as f64).sin().powi(2) as f32;
            assert!((sin2(x) - s).abs() < 3e-5, "sin2 {x}: {} {s}", sin2(x));
        }
        for (h, f) in [(0x3c00u16, 1.0f32), (0xc000, -2.0), (0x0001, 5.9604645e-8), (0, 0.0), (0x7bff, 65504.0)] {
            assert_eq!(half(h), f);
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_matches_portable() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut s = 1u32;
        let mut rnd = || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 16) as i32 % 255 - 127
        };
        let x: Vec<i8> = (0..256).map(|_| rnd() as i8).collect();
        let dx: Vec<f32> = (0..8).map(|i| 0.01 + i as f32 * 0.001).collect();
        for q4 in [false, true] {
            let mut row = Vec::new();
            for _ in 0..8 {
                row.extend(0x2c00u16.to_le_bytes());
                row.extend((0..if q4 { 16 } else { 32 }).map(|_| rnd() as u8));
            }
            let want = dot_portable(&row, q4, &x, &dx);
            let got = unsafe { if q4 { dot_avx2::<true>(&row, &x, &dx) } else { dot_avx2::<false>(&row, &x, &dx) } };
            assert!((want - got).abs() < 1e-3 * (1.0 + want.abs()), "{want} {got}");
        }
    }
}
