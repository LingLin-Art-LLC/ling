//! ling-speech: offline speech for the LingOS accessibility suite, freestanding (`no_std` + `alloc` + `libm`).
//!
//! * [`stt`]    Whisper (tiny / base, multilingual) speech-to-text on the CPU, a phrase detector and a 16 kHz resampler
//! * [`quick`]  an instant formant voice for a screen reader: no model file, English rules, up to 400 words a minute
//!
//! The two do not depend on each other. Nothing here needs an operating system, a clock or a file system.
#![no_std]
extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

pub mod quick;
pub mod simd;
pub mod stt;
