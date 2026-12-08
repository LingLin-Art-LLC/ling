//! AI Mix & Master on LingOS (`daw_mix_*`): ling-daw `api/mix_api.rs` over the kernel's project model, with the engines
//! themselves (`mixai.rs` measurements and plan, `loudness.rs` loudness model and presets, `space.rs` genre spaces,
//! `fxctx.rs` riser widths) from `ling-aicore` -- the desktop's code, generated no_std, so the same measurements give the
//! same plan, the same reasons and the same moves.
//!
//! Analysing: every track with clips is bounced alone (the tracks that key it -- sidechain, duck, mod, send -- keep playing
//! muted), then the whole mix through the master chain before its limiting stage (Limiter bypassed, Ling Master's limiter
//! and output trim out via its "prelimit" command), as on the PC. The desktop runs that on worker threads; here
//! `daw_mix_poll` (the dialog polls every frame) renders a time slice each call with the offline render's own engine
//! (`synth` on a private `Audio`), so the UI stays live. The kernel's master ends in a soft clip (tanh) rather than the
//! PC's safety limiter: the bounces run it at 1/8 level and undo it exactly (atanh x 8), the PC's 1/8-and-back trick, so
//! the measured signal is the unclipped one; "the master as it plays now" is then the PC's tail model
//! (`loudness::apply_tail`), so the plan matches the desktop's for the same audio. A song too long for memory is analysed
//! over a shorter span (the result says how many seconds).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use ling_aicore::loudness::{self, LoudModel};
use ling_aicore::mixai::{self, Change, Role, Stat, Style, TrackInfo};
use ling_aicore::space::{self, SRole, Space};
use ling_fxcore::Slot;

use super::{aiconv, fx, Audio, Daw, FxDoc, ProjectDoc, TrackDoc, SR};
use crate::lingrt::{boolean, list_from, mk_str, num, to_f64, to_string};

struct MixResult {
    tracks: Vec<(usize, Stat)>,
    master: Stat,
    secs: f64,
    model: Option<LoudModel>,
}

/// one bounce of the analysis: a track alone, or the master before its limiter
struct Part {
    track: Option<usize>,
    proj: ProjectDoc,
    a: Audio,
    frames: usize,
    done: usize,
    buf: Vec<f32>,
    /// master: the Limiter settings and trim of the limiting stage, the master volume, the engine limiter
    lim: Option<Vec<(&'static str, f32)>>,
    mv: f32,
    el: bool,
}

struct Job {
    base: ProjectDoc,
    todo: Vec<usize>,
    next: usize,
    end: f64,
    bpm: f64,
    part: Option<Part>,
    tracks: Vec<(usize, Stat)>,
    progress: u32,
    cancel: bool,
    result: Option<Result<MixResult, String>>,
}

#[derive(Default)]
struct MixState {
    job: Option<Job>,
    res: Option<MixResult>,
    roles: BTreeMap<usize, Role>,
    style: Option<Style>,
    plan: Vec<Change>,
    loud_user: Option<(f32, f32, String)>,
}

static mut MIX: Option<MixState> = None;

fn st() -> &'static mut MixState {
    let m = unsafe { &mut *(&raw mut MIX) };
    m.get_or_insert_with(MixState::default)
}

/// the bounce level (and the inverse of the kernel's soft clip at it)
const BOUNCE: f64 = 0.125;
/// work per poll (the dialog polls every frame)
const SLICE_US: u64 = 12_000;
const CHUNK: usize = 1024;

fn sr() -> f32 {
    SR as f32
}

fn inst_kind(t: &TrackDoc) -> &str {
    if t.is_audio() {
        ""
    } else {
        &t.instrument
    }
}

fn role_of(st: &MixState, p: &ProjectDoc, i: usize) -> Role {
    if let Some(r) = st.roles.get(&i) {
        return *r;
    }
    let stat = st.res.as_ref().and_then(|r| r.tracks.iter().find(|t| t.0 == i)).map(|t| t.1.clone()).unwrap_or_default();
    let t = &p.tracks[i];
    mixai::guess_role(&t.name, inst_kind(t), &stat)
}

fn has_fx(t: &TrackDoc, name: &str) -> bool {
    t.effects.iter().any(|e| e.name == name)
}

/// ling-daw `set_fx` on a project effect: a knob by name, clamped
fn set_fx(f: &mut FxDoc, name: &str, v: f32) {
    if let Some(p) = f.params.iter_mut().find(|(n, _)| n == name) {
        if v.is_finite() {
            p.1 = v.clamp(0.0, 1.0);
        }
    }
}

fn param(f: &FxDoc, name: &str) -> Option<f32> {
    f.params.iter().find(|p| p.0 == name).map(|p| p.1)
}

fn meta<'a>(p: &'a ProjectDoc, key: &str) -> Option<&'a str> {
    p.meta.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// The genre the mix is treated as: the project's "ai.genre" meta when set, else guessed from the music.
pub(super) fn project_space(p: &ProjectDoc) -> (Space, bool) {
    if let Some(g) = meta(p, "ai.genre") {
        if !g.trim().is_empty() {
            return (space::profile(g), true);
        }
    }
    let end = p.end_beat().max(1.0);
    let (mut drums, mut notes, mut len) = (0usize, 0usize, 0.0f64);
    for t in &p.tracks {
        for c in &t.clips {
            if !c.is_audio() {
                let ns = &c.midi_notes;
                let reps = if c.loop_len > 0.0 { (c.len / c.loop_len).max(1.0) } else { 1.0 };
                if t.instrument == "drums" && !t.is_audio() {
                    drums += (ns.len() as f64 * reps) as usize;
                } else {
                    notes += ns.len();
                    len += ns.iter().map(|n| n.len).sum::<f64>();
                }
            }
        }
    }
    let avg = if notes > 0 { len / notes as f64 } else { 0.5 };
    (space::profile(space::guess_genre(p.tempo_bpm, drums as f64 / end, avg)), false)
}

/// the moves that put a track's reverb, echo, sends, compressor timing and its instrument's own effects into the genre's space
fn space_changes(p: &ProjectDoc, sp: &Space, infos: &[(usize, TrackInfo)]) -> Vec<Change> {
    let mut out = Vec::new();
    for (i, info) in infos {
        let t = &p.tracks[*i];
        let sr = SRole::from_mix(info.role);
        let rs = sp.role(sr);
        let sends = p.routes.iter().any(|r| r.kind == "send" && r.from == *i);
        let tw = space::inst_tweaks(sp, sr, inst_kind(t), false);
        let inst_changes = if t.is_audio() {
            false
        } else {
            let cur = t.params();
            tw.iter().any(|w| {
                cur.iter().any(|p| {
                    p.0 == w.param
                        && match w.mode {
                            space::Tw::Set => (p.1 - w.v).abs() > 1e-5,
                            space::Tw::Max => p.1 > w.v + 1e-5,
                            space::Tw::Min => p.1 < w.v - 1e-5,
                        }
                })
            })
        };
        let adds = !sends && matches!(sr, SRole::Lead | SRole::Pad | SRole::Pluck | SRole::Vocal) && rs.reverb >= 0.08 && !has_fx(t, "Reverb");
        let timed = has_fx(t, "Compressor") && matches!(sr, SRole::Drums | SRole::Bass | SRole::Vocal);
        if !(has_fx(t, "Reverb") || has_fx(t, "Delay") || sends || inst_changes || adds || timed) {
            continue;
        }
        let ri = SRole::ALL.iter().position(|r| *r == sr).unwrap_or(0) as f32;
        out.push(Change {
            track: *i as i32,
            what: "space".into(),
            values: alloc::vec![rs.reverb, rs.delay, rs.feedback, rs.size, rs.damp, rs.send, rs.delay_beats, rs.attack, rs.release, sp.wet, ri, if sp.dub { 1.0 } else { 0.0 }, if adds { 1.0 } else { 0.0 }],
            reason: alloc::format!(
                "{} ({}) in a {} mix ({}): reverb {:.0}%, echo {:.0}% on {} beat, sends up to {:.0}%, compressor {:.0} ms / {:.0} ms",
                t.name,
                sr.name(),
                sp.tier(),
                sp.genre,
                rs.reverb * 100.0,
                rs.delay * 100.0,
                rs.delay_beats,
                rs.send * 100.0,
                1.0 + rs.attack * 199.0,
                10.0 + rs.release * 990.0
            ),
        });
    }
    if p.master_effects.iter().any(|e| matches!(e.name.as_str(), "Compressor" | "Reverb" | "Delay")) {
        let (a, r, rv, dl) = sp.master();
        out.push(Change {
            track: -1,
            what: "space".into(),
            values: alloc::vec![a, r, rv, dl],
            reason: alloc::format!("master bus for a {} mix ({}): glue compressor {:.0} ms / {:.0} ms, reverb at most {:.0}%, echo at most {:.0}%", sp.tier(), sp.genre, 1.0 + a * 199.0, 10.0 + r * 990.0, rv * 100.0, dl * 100.0),
        });
    }
    out
}

/// apply one "space" change to a track (and the project's sends from it)
fn apply_space(p: &mut ProjectDoc, ti: usize, v: &[f32]) {
    let bpm = p.tempo_bpm;
    for r in p.routes.iter_mut().filter(|r| r.kind == "send" && r.from == ti) {
        r.amount = r.amount.min(v[5]);
    }
    let Some(t) = p.tracks.get_mut(ti) else { return };
    let band = |cur: f32, target: f32| cur.clamp(target * 0.5, target * 1.25);
    if let Some(e) = t.effects.iter_mut().find(|e| e.name == "Reverb") {
        if let Some(cur) = param(e, "mix") {
            set_fx(e, "mix", band(cur, v[0]));
        }
        if let Some(cur) = param(e, "size") {
            set_fx(e, "size", cur.min(v[3].max(0.1)));
        }
    } else if v[12] > 0.5 {
        if let Some(mut s) = fx::new_doc("Reverb") {
            set_fx(&mut s, "mix", v[0]);
            set_fx(&mut s, "size", v[3]);
            set_fx(&mut s, "damp", v[4]);
            t.effects.push(s);
        }
    }
    if let Some(e) = t.effects.iter_mut().find(|e| e.name == "Delay") {
        if let Some(cur) = param(e, "mix") {
            set_fx(e, "mix", band(cur, v[1]));
        }
        if let Some(cur) = param(e, "feedback") {
            set_fx(e, "feedback", cur.min(v[2]));
        }
        set_fx(e, "time", Space::delay_time_param(v[6], bpm));
    }
    if let Some(e) = t.effects.iter_mut().find(|e| e.name == "Compressor") {
        set_fx(e, "attack", v[7]);
        set_fx(e, "release", v[8]);
    }
    // the instrument's own reverb / delay / chorus, and no vibrato or pitch sweep
    let sp = Space { genre: "mix", wet: v[9], dub: v[11] > 0.5 };
    let role = SRole::ALL[(v[10] as usize).min(SRole::ALL.len() - 1)];
    if !t.is_audio() {
        let mut ins = ling_aicore::dsp::Knobs::from_state(&t.instrument, &t.params());
        if space::apply_tweaks(&mut ins, &space::inst_tweaks(&sp, role, &t.instrument.clone(), false)) > 0 {
            t.state = ling_aicore::dsp::Instrument::state(&ins);
        }
    }
}

/// How much louder (dB) the planned level moves make the mix.
fn level_shift(list: &[TrackInfo], plan: &[Change]) -> f32 {
    let (mut before, mut after) = (0f32, 0f32);
    for (i, t) in list.iter().enumerate() {
        if t.stat.active_rms_db < -80.0 || t.stat.active < 0.02 {
            continue;
        }
        let p = libm::powf(10.0, t.stat.rms_db / 10.0);
        before += p;
        let g = plan.iter().find(|c| c.track == i as i32 && c.what == "gain").map(|c| c.values[0] / t.volume.max(1e-4)).unwrap_or(1.0);
        after += p * g * g;
    }
    if before > 0.0 && after > 0.0 {
        10.0 * libm::log10f(after / before)
    } else {
        0.0
    }
}

/// The master's limiting stage: the last Ling Master that is on, else the last Limiter that is on, else the last of either.
fn master_limiter(fx: &[FxDoc]) -> Option<usize> {
    let lim = |s: &FxDoc| s.name == "Ling Master" || s.name == "Limiter";
    fx.iter()
        .rposition(|s| s.name == "Ling Master" && !s.bypass)
        .or_else(|| fx.iter().rposition(|s| s.name == "Limiter" && !s.bypass))
        .or_else(|| fx.iter().rposition(lim))
}

/// the project effect as a slot (its knobs with the effect's own `&'static` names)
fn slot_of(f: &FxDoc) -> Option<Slot> {
    let mut s = Slot::new(&f.name, sr())?;
    for (n, v) in &f.params {
        s.set_named(n, *v);
    }
    s.bypass = f.bypass;
    Some(s)
}

/// A limiting slot's settings in the Limiter's parameter names and the trim after it (linear).
fn limiter_settings(f: &FxDoc) -> (Vec<(&'static str, f32)>, f32) {
    let Some(s) = slot_of(f) else { return (ling_fxcore::defaults("Limiter").to_vec(), 1.0) };
    if s.name == "Ling Master" {
        (ling_fxcore::dsp::master::Master::limiter_params(&s.params), ling_fxcore::dsp::master::Master::out_gain(&s.params))
    } else {
        (s.params.clone(), 1.0)
    }
}

/// The master move for a loudness target (see mix_api.rs `master_change`).
#[allow(clippy::too_many_arguments)]
fn master_change(p: &ProjectDoc, list: &[TrackInfo], plan: &[Change], model: &LoudModel, master: &Stat, target: f32, ceiling: f32, why: &str) -> Option<Change> {
    let cur = master_limiter(&p.master_effects).map(|i| &p.master_effects[i]);
    let (params, trim): (Vec<(&str, f32)>, f32) = cur.map(limiter_settings).unwrap_or_else(|| (ling_fxcore::defaults("Limiter").to_vec(), 1.0));
    let lname = if cur.map(|s| s.name == "Limiter").unwrap_or(false) { "the true-peak Limiter" } else { "Ling Master's limiter" };
    let rp = loudness::release_for(target);
    let mut timing = params.clone();
    match timing.iter_mut().find(|p| p.0 == "release") {
        Some(p) => p.1 = rp,
        None => timing.push(("release", rp)),
    }
    let (rel, look) = loudness::limiter_timing(&timing);
    let moved = level_shift(list, plan);
    let (gstar, est) = model.solve(target, ceiling, rel, look);
    let g = gstar - moved;
    let (mv, drive) = if g >= 0.0 { (1.0f32, g.min(24.0)) } else { (libm::powf(10.0, g / 20.0), 0.0) };
    let cur_drive = params.iter().find(|p| p.0 == "gain").map(|p| p.1 * 24.0).unwrap_or(0.0);
    let cur_ceil = params.iter().find(|p| p.0 == "ceiling").map(|p| p.1 * 6.0 - 6.0).unwrap_or(-1.0);
    let cur_rel = params.iter().find(|p| p.0 == "release").map(|p| p.1).unwrap_or(0.5);
    let same = cur.is_some()
        && !cur.map(|s| s.bypass).unwrap_or(true)
        && (trim - 1.0).abs() < 1e-3
        && (cur_drive - drive).abs() < 0.3
        && (cur_ceil - ceiling).abs() < 0.05
        && (cur_rel - rp).abs() < 0.01
        && (p.master_level - mv).abs() < 0.02;
    if same {
        return None;
    }
    let reach = if (est - target).abs() > 0.6 { alloc::format!(" (it can reach about {est:.1} LUFS)") } else { String::new() };
    let how = if g >= 0.0 { alloc::format!("{drive:+.1} dB into {lname}") } else { alloc::format!("the master down {:.1} dB after {lname}", -g) };
    Some(Change {
        track: -1,
        what: "master".into(),
        values: alloc::vec![mv, drive, ceiling, rp],
        reason: alloc::format!("the master is at {:.1} LUFS, {:.1} dBTP; for {:.1} LUFS ({}): {}, ceiling {:.1} dBTP{}", master.lufs, master.tp_db, target, why, how, ceiling, reach),
    })
}

/// Drive the master's limiting stage; a master without one gets a Ling Master at the end, every other limiter is bypassed.
fn set_master_limiter(p: &mut ProjectDoc, drive: f32, ceiling: f32, release: f32) {
    let fxs = &mut p.master_effects;
    let i = match master_limiter(fxs) {
        Some(i) => i,
        None => match fx::new_doc("Ling Master") {
            Some(s) => {
                fxs.push(s);
                fxs.len() - 1
            },
            None => return,
        },
    };
    for (j, s) in fxs.iter_mut().enumerate() {
        if j != i && (s.name == "Limiter" || s.name == "Ling Master") {
            s.bypass = true;
        }
    }
    let s = &mut fxs[i];
    s.bypass = false;
    let (g, c, r) = if s.name == "Ling Master" { ("push", "ceiling", "lim rel") } else { ("gain", "ceiling", "release") };
    set_fx(s, g, (drive / 24.0).clamp(0.0, 1.0));
    set_fx(s, c, ((ceiling + 6.0) / 6.0).clamp(0.0, 1.0));
    set_fx(s, r, release);
    if s.name == "Ling Master" {
        set_fx(s, "output", 1.0);
    }
}

fn spans_of(p: &ProjectDoc) -> Vec<(f64, f64)> {
    ling_aicore::fxctx::build_spans(meta(p, "sections").unwrap_or(""))
}

/// riser / sweep tracks with builds to narrow and no width lane yet
fn riser_changes(p: &ProjectDoc) -> Vec<Change> {
    let spans = spans_of(p);
    if spans.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, t) in p.tracks.iter().enumerate() {
        if !ling_aicore::fxctx::is_riser(&t.name) || t.clips.is_empty() {
            continue;
        }
        let has = t.effects.iter().position(|e| e.name == "Imager").map(|k| t.auto.iter().any(|l| l.param.starts_with(&alloc::format!("fx{k}.")))).unwrap_or(false);
        if has {
            continue;
        }
        out.push(Change { track: i as i32, what: "width".into(), values: Vec::new(), reason: alloc::format!("{}: narrowed to mono through {} build(s), opened to 150% on the drop (an Imager width lane)", t.name, spans.len()) });
    }
    out
}

/// fxctx::riser_narrowing on the project's track (through the model track)
fn narrow(t: &mut TrackDoc, spans: &[(f64, f64)]) -> bool {
    let mut m = aiconv::track_in(t);
    let ok = ling_aicore::fxctx::riser_narrowing(&mut m, spans, sr()).is_some();
    if ok {
        aiconv::track_out(&m, t);
    }
    ok
}

/// the master loudness target: the user's choice, else the genre's -> (LUFS, ceiling dBTP, why)
fn loud_target(m: &MixState, p: &ProjectDoc) -> (f32, f32, String) {
    if let Some((l, c, why)) = &m.loud_user {
        return (*l, *c, why.clone());
    }
    let (sp, from_meta) = project_space(p);
    let l = loudness::genre_target(sp.genre);
    (l, -1.0, alloc::format!("a {} master{}", sp.genre, if from_meta { "" } else { ", genre guessed from the music" }))
}

fn mix_infos(m: &MixState, p: &ProjectDoc) -> Vec<(usize, TrackInfo)> {
    let Some(res) = m.res.as_ref() else { return Vec::new() };
    res.tracks
        .iter()
        .filter(|(i, _)| *i < p.tracks.len())
        .map(|(i, s)| {
            let t = &p.tracks[*i];
            (*i, TrackInfo { name: t.name.clone(), volume: t.level, pan: t.pan, has_eq: has_fx(t, "EQ"), has_comp: has_fx(t, "Compressor"), stat: s.clone(), role: role_of(m, p, *i) })
        })
        .collect()
}

// ── the analysis job ─────────────────────────────────────────────────────────

fn begin(j: &Job, track: Option<usize>) -> Result<Part, String> {
    let mut proj = j.base.clone();
    proj.loop_on = false;
    // master volume automation would move the bounce level (it is undone exactly afterwards)
    proj.master_auto.retain(|l| l.param != "vol");
    let mut lim = None;
    let (mut mv, mut el) = (1.0f32, false);
    let mut prelimit: Option<usize> = None;
    match track {
        Some(ti) => {
            let keys: Vec<usize> = proj.routes.iter().filter(|r| r.to == ti && matches!(r.kind.as_str(), "sidechain" | "duck" | "mod" | "send")).map(|r| r.from).collect();
            for (k, t) in proj.tracks.iter_mut().enumerate() {
                t.muted = k != ti;
                t.solo = false;
                if k != ti && !keys.contains(&k) {
                    t.clips.clear();
                    t.session.clear();
                }
            }
            proj.master_effects.clear();
            proj.limiter = false;
        },
        None => {
            let li = master_limiter(&proj.master_effects).filter(|i| !proj.master_effects[*i].bypass);
            let trim = match li {
                Some(i) => {
                    let (p, t) = limiter_settings(&proj.master_effects[i]);
                    lim = Some(p);
                    t
                },
                None => 1.0,
            };
            for (k, s) in proj.master_effects.iter_mut().enumerate() {
                if s.name == "Limiter" {
                    s.bypass = true;
                } else if s.name == "Ling Master" && Some(k) == li {
                    prelimit = Some(k);
                }
            }
            mv = proj.master_level * trim;
            el = proj.limiter;
            proj.limiter = false;
        },
    }
    proj.master_level = BOUNCE as f32;
    let secs = proj.beats_to_secs(0.0, j.end) + 1.0;
    let frames = (secs * SR) as usize;
    let mut buf: Vec<f32> = Vec::new();
    if buf.try_reserve_exact(frames * 2).is_err() {
        return Err(alloc::format!("not enough memory to analyse {:.0} s of the song", secs));
    }
    let mut a = Audio::new();
    a.offline = true;
    a.beat = 0.0;
    a.running = true;
    a.stop_beat = j.end;
    if let Some(k) = prelimit {
        // its bands, clipper and saturation stay in, its limiter and output trim come out
        fx::sync(&mut a.racks, &proj);
        fx::command_live(&mut a.racks, -1, k, "prelimit", &[1.0]);
    }
    Ok(Part { track, proj, a, frames, done: 0, buf, lim, mv, el })
}

/// the bounce's own samples back from the kernel's soft clip at the bounce level
fn unclip(x: f32) -> f32 {
    (libm::atanh((x as f64).clamp(-0.999_999_9, 0.999_999_9)) / BOUNCE) as f32
}

/// Advance the analysis by one time slice.
fn work(j: &mut Job) {
    let t0 = crate::arch::timer::now_us();
    loop {
        if j.cancel {
            j.result = Some(Err("cancelled".into()));
            return;
        }
        if j.part.is_none() {
            let track = if j.next < j.todo.len() { Some(j.todo[j.next]) } else { None };
            match begin(j, track) {
                Ok(p) => j.part = Some(p),
                Err(e) => {
                    j.result = Some(Err(e));
                    return;
                },
            }
        }
        let n_parts = j.todo.len();
        let part = j.part.as_mut().unwrap();
        let mut chunk = [0f32; CHUNK * 2];
        while part.done < part.frames {
            if crate::arch::timer::now_us().saturating_sub(t0) >= SLICE_US {
                let frac = part.done as f64 / part.frames.max(1) as f64;
                j.progress = ((j.next as f64 + frac) * 900.0 / (n_parts + 1) as f64) as u32;
                return;
            }
            let n = (part.frames - part.done).min(CHUNK);
            super::synth(&mut part.a, &part.proj, &mut chunk[..n * 2]);
            part.buf.extend(chunk[..n * 2].iter().map(|x| unclip(*x)));
            part.done += n;
        }
        let mut part = j.part.take().unwrap();
        match part.track {
            Some(ti) => {
                j.tracks.push((ti, mixai::analyze(&part.buf, sr())));
                j.next += 1;
                j.progress = (j.next * 900 / (n_parts + 1)) as u32;
            },
            None => {
                let b = &mut part.buf;
                let model = LoudModel::build(b, sr());
                loudness::apply_tail(b, sr(), part.lim.as_deref(), part.mv, part.el);
                let mut st = mixai::analyze(b, sr());
                st.tp_db = ling_fxcore::dsp::edmfx::true_peak_db(b);
                let mut tracks = core::mem::take(&mut j.tracks);
                tracks.sort_by_key(|t| t.0);
                j.progress = 1000;
                j.result = Some(Ok(MixResult { tracks, master: st, secs: j.end * 60.0 / j.bpm, model: Some(model) }));
                return;
            },
        }
        if crate::arch::timer::now_us().saturating_sub(t0) >= SLICE_US {
            return;
        }
    }
}

fn touch(d: &mut Daw) {
    d.dirty = true;
    d.rev += 1;
}

pub(super) fn dispatch(name: &[u8], args: &[u64], d: &mut Daw) -> Option<u64> {
    if !name.starts_with(b"daw_mix_") {
        return None;
    }
    aiconv::init();
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let u = |i: usize| n(i).max(0.0) as usize;
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let m = st();
    Some(match name {
        b"daw_mix_start" => {
            // (seconds to analyse, from the start; 0 = up to 150) -> started?
            if m.job.as_ref().map(|j| j.result.is_none()).unwrap_or(false) {
                return Some(boolean(false));
            }
            let secs_cap = if n(0) > 1.0 { n(0) } else { 150.0 };
            m.res = None;
            m.plan.clear();
            let base = d.project.clone();
            let bpm = base.tempo_bpm.max(20.0);
            let mut end = base.end_beat().min(secs_cap * bpm / 60.0).max(4.0);
            // a bounce is held whole for the measurement (as on the PC): a span the memory cannot hold is analysed shorter
            // (the result's seconds say how much)
            loop {
                let frames = ((base.beats_to_secs(0.0, end) + 1.0) * SR) as usize;
                let mut probe: Vec<f32> = Vec::new();
                if probe.try_reserve_exact(frames * 4).is_ok() || end <= 16.0 {
                    break;
                }
                end = (end * 0.75).max(16.0);
            }
            let todo: Vec<usize> = (0..base.tracks.len()).filter(|i| !base.tracks[*i].clips.is_empty() || !base.tracks[*i].is_audio() && !base.tracks[*i].session.is_empty()).collect();
            let mut job = Job { base, todo, next: 0, end, bpm, part: None, tracks: Vec::new(), progress: 0, cancel: false, result: None };
            if job.todo.is_empty() {
                job.result = Some(Err("there is nothing to analyse: no clips".into()));
            }
            m.job = Some(job);
            boolean(true)
        },
        b"daw_mix_poll" => {
            // -> [progress 0..1, done 0/1, error text]
            let Some(job) = m.job.as_mut() else { return Some(list_from(alloc::vec![num(0.0), num(1.0), mk_str("")])) };
            if job.result.is_none() {
                work(job);
            }
            match job.result.take() {
                Some(Ok(res)) => {
                    m.res = Some(res);
                    m.job = None;
                    list_from(alloc::vec![num(1.0), num(1.0), mk_str("")])
                },
                Some(Err(e)) => {
                    m.job = None;
                    list_from(alloc::vec![num(0.0), num(1.0), mk_str(&e)])
                },
                None => list_from(alloc::vec![num(job.progress as f64 / 1000.0), num(0.0), mk_str("")]),
            }
        },
        b"daw_mix_cancel" => {
            if let Some(j) = m.job.as_mut() {
                j.cancel = true;
            }
            boolean(true)
        },
        b"daw_mix_tracks" => {
            let mut v = Vec::new();
            for (i, info) in mix_infos(m, &d.project) {
                let st = &info.stat;
                v.push(num(i as f64));
                v.push(mk_str(info.role.name()));
                v.extend([st.active_rms_db, st.peak_db, st.crest_db, st.centroid_hz, st.width_db, st.active].iter().map(|x| num(*x as f64)));
                v.extend(st.bands.iter().map(|x| num(*x as f64)));
            }
            list_from(v)
        },
        b"daw_mix_master" => {
            let Some(r) = m.res.as_ref() else { return Some(list_from(Vec::new())) };
            let st = &r.master;
            let mut v: Vec<u64> = [st.lufs, st.peak_db, st.rms_db, st.crest_db, st.centroid_hz, st.width_db, st.corr, r.secs as f32, st.clipped as f32].iter().map(|x| num(*x as f64)).collect();
            v.extend(st.bands.iter().map(|x| num(*x as f64)));
            v.push(num(st.tp_db as f64));
            list_from(v)
        },
        b"daw_mix_loud_presets" => {
            let mut v = Vec::new();
            for p in loudness::PRESETS.iter() {
                v.extend([mk_str(p.name), num(if p.lufs.is_finite() { p.lufs as f64 } else { 0.0 }), num(p.ceiling as f64), mk_str(p.note)]);
            }
            list_from(v)
        },
        b"daw_mix_loud_set" => {
            let i = u(0);
            m.loud_user = loudness::PRESETS.get(i).filter(|p| p.lufs.is_finite()).map(|p| (p.lufs, p.ceiling, String::from(p.name)));
            num(loud_target(m, &d.project).0 as f64)
        },
        b"daw_mix_loud_info" => {
            let (l, c, why) = loud_target(m, &d.project);
            let g = loudness::genre_target(project_space(&d.project).0.genre);
            list_from(alloc::vec![num(l as f64), num(c as f64), mk_str(&why), num(if m.loud_user.is_some() { 1.0 } else { 0.0 }), num(g as f64)])
        },
        b"daw_mix_riser_width" => {
            let spans = spans_of(&d.project);
            let want = n(0);
            let mut k = 0;
            for (i, t) in d.project.tracks.iter_mut().enumerate() {
                let pick = if want >= 0.0 { i == want as usize } else { ling_aicore::fxctx::is_riser(&t.name) };
                if pick && narrow(t, &spans) {
                    k += 1;
                }
            }
            if k > 0 {
                touch(d);
            }
            num(k as f64)
        },
        b"daw_mix_set_role" => match Role::parse(&s(1)) {
            Some(r) => {
                m.roles.insert(u(0), r);
                boolean(true)
            },
            None => boolean(false),
        },
        b"daw_mix_style" => {
            let l = n(0);
            m.loud_user = if l < -1.0 { Some((l.clamp(-30.0, -4.0) as f32, -1.0, alloc::format!("{:.1} LUFS, set by you", l.clamp(-30.0, -4.0)))) } else { None };
            m.style = Some(Style { loudness: f32::NAN, brightness: n(1).clamp(-1.0, 1.0) as f32, punch: n(2).clamp(0.0, 1.0) as f32, width: n(3).clamp(0.0, 1.0) as f32 });
            boolean(true)
        },
        b"daw_mix_plan" => {
            let p = &d.project;
            let infos = mix_infos(m, p);
            let Some(res) = m.res.as_ref() else { return Some(list_from(Vec::new())) };
            let list: Vec<TrackInfo> = infos.into_iter().map(|(_, t)| t).collect();
            let idx: Vec<usize> = res.tracks.iter().map(|t| t.0).filter(|i| *i < p.tracks.len()).collect();
            let mut style = m.style.clone().unwrap_or_default();
            let (target, ceiling, why) = loud_target(m, p);
            style.loudness = target;
            let mut plan = mixai::plan(&list, &res.master, p.master_level, &style);
            if let Some(model) = res.model.as_ref() {
                if res.master.lufs > -69.0 {
                    plan.retain(|c| c.what != "master");
                    if let Some(c) = master_change(p, &list, &plan, model, &res.master, target, ceiling, &why) {
                        plan.push(c);
                    }
                }
            }
            for c in plan.iter_mut() {
                if c.track >= 0 {
                    c.track = idx[c.track as usize] as i32;
                }
            }
            let mut v = Vec::new();
            for c in &plan {
                v.extend([num(c.track as f64), mk_str(&c.what), mk_str(&c.reason)]);
                for k in 0..3 {
                    v.push(num(c.values.get(k).copied().unwrap_or(0.0) as f64));
                }
            }
            let (sp, _) = project_space(p);
            let infos2 = mix_infos(m, p);
            for c in plan.iter_mut().filter(|c| c.what == "comp" && c.track >= 0) {
                if let Some((_, info)) = infos2.iter().find(|(i, _)| *i as i32 == c.track) {
                    let rs = sp.role(SRole::from_mix(info.role));
                    c.values.push(rs.attack);
                    c.values.push(rs.release);
                    c.reason.push_str(&alloc::format!("; {:.0} ms attack / {:.0} ms release for a {} mix", 1.0 + rs.attack * 199.0, 10.0 + rs.release * 990.0, sp.tier()));
                }
            }
            plan.extend(space_changes(p, &sp, &infos2));
            for c in riser_changes(p) {
                v.extend([num(c.track as f64), mk_str(&c.what), mk_str(&c.reason), num(0.0), num(0.0), num(0.0)]);
                plan.push(c);
            }
            m.plan = plan;
            list_from(v)
        },
        b"daw_mix_apply" => {
            let skip: Vec<usize> = s(0).split(',').filter_map(|x| x.trim().parse().ok()).collect();
            let plan = core::mem::take(&mut m.plan);
            let p = &mut d.project;
            let mut k = 0;
            for (ci, c) in plan.iter().enumerate() {
                if skip.contains(&ci) {
                    continue;
                }
                if c.track < 0 {
                    if c.what == "space" && c.values.len() >= 4 {
                        for e in p.master_effects.iter_mut() {
                            match e.name.as_str() {
                                "Compressor" => {
                                    set_fx(e, "attack", c.values[0]);
                                    set_fx(e, "release", c.values[1]);
                                },
                                "Reverb" | "Delay" => {
                                    let cap = if e.name == "Reverb" { c.values[2] } else { c.values[3] };
                                    if let Some(cur) = param(e, "mix") {
                                        set_fx(e, "mix", cur.min(cap));
                                    }
                                },
                                _ => {},
                            }
                        }
                        k += 1;
                        continue;
                    }
                    if c.what == "master" {
                        p.master_level = c.values[0].clamp(0.0, 2.0);
                        p.limiter = true;
                        if c.values.len() >= 4 {
                            set_master_limiter(p, c.values[1], c.values[2], c.values[3]);
                        }
                        k += 1;
                    }
                    continue;
                }
                if c.what == "width" {
                    let spans = spans_of(p);
                    if let Some(t) = p.tracks.get_mut(c.track as usize) {
                        if narrow(t, &spans) {
                            k += 1;
                        }
                    }
                    continue;
                }
                if c.what == "space" && c.values.len() >= 13 {
                    apply_space(p, c.track as usize, &c.values);
                    k += 1;
                    continue;
                }
                let Some(t) = p.tracks.get_mut(c.track as usize) else { continue };
                match c.what.as_str() {
                    "gain" => t.level = c.values[0].clamp(0.0, 1.5),
                    "pan" => t.pan = c.values[0].clamp(-1.0, 1.0),
                    "eq" => {
                        if !has_fx(t, "EQ") {
                            if let Some(e) = fx::new_doc("EQ") {
                                t.effects.push(e);
                            }
                        }
                        if let Some(e) = t.effects.iter_mut().find(|e| e.name == "EQ") {
                            for (pi, nm) in ["low", "mid", "high"].iter().enumerate() {
                                if let Some(cur) = param(e, nm) {
                                    let db = (cur - 0.5) * 24.0;
                                    set_fx(e, nm, ((db + c.values[pi]) / 24.0 + 0.5).clamp(0.0, 1.0));
                                }
                            }
                        }
                    },
                    "comp" => {
                        if !has_fx(t, "Compressor") {
                            if let Some(e) = fx::new_doc("Compressor") {
                                t.effects.push(e);
                            }
                        }
                        if let Some(e) = t.effects.iter_mut().find(|e| e.name == "Compressor") {
                            set_fx(e, "threshold", (c.values[0] + 60.0) / 60.0);
                            set_fx(e, "ratio", (c.values[1] - 1.0) / 19.0);
                            set_fx(e, "attack", c.values.get(2).copied().unwrap_or(0.08));
                            set_fx(e, "release", c.values.get(3).copied().unwrap_or(0.18));
                        }
                    },
                    _ => continue,
                }
                k += 1;
            }
            if k > 0 {
                touch(d);
            }
            num(k as f64)
        },
        b"daw_mix_prompt" => {
            let p = &d.project;
            let mut out = String::from("Mix analysis of a song. For each track: index, name, instrument, spectral centroid in Hz, level where it plays in dBFS, share of time it plays, and its guessed role.\n");
            for (i, info) in mix_infos(m, p) {
                let t = &p.tracks[i];
                let kind = inst_kind(t);
                out.push_str(&alloc::format!(
                    "{i}: \"{}\" ({}) centroid {:.0} Hz, level {:.0} dB, plays {:.0}% of the time, guessed {}\n",
                    t.name,
                    if kind.is_empty() { "audio" } else { kind },
                    info.stat.centroid_hz,
                    info.stat.active_rms_db,
                    info.stat.active * 100.0,
                    info.role.name()
                ));
            }
            out.push_str("\nAnswer with JSON only: {\"style\": {\"loudness\": -14, \"brightness\": 0.0, \"punch\": 0.5, \"width\": 0.5}, \"roles\": {\"0\": \"bass\", ...}}\nroles: drums, bass, vocal, lead, chords, pad, fx, other. loudness is the master target in LUFS (-16 gentle .. -9 club). brightness -1 dark .. 1 bright, punch 0..1, width 0..1. Correct a wrong guessed role, keep the rest.");
            mk_str(&out)
        },
        b"daw_mix_system" => mk_str("You are a mixing and mastering engineer. You choose the role of every track and a target style from measurements. Reply with JSON only."),
        b"daw_mix_parse" => {
            let text = s(0);
            let (Some(i), Some(j)) = (text.find('{'), text.rfind('}')) else { return Some(num(0.0)) };
            if j < i {
                return Some(num(0.0));
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text[i..=j]) else { return Some(num(0.0)) };
            let mut k = 0;
            if let Some(roles) = v["roles"].as_object() {
                for (key, r) in roles {
                    if let (Ok(ti), Some(role)) = (key.parse::<usize>(), r.as_str().and_then(Role::parse)) {
                        m.roles.insert(ti, role);
                        k += 1;
                    }
                }
            }
            if v["style"].is_object() {
                let st = &v["style"];
                m.style = Some(Style {
                    loudness: f32::NAN,
                    brightness: st["brightness"].as_f64().unwrap_or(0.0).clamp(-1.0, 1.0) as f32,
                    punch: st["punch"].as_f64().unwrap_or(0.5).clamp(0.0, 1.0) as f32,
                    width: st["width"].as_f64().unwrap_or(0.5).clamp(0.0, 1.0) as f32,
                });
            }
            num(k as f64)
        },
        _ => return None,
    })
}

/// The project's mix job state for the SSH `daw call` tests: analysed tracks and whether a plan is waiting.
#[allow(dead_code)]
pub(super) fn summary() -> String {
    let m = st();
    alloc::format!("mix: job {} result {} plan {}", m.job.is_some(), m.res.as_ref().map(|r| r.tracks.len()).unwrap_or(0), m.plan.len())
}
