//! The piano roll's theory assistant, Compose ("Write it"), the style thumbprint and Derive on LingOS: ling-daw's
//! `api/theory_api.rs` (`daw_th_*`, `daw_style_*`, `daw_derive_*`) over the kernel's project model.
//!
//! The music itself is in [`super::theory`], [`super::compose`] and [`super::harmonize`]: the desktop's modules, generated
//! from its source (no_std + libm) and host-tested against it, so a spec written on either machine gives the same notes for the
//! same seed. The analysis of the clip being edited is cached per project revision (the piano roll asks every frame).
//!
//! Instruments: the kernel keeps an instrument as its saved knob list (`TrackDoc::state`, the PC's `state` field), and the
//! desktop's parameter list of every instrument (names, order, defaults) is `inst_params.txt`, generated from ling-daw: Derive
//! and Articulate see exactly the parameters the PC's instrument has. A Ling Membrane's state is per drum (`kick.tune`,
//! `bus.drive`); as on the PC with its first drum selected (the part the LingOS panel shows), the Kick and the kit bus.
//!
//! Not here: `daw_lib_scan` and `daw_style_from_file` (the MIDI library) - they read files the PC way; `daw_roll_arp` is in
//! [`super::tools`].

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::compose::{self, Kind, Part, Spec};
use super::fm::Fm;
use super::theory::{self, Chord, Key, KeySection, Phrase, N};
use super::{ClipDoc, Daw, NoteDoc, ProjectDoc, TrackDoc};
use crate::lingrt::{is_list, list_from, list_items, mk_str, num, to_f64, to_string};

#[allow(dead_code)]
pub(super) struct Analysis {
    pub notes: Vec<N>,
    pub keys: Vec<KeySection>,
    pub chords: Vec<Chord>,
    pub roles: Vec<(u8, i32)>,
    pub phrases: Vec<Phrase>,
    pub main: Key,
    pub confidence: f64,
    pub mono: bool,
    pub harmony_from_others: bool,
    pub clip_start: f64,
    pub clip_len: f64,
    pub support: Vec<bool>,
    pub repeated: Vec<bool>,
    pub clash: Vec<bool>,
    pub others_sorted: Vec<N>,
}

pub(super) fn is_drums(t: &TrackDoc) -> bool {
    t.instrument == "drums" || t.instrument == "drum"
}

/// the notes of a clip in absolute beats, with the loop unrolled (theory_api.rs `expand`)
pub(super) fn expand(c: &ClipDoc) -> Vec<N> {
    if c.is_audio() {
        return vec![];
    }
    let ll = if c.loop_len >= 0.25 && c.loop_len < c.len { c.loop_len } else { 0.0 };
    let mut out = vec![];
    for n in &c.midi_notes {
        if ll > 0.0 {
            if n.start >= ll {
                continue;
            }
            let mut s = n.start;
            while s < c.len {
                out.push(N { start: c.start + s, len: n.len.min(c.len - s), key: n.key, vel: n.vel });
                s += ll;
            }
        } else if n.start < c.len {
            out.push(N { start: c.start + n.start, len: n.len.min(c.len - n.start).max(0.03), key: n.key, vel: n.vel });
        }
    }
    out
}

fn mono_score(notes: &[N]) -> f64 {
    if notes.is_empty() {
        return 1.0;
    }
    let mut on: Vec<i64> = notes.iter().map(|n| (n.start * 8.0).round() as i64).collect();
    on.sort();
    let mut distinct = on.clone();
    distinct.dedup();
    notes.len() as f64 / distinct.len().max(1) as f64
}

pub(super) fn analyze(p: &ProjectDoc, t: usize, c: usize) -> Option<Analysis> {
    let track = p.tracks.get(t)?;
    if is_drums(track) {
        return None;
    }
    let clip = track.clips.get(c)?;
    if clip.is_audio() {
        return None;
    }
    let own: Vec<N> = clip.midi_notes.iter().map(|n| N { start: n.start, len: n.len, key: n.key, vel: n.vel }).collect();
    let (cs, ce) = (clip.start, clip.start + clip.len.max(4.0));
    let mut others: Vec<N> = vec![];
    let mut votes: Vec<theory::TrackVote> = vec![];
    for (ti, tr) in p.tracks.iter().enumerate() {
        if ti == t || is_drums(tr) {
            continue;
        }
        let mut mine: Vec<N> = vec![];
        for cl in &tr.clips {
            if cl.end() <= cs || cl.start >= ce {
                continue;
            }
            for n in expand(cl) {
                if n.end() > cs && n.start < ce {
                    let start = (n.start - cs).max(0.0);
                    mine.push(N { start, len: (n.end() - cs - start).max(0.03), ..n });
                }
            }
        }
        if mine.is_empty() {
            continue;
        }
        let (_, w) = theory::prominence(&mine);
        votes.push(theory::TrackVote { notes: mine.clone(), weight: w });
        for n in &mine {
            others.push(N { vel: (n.vel as f64 * w).clamp(0.05, 2.5) as f32, ..*n });
        }
    }
    let total = clip.len.clamp(4.0, 16384.0);
    let (_, own_w) = theory::prominence(&own);
    votes.push(theory::TrackVote { notes: own.clone(), weight: own_w.max(0.5) });
    let mut all = own.clone();
    all.extend(others.iter().copied());
    let keys = theory::key_sections_vote(&votes, total, 4.0);
    let keys = if keys.is_empty() { theory::key_sections(&all, total, 4.0) } else { keys };
    let keys = theory::merge_short_keys(keys, 20.0);
    let main = keys.iter().max_by(|a, b| (a.end - a.start).partial_cmp(&(b.end - b.start)).unwrap()).map(|k| k.key).unwrap_or(Key::new(0, true));
    let (_, conf, _) = theory::detect_key(&all, 0.0, total);
    let mono = mono_score(&own) < 1.4;
    let from_others = mono && others.len() >= 6;
    let harmony: Vec<N> = if from_others {
        others.clone()
    } else {
        let mut h = own.clone();
        h.extend(others.iter().copied());
        h
    };
    let poly = mono_score(&harmony) >= 1.4;
    let chords = theory::detect_chords(&harmony, total, if poly { 2.0 } else { 4.0 }, !poly);
    let roles = theory::note_roles(&own, &keys, &chords);
    let phrases = theory::phrases(&own, &chords, &keys);
    let mut sorted: Vec<&N> = others.iter().collect();
    sorted.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap());
    let support: Vec<bool> = own
        .iter()
        .map(|n| {
            let lo = sorted.partition_point(|o| o.start < n.start - 8.0);
            sorted[lo..].iter().take_while(|o| o.start <= n.start + 0.02).any(|o| o.end() > n.start + 0.02 && o.key % 12 == n.key % 12)
        })
        .collect();
    let mut seen: alloc::collections::BTreeMap<(u8, i64), usize> = Default::default();
    let cell = |n: &N| (n.key, ((n.start % 4.0) * 4.0).round() as i64);
    for n in &own {
        *seen.entry(cell(n)).or_insert(0) += 1;
    }
    let repeated: Vec<bool> = own.iter().map(|n| seen.get(&cell(n)).copied().unwrap_or(0) >= 3).collect();
    let others_sorted: Vec<N> = sorted.iter().map(|o| **o).collect();
    let clash: Vec<bool> = own.iter().map(|n| theory::clashes_with_others(&others_sorted, n.start, n.len, n.key)).collect();
    Some(Analysis { notes: own, keys, chords, roles, phrases, main, confidence: conf, mono, harmony_from_others: from_others, clip_start: cs, clip_len: clip.len, support, repeated, clash, others_sorted })
}

fn project_parts(p: &ProjectDoc) -> Vec<Part> {
    let mut parts = vec![];
    for tr in &p.tracks {
        if tr.is_audio() {
            continue;
        }
        let mut notes = vec![];
        for c in &tr.clips {
            notes.extend(expand(c));
        }
        if !notes.is_empty() {
            parts.push(Part { name: tr.name.clone(), drums: is_drums(tr), notes });
        }
    }
    parts
}

// ── the instrument's knobs (Derive) ──────────────────────────────────────────

/// ling-daw `Instrument::name()` by the track's instrument kind (the same table as `daw_track_inst`)
pub(super) fn inst_name(t: &TrackDoc) -> &str {
    match t.instrument.as_str() {
        "synth" | "" => "Ling Synth X",
        "drums" | "drum" => "Ling Membrane",
        "prism" => "Ling Prism",
        "nova" => "Ling Nova",
        "growl" => "Ling Growl",
        "voice" => "Ling Voice",
        "chip" => "Ling Chip",
        "cinema" => "Ling Cinema",
        "pluck" => "Ling Pluck",
        "slicer" => "Ling Slicer",
        "sampler" => "Sampler",
        "sf2" => "SoundFont",
        "script" => "Script Synth",
        other => other,
    }
}

/// every desktop instrument's parameter list with its defaults, in the desktop's order (generated from ling-daw, see the file)
static INST_PARAMS: &str = include_str!("inst_params.txt");

/// the desktop's `Instrument::params()` names and defaults for an instrument kind (the Membrane with its first drum selected)
fn param_table(kind: &str) -> Option<Vec<(&'static str, f32)>> {
    let kind = match kind {
        "" => "synth",
        "drum" => "drums",
        k => k,
    };
    let head = format!("[{kind}]");
    let v: Vec<(&'static str, f32)> = INST_PARAMS
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .skip_while(|l| *l != head)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter_map(|l| l.rsplit_once('='))
        .filter_map(|(n, x)| x.parse::<f32>().ok().map(|x| (n, x)))
        .collect();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// where a parameter lives in the track's saved state: a Membrane keeps its knobs per drum ("kick.tune", "bus.drive")
fn state_key(t: &TrackDoc, name: &str) -> String {
    if !is_drums(t) {
        return String::from(name);
    }
    match name.strip_prefix("bus ") {
        Some(r) => format!("bus.{r}"),
        None => format!("kick.{name}"),
    }
}

/// the parameters `Instrument::params()` lists on the desktop: the instrument's table, each knob at its saved value (or its default
/// when the project never saved it); an instrument the table does not know gives its saved knobs
pub(super) fn inst_params(t: &TrackDoc) -> Vec<(String, f32)> {
    let Some(rows) = param_table(&t.instrument) else { return t.params() };
    rows.into_iter()
        .map(|(n, def)| {
            let k = state_key(t, n);
            (String::from(n), t.state.iter().find(|(x, _)| *x == k).map(|(_, v)| *v).unwrap_or(def))
        })
        .collect()
}

/// `Instrument::set_param` into the saved state (a knob the state did not hold yet is added)
pub(super) fn inst_set(t: &mut TrackDoc, name: &str, v: f32) {
    if !v.is_finite() {
        return;
    }
    let k = state_key(t, name);
    let v = v.clamp(0.0, 1.0);
    if let Some(slot) = t.state.iter_mut().find(|(x, _)| *x == k) {
        slot.1 = v;
        return;
    }
    // a Membrane writes its state drum by drum: a new knob of a drum goes after that drum's others, as the PC saves it
    let at = match k.split_once('.') {
        Some((part, _)) if is_drums(t) => t.state.iter().rposition(|(x, _)| x.split_once('.').map_or(false, |(p, _)| p == part)).map(|i| i + 1),
        _ => None,
    };
    match at {
        Some(i) => t.state.insert(i, (k, v)),
        None => t.state.push((k, v)),
    }
}

fn derive_musical(name: &str) -> bool {
    let b = name.as_bytes();
    let tuning = b.len() >= 2 && b[0] == b't' && b[1..].iter().all(|c| c.is_ascii_digit());
    !(tuning || matches!(name, "root" | "scale" | "stretch" | "whl" | "out" | "gain" | "level" | "tempo" | "bpm" | "vol" | "volume" | "pan"))
}

fn derive_core(name: &str) -> bool {
    let b = name.as_bytes();
    let mseg = b.len() > 3 && b[0] == b'm' && b[1].is_ascii_digit() && b[2] == b' ';
    !(name.starts_with("x ") || mseg)
}

fn derive_label(t: &TrackDoc) -> String {
    if is_drums(t) {
        format!("{} {} drum", inst_name(t), "Kick")
    } else {
        inst_name(t).to_string()
    }
}

/// up to 24 of the parameters worth changing (theory_api.rs `derive_pick`)
pub(super) fn derive_pick(params: &[(String, f32)], seed: u64) -> Vec<(String, f32)> {
    const KEY: [&str; 36] = ["tune", "tension", "hardness", "body", "strike", "wires", "cut", "res", "drive", "amp a", "amp d", "amp s", "amp r", "flt d", "fenv", "a det", "b det", "a wave", "b wave", "a uni", "sub", "noise", "hz mix", "ch mix", "dl mix", "rv mix", "rv size", "ph mix", "glide", "cutoff", "resonance", "attack", "decay", "sustain", "release", "detune"];
    let all: Vec<(String, f32)> = params.iter().filter(|(n, _)| derive_core(n) && derive_musical(n)).cloned().collect();
    let mut rng = compose::Rng::new(seed + 3);
    let mut order: Vec<usize> = (0..all.len()).filter(|k| KEY.contains(&all[*k].0.as_str())).collect();
    order.truncate(14);
    let mut rest: Vec<usize> = (0..all.len()).filter(|k| !order.contains(k)).collect();
    for k in (1..rest.len()).rev() {
        let j = (rng.next() % (k as u64 + 1)) as usize;
        rest.swap(k, j);
    }
    order.extend(rest.into_iter().take(24 - order.len()));
    order.sort_unstable();
    order.iter().map(|k| (all[*k].0.replace(' ', "_"), all[*k].1)).collect()
}

pub(super) fn derive_json(p: &[(String, f32)]) -> String {
    format!("{{{}}}", p.iter().map(|(n, v)| format!("\"{n}\": {v:.2}")).collect::<Vec<_>>().join(", "))
}

/// the worked example's answer (theory_api.rs `daw_derive_example`)
pub(super) fn derive_example_moves(picked: &[(String, f32)]) -> Vec<(String, f32)> {
    const MOVES: [f32; 6] = [0.18, -0.15, 0.22, -0.12, 0.14, -0.2];
    picked
        .iter()
        .enumerate()
        .map(|(k, (n, v))| {
            let d = MOVES[k % MOVES.len()];
            let nv = if (v + d).clamp(0.0, 1.0) == *v { v - d } else { v + d };
            (n.clone(), nv.clamp(0.0, 1.0))
        })
        .collect()
}

/// a model's reply applied to the knobs: (name, new value) for every one that moves (theory_api.rs `daw_derive_apply`)
pub(super) fn derive_apply_plan(params: &[(String, f32)], reply: &str, amount: f64) -> Vec<(String, f32)> {
    let fields = compose::fields_from_json(reply);
    let mut out: Vec<(String, f32)> = vec![];
    for (k, v) in fields {
        let Ok(target) = v.trim().parse::<f64>() else { continue };
        let key = k.replace('_', " ");
        let Some((name, old)) = params.iter().find(|(n, _)| n.to_lowercase() == key || n.to_lowercase().replace(' ', "_") == k) else { continue };
        if !derive_core(name) || !derive_musical(name) || !target.is_finite() {
            continue;
        }
        // the desktop reads `old` from the list taken before any change, so a name given twice moves from the same start
        let nv = (*old as f64 + (target.clamp(0.0, 1.0) - *old as f64) * amount).clamp(0.0, 1.0) as f32;
        if (nv - old).abs() > 0.002 {
            out.push((name.clone(), nv));
        }
        if out.len() >= 48 {
            break;
        }
    }
    out
}

/// a drift of about a third of the knobs (theory_api.rs `daw_derive_local`)
pub(super) fn derive_local_plan(params: &[(String, f32)], seed: u64, amount: f64) -> Vec<(String, f32)> {
    let mut rng = compose::Rng::new(seed + 7);
    let mut out = vec![];
    for (name, old) in params {
        if !derive_core(name) || !derive_musical(name) || !rng.chance(0.35) {
            continue;
        }
        let nv = (*old as f64 + (rng.f() - 0.5) * 2.0 * amount * 0.3).clamp(0.0, 1.0) as f32;
        if (nv - old).abs() > 0.002 {
            out.push((name.clone(), nv));
        }
    }
    out
}

// ── the spec (daw_th_spec / _summary / _generate) ────────────────────────────

/// (prompt, model reply, style fields, the clip's key) -> the normalised spec text
pub(super) fn spec_text(prompt: &str, reply: &str, style: &str, key: Key) -> String {
    let kw = compose::parse_fields(prompt);
    let mut js = compose::fields_from_json(reply);
    let lower = prompt.to_lowercase();
    js.retain(|(k, _)| match k.as_str() {
        "key" => lower.contains("key"),
        "prog" => lower.contains("progression") || lower.contains("chords"),
        _ => true,
    });
    let kind0 = Spec::from_fields(&[&js, &kw], key, Kind::Melody).kind;
    let mut layers: Vec<Vec<(String, String)>> = vec![];
    if !style.is_empty() {
        let sf: Vec<(String, String)> = compose::style_fields_for(style, kind0).into_iter().filter(|(k, _)| k != "key" && k != "prog" && k != "cpb").collect();
        layers.push(sf);
    }
    layers.push(js);
    layers.push(kw);
    let refs: Vec<&[(String, String)]> = layers.iter().map(|l| &l[..]).collect();
    let spec = Spec::from_fields(&refs, key, kind0);
    let mut text = spec.to_fields();
    if spec.prog.is_empty() {
        text += ";harmony=project";
    }
    text
}

pub(super) fn spec_summary(text: &str) -> String {
    let s = Spec::from_text(text, Key::new(0, true), Kind::Melody);
    let mut line = s.summary();
    if text.contains("harmony=project") {
        if !s.prog_text.is_empty() {
            line = line.replace(&format!(" | {}", s.prog_text), "");
        }
        line += " | over the project's chords";
    }
    line
}

/// the spec for a clip and the notes it writes (relative to `start`): the project's chords are followed when the request names none
pub(super) fn spec_notes(text: &str, start: f64, an: Option<&Analysis>) -> (Spec, Vec<N>) {
    let key0 = an.map(|an| an.main).unwrap_or(Key::new(0, true));
    let mut spec = Spec::from_text(text, key0, Kind::Melody);
    if spec.prog.is_empty() && text.contains("harmony=project") {
        if let Some(an) = an {
            let end = start + spec.bars as f64 * 4.0;
            let mut h: Vec<(f64, f64, u8, usize)> = an.chords.iter().filter(|ch| ch.end() > start && ch.start < end).map(|ch| ((ch.start - start).max(0.0), (ch.end().min(end) - ch.start.max(start)).max(0.25), ch.root, ch.q)).collect();
            h.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap());
            if h.len() >= 2 {
                let n = h.len();
                for i in 0..n {
                    let next = if i + 1 < n { h[i + 1].0 } else { spec.bars as f64 * 4.0 };
                    if i == 0 {
                        h[i].0 = 0.0;
                    }
                    h[i].1 = (next - h[i].0).max(0.25);
                }
                spec.harmony = h;
            }
        }
    }
    let notes = compose::generate(&spec);
    (spec, notes)
}

// ── the cache and the style story ────────────────────────────────────────────

struct Cache {
    rev: u64,
    t: usize,
    c: usize,
    a: Option<alloc::rc::Rc<Analysis>>,
    style_rev: u64,
}

static mut CACHE: Cache = Cache { rev: u64::MAX, t: 0, c: 0, a: None, style_rev: u64::MAX };

fn cache() -> &'static mut Cache {
    unsafe { &mut *(&raw mut CACHE) }
}

fn th(d: &Daw, t: usize, c: usize) -> Option<alloc::rc::Rc<Analysis>> {
    let k = cache();
    if k.rev == d.rev && k.t == t && k.c == c {
        return k.a.clone();
    }
    let a = analyze(&d.project, t, c).map(alloc::rc::Rc::new);
    k.rev = d.rev;
    k.t = t;
    k.c = c;
    k.a = a.clone();
    a
}

fn meta_get(p: &ProjectDoc, key: &str) -> String {
    p.meta.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default()
}

/// recompute the style story into the project's metadata when the notes changed since the last time (theory_api.rs `refresh_style`)
fn refresh_style(d: &mut Daw) {
    if cache().style_rev == d.rev {
        return;
    }
    let st = compose::thumbprint(&project_parts(&d.project), d.project.tempo_bpm);
    for (k, v) in [("style_story", st.story), ("style_fields", st.fields)] {
        if let Some(slot) = d.project.meta.iter_mut().find(|(x, _)| x == k) {
            slot.1 = v;
        } else {
            d.project.meta.push((k.to_string(), v));
        }
    }
    cache().style_rev = d.rev;
}

fn touch(d: &mut Daw) {
    d.dirty = true;
    d.rev += 1;
}

fn sel_list(args: &[u64], i: usize) -> Vec<usize> {
    match args.get(i) {
        Some(&v) if is_list(v) => list_items(v).iter().filter(|x| crate::lingrt::is_num(**x)).map(|x| to_f64(*x).max(0.0) as usize).collect(),
        _ => vec![],
    }
}

pub(super) fn dispatch(name: &[u8], args: &[u64], d: &mut Daw) -> Option<u64> {
    if !(name.starts_with(b"daw_th_") || name.starts_with(b"daw_style_") || name.starts_with(b"daw_derive_")) {
        return None;
    }
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let u = |i: usize| n(i).max(0.0) as usize;
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let empty = || list_from(Vec::new());
    Some(match name {
        b"daw_th_summary" => {
            let Some(an) = th(d, u(0), u(1)) else { return Some(empty()) };
            let count = |r: u8| an.roles.iter().filter(|x| x.0 == r).count() as f64;
            list_from(vec![
                mk_str(&an.main.name()),
                num(an.main.tonic as f64),
                num(an.main.minor as i32 as f64),
                num(an.confidence),
                num(an.chords.len() as f64),
                num(count(theory::R_OUT)),
                num(count(theory::R_TENSION)),
                num(count(theory::R_PASS)),
                num(an.mono as i32 as f64),
                num(an.keys.len().saturating_sub(1) as f64),
                num(an.harmony_from_others as i32 as f64),
            ])
        },
        b"daw_th_keys" => {
            let Some(an) = th(d, u(0), u(1)) else { return Some(empty()) };
            list_from(an.keys.iter().flat_map(|k| [num(k.start), num(k.end.min(an.clip_len.max(4.0))), num(k.key.tonic as f64), num(k.key.minor as i32 as f64), mk_str(&k.key.name())]).collect())
        },
        b"daw_th_chords" => {
            let Some(an) = th(d, u(0), u(1)) else { return Some(empty()) };
            let mut v = vec![];
            for ch in &an.chords {
                let k = theory::key_at(&an.keys, ch.start).unwrap_or(an.main);
                v.extend([num(ch.start), num(ch.len), num(ch.root as f64), num(ch.q as f64), mk_str(&ch.name(k)), mk_str(&theory::roman(ch, k)), num(theory::chord_diatonic(ch, k) as i32 as f64), num(ch.implied as i32 as f64)]);
            }
            list_from(v)
        },
        b"daw_th_roles" => {
            let Some(an) = th(d, u(0), u(1)) else { return Some(empty()) };
            list_from(an.roles.iter().flat_map(|(r, s)| [num(*r as f64), num(*s as f64)]).collect())
        },
        b"daw_th_phrases" => {
            let Some(an) = th(d, u(0), u(1)) else { return Some(empty()) };
            list_from(an.phrases.iter().flat_map(|p| [num(p.start), num(p.end), mk_str(p.kind), mk_str(&p.label)]).collect())
        },
        b"daw_th_harm_summary" => mk_str(&super::harmonize::parse_prompt(&s(0)).summary()),
        b"daw_th_harmonize" => {
            // (t, c, [selected note indices, empty = all], ref track (-1 = every other track), prompt, dest track) -> notes written
            let (t, c, rt, dst) = (u(0), u(1), n(3), u(5));
            let spec = super::harmonize::parse_prompt(&s(4));
            let sel = sel_list(args, 2);
            let Some(an) = th(d, t, c) else { return Some(num(0.0)) };
            let (cs, clen) = match d.project.tracks.get(t).and_then(|x| x.clips.get(c)) {
                Some(cl) if !cl.is_audio() => (cl.start, cl.len),
                _ => return Some(num(0.0)),
            };
            let melody: Vec<N> = an.notes.iter().enumerate().filter(|(i, _)| sel.is_empty() || sel.contains(i)).map(|(_, n)| *n).collect();
            if melody.is_empty() || dst >= d.project.tracks.len() {
                return Some(num(0.0));
            }
            let chords: Vec<Chord> = if rt >= 0.0 && rt as usize != t {
                let mut ref_notes: Vec<N> = vec![];
                if let Some(tr) = d.project.tracks.get(rt as usize) {
                    for cl in &tr.clips {
                        if cl.end() <= cs || cl.start >= cs + clen {
                            continue;
                        }
                        for n in expand(cl) {
                            if n.end() > cs && n.start < cs + clen {
                                let start = (n.start - cs).max(0.0);
                                ref_notes.push(N { start, len: (n.end() - cs - start).max(0.03), ..n });
                            }
                        }
                    }
                }
                if ref_notes.len() >= 3 {
                    let poly = mono_score(&ref_notes) >= 1.4;
                    theory::detect_chords(&ref_notes, clen.clamp(4.0, 16384.0), if poly { 2.0 } else { 4.0 }, !poly)
                } else {
                    an.chords.clone()
                }
            } else {
                an.chords.clone()
            };
            let mut out = super::harmonize::harmonize(&melody, &chords, &an.keys, an.main, &spec);
            if out.is_empty() {
                return Some(num(0.0));
            }
            out.sort_by(|x, y| x.start.partial_cmp(&y.start).unwrap());
            let mut clip = ClipDoc { name: String::from("Harmony"), start: cs, len: clen, ..ClipDoc::default() };
            for n in &out {
                clip.midi_notes.push(NoteDoc::new(n.start, n.len, n.key, n.vel));
            }
            let count = out.len();
            d.project.tracks[dst].clips.push(clip);
            touch(d);
            num(count as f64)
        },
        b"daw_th_next" => {
            let Some(an) = th(d, u(0), u(1)) else { return Some(empty()) };
            let beat = n(2);
            let prev = an.chords.iter().rev().find(|c| c.start < beat - 0.01);
            let hist: Vec<Chord> = an.chords.iter().filter(|c| c.start < beat - 0.01).cloned().collect();
            let key = theory::key_at(&an.keys, beat).unwrap_or(an.main);
            let cands = theory::next_chords(key, prev, &hist);
            list_from(
                cands
                    .into_iter()
                    .flat_map(|(root, q, rom, sc)| {
                        let ch = Chord { start: 0.0, len: 1.0, root, q, bass: root, implied: false };
                        [mk_str(&rom), mk_str(&ch.name(key)), num(root as f64), num(q as f64), num(sc)]
                    })
                    .collect(),
            )
        },
        b"daw_th_insert_chord" => {
            let (t, c, beat, len, root, q) = (u(0), u(1), n(2).max(0.0), n(3).max(0.25), u(4) as u8 % 12, u(5).min(theory::QUAL.len() - 1));
            let Some(cl) = d.project.tracks.get_mut(t).and_then(|x| x.clips.get_mut(c)).filter(|cl| !cl.is_audio()) else { return Some(num(0.0)) };
            let prev: Vec<u8> = cl.midi_notes.iter().filter(|x| x.start < beat - 0.01 && x.start + x.len > beat - 0.05).map(|x| x.key).collect();
            let notes = theory::voice(root, q, &prev, 48, 76);
            for k in &notes {
                cl.midi_notes.push(NoteDoc::new(beat, len * 0.97, *k, 0.8));
            }
            touch(d);
            num(notes.len() as f64)
        },
        b"daw_th_autocorrect" => {
            let (t, c, mask, apply) = (u(0), u(1), u(2) as u32, n(3) > 0.5);
            let Some(an) = th(d, t, c) else { return Some(empty()) };
            let order = if args.len() > 4 { n(4).clamp(0.0, 1.0) } else { 0.75 };
            let (fixed, changed, rep) = theory::autocorrect_ctx(&an.notes, 0.0, &an.keys, &an.chords, mask, &theory::FixCtx { order, support: &an.support, repeated: &an.repeated, clash: &an.clash, others: &an.others_sorted });
            if apply && rep.total() > 0 {
                if let Some(cl) = d.project.tracks.get_mut(t).and_then(|x| x.clips.get_mut(c)).filter(|cl| !cl.is_audio()) {
                    let nv = &mut cl.midi_notes;
                    for (i, f) in fixed.iter().enumerate() {
                        if changed.get(i) == Some(&true) {
                            if let Some(x) = nv.get_mut(i) {
                                x.start = f.start;
                                x.len = f.len;
                                x.key = f.key;
                            }
                        }
                    }
                    let mut idx = 0usize;
                    nv.retain(|_| {
                        let keep = fixed.get(idx).map_or(true, |f| f.len > 0.0);
                        idx += 1;
                        keep
                    });
                }
                touch(d);
            }
            list_from(vec![num(rep.total() as f64), num(rep.key as f64), num(rep.tension as f64), num(rep.timing as f64), num(rep.dupes as f64), num(rep.passing as f64)])
        },
        b"daw_th_retune" => {
            let (t, c) = (u(0), u(1));
            let Some(an) = th(d, t, c) else { return Some(num(0.0)) };
            let to = Key::new(u(2) as u8 % 12, n(3) > 0.5);
            if to == an.main {
                return Some(num(0.0));
            }
            let moved = theory::retune(&an.notes, an.main, to);
            let mut n_changed = 0;
            if let Some(cl) = d.project.tracks.get_mut(t).and_then(|x| x.clips.get_mut(c)).filter(|cl| !cl.is_audio()) {
                for (i, m) in moved.iter().enumerate() {
                    if let Some(x) = cl.midi_notes.get_mut(i) {
                        if x.key != m.key {
                            x.key = m.key;
                            n_changed += 1;
                        }
                    }
                }
            }
            touch(d);
            num(n_changed as f64)
        },
        b"daw_th_vocab" => mk_str(&format!("styles: {}. kinds: melody, chords, bass, arp, pad. contours: arch, rise, fall, wave, flat. feels: straight, syncopated, offbeat, swing, driving, staccato, sustained. densities: sparse, medium, busy.", compose::style_names().join(", "))),
        b"daw_th_spec" => {
            // (prompt, model reply, style fields, t, c) -> normalised spec text. Priority: the prompt's own words, then the model, then the style.
            let key = th(d, u(3), u(4)).map(|an| an.main).unwrap_or(Key::new(0, true));
            mk_str(&spec_text(&s(0), &s(1), &s(2), key))
        },
        b"daw_th_spec_summary" => mk_str(&spec_summary(&s(0))),
        b"daw_th_generate" => {
            // (t, c, spec text, start beat, mode) -> notes written. mode 0 replaces the clip's notes, 1 adds at `start`, 2 replaces the stretch.
            let (t, c) = (u(0), u(1));
            let start = n(3).max(0.0);
            let an = th(d, t, c);
            let (spec, notes) = spec_notes(&s(2), start, an.as_deref());
            let mode = n(4);
            let Some(cl) = d.project.tracks.get_mut(t).and_then(|x| x.clips.get_mut(c)).filter(|cl| !cl.is_audio()) else { return Some(num(0.0)) };
            if mode < 0.5 {
                cl.midi_notes.clear();
            } else if mode > 1.5 {
                let end = start + spec.bars as f64 * 4.0;
                cl.midi_notes.retain(|n| n.start < start - 1e-6 || n.start >= end - 1e-6);
            }
            let before = cl.midi_notes.len();
            for x in &notes {
                cl.midi_notes.push(NoteDoc::new(x.start + start, x.len, x.key, x.vel));
            }
            let need = start + spec.bars as f64 * 4.0;
            if cl.len < need {
                cl.len = need;
            }
            let added = cl.midi_notes.len() - before;
            touch(d);
            num(added as f64)
        },
        // ── style thumbprint ──
        b"daw_style_thumbprint" => {
            refresh_style(d);
            mk_str(&meta_get(&d.project, "style_story"))
        },
        b"daw_style_fields" => mk_str(&meta_get(&d.project, "style_fields")),
        b"daw_style_edit" => {
            let mut f = compose::split_fields(&meta_get(&d.project, "style_fields"));
            for (k, v) in compose::parse_fields(&s(0)) {
                let key = match k.as_str() {
                    "density" => "lead.density".to_string(),
                    "contour" => "lead.contour".to_string(),
                    _ => k,
                };
                f.retain(|(x, _)| *x != key);
                f.push((key, v));
            }
            mk_str(&f.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";"))
        },
        // ── derive ──
        b"daw_derive_prompt" => {
            let Some(t) = d.project.tracks.get(u(0)).filter(|t| !t.is_audio()) else { return Some(mk_str("")) };
            let picked = derive_pick(&inst_params(t), u(1) as u64);
            mk_str(&format!("{} parameters (each 0 to 1): {}", derive_label(t), derive_json(&picked)))
        },
        b"daw_derive_example" => {
            let Some(t) = d.project.tracks.get(u(0)).filter(|t| !t.is_audio()) else { return Some(mk_str("")) };
            let picked = derive_pick(&inst_params(t), u(1) as u64 + 101);
            let changed = derive_example_moves(&picked);
            mk_str(&format!("<|user|>\n{} parameters (each 0 to 1): {}\nRequest: a similar but different sound\n<|assistant|>\n{}\n", derive_label(t), derive_json(&picked), derive_json(&changed)))
        },
        b"daw_derive_apply" => {
            // (t, model reply, amount 0..4) -> parameters changed; names the instrument does not have are ignored
            let amount = n(2).clamp(0.0, 4.0);
            let Some(t) = d.project.tracks.get_mut(u(0)).filter(|t| !t.is_audio()) else { return Some(num(0.0)) };
            let plan = derive_apply_plan(&inst_params(t), &s(1), amount);
            for (k, v) in &plan {
                inst_set(t, k, *v);
            }
            touch(d);
            num(plan.len() as f64)
        },
        b"daw_derive_local" => {
            // (t, seed, amount) -> a similar but different sound without a model: about a third of the parameters drift
            let amount = n(2).clamp(0.0, 1.0);
            let Some(t) = d.project.tracks.get_mut(u(0)).filter(|t| !t.is_audio()) else { return Some(num(0.0)) };
            let plan = derive_local_plan(&inst_params(t), u(1) as u64, amount);
            for (k, v) in &plan {
                inst_set(t, k, *v);
            }
            touch(d);
            num(plan.len() as f64)
        },
        _ => return None,
    })
}
