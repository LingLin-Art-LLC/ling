//! ling-daw `dsp` as the AI engines see it: the effects are ling-fxcore's (the very DSP the kernel runs), an instrument
//! is only its knobs. `make_instrument(kind)` asks the host (the kernel's patch model) for the kind's knobs and defaults;
//! the engines read and move them (`params` / `set_param`), the kernel writes them back into the track's state.
#[allow(unused_imports)]
use crate::prelude::*;

pub use ling_fxcore::dsp::{edmfx, fx, master, midi_hz, TAU};

/// The knobs of an instrument (ling-daw `dsp::Instrument`, without the sound).
pub trait Instrument {
    /// Named parameters, 0..1 normalised.
    fn params(&self) -> Vec<(&'static str, f32)>;
    fn set_param(&mut self, name: &str, v: f32);
    /// the knobs as saved (name, value)
    fn state(&self) -> Vec<(String, f32)> {
        self.params().into_iter().map(|(n, v)| (n.to_string(), v)).collect()
    }
    fn load_state(&mut self, s: &[(String, f32)]) {
        for (n, v) in s {
            self.set_param(n, *v);
        }
    }
    fn presets(&self) -> Vec<&'static str> {
        vec![]
    }
}

/// a knob name kept for the life of the system (the engines hold `&'static str` names, as ling-daw's instruments give them)
pub fn intern(name: &str) -> &'static str {
    static NAMES: crate::sync::Mutex<Vec<&'static str>> = crate::sync::Mutex::new(Vec::new());
    let mut v = NAMES.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(s) = v.iter().find(|s| **s == name) {
        return s;
    }
    let s: &'static str = Box::leak(String::from(name).into_boxed_str());
    v.push(s);
    s
}

/// An instrument's knobs: its kind and (name, value) pairs.
pub struct Knobs {
    pub kind: String,
    pub params: Vec<(&'static str, f32)>,
}

impl Knobs {
    pub fn from_state(kind: &str, state: &[(String, f32)]) -> Knobs {
        Knobs { kind: kind.into(), params: state.iter().map(|(n, v)| (intern(n), *v)).collect() }
    }
}

impl Instrument for Knobs {
    fn params(&self) -> Vec<(&'static str, f32)> {
        self.params.clone()
    }
    fn set_param(&mut self, name: &str, v: f32) {
        if !v.is_finite() {
            return;
        }
        if let Some(p) = self.params.iter_mut().find(|p| p.0 == name) {
            p.1 = v.clamp(0.0, 1.0);
        }
    }
}

/// a fresh instrument of a kind (its default knobs, from the host); None for a kind the host does not know
pub fn make_instrument(kind: &str, _sr: f32) -> Option<Box<dyn Instrument>> {
    let p = crate::host::instrument_params(kind)?;
    Some(Box::new(Knobs::from_state(kind, &p)))
}
