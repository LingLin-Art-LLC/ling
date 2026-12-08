//! The small part of `std` the emulator cores use, over hooks the kernel sets once with [`set_host`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub use core::{array, marker, mem};

/// An open file, read in pieces.
pub trait RawFile: Send {
    fn size(&self) -> u64;
    /// The bytes at `at..at + buf.len()`; false on a read error.
    fn read_at(&self, at: u64, buf: &mut [u8]) -> bool;
}

pub struct Host {
    pub now_us: fn() -> u64,
    pub unix: fn() -> u64,
    pub open: fn(&str) -> Option<Box<dyn RawFile>>,
    pub read: fn(&str) -> Option<Vec<u8>>,
    pub write: fn(&str, &[u8]) -> bool,
    /// `f(0) .. f(n - 1)` on every core; the jobs may allocate and free their own memory.
    pub par: fn(usize, &(dyn Fn(usize) + Sync)),
    /// Keep the sound device fed during a long frame.
    pub pump: fn(),
    /// Mask interrupts (true = they were on) and restore them.
    pub irq_off: fn() -> bool,
    pub irq_restore: fn(bool),
    pub log: fn(&str),
}

static HOST: AtomicUsize = AtomicUsize::new(0);

pub fn set_host(h: &'static Host) {
    HOST.store(h as *const Host as usize, Ordering::Release);
}

pub fn host() -> &'static Host {
    let p = HOST.load(Ordering::Acquire);
    assert!(p != 0, "ling-emu-os: no host");
    // SAFETY: only ever a `&'static Host` stored by `set_host`
    unsafe { &*(p as *const Host) }
}

/// Called often while a frame is emulated: every 2 ms the sound queue is topped up.
#[inline]
pub fn tick() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.load(Ordering::Relaxed);
    N.store(n.wrapping_add(1), Ordering::Relaxed);
    if n & 31 != 0 {
        return;
    }
    let now = (host().now_us)();
    if now.wrapping_sub(LAST.load(Ordering::Relaxed)) > 2000 {
        LAST.store(now, Ordering::Relaxed);
        (host().pump)();
    }
}

/// `f(chunk number, chunk)` for every `size`-long piece of `v`, on every core.
pub fn par_chunks<T: Send>(v: &mut [T], size: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    struct P<T>(*mut T);
    // SAFETY: each job gets its own, disjoint piece
    unsafe impl<T: Send> Sync for P<T> {}
    impl<T> P<T> {
        fn at(&self, i: usize) -> *mut T {
            // SAFETY: the caller keeps `i` inside the slice
            unsafe { self.0.add(i) }
        }
    }
    let (len, p) = (v.len(), P(v.as_mut_ptr()));
    let size = size.max(1);
    (host().par)(len.div_ceil(size), &|i| {
        let a = i * size;
        // SAFETY: pieces do not overlap and end inside `v`
        f(i, unsafe { core::slice::from_raw_parts_mut(p.at(a), size.min(len - a)) })
    });
}

pub mod collections {
    pub use alloc::collections::VecDeque;
    pub use hashbrown::HashMap;
}

pub mod env {
    pub fn var_os(_: &str) -> Option<()> {
        None
    }
}

pub mod thread {
    /// The picture is drawn right here (its tiles on every core), so the "thread" has always finished.
    pub struct JoinHandle<T>(T);
    impl<T> JoinHandle<T> {
        pub fn join(self) -> Result<T, ()> {
            Ok(self.0)
        }
        pub fn is_finished(&self) -> bool {
            true
        }
    }
    pub fn spawn<T>(f: impl FnOnce() -> T) -> JoinHandle<T> {
        JoinHandle(f())
    }
}

pub mod time {
    use core::time::Duration;
    #[derive(Clone, Copy)]
    pub struct Instant(u64);
    impl Instant {
        pub fn now() -> Instant {
            Instant((super::host().now_us)())
        }
        pub fn elapsed(&self) -> Duration {
            Duration::from_micros((super::host().now_us)().saturating_sub(self.0))
        }
    }
    pub struct SystemTime(u64);
    pub const UNIX_EPOCH: () = ();
    impl SystemTime {
        pub fn now() -> SystemTime {
            SystemTime((super::host().unix)())
        }
        pub fn duration_since(&self, _: ()) -> Result<Duration, ()> {
            Ok(Duration::from_secs(self.0))
        }
    }
}

pub mod sync {
    pub use alloc::sync::Arc;
    use core::cell::UnsafeCell;
    use core::ops::{Deref, DerefMut};
    pub use core::sync::atomic;
    use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

    /// `lock()` fails when the lock is taken (one app drives the emulator at a time, so that is a
    /// second one asking); `lock_irq()` is for short sections shared with the sound interrupt.
    pub struct Mutex<T> {
        held: AtomicBool,
        v: UnsafeCell<T>,
    }
    // SAFETY: the value is only reached through a guard, and one guard exists at a time
    unsafe impl<T: Send> Sync for Mutex<T> {}
    unsafe impl<T: Send> Send for Mutex<T> {}

    pub struct Guard<'a, T> {
        m: &'a Mutex<T>,
        irq: Option<bool>,
    }

    impl<T> Mutex<T> {
        pub const fn new(v: T) -> Self {
            Mutex { held: AtomicBool::new(false), v: UnsafeCell::new(v) }
        }
        fn take(&self, irq: Option<bool>) -> Result<Guard<'_, T>, &'static str> {
            if self.held.swap(true, Ordering::Acquire) {
                if let Some(on) = irq {
                    (super::host().irq_restore)(on);
                }
                return Err("busy");
            }
            Ok(Guard { m: self, irq })
        }
        pub fn lock(&self) -> Result<Guard<'_, T>, &'static str> {
            self.take(None)
        }
        pub fn lock_irq(&self) -> Result<Guard<'_, T>, &'static str> {
            let on = (super::host().irq_off)();
            self.take(Some(on))
        }
    }
    impl<T> Deref for Guard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: the guard holds the lock
            unsafe { &*self.m.v.get() }
        }
    }
    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: the guard holds the lock
            unsafe { &mut *self.m.v.get() }
        }
    }
    impl<T> Drop for Guard<'_, T> {
        fn drop(&mut self) {
            self.m.held.store(false, Ordering::Release);
            if let Some(on) = self.irq {
                (super::host().irq_restore)(on);
            }
        }
    }

    pub struct OnceLock<T> {
        st: AtomicU8,
        v: UnsafeCell<Option<T>>,
    }
    // SAFETY: written once, before `st` becomes 2
    unsafe impl<T: Send + Sync> Sync for OnceLock<T> {}
    impl<T> OnceLock<T> {
        pub const fn new() -> Self {
            OnceLock { st: AtomicU8::new(0), v: UnsafeCell::new(None) }
        }
        pub fn get_or_init(&self, f: impl FnOnce() -> T) -> &T {
            if self.st.load(Ordering::Acquire) != 2 {
                // interrupts off: the sound interrupt must not find it half made
                let on = (super::host().irq_off)();
                if self.st.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    // SAFETY: only the winner of the exchange writes
                    unsafe { *self.v.get() = Some(f()) };
                    self.st.store(2, Ordering::Release);
                }
                (super::host().irq_restore)(on);
                while self.st.load(Ordering::Acquire) != 2 {
                    core::hint::spin_loop();
                }
            }
            // SAFETY: initialised above and never written again
            unsafe { (*self.v.get()).as_ref().unwrap_unchecked() }
        }
    }
}

pub mod io {
    use alloc::string::String;
    use alloc::vec::Vec;
    pub type Result<T> = core::result::Result<T, String>;
    pub enum SeekFrom {
        Start(u64),
        End(i64),
    }
    pub trait Read {
        fn read_exact(&mut self, buf: &mut [u8]) -> Result<()>;
        fn read_to_end(&mut self, out: &mut Vec<u8>) -> Result<usize>;
    }
    pub trait Seek {
        fn seek(&mut self, to: SeekFrom) -> Result<u64>;
    }
    pub struct BufReader<R>(pub(crate) R);
    impl<R> BufReader<R> {
        pub fn new(r: R) -> Self {
            BufReader(r)
        }
    }
}

pub mod fs {
    use super::io::{Read, Seek, SeekFrom};
    use super::*;

    pub struct File {
        pub(crate) raw: Box<dyn RawFile>,
        pos: u64,
    }
    pub struct Meta(u64);
    impl Meta {
        #[allow(clippy::len_without_is_empty)]
        pub fn len(&self) -> u64 {
            self.0
        }
    }
    impl File {
        pub fn open(p: &super::path::Path) -> io::Result<File> {
            match (host().open)(&p.0) {
                Some(raw) => Ok(File { raw, pos: 0 }),
                None => Err("cannot open the file".into()),
            }
        }
        pub fn metadata(&self) -> io::Result<Meta> {
            Ok(Meta(self.raw.size()))
        }
    }
    impl Read for File {
        fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
            let end = self.pos + buf.len() as u64;
            if end > self.raw.size() || !self.raw.read_at(self.pos, buf) {
                return Err("read error".into());
            }
            self.pos = end;
            Ok(())
        }
        fn read_to_end(&mut self, out: &mut Vec<u8>) -> io::Result<usize> {
            let n = self.raw.size().saturating_sub(self.pos) as usize;
            if n > 16 << 20 {
                return Err("too much data".into());
            }
            let at = out.len();
            out.resize(at + n, 0);
            self.read_exact(&mut out[at..])?;
            Ok(n)
        }
    }
    impl Seek for File {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.pos = match to {
                SeekFrom::Start(p) => p,
                SeekFrom::End(d) => self.raw.size().checked_add_signed(d).ok_or("bad seek")?,
            };
            Ok(self.pos)
        }
    }
    pub fn read(p: &str) -> io::Result<Vec<u8>> {
        (host().read)(p).ok_or_else(|| "cannot read the file".into())
    }
    pub fn read_to_string(p: &super::path::Path) -> io::Result<String> {
        String::from_utf8(read(&p.0)?).map_err(|_| "not a text file".into())
    }
    pub fn write(p: &str, d: impl AsRef<[u8]>) -> io::Result<()> {
        if (host().write)(p, d.as_ref()) {
            Ok(())
        } else {
            Err("cannot write the file".into())
        }
    }
}

pub mod path {
    use alloc::borrow::Cow;
    use alloc::format;
    use alloc::string::String;
    /// A `/` path (the cores only open files, look at the extension and name siblings).
    #[repr(transparent)]
    pub struct Path(pub(crate) str);
    pub struct PathBuf(String);
    pub struct Ext<'a>(&'a str);
    impl<'a> Ext<'a> {
        pub fn to_string_lossy(&self) -> Cow<'a, str> {
            Cow::Borrowed(self.0)
        }
    }
    impl core::ops::Deref for PathBuf {
        type Target = Path;
        fn deref(&self) -> &Path {
            Path::new(&self.0)
        }
    }
    impl Path {
        pub fn new(p: &str) -> &Path {
            // SAFETY: a transparent wrapper around `str`
            unsafe { &*(p as *const str as *const Path) }
        }
        pub fn display(&self) -> &str {
            &self.0
        }
        pub fn extension(&self) -> Option<Ext<'_>> {
            let n = self.0.rsplit('/').next()?;
            n.rfind('.').filter(|&i| i > 0).map(|i| Ext(&n[i + 1..]))
        }
        pub fn with_file_name(&self, n: impl AsRef<str>) -> PathBuf {
            PathBuf(match self.0.rfind('/') {
                Some(i) => format!("{}/{}", &self.0[..i], n.as_ref()),
                None => n.as_ref().into(),
            })
        }
    }
}

/// The float methods `std` adds to `f32` / `f64`. The ones the renderer calls per pixel avoid libm's software versions.
pub trait Float: Sized {
    fn sqrt(self) -> Self;
    fn sin(self) -> Self;
    fn cos(self) -> Self;
    fn floor(self) -> Self;
    fn ceil(self) -> Self;
    fn round(self) -> Self;
    fn trunc(self) -> Self;
    fn fract(self) -> Self;
    fn log2(self) -> Self;
    fn powf(self, e: Self) -> Self;
    fn powi(self, e: i32) -> Self;
    fn exp2(self) -> Self;
    fn round_ties_even(self) -> Self;
    fn mul_add(self, a: Self, b: Self) -> Self;
}

#[inline(always)]
fn sqrt32(v: f32) -> f32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE is part of the x86-64 baseline
    unsafe {
        use core::arch::x86_64::*;
        _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(v)))
    }
    #[cfg(not(target_arch = "x86_64"))]
    libm::sqrtf(v)
}

#[rustfmt::skip]
impl Float for f32 {
    #[inline(always)]
    fn sqrt(self) -> f32 { sqrt32(self) }
    fn sin(self) -> f32 { libm::sinf(self) }
    fn cos(self) -> f32 { libm::cosf(self) }
    #[inline(always)]
    fn floor(self) -> f32 {
        let t = Float::trunc(self);
        if t > self { t - 1.0 } else { t }
    }
    fn ceil(self) -> f32 { libm::ceilf(self) }
    fn round(self) -> f32 { libm::roundf(self) }
    #[inline(always)]
    fn trunc(self) -> f32 { if self.abs() < 8_388_608.0 { self as i32 as f32 } else { self } }
    #[inline(always)]
    fn fract(self) -> f32 { self - Float::trunc(self) }
    fn log2(self) -> f32 { libm::log2f(self) }
    fn powf(self, e: f32) -> f32 { libm::powf(self, e) }
    fn powi(self, e: i32) -> f32 { libm::powf(self, e as f32) }
    fn exp2(self) -> f32 { libm::exp2f(self) }
    fn round_ties_even(self) -> f32 { libm::rintf(self) }
    fn mul_add(self, a: f32, b: f32) -> f32 { libm::fmaf(self, a, b) }
}

#[rustfmt::skip]
impl Float for f64 {
    fn sqrt(self) -> f64 { libm::sqrt(self) }
    fn sin(self) -> f64 { libm::sin(self) }
    fn cos(self) -> f64 { libm::cos(self) }
    fn floor(self) -> f64 { libm::floor(self) }
    fn ceil(self) -> f64 { libm::ceil(self) }
    fn round(self) -> f64 { libm::round(self) }
    fn trunc(self) -> f64 { libm::trunc(self) }
    fn fract(self) -> f64 { self - libm::trunc(self) }
    fn log2(self) -> f64 { libm::log2(self) }
    fn powf(self, e: f64) -> f64 { libm::pow(self, e) }
    fn powi(self, e: i32) -> f64 { libm::pow(self, e as f64) }
    fn exp2(self) -> f64 { libm::exp2(self) }
    fn round_ties_even(self) -> f64 { libm::rint(self) }
    fn mul_add(self, a: f64, b: f64) -> f64 { libm::fma(self, a, b) }
}

/// What `std`'s prelude gives every module.
pub mod prelude {
    pub use super::Float as _;
    pub use alloc::borrow::ToOwned;
    pub use alloc::boxed::Box;
    pub use alloc::string::{String, ToString};
    pub use alloc::vec::Vec;
    pub use alloc::{format, vec};
}
