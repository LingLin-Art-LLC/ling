//! The compute kernels of the Whisper engine, and the hook that lends it cores.
//!
//! AVX2 + FMA + F16C are used only after [`set_avx2`]`(true)`: the caller knows whether the CPU has them *and* the OS enabled the YMM
//! state. Otherwise the build's baseline is used (SSE2 on x86-64, NEON on AArch64, plain scalar code on a soft-float target).
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};

/// Cores lent by the caller. `run` calls `job(0) .. job(jobs - 1)`, in any order, on any cores, and returns when all are done.
/// The jobs never allocate, never block and never call back into the host; they need under 8 KiB of stack.
pub trait Par {
    /// how many jobs can run at the same time at most (the engine keeps that many scratch buffers; 64 at most are used)
    fn cores(&self) -> usize;
    fn run(&self, jobs: usize, job: &(dyn Fn(usize) + Sync));
}

/// Everything in order on the calling core.
pub struct Serial;
impl Par for Serial {
    fn cores(&self) -> usize {
        1
    }
    fn run(&self, jobs: usize, job: &(dyn Fn(usize) + Sync)) {
        (0..jobs).for_each(job)
    }
}

/// Host tests and tools: a small pool of std threads that spin for a moment, then sleep.
#[cfg(feature = "std")]
pub struct Threads {
    n: usize,
    sh: std::sync::Arc<Pool>,
}
#[cfg(feature = "std")]
#[derive(Default)]
struct Pool {
    // (round, jobs, the job with its lifetime erased); round = usize::MAX ends the workers
    work: std::sync::Mutex<(usize, usize, Option<&'static (dyn Fn(usize) + Sync)>)>,
    wake: std::sync::Condvar,
    round: core::sync::atomic::AtomicUsize,
    next: core::sync::atomic::AtomicUsize,
    busy: core::sync::atomic::AtomicUsize,
}
#[cfg(feature = "std")]
impl Threads {
    pub fn new(n: usize) -> Threads {
        let sh = std::sync::Arc::new(Pool::default());
        for _ in 1..n {
            let p = sh.clone();
            std::thread::spawn(move || {
                let mut seen = 0;
                loop {
                    for _ in 0..20_000 {
                        if p.round.load(Acquire) != seen {
                            break;
                        }
                        core::hint::spin_loop();
                    }
                    let mut g = p.work.lock().unwrap();
                    while g.0 == seen {
                        g = p.wake.wait(g).unwrap();
                    }
                    let (round, jobs, job) = *g;
                    drop(g);
                    if round == usize::MAX {
                        return;
                    }
                    seen = round;
                    if let Some(job) = job {
                        p.drain(jobs, job);
                    }
                    p.busy.fetch_sub(1, Release);
                }
            });
        }
        Threads { n: n.max(1), sh }
    }
}
#[cfg(feature = "std")]
impl Pool {
    fn drain(&self, jobs: usize, job: &(dyn Fn(usize) + Sync)) {
        loop {
            let i = self.next.fetch_add(1, AcqRel);
            if i >= jobs {
                return;
            }
            job(i)
        }
    }
    fn post(&self, round: usize, jobs: usize, job: Option<&'static (dyn Fn(usize) + Sync)>) {
        *self.work.lock().unwrap() = (round, jobs, job);
        self.round.store(round, Release);
        self.wake.notify_all();
    }
}
#[cfg(feature = "std")]
impl Drop for Threads {
    fn drop(&mut self) {
        self.sh.post(usize::MAX, 0, None)
    }
}
#[cfg(feature = "std")]
impl Par for Threads {
    fn cores(&self) -> usize {
        self.n
    }
    fn run(&self, jobs: usize, job: &(dyn Fn(usize) + Sync)) {
        let p = &self.sh;
        p.next.store(0, Relaxed);
        p.busy.store(self.n - 1, Release);
        // SAFETY: this call returns only after every worker is done with the job
        let j: &'static (dyn Fn(usize) + Sync) = unsafe { core::mem::transmute(job) };
        p.post(p.round.load(Relaxed) + 1, jobs, Some(j));
        p.drain(jobs, job);
        while p.busy.load(Acquire) != 0 {
            core::hint::spin_loop();
        }
    }
}

static AVX2: AtomicBool = AtomicBool::new(false);

/// Allow the AVX2 kernels: only when the CPU has AVX2 + FMA + F16C and the OS saves the YMM state (XCR0 bits 1-2).
pub fn set_avx2(on: bool) {
    AVX2.store(on, Relaxed)
}
pub fn avx2() -> bool {
    cfg!(all(target_arch = "x86_64", target_feature = "sse2")) && AVX2.load(Relaxed)
}
/// Host: look for AVX2 + FMA + F16C and switch them on.
#[cfg(all(any(feature = "std", test), target_arch = "x86_64"))]
pub fn detect() -> bool {
    set_avx2(std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") && std::is_x86_feature_detected!("f16c"));
    avx2()
}

/// Scratch buffers handed to running jobs.
pub(crate) struct Slots {
    free: AtomicU64,
}
impl Slots {
    pub fn new(n: usize) -> Slots {
        Slots { free: AtomicU64::new(if n >= 64 { !0 } else { (1 << n) - 1 }) }
    }
    pub fn claim(&self) -> usize {
        loop {
            let b = self.free.load(Acquire);
            if b != 0 && self.free.compare_exchange_weak(b, b & (b - 1), AcqRel, Relaxed).is_ok() {
                return b.trailing_zeros() as usize;
            }
            core::hint::spin_loop();
        }
    }
    pub fn release(&self, i: usize) {
        self.free.fetch_or(1 << i, Release);
    }
}

/// A pointer shared with the job cores; every job touches only its own part.
#[derive(Clone, Copy)]
pub(crate) struct P<T>(pub *mut T);
unsafe impl<T> Sync for P<T> {}
unsafe impl<T> Send for P<T> {}
impl<T> P<T> {
    #[inline(always)]
    pub fn at(&self, i: usize) -> *mut T {
        self.0.wrapping_add(i)
    }
}

/// f16 bits to f32 (finite values), branch-free so it vectorises.
#[inline(always)]
pub fn h2f(h: u16) -> f32 {
    let m = f32::from_bits(((h & 0x7fff) as u32) << 13) * f32::from_bits(0x7780_0000);
    f32::from_bits(m.to_bits() | ((h as u32 & 0x8000) << 16))
}

/// `exp` for x <= 88, vectorisable. 0 below -50: the results get multiplied on, and denormals would cost hundreds of cycles each.
#[inline(always)]
fn expv(x0: f32) -> f32 {
    let x = if x0 < -50.0 { -50.0 } else { x0 };
    const MAGIC: f32 = 12582912.0; // 1.5 * 2^23: adding it rounds to an integer held in the low bits
    let n = x * core::f32::consts::LOG2_E + MAGIC;
    let k = n.to_bits().wrapping_sub(MAGIC.to_bits());
    let n = n - MAGIC;
    let r = x - n * 0.693_359_4 + n * 2.121_944_4e-4;
    let p = 1.0 + r * (1.0 + r * (0.5 + r * (0.166_666_67 + r * (0.041_666_67 + r * (0.008_333_33 + r * 0.001_388_9)))));
    let e = f32::from_bits(p.to_bits().wrapping_add(k << 23));
    if x0 < -50.0 {
        0.0
    } else {
        e
    }
}

/// The same body compiled for the baseline and for AVX2.
macro_rules! dual {
    ($(#[$m:meta])* $name:ident, $wide:ident, ($($a:ident : $t:ty),*) $body:block) => {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
        #[target_feature(enable = "avx2,fma,f16c")]
        unsafe fn $wide($($a: $t),*) $body
        $(#[$m])*
        pub(crate) fn $name($($a: $t),*) {
            #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
            if AVX2.load(Relaxed) {
                // SAFETY: set_avx2's caller vouched for the features
                return unsafe { $wide($($a),*) };
            }
            $body
        }
    };
}

dual!(/// softmax of `x * scale`, in place
softmax, softmax_avx2, (x: &mut [f32], scale: f32) {
    let mut mx = [f32::MIN; 16];
    let mut it = x.chunks_exact(16);
    for c in &mut it {
        for i in 0..16 {
            mx[i] = if c[i] > mx[i] { c[i] } else { mx[i] };
        }
    }
    let m = it.remainder().iter().chain(mx.iter()).fold(f32::MIN, |a, &b| if b > a { b } else { a });
    let mut s = [0f32; 16];
    let mut it = x.chunks_exact_mut(16);
    for c in &mut it {
        for i in 0..16 {
            c[i] = expv((c[i] - m) * scale);
            s[i] += c[i];
        }
    }
    let mut sum = s.iter().sum::<f32>();
    for v in it.into_remainder() {
        *v = expv((*v - m) * scale);
        sum += *v;
    }
    let inv = 1.0 / sum;
    for v in x.iter_mut() {
        *v *= inv;
    }
});

dual!(/// the exact (erf) GELU; the erf is Abramowitz & Stegun 7.1.26, good to 2e-7
gelu, gelu_avx2, (x: &mut [f32]) {
    for v in x.iter_mut() {
        let a = f32::from_bits(v.to_bits() & 0x7fff_ffff);
        let z = a * core::f32::consts::FRAC_1_SQRT_2;
        let t = 1.0 / (1.0 + 0.327_591_1 * z);
        // 1 - erf(z) for z >= 0
        let q = t * (0.254_829_6 + t * (-0.284_496_74 + t * (1.421_413_8 + t * (-1.453_152 + t * 1.061_405_4)))) * expv(-z * z);
        // gelu(a) = a - a * q / 2 for a >= 0, and gelu(-a) = gelu(a) - a
        let g = 0.5 * a * q;
        *v = if *v < 0.0 { -g } else { a - g };
    }
});

dual!(/// `y += x`
add, add_avx2, (y: &mut [f32], x: &[f32]) {
    for (a, b) in y.iter_mut().zip(x) {
        *a += *b;
    }
});

dual!(/// layer norm of one row (a multiple of 16 long) into `d`
layer_norm, layer_norm_avx2, (s: &[f32], w: &[f32], b: &[f32], d: &mut [f32]) {
    let n = s.len();
    let (mut a, mut q) = ([0f32; 16], [0f32; 16]);
    for c in s.chunks_exact(16) {
        for i in 0..16 {
            a[i] += c[i];
        }
    }
    let mean = a.iter().sum::<f32>() / n as f32;
    for c in s.chunks_exact(16) {
        for i in 0..16 {
            q[i] += (c[i] - mean) * (c[i] - mean);
        }
    }
    let k = 1.0 / libm::sqrtf(q.iter().sum::<f32>() / n as f32 + 1e-5);
    for (((d, s), w), b) in d.iter_mut().zip(s).zip(w).zip(b) {
        *d = (*s - mean) * k * *w + *b;
    }
});

dual!(/// f16 to f32
widen, widen_avx2, (s: &[[u8; 2]], d: &mut [f32]) {
    for (a, b) in d.iter_mut().zip(s) {
        *a = h2f(u16::from_le_bytes(*b));
    }
});

// ── the GEMM micro-kernels: R rows of A (R x k) times one panel (k x 16) ─────

/// rows per micro-kernel call
#[inline]
pub(crate) fn mr() -> usize {
    if cfg!(target_arch = "aarch64") || avx2() {
        6
    } else {
        2
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn mk_avx2<const R: usize, const HALF: bool>(k: usize, a: *const f32, lda: usize, p: *const u8, acc: &mut [[f32; 16]; 6]) {
    use core::arch::x86_64::*;
    let mut c = [[_mm256_setzero_ps(); 2]; R];
    for i in 0..k {
        let (b0, b1) = if HALF {
            let q = p.add(i * 32);
            (_mm256_cvtph_ps(_mm_loadu_si128(q as _)), _mm256_cvtph_ps(_mm_loadu_si128(q.add(16) as _)))
        } else {
            let q = p.add(i * 64) as *const f32;
            (_mm256_loadu_ps(q), _mm256_loadu_ps(q.add(8)))
        };
        for r in 0..R {
            let x = _mm256_broadcast_ss(&*a.add(r * lda + i));
            c[r][0] = _mm256_fmadd_ps(x, b0, c[r][0]);
            c[r][1] = _mm256_fmadd_ps(x, b1, c[r][1]);
        }
    }
    for r in 0..R {
        _mm256_storeu_ps(acc[r].as_mut_ptr(), c[r][0]);
        _mm256_storeu_ps(acc[r].as_mut_ptr().add(8), c[r][1]);
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn mk_base<const R: usize, const HALF: bool>(k: usize, a: *const f32, lda: usize, p: *const u8, acc: &mut [[f32; 16]; 6]) {
    use core::arch::aarch64::*;
    let mut c = [[vdupq_n_f32(0.0); 4]; R];
    let mut t = [0f32; 16];
    for i in 0..k {
        let q = if HALF {
            let h = &*(p.add(i * 32) as *const [[u8; 2]; 16]);
            for j in 0..16 {
                t[j] = h2f(u16::from_le_bytes(h[j]));
            }
            t.as_ptr()
        } else {
            p.add(i * 64) as *const f32
        };
        let b = [vld1q_f32(q), vld1q_f32(q.add(4)), vld1q_f32(q.add(8)), vld1q_f32(q.add(12))];
        for r in 0..R {
            let x = *a.add(r * lda + i);
            for j in 0..4 {
                c[r][j] = vfmaq_n_f32(c[r][j], b[j], x);
            }
        }
    }
    for r in 0..R {
        for j in 0..4 {
            vst1q_f32(acc[r].as_mut_ptr().add(j * 4), c[r][j]);
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
unsafe fn mk_base<const R: usize, const HALF: bool>(k: usize, a: *const f32, lda: usize, p: *const u8, acc: &mut [[f32; 16]; 6]) {
    let mut c = [[0f32; 16]; R];
    for i in 0..k {
        let b: [f32; 16] = if HALF {
            let h = &*(p.add(i * 32) as *const [[u8; 2]; 16]);
            core::array::from_fn(|j| h2f(u16::from_le_bytes(h[j])))
        } else {
            *(p.add(i * 64) as *const [f32; 16])
        };
        for r in 0..R {
            let x = *a.add(r * lda + i);
            for j in 0..16 {
                c[r][j] += x * b[j];
            }
        }
    }
    acc[..R].copy_from_slice(&c);
}

/// `rows` rows of A times one panel into `out` (`cols` <= 16 real columns), plus the bias when there is one.
///
/// SAFETY: `a` holds rows x k (stride `lda`), `p` k x 16 f32 (aligned; or f16, unaligned, when `half`), `out` rows x cols (stride
/// `ldo`), `bias` is null or `cols` long.
pub(crate) unsafe fn tile(rows: usize, k: usize, a: *const f32, lda: usize, p: *const u8, half: bool, bias: *const f32, out: *mut f32, ldo: usize, cols: usize) {
    type Mk = unsafe fn(usize, *const f32, usize, *const u8, &mut [[f32; 16]; 6]);
    macro_rules! pick {
        ($f:ident) => {{
            const T: [[Mk; 2]; 6] = [
                [$f::<1, false>, $f::<1, true>],
                [$f::<2, false>, $f::<2, true>],
                [$f::<3, false>, $f::<3, true>],
                [$f::<4, false>, $f::<4, true>],
                [$f::<5, false>, $f::<5, true>],
                [$f::<6, false>, $f::<6, true>],
            ];
            T[rows - 1][half as usize]
        }};
    }
    let mut acc = [[0f32; 16]; 6];
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    let f: Mk = if avx2() { pick!(mk_avx2) } else { pick!(mk_base) };
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
    let f: Mk = pick!(mk_base);
    f(k, a, lda, p, &mut acc);
    for r in 0..rows {
        let o = out.add(r * ldo);
        for j in 0..cols {
            *o.add(j) = acc[r][j] + if bias.is_null() { 0.0 } else { *bias.add(j) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maths() {
        for wide in [false, true] {
            #[cfg(target_arch = "x86_64")]
            if wide && !detect() {
                continue;
            }
            if !wide {
                set_avx2(false);
            }
            let mut x: std::vec::Vec<f32> = (-400..400).map(|i| i as f32 / 40.0).collect();
            let src = x.clone();
            gelu(&mut x);
            for (a, s) in x.iter().zip(&src) {
                let want = 0.5 * *s as f64 * (1.0 + libm::erf(*s as f64 / 2f64.sqrt()));
                assert!((*a as f64 - want).abs() < 3e-6, "gelu({s}) = {a}, not {want}");
            }
            let mut x = src.clone();
            softmax(&mut x, 0.5);
            let z: f64 = src.iter().map(|v| (*v as f64 * 0.5).exp()).sum();
            for (a, s) in x.iter().zip(&src) {
                assert!((*a as f64 - (*s as f64 * 0.5).exp() / z).abs() < 1e-6);
            }
            // a tile of every height, f32 and f16
            let (k, n) = (37, 16);
            let a: std::vec::Vec<f32> = (0..6 * k).map(|i| ((i * 7919) % 101) as f32 / 50.0 - 1.0).collect();
            let h: std::vec::Vec<[u8; 2]> = (0..k * n).map(|i| (0x3000u16 + (i as u16 * 37) % 0x0c00 + ((i as u16 & 1) << 15)).to_le_bytes()).collect();
            let mut f = std::vec![0f32; k * n];
            widen(&h, &mut f);
            for rows in 1..=6 {
                for half in [false, true] {
                    let mut o = [[0f32; 16]; 6];
                    let p = if half { h.as_ptr() as *const u8 } else { f.as_ptr() as *const u8 };
                    unsafe { tile(rows, k, a.as_ptr(), k, p, half, core::ptr::null(), o[0].as_mut_ptr(), 16, 16) };
                    for r in 0..rows {
                        for j in 0..n {
                            let want: f64 = (0..k).map(|i| a[r * k + i] as f64 * f[i * n + j] as f64).sum();
                            assert!((o[r][j] as f64 - want).abs() < 1e-4);
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn halves() {
        assert_eq!(h2f(0x3c00), 1.0);
        assert_eq!(h2f(0xc000), -2.0);
        assert_eq!(h2f(0x0001), 5.960_464_5e-8);
        assert_eq!(h2f(0), 0.0);
    }
}
