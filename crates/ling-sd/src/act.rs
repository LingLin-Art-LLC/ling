//! Activations: an `h x w` grid of tokens, `c` f32 channels each (channels innermost, "HWC"), held in pieces of whole grid rows,
//! each under 32 MiB. LingOS's allocator hands out at most 64 MiB in one piece and rounds every large request up to a power of
//! two, so one 512x512x256 VAE activation (256 MiB) has to be several pieces, and pieces just under 32 MiB waste nothing.
//!
//! With a GPU (gpu.rs) an activation can also have a copy in GPU memory: the layers that run there read and write only that
//! copy, so a pass's activations stay on the GPU. The RAM pieces of an activation a GPU layer made are allocated (and filled)
//! only when something on the CPU reads it: `host()`, which every CPU layer calls on its inputs.
use alloc::vec::Vec;
use core::cell::{Cell, UnsafeCell};

const SEG_FLOATS: usize = (32 << 20) / 4 - 4096;

pub struct Act {
    pub h: usize,
    pub w: usize,
    pub c: usize,
    /// grid rows per piece
    rps: usize,
    /// The RAM pieces and their pointers; empty for a GPU-made activation until `host()` (the only writer through &self).
    segs: UnsafeCell<Vec<Vec<f32>>>,
    ptrs: UnsafeCell<Vec<*mut f32>>,
    /// A copy on the GPU (gpu.rs), always current while it is there: anything that writes the RAM copy drops it.
    dev: Cell<Option<crate::gpu::Buf>>,
    /// False while the GPU copy is newer than the RAM one (a GPU layer wrote it); `host()` brings it down.
    host_ok: Cell<bool>,
}

// Jobs on other cores read and write disjoint tokens through the raw piece pointers (after `host()`, on one thread).
unsafe impl Sync for Act {}
unsafe impl Send for Act {}

// ── recycled pieces ──────────────────────────────────────────────────────────

/// At most this many floats wait in the pool (160 MiB): enough for a UNet pass's churn (its biggest activations are ~40 MiB),
/// and modest next to the VAE's (on LingOS all of this is RAM below 4 GiB).
const POOL_MAX: usize = (160 << 20) / 4;

struct Pool {
    lock: core::sync::atomic::AtomicBool,
    v: UnsafeCell<Vec<Vec<f32>>>,
    floats: UnsafeCell<usize>,
}
unsafe impl Sync for Pool {}

static POOL: Pool = Pool { lock: core::sync::atomic::AtomicBool::new(false), v: UnsafeCell::new(Vec::new()), floats: UnsafeCell::new(0) };

fn with_pool<R>(f: impl FnOnce(&mut Vec<Vec<f32>>, &mut usize) -> R) -> R {
    use core::sync::atomic::Ordering;
    while POOL.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        core::hint::spin_loop();
    }
    // SAFETY: the flag above serializes every access
    let r = unsafe { f(&mut *POOL.v.get(), &mut *POOL.floats.get()) };
    POOL.lock.store(false, Ordering::Release);
    r
}

/// A recycled piece of exactly `n` initialized floats (taken from one at most 1.5x as long), if one is free.
fn pool_take(n: usize) -> Option<Vec<f32>> {
    with_pool(|v, floats| {
        let i = v.iter().position(|s| s.len() >= n && s.len() <= n + n / 2)?;
        let mut s = v.swap_remove(i);
        *floats -= s.len();
        s.truncate(n);
        Some(s)
    })
}

fn pool_give(s: Vec<f32>) {
    if s.len() < 4096 {
        return;
    }
    let s = with_pool(|v, floats| {
        if *floats + s.len() > POOL_MAX {
            return Some(s);
        }
        *floats += s.len();
        v.push(s);
        None
    });
    drop(s); // a piece the pool had no room for is freed outside the lock
}

/// Free every recycled piece (between generations, to give the RAM back).
pub fn pool_trim() {
    let all = with_pool(|v, floats| {
        *floats = 0;
        core::mem::take(v)
    });
    drop(all);
}

impl Drop for Act {
    fn drop(&mut self) {
        if let Some(b) = self.dev.take() {
            crate::gpu::release(b);
        }
        for s in self.segs.get_mut().drain(..) {
            pool_give(s);
        }
    }
}

#[cold]
#[inline(never)]
fn stale() -> ! {
    panic!("ling-sd: an activation a GPU layer wrote was read on the CPU without host() (a missing host() call)");
}

/// The pieces of an h x w x c grid: (grid rows per piece, floats of each piece).
fn layout(h: usize, w: usize, c: usize) -> (usize, Vec<usize>) {
    let row = (w * c).max(1);
    let rps = (SEG_FLOATS / row).max(1).min(h.max(1));
    let mut v = Vec::new();
    let mut y = 0;
    while y < h.max(1) {
        let rows = rps.min(h.max(1) - y);
        v.push(rows * row);
        y += rows;
    }
    (rps, v)
}

impl Act {
    fn with_segs(h: usize, w: usize, c: usize, rps: usize, mut segs: Vec<Vec<f32>>) -> Act {
        let ptrs = segs.iter_mut().map(|s| s.as_mut_ptr()).collect();
        Act { h, w, c, rps, segs: UnsafeCell::new(segs), ptrs: UnsafeCell::new(ptrs), dev: Cell::new(None), host_ok: Cell::new(true) }
    }

    pub fn new(h: usize, w: usize, c: usize) -> Act {
        let (rps, sizes) = layout(h, w, c);
        // a recycled piece (zeroed here) before a fresh allocation: the pool never holds RAM a new activation then lacks
        let segs = sizes
            .iter()
            .map(|&n| match pool_take(n) {
                Some(mut v) => {
                    v.fill(0.0);
                    v
                },
                None => alloc::vec![0f32; n],
            })
            .collect();
        Act::with_segs(h, w, c, rps, segs)
    }

    /// Like `new`, for an output every element of which the caller writes: the pieces come from the recycled ones when a fitting
    /// one is free (their old contents stay), so a layer's output costs neither an allocation nor a zeroing pass. Each UNet pass
    /// makes and drops a few GB of these; zeroing them on the boot core (or faulting fresh pages in, on a host) was measurable.
    pub fn new_uninit(h: usize, w: usize, c: usize) -> Act {
        let (rps, sizes) = layout(h, w, c);
        let segs = sizes.iter().map(|&n| pool_take(n).unwrap_or_else(|| alloc::vec![0f32; n])).collect();
        Act::with_segs(h, w, c, rps, segs)
    }

    /// An activation whose contents are `b` on the GPU (gpu.rs); RAM pieces only when something reads it on the CPU.
    pub(crate) fn on_gpu(h: usize, w: usize, c: usize, b: crate::gpu::Buf) -> Act {
        let (rps, _) = layout(h, w, c);
        let a = Act::with_segs(h, w, c, rps, Vec::new());
        a.dev.set(Some(b));
        a.host_ok.set(false);
        a
    }

    /// An output a GPU layer is about to fill (gpu.rs gives it its buffer). Should the layer decline, the CPU path writes it
    /// after `host_mut()`, which allocates the RAM pieces.
    pub(crate) fn on_gpu_later(h: usize, w: usize, c: usize) -> Act {
        let (rps, _) = layout(h, w, c);
        let a = Act::with_segs(h, w, c, rps, Vec::new());
        a.host_ok.set(false);
        a
    }

    /// A 1 x n grid (a token sequence).
    pub fn seq(n: usize, c: usize) -> Act {
        Act::new(1, n, c)
    }

    pub fn tokens(&self) -> usize {
        self.h * self.w
    }

    /// Token `p`'s channels (in RAM: a layer that runs on the CPU calls `host()` on its inputs first).
    #[inline(always)]
    pub fn px(&self, p: usize) -> *mut f32 {
        if !self.host_ok.get() {
            stale();
        }
        let (y, x) = (p / self.w, p % self.w);
        let s = y / self.rps;
        // SAFETY: the pointer list only changes in host(), which runs before any reader while host_ok is false
        unsafe { (&*self.ptrs.get())[s].add(((y - s * self.rps) * self.w + x) * self.c) }
    }

    /// The end of the run of tokens from `p` that lie one after another in RAM (the end of `p`'s piece).
    pub fn contiguous_until(&self, p: usize) -> usize {
        let per = self.rps * self.w;
        ((p / per.max(1) + 1) * per).min(self.tokens())
    }

    /// Make the RAM copy current (bring a GPU layer's result down). Cheap when it already is. Call it on one thread, before
    /// handing the activation to jobs on other cores.
    pub fn host(&self) {
        if self.host_ok.get() {
            return;
        }
        // SAFETY: host_ok is false, so no reference into the pieces exists (px / tok / pieces all pass through here first)
        unsafe {
            let segs = &mut *self.segs.get();
            if segs.is_empty() {
                let (_, sizes) = layout(self.h, self.w, self.c);
                *segs = sizes.iter().map(|&n| pool_take(n).unwrap_or_else(|| alloc::vec![0f32; n])).collect();
                *self.ptrs.get() = segs.iter_mut().map(|s| s.as_mut_ptr()).collect();
            }
        }
        crate::gpu::download(self);
        self.host_ok.set(true);
    }

    /// `host()`, for writing the RAM copy: the GPU copy is dropped.
    pub fn host_mut(&mut self) {
        self.host();
        if let Some(b) = self.dev.take() {
            crate::gpu::release(b);
        }
    }

    /// The GPU copy, if there is one (gpu.rs).
    pub(crate) fn dev_buf(&self) -> Option<crate::gpu::Buf> {
        self.dev.get()
    }

    /// Give the activation a GPU copy (`newer`: it holds data the RAM copy lacks). An older one is released.
    pub(crate) fn set_dev(&self, b: crate::gpu::Buf, newer: bool) {
        if let Some(old) = self.dev.replace(Some(b)) {
            if old != b {
                crate::gpu::release(old);
            }
        }
        if newer {
            self.host_ok.set(false);
        }
    }

    /// The RAM pieces as (pointer, floats), for bringing a GPU copy down (gpu.rs, from host()).
    pub(crate) fn raw_pieces(&self) -> Vec<(*mut f32, usize)> {
        unsafe { (&*self.segs.get()).iter().zip((&*self.ptrs.get()).iter()).map(|(s, p)| (*p, s.len())).collect() }
    }

    fn segs(&self) -> &Vec<Vec<f32>> {
        self.host();
        unsafe { &*self.segs.get() }
    }

    pub fn tok(&self, p: usize) -> &[f32] {
        self.host();
        unsafe { core::slice::from_raw_parts(self.px(p), self.c) }
    }

    pub fn tok_mut(&mut self, p: usize) -> &mut [f32] {
        self.host_mut();
        unsafe { core::slice::from_raw_parts_mut(self.px(p), self.c) }
    }

    /// The pieces, as (first token, slice): for whole-tensor element-wise work.
    pub fn pieces(&self) -> impl Iterator<Item = &[f32]> {
        self.segs().iter().map(|s| s.as_slice())
    }

    pub fn pieces_mut(&mut self) -> impl Iterator<Item = &mut [f32]> {
        self.host_mut();
        self.segs.get_mut().iter_mut().map(|s| s.as_mut_slice())
    }

    pub fn fill(&mut self, v: f32) {
        self.host_mut();
        for s in self.segs.get_mut().iter_mut() {
            s.fill(v);
        }
    }

    /// Everything as one flat Vec (tokens x channels), for tests and small tensors.
    pub fn to_vec(&self) -> Vec<f32> {
        let mut v = Vec::with_capacity(self.tokens() * self.c);
        for s in self.segs() {
            v.extend_from_slice(s);
        }
        v
    }

    pub fn from_slice(h: usize, w: usize, c: usize, data: &[f32]) -> Act {
        let mut a = Act::new(h, w, c);
        for p in 0..h * w {
            a.tok_mut(p).copy_from_slice(&data[p * c..(p + 1) * c]);
        }
        a
    }

    /// A copy (same shape); made on the GPU when the activation is there.
    pub fn copy(&self) -> Act {
        if let Some(a) = crate::gpu::copy_act(self) {
            return a;
        }
        let mut a = Act::new_uninit(self.h, self.w, self.c);
        for (d, s) in a.segs.get_mut().iter_mut().zip(self.segs().iter()) {
            d.copy_from_slice(s);
        }
        a
    }

    /// From channel-major planes (CHW, as torch / candle hold them).
    pub fn from_chw(c: usize, h: usize, w: usize, data: &[f32]) -> Act {
        let mut a = Act::new(h, w, c);
        for p in 0..h * w {
            let t = a.tok_mut(p);
            for ch in 0..c {
                t[ch] = data[ch * h * w + p];
            }
        }
        a
    }

    /// To channel-major planes.
    pub fn to_chw(&self) -> Vec<f32> {
        self.host();
        let n = self.tokens();
        let mut v = alloc::vec![0f32; n * self.c];
        for p in 0..n {
            let t = self.tok(p);
            for ch in 0..self.c {
                v[ch * n + p] = t[ch];
            }
        }
        v
    }
}
