//! ling-tts: Qwen3-TTS (12 Hz, 1.7B VoiceDesign) on the CPU, freestanding.
//!
//! `no_std` + `alloc` + `libm`. The model is one file made by `tools/convert.py`, used in place through a byte slice: nothing but the
//! tokenizer's tables is copied out of it. Three networks run per 80 ms frame of speech:
//!
//! * [`lm`]    the talker (28 layers, 2048 wide) picks the frame's first code, the predictor (5 layers, 1024 wide) the other 15
//! * [`codec`] the decoder turns the 16 codes into 1920 samples; it keeps its state, so frames stream out without seams
//! * [`tts`]   prompt, text splitting, sampling, and the [`Session`] that ties them together
//! * [`kern`]  the cores the caller lends ([`Par`]), Q8_0 / Q4_0 products, f16-panel convolutions, exp / sin
//!
//! SIMD: the engine follows `ling_llm::quant::set_simd` (the caller checks the CPU and the OS state). Default: portable code.
#![no_std]
extern crate alloc;

pub mod codec;
mod file;
pub mod kern;
pub mod lm;
pub mod tts;

pub use kern::{Par, Serial};
pub use tts::{Options, Session, Tts, Voice};

/// What went wrong, in words the user can act on.
pub type Error = alloc::string::String;
