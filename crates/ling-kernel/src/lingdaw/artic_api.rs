//! "Articulate" on LingOS (`daw_artic_*`): automation lanes for all, random or one track's parameters, optionally steered by a
//! prompt and chosen by Qwen (drivers/llm.rs) or locally; Re-automate All (mode "song"); and the Growl technique (`daw_artic_skin`).
//! ling-daw's `api/artic_api.rs` over the kernel's project model; the articulations themselves are [`super::articulate`] and
//! [`super::growlskin`], generated from the desktop's source and host-tested against it.
//!
//! The lanes go into `TrackDoc::auto` (the PC's `auto` field: an instrument knob, `pan` or `fx<i>.<p>`), which the kernel's
//! engine plays (route.rs `automate`). The generator's lanes are registered by fingerprint in project meta `artic.owned`, as on
//! the PC, so a project re-automated on either machine keeps the other's hand-drawn lanes.
//!
//! The song's form: the ruler tags (meta `sections`), else clip names that are section tags, else read from the music (feel.rs
//! `infer_sections` / `section_energy`, ported below).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::articulate::{self as art, Intent, Part, Role, SecCtx, Slot, Style};
use super::compose::Rng;
use super::fm::Fm;
use super::theory_api::{inst_name, inst_params, is_drums};
use super::{AutoDoc, Daw, ProjectDoc, TrackDoc};
use crate::lingrt::{mk_str, num, to_f64, to_string, UNIT};

struct Cand {
    track: usize,
    key: String,
    label: String,
    name: String,
    role: Role,
    cur: f32,
    part: Part,
    slot: Slot,
    primary: bool,
}

struct Job {
    chunks: Vec<Vec<Cand>>,
    prompt: String,
    intent: Intent,
    amount: f32,
    seed: u64,
    written: usize,
    kept: usize,
    tracks: Vec<usize>,
    phrase: f64,
    form: String,
    song: bool,
    secs: Vec<SecCtx>,
    src: &'static str,
    genre: String,
    style: Style,
    wrote_tracks: Vec<usize>,
}

const CHUNK: usize = 10;
const PER_TRACK: usize = 40;
const OWNED: &str = "artic.owned";

static mut JOB: Option<Job> = None;

fn job() -> &'static mut Option<Job> {
    unsafe { &mut *(&raw mut JOB) }
}

type Set = alloc::collections::BTreeSet<String>;

/// a fingerprint of a lane: its parameter and its points (rounded, so a save / load round trip keeps it)
fn lane_sig(l: &AutoDoc) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: &[u8]| {
        for x in b {
            h ^= *x as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    eat(l.param.as_bytes());
    for p in &l.points {
        eat(&(((p.0 * 1000.0).round()) as i64).to_le_bytes());
        eat(&(((p.1 as f64 * 10000.0).round()) as i64).to_le_bytes());
    }
    format!("{}#{:016x}", l.param, h)
}

fn owned_sigs(p: &ProjectDoc) -> Set {
    p.meta.iter().find(|(k, _)| k == OWNED).map(|(_, v)| v.split(';').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect()).unwrap_or_default()
}

fn own_lanes(p: &mut ProjectDoc, new: &[(usize, String)]) {
    let mut set = owned_sigs(p);
    let now: Set = p.tracks.iter().flat_map(|t| t.auto.iter().map(lane_sig)).collect();
    set.retain(|s| now.contains(s));
    for (ti, key) in new {
        if let Some(l) = p.tracks.get(*ti).and_then(|t| t.auto.iter().find(|l| l.param == *key)) {
            set.insert(lane_sig(l));
        }
    }
    // the PC sorts a HashSet's items; a BTreeSet is in that order already
    let v: Vec<String> = set.into_iter().collect();
    p.meta.retain(|(k, _)| k != OWNED);
    if !v.is_empty() {
        p.meta.push((OWNED.to_string(), v.join(";")));
    }
}

fn lane_has_points(t: &TrackDoc, key: &str) -> bool {
    t.auto.iter().any(|l| l.param == key && l.points.len() >= 2)
}

fn candidates(t: &TrackDoc, ti: usize, kept: &mut usize, owned: &Set) -> Vec<Cand> {
    let mut out = vec![];
    let mut push = |key: String, label: String, name: &str, cur: f32, kept: &mut usize| {
        if !art::eligible(name) {
            return;
        }
        if lane_has_points(t, &key) && !t.auto.iter().any(|l| l.param == key && owned.contains(&lane_sig(l))) {
            *kept += 1;
            return;
        }
        let role = art::role_of(name);
        out.push(Cand { track: ti, slot: art::slot_of(&key, name, role), key, label, name: name.to_string(), role, cur, part: Part::Other, primary: false });
    };
    if !t.is_audio() {
        for (name, v) in inst_params(t) {
            push(name.clone(), name.clone(), &name, v, kept);
        }
    }
    for (fi, slot) in t.effects.iter().enumerate() {
        if slot.bypass {
            continue;
        }
        for (pi, (name, v)) in slot.params.iter().enumerate() {
            push(format!("fx{fi}.{pi}"), format!("{} {}", slot.name, name), name, *v, kept);
        }
    }
    push("pan".to_string(), "pan".to_string(), "pan", ((t.pan + 1.0) * 0.5).clamp(0.0, 1.0), kept);
    out
}

fn track_part(t: &TrackDoc) -> Part {
    let words = format!("{} {} {}", t.name, if t.is_audio() { "" } else { inst_name(t) }, t.patch);
    let (mut keys, mut n, mut len) = (0.0f64, 0usize, 0.0f64);
    let mut onsets: Vec<f64> = vec![];
    for c in &t.clips {
        if c.is_audio() {
            continue;
        }
        for x in &c.midi_notes {
            keys += x.key as f64;
            len += x.len;
            n += 1;
            onsets.push(c.start + x.start);
        }
    }
    onsets.sort_by(f64::total_cmp);
    let distinct = {
        let mut d = onsets.clone();
        d.dedup_by(|b, a| (*b - *a).abs() < 0.06);
        d.len()
    };
    let chordy = if n == 0 { 0.0 } else { (1.0 - distinct as f32 / n as f32) * 2.0 };
    let (mk, ml) = if n == 0 { (0.0, 0.0) } else { (keys / n as f64, len / n as f64) };
    art::part_of(&words, is_drums(t), mk, chordy.clamp(0.0, 1.0), ml)
}

// ── feel.rs: sections read from the music ────────────────────────────────────

fn notes_abs(t: &TrackDoc) -> Vec<(f64, f64, f32)> {
    t.clips
        .iter()
        .flat_map(|c| if c.is_audio() { vec![] } else { c.midi_notes.iter().filter(|x| x.start < c.len + 1e-6).map(|x| (c.start + x.start, x.len, x.vel)).collect::<Vec<_>>() })
        .collect()
}

pub(super) fn infer_sections(tracks: &[TrackDoc], end: f64) -> Vec<(f64, f64, String)> {
    let blocks = ((end / 16.0).ceil() as usize).max(1);
    let mut e = vec![0f64; blocks];
    for t in tracks {
        for (s, _, v) in notes_abs(t) {
            let b = ((s / 16.0) as usize).min(blocks - 1);
            e[b] += v as f64;
        }
    }
    let peak = e.iter().copied().fold(0.0, f64::max).max(1e-9);
    let lv: Vec<f64> = e.iter().map(|x| x / peak).collect();
    let mut cuts = vec![0usize];
    for b in 1..blocks {
        let start = *cuts.last().unwrap_or(&0);
        let mean = lv[start..b].iter().sum::<f64>() / (b - start) as f64;
        if b - start >= 2 && (lv[b] - mean).abs() > 0.2 {
            cuts.push(b);
        }
    }
    cuts.push(blocks);
    let spans: Vec<(usize, usize, f64)> = cuts.windows(2).map(|w| (w[0], w[1], lv[w[0]..w[1]].iter().sum::<f64>() / (w[1] - w[0]) as f64)).collect();
    let mut sorted: Vec<f64> = spans.iter().map(|s| s.2).collect();
    sorted.sort_by(f64::total_cmp);
    let hi = sorted[(sorted.len() * 2 / 3).min(sorted.len() - 1)];
    let lo = sorted[sorted.len() / 3];
    let n = spans.len();
    spans
        .iter()
        .enumerate()
        .map(|(i, (a, b, l))| {
            let tag = if i == 0 && n > 2 && *l <= lo + 1e-9 {
                "intro"
            } else if i + 1 == n && n > 2 && *l <= lo + 1e-9 {
                "outro"
            } else if *l >= hi - 1e-9 && n > 1 {
                "chorus"
            } else if *l <= lo + 1e-9 && n > 2 {
                "break"
            } else {
                "verse"
            };
            (*a as f64 * 16.0, (*b as f64 * 16.0).min(end.max(16.0)), String::from(tag))
        })
        .collect()
}

pub(super) fn section_energy(tracks: &[TrackDoc], secs: &[(f64, f64, String)]) -> Vec<f64> {
    let mut e = vec![0f64; secs.len()];
    for t in tracks {
        for (s, _, v) in notes_abs(t) {
            if let Some(i) = secs.iter().position(|x| s >= x.0 - 1e-6 && s < x.1 - 1e-6) {
                e[i] += v as f64;
            }
        }
    }
    let per: Vec<f64> = e.iter().zip(secs).map(|(x, s)| x / (s.1 - s.0).max(1.0)).collect();
    let peak = per.iter().copied().fold(0.0, f64::max).max(1e-9);
    per.iter().map(|x| (x / peak).clamp(0.05, 1.0)).collect()
}

/// The song's sections with their energies, and where they came from (artic_api.rs `song_form`).
pub(super) fn song_form(p: &ProjectDoc) -> (Vec<SecCtx>, &'static str) {
    let end = p.end_beat().max(16.0);
    let mut spans: Vec<(f64, f64, String)> = vec![];
    let mut src = "the ruler tags";
    if let Some((_, text)) = p.meta.iter().find(|(k, v)| k == "sections" && !v.trim().is_empty()) {
        for item in text.split(';') {
            let f: Vec<&str> = item.split(':').collect();
            if f.len() >= 3 {
                if let (Ok(a), Ok(b)) = (f[0].trim().parse::<f64>(), f[1].trim().parse::<f64>()) {
                    if b > a {
                        spans.push((a, b, f[2].trim().to_string()));
                    }
                }
            }
        }
    }
    if spans.len() < 2 {
        spans.clear();
        src = "the clip names";
        for t in &p.tracks {
            for c in &t.clips {
                if art::is_section_name(&c.name) && !spans.iter().any(|s| (s.0 - c.start).abs() < 1.0) {
                    spans.push((c.start, c.end(), c.name.clone()));
                }
            }
        }
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        if spans.len() < 2 {
            spans.clear();
        }
    }
    if spans.is_empty() {
        src = "the music";
        spans = infer_sections(&p.tracks, end);
        if spans.len() == 1 {
            spans[0].2 = "chorus".into();
        }
    }
    let measured: Vec<f32> = section_energy(&p.tracks, &spans).into_iter().map(|x| x as f32).collect();
    (art::form_of(&spans, &measured), src)
}

fn track_range(p: &ProjectDoc, ti: usize) -> (f64, f64) {
    let (mut b0, mut b1) = if p.loop_on && p.loop_end > p.loop_start + 1.0 {
        (p.loop_start, p.loop_end)
    } else {
        match p.tracks.get(ti) {
            Some(t) if !t.clips.is_empty() => (t.clips.iter().map(|c| c.start).fold(f64::MAX, f64::min), t.clips.iter().map(|c| c.end()).fold(0.0, f64::max)),
            _ => (0.0, p.end_beat()),
        }
    };
    if !(b0.is_finite() && b1.is_finite()) || b1 <= b0 {
        b0 = 0.0;
        b1 = 32.0;
    }
    b0 = (b0 / 4.0).floor() * 4.0;
    b1 = (b1 / 4.0).ceil() * 4.0;
    if b1 - b0 < 8.0 {
        b1 = b0 + 8.0;
    }
    (b0.max(0.0), b1.min(b0.max(0.0) + 2048.0))
}

fn track_notes(t: &TrackDoc) -> Vec<(f64, f64)> {
    let mut v: Vec<(f64, f64)> = vec![];
    for c in &t.clips {
        if c.is_audio() {
            continue;
        }
        let reps = if c.loop_len > 0.1 { ((c.len / c.loop_len).ceil() as usize).clamp(1, 512) } else { 1 };
        for r in 0..reps {
            let base = c.start + r as f64 * c.loop_len;
            for n in &c.midi_notes {
                if c.loop_len > 0.1 && n.start >= c.loop_len {
                    continue;
                }
                let on = base + n.start;
                if on < c.end() {
                    v.push((on, n.len));
                }
            }
        }
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v.dedup_by(|b, a| {
        let same = (b.0 - a.0).abs() < 0.06;
        if same {
            a.1 = a.1.max(b.1);
        }
        same
    });
    v
}

fn touch(d: &mut Daw) {
    d.dirty = true;
    d.rev += 1;
}

fn begin(d: &mut Daw, mode: &str, track: f64, count: usize, seed_arg: f64, amount: f64, prompt: String, phrase_arg: f64) -> usize {
    let song = mode == "song";
    let p = &mut d.project;
    let owned = owned_sigs(p);
    let (secs, src) = song_form(p);
    let genre = p.meta.iter().find(|(k, _)| k == "ai.genre").map(|(_, v)| v.clone()).unwrap_or_default();
    let style = art::style_of(&genre, secs.iter().any(|s| s.kind == art::SecKind::Drop));
    let mut kept = 0usize;
    let skip_drums = mode == "random" || mode == "all";
    let ntr = p.tracks.len();
    let tu = track.max(0.0) as usize;
    let which: Vec<usize> = if song && track < 0.0 {
        (0..ntr).filter(|t| !p.tracks[*t].clips.is_empty()).collect()
    } else if mode == "single" || song {
        vec![tu].into_iter().filter(|t| *t < ntr).collect()
    } else {
        (0..ntr).collect()
    };
    let mut per: Vec<(usize, Vec<Cand>)> = vec![];
    let mut cleared: Vec<(usize, String)> = vec![];
    for ti in which {
        let t = &p.tracks[ti];
        if skip_drums && is_drums(t) {
            continue;
        }
        let part = track_part(t);
        let mut c = candidates(t, ti, &mut kept, &owned);
        for x in c.iter_mut() {
            x.part = part;
        }
        if song {
            let params: Vec<(String, String, Role)> = c.iter().map(|x| (x.key.clone(), x.name.clone(), x.role)).collect();
            let pick = art::song_lanes(part, &params);
            for x in c.iter() {
                if !pick.iter().any(|pk| params[pk.0].0 == x.key) && t.auto.iter().any(|l| l.param == x.key) {
                    cleared.push((ti, x.key.clone()));
                }
            }
            let mut chosen: Vec<Cand> = vec![];
            for (i, slot) in pick {
                let mut x = core::mem::replace(&mut c[i], Cand { track: ti, key: String::new(), label: String::new(), name: String::new(), role: Role::Other, cur: 0.0, part, slot: Slot::Extra, primary: false });
                x.slot = slot;
                x.primary = true;
                chosen.push(x);
            }
            c = chosen;
        } else if mode != "random" {
            c.sort_by_key(|x| art::priority(x.role));
            let (mut fx, mut inst): (Vec<Cand>, Vec<Cand>) = c.into_iter().partition(|x| x.key.starts_with("fx"));
            fx.truncate(12);
            inst.truncate(PER_TRACK.saturating_sub(fx.len()));
            inst.extend(fx);
            c = inst;
        }
        if !song {
            let mut seen: Vec<Slot> = vec![];
            for x in c.iter_mut() {
                if !seen.contains(&x.slot) {
                    seen.push(x.slot);
                    x.primary = true;
                }
            }
        }
        if !c.is_empty() {
            per.push((ti, c));
        }
    }
    for (ti, key) in &cleared {
        if let Some(t) = p.tracks.get_mut(*ti) {
            t.auto.retain(|l| !(l.param == *key && owned.contains(&lane_sig(l))));
        }
    }
    let seed = (if seed_arg < 0.0 { -seed_arg } else { seed_arg }) as u64 + 11;
    let mut rng = Rng::new(seed);
    if mode == "random" {
        let mut pool: Vec<Cand> = per.into_iter().flat_map(|(_, c)| c).collect();
        for k in (1..pool.len()).rev() {
            let j = (rng.next() % (k as u64 + 1)) as usize;
            pool.swap(k, j);
        }
        pool.truncate(count.clamp(1, 64));
        pool.sort_by_key(|c| c.track);
        per = vec![];
        for c in pool {
            match per.last_mut() {
                Some((t, v)) if *t == c.track => v.push(c),
                _ => per.push((c.track, vec![c])),
            }
        }
    }
    let mut chunks: Vec<Vec<Cand>> = vec![];
    let mut tracks = vec![];
    for (ti, c) in per {
        tracks.push(ti);
        let mut it = c.into_iter().peekable();
        while it.peek().is_some() {
            chunks.push(it.by_ref().take(CHUNK).collect());
        }
    }
    let n = chunks.len();
    if !cleared.is_empty() {
        own_lanes(p, &[]);
    }
    let phrase = phrase_arg.clamp(0.0, 64.0);
    *job() = Some(Job { chunks, intent: art::read_prompt(&prompt), prompt, amount: amount.clamp(0.0, 1.0) as f32, seed, written: 0, kept, tracks, phrase, form: String::new(), song, secs, src, genre, style, wrote_tracks: vec![] });
    if !cleared.is_empty() {
        touch(d);
    }
    n
}

fn prompt(d: &Daw, i: usize) -> String {
    let Some(job) = job().as_ref() else { return String::new() };
    let Some(chunk) = job.chunks.get(i) else { return String::new() };
    let ti = chunk[0].track;
    let Some(t) = d.project.tracks.get(ti) else { return String::new() };
    let label = if t.is_audio() { t.name.clone() } else { format!("{} ({})", t.name, inst_name(t)) };
    let (b0, b1) = track_range(&d.project, ti);
    let secs = art::secs_in(&job.secs, b0, b1);
    let form = if secs.len() >= 2 { art::form_prompt(&secs, &job.genre, chunk[0].part) } else { String::new() };
    let params: Vec<(String, Role, f32)> = chunk.iter().map(|c| (c.label.clone(), c.role, c.cur)).collect();
    format!("{}<|user|>\n{}\n", art::example(), art::user_prompt(&label, d.project.tempo_bpm, (b1 - b0) / 4.0, &job.prompt, &form, &params))
}

fn apply(d: &mut Daw, ci: usize, reply: &str) -> usize {
    let Some(job) = job().as_mut() else { return 0 };
    let Some(chunk) = job.chunks.get(ci) else { return 0 };
    let p = &mut d.project;
    let ti = chunk[0].track;
    let picks = art::parse_reply(reply);
    let (b0, b1) = track_range(p, ti);
    let notes = p.tracks.get(ti).map(track_notes).unwrap_or_default();
    let mut groove: Vec<f64> = vec![];
    for (oi, ot) in p.tracks.iter().enumerate() {
        if oi != ti && is_drums(ot) {
            groove.extend(track_notes(ot).into_iter().map(|n| n.0));
        }
    }
    if groove.len() < 8 {
        for (oi, ot) in p.tracks.iter().enumerate() {
            if oi != ti && !is_drums(ot) {
                groove.extend(track_notes(ot).into_iter().map(|n| n.0));
            }
        }
    }
    groove.sort_by(f64::total_cmp);
    job.form = art::form_text(&art::phrase_map(b0, b1, &notes, job.phrase));
    let secs = art::secs_in(&job.secs, b0, b1);
    let sectioned = job.song || secs.len() >= 2;
    let mut wrote = 0usize;
    let mut written_keys: Vec<(usize, String)> = vec![];
    let sig = |p: &art::Pick| format!("{}|{:?}|{:?}|{:?}", p.pattern.to_lowercase(), p.rate, p.lo.map(|x| (x * 20.0) as i32), p.hi.map(|x| (x * 20.0) as i32));
    let mut seen: alloc::collections::BTreeMap<String, usize> = Default::default();
    let usable: Vec<Option<&art::Pick>> = (0..chunk.len())
        .map(|k| {
            let p = picks.iter().find(|p| p.p == k)?;
            let c = seen.entry(sig(p)).or_insert(0);
            *c += 1;
            if *c > 2 {
                None
            } else {
                Some(p)
            }
        })
        .collect();
    let has_reply = !reply.trim().is_empty();
    for (k, c) in chunk.iter().enumerate() {
        let mut rng = Rng::new(job.seed ^ ((ci as u64) << 20) ^ ((k as u64 + 1) * 0x9E37));
        let pick = usable[k];
        let spec = art::spec_for(c.role, c.cur, job.amount, &job.intent, pick, &mut rng, !notes.is_empty());
        let lseed = (job.seed as u32).wrapping_add((ti * 131 + k) as u32);
        let ctx = art::Ctx { b0, b1, phrase: job.phrase, notes: &notes, groove: &groove, seed: lseed, fills: job.intent.fills };
        let mut pts = if sectioned {
            let main = if !job.song || pick.is_some() || has_reply || !job.intent.bias.is_empty() { Some(&spec) } else { None };
            let lc = art::LaneCtx { slot: c.slot, role: c.role, part: c.part, cur: c.cur, amount: if job.intent.amount > 0.0 { job.intent.amount } else { job.amount }, style: job.style, has_notes: !notes.is_empty(), main, asked: &job.intent.bias, primary: c.primary };
            let moves: Vec<(SecCtx, art::Move)> = (0..secs.len()).map(|i| (secs[i].clone(), art::section_move(&lc, &secs, i, lseed))).collect();
            art::render_form(&moves, c.cur, &ctx)
        } else {
            art::render(&spec, &ctx)
        };
        if pts.len() < 2 {
            if job.song {
                if let Some(t) = p.tracks.get_mut(ti) {
                    t.auto.retain(|l| l.param != c.key);
                }
            }
            continue;
        }
        if c.key == "pan" {
            for q in pts.iter_mut() {
                q.1 = q.1 * 2.0 - 1.0;
            }
        }
        let Some(t) = p.tracks.get_mut(ti) else { continue };
        let li = match t.auto.iter().position(|l| l.param == c.key) {
            Some(i) => i,
            None => {
                t.auto.push(AutoDoc { param: c.key.clone(), points: vec![] });
                t.auto.len() - 1
            },
        };
        t.auto[li].points = pts;
        written_keys.push((ti, c.key.clone()));
        wrote += 1;
    }
    job.written += wrote;
    if wrote > 0 && !job.wrote_tracks.contains(&ti) {
        job.wrote_tracks.push(ti);
    }
    own_lanes(p, &written_keys);
    touch(d);
    wrote
}

fn info() -> String {
    let Some(job) = job().as_ref() else { return String::new() };
    if job.song {
        let n = job.wrote_tracks.len();
        let form = art::form_summary(&job.secs);
        return format!(
            "Re-automated {n} track{}, {} lane{}{} (sections from {}{}){}",
            if n == 1 { "" } else { "s" },
            job.written,
            if job.written == 1 { "" } else { "s" },
            if form.is_empty() { String::new() } else { format!(": {form}") },
            job.src,
            if job.genre.trim().is_empty() { String::new() } else { format!(", {}", job.genre.trim()) },
            if job.kept > 0 { format!("; {} hand-drawn lane{} kept", job.kept, if job.kept == 1 { "" } else { "s" }) } else { String::new() }
        );
    }
    let mut tr = job.tracks.clone();
    tr.sort_unstable();
    tr.dedup();
    format!(
        "{} automation lane{} on {} track{}{}",
        job.written,
        if job.written == 1 { "" } else { "s" },
        tr.len(),
        if tr.len() == 1 { "" } else { "s" },
        if job.kept > 0 { format!(" ({} you drew yourself left alone)", job.kept) } else { String::new() }
    ) + &if job.form.is_empty() { String::new() } else { format!(", {}", job.form) }
}

/// Skin a Growl track's notes in b0..b1 (artic_api.rs `skin_track`, growlskin.rs): the notes inside are re-performed and the
/// lanes' points inside are replaced; everything outside the range stays. Returns the summary sentence.
pub(super) fn skin_track(p: &mut ProjectDoc, ti: usize, b0: f64, b1: f64, style: &str, amount: f32, flair: f32, seed: u64) -> String {
    let Some(t) = p.tracks.get_mut(ti) else { return String::new() };
    let params: Vec<(String, f32)> = if t.is_audio() { vec![] } else { inst_params(t) };
    if !params.iter().any(|q| q.0 == "cut") {
        return "This track's instrument has no filter cutoff to shape: the skin is made for Ling Growl".to_string();
    }
    let mut src: Vec<((u8, f64, f64, f32), usize, super::NoteDoc)> = vec![];
    for (ci, c) in t.clips.iter().enumerate() {
        if c.is_audio() {
            continue;
        }
        let reps = if c.loop_len > 0.1 { ((c.len / c.loop_len).ceil() as usize).clamp(1, 512) } else { 1 };
        for r in 0..reps {
            let off = r as f64 * c.loop_len;
            for n in &c.midi_notes {
                if c.loop_len > 0.1 && n.start >= c.loop_len {
                    continue;
                }
                let on = c.start + off + n.start;
                if on < c.end() - 1e-6 {
                    let mut m = n.clone();
                    m.start = off + n.start;
                    src.push(((n.key, on, n.len.min(c.end() - on), n.vel), ci, m));
                }
            }
        }
    }
    src.sort_by(|x, y| x.0 .1.total_cmp(&y.0 .1));
    let inr: Vec<usize> = (0..src.len()).filter(|k| src[*k].0 .1 >= b0 - 1e-6 && src[*k].0 .1 < b1).collect();
    if inr.is_empty() {
        return "No notes to skin in this track (or in the loop range)".to_string();
    }
    let part: Vec<(u8, f64, f64, f32)> = inr.iter().map(|k| src[*k].0).collect();
    let style = super::growlskin::style_for(style, &part);
    let lookup = |n: &str| params.iter().find(|q| q.0 == n).map(|q| q.1).unwrap_or(f32::NAN);
    let sk = super::growlskin::skin(&part, b0, b1, style, amount, flair, seed, &lookup);
    let mut per: Vec<Vec<super::NoteDoc>> = t.clips.iter().map(|_| vec![]).collect();
    for (k, (n, ci, m)) in src.iter().enumerate() {
        if !inr.contains(&k) {
            let mut m = m.clone();
            m.len = m.len.min(n.2.max(0.01));
            per[*ci].push(m);
        }
    }
    for sn in &sk.notes {
        let (_, ci, m) = &src[inr[sn.src.min(inr.len() - 1)]];
        let c = &t.clips[*ci];
        let mut m = m.clone();
        m.key = sn.key;
        m.start = sn.start - c.start;
        m.len = sn.len.min(c.len - m.start).max(0.01);
        m.vel = sn.vel;
        m.lyric = String::new();
        if m.start >= 0.0 && m.start < c.len {
            per[*ci].push(m);
        }
    }
    for (ci, c) in t.clips.iter_mut().enumerate() {
        if c.is_audio() {
            continue;
        }
        let mut v = core::mem::take(&mut per[ci]);
        v.sort_by(|x, y| x.start.total_cmp(&y.start));
        c.loop_len = 0.0;
        c.midi_notes = v;
    }
    for (name, pts) in sk.lanes {
        if !params.iter().any(|q| q.0 == name) || pts.len() < 2 {
            continue;
        }
        let li = match t.auto.iter().position(|l| l.param == name) {
            Some(i) => i,
            None => {
                t.auto.push(AutoDoc { param: name.to_string(), points: vec![] });
                t.auto.len() - 1
            },
        };
        let lane = &mut t.auto[li].points;
        lane.retain(|q| q.0 < b0 - 1e-6 || q.0 > b1 + 1e-6);
        lane.extend(pts);
        lane.sort_by(|x, y| x.0.total_cmp(&y.0));
    }
    sk.summary
}

pub(super) fn dispatch(name: &[u8], args: &[u64], d: &mut Daw) -> Option<u64> {
    if !name.starts_with(b"daw_artic_") {
        return None;
    }
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let u = |i: usize| n(i).max(0.0) as usize;
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    Some(match name {
        b"daw_artic_begin" => {
            // (mode "single" | "random" | "all" | "song", track (song: < 0 = every track with clips), count, seed, amount 0..1, prompt,
            // phrase bars) -> chunks to ask about (0 = nothing to do)
            let k = begin(d, &s(0), n(1), u(2), n(3), n(4), s(5), n(6));
            num(k as f64)
        },
        b"daw_artic_prompt" => mk_str(&prompt(d, u(0))),
        b"daw_artic_system" => mk_str(&art::system()),
        b"daw_artic_apply" => {
            let w = apply(d, u(0), &s(1));
            num(w as f64)
        },
        b"daw_artic_info" => mk_str(&info()),
        b"daw_artic_skin" => {
            // (track, style "auto"|"riddim"|"brostep"|"neuro"|"melodic", amount 0..1, flair 0..1, seed) -> a sentence
            let (b0, b1) = track_range(&d.project, u(0));
            let seed = (if n(4) < 0.0 { -n(4) } else { n(4) }) as u64 + 1;
            let r = skin_track(&mut d.project, u(0), b0, b1, &s(1), n(2) as f32, n(3) as f32, seed);
            touch(d);
            mk_str(&r)
        },
        b"daw_artic_end" => {
            *job() = None;
            UNIT
        },
        _ => return None,
    })
}
