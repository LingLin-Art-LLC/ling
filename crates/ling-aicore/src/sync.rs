//! `std::sync::{Mutex, OnceLock}` for the engines' caches. The kernel calls into this crate from one task at a time (the
//! app's builtins), so the spin lock never spins in practice; it keeps the desktop code's shape
//! (`.lock().unwrap_or_else(|p| p.into_inner())`).
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

pub use alloc::sync::Arc;

pub struct Mutex<T> {
    locked: AtomicBool,
    v: UnsafeCell<T>,
}
unsafe impl<T: Send> Sync for Mutex<T> {}
unsafe impl<T: Send> Send for Mutex<T> {}

pub struct MutexGuard<'a, T> {
    m: &'a Mutex<T>,
}

/// never produced (a kernel panic does not unwind): only so `unwrap_or_else(|p| p.into_inner())` type-checks
pub struct PoisonError<G>(G);
impl<G> PoisonError<G> {
    pub fn into_inner(self) -> G {
        self.0
    }
}

impl<T> Mutex<T> {
    pub const fn new(v: T) -> Mutex<T> {
        Mutex { locked: AtomicBool::new(false), v: UnsafeCell::new(v) }
    }
    pub fn lock(&self) -> Result<MutexGuard<'_, T>, PoisonError<MutexGuard<'_, T>>> {
        while self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        Ok(MutexGuard { m: self })
    }
    pub fn into_inner(self) -> Result<T, PoisonError<T>> {
        Ok(self.v.into_inner())
    }
    pub fn get_mut(&mut self) -> Result<&mut T, PoisonError<&mut T>> {
        Ok(self.v.get_mut())
    }
}
impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Mutex::new(T::default())
    }
}
impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.m.v.get() }
    }
}
impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.m.v.get() }
    }
}
impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.m.locked.store(false, Ordering::Release);
    }
}

pub struct OnceLock<T> {
    state: AtomicU8,
    v: UnsafeCell<Option<T>>,
}
unsafe impl<T: Send + Sync> Sync for OnceLock<T> {}

impl<T> OnceLock<T> {
    pub const fn new() -> OnceLock<T> {
        OnceLock { state: AtomicU8::new(0), v: UnsafeCell::new(None) }
    }
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) == 2 {
            unsafe { (*self.v.get()).as_ref() }
        } else {
            None
        }
    }
    pub fn get_or_init<F: FnOnce() -> T>(&self, f: F) -> &T {
        if self.state.load(Ordering::Acquire) != 2 {
            if self.state.compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire).is_ok() {
                let v = f();
                unsafe { *self.v.get() = Some(v) };
                self.state.store(2, Ordering::Release);
            } else {
                while self.state.load(Ordering::Acquire) != 2 {
                    core::hint::spin_loop();
                }
            }
        }
        unsafe { (*self.v.get()).as_ref().unwrap() }
    }
}
