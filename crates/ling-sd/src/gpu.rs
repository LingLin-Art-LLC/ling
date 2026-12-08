//! GPU offload: every layer kind of a pass -- linear layers, 3x3 convolutions, attention, group / layer norm, GEGLU, SiLU,
//! concatenation -- on a GPU, through a [`Device`] the host provides (LingOS: its own NVIDIA driver, drivers/nvcu.rs; host tests:
//! the CUDA driver API).
//!
//! The kernels are this crate's own CUDA C (gpu/sd_kernels.cu, compiled for sm_86 and embedded as [`CUBIN`]); they read the
//! weights in exactly the layout the CPU engine keeps (f16 panels), so a layer's weights are copied to the GPU once, byte for
//! byte, the first time the layer runs, and stay there (keyed by their address in RAM) until the arena holding them goes.
//! Activations live on the GPU too ([`Act`] keeps a GPU copy): a layer's output is made there and only comes down when the CPU
//! reads it (`Act::host`) -- the noise prediction at the end of a pass, a group norm's statistics, the time embedding.
//!
//! Every call answers whether it did the work; on `false` the caller runs its CPU path (which brings its inputs down first).
//! The first device error switches the offload off and is kept for [`error`]; activations that only existed on the GPU are lost
//! then, so the engine's cancel flag is raised too ([`lost`] says so) and the caller reruns the picture on the CPU.
use crate::act::Act;
use crate::ops::{Conv, In, Lin, W16};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

/// gpu/sd_kernels.cu for sm_86 (Ampere GA10x; the CUDA driver also runs it on later 8.x parts: sm_89).
pub const CUBIN: &[u8] = include_bytes!("sd_kernels.sm86.cubin");

/// Attention heads wider than this run on the CPU (the kernel keeps a head's row in registers): SD 1.5's UNet heads are 40, 80
/// and 160 wide; the VAE's single 512-wide head stays on the CPU.
pub const ATTN_MAX_D: usize = 160;

/// Free activation buffers kept for reuse (a pass makes and drops thousands).
const POOL_BYTES: usize = 1536 << 20;

/// A GPU allocation: its GPU virtual address and size (`id` is the device's own handle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buf {
    pub va: u64,
    pub bytes: usize,
    pub id: u64,
}

/// What the offload needs from a GPU. Calls are made from one thread at a time.
pub trait Device {
    /// "NVIDIA GeForce RTX 3060 Ti"
    fn name(&self) -> String;
    /// GPU memory (VRAM when the device has room, else GPU-visible system memory); None when it is full.
    fn alloc(&mut self, bytes: usize) -> Option<Buf>;
    fn free(&mut self, b: Buf);
    /// Host -> GPU; ordered after every launch queued before it and before every launch queued after it.
    fn write(&mut self, b: &Buf, off: usize, data: &[u8]) -> Result<(), String>;
    /// GPU -> host, after everything queued so far has finished.
    fn read(&mut self, b: &Buf, off: usize, out: &mut [u8]) -> Result<(), String>;
    /// Load kernel `name` of `cubin` (each (cubin, name) once; the handle is kept by the caller).
    fn kernel(&mut self, cubin: &'static [u8], name: &str) -> Result<u32, String>;
    /// Queue a launch; every parameter is 8 bytes. Launches run in order, each after the previous one finished.
    fn launch(&mut self, k: u32, grid: [u32; 3], block: [u32; 3], params: &[u64]) -> Result<(), String>;
    /// Wait for everything queued.
    fn sync(&mut self) -> Result<(), String>;
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    /// layer calls the GPU ran
    pub ops: u64,
    /// calls it declined (the CPU ran them): f32 weights, a head too wide, out of GPU memory
    pub declined: u64,
    /// activations brought down to RAM / sent up
    pub downloads: u64,
    pub uploads: u64,
    pub weight_bytes: u64,
    pub layers: u64,
    /// time spent inside the offload's calls (ns, with `set_clock`)
    pub ns: u64,
    /// with `set_profile(true)`: per layer kind (KERNELS order + downloads), (calls, ns including the GPU's time)
    pub kinds: [(u64, u64); 12],
}

static mut PROFILE: bool = false;

/// Wait for the GPU after every call so `Stats::kinds` shows where the time goes (slower; for benchmarks).
pub fn set_profile(on: bool) {
    unsafe { PROFILE = on };
}

/// Names for `Stats::kinds`.
pub const KIND_NAMES: [&str; 12] = ["linear", "conv 3x3", "attention", "group norm stats", "affine", "layer norm", "GEGLU", "SiLU / GELU", "concat", "copy", "split-K", "download"];

#[derive(Clone, Copy)]
#[repr(usize)]
enum K {
    Linear,
    Conv,
    Attn,
    GnStats,
    Affine,
    LayerNorm,
    Geglu,
    Act,
    Concat,
    Copy,
    SplitK,
}
const NK: usize = 11;
const KERNELS: [&str; NK] = ["sd_linear", "sd_conv3", "sd_attn", "sd_gn_stats", "sd_affine", "sd_layernorm", "sd_geglu", "sd_act", "sd_concat", "sd_copy", "sd_splitk"];

struct State {
    dev: Box<dyn Device>,
    on: bool,
    k: [u32; NK],
    weights: BTreeMap<usize, Buf>,
    /// free activation buffers by size
    pool: Vec<Buf>,
    pool_bytes: usize,
    /// small per-call parameters (bias, affine, norm weights): a ring so a queued launch's never get overwritten early
    aux: Option<Buf>,
    aux_off: usize,
    stats: Stats,
}

const AUX_BYTES: usize = 4 << 20;

static mut STATE: Option<State> = None;
static mut ERROR: Option<String> = None;
static mut LOST: bool = false;
static mut CLOCK: Option<fn() -> u64> = None;
/// Buffers released while a call held the state (an output replaced inside it): freed on the next call.
static mut LATE: Vec<Buf> = Vec::new();
static BUSY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn state() -> Option<&'static mut State> {
    // SAFETY: the engine calls in from one thread at a time; BUSY keeps a call from re-entering through Act's hooks
    unsafe { (*(&raw mut STATE)).as_mut() }
}

fn now() -> u64 {
    unsafe { CLOCK }.map(|f| f()).unwrap_or(0)
}

/// Hand the offload a GPU (loads the kernels; false and [`error`] set when that fails). Replaces any earlier device (whose
/// buffers are freed first; activations still on it are lost).
pub fn set_device(mut dev: Box<dyn Device>) -> bool {
    clear_device();
    let mut k = [0u32; NK];
    for (i, n) in KERNELS.iter().enumerate() {
        match dev.kernel(CUBIN, n) {
            Ok(h) => k[i] = h,
            Err(e) => {
                unsafe { *(&raw mut ERROR) = Some(alloc::format!("loading the GPU kernels: {e}")) };
                return false;
            },
        }
    }
    unsafe {
        *(&raw mut ERROR) = None;
        LOST = false;
        *(&raw mut STATE) = Some(State { dev, on: true, k, weights: BTreeMap::new(), pool: Vec::new(), pool_bytes: 0, aux: None, aux_off: 0, stats: Stats::default() })
    };
    true
}

/// Free every GPU buffer and forget the device. Activations that are only on the GPU must be gone (or not needed) by then.
pub fn clear_device() {
    if let Some(s) = state() {
        let dev = &mut *s.dev;
        for (_, b) in core::mem::take(&mut s.weights) {
            dev.free(b);
        }
        for b in s.pool.drain(..) {
            dev.free(b);
        }
        if let Some(b) = s.aux.take() {
            dev.free(b);
        }
    }
    unsafe {
        *(&raw mut STATE) = None;
        (*(&raw mut LATE)).clear();
    }
}

/// The profile clock (ns) for [`stats`]' time.
pub fn set_clock(f: fn() -> u64) {
    unsafe { CLOCK = Some(f) };
}

/// Use the device (true once one is set); off = every call runs on the CPU (weights stay on the GPU).
pub fn set_enabled(on: bool) {
    if let Some(s) = state() {
        s.on = on;
    }
}

/// A device is set, switched on, and has not failed.
pub fn active() -> bool {
    state().map(|s| s.on).unwrap_or(false)
}

pub fn device_name() -> String {
    state().map(|s| s.dev.name()).unwrap_or_default()
}

/// The error that switched the offload off, if one did.
pub fn error() -> Option<String> {
    unsafe { (*(&raw const ERROR)).clone() }
}

/// The device failed while activations only existed on it: whatever the engine was computing is wrong (and was cancelled).
pub fn lost() -> bool {
    unsafe { LOST }
}

pub fn stats() -> Stats {
    state().map(|s| s.stats).unwrap_or_default()
}

pub fn reset_stats() {
    if let Some(s) = state() {
        let (w, l) = (s.stats.weight_bytes, s.stats.layers);
        s.stats = Stats { weight_bytes: w, layers: l, ..Stats::default() };
    }
}

/// The weights at host addresses [p, p + bytes) are going away (their arena block is freed): drop their GPU copies.
pub fn forget_range(p: usize, bytes: usize) {
    if let Some(s) = state() {
        let keys: Vec<usize> = s.weights.range(p..p + bytes).map(|(k, _)| *k).collect();
        for k in keys {
            if let Some(b) = s.weights.remove(&k) {
                s.stats.weight_bytes -= b.bytes as u64;
                s.stats.layers -= 1;
                s.dev.free(b);
            }
        }
    }
}

/// Free activation buffers kept for reuse (between generations).
pub fn trim() {
    if let Some(s) = state() {
        if !BUSY.load(core::sync::atomic::Ordering::Acquire) {
            for b in s.pool.drain(..) {
                s.dev.free(b);
            }
            s.pool_bytes = 0;
        }
    }
}

fn fail(e: String) {
    unsafe {
        if (*(&raw const ERROR)).is_none() {
            *(&raw mut ERROR) = Some(e);
        }
        LOST = true;
    }
    if let Some(s) = state() {
        s.on = false;
    }
    crate::kern::set_cancel(true);
}

/// Run `f` on the state if the offload is on; a device error switches it off. false = not done (the CPU runs it).
fn with<F: FnOnce(&mut State) -> Result<bool, String>>(kind: usize, f: F) -> bool {
    use core::sync::atomic::Ordering;
    let Some(s) = state() else { return false };
    if !s.on || BUSY.swap(true, Ordering::Acquire) {
        return false;
    }
    let t0 = now();
    for b in unsafe { core::mem::take(&mut *(&raw mut LATE)) } {
        give(s, b);
    }
    let mut r = f(s);
    if unsafe { PROFILE } && r.is_ok() {
        if let Err(e) = s.dev.sync() {
            r = Err(e);
        }
    }
    let dt = now().wrapping_sub(t0);
    s.stats.ns += dt;
    s.stats.kinds[kind].0 += 1;
    s.stats.kinds[kind].1 += dt;
    BUSY.store(false, Ordering::Release);
    match r {
        Ok(done) => {
            if done {
                s.stats.ops += 1;
            } else {
                s.stats.declined += 1;
            }
            done
        },
        Err(e) => {
            fail(e);
            false
        },
    }
}

// ── buffers ───────────────────────────────────────────────────────────────────

/// Size classes: 1/8 steps between powers of two (at most 12.5% wasted), at least 64 KiB.
fn class(bytes: usize) -> usize {
    let b = bytes.max(64 << 10);
    let p = usize::BITS - 1 - b.leading_zeros();
    let step = (1usize << p) / 8;
    b.div_ceil(step) * step
}

fn take(s: &mut State, bytes: usize) -> Result<Buf, String> {
    let want = class(bytes);
    if let Some(i) = s.pool.iter().position(|b| b.bytes == want) {
        let b = s.pool.swap_remove(i);
        s.pool_bytes -= b.bytes;
        return Ok(b);
    }
    if let Some(b) = s.dev.alloc(want) {
        return Ok(b);
    }
    // full: give the pool back and try once more
    for b in s.pool.drain(..) {
        s.dev.free(b);
    }
    s.pool_bytes = 0;
    s.dev.alloc(want).ok_or_else(|| alloc::format!("out of GPU memory ({} MB for one activation)", want >> 20))
}

fn give(s: &mut State, b: Buf) {
    if s.pool_bytes + b.bytes > POOL_BYTES {
        s.dev.free(b);
    } else {
        s.pool_bytes += b.bytes;
        s.pool.push(b);
    }
}

/// An activation's GPU buffer went (Act dropped, or its RAM copy was written).
pub(crate) fn release(b: Buf) {
    use core::sync::atomic::Ordering;
    let Some(s) = state() else { return };
    if BUSY.load(Ordering::Acquire) {
        unsafe { (*(&raw mut LATE)).push(b) };
    } else {
        give(s, b);
    }
}

fn bytes_of(f: &[f32]) -> &[u8] {
    unsafe { core::slice::from_raw_parts(f.as_ptr() as *const u8, f.len() * 4) }
}

/// The activation on the GPU: its buffer, sent up first when it only is in RAM (the copy is kept on the activation).
fn up(s: &mut State, a: &Act) -> Result<Buf, String> {
    if let Some(b) = a.dev_buf() {
        return Ok(b);
    }
    let b = take(s, a.tokens() * a.c * 4)?;
    let mut t = 0;
    let toks = a.tokens();
    while t < toks {
        let e = a.contiguous_until(t).min(toks).max(t + 1);
        let src = unsafe { core::slice::from_raw_parts(a.px(t), (e - t) * a.c) };
        s.dev.write(&b, t * a.c * 4, bytes_of(src))?;
        t = e;
    }
    s.stats.uploads += 1;
    a.set_dev(b, false);
    Ok(b)
}

/// A new GPU buffer for `out` (which gets it as its newer copy) -- or, `acc`, out's own buffer (its old contents are the
/// residual the layer adds onto).
fn out_buf(s: &mut State, out: &Act, acc: bool) -> Result<Buf, String> {
    let b = if acc { up(s, out)? } else { take(s, out.tokens() * out.c * 4)? };
    out.set_dev(b, true);
    Ok(b)
}

/// Small parameters (f32 vectors) into the aux ring; their GPU address.
fn aux(s: &mut State, v: &[f32]) -> Result<u64, String> {
    let bytes = (v.len() * 4).div_ceil(256) * 256;
    if bytes > AUX_BYTES {
        return Err(String::from("a parameter vector bigger than the aux buffer"));
    }
    if s.aux.is_none() {
        s.aux = Some(s.dev.alloc(AUX_BYTES).ok_or("out of GPU memory for the parameter buffer")?);
        s.aux_off = 0;
    }
    if s.aux_off + bytes > AUX_BYTES {
        // every launch reading the old contents must be done before they are overwritten (the device orders writes after
        // earlier launches already; this is the belt and braces for devices that stage writes asynchronously)
        s.dev.sync()?;
        s.aux_off = 0;
    }
    let b = s.aux.unwrap();
    s.dev.write(&b, s.aux_off, bytes_of(v))?;
    let va = b.va + s.aux_off as u64;
    s.aux_off += bytes;
    Ok(va)
}

/// The GPU copy of a layer's f16 weights (sent on first use). None: f32 weights (not offloaded) or no GPU memory left.
fn weights(s: &mut State, w: &W16) -> Result<Option<Buf>, String> {
    if w.ptr.is_null() || w.len == 0 {
        return Ok(None);
    }
    let key = w.ptr as usize;
    if let Some(b) = s.weights.get(&key) {
        return Ok(Some(*b));
    }
    let bytes = w.len * 2;
    let Some(b) = s.dev.alloc(bytes) else { return Ok(None) };
    let src = unsafe { core::slice::from_raw_parts(w.ptr as *const u8, bytes) };
    let mut off = 0;
    while off < bytes {
        let n = (bytes - off).min(16 << 20);
        if let Err(e) = s.dev.write(&b, off, &src[off..off + n]) {
            s.dev.free(b);
            return Err(e);
        }
        off += n;
        crate::kern::pump();
    }
    s.weights.insert(key, b);
    s.stats.weight_bytes += bytes as u64;
    s.stats.layers += 1;
    Ok(Some(b))
}

/// Thread blocks a GEMM should have at least to fill a GPU (the RTX 3060 Ti has 38 SMs, a 4090 128); fewer output tiles than
/// this and the K dimension is split.
const GEMM_BLOCKS: usize = 192;

/// One GEMM launch (sd_linear / sd_conv3): `p` holds its parameters without the trailing K chunk; `ib`, `ic`, `ia` are the
/// indices of bias, C and acc in it. Few output tiles (the 8x8 / 16x16 / 32x32 layers): split K over blocks into slabs of a
/// work buffer, then sum them in a fixed order (sd_splitk), adding bias and the residual there.
fn gemm(s: &mut State, kid: K, m: usize, n: usize, kdim: usize, mut p: Vec<u64>, ib: usize, ic: usize, ia: usize) -> Result<(), String> {
    let tiles = m.div_ceil(128) * n.div_ceil(64);
    let max_splits = (kdim / 256).max(1);
    let splits = GEMM_BLOCKS.div_ceil(tiles).clamp(1, max_splits.min(16));
    let chunk = kdim.div_ceil(splits).div_ceil(16) * 16;
    let splits = kdim.div_ceil(chunk);
    let grid = [m.div_ceil(128) as u32, n.div_ceil(64) as u32, splits as u32];
    if splits <= 1 {
        p.push(kdim.div_ceil(16) as u64 * 16);
        return s.dev.launch(s.k[kid as usize], grid, B256, &p);
    }
    let ws = take(s, splits * m * n * 4)?;
    let (bias, c, acc) = (p[ib], p[ic], p[ia]);
    p[ib] = 0;
    p[ic] = ws.va;
    p[ia] = 0;
    p.push(chunk as u64);
    let r = s.dev.launch(s.k[kid as usize], grid, B256, &p).and_then(|_| {
        s.dev.launch(s.k[K::SplitK as usize], ew_grid(m * n), B256, &[ws.va, c, bias, m as u64, n as u64, n as u64, splits as u64, acc])
    });
    // in-order execution: a later launch that gets this buffer again runs after the reduction
    give(s, ws);
    r
}

/// A grid-stride kernel's grid for `n` elements.
fn ew_grid(n: usize) -> [u32; 3] {
    [n.div_ceil(256).clamp(1, 8192) as u32, 1, 1]
}

const B256: [u32; 3] = [256, 1, 1];

// ── the layers ────────────────────────────────────────────────────────────────

/// `out (+)= x W^T + b` (`acc`: `out` holds the residual to add onto).
pub fn linear(l: &Lin, x: &Act, out: &Act, acc: bool) -> bool {
    with(K::Linear as usize, |s| {
        let Some(w) = weights(s, &l.w.h)? else { return Ok(false) };
        let (k, n) = (l.k, l.n);
        let m = x.tokens();
        let bias = match &l.bias {
            Some(b) => aux(s, b)?,
            None => 0,
        };
        let xb = up(s, x)?;
        let ob = out_buf(s, out, acc)?;
        gemm(s, K::Linear, m, n, k, alloc::vec![xb.va, w.va, bias, ob.va, m as u64, n as u64, k as u64, k as u64, n as u64, acc as u64], 2, 3, 9)?;
        Ok(true)
    })
}

/// A 3x3 convolution (see `Eng::conv3_pad`) into `out` (`acc`: onto the residual it holds).
pub fn conv3(cv: &Conv, inp: &In, stride: usize, lo: usize, bias: &[f32], out: &Act, acc: bool) -> bool {
    with(K::Conv as usize, |s| {
        let Some(w) = weights(s, &cv.w.h)? else { return Ok(false) };
        let x = inp.x;
        let (cin, n) = (cv.cin, cv.n);
        let bias = aux(s, bias)?;
        let (sc, sh) = match inp.aff {
            Some(a) => (aux(s, &a.sc)?, aux(s, &a.sh)?),
            None => (0, 0),
        };
        let xb = up(s, x)?;
        let ob = out_buf(s, out, acc)?;
        let m = out.tokens();
        let p = alloc::vec![xb.va, w.va, bias, ob.va, sc, sh, m as u64, n as u64, cin as u64, x.h as u64, x.w as u64, inp.up as u64, stride as u64, lo as u64, inp.silu as u64, 0, out.w as u64, 0, acc as u64];
        gemm(s, K::Conv, m, n, 9 * cin, p, 2, 3, 18)?;
        Ok(true)
    })
}

/// softmax(q k^T / sqrt(d)) v per head, into `out` (T x C).
pub fn attention(q: &Act, k: &Act, v: &Act, heads: usize, causal: bool, out: &Act) -> bool {
    with(K::Attn as usize, |s| {
        let (t_n, s_n, c) = (q.tokens(), k.tokens(), q.c);
        if heads == 0 || c % heads != 0 || c / heads > ATTN_MAX_D || k.c != c || v.c != c {
            return Ok(false);
        }
        let (qb, kb, vb) = (up(s, q)?, up(s, k)?, up(s, v)?);
        let ob = out_buf(s, out, false)?;
        s.dev.launch(s.k[K::Attn as usize], [t_n.div_ceil(32) as u32, heads as u32, 1], B256, &[qb.va, kb.va, vb.va, ob.va, t_n as u64, s_n as u64, c as u64, heads as u64, causal as u64, 0])?;
        Ok(true)
    })
}

/// Group norm statistics of `x`: per group (sum, sum of squares) over all its tokens and channels. None = do it on the CPU.
pub fn gn_stats(x: &Act, groups: usize) -> Option<Vec<(f64, f64)>> {
    let mut res = None;
    with(K::GnStats as usize, |s| {
        if groups == 0 || groups > 64 || x.c % groups != 0 {
            return Ok(false);
        }
        let toks = x.tokens();
        let per = 64.max(toks.div_ceil(2048));
        let blocks = toks.div_ceil(per);
        let xb = up(s, x)?;
        let part = take(s, blocks * groups * 16)?;
        let r = (|| {
            s.dev.launch(s.k[K::GnStats as usize], [blocks as u32, 1, 1], B256, &[xb.va, part.va, toks as u64, x.c as u64, groups as u64, per as u64])?;
            let mut raw = alloc::vec![0u8; blocks * groups * 16];
            s.dev.read(&part, 0, &mut raw)?;
            let mut v = alloc::vec![(0f64, 0f64); groups];
            for (i, c) in raw.chunks_exact(8).enumerate() {
                let d = f64::from_le_bytes(c.try_into().unwrap());
                let g = (i / 2) % groups;
                if i % 2 == 0 {
                    v[g].0 += d;
                } else {
                    v[g].1 += d;
                }
            }
            Ok::<_, String>(v)
        })();
        give(s, part);
        res = Some(r?);
        Ok(true)
    });
    res
}

/// `out = silu?(x * sc + sh)` per channel.
pub fn affine(x: &Act, sc: &[f32], sh: &[f32], silu: bool, out: &Act) -> bool {
    with(K::Affine as usize, |s| {
        let (scv, shv) = (aux(s, sc)?, aux(s, sh)?);
        let xb = up(s, x)?;
        let ob = out_buf(s, out, false)?;
        let n = x.tokens() * x.c;
        s.dev.launch(s.k[K::Affine as usize], ew_grid(n), B256, &[xb.va, scv, shv, ob.va, n as u64, x.c as u64, silu as u64])?;
        Ok(true)
    })
}

/// Layer norm of every token, into `out`.
pub fn layer_norm(x: &Act, g: &[f32], b: &[f32], eps: f32, out: &Act) -> bool {
    with(K::LayerNorm as usize, |s| {
        let (gv, bv) = (aux(s, g)?, aux(s, b)?);
        let xb = up(s, x)?;
        let ob = out_buf(s, out, false)?;
        let t = x.tokens();
        s.dev.launch(s.k[K::LayerNorm as usize], [t.div_ceil(8) as u32, 1, 1], B256, &[xb.va, gv, bv, ob.va, t as u64, x.c as u64, eps.to_bits() as u64])?;
        Ok(true)
    })
}

/// GEGLU (`out` has half x's channels).
pub fn geglu(x: &Act, out: &Act, tanh: bool) -> bool {
    with(K::Geglu as usize, |s| {
        let xb = up(s, x)?;
        let ob = out_buf(s, out, false)?;
        let (t, n) = (x.tokens(), out.c);
        s.dev.launch(s.k[K::Geglu as usize], ew_grid(t * n), B256, &[xb.va, ob.va, t as u64, n as u64, tanh as u64])?;
        Ok(true)
    })
}

/// In place: 0 = SiLU, 1 = quick GELU.
pub fn act_inplace(x: &Act, kind: u64) -> bool {
    with(K::Act as usize, |s| {
        let xb = up(s, x)?;
        x.set_dev(xb, true);
        let n = x.tokens() * x.c;
        s.dev.launch(s.k[K::Act as usize], ew_grid(n), B256, &[xb.va, n as u64, kind])?;
        Ok(true)
    })
}

/// `out = [a | b]` (channels).
pub fn concat(a: &Act, b: &Act, out: &Act) -> bool {
    with(K::Concat as usize, |s| {
        let (ab, bb) = (up(s, a)?, up(s, b)?);
        let ob = out_buf(s, out, false)?;
        let t = a.tokens();
        s.dev.launch(s.k[K::Concat as usize], ew_grid(t * out.c), B256, &[ab.va, bb.va, ob.va, t as u64, a.c as u64, b.c as u64])?;
        Ok(true)
    })
}

/// A copy made on the GPU, when `a` is there.
pub(crate) fn copy_act(a: &Act) -> Option<Act> {
    let src = a.dev_buf()?;
    let mut res = None;
    with(K::Copy as usize, |s| {
        let n = a.tokens() * a.c;
        let b = take(s, n * 4)?;
        s.dev.launch(s.k[K::Copy as usize], ew_grid(n), B256, &[src.va, b.va, n as u64])?;
        res = Some(Act::on_gpu(a.h, a.w, a.c, b));
        Ok(true)
    });
    res
}

/// Bring `a`'s GPU copy down into its RAM pieces (Act::host). On a device error the pieces are zeroed and the engine is
/// cancelled ([`lost`]).
pub(crate) fn download(a: &Act) {
    let Some(b) = a.dev_buf() else { return };
    let pieces = a.raw_pieces();
    let mut ok = false;
    if let Some(s) = state() {
        if !BUSY.swap(true, core::sync::atomic::Ordering::Acquire) {
            let r = (|| {
                let mut off = 0;
                for (p, n) in &pieces {
                    let dst = unsafe { core::slice::from_raw_parts_mut(*p as *mut u8, n * 4) };
                    s.dev.read(&b, off, dst)?;
                    off += n * 4;
                }
                Ok::<(), String>(())
            })();
            BUSY.store(false, core::sync::atomic::Ordering::Release);
            s.stats.downloads += 1;
            s.stats.kinds[11].0 += 1;
            match r {
                Ok(()) => ok = true,
                Err(e) => fail(e),
            }
        }
    }
    if !ok {
        for (p, n) in pieces {
            unsafe { core::ptr::write_bytes(p, 0, n) };
        }
        fail(String::from("an activation on the GPU could not be read back"));
    }
}

/// Wait until the GPU has run everything queued (for timing; false on a device error).
pub fn sync() -> bool {
    let mut ok = true;
    if let Some(s) = state() {
        if let Err(e) = s.dev.sync() {
            fail(e);
            ok = false;
        }
    }
    ok
}
