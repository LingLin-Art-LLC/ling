//! ling-daw `model.rs` as far as the AI engines touch it: a track's name, kind, clips (notes), effects, automation and
//! its instrument's knobs. The kernel copies its project tracks (`TrackDoc`) into these, runs an engine, and copies the
//! result back. Audio clips keep only their place (the engines never read their samples).
#[allow(unused_imports)]
use crate::prelude::*;

pub use ling_fxcore::model::{Curve, Note};
pub use ling_fxcore::Slot as EffectSlot;

use crate::dsp::Instrument;

#[derive(Clone, Debug)]
pub enum ClipData {
    Midi(Vec<Note>),
    /// an audio clip: its file, where it starts in it, gain, pitch and warp (the kernel keeps the rest)
    Audio { path: String, offset_s: f64, gain: f32, pitch: f32, warp: f32 },
}

#[derive(Clone, Debug)]
pub struct Clip {
    pub start: f64,
    pub len: f64,
    pub name: String,
    pub loop_len: f64,
    pub lyric_text: String,
    pub lyric_lang: String,
    pub tag: String,
    pub data: ClipData,
}
impl Clip {
    pub fn end(&self) -> f64 {
        self.start + self.len
    }
    pub fn midi(start: f64, len: f64, name: &str) -> Clip {
        Clip { start, len, name: name.into(), loop_len: 0.0, lyric_text: String::new(), lyric_lang: String::new(), tag: String::new(), data: ClipData::Midi(vec![]) }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AutoLane {
    pub param: String,
    pub points: Vec<(f64, f32)>,
}
impl AutoLane {
    pub fn value_at(&self, beat: f64) -> Option<f32> {
        let p = &self.points;
        if p.is_empty() {
            return None;
        }
        if beat <= p[0].0 {
            return Some(p[0].1);
        }
        if beat >= p[p.len() - 1].0 {
            return Some(p[p.len() - 1].1);
        }
        let i = p.partition_point(|x| x.0 <= beat);
        if i == 0 || i >= p.len() {
            return Some(p[p.len() - 1].1);
        }
        let (a, b) = (p[i - 1], p[i]);
        let t = ((beat - a.0) / (b.0 - a.0).max(1e-9)) as f32;
        Some(a.1 + (b.1 - a.1) * t)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrackKind {
    Instrument,
    Audio,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum RouteKind {
    Send,
    Sidechain,
    Duck,
    Mod,
}

pub struct Track {
    pub name: String,
    pub kind: TrackKind,
    pub color: u32,
    pub patch: String,
    pub inst_kind: String,
    pub inst: Option<Box<dyn Instrument>>,
    pub clips: Vec<Clip>,
    pub effects: Vec<EffectSlot>,
    pub volume: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    pub auto: Vec<AutoLane>,
    pub session: Vec<Clip>,
}

/// ling-daw model.rs `Project`, as far as the arranger's tools touch it (tracks, tempo, the section tags in `meta`, the master
/// automation). The kernel copies its project in and back out.
pub struct Project {
    pub bpm: f64,
    pub tempo_map: Vec<(f64, f64)>,
    pub tracks: Vec<Track>,
    pub meta: Vec<(String, String)>,
    pub master_auto: Vec<AutoLane>,
}

impl Project {
    pub fn bpm_at(&self, beat: f64) -> f64 {
        let mut b = self.bpm;
        for (pb, v) in &self.tempo_map {
            if *pb <= beat {
                b = *v;
            } else {
                break;
            }
        }
        b
    }
    pub fn beats_to_secs(&self, a: f64, b: f64) -> f64 {
        if b <= a {
            return 0.0;
        }
        let (mut cur, mut bpm, mut secs) = (a, self.bpm_at(a), 0.0);
        for (pb, v) in &self.tempo_map {
            if *pb > cur && *pb < b {
                secs += (pb - cur) * 60.0 / bpm;
                cur = *pb;
                bpm = *v;
            }
        }
        secs + (b - cur) * 60.0 / bpm
    }
    pub fn end_beat(&self) -> f64 {
        self.tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.end())).fold(0.0, f64::max)
    }
}

/// ling-daw model.rs `plays_octave_down`: a Prism bass whose sub or oscillators sound an octave under the written notes
pub fn plays_octave_down(t: &Track, preset_name: &str) -> bool {
    let file = t.patch.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = file.rsplit_once('.').map(|x| x.0).unwrap_or(file).to_lowercase();
    let named = stem.contains("bass") || preset_name.to_lowercase().contains("bass");
    if !named {
        return false;
    }
    let Some(i) = t.inst.as_ref() else { return false };
    if t.inst_kind != "prism" {
        return false;
    }
    let ps = i.params();
    let g = |n: &str, d: f32| ps.iter().find(|p| p.0 == n).map(|p| p.1).unwrap_or(d);
    let below = |oct: f32| ((oct * 4.0).round() as i32) < 2;
    g("sub", 0.0) >= 0.3 || (below(g("a oct", 0.5)) && g("a lvl", 0.8) >= 0.3) || (below(g("b oct", 0.5)) && g("b lvl", 0.0) >= 0.3)
}

/// ling-daw model.rs `lift_low_bass`: every note an octave up when the track plays an octave down and is written low
pub fn lift_low_bass(t: &mut Track, preset_name: &str) -> bool {
    if !plays_octave_down(t, preset_name) {
        return false;
    }
    let mut keys: Vec<u8> = t.clips.iter().filter_map(|c| if let ClipData::Midi(n) = &c.data { Some(n.iter().map(|x| x.key).collect::<Vec<_>>()) } else { None }).flatten().collect();
    if keys.is_empty() {
        return false;
    }
    keys.sort_unstable();
    if keys[keys.len() / 2] >= 48 {
        return false;
    }
    for c in t.clips.iter_mut() {
        if let ClipData::Midi(n) = &mut c.data {
            for x in n.iter_mut() {
                x.key = (x.key as u16 + 12).min(127) as u8;
            }
        }
    }
    true
}

impl Track {
    pub fn new(name: &str, kind: TrackKind, color: u32, inst: Option<Box<dyn Instrument>>) -> Track {
        Track {
            name: name.into(),
            kind,
            color,
            patch: String::new(),
            inst_kind: String::new(),
            inst,
            clips: vec![],
            effects: vec![],
            volume: 0.8,
            pan: 0.0,
            mute: false,
            solo: false,
            auto: vec![],
            session: vec![],
        }
    }
}
