//! New AI Song and the Song agent on LingOS: ling-daw `api/song_api.rs` + `api/songan_api.rs` over the kernel's project
//! model, with the engines themselves from `ling-aicore` (songgen's plan, story, arrangement, phrases, gestures, sweeps and
//! cinema cues; emotion's feel; expression's sung performance; sounddesign's chains and instrument limits; redesign's
//! sound words; agent's request routing; songanalysis' reading of a reference / guide) -- the desktop's code, generated
//! no_std, so the same description, lyrics and seed give the same plan line, the same parts and the same notes.
//!
//! Builtins: `daw_song_agent_route / _parse / _system`, `daw_song_tweak`, `daw_song_redesign`, `daw_song_genre`,
//! `daw_song_model_system / _model_prompt`, `daw_song_plan`, `daw_song_metrics`, `daw_song_harmony`, `daw_song_reference`,
//! `daw_song_guide`, `daw_song_an_info`, `daw_song_an_duck`, `daw_song_feel`, `daw_song_build`; and the agent's
//! `daw_arrx_run` (the arranger's tools: ling-daw api/arrange_api.rs's helpers, generated, over the project through the
//! model), and `daw_recipe_agent` / `daw_slc_hype`, which answer what LingOS cannot do yet (no recipe library, no Ling Slicer).
//!
//! What the build leaves out on LingOS, and says so in its summary: the tune check (it measures the PC's instrument DSP),
//! Ling Nova's seeded presets and macros (novagen.rs), sound recipes (recipes.rs), and the preset level trims
//! (presetinfo.rs). The vocal's lyrics are fitted by the lyrics port (`daw_lyrf_apply`) and the bass / lead articulation by
//! the Articulate port (`daw_artic_*`), called through `dispatch` as the desktop calls its own builtins.
//!
//! A reference recording (WAV) and a guide MIDI are read synchronously, as on the PC (a few seconds for a song).

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use ling_aicore::compose::Kind;
use ling_fxcore::prelude::F64Ext;
use ling_aicore::model::AutoLane;
use ling_aicore::songgen::{self, Form, RefInfo, SongPlan};
use ling_aicore::theory::{self, N};

use super::{aiconv, Daw, ProjectDoc, TrackDoc, SR};
use crate::lingrt::{is_list, list_from, list_items, mk_str, num, to_f64, to_string, UNIT};

// ── caches (song_api.rs refs / guides, songan_api.rs refs / mids) ────────────

struct Caches {
    refs: Vec<(String, RefInfo)>,
    infos: Vec<(String, Arc<ling_aicore::songanalysis::AudioInfo>)>,
    guides: Vec<(String, Arc<ling_aicore::guide::Guide>)>,
}

static mut CACHE: Caches = Caches { refs: Vec::new(), infos: Vec::new(), guides: Vec::new() };

fn cache() -> &'static mut Caches {
    unsafe { &mut *(&raw mut CACHE) }
}

fn cached_ref(path: &str) -> Option<RefInfo> {
    if path.is_empty() {
        return None;
    }
    cache().refs.iter().find(|r| r.0 == path).map(|r| r.1.clone())
}

/// a MIDI file as ling-daw's import sees it (the kernel's part split, medley.rs; the parts named by their GM program)
fn imported(path: &str) -> Option<ling_aicore::midi_import::ImportedMidi> {
    use ling_aicore::midi_import::{gm_name, ImportedMidi, ImportedTrack};
    let data = crate::vfs::read(&path.replace('\\', "/"))?;
    let m = super::medley::parse_midi(&data).ok()?;
    let tracks = m
        .tracks
        .iter()
        .map(|t| ImportedTrack {
            name: match t.program {
                Some(p) => String::from(gm_name(p)),
                None => String::from("Drums"),
            },
            program: t.program,
            channel: t.channel,
            notes: t.notes.iter().map(|n| ling_aicore::model::Note::new(n.start, n.len, n.key, n.vel)).collect(),
            volume: 1.0,
            percussive: t.percussive,
            bend_range: 2.0,
            ..ImportedTrack::default()
        })
        .collect();
    Some(ImportedMidi { tracks, bpm: m.bpm, tempos: m.bpm.map(|b| alloc::vec![(0.0, b)]).unwrap_or_default(), length_beats: m.length_beats })
}

/// the guide for a MIDI path ("" or unreadable = none; an "acapella:" guide needs the acapella reader, not on LingOS)
fn load_guide(path: &str) -> Option<Arc<ling_aicore::guide::Guide>> {
    if path.trim().is_empty() || path.starts_with("acapella:") {
        return None;
    }
    if let Some(g) = cache().guides.iter().find(|g| g.0 == path) {
        return Some(g.1.clone());
    }
    let mid = imported(path)?;
    let g = Arc::new(ling_aicore::guide::analyze(&mid)?);
    cache().guides.push((String::from(path), g.clone()));
    Some(g)
}

// ── patches (song_api.rs patch_files / find_patch / instrument_for) ──────────

/// patch files of a plugin kind (the same folders the preset chooser shows): (clean name, path)
fn patch_files(kind: &str) -> Vec<(String, String)> {
    let dirs: &[(&str, &str)] = match kind {
        "prism" => &[("instruments/Prism", "")],
        "growl" => &[("instruments/Growl", "")],
        "chip" => &[("instruments/Chip", "")],
        "cinema" => &[("instruments/Cinema", "")],
        "nova" => &[("instruments/Nova", "")],
        "voice" => &[("instruments/Voice", "")],
        "drums" => &[("instruments", "")],
        _ => &[("instruments/Electronic GM", "Electronic: "), ("instruments/GM", "GM: "), ("instruments", "")],
    };
    let mut out = Vec::new();
    for (d, prefix) in dirs {
        let mut files: Vec<String> = crate::vfs::list(d).into_iter().filter(|(n, is_dir, _)| !*is_dir && n.ends_with(".ling")).map(|(n, _, _)| alloc::format!("{d}/{n}")).collect();
        files.sort();
        for p in files {
            let text = crate::vfs::read(&p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            let ptype = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("type").map(|r| String::from(r.trim_start_matches([' ', '=']).trim().split_whitespace().next().unwrap_or(""))))
                .unwrap_or_default();
            if *d == "instruments" && ptype != if kind == "drums" { "drums" } else { "synth" } {
                continue;
            }
            let file = p.rsplit('/').next().unwrap_or(&p);
            let stem = file.rsplit_once('.').map(|x| x.0).unwrap_or(file).replace('_', " ");
            let stem = stem.trim_start_matches(|c: char| c.is_ascii_digit()).trim();
            let stem = ["Growl ", "Voice ", "Prism ", "Chip ", "Cinema ", "Nova "].iter().fold(String::from(stem), |s, pre| s.strip_prefix(pre).map(String::from).unwrap_or(s));
            let inner = text.lines().find_map(|l| l.trim().strip_prefix("name").and_then(|r| r.split_once('"')).and_then(|(_, r)| r.split_once('"')).map(|(n, _)| String::from(n)));
            out.push((alloc::format!("{prefix}{stem}"), p.clone()));
            if let Some(n) = inner {
                out.push((alloc::format!("{prefix}{n}"), p.clone()));
            }
        }
    }
    out
}

/// the file of a patch the role tables name ("Electronic: EDM Grand", "Kit House 909", "wobble")
fn find_patch(kind: &str, name: &str) -> Option<String> {
    let want = name.to_lowercase();
    let files = patch_files(kind);
    files
        .iter()
        .find(|(n, _)| n.to_lowercase() == want)
        .or_else(|| files.iter().find(|(n, _)| n.to_lowercase().ends_with(&want) || want.ends_with(&n.to_lowercase())))
        .map(|(_, p)| p.clone())
}

fn gm_program(role: &str) -> u8 {
    match role {
        "strings" => 48,
        "brass" => 61,
        "woodwind" => 73,
        "choir" => 52,
        "piano" => 0,
        "keys" => 4,
        "guitar" => 24,
        "organ" => 19,
        "bell" => 14,
        _ => 0,
    }
}

fn gm_file(program: u8) -> Option<String> {
    let pre = alloc::format!("{program:03} ");
    let mut names: Vec<String> = crate::vfs::list("instruments/GM").into_iter().map(|(n, _, _)| n).collect();
    names.sort();
    names.into_iter().find(|n| n.starts_with(&pre)).map(|n| alloc::format!("instruments/GM/{n}"))
}

/// song_api.rs `instrument_for_seeded` (Ling Nova's seeded pick is not on LingOS: the import tables choose instead)
fn instrument_for(g: &songgen::Genre, role: &str, part: usize) -> (String, Option<String>) {
    if let Some(inst) = ling_aicore::ensemble::instrument(role) {
        if inst.kind == Kind::Drums {
            return ("drums".into(), find_patch("drums", "Kit Afro Percussion").or_else(|| find_patch("drums", g.kit)));
        }
        return ("synth".into(), gm_file(inst.gm));
    }
    if role == "drums" {
        return ("drums".into(), find_patch("drums", g.kit));
    }
    let ai_genre = match g.name {
        "hip hop" | "garage" | "trap" | "reggaeton" => "pop",
        "afrobeat" | "dub" => "disco",
        "acid techno" => "techno",
        "future bass" => "trance",
        "breakbeat" => "drum and bass",
        "ballad" => "folk",
        other => other,
    };
    let (plugin, patch) = ling_aicore::ai_import::pick(ai_genre, role, part, g.bpm);
    if plugin == "auto" {
        return ("synth".into(), gm_file(gm_program(role) + 1));
    }
    let kind = if plugin == "drums" { "drums" } else { plugin };
    (kind.to_string(), find_patch(kind, patch))
}

/// song_api.rs `instrument_in_tune` without the measurement: the seed's roll among the role's patches on the same plugin
fn instrument_choice(g: &songgen::Genre, role: &str, part: usize, roll: usize) -> (String, Option<String>) {
    let b = instrument_for(g, role, part);
    let r = instrument_for(g, role, part + roll);
    if r.0 == b.0 && r.1.is_some() {
        r
    } else {
        b
    }
}

fn title(role: &str) -> String {
    role.split(' ')
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn stem_of(path: &str) -> String {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    file.rsplit_once('.').map(|x| x.0).unwrap_or(file).replace('_', " ")
}

/// a patch file's `fx Name k=v ...` lines (ling-daw patch.rs)
fn patch_fx(text: &str) -> Vec<(String, Vec<(String, f32)>)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix("fx ") {
            let mut it = rest.split_whitespace();
            if let Some(name) = it.next() {
                let ps = it.filter_map(|t| t.split_once('=')).filter_map(|(k, v)| v.parse::<f32>().ok().map(|v| (String::from(k), v))).collect();
                out.push((String::from(name), ps));
            }
        }
    }
    out
}

// ── the project (song_api.rs project_sections / track_tonic) ────────────────

fn meta<'a>(p: &'a ProjectDoc, key: &str) -> Option<&'a str> {
    p.meta.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn meta_put(p: &mut ProjectDoc, key: &str, v: String) {
    p.meta.retain(|(k, _)| k != key);
    p.meta.push((String::from(key), v));
}

fn project_sections(p: &ProjectDoc) -> Vec<ling_aicore::sounddesign::Sec> {
    let mut v = Vec::new();
    if let Some(text) = meta(p, "sections") {
        for item in text.split(';') {
            let f: Vec<&str> = item.split(':').collect();
            if f.len() >= 3 {
                if let (Ok(a), Ok(b)) = (f[0].parse::<f64>(), f[1].parse::<f64>()) {
                    v.push(ling_aicore::sounddesign::Sec { tag: f[2].to_string(), start: a, end: b });
                }
            }
        }
    }
    if v.is_empty() {
        v.push(ling_aicore::sounddesign::Sec { tag: "verse".into(), start: 0.0, end: p.end_beat().max(16.0) });
    }
    v
}

fn track_tonic(p: &ProjectDoc, t: usize) -> u8 {
    fn add(h: &mut [f64; 12], tr: &TrackDoc) {
        for c in &tr.clips {
            if !c.is_audio() {
                for n in &c.midi_notes {
                    h[(n.key % 12) as usize] += n.len.max(0.1);
                }
            }
        }
    }
    let mut h = [0f64; 12];
    if let Some(tr) = p.tracks.get(t) {
        add(&mut h, tr);
    }
    if h.iter().sum::<f64>() < 1.0 {
        for tr in &p.tracks {
            if tr.instrument != "drums" {
                add(&mut h, tr);
            }
        }
    }
    theory::detect_key_hist(&h).0.tonic
}

/// the notes of a clip "track:clip" as a theme (from the bar of its first note, at most 8 bars), or "notes:..." itself
fn theme_of(p: &ProjectDoc, spec: &str) -> Option<Arc<Vec<N>>> {
    if let Some(v) = ling_aicore::cycle::parse_notes_spec(spec) {
        return Some(Arc::new(v));
    }
    let (t, c) = spec.split_once(':')?;
    let (t, c) = (t.trim().parse::<usize>().ok()?, c.trim().parse::<usize>().ok()?);
    let clip = p.tracks.get(t)?.clips.get(c)?;
    if clip.is_audio() {
        return None;
    }
    let notes = &clip.midi_notes;
    let first = notes.iter().map(|n| n.start).fold(f64::INFINITY, f64::min);
    if !first.is_finite() {
        return None;
    }
    let base = libm::floor(first / 4.0) * 4.0;
    let v: Vec<N> = notes.iter().filter(|n| n.start - base < 32.0).map(|n| N { start: n.start - base, len: n.len, key: n.key, vel: n.vel }).collect();
    (!v.is_empty()).then(|| Arc::new(v))
}

// ── calling the other builtins (the desktop's self.dispatch) ─────────────────

fn call(name: &[u8], args: &[u64]) -> u64 {
    super::dispatch(name, args).unwrap_or(UNIT)
}

fn call_num(name: &[u8], args: &[u64]) -> f64 {
    let v = call(name, args);
    if is_list(v) {
        return -1.0;
    }
    let x = to_f64(v);
    if x.is_finite() {
        x
    } else {
        -1.0
    }
}

fn notes_flat(notes: &[N]) -> u64 {
    let mut flat = Vec::with_capacity(notes.len() * 7);
    for n in notes {
        flat.extend([num(n.start), num(n.len), num(n.key as f64), num(n.vel as f64), num(0.0), num(0.5), num(0.5)]);
    }
    list_from(flat)
}

fn daw() -> &'static mut Daw {
    super::daw()
}

fn touch(d: &mut Daw) {
    d.dirty = true;
    d.rev += 1;
}

fn steps_out(steps: Vec<ling_aicore::agent::Step>) -> u64 {
    list_from(steps.into_iter().flat_map(|s| [mk_str(&s.tool), mk_str(&s.arg)]).collect())
}

/// at most 64 points of a curve (means of equal slices)
fn curve(v: &[f64]) -> Vec<u64> {
    let n = v.len();
    let r3 = |x: f64| libm::round(x * 1000.0) / 1000.0;
    if n <= 64 {
        return v.iter().map(|x| num(r3(*x))).collect();
    }
    (0..64)
        .map(|i| {
            let (a, b) = (i * n / 64, ((i + 1) * n / 64).max(i * n / 64 + 1));
            num(r3(v[a..b].iter().sum::<f64>() / (b - a) as f64))
        })
        .collect()
}

fn hook_spec(s: &ling_aicore::songanalysis::Shape) -> String {
    if s.hook_count < 2 || s.hook.is_empty() {
        return String::new();
    }
    alloc::format!("notes:{}", s.hook.iter().map(|n| alloc::format!("{:.3},{:.3},{},{:.2}", n.start, n.len, n.key, n.vel)).collect::<Vec<_>>().join(";"))
}

pub(super) fn dispatch(name: &[u8], args: &[u64], d: &mut Daw) -> Option<u64> {
    let ours = (name.starts_with(b"daw_song_") && !name.starts_with(b"daw_song_medley_")) || name == b"daw_recipe_agent" || name == b"daw_arrx_run" || name == b"daw_slc_hype";
    if !ours {
        return None;
    }
    aiconv::init();
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let u = |i: usize| n(i).max(0.0) as usize;
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let empty = || list_from(Vec::new());
    Some(match name {
        // ── the Song agent ──
        b"daw_song_agent_route" => steps_out(ling_aicore::agent::route(&s(0), n(1) > 0.5, n(2) > 0.5)),
        b"daw_song_agent_parse" => steps_out(ling_aicore::agent::parse_plan(&s(0))),
        b"daw_song_agent_system" => mk_str(&ling_aicore::agent::system()),
        b"daw_song_genre" => mk_str(meta(&d.project, "ai.genre").unwrap_or("")),
        b"daw_song_tweak" => {
            // (track, words, amount 0..1) -> a sentence: the patch's parameters moved by what the words ask for (redesign.rs)
            let (mv, said) = ling_aicore::redesign::moves(&s(1));
            if mv.is_empty() {
                return Some(mk_str("No sound words in that (try grittier, darker, brighter, wider, punchier, more movement ...)"));
            }
            let amount = if n(2) > 0.0 { n(2) as f32 } else { 1.0 };
            let Some(tr) = d.project.tracks.get_mut(u(0)) else { return Some(mk_str("")) };
            if tr.is_audio() {
                return Some(mk_str("This track has no instrument"));
            }
            let changes = ling_aicore::redesign::tweak(&tr.params(), &mv, amount);
            for (k, v) in &changes {
                tr.set_param(k, *v);
            }
            let tn = tr.name.clone();
            touch(d);
            mk_str(&alloc::format!("{tn}: {} ({} parameters)", said.join(", "), changes.len()))
        },
        b"daw_song_redesign" => return Some(redesign(args)),
        // ── the language model's questions ──
        b"daw_song_model_system" => mk_str(&alloc::format!(
            "You plan songs for a music program. Reply with one JSON object only, no other text.\n{}{}",
            ling_aicore::soundcat::digest(),
            ling_aicore::soundcat::role_notes()
        )),
        b"daw_song_model_prompt" => {
            let genres: Vec<&str> = songgen::GENRES.iter().map(|g| g.name).collect();
            let roles = ling_aicore::ai_import::ROLES.join(", ");
            let lyr = s(1);
            mk_str(&alloc::format!(
                "Description: {}\n{}\nFill in this JSON for the song. genre: one of [{}]. bpm: a number. key: like \"F# minor\". progression: 4 chords for the verse that suit the genre and the mood, Roman numerals in the key (upper case major, lower case minor, b for a borrowed chord) like \"i VI III VII\". chorus_progression: 4 chords for the chorus, or \"\" when it uses the verse's. structure: sections with bars like \"intro 8, verse 16, chorus 8, outro 8\". instruments: 3 to 6 of [{}]. arc: how the song feels over time, one of [release, slow burn, bittersweet, triumph, melancholy, storm, lullaby]. intro: how the song opens, one of [swell, solo, beat, theme, cold, drone] (pads fading in, one instrument alone, the groove first, the hook first, a cold open on the chorus, a drone). feel: per kind of section how hard the vocal pushes (0 restrained .. 1 forceful) and its mood (-1 sad .. 1 happy), like [{{\"section\": \"verse\", \"vocal\": 0.3, \"valence\": -0.2}}, {{\"section\": \"chorus\", \"vocal\": 0.9, \"valence\": 0.3}}].\n{{\"genre\": \"\", \"bpm\": 0, \"key\": \"\", \"progression\": \"\", \"chorus_progression\": \"\", \"structure\": \"\", \"instruments\": \"\"}}",
                s(0),
                if lyr.trim().is_empty() { String::new() } else { alloc::format!("The song has lyrics ({} lines).", lyr.lines().count()) },
                genres.join(", "),
                roles
            ))
        },
        // ── the plan ──
        b"daw_song_plan" => {
            // (description, lyrics, model reply or "", reference path or "", length 0.25..2, seed, guide, conform, fit, story, theme)
            // -> [plan line, notes, metrics]
            let model = ling_aicore::compose::fields_from_json(&s(2));
            let r = cached_ref(&s(3));
            let guide = load_guide(&s(6));
            let fit = songgen::Fit::parse(&s(8));
            let mut p = songgen::plan_story(&s(0), &s(1), &model, r.as_ref(), n(4).max(0.25), n(5).max(1.0) as u64, guide.as_ref(), n(7), &fit, &s(9));
            p.theme = theme_of(&d.project, &s(10));
            if p.theme.is_some() {
                p.notes.push("the lead plays the selected theme in variations".into());
            }
            let m = songgen::metrics(&p);
            list_from(alloc::vec![mk_str(&p.to_line()), mk_str(&p.notes.join("; ")), list_from(m.into_iter().map(num).collect())])
        },
        b"daw_song_metrics" => {
            // (plan line, description, lyrics, reference, seed, guide, conform, fit, story, theme) -> the radar's seven values
            let base = base_plan(args);
            let mut plan = SongPlan::from_line(&s(0), &base);
            plan.theme = theme_of(&d.project, &s(9));
            list_from(songgen::metrics(&plan).into_iter().map(num).collect())
        },
        b"daw_song_harmony" => {
            // (the daw_song_metrics arguments) -> per section [tag, key name, tonic, minor 0/1, progression, steps on the wheel of fifths]
            let base = base_plan(args);
            let plan = SongPlan::from_line(&s(0), &base);
            let mut out = Vec::new();
            for (si, sec) in plan.sections.iter().enumerate() {
                let k = songgen::section_key(&plan, si);
                let dd = ((k.tonic as i32 - plan.key.tonic as i32).rem_euclid(12) * 7).rem_euclid(12);
                let steps = if dd > 6 { dd - 12 } else { dd };
                out.extend([mk_str(&sec.tag), mk_str(&k.name()), num(k.tonic as f64), num(k.minor as u8 as f64), mk_str(&songgen::section_prog(&plan, si)), num(steps as f64)]);
            }
            list_from(out)
        },
        // ── what the sources say ──
        b"daw_song_reference" => {
            // (path) -> [description, bpm, key, chords, genre] or []
            let path = s(0);
            let r = match cached_ref(&path) {
                Some(r) => r,
                None => {
                    let Some((st, rate)) = super::rec::sample_data(d, &path).map(|(x, r)| (x.to_vec(), r)) else {
                        d.status = alloc::format!("Reference: cannot read {path} (LingOS reads WAV files)");
                        return Some(empty());
                    };
                    let mut r = songgen::analyze_reference(&st, rate);
                    let info = ling_aicore::songanalysis::enrich_reference(&mut r, &st, rate);
                    let c = cache();
                    c.infos.retain(|x| x.0 != path);
                    c.infos.push((path.clone(), Arc::new(info)));
                    c.refs.push((path.clone(), r.clone()));
                    r
                },
            };
            list_from(alloc::vec![mk_str(&songgen::describe_reference(&r)), num(r.bpm), mk_str(&r.key.map(|k| k.name()).unwrap_or_default()), mk_str(&r.prog), mk_str(&r.genre)])
        },
        b"daw_song_guide" => match load_guide(&s(0)) {
            Some(g) => list_from(alloc::vec![mk_str(&g.describe()), num(g.bpm), mk_str(&g.key.name()), mk_str(&g.prog), mk_str(g.genre)]),
            None => {
                d.status = String::from("Guide: that file has no notes I can read");
                empty()
            },
        },
        b"daw_song_an_info" => {
            let (src, path) = (s(0), s(1));
            let row = |shape: &ling_aicore::songanalysis::Shape, structure: String, details: String, palette: String, lufs: f64, bright: f64, width: f64| {
                list_from(alloc::vec![
                    mk_str(&structure),
                    mk_str(&shape.story),
                    mk_str(&shape.arc),
                    mk_str(&shape.emo_arc),
                    list_from(curve(&shape.energy)),
                    mk_str(&details),
                    mk_str(&palette),
                    num(lufs),
                    num(bright),
                    num(width),
                    mk_str(&hook_spec(shape)),
                ])
            };
            match src.as_str() {
                "midi" => match load_guide(&path) {
                    Some(g) if !g.shape.sections.is_empty() => row(&g.shape, g.shape.structure_text(), g.shape.details(), String::new(), 0.0, 0.0, -1.0),
                    _ => empty(),
                },
                "ref" => {
                    let Some(i) = cache().infos.iter().find(|x| x.0 == path).map(|x| x.1.clone()) else { return Some(empty()) };
                    if i.shape.sections.is_empty() {
                        return Some(empty());
                    }
                    row(&i.shape, i.shape.structure_text(), i.details(), i.palette_words(), i.lufs as f64, i.bright_target, i.width_target)
                },
                // acapellas are read by the acapella reader (transcribe.rs), not on LingOS yet
                _ => empty(),
            }
        },
        b"daw_song_an_acapella" | b"daw_song_an_place" => {
            d.status = String::from("Acapella: reading a sung vocal (pitch tracking, tempo, fitted chords) is not on LingOS yet -- use a guide MIDI or a reference");
            empty()
        },
        b"daw_song_an_duck" => mk_str(&an_duck(d, u(0))),
        b"daw_song_feel" => mk_str(&feel(d, args)),
        b"daw_song_build" => return Some(build(args)),
        // ── the agent's tools LingOS does not have yet ──
        b"daw_recipe_agent" => mk_str("Sound recipes are not on LingOS yet (they need the PC's recipe library); try a sound-design request instead (make the bass grittier, a warm pad)."),
        b"daw_arrx_run" => return Some(arrx_run(args)),
        b"daw_slc_hype" => {
            d.status = String::from("Hype shout: Ling Slicer (the shout sample pack) is not on LingOS yet");
            num(-1.0)
        },
        _ => return None,
    })
}

/// the base plan the metrics / harmony / build read a plan line against
fn base_plan(args: &[u64]) -> SongPlan {
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let r = cached_ref(&s(3));
    let guide = load_guide(&s(5));
    songgen::plan_story(&s(1), &s(2), &[], r.as_ref(), 1.0, n(4).max(1.0) as u64, guide.as_ref(), n(6), &songgen::Fit::parse(&s(7)), &s(8))
}

// ── daw_song_redesign ────────────────────────────────────────────────────────

/// (track, plugin "" = keep, role "" = from the track name, words, tweak amount 0..1, seed, genre "" = the project's /
/// the words', sound-design amount 0..1) -> a sentence
fn redesign(args: &[u64]) -> u64 {
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let t = n(0).max(0.0) as usize;
    let (tname, kind_now) = {
        let d = daw();
        let Some(tr) = d.project.tracks.get(t) else { return mk_str("") };
        (tr.name.clone(), if tr.is_audio() { String::from("audio") } else { tr.instrument.clone() })
    };
    let words = s(3);
    let role = if s(2).is_empty() { tname.to_lowercase() } else { s(2) };
    let plugin = s(1);
    if !plugin.is_empty() && plugin != kind_now && kind_now != "audio" {
        call(b"daw_track_set_kind", &[num(t as f64), mk_str(&plugin), mk_str("")]);
    }
    let seed = libm::fabs(n(5)) as u64 + 1;
    let presets: Vec<String> = {
        let v = call(b"daw_inst_presets", &[num(t as f64)]);
        if is_list(v) {
            list_items(v).iter().map(|&x| to_string(x)).collect()
        } else {
            Vec::new()
        }
    };
    // name + description (the PC's preset descriptions, presetinfo.rs, are not on LingOS: the names alone)
    let described: Vec<String> = presets.iter().map(|p| alloc::format!("{p}\t")).collect();
    let refs: Vec<&str> = described.iter().map(|s| s.as_str()).collect();
    let pick = ling_aicore::redesign::pick_preset(&refs, &role, &words, seed).map(|p| String::from(p.split('\t').next().unwrap_or("")));
    if let Some(pp) = &pick {
        call(b"daw_inst_preset", &[num(t as f64), mk_str(pp)]);
    }
    let (mv, said) = ling_aicore::redesign::moves(&words);
    let amount = if n(4) > 0.0 { n(4) as f32 } else { 1.0 };
    let d = daw();
    let genre = if !s(6).is_empty() {
        s(6)
    } else if let Some(g) = songgen::prompt_genre(&words) {
        g.name.to_string()
    } else {
        meta(&d.project, "ai.genre").map(String::from).unwrap_or_else(|| "house".into())
    };
    let secs = project_sections(&d.project);
    let tonic = track_tonic(&d.project, t);
    let growl_fx = |pp: &str| super::tools::growl_fx(pp);
    let Some(tr) = d.project.tracks.get_mut(t) else { return mk_str("") };
    let mut changed = 0;
    if !tr.is_audio() {
        let ch = ling_aicore::redesign::tweak(&tr.params(), &mv, amount);
        for (k, v) in &ch {
            tr.set_param(k, *v);
        }
        changed = ch.len();
    }
    // a fresh chain: the preset's own effects (Growl presets carry one), then the style's design
    tr.effects.clear();
    tr.auto.retain(|l| !l.param.starts_with("fx"));
    if tr.instrument == "growl" {
        if let Some(pp) = &pick {
            for (fxn, ps) in growl_fx(pp) {
                if let Some(mut slot) = super::fx::new_doc(&fxn) {
                    for (k, v) in ps {
                        if let Some(p) = slot.params.iter_mut().find(|p| p.0 == k) {
                            if v.is_finite() {
                                p.1 = v.clamp(0.0, 1.0);
                            }
                        }
                    }
                    tr.effects.push(slot);
                }
            }
        }
    }
    let has: Vec<String> = tr.effects.iter().map(|e| e.name.clone()).collect();
    let design = if n(7) > 0.0 { n(7) } else { ling_aicore::sounddesign::genre_design(&genre).max(0.35) };
    let kind = if tr.is_audio() { String::new() } else { tr.instrument.clone() };
    let pd = ling_aicore::sounddesign::design(&genre, &words.to_lowercase(), &role, songgen::role_kind(&role), &kind, design, tonic, &secs, &has);
    let mut m = aiconv::track_in(tr);
    apply_design(&mut m, &pd);
    ling_aicore::sounddesign::apply_inst(&mut m, &pd);
    aiconv::track_out(&m, tr);
    let chain: Vec<String> = tr.effects.iter().map(|e| e.name.clone()).collect();
    let mut skinned = String::new();
    if let Some(style) = pd.skin {
        for (k, sec) in secs.iter().enumerate().filter(|(_, x)| ling_aicore::sounddesign::phase(&x.tag) == ling_aicore::sounddesign::Phase::Drop) {
            let _ = super::artic_api::skin_track(&mut d.project, t, sec.start, sec.end, style, (0.5 + 0.4 * design) as f32, 0.4, seed.wrapping_add(k as u64 * 977));
            skinned = alloc::format!(", {style} skin in the drops");
        }
    }
    touch(d);
    mk_str(&alloc::format!(
        "{tname}: {}{}; effects: {}{}",
        pick.map(|p| alloc::format!("preset '{p}'")).unwrap_or_else(|| "kept the patch".into()),
        if said.is_empty() { String::new() } else { alloc::format!(" made {} ({changed} parameters)", said.join(", ")) },
        if chain.is_empty() { String::from("none") } else { chain.join(", ") },
        skinned
    ))
}

/// song_api.rs `apply_design`: a part's planned chain on its track (effects it has are reused, the rest added)
fn apply_design(tr: &mut ling_aicore::model::Track, pd: &ling_aicore::sounddesign::PartDesign) {
    use ling_aicore::model::EffectSlot;
    for f in &pd.chain {
        let idx = match tr.effects.iter().position(|e| e.name == f.name) {
            Some(i) => i,
            None => {
                let Some(slot) = EffectSlot::new(f.name, SR as f32) else { continue };
                tr.effects.push(slot);
                tr.effects.len() - 1
            },
        };
        for (k, v) in &f.params {
            if let Some(pi) = tr.effects[idx].params.iter().position(|p| p.0 == *k) {
                tr.effects[idx].set(pi, *v);
            }
        }
        for (k, pts) in &f.lanes {
            if let Some(pi) = tr.effects[idx].params.iter().position(|p| p.0 == *k) {
                let key = alloc::format!("fx{idx}.{pi}");
                tr.auto.retain(|l| l.param != key);
                tr.auto.push(AutoLane { param: key, points: pts.clone() });
            }
        }
    }
}

// ── daw_song_feel ────────────────────────────────────────────────────────────

/// (arc or words, amount 0..1, seed, first track, track count (<= 0 = all), words) -> a sentence
fn feel(d: &mut Daw, args: &[u64]) -> String {
    use ling_aicore::feel;
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let arc_in = s(0);
    let amount = if n(1) > 0.0 { n(1).clamp(0.0, 1.0) as f32 } else { 0.7 };
    let seed = libm::fabs(n(2)) as u64;
    let p = &mut d.project;
    let nt = p.tracks.len();
    let first = (n(3).max(0.0) as usize).min(nt);
    let which: Vec<usize> = if n(4) <= 0.0 { (0..nt).collect() } else { (first..(first + n(4) as usize).min(nt)).collect() };
    if which.is_empty() {
        return String::from("No tracks to play with feel");
    }
    let end = p.end_beat();
    let mut tracks = aiconv::tracks_in(&p.tracks);
    let tagged = p.meta.iter().any(|(k, v)| k == "sections" && !v.trim().is_empty());
    let secs: Vec<feel::Sec> = if tagged {
        project_sections(p).into_iter().map(|x| feel::Sec { start: x.start, end: x.end, tag: x.tag }).collect()
    } else {
        feel::infer_sections(&tracks, end)
    };
    if !tagged {
        let text = secs.iter().map(|x| alloc::format!("{}:{}:{}", x.start, x.end, x.tag)).collect::<Vec<_>>().join(";");
        p.meta.push(("sections".into(), text));
    }
    let mut h = [0f64; 12];
    for t in p.tracks.iter().filter(|t| t.instrument != "drums" || t.is_audio()) {
        for c in &t.clips {
            if !c.is_audio() {
                for x in &c.midi_notes {
                    h[(x.key % 12) as usize] += x.len.max(0.1);
                }
            }
        }
    }
    let minor = theory::detect_key_hist(&h).0.minor;
    let genre = meta(p, "ai.genre").map(String::from).unwrap_or_else(|| "pop".into());
    let arc = match arc_in.trim().to_lowercase().as_str() {
        "" | "auto" | "music" => String::new(),
        x => feel::arc_from_words(x).map(str::to_string).unwrap_or_else(|| feel::emotion_arc(x)),
    };
    let words: Vec<String> = alloc::vec![s(5); secs.len()];
    let plan = feel::plan_for(&tracks, &secs, &arc, &genre, &words, minor, seed);
    let done = feel::perform(&mut tracks, &which, &secs, &plan, amount);
    aiconv::tracks_out(&tracks, &mut p.tracks);
    let sections: Vec<songgen::Section> = secs.iter().map(|x| songgen::Section { tag: x.tag.clone(), bars: libm::round((x.end - x.start) / 4.0).max(1.0) as u32, energy: 0.5 }).collect();
    let summary = ling_aicore::emotion::summary(&plan, &sections);
    meta_put(p, "feel.arc", plan.arc.clone());
    touch(d);
    alloc::format!(
        "Feel: {}{} over {} sections ({}){}{}",
        plan.arc,
        if arc.is_empty() { " (read from the music)" } else { "" },
        secs.len(),
        summary,
        if done.is_empty() { String::new() } else { alloc::format!("; {}", done.join("; ")) },
        if tagged { String::new() } else { String::from("; sections tagged on the ruler") }
    )
}

// ── daw_song_an_duck ─────────────────────────────────────────────────────────

/// (acapella audio track) -> sentence: after Vocal Chops, the acapella steps aside where the chops play
fn an_duck(d: &mut Daw, t: usize) -> String {
    use ling_aicore::medley_acapella::{plan_vox, vol_lane, SecIn, Vox};
    let p = &mut d.project;
    let mut secs: Vec<(f64, f64, String)> = Vec::new();
    if let Some(text) = meta(p, "sections") {
        for item in text.split(';') {
            let f: Vec<&str> = item.split(':').collect();
            if f.len() >= 3 {
                if let (Ok(x), Ok(y)) = (f[0].parse::<f64>(), f[1].parse::<f64>()) {
                    if y > x {
                        secs.push((x, y, f[2].to_string()));
                    }
                }
            }
        }
    }
    secs.sort_by(|x, y| x.0.total_cmp(&y.0));
    let chop: Vec<f64> = p
        .tracks
        .iter()
        .filter(|tr| tr.name.starts_with("Chops") || tr.name.starts_with("Vocal Chops"))
        .flat_map(|tr| tr.clips.iter().filter(|c| !c.is_audio()).flat_map(|c| c.midi_notes.iter().filter(|n| n.start < c.len).map(|n| c.start + n.start).collect::<Vec<_>>()))
        .collect();
    if chop.is_empty() || secs.is_empty() {
        return String::from("no chops to make room for");
    }
    let sections: Vec<songgen::Section> = secs.iter().map(|x| songgen::Section { tag: x.2.clone(), bars: libm::round((x.1 - x.0) / 4.0).max(1.0) as u32, energy: 0.6 }).collect();
    let emo = ling_aicore::emotion::plan(&sections, "auto", "pop", &[], 0.5, 1);
    let ins: Vec<SecIn> = secs
        .iter()
        .enumerate()
        .map(|(i, x)| SecIn {
            tag: ling_aicore::songanalysis::plan_tag(&x.2).to_string(),
            roll: false,
            feel: emo.feels.get(i).copied().unwrap_or(ling_aicore::emotion::Feel { valence: 0.0, arousal: 0.5, tension: 0.4, vocal: 0.5, breath: 0.3, space: 0.4 }),
        })
        .collect();
    let mut plan = plan_vox(&ins, true);
    for (i, x) in secs.iter().enumerate() {
        if !chop.iter().any(|b| *b >= x.0 && *b < x.1) {
            plan[i] = Vox::Full;
        }
    }
    let Some(tr) = p.tracks.get_mut(t) else { return String::new() };
    let vol = tr.level;
    let spans: Vec<(f64, f64)> = secs.iter().map(|x| (x.0, x.1)).collect();
    let out: Vec<String> = secs.iter().zip(&plan).filter(|(_, v)| !v.sings()).map(|(x, _)| x.2.clone()).collect();
    if out.is_empty() {
        return String::from("the chops play beside the acapella");
    }
    let pts = vol_lane(&spans, &plan, vol, 0.25, &[]);
    tr.auto.retain(|l| l.param != "vol");
    tr.auto.push(super::AutoDoc { param: "vol".into(), points: pts });
    touch(d);
    alloc::format!("the chops replace the acapella in: {} (it is back after them)", out.join(", "))
}

// ── daw_song_build ───────────────────────────────────────────────────────────

/// the project's tempo map: add or replace a change (ling-daw `daw_tempo_add`)
fn tempo_add(p: &mut ProjectDoc, b: f64, v: f64) {
    let (b, v) = (b.max(0.0), v.clamp(20.0, 400.0));
    match p.tempo_map.iter_mut().find(|(pb, _)| libm::fabs(*pb - b) < 1e-6) {
        Some(x) => x.1 = v,
        None => {
            p.tempo_map.push((b, v));
            p.tempo_map.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(core::cmp::Ordering::Equal));
        },
    }
}

/// (plan line, description, lyrics, reference path or "", seed, guide, conform, fit, story, theme, model feel, expression amount,
/// recipes) -> [tracks made, voice track (-1 none), loudness target LUFS, brightness -1..1, summary]
fn build(args: &[u64]) -> u64 {
    use ling_aicore::sounddesign::{self as sd, Phase, Sec};
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let desc = s(1);
    let lyrics = s(2);
    let r = cached_ref(&s(3));
    let base = base_plan(args);
    let mut plan = SongPlan::from_line(&s(0), &base);
    plan.theme = theme_of(&daw().project, &s(9));
    let g = songgen::genre(&plan.genre);
    let has_vocal = !plan.singer.is_empty();
    call(b"daw_set_bpm", &[num(plan.bpm)]);
    call(b"daw_tempo_clear", &[]);
    let tempo_map = songgen::tempo_changes(&plan);
    {
        let d = daw();
        for (beat, bpm) in &tempo_map {
            tempo_add(&mut d.project, *beat, *bpm);
        }
        // daw_key_set: the song's key in the project
        d.project.meta.retain(|(k, _)| k != "song_key");
        d.project.meta.push(("song_key".into(), theory::Key::new(plan.key.tonic % 12, plan.key.minor).name()));
        touch(d);
    }
    let mut starts = Vec::new();
    let mut at = 0.0;
    for x in &plan.sections {
        starts.push(at);
        at += x.bars as f64 * 4.0;
    }
    let arr = songgen::arrange(&plan);
    let mut made = 0usize;
    let mut notes_lifted: Vec<String> = Vec::new();
    let mut tracks: Vec<(usize, String)> = Vec::new();
    for (pi, part) in plan.parts.iter().enumerate() {
        let role = part.role.as_str();
        let (kind, patch) = instrument_choice(g, role, pi, (plan.seed % 3) as usize);
        let t = call_num(b"daw_track_add", &[mk_str(&kind), mk_str(patch.as_deref().unwrap_or(""))]);
        if t < 0.0 {
            continue;
        }
        let t = t as usize;
        made += 1;
        let patch_name = patch.as_deref().map(stem_of).unwrap_or_default();
        call(b"daw_track_set_name", &[num(t as f64), mk_str(&title(role))]);
        // the patch's own effect chain on the new track
        if let Some(text) = patch.as_deref().and_then(crate::vfs::read).map(|b| String::from_utf8_lossy(&b).into_owned()) {
            let d = daw();
            if let Some(tr) = d.project.tracks.get_mut(t) {
                for (name, ps) in patch_fx(&text) {
                    if let Some(mut slot) = super::fx::new_doc(&name.replace('_', " ")) {
                        for (k, v) in ps {
                            let k = k.replace('_', " ");
                            if let Some(p) = slot.params.iter_mut().find(|p| p.0 == k) {
                                if v.is_finite() {
                                    p.1 = v.clamp(0.0, 1.0);
                                }
                            }
                        }
                        tr.effects.push(slot);
                    }
                }
            }
        }
        for (si, sec) in plan.sections.iter().enumerate() {
            if !arr.on[pi][si] {
                continue;
            }
            let notes = songgen::section_notes(&plan, pi, sec, None);
            if notes.is_empty() {
                continue;
            }
            let c = call_num(b"daw_clip_add_midi", &[num(t as f64), num(starts[si]), num(sec.bars as f64 * 4.0)]);
            if c < 0.0 {
                continue;
            }
            call(b"daw_clip_set_notes", &[num(t as f64), num(c), notes_flat(&notes)]);
            call(b"daw_clip_set_name", &[num(t as f64), num(c), mk_str(&sec.tag)]);
            let gest = songgen::note_gestures(&plan, pi, sec, &notes);
            if !gest.is_empty() {
                let d = daw();
                if let Some(cl) = d.project.tracks.get_mut(t).and_then(|tr| tr.clips.get_mut(c as usize)) {
                    for (i, bend) in gest {
                        if let Some(x) = cl.midi_notes.get_mut(i) {
                            x.bend = bend;
                        }
                    }
                }
            }
        }
        if songgen::role_kind(role) == Kind::Bass {
            let d = daw();
            if let Some(tr) = d.project.tracks.get_mut(t) {
                let mut m = aiconv::track_in(tr);
                if ling_aicore::model::lift_low_bass(&mut m, &patch_name) {
                    aiconv::track_out(&m, tr);
                    notes_lifted.push(title(role));
                }
            }
        }
        tracks.push((t, role.to_string()));
    }
    // the singer
    let mut voice_t = -1.0;
    let sec_words = songgen::lyrics_for_sections(&lyrics, &plan.sections);
    let mut emo = ling_aicore::emotion::plan(&plan.sections, &plan.arc, &plan.genre, &sec_words, plan.dials.mood, plan.seed);
    if !s(10).trim().is_empty() {
        ling_aicore::emotion::apply_model(&mut emo, &plan.sections, &s(10));
    }
    if has_vocal {
        let path = find_patch("voice", &plan.singer).or_else(|| find_patch("voice", "aria")).unwrap_or_default();
        let t = call_num(b"daw_track_add", &[mk_str("voice"), mk_str(&path)]);
        if t >= 0.0 {
            made += 1;
            voice_t = t;
            call(b"daw_track_set_name", &[num(t), mk_str(&alloc::format!("Vocal ({})", plan.singer))]);
            let words = songgen::lyrics_for_sections(&lyrics, &plan.sections);
            let range = songgen::singer_range(&plan.singer);
            let mut vplan = plan.clone();
            vplan.parts.push(songgen::Part { role: "voice".into() });
            let vi = vplan.parts.len() - 1;
            for (si, sec) in plan.sections.iter().enumerate() {
                let text = words.get(si).cloned().unwrap_or_default();
                let sing = if lyrics.trim().is_empty() { matches!(sec.tag.as_str(), "chorus" | "drop" | "climax" | "theme") } else { !text.trim().is_empty() };
                if !sing {
                    continue;
                }
                let mut notes = songgen::section_notes(&vplan, vi, sec, Some(range));
                let c = call_num(b"daw_clip_add_midi", &[num(t), num(starts[si]), num(sec.bars as f64 * 4.0)]);
                if c < 0.0 || notes.is_empty() {
                    continue;
                }
                let sung = if text.trim().is_empty() { String::from("oh oh oh oh\nah ah ah ah") } else { text.clone() };
                songgen::fit_line(&mut notes, songgen::syllable_count(&sung).0);
                if let Some(f) = emo.feels.get(si) {
                    for x in notes.iter_mut() {
                        let accent = if x.start.rem_euclid(4.0) < 0.05 { 0.08 * f.vocal } else { 0.0 };
                        x.vel = (x.vel * (0.55 + 0.5 * f.vocal) + accent).clamp(0.15, 1.0);
                    }
                }
                call(b"daw_clip_set_notes", &[num(t), num(c), notes_flat(&notes)]);
                call(b"daw_clip_set_name", &[num(t), num(c), mk_str(&sec.tag)]);
                call(b"daw_lyrf_apply", &[num(t), num(c), mk_str(&sung), mk_str("fit:shape:0:0.3:all:1.0:auto")]);
            }
        }
    }
    // the performance and the room
    if has_vocal && voice_t >= 0.0 {
        let vt = voice_t as usize;
        let d = daw();
        let p = &mut d.project;
        let sung: Vec<(f64, f64)> = p
            .tracks
            .get(vt)
            .map(|tr| tr.clips.iter().filter(|c| !c.is_audio()).flat_map(|c| c.midi_notes.iter().map(|x| (c.start + x.start, c.start + x.start + x.len)).collect::<Vec<_>>()).collect())
            .unwrap_or_default();
        let sec_of = |beat: f64| -> usize { starts.iter().rposition(|x| *x <= beat + 1e-6).unwrap_or(0) };
        if let Some(tr) = p.tracks.get_mut(vt) {
            let names: Vec<String> = tr.params().into_iter().map(|(k, _)| k).collect();
            let lanes: [(&str, fn(&ling_aicore::emotion::Feel) -> f32); 4] = [
                ("breath", |f| 0.12 + 0.45 * f.breath),
                ("vib depth", |f| 0.2 + 0.45 * f.vocal),
                ("bright", |f| (0.35 + 0.4 * f.vocal + 0.1 * f.valence).clamp(0.1, 0.95)),
                ("scoop", |f| (0.1 + 0.3 * f.vocal + if f.valence < -0.2 { 0.1 } else { 0.0 }).min(0.6)),
            ];
            for (pname, fun) in lanes {
                if !names.iter().any(|x| x == pname) {
                    continue;
                }
                let mut pts: Vec<(f64, f32)> = Vec::new();
                for (si, sec) in plan.sections.iter().enumerate() {
                    let Some(f) = emo.feels.get(si) else { continue };
                    let v = fun(f);
                    pts.push((starts[si] + if si == 0 { 0.0 } else { 0.5 }, v));
                    pts.push((starts[si] + sec.bars as f64 * 4.0 - 0.01, v));
                }
                tr.auto.retain(|l| l.param != pname);
                tr.auto.push(super::AutoDoc { param: pname.to_string(), points: pts });
            }
            let amount = if args.len() > 11 { n(11).clamp(0.0, 1.0) as f32 } else { 0.7 };
            if amount > 0.0 {
                let spans: Vec<ling_aicore::expression::Span> = plan
                    .sections
                    .iter()
                    .enumerate()
                    .filter_map(|(si, sec)| emo.feels.get(si).map(|f| ling_aicore::expression::Span { start: starts[si], end: starts[si] + sec.bars as f64 * 4.0, feel: *f }))
                    .collect();
                let mut m = aiconv::track_in(tr);
                let said = ling_aicore::expression::perform_track(&mut m, &spans, plan.bpm, amount, plan.seed);
                aiconv::track_out(&m, tr);
                emo.notes.extend(said);
            }
        }
        let mut answered = 0usize;
        for (ti, role) in &tracks {
            let k = songgen::role_kind(role);
            if matches!(k, Kind::Drums | Kind::Bass) || role == "riser" {
                continue;
            }
            let Some(tr) = p.tracks.get_mut(*ti) else { continue };
            for c in tr.clips.iter_mut() {
                if c.is_audio() {
                    continue;
                }
                let cs = c.start;
                let before = c.midi_notes.len();
                c.midi_notes.retain_mut(|x| {
                    let (a0, a1) = (cs + x.start, cs + x.start + x.len);
                    let over: f64 = sung.iter().map(|(b0, b1)| (a1.min(*b1) - a0.max(*b0)).max(0.0)).sum();
                    if over <= 0.0 {
                        return true;
                    }
                    let f = emo.feels.get(sec_of(a0)).copied();
                    let space = f.map(|f| f.space).unwrap_or(0.4);
                    if k == Kind::Melody && space > 0.6 && over > 0.5 * x.len {
                        return false;
                    }
                    x.vel = (x.vel * (1.0 - 0.35 * space)).max(0.1);
                    true
                });
                answered += before - c.midi_notes.len();
            }
        }
        if answered > 0 {
            emo.notes.push(alloc::format!("the lead answers the voice ({answered} notes moved out of its way)"));
        }
    }
    // section tags on the ruler (daw_arr_tags_set), the genre
    {
        let d = daw();
        let tags: Vec<String> = plan.sections.iter().zip(&starts).map(|(x, st)| alloc::format!("{}:{}:{}", st, st + x.bars as f64 * 4.0, x.tag)).collect();
        meta_put(&mut d.project, "sections", tags.join(";"));
        meta_put(&mut d.project, "ai.genre", plan.genre.clone());
    }
    // automation: the filter through the builds, the riser's swell and width, club pads pump
    {
        let d = daw();
        for (t, role) in &tracks {
            let k = songgen::role_kind(role);
            if k == Kind::Drums {
                continue;
            }
            let Some(tr) = d.project.tracks.get_mut(*t) else { continue };
            let params = if tr.is_audio() { Vec::new() } else { tr.params() };
            let names: Vec<&str> = params.iter().map(|(k, _)| k.as_str()).collect();
            if let Some(cut) = ling_aicore::flp_import::map_param("filter cutoff", &names).filter(|p| p != "vol" && p != "pan") {
                let cur = params.iter().find(|(k, _)| *k == cut).map(|(_, v)| *v).unwrap_or(0.7);
                let open = cur.max(0.55);
                let mut pts: Vec<(f64, f32)> = Vec::new();
                for (si, (sec, st)) in plan.sections.iter().zip(&starts).enumerate() {
                    let end = st + sec.bars as f64 * 4.0;
                    let pad_led = songgen::movement_of(&plan, si).map(|m| m.texture == "pads").unwrap_or(false);
                    let (a0, a1) = match sec.tag.as_str() {
                        t if songgen::is_build_tag(t) => (open * 0.3, open),
                        "intro" | "break" => (open * 0.55, open * 0.55),
                        "outro" => (open, open * 0.3),
                        _ if pad_led => (open * 0.6, open * 0.6),
                        _ => (open, open),
                    };
                    pts.push((*st, a0));
                    if songgen::is_build_tag(&sec.tag) {
                        let gap = songgen::gap_after(&plan, si);
                        let span = end - st - gap;
                        pts.push((st + span * 0.5, a0 + (a1 - a0) * 0.22));
                        pts.push((st + span * 0.8, a0 + (a1 - a0) * 0.55));
                        pts.push((st + span - 0.01, a1));
                        if gap > 0.0 {
                            pts.push((st + span, a1 * 0.5));
                        }
                    }
                    pts.push((end - 0.01, a1));
                }
                tr.auto.retain(|l| l.param != cut);
                tr.auto.push(super::AutoDoc { param: cut.clone(), points: pts });
            }
            if role == "riser" {
                let v = (tr.level / 1.5).clamp(0.0, 1.0);
                let mut pts: Vec<(f64, f32)> = alloc::vec![(0.0, v)];
                for (si, (sec, st)) in plan.sections.iter().zip(&starts).enumerate() {
                    let end = st + sec.bars as f64 * 4.0;
                    if songgen::is_build_tag(&sec.tag) {
                        let span = end - st - songgen::gap_after(&plan, si);
                        pts.push((*st, v * 0.2));
                        pts.push((st + span * 0.6, v * 0.5));
                        pts.push((st + span - 0.01, v));
                        pts.push((end - 0.01, 0.0));
                        if plan.sections.get(si + 1).map(|x| x.bars >= 2).unwrap_or(false) {
                            pts.push((end, v));
                            pts.push((end + 7.0, v * 0.1));
                        }
                    }
                }
                if pts.len() > 1 {
                    tr.auto.retain(|l| l.param != "vol");
                    tr.auto.push(super::AutoDoc { param: "vol".into(), points: pts });
                }
                let builds: Vec<(f64, f64)> = plan.sections.iter().zip(&starts).filter(|(sec, _)| songgen::is_build_tag(&sec.tag)).map(|(sec, st)| (*st, st + sec.bars as f64 * 4.0)).collect();
                let mut m = aiconv::track_in(tr);
                if ling_aicore::fxctx::riser_narrowing(&mut m, &builds, SR as f32).is_some() {
                    aiconv::track_out(&m, tr);
                }
            }
            if g.form == Form::Club && matches!(k, Kind::Pad | Kind::Chords) && role != "riser" {
                let v = (tr.level / 1.5).clamp(0.0, 1.0);
                let mut pts: Vec<(f64, f32)> = alloc::vec![(0.0, v)];
                for (sec, st) in plan.sections.iter().zip(&starts) {
                    if sec.tag != "drop" {
                        continue;
                    }
                    let mut b = *st;
                    let end = st + sec.bars as f64 * 4.0;
                    while b < end - 0.01 {
                        pts.push((b, v * 0.35));
                        pts.push((b + 0.45, v));
                        b += 1.0;
                    }
                    pts.push((end, v));
                }
                if pts.len() > 1 {
                    tr.auto.retain(|l| l.param != "vol");
                    tr.auto.push(super::AutoDoc { param: "vol".into(), points: pts });
                }
            }
        }
    }
    // the noise sweeps into every drop (Ling Cinema's noise riser)
    let sweeps = songgen::sweeps(&plan);
    if !sweeps.is_empty() {
        let t = call_num(b"daw_track_add", &[mk_str("cinema"), mk_str("")]);
        if t >= 0.0 {
            made += 1;
            call(b"daw_track_set_name", &[num(t), mk_str("Noise Sweep")]);
            for (st, len) in &sweeps {
                let c = call_num(b"daw_clip_add_midi", &[num(t), num(*st), num(*len)]);
                if c < 0.0 {
                    continue;
                }
                call(b"daw_clip_set_notes", &[num(t), num(c), list_from(alloc::vec![num(0.0), num(*len), num(72.0), num(0.9), num(0.0), num(0.5), num(0.5)])]);
                call(b"daw_clip_set_name", &[num(t), num(c), mk_str("sweep")]);
            }
            call(b"daw_inst_preset", &[num(t), mk_str("White Noise Riser")]);
            let d = daw();
            if let Some(tr) = d.project.tracks.get_mut(t as usize) {
                tr.set_param("release", 0.05);
                let v = (tr.level / 1.5).clamp(0.0, 1.0);
                let mut vol: Vec<(f64, f32)> = alloc::vec![(0.0, 0.0)];
                for (st, len) in &sweeps {
                    let end = st + len;
                    vol.extend([(*st, v * 0.6), (st + len * 0.6, v * 0.8), (end - 0.02, v), (end, 0.0)]);
                }
                tr.auto.retain(|l| l.param != "vol");
                tr.auto.push(super::AutoDoc { param: "vol".into(), points: vol });
            }
        }
    }
    // impacts, downlifters, ambience, braams: one Ling Cinema track each
    let cues = songgen::cinema_cues(&plan);
    for (what, name) in [("impact", "Impact"), ("downlifter", "Downlifter"), ("ambience", "Ambience"), ("braam", "Braam")] {
        let mine: Vec<&songgen::Cue> = cues.iter().filter(|c| c.what == what).collect();
        if mine.is_empty() {
            continue;
        }
        let t = call_num(b"daw_track_add", &[mk_str("cinema"), mk_str("")]);
        if t < 0.0 {
            continue;
        }
        made += 1;
        call(b"daw_track_set_name", &[num(t), mk_str(name)]);
        for cue in &mine {
            let c = call_num(b"daw_clip_add_midi", &[num(t), num(cue.start), num(cue.len)]);
            if c < 0.0 {
                continue;
            }
            call(b"daw_clip_set_notes", &[num(t), num(c), list_from(alloc::vec![num(0.0), num(cue.len), num(cue.key as f64), num(cue.vel as f64), num(0.0), num(0.5), num(0.5)])]);
            call(b"daw_clip_set_name", &[num(t), num(c), mk_str(what)]);
        }
        call(b"daw_inst_preset", &[num(t), mk_str(songgen::cue_preset(what, &plan.genre))]);
        let d = daw();
        if let Some(tr) = d.project.tracks.get_mut(t as usize) {
            tr.level *= if what == "ambience" { 0.55 } else { 0.8 };
        }
    }
    // sound design: every part's chain, its movement through the form, the Growl skin in the drops
    let recipes_asked = args.len() > 12 && n(12) > 0.5;
    let mut designed: Vec<String> = Vec::new();
    let mut skinned: Vec<usize> = Vec::new();
    if plan.dials.design > 0.04 {
        let secs: Vec<Sec> = plan.sections.iter().zip(&starts).map(|(x, st)| Sec { tag: x.tag.clone(), start: *st, end: st + x.bars as f64 * 4.0 }).collect();
        let ldesc = desc.to_lowercase();
        let d = daw();
        for (t, role) in &tracks {
            let skin = {
                let Some(tr) = d.project.tracks.get_mut(*t) else { continue };
                let has: Vec<String> = tr.effects.iter().map(|e| e.name.clone()).collect();
                let kind = if tr.is_audio() { String::new() } else { tr.instrument.clone() };
                let pd = sd::design_at(&plan.genre, &ldesc, role, songgen::role_kind(role), &kind, plan.dials.design, plan.key.tonic, &secs, &has, plan.bpm);
                if pd.chain.is_empty() && pd.skin.is_none() {
                    continue;
                }
                let mut m = aiconv::track_in(tr);
                apply_design(&mut m, &pd);
                sd::apply_inst(&mut m, &pd);
                aiconv::track_out(&m, tr);
                designed.push(sd::describe(&title(role), &pd));
                pd.skin
            };
            if let Some(style) = skin {
                skinned.push(*t);
                for (k, x) in secs.iter().enumerate().filter(|(_, x)| sd::phase(&x.tag) == Phase::Drop) {
                    let _ = super::artic_api::skin_track(&mut d.project, *t, x.start, x.end, style, (0.5 + 0.4 * plan.dials.design) as f32, 0.4, plan.seed.wrapping_add(k as u64 * 977 + *t as u64));
                }
            }
        }
    }
    // articulation on the bass and the lead (the Articulate port)
    for (t, role) in &tracks {
        let k = songgen::role_kind(role);
        if !matches!(k, Kind::Bass | Kind::Melody) {
            continue;
        }
        let prompt = if role.contains("wobble") || role.contains("growl") { alloc::format!("{desc} wobble on the drops") } else { desc.clone() };
        let chunks = call_num(b"daw_artic_begin", &[mk_str("song"), num(*t as f64), num(2.0), num(plan.seed as f64), num(0.55), mk_str(&prompt)]);
        let mut ci = 0.0;
        while ci < chunks {
            call(b"daw_artic_apply", &[num(ci), mk_str("")]);
            ci += 1.0;
        }
        call(b"daw_artic_end", &[]);
        if k == Kind::Bass {
            let d = daw();
            if let Some(tr) = d.project.tracks.get_mut(*t) {
                tr.auto.retain(|l| l.param != "pan");
                tr.pan = 0.0;
            }
        }
    }
    // expression: glide, delayed vibrato, arpeggiators off, in-key tuning
    let mut expressed: Vec<String> = Vec::new();
    {
        let d = daw();
        for (t, role) in &tracks {
            let mut x = sd::expression(&plan.genre, role, songgen::role_kind(role), plan.bpm);
            x.keep_pitch_lanes = skinned.contains(t);
            if let Some(tr) = d.project.tracks.get_mut(*t) {
                let mut m = aiconv::track_in(tr);
                let said = sd::apply_expression(&mut m, &x);
                aiconv::track_out(&m, tr);
                if !said.is_empty() {
                    expressed.push(alloc::format!("{}: {said}", title(role)));
                }
            }
        }
    }
    let d = daw();
    touch(d);
    let bright = r.as_ref().map(|r| ((r.bright - 0.16) * 5.0).clamp(-1.0, 1.0)).unwrap_or(0.0);
    let mut left_out: Vec<&str> = alloc::vec!["tune check", "Ling Nova presets"];
    if recipes_asked {
        left_out.push("sound recipes");
    }
    let summary = alloc::format!(
        "{} at {:.0} bpm in {}: {} bars, {} tracks{}{}",
        plan.genre,
        plan.bpm,
        plan.key.name(),
        plan.bars(),
        made,
        if has_vocal { alloc::format!(", sung by {}", plan.singer) } else { String::new() },
        if notes_lifted.is_empty() { String::new() } else { alloc::format!(". Bass up an octave: {}", notes_lifted.join(", ")) }
    ) + &{
        let mv = songgen::movements(&plan);
        if mv.len() > 1 {
            alloc::format!(". Movements: {} ({} tempo changes)", mv.iter().map(|m| alloc::format!("{} {:.0} bpm", m.name, m.bpm)).collect::<Vec<_>>().join(" > "), tempo_map.len())
        } else {
            String::new()
        }
    } + &alloc::format!(". Feel: {}", ling_aicore::emotion::summary(&emo, &plan.sections))
        + &if designed.is_empty() { String::new() } else { alloc::format!(". Sound design: {}", designed.join("; ")) }
        + &if sweeps.is_empty() { String::new() } else { alloc::format!(". {} noise sweep(s) into the drops", sweeps.len()) }
        + &if expressed.is_empty() { String::new() } else { alloc::format!(". Expression: {}", expressed.join("; ")) }
        + &alloc::format!(". Not on LingOS yet: {}", left_out.join(", "));
    d.status = alloc::format!("AI song: {summary}");
    list_from(alloc::vec![num(made as f64), num(voice_t), num(g.lufs), num(bright), mk_str(&summary)])
}

// ── daw_arrx_run: the arranger's tools (ling-daw api/arrange_api.rs) ─────────

/// the project as ling-daw's model project (tracks, tempo, tags, master lanes)
fn project_in(p: &ProjectDoc) -> ling_aicore::model::Project {
    ling_aicore::model::Project {
        bpm: p.tempo_bpm,
        tempo_map: p.tempo_map.clone(),
        tracks: aiconv::tracks_in(&p.tracks),
        meta: p.meta.clone(),
        master_auto: p.master_auto.iter().map(|a| AutoLane { param: a.param.clone(), points: a.points.clone() }).collect(),
    }
}

fn project_out(m: &ling_aicore::model::Project, p: &mut ProjectDoc) {
    p.tempo_bpm = m.bpm;
    p.tempo_map = m.tempo_map.clone();
    p.meta = m.meta.clone();
    p.master_auto = m.master_auto.iter().map(|a| super::AutoDoc { param: a.param.clone(), points: a.points.clone() }).collect();
    aiconv::tracks_out(&m.tracks, &mut p.tracks);
}

/// (tool, request, selected track or -1, clip track or -1, clip or -1, seed) -> a sentence for the agent's log
fn arrx_run(args: &[u64]) -> u64 {
    use ling_aicore::api_arrange_api::*;
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).filter(|x| x.is_finite()).unwrap_or(0.0);
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let tool = s(0);
    let req = s(1);
    let sel_t = n(2) as i64;
    let (clip_t, clip_c) = (n(3) as i64, n(4) as i64);
    let seed = n(5);
    let w = words_of(&req);
    if tool == "synth" || tool == "layer" {
        let t = {
            let m = project_in(&daw().project);
            let sel = if clip_t >= 0 { clip_t } else { sel_t };
            track_by_words(&m, if tool == "layer" { "" } else { &req }, sel)
        };
        let Some(t) = t else { return mk_str("Select a track first (click its name).") };
        if tool == "synth" {
            return mk_str(&arrx_synth(t, &req));
        }
        let c = if clip_t == t as i64 { clip_c } else { -1 };
        return mk_str(&match arrx_layer(t, c as f64, &req) {
            Ok((nt, total, label)) => {
                if label == "choir" {
                    redesign(&[num(nt as f64), mk_str(""), mk_str("warm choir pad"), mk_str(&req), num(0.6), num(seed), mk_str(""), num(0.0)]);
                }
                alloc::format!("Layered {label} on a new track ({total} notes), under the same melody.")
            },
            Err(m) => m,
        });
    }
    let d = daw();
    let sel = if clip_t >= 0 && clip_c >= 0 {
        d.project.tracks.get(clip_t as usize).and_then(|t| t.clips.get(clip_c as usize)).map(|c| (c.start, c.end())).unwrap_or((0.0, 0.0))
    } else {
        (0.0, 0.0)
    };
    let mut pm = project_in(&d.project);
    let section = |p: &ling_aicore::model::Project, r: &str, def: Option<&str>| find_section(p, r, sel, def);
    let need = "Name a section that is tagged on the ruler (the second verse, the chorus, bars 9 to 16) or select its clip.";
    let p = &mut pm;
    let msg: Result<String, String> = (|| -> Result<String, String> {
        match tool.as_str() {
            "repeat_section" => {
                let sec = section(p, &req, None).ok_or(need)?;
                let times = if word_count(&w, &["twice"]) { 2 } else if let Some(k) = num_in(&w, &["times", "x", "more"]) { k as usize } else { 1 };
                repeat_section(p, sec.s, sec.e, times)?;
                Ok(alloc::format!("Repeated the {} ({} bars) {} time(s); everything after it moved down, automation and tags with it.", sec.name, (sec.e - sec.s) / 4.0, times))
            },
            "remove_section" => {
                let sec = section(p, &req, None).ok_or(need)?;
                remove_range(p, sec.s, sec.e);
                Ok(alloc::format!("Removed the {} ({} bars) and closed the gap.", sec.name, (sec.e - sec.s) / 4.0))
            },
            "swap_sections" | "move_section" => {
                let lw = req.to_ascii_lowercase();
                let seps = [" before ", " after ", " with ", " and ", " <-> ", " to "];
                let (i, sep) = seps.iter().filter_map(|x| lw.find(x).map(|i| (i, *x))).min_by_key(|x| x.0).ok_or("Say which two sections: swap the verse and the chorus, move the chorus before the verse.")?;
                let (left, right) = (&req[..i], &req[i + sep.len()..]);
                let a_ = section(p, left, None).ok_or(need)?;
                let fam = left.to_lowercase().split_whitespace().rev().find_map(|x| tag_family(x.trim_matches(|c: char| !c.is_alphanumeric()))).map(|x| x.to_string());
                let b_ = section(p, right, fam.as_deref()).ok_or(need)?;
                if tool == "swap_sections" || sep == " and " || sep == " with " {
                    swap_sections(p, (a_.s, a_.e), (b_.s, b_.e))?;
                    Ok(alloc::format!("Swapped the {} and the {}.", a_.name, b_.name))
                } else {
                    let to = if sep == " after " { b_.e } else { b_.s };
                    move_section(p, a_.s, a_.e, to)?;
                    Ok(alloc::format!("Moved the {} {} the {}.", a_.name, if sep == " after " { "after" } else { "before" }, b_.name))
                }
            },
            "resize_section" => {
                let sec = section(p, &req, None).ok_or(need)?;
                let len = sec.e - sec.s;
                let k = num_in(&w, &["bars", "bar"]).ok_or("Say how many bars: extend the intro by 4 bars, shorten the verse to 8 bars.")?;
                let shorter = word_count(&w, &["shorten", "shorter", "trim", "cut", "reduce"]);
                let by = word_count(&w, &["by"]);
                let target = if by { len + if shorter { -k * 4.0 } else { k * 4.0 } } else { k * 4.0 };
                let end = resize_section(p, sec.s, sec.e, target)?;
                Ok(alloc::format!("The {} is now {} bars (ends at bar {}); the material loops to fill, or the tail is cut.", sec.name, libm::round(target / 4.0), libm::round(end / 4.0) + 1.0))
            },
            "add_build" => {
                let bars = num_in(&w, &["bar", "bars"]).unwrap_or(8.0);
                let tags = read_tags(p);
                let target = match section(p, &req, None) {
                    Some(x) => x,
                    None => tags.iter().find(|t| t.s >= 4.0 && (family_matches("drop", &t.name) || family_matches("chorus", &t.name))).cloned().or_else(|| tags.get(1).cloned()).ok_or(need)?,
                };
                let (b0, b1) = insert_build(p, target.s, bars)?;
                Ok(alloc::format!(
                    "Inserted a {}-bar build before the {}: bars {}-{}, the material thinned (bass and kicks out for the first half), a snare roll, rising velocities and filters.",
                    libm::round((b1 - b0) / 4.0),
                    target.name,
                    (b0 / 4.0) as i64 + 1,
                    (b1 / 4.0) as i64
                ))
            },
            "add_breakdown" => {
                let named = w.iter().filter_map(|x| tag_family(x)).any(|f| f != "breakdown" && f != "drop" && f != "build");
                let sec = if named || bars_range(&w).is_some() || w.iter().any(|x| x == "this" || x == "selected") { section(p, &req, None) } else { None };
                let (s0, e0) = match sec {
                    Some(sec) => (sec.s, sec.e),
                    None => {
                        let tags = read_tags(p);
                        let t = tags.iter().find(|t| t.s >= 4.0 && (family_matches("drop", &t.name) || family_matches("chorus", &t.name))).cloned().ok_or(need)?;
                        let (src_s, dl) = ((t.s - 32.0).max(0.0), 32.0f64.min(t.s));
                        insert_copy(p, src_s, t.s, t.s, dl, false);
                        (t.s, t.s + dl)
                    },
                };
                let outv = breakdown(p, s0, e0)?;
                Ok(alloc::format!("Breakdown at bars {}-{}: {}.", (s0 / 4.0) as i64 + 1, (e0 / 4.0) as i64, if outv.is_empty() { String::from("nothing to take out") } else { alloc::format!("out: {}", outv.join(", ")) }))
            },
            "section_tempo" => {
                let sec = section(p, &req, None);
                let from_bar = w.iter().position(|x| x == "bar" || x == "bars").and_then(|i| w.get(i + 1)).and_then(|x| x.parse::<f64>().ok());
                let from_beat = w.iter().position(|x| x == "beat").and_then(|i| w.get(i + 1)).and_then(|x| x.parse::<f64>().ok());
                let (s0, e0) = if w.contains(&String::from("from")) && (from_bar.is_some() || from_beat.is_some()) {
                    (from_bar.map(|b| (b - 1.0).max(0.0) * 4.0).or(from_beat).unwrap_or(0.0), -1.0)
                } else if let Some(sec) = &sec {
                    (sec.s, sec.e)
                } else {
                    return Err("Say where: set the bridge to 90 bpm, from bar 17 go to 150 bpm.".into());
                };
                let here = p.bpm_at(s0);
                let bpm = if let Some(v) = num_in(&w, &["bpm"]).filter(|v| (20.0..=400.0).contains(v)) {
                    v
                } else if let Some(pc) = num_in(&w, &["%", "percent"]).or_else(|| w.iter().find(|x| x.ends_with('%')).and_then(|x| x.trim_end_matches('%').parse().ok())) {
                    let slower = word_count(&w, &["slower", "slow", "down", "decrease"]);
                    here * (1.0 + if slower { -pc } else { pc } / 100.0)
                } else if word_count(&w, &["half"]) {
                    here / 2.0
                } else if word_count(&w, &["double", "twice"]) {
                    here * 2.0
                } else {
                    return Err("Say the tempo: 90 bpm, or 10% slower.".into());
                };
                set_tempo(p, s0, e0, bpm);
                Ok(alloc::format!(
                    "Tempo {} bpm from bar {}{}.",
                    libm::round(bpm),
                    (s0 / 4.0) as i64 + 1,
                    if e0 > s0 { alloc::format!(" to bar {}, then back to {} bpm", (e0 / 4.0) as i64, libm::round(here)) } else { String::new() }
                ))
            },
            "drum_feel" => {
                let (s0, e0) = match section(p, &req, None) {
                    Some(sec) => (sec.s, sec.e),
                    None => (0.0, song_end(p)),
                };
                let double = w.iter().any(|x| x == "double" || x == "doubletime" || x == "double-time");
                let k = drum_feel(p, s0, e0, if double { 1 } else { 0 });
                Ok(alloc::format!("{} drums at bars {}-{}: {} notes changed.", if double { "Double-time" } else { "Half-time" }, (s0 / 4.0) as i64 + 1, libm::ceil(e0 / 4.0) as i64, k))
            },
            "part" => {
                let ti = track_by_words(p, &req, sel_t).ok_or("Which part? Name it (the bass, the drums, the lead) or select its track.")?;
                let sec = section(p, &req, None).ok_or(need)?;
                let mode = if word_count(&w, &["solo", "only", "alone"]) {
                    2
                } else if word_count(&w, &["back", "unmute", "restore", "bring", "return"]) && !word_count(&w, &["out"]) {
                    1
                } else {
                    0
                };
                part_in_section(p, ti, sec.s, sec.e, mode)?;
                let name = p.tracks[ti].name.clone();
                Ok(match mode {
                    0 => alloc::format!("Took {name} out of the {} (a volume lane; delete it to undo, or Ctrl+Z).", sec.name),
                    1 => alloc::format!("{name} is back in the {}.", sec.name),
                    _ => alloc::format!("{name} stands alone in the {}: the other parts are ducked.", sec.name),
                })
            },
            "shape" => {
                let ti = track_by_words(p, &req, sel_t).ok_or("Select a track first (click its name).")?;
                let (s0, e0) = match section(p, &req, None) {
                    Some(sec) => (sec.s, sec.e),
                    None => (0.0, song_end(p)),
                };
                let done = auto_words(&mut p.tracks[ti], &req, s0, e0);
                let name = p.tracks[ti].name.clone();
                if done.is_empty() {
                    Err(alloc::format!("Nothing to draw on {name} from that (try: filter sweep up over the build, volume swell, pump, fade out, open the filter in the drop)."))
                } else {
                    Ok(alloc::format!("{name}, bars {}-{}: {}.", (s0 / 4.0) as i64 + 1, libm::ceil(e0 / 4.0) as i64, done.join(", ")))
                }
            },
            "gesture" => {
                let Some(kind) = ling_aicore::redesign::gesture_request(&req) else {
                    return Err("Name the pitch gesture: scoop, slide / glide, fall, dive or pitch riser.".into());
                };
                let sel = if clip_t >= 0 { clip_t } else { sel_t };
                let ti = track_by_words(p, &req, sel).ok_or("Select a track first (click its name).")?;
                let (s0, e0) = match section(p, &req, None) {
                    Some(sec) => (sec.s, sec.e),
                    None => (0.0, f64::MAX),
                };
                let depth = num_in(&w, &["semitones", "semitone", "st"]).unwrap_or(0.0) as f32;
                let mut k = 0;
                for c in p.tracks[ti].clips.iter_mut() {
                    if c.end() <= s0 || c.start >= e0 {
                        continue;
                    }
                    unloop(c);
                    let (cs, cl) = (c.start, c.len);
                    if let ling_aicore::model::ClipData::Midi(notes) = &mut c.data {
                        k += ling_aicore::gesture::write_kind(notes, kind, (s0 - cs).max(0.0), (e0 - cs).min(cl), depth);
                    }
                }
                let name = p.tracks[ti].name.clone();
                let what = match kind {
                    "scoop" => "scoops into the chords",
                    "slide" => "slides into the next notes",
                    "fall" => "falls at the phrase ends",
                    "dive" => "dives",
                    _ => "pitch risers",
                };
                if k == 0 {
                    Err(alloc::format!("No notes of {name} fit {what} there (scoops need chord entries or long notes, slides a legato line)."))
                } else {
                    Ok(alloc::format!("{name}: {what} on {k} notes (piano roll: Pitch lane to edit, right-click a note to clear)."))
                }
            },
            other => Err(alloc::format!("I do not know how to {other} yet.")),
        }
    })();
    match msg {
        Ok(m) => {
            project_out(&pm, &mut d.project);
            touch(d);
            mk_str(&m)
        },
        Err(m) => mk_str(&m),
    }
}

/// ling-daw `daw_arrx_synth`: (track, words) -> a sentence (the patch's knobs moved by the parameter words, else the sound words)
fn arrx_synth(t: usize, req: &str) -> String {
    use ling_aicore::redesign;
    let d = daw();
    let Some(tr) = d.project.tracks.get_mut(t) else { return String::new() };
    let tn = tr.name.clone();
    if tr.is_audio() {
        return String::from("This track has no instrument");
    }
    let params = tr.params();
    let pw = redesign::param_words(req);
    let mut said: Vec<String> = pw.iter().map(|m| alloc::format!("{} {}", if m.1 > 0.0 { "more" } else { "less" }, m.2)).collect();
    let mut changes = redesign::apply_param_words(&params, &pw, req, 1.0);
    if changes.is_empty() {
        let (mv, words) = redesign::moves(req);
        if !mv.is_empty() {
            said = words.iter().map(|w| w.to_string()).collect();
            changes = redesign::tweak(&params, &mv, 1.0);
        }
    }
    if changes.is_empty() {
        return alloc::format!("{tn}: nothing to change (try longer release, shorter decay, more drive, wider, brighter ...). Pitch parameters (vibrato, glide, detune, bend) only move when you ask for pitch.");
    }
    for (k, v) in &changes {
        tr.set_param(k, *v);
    }
    touch(d);
    alloc::format!("{tn}: {} ({} parameters)", said.join(", "), changes.len())
}

/// ling-daw `daw_arrx_layer`: (track, clip or -1 for every MIDI clip, kind) -> (the new track, notes, the layer's name)
fn arrx_layer(t: usize, c: f64, kind: &str) -> Result<(usize, usize, &'static str), String> {
    let clips: Vec<(f64, f64, String, Vec<ling_aicore::model::Note>)> = {
        let d = daw();
        let Some(tr) = d.project.tracks.get(t) else { return Err("there are no notes to layer".into()) };
        tr.clips
            .iter()
            .enumerate()
            .filter(|(i, _)| c < 0.0 || *i == c as usize)
            .filter(|(_, cl)| !cl.is_audio() && !cl.midi_notes.is_empty())
            .map(|(_, cl)| (cl.start, cl.len, cl.name.clone(), cl.midi_notes.iter().map(aiconv::note_in).collect()))
            .collect()
    };
    if clips.is_empty() {
        return Err("there are no notes to layer".into());
    }
    let nt = call_num(b"daw_track_dup", &[num(t as f64), num(0.0)]);
    if nt < 0.0 {
        return Err("could not add a track".into());
    }
    let nt = nt as usize;
    let mut label = "thirds";
    let mut total = 0;
    let d = daw();
    for (start, len, name, src) in clips {
        let (notes, l) = ling_aicore::api_arrange_api::layer_notes(&src, kind, len);
        label = l;
        total += notes.len();
        if let Some(tr) = d.project.tracks.get_mut(nt) {
            tr.clips.push(super::ClipDoc { name, start, len, midi_notes: notes.iter().map(aiconv::note_out).collect(), ..super::ClipDoc::default() });
        }
    }
    if let Some(tr) = d.project.tracks.get_mut(nt) {
        let base = String::from(tr.name.split(" copy").next().unwrap_or("Track"));
        tr.name = alloc::format!("{base} {label}");
    }
    touch(d);
    Ok((nt, total, label))
}
