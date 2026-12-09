//! ling-mobile: Ling's window, by the name `minifb`.
//!
//! ling-lang depends on this crate as `minifb`. On the desktop it is minifb
//! itself (re-exported). On Android and iOS, where minifb has no backend, the
//! [`phone`] module takes its place with the same API: one full-screen
//! framebuffer, touches reported as the mouse (plus [`phone::touches`] for
//! multi-touch), hardware and on-screen keyboards as keys.

pub mod phone;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use minifb::*;

#[cfg(any(target_os = "android", target_os = "ios"))]
pub use phone::*;
