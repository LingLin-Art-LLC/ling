//! Hooks the host (the kernel) fills in: reading a file (the CMU pronouncing dictionary) and an instrument kind's knobs
//! (for `dsp::make_instrument`).
use alloc::string::String;
use alloc::vec::Vec;

static mut READ: Option<fn(&str) -> Option<Vec<u8>>> = None;
static mut INST: Option<fn(&str) -> Option<Vec<(String, f32)>>> = None;

/// Set the function that reads a whole file (the kernel: vfs).
pub fn set_reader(f: fn(&str) -> Option<Vec<u8>>) {
    unsafe { READ = Some(f) };
}

/// Set the function that lists an instrument kind's knobs and their defaults (the kernel: its patch model).
pub fn set_instrument_params(f: fn(&str) -> Option<Vec<(String, f32)>>) {
    unsafe { INST = Some(f) };
}

pub fn read(path: &str) -> Result<Vec<u8>, ()> {
    match unsafe { READ } {
        Some(f) => f(path).ok_or(()),
        None => Err(()),
    }
}

pub fn read_to_string(path: &str) -> Result<String, ()> {
    let b = read(path)?;
    String::from_utf8(b).map_err(|_| ())
}

/// no environment on LingOS
pub fn env_var(_k: &str) -> Result<String, ()> {
    Err(())
}

pub fn instrument_params(kind: &str) -> Option<Vec<(String, f32)>> {
    unsafe { INST }.and_then(|f| f(kind))
}

static mut PINYIN: Option<fn(char) -> Option<&'static str>> = None;
static mut BPM: Option<fn(&[f32], u32) -> f32> = None;

/// Set the Hanzi reader (the `pinyin` crate's default reading, tone number at the end: "zhong1").
pub fn set_pinyin(f: fn(char) -> Option<&'static str>) {
    unsafe { PINYIN = Some(f) };
}

/// Set the tempo tracker for recordings (ling-music `analysis::bpm`: mono samples, rate -> bpm, 0 = none).
pub fn set_bpm(f: fn(&[f32], u32) -> f32) {
    unsafe { BPM = Some(f) };
}

pub fn to_pinyin(c: char) -> Option<&'static str> {
    unsafe { PINYIN }.and_then(|f| f(c))
}

pub fn bpm(mono: &[f32], sr: u32) -> f32 {
    unsafe { BPM }.map(|f| f(mono, sr)).unwrap_or(0.0)
}

#[macro_export]
macro_rules! host_log {
    ($($t:tt)*) => {{
        let _ = alloc::format!($($t)*);
    }};
}
