//! The kernel's project tracks (`TrackDoc`) as ling-daw's model tracks (`ling_aicore::model::Track`) and back, for the AI
//! engines of `ling-aicore` (New AI Song's sound design and feel, Mix AI's space and riser moves): name, kind, fader, pan,
//! mute / solo, clips with every note field, effects (knobs, bypass, dry/wet), automation lanes and the instrument's knobs.
//! Going back, an effect that is still in its place keeps what the model does not carry (its runtime id, config, source).
//! Also the hooks the crate needs (file reading, an instrument kind's knobs, the tempo tracker).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ling_aicore::dsp::Knobs;
use ling_aicore::model::{AutoLane, Clip, ClipData, EffectSlot, Note, Track, TrackKind};

use super::{fx, AutoDoc, ClipDoc, FxDoc, NoteDoc, TrackDoc, SR};

/// The crate's hooks, set once (the first AI builtin).
pub(super) fn init() {
    static mut DONE: bool = false;
    unsafe {
        if DONE {
            return;
        }
        DONE = true;
    }
    ling_aicore::host::set_reader(|p| crate::vfs::read(p));
    ling_aicore::host::set_instrument_params(|kind| {
        if kind.is_empty() || kind == "audio" {
            return None;
        }
        let mut t = blank(kind);
        t.state.clear();
        Some(t.params())
    });
    ling_aicore::host::set_bpm(|mono, sr| super::tools::bpm(mono, sr));
}

fn blank(kind: &str) -> TrackDoc {
    TrackDoc {
        name: String::new(),
        color: 0,
        kind: String::from("instrument"),
        instrument: String::from(kind),
        patch: String::new(),
        level: 0.8,
        pan: 0.0,
        muted: false,
        solo: false,
        effects: Vec::new(),
        clips: Vec::new(),
        state: Vec::new(),
        config: String::new(),
        session: Vec::new(),
        auto: Vec::new(),
    }
}

pub(super) fn note_in(n: &NoteDoc) -> Note {
    Note { start: n.start, len: n.len, key: n.key, vel: n.vel, pan: n.pan, cutoff: n.cutoff, reso: n.reso, lyric: n.lyric.clone(), bend: n.bend.clone(), press: n.press.clone(), timbre: n.timbre.clone() }
}

pub(super) fn note_out(n: &Note) -> NoteDoc {
    NoteDoc { start: n.start, len: n.len, key: n.key, vel: n.vel, pan: n.pan, cutoff: n.cutoff, reso: n.reso, lyric: n.lyric.clone(), bend: n.bend.clone(), press: n.press.clone(), timbre: n.timbre.clone() }
}

fn clip_in(c: &ClipDoc) -> Clip {
    let data = if c.is_audio() {
        ClipData::Audio { path: c.audio_path.clone(), offset_s: c.offset_s, gain: c.gain, pitch: c.pitch, warp: c.warp }
    } else {
        ClipData::Midi(c.midi_notes.iter().map(note_in).collect())
    };
    Clip { start: c.start, len: c.len, name: c.name.clone(), loop_len: c.loop_len, lyric_text: c.lyric_text.clone(), lyric_lang: c.lyric_lang.clone(), tag: c.tag.clone(), data }
}

fn clip_out(c: &Clip) -> ClipDoc {
    let mut d = ClipDoc { name: c.name.clone(), start: c.start, len: c.len, loop_len: c.loop_len, lyric_text: c.lyric_text.clone(), lyric_lang: c.lyric_lang.clone(), tag: c.tag.clone(), ..ClipDoc::default() };
    match &c.data {
        ClipData::Midi(ns) => d.midi_notes = ns.iter().map(note_out).collect(),
        ClipData::Audio { path, offset_s, gain, pitch, warp } => {
            d.audio_path = path.clone();
            d.offset_s = *offset_s;
            d.gain = *gain;
            d.pitch = *pitch;
            d.warp = *warp;
        },
    }
    d
}

/// an effect of the project as a running slot (its knobs, bypass, dry/wet); one this build does not know is a stand-in
/// with its name and no knobs, so the positions (and the `fx<i>.<p>` lanes) stay right
pub(super) fn slot_in(f: &FxDoc) -> EffectSlot {
    match EffectSlot::new(&f.name, SR as f32) {
        Some(mut s) => {
            for (n, v) in &f.params {
                s.set_named(n, *v);
            }
            s.bypass = f.bypass;
            s.wet = f.wet;
            s
        },
        None => {
            let mut s = EffectSlot::new(ling_fxcore::EFFECT_NAMES[0], SR as f32).expect("an effect");
            s.name = f.name.clone();
            s.params.clear();
            s.bypass = f.bypass;
            s.wet = f.wet;
            s
        },
    }
}

/// a slot back as the project's effect: `old` (the effect that was in this place) keeps its id, config and source
pub(super) fn slot_out(s: &EffectSlot, old: Option<&FxDoc>) -> FxDoc {
    let mut f = match old {
        Some(o) if o.name == s.name => o.clone(),
        _ => fx::new_doc(&s.name).unwrap_or_else(|| FxDoc { name: s.name.clone(), wet: 1.0, ..FxDoc::default() }),
    };
    for (n, v) in &s.params {
        match f.params.iter_mut().find(|p| p.0 == *n) {
            Some(p) => p.1 = *v,
            None => f.params.push((String::from(*n), *v)),
        }
    }
    f.bypass = s.bypass;
    f.wet = s.wet;
    f
}

pub(super) fn track_in(t: &TrackDoc) -> Track {
    let audio = t.is_audio();
    let inst: Option<Box<dyn ling_aicore::dsp::Instrument>> = if audio { None } else { Some(Box::new(Knobs::from_state(&t.instrument, &t.params()))) };
    let mut m = Track::new(&t.name, if audio { TrackKind::Audio } else { TrackKind::Instrument }, t.color, inst);
    m.patch = t.patch.clone();
    m.inst_kind = if audio { String::new() } else { t.instrument.clone() };
    m.clips = t.clips.iter().map(clip_in).collect();
    m.session = t.session.iter().map(clip_in).collect();
    m.effects = t.effects.iter().map(slot_in).collect();
    m.volume = t.level;
    m.pan = t.pan;
    m.mute = t.muted;
    m.solo = t.solo;
    m.auto = t.auto.iter().map(|a| AutoLane { param: a.param.clone(), points: a.points.clone() }).collect();
    m
}

/// write a model track back onto the project's track
pub(super) fn track_out(m: &Track, t: &mut TrackDoc) {
    t.name = m.name.clone();
    t.level = m.volume;
    t.pan = m.pan;
    t.muted = m.mute;
    t.solo = m.solo;
    t.clips = m.clips.iter().map(clip_out).collect();
    t.session = m.session.iter().map(clip_out).collect();
    let fx: Vec<FxDoc> = m.effects.iter().enumerate().map(|(i, s)| slot_out(s, t.effects.get(i))).collect();
    t.effects = fx;
    t.auto = m.auto.iter().map(|a| AutoDoc { param: a.param.clone(), points: a.points.clone() }).collect();
    if let Some(inst) = m.inst.as_ref() {
        let st = inst.state();
        if st != t.params() {
            t.state = st;
        }
    }
}

/// every track of the project as model tracks
pub(super) fn tracks_in(ts: &[TrackDoc]) -> Vec<Track> {
    ts.iter().map(track_in).collect()
}

/// model tracks back onto the project (same count; extra model tracks are ignored)
pub(super) fn tracks_out(ms: &[Track], ts: &mut [TrackDoc]) {
    for (m, t) in ms.iter().zip(ts.iter_mut()) {
        track_out(m, t);
    }
}
