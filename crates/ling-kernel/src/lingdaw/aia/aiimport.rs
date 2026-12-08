//! Helpers for asking a language model (the kernel's Qwen, `drivers/llm.rs`) to choose the instrumentation of an imported MIDI
//! file -- ling-daw ai_import.rs on LingOS, with the pieces of the desktop engine it stands on (polyphony.rs's measure, soundcat.rs's
//! catalogue / kits / pair check / palette, novagen.rs's Nova picker, recipes.rs's ranking, compose.rs's Rng, emotion.rs's lyric
//! lean), no_std + alloc + libm, line for line where they are code.
//!
//! A small, fast model cannot be trusted to pick one of two hundred patch names, so it is asked something much easier: name the
//! musical *role* of every part ("warm pad", "wobble bass", ...) from a short fixed list. A table maps each role to real patches,
//! the parser accepts slightly broken answers, and any part the model misses or garbles gets a guess from its name and register
//! instead. The result always covers every part with a valid plugin and patch.
//!
//! What the desktop measures or reads from files at run time is data here (`assets/lingdaw/aiimport.z`, written by the host tool
//! `aia-parity/src/bin/gen.rs` from the bundled LingStationX folder with ling-daw's own functions): the catalogue of every sound
//! (soundcat::catalogue), the recipes' selection fields, the Nova presets' usage notes and voices, the (role, patch) pairs
//! soundcat::pair_ok refuses (the desktop plays every patch through its synths to find them out of tune or clashing), the patch
//! files the role tables name (song_find_patch), each pick's voice (pick_mono) and the palette text the model reads per genre.
//! The kernel cannot play patches through the real synths, so this is the only way to the same choices; the user's own presets
//! (instruments/User made on LingOS after the image was built) are not in it.
#![allow(dead_code, unreachable_patterns)]
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

const NOTE: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

fn note_name(k: u8) -> String {
    format!("{}{}", NOTE[(k % 12) as usize], (k as i32 / 12) - 1)
}

// ── an imported file (midi_import.rs's ImportedMidi: the fields the picker reads) ─────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct Note {
    pub start: f64,
    pub len: f64,
    pub key: u8,
    pub vel: f32,
}
impl Note {
    pub fn new(start: f64, len: f64, key: u8, vel: f32) -> Note {
        Note { start, len, key, vel }
    }
}

#[derive(Clone, Debug)]
pub struct ImportedTrack {
    pub name: String,
    /// the FL Studio plugin that played it ("" for a MIDI file)
    pub plugin: String,
    /// None = drums (channel 10)
    pub program: Option<u8>,
    pub notes: Vec<Note>,
    /// audio sample placements (an FL Studio audio clip part); none in a MIDI file
    pub samples: usize,
    /// a tracker module part with its own sample(s)
    pub sampler: bool,
    pub percussive: bool,
}

pub struct ImportedMidi {
    pub tracks: Vec<ImportedTrack>,
    pub bpm: Option<f64>,
    pub length_beats: f64,
}

pub const GM_NAMES: [&str; 128] = [
    "Acoustic Grand Piano", "Bright Acoustic Piano", "Electric Grand Piano", "Honky-tonk Piano", "Electric Piano 1", "Electric Piano 2", "Harpsichord", "Clavinet",
    "Celesta", "Glockenspiel", "Music Box", "Vibraphone", "Marimba", "Xylophone", "Tubular Bells", "Dulcimer",
    "Drawbar Organ", "Percussive Organ", "Rock Organ", "Church Organ", "Reed Organ", "Accordion", "Harmonica", "Tango Accordion",
    "Nylon Guitar", "Steel Guitar", "Jazz Guitar", "Clean Guitar", "Muted Guitar", "Overdriven Guitar", "Distortion Guitar", "Guitar Harmonics",
    "Acoustic Bass", "Finger Bass", "Pick Bass", "Fretless Bass", "Slap Bass 1", "Slap Bass 2", "Synth Bass 1", "Synth Bass 2",
    "Violin", "Viola", "Cello", "Contrabass", "Tremolo Strings", "Pizzicato Strings", "Orchestral Harp", "Timpani",
    "String Ensemble 1", "String Ensemble 2", "Synth Strings 1", "Synth Strings 2", "Choir Aahs", "Voice Oohs", "Synth Voice", "Orchestra Hit",
    "Trumpet", "Trombone", "Tuba", "Muted Trumpet", "French Horn", "Brass Section", "Synth Brass 1", "Synth Brass 2",
    "Soprano Sax", "Alto Sax", "Tenor Sax", "Baritone Sax", "Oboe", "English Horn", "Bassoon", "Clarinet",
    "Piccolo", "Flute", "Recorder", "Pan Flute", "Blown Bottle", "Shakuhachi", "Whistle", "Ocarina",
    "Square Lead", "Saw Lead", "Calliope Lead", "Chiff Lead", "Charang Lead", "Voice Lead", "Fifths Lead", "Bass + Lead",
    "New Age Pad", "Warm Pad", "Polysynth Pad", "Choir Pad", "Bowed Pad", "Metallic Pad", "Halo Pad", "Sweep Pad",
    "Rain FX", "Soundtrack FX", "Crystal FX", "Atmosphere FX", "Brightness FX", "Goblins FX", "Echoes FX", "Sci-Fi FX",
    "Sitar", "Banjo", "Shamisen", "Koto", "Kalimba", "Bagpipe", "Fiddle", "Shanai",
    "Tinkle Bell", "Agogo", "Steel Drums", "Woodblock", "Taiko Drum", "Melodic Tom", "Synth Drum", "Reverse Cymbal",
    "Guitar Fret Noise", "Breath Noise", "Seashore", "Bird Tweet", "Telephone Ring", "Helicopter", "Applause", "Gunshot",
];

pub fn gm_name(program: u8) -> &'static str {
    GM_NAMES[(program & 127) as usize]
}

// ── the data the desktop works out from the app's files ──────────────────────────────────────────────────────────────────

static DATA_Z: &[u8] = include_bytes!("../../../assets/lingdaw/aiimport.z");

/// soundcat.rs Sound
pub struct Sound {
    pub kind: String,
    pub label: String,
    pub name: String,
    pub alias: String,
    pub value: String,
    pub group: String,
    pub genres: Vec<String>,
    pub source: String,
    /// pick_mono of the pick this sound makes
    mono: Option<bool>,
}

impl Sound {
    /// the reason line names the source: "recipe: Riddim Gate A", "kit: Trap", "Nova: Mid Growl"
    pub fn why(&self) -> String {
        match self.source.as_str() {
            "kit" => format!("kit: {}", self.name.trim_start_matches("Kit ")),
            "Electronic GM" | "GM" => self.name.clone(),
            s => format!("{s}: {}", self.name),
        }
    }
}

/// recipes.rs Recipe: the fields the selection reads
pub struct Recipe {
    pub id: String,
    pub name: String,
    pub role: String,
    pub genres: Vec<String>,
    pub styles: Vec<String>,
    pub tags: Vec<String>,
    pub valence: f32,
    pub energy: f32,
    pub priority: f32,
    master: bool,
    mono: Option<bool>,
}

impl Recipe {
    pub fn is_master(&self) -> bool {
        self.master
    }
    pub fn has_tag(&self, t: &str) -> bool {
        self.tags.iter().any(|x| x == t)
    }
}

/// dsp/nova/presets.rs Preset: the usage note's fields the picker reads, and the voice
pub struct Preset {
    pub name: String,
    pub family: String,
    pub role: String,
    pub genres: Vec<String>,
    mono: bool,
}

impl Preset {
    pub fn is_mono(&self) -> bool {
        self.mono
    }
    /// does the preset suit this genre (a word of it)?
    pub fn suits(&self, genre: &str) -> bool {
        let g = genre.to_lowercase();
        self.genres.iter().any(|x| g.contains(x.as_str()) || x.contains(g.as_str()))
    }
}

struct Data {
    cat: Vec<Sound>,
    recipes: Vec<Recipe>,
    nova: Vec<Preset>,
    /// (role, plugin, name) pairs soundcat::pair_ok refuses
    refused: Vec<(String, String, String)>,
    /// (plugin, name) -> (song_find_patch's file, pick_mono of the pick it makes)
    patches: Vec<(String, String, String, Option<bool>)>,
    /// (plugin, name) -> pick_mono of the "kind:<plugin>" pick
    kinds: Vec<(String, String, Option<bool>)>,
    /// song role -> recipes::recipe_role
    recipe_roles: Vec<(String, String)>,
    /// songgen GENRES: name -> style words
    song_words: Vec<(String, Vec<String>)>,
    palettes: Vec<(String, String)>,
}

static mut DATA: Option<Data> = None;

fn unesc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => o.push('\n'),
                Some('t') => o.push('\t'),
                Some('r') => o.push('\r'),
                Some(x) => o.push(x),
                None => {},
            }
        } else {
            o.push(c);
        }
    }
    o
}

fn list(s: &str) -> Vec<String> {
    let s = unesc(s);
    if s.is_empty() {
        Vec::new()
    } else {
        s.split('|').map(String::from).collect()
    }
}

fn mono_of(s: &str) -> Option<bool> {
    match s {
        "m" => Some(true),
        "p" => Some(false),
        _ => None,
    }
}

fn data() -> &'static Data {
    let slot = unsafe { &mut *(&raw mut DATA) };
    if slot.is_none() {
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(DATA_Z).unwrap_or_default();
        let text = core::str::from_utf8(&raw).unwrap_or("");
        let mut d = Data { cat: vec![], recipes: vec![], nova: vec![], refused: vec![], patches: vec![], kinds: vec![], recipe_roles: vec![], song_words: vec![], palettes: vec![] };
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            let g = |i: usize| f.get(i).copied().unwrap_or("");
            let num = |i: usize| g(i).parse::<f32>().unwrap_or(0.0);
            match g(0) {
                "C" => d.cat.push(Sound { kind: unesc(g(1)), label: unesc(g(2)), name: unesc(g(3)), alias: unesc(g(4)), value: unesc(g(5)), group: unesc(g(6)), genres: list(g(7)), source: unesc(g(8)), mono: mono_of(g(9)) }),
                "R" => d.recipes.push(Recipe {
                    id: unesc(g(1)),
                    name: unesc(g(2)),
                    role: unesc(g(3)),
                    genres: list(g(4)),
                    styles: list(g(5)),
                    tags: list(g(6)),
                    valence: num(7),
                    energy: num(8),
                    priority: num(9),
                    master: g(10) == "1",
                    mono: mono_of(g(11)),
                }),
                "N" => d.nova.push(Preset { name: unesc(g(1)), family: unesc(g(2)), role: unesc(g(3)), genres: list(g(4)), mono: g(5) == "1" }),
                "B" => d.refused.push((unesc(g(1)), unesc(g(2)), unesc(g(3)))),
                "P" => d.patches.push((unesc(g(1)), unesc(g(2)), unesc(g(3)), mono_of(g(4)))),
                "K" => d.kinds.push((unesc(g(1)), unesc(g(2)), mono_of(g(3)))),
                "W" => d.recipe_roles.push((unesc(g(1)), unesc(g(2)))),
                "S" => d.song_words.push((unesc(g(1)), list(g(2)))),
                "G" => d.palettes.push((unesc(g(1)), unesc(g(2)))),
                _ => {},
            }
        }
        *slot = Some(d);
    }
    slot.as_ref().unwrap()
}

/// the sound catalogue (soundcat::catalogue(""))
pub fn catalogue() -> &'static [Sound] {
    &data().cat
}

fn song_find_patch(plugin: &str, name: &str) -> Option<&'static (String, String, String, Option<bool>)> {
    data().patches.iter().find(|p| p.0 == plugin && p.1 == name)
}

// ── polyphony.rs ─────────────────────────────────────────────────────────────────────────────────────────────────────────

/// how a part plays, measured from its notes
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Poly {
    pub notes: usize,
    pub max: usize,
    pub share: f32,
    pub onsets: f32,
}

impl Poly {
    pub fn is_poly(&self) -> bool {
        self.max >= 2 && (self.share >= 0.10 || self.onsets >= 0.08)
    }
    pub fn class(&self) -> &'static str {
        if self.notes == 0 {
            "none"
        } else if self.is_poly() {
            "poly"
        } else {
            "mono"
        }
    }
    pub fn wants_poly(&self) -> Option<bool> {
        (self.notes > 0).then(|| self.is_poly())
    }
    pub fn words(&self) -> String {
        match self.class() {
            "none" => "no notes".into(),
            "mono" if self.max <= 1 => "mono (one note at a time)".into(),
            "mono" => "mono (one note at a time, a rare overlap)".into(),
            _ => format!("poly (up to {} notes at once, {:.0}% of the time)", self.max, self.share * 100.0),
        }
    }
}

const LEGATO: f64 = 0.25;
const TOGETHER: f64 = 0.02;

pub fn measure_spans(spans: &[(f64, f64)]) -> Poly {
    let mut v: Vec<(f64, f64)> = spans.iter().copied().filter(|(s, l)| s.is_finite() && l.is_finite() && *l > 0.0).collect();
    if v.is_empty() {
        return Poly::default();
    }
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal));
    let n = v.len();
    let mut ends: Vec<f64> = v.iter().map(|(s, l)| s + l).collect();
    for i in 0..n {
        let (s, l) = v[i];
        if let Some(j) = (i + 1..n).find(|&j| v[j].0 > s + TOGETHER) {
            let next = v[j].0;
            let over = ends[i] - next;
            if over > 0.0 && over <= LEGATO.min(l * 0.5) {
                ends[i] = next;
            }
        }
    }
    let mut ev: Vec<(f64, i32)> = Vec::with_capacity(n * 2);
    for i in 0..n {
        ev.push((v[i].0, 1));
        ev.push((ends[i].max(v[i].0 + 1e-6), -1));
    }
    ev.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal).then(a.1.cmp(&b.1)));
    let (mut cur, mut max, mut last) = (0i32, 0i32, ev[0].0);
    let (mut any, mut many, mut chord_on) = (0f64, 0f64, 0usize);
    let mut k = 0;
    while k < ev.len() {
        let t = ev[k].0;
        let dt = t - last;
        if cur >= 1 {
            any += dt;
        }
        if cur >= 2 {
            many += dt;
        }
        last = t;
        let mut starts = 0usize;
        while k < ev.len() && (ev[k].0 - t).abs() <= if ev[k].1 > 0 { TOGETHER } else { 0.0 } {
            cur += ev[k].1;
            if ev[k].1 > 0 {
                starts += 1;
            }
            k += 1;
        }
        if starts > 0 {
            if cur >= 2 {
                chord_on += if (cur as usize) > starts { starts } else if starts >= 2 { starts } else { 0 };
            }
        }
        max = max.max(cur);
    }
    Poly { notes: n, max: max.max(0) as usize, share: if any > 0.0 { (many / any) as f32 } else { 0.0 }, onsets: chord_on as f32 / n as f32 }
}

pub fn measure(notes: &[Note]) -> Poly {
    measure_spans(&notes.iter().map(|n| (n.start, n.len)).collect::<Vec<_>>())
}

pub fn role_expect(role: &str) -> Option<bool> {
    let r = role.to_lowercase();
    if r.contains("pad") || r.contains("chord") || r.contains("stab") || matches!(r.as_str(), "keys" | "piano" | "organ" | "strings" | "choir" | "warm pad") {
        return Some(true);
    }
    if r.contains("bass") || r.contains("808") || r.contains("sub") || r.contains("lead") || matches!(r.as_str(), "voice" | "woodwind" | "brass") {
        return Some(false);
    }
    None
}

pub fn fits(mono_sound: bool, poly_part: Option<bool>) -> bool {
    !(mono_sound && poly_part == Some(true))
}

pub fn score_voice(mono_sound: bool, poly_part: Option<bool>) -> u8 {
    match (mono_sound, poly_part) {
        (true, Some(true)) => 0,
        (true, Some(false)) | (false, Some(true)) => 2,
        _ => 1,
    }
}

// ── ai_import.rs ─────────────────────────────────────────────────────────────────────────────────────────────────────────

/// The part's polyphony as polyphony.rs measures it (legato overlaps ignored): mono or poly, and how much
pub fn part_poly(t: &ImportedTrack) -> Poly {
    measure(&t.notes)
}

/// Largest number of notes sounding at once, and the average over note onsets.
fn polyphony(t: &ImportedTrack) -> (usize, f32) {
    let mut ev: Vec<(f64, i32)> = Vec::with_capacity(t.notes.len() * 2);
    for n in &t.notes {
        ev.push((n.start, 1));
        ev.push((n.start + n.len, -1));
    }
    ev.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal).then(a.1.cmp(&b.1)));
    let (mut cur, mut max, mut sum, mut onsets) = (0i32, 0i32, 0i64, 0i64);
    for (_, d) in ev {
        cur += d;
        if d > 0 {
            sum += cur as i64;
            onsets += 1;
        }
        max = max.max(cur);
    }
    (max.max(0) as usize, if onsets > 0 { sum as f32 / onsets as f32 } else { 0.0 })
}

fn describe_part(i: usize, t: &ImportedTrack, bars: f64) -> String {
    if t.samples > 0 {
        return format!("Part {i}: \"{}\" - audio samples ({} placements); no instrument is needed", t.name, t.samples);
    }
    if t.sampler {
        let n = t.notes.len();
        let mut keys: Vec<u8> = t.notes.iter().map(|x| x.key).collect();
        keys.sort_unstable();
        let (lo, hi) = (keys.first().copied().unwrap_or(0), keys.last().copied().unwrap_or(0));
        let kind = if t.percussive { "a drum / percussion sample (its own sample, played at different pitches for variety)" } else { "a sampled instrument" };
        return format!("Part {i}: \"{}\" - {kind}, {n} notes, range {}-{}", t.name, note_name(lo), note_name(hi));
    }
    let n = t.notes.len();
    let fl = if t.plugin.is_empty() { String::new() } else { format!(" played by the FL Studio plugin \"{}\"{}", t.plugin, fl_plugin_hint(&t.plugin)) };
    let kind = match t.program {
        None => "drums (General MIDI percussion)".to_string(),
        Some(p) => format!("GM program {} \"{}\"{fl}", p as usize + 1, gm_name(p)),
    };
    if n == 0 {
        return format!("Part {i}: \"{}\" - {kind}, no notes", t.name);
    }
    let mut keys: Vec<u8> = t.notes.iter().map(|x| x.key).collect();
    keys.sort_unstable();
    let (lo, hi, med) = (keys[0], keys[n - 1], keys[n / 2]);
    let (maxp, avgp) = polyphony(t);
    let avg_len = t.notes.iter().map(|x| x.len).sum::<f64>() / n as f64;
    let avg_vel = t.notes.iter().map(|x| x.vel as f64).sum::<f64>() / n as f64;
    let density = n as f64 / bars.max(1.0);
    let register = match med {
        0..=44 => "bass register",
        45..=54 => "low register",
        55..=66 => "middle register",
        67..=78 => "high register",
        _ => "very high register",
    };
    let texture = if maxp <= 1 {
        "single notes".to_string()
    } else if avgp >= 2.5 {
        format!("chords of up to {maxp} notes")
    } else {
        "a few overlapping notes".to_string()
    };
    let feel = if t.program.is_none() {
        String::new()
    } else if avg_len < 0.3 {
        ", staccato".into()
    } else if avg_len > 3.0 {
        ", long sustained notes".into()
    } else {
        String::new()
    };
    let busy = if density > 12.0 { "very busy" } else if density > 5.0 { "busy" } else { "sparse" };
    let voices = if t.program.is_none() { "drums".to_string() } else { part_poly(t).words() };
    format!(
        "Part {i}: \"{}\" - {kind}, {register}, {texture}{feel}, {busy} ({n} notes, range {}-{}), avg velocity {avg_vel:.2}, voices: {voices}",
        t.name,
        note_name(lo),
        note_name(hi)
    )
}

/// The parts of an imported file as text a model can reason about.
pub fn describe(file: &str, mid: &ImportedMidi) -> String {
    let bars = libm::ceil(mid.length_beats / 4.0).max(1.0);
    let mut s = format!("File: {file}\nTempo: {} BPM, length {} bars, {} parts.\n", mid.bpm.map(|b| format!("{b:.0}")).unwrap_or_else(|| "unknown".into()), bars, mid.tracks.len());
    for (i, t) in mid.tracks.iter().enumerate().take(40) {
        s.push_str(&describe_part(i, t, bars));
        s.push('\n');
    }
    s
}

/// What an FL Studio plugin usually is, in words a small model can use (and which LingStation plugin covers it).
pub fn fl_plugin_hint(plugin: &str) -> &'static str {
    let p = plugin.to_lowercase();
    let table: [(&[&str], &str); 14] = [
        (&["sytrus", "harmor", "morphine", "toxic biohazard", "poizone", "sawer", "autogun"], " (an FM / additive synth: leads, pads and basses; Prism is the closest)"),
        (&["3x osc", "3xosc", "fruity 3"], " (a plain oscillator: simple saw, square or sine voices; Ling Synth X is the closest)"),
        (&["fpc", "drumaxx", "fruity kick", "kick", "drum", "slicex", "grosbeat", "gross beat"], " (a drum machine or beat slicer: drums)"),
        (&["sakura", "vocodex", "vocoder", "voice"], " (a vocal or vocoder sound: Ling Voice)"),
        (&["directwave", "sampler", "soundfont", "sf2"], " (plays samples or soundfonts: acoustic instruments, use General MIDI)"),
        (&["flex"], " (a preset-based synth: leads, plucks and pads of every kind)"),
        (&["minisynth", "fruity dx10", "dx10", "dream", "plucked", "ogun", "wasp"], " (a simple synth or FM keys / pluck)"),
        (&["piano", "ep", "keys"], " (keyboards)"),
        (&["bass", "boobass", "transistor"], " (a bass instrument)"),
        (&["growl", "reese", "wobble"], " (a growling bass: Ling Growl)"),
        (&["string", "orchestra"], " (strings)"),
        (&["brass", "trumpet"], " (brass)"),
        (&["guitar"], " (guitar)"),
        (&["pad", "ambient"], " (a pad)"),
    ];
    for (keys, hint) in table {
        if keys.iter().any(|k| p.contains(k)) {
            return hint;
        }
    }
    ""
}

/// The genres the model may name (the GenreBrain): each biases which plugin plays which role.
pub const GENRES: [&str; 22] = [
    "trance", "house", "deep house", "techno", "disco", "hyperpop", "witch house", "lofi", "ambient", "pop", "rock", "jazz", "cinematic", "synthwave", "drum and bass", "dubstep", "hardstyle", "chiptune", "orchestral", "folk", "trap", "hip hop",
];

/// A genre from tempo, drums and harmony alone, for when no model is available or it answers badly.
pub fn guess_genre(mid: &ImportedMidi) -> &'static str {
    let bpm = mid.bpm.unwrap_or(120.0);
    let bars = (mid.length_beats / 4.0).max(1.0);
    let drums: Vec<&ImportedTrack> = mid.tracks.iter().filter(|t| t.program.is_none()).collect();
    let kicks: usize = drums.iter().flat_map(|t| t.notes.iter()).filter(|n| n.key == 35 || n.key == 36).count();
    let four = !drums.is_empty() && kicks as f64 / bars > 3.2;
    let melodic: Vec<&ImportedTrack> = mid.tracks.iter().filter(|t| t.program.is_some() && !t.notes.is_empty()).collect();
    let names = mid.tracks.iter().map(|t| format!("{} {}", t.name, t.plugin).to_lowercase()).collect::<Vec<_>>().join(" ");
    let has = |w: &[&str]| w.iter().any(|x| names.contains(x));
    let acoustic = melodic.iter().filter(|t| t.program.map_or(false, |p| p < 24 || (40..=79).contains(&p) || (24..=31).contains(&p))).count();
    if has(&["chip", "8bit", "8-bit", "nes"]) {
        return "chiptune";
    }
    if has(&["wobble", "wub", "reese", "dubstep"]) {
        return "dubstep";
    }
    if has(&["trap", "drill"]) {
        return "trap";
    }
    if has(&["hip hop", "hiphop", "hip-hop", "boom bap", "boombap", " rap"]) {
        return "hip hop";
    }
    let hats: usize = drums.iter().flat_map(|t| t.notes.iter()).filter(|n| matches!(n.key, 42 | 44 | 46)).count();
    if !drums.is_empty() && !four && (130.0..=160.0).contains(&bpm) && hats as f64 / bars > 14.0 {
        return "trap";
    }
    if drums.is_empty() && melodic.len() <= 3 {
        return if bpm < 90.0 { "ambient" } else { "cinematic" };
    }
    if acoustic * 2 >= melodic.len() && !four {
        return if has(&["string", "orchestra", "violin", "horn", "brass"]) { "orchestral" } else if bpm < 100.0 { "folk" } else { "rock" };
    }
    if four {
        return match bpm as u32 {
            0..=108 => "disco",
            109..=122 => "deep house",
            123..=132 => "house",
            133..=146 => "trance",
            147..=162 => "hardstyle",
            _ => "drum and bass",
        };
    }
    if bpm >= 160.0 {
        return "drum and bass";
    }
    if bpm < 95.0 {
        return "lofi";
    }
    "pop"
}

/// Plugins and patches a genre prefers for a role, ahead of the general table; `None` = use the general one.
pub fn genre_candidates(genre: &str, role: &str) -> Option<&'static [(&'static str, &'static str)]> {
    let lead = matches!(role, "supersaw lead" | "synth lead" | "hyper lead" | "laser lead");
    Some(match (genre, role) {
        ("chiptune", _) if lead => &[("chip", "NES Square Lead"), ("chip", "NES Duty Lead"), ("chip", "SID Saw Lead"), ("chip", "GB Pulse Lead"), ("synth", "Electronic: Square Lead")],
        ("chiptune", "arp" | "pluck") => &[("chip", "GB Arp Shimmer"), ("chip", "Shimmer Arp"), ("chip", "Hyper Arp"), ("chip", "Sparkle Sweep"), ("prism", "Chipmunk Arp")],
        ("chiptune", "rolling bass" | "sub bass" | "pluck bass") => &[("chip", "NES Triangle Bass"), ("chip", "GB Wave Bass"), ("chip", "SID Filter Bass"), ("prism", "Octave Bass")],
        ("chiptune", "warm pad" | "ambient pad" | "strings" | "dark pad") => &[("chip", "SID PWM Pad"), ("chip", "SNES Strings")],
        ("chiptune", "brass") => &[("chip", "SNES Brass")],
        ("orchestral" | "cinematic", "drums") => &[("auto", "")],
        ("orchestral" | "cinematic" | "folk" | "jazz" | "rock", "strings" | "brass" | "woodwind" | "piano" | "guitar" | "organ" | "keys" | "bell" | "choir") => &[("auto", "")],
        ("lofi" | "jazz" | "hip hop" | "trap", "keys" | "piano") => &[("prism", "Moonlight EP"), ("prism", "Rhodes Dream")],
        ("lofi" | "hip hop", "sub bass" | "rolling bass") => &[("prism", "Warm Sub")],
        ("lofi" | "hip hop", "warm pad" | "ambient pad") => &[("prism", "Tape Dream"), ("prism", "Soft Pad")],
        ("ambient", "warm pad" | "dark pad" | "ambient pad") => &[("prism", "Ether Pad"), ("prism", "Tranquility Pad"), ("prism", "Atlantis Pad")],
        ("ambient" | "cinematic", "texture") => &[("cinema", "Wind Field"), ("cinema", "Dark Space"), ("prism", "Radio Ghost")],
        ("cinematic", "riser") => &[("cinema", "Tension Riser"), ("cinema", "Shepard Riser")],
        ("ambient", _) if lead => &[("prism", "Glass Lead With Bell"), ("prism", "Spacer Lead")],
        ("trance", _) if lead => &[("prism", "Supersaw Lead"), ("prism", "Simple Trance Lead")],
        ("trance", "warm pad" | "ambient pad" | "strings") => &[("prism", "Classic Trance Pad"), ("prism", "Uplift Pad")],
        ("trance", "rolling bass" | "sub bass") => &[("prism", "Rolling Bass"), ("prism", "Bajo Trance")],
        ("hardstyle", _) if lead => &[("prism", "Hardstyle Lead"), ("prism", "Hoover Dark")],
        ("hardstyle", "rolling bass" | "sub bass" | "pluck bass" | "growl bass") => &[("prism", "Bass Donk"), ("prism", "Mega Bass")],
        ("dubstep" | "drum and bass", "rolling bass" | "sub bass" | "wobble bass" | "growl bass") => &[("growl", "wobble"), ("growl", "neuro"), ("growl", "reese"), ("growl", "comb growl"), ("growl", "riddim fold"), ("growl", "neuro reese"), ("growl", "brass growl"), ("nova", "Yoi Talker"), ("nova", "Neuro Grinder")],
        ("dubstep", _) if lead => &[("growl", "laser"), ("prism", "Dubstep Lead"), ("growl", "screech lead"), ("growl", "comb screech"), ("nova", "Glass Screech")],
        ("house" | "deep house", "rolling bass" | "sub bass") => &[("prism", "Offbeat Bass"), ("prism", "Offbeat Bass Two")],
        ("house" | "deep house", "stab chord" | "keys" | "piano") => &[("prism", "Deep Stab"), ("prism", "Dub Chord"), ("synth", "Electronic: House Piano")],
        ("disco", "rolling bass" | "sub bass" | "pluck bass") => &[("prism", "Octave Bass"), ("prism", "Funk Pluck")],
        ("disco", "strings" | "warm pad") => &[("prism", "Disco Strings")],
        ("synthwave", _) if lead => &[("prism", "Perfecto Synth"), ("prism", "Panama Synth")],
        ("synthwave", "warm pad" | "strings") => &[("prism", "Phaser Pad"), ("prism", "Dreamer Pad")],
        ("hyperpop", _) if lead => &[("prism", "Hyper Lead"), ("prism", "Sugar Stack")],
        ("witch house", "warm pad" | "dark pad" | "ambient pad" | "strings") => &[("prism", "Witch Drag"), ("prism", "Black Mass")],
        _ => return None,
    })
}

/// The vocabulary the model chooses from.
pub const ROLES: [&str; 30] = [
    "drums", "sub bass", "rolling bass", "wobble bass", "growl bass", "acid bass", "pluck bass", "supersaw lead", "synth lead", "laser lead", "vocal lead", "pluck", "arp", "warm pad",
    "dark pad", "ambient pad", "strings", "brass", "stab chord", "keys", "piano", "organ", "bell", "choir", "voice", "riser", "texture", "guitar", "woodwind", "hyper lead",
];

fn candidates(role: &str) -> &'static [(&'static str, &'static str)] {
    match role {
        "sub bass" => &[("prism", "Warm Sub"), ("prism", "Void Sub")],
        "rolling bass" => &[("prism", "Rolling Bass"), ("prism", "Offbeat Bass")],
        "wobble bass" => &[("growl", "wobble"), ("growl", "reese"), ("growl", "electro wob"), ("growl", "color wobble")],
        "growl bass" => &[("growl", "growl"), ("growl", "neuro"), ("growl", "comb growl"), ("growl", "brass growl"), ("growl", "shifted growl")],
        "acid bass" => &[("synth", "Electronic: Acid Bass"), ("prism", "Bubble Bass")],
        "pluck bass" => &[("prism", "Octave Bass"), ("synth", "Electronic: Techno Pluck Bass")],
        "supersaw lead" => &[("prism", "Supersaw Lead"), ("prism", "Sugar Stack"), ("nova", "Neon Supersaw")],
        "synth lead" => &[("synth", "Electronic: Square Lead"), ("prism", "Quarter Lead")],
        "laser lead" => &[("growl", "laser"), ("growl", "stab"), ("growl", "screech lead"), ("growl", "complextro stab")],
        "vocal lead" => &[("growl", "yoi"), ("voice", "aria")],
        "pluck" => &[("prism", "Trance Pluck"), ("prism", "Deep Pluck"), ("prism", "Funk Pluck"), ("nova", "Crystal Pluck")],
        "arp" => &[("prism", "Chipmunk Arp"), ("prism", "Cursed Arp"), ("prism", "Glitch Pluck")],
        "warm pad" => &[("prism", "Uplift Pad"), ("prism", "Candy Pad"), ("prism", "Phaser Pad")],
        "dark pad" => &[("prism", "Witch Drag"), ("prism", "Dark Choir"), ("prism", "Black Mass")],
        "ambient pad" => &[("prism", "Tape Dream"), ("prism", "Analog Hum"), ("prism", "Slendro Pad"), ("prism", "Bohlen Drone")],
        "strings" => &[("prism", "Disco Strings"), ("synth", "Electronic: Supersaw Ensemble")],
        "brass" => &[("prism", "Brass Stab"), ("synth", "Electronic: Analog Brass")],
        "stab chord" => &[("prism", "Deep Stab"), ("prism", "Dub Chord"), ("nova", "Supersaw Stab")],
        "keys" => &[("prism", "Dream Keys"), ("synth", "Electronic: DX E-Piano")],
        "piano" => &[("synth", "Electronic: EDM Grand"), ("synth", "Electronic: House Piano")],
        "organ" => &[("synth", "Electronic: M1 House Organ"), ("synth", "Electronic: Italo Organ")],
        "bell" => &[("prism", "Ritual Bell"), ("prism", "19 EDO Glass")],
        "choir" => &[("voice", "choir"), ("prism", "Dark Choir")],
        "voice" => &[("voice", "aria"), ("voice", "mei"), ("voice", "kai"), ("voice", "ren")],
        "riser" => &[("growl", "riser"), ("prism", "Radio Ghost")],
        "texture" => &[("prism", "Radio Ghost"), ("prism", "Analog Hum")],
        "guitar" => &[("synth", "Electronic: Electro Steel"), ("synth", "Electronic: Funk Pluck")],
        "woodwind" => &[("synth", "Electronic: Pure Sine Lead"), ("synth", "Electronic: Breath Lead")],
        "hyper lead" => &[("prism", "Hyper Lead"), ("prism", "Sugar Stack")],
        _ => &[("prism", "Supersaw Lead")],
    }
}

/// The role a part most likely has, from its name, register and playing: used whenever the model gives none.
pub fn guess_role(t: &ImportedTrack) -> &'static str {
    if t.program.is_none() {
        return "drums";
    }
    let name = t.name.to_lowercase();
    let has = |ws: &[&str]| ws.iter().any(|w| name.contains(w));
    let table: [(&[&str], &str); 20] = [
        (&["wobble", "wub"], "wobble bass"),
        (&["reese", "neuro", "growl", "riddim", "tearout"], "growl bass"),
        (&["acid", "303"], "acid bass"),
        (&["sub", "808"], "sub bass"),
        (&["bass"], "rolling bass"),
        (&["riser", "sweep", "uplift"], "riser"),
        (&["arp", "sequence"], "arp"),
        (&["bell", "chime", "glock", "mallet", "marimba"], "bell"),
        (&["choir", "aah", "ooh"], "choir"),
        (&["vox", "voice", "vocal"], "voice"),
        (&["string", "violin", "cello", "orchestra", "viola"], "strings"),
        (&["trumpet", "brass", "horn", "trombone"], "brass"),
        (&["flute", "oboe", "clarinet", "sax"], "woodwind"),
        (&["piano"], "piano"),
        (&["organ"], "organ"),
        (&["guitar", "banjo", "harp"], "guitar"),
        (&["keys", "rhodes", "epiano"], "keys"),
        (&["pad", "atmos", "ambient", "drone"], "warm pad"),
        (&["pluck", "pizz", "stab"], "pluck"),
        (&["lead", "solo"], "supersaw lead"),
    ];
    for (words, role) in table {
        if has(words) {
            return role;
        }
    }
    let n = t.notes.len().max(1) as f64;
    let mut keys: Vec<u8> = t.notes.iter().map(|x| x.key).collect();
    keys.sort_unstable();
    let med = keys.get(keys.len() / 2).copied().unwrap_or(60);
    let avg_len = t.notes.iter().map(|x| x.len).sum::<f64>() / n;
    let (maxp, _) = polyphony(t);
    if med < 48 {
        return if avg_len < 0.6 { "rolling bass" } else { "sub bass" };
    }
    if maxp >= 3 {
        return if avg_len > 1.5 { "warm pad" } else { "stab chord" };
    }
    if avg_len < 0.35 {
        return "arp";
    }
    if med >= 64 {
        "supersaw lead"
    } else {
        "pluck"
    }
}

/// Match whatever the model wrote to one of the roles (exact, containment, then shared words).
pub fn resolve_role(text: &str) -> Option<&'static str> {
    let t: String = text.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    let t = t.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    if t.is_empty() {
        return None;
    }
    if let Some(r) = ROLES.iter().find(|r| **r == t) {
        return Some(r);
    }
    if let Some(r) = ROLES.iter().find(|r| t.contains(**r)) {
        return Some(r);
    }
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2).collect();
    ROLES
        .iter()
        .filter_map(|r| {
            let score = words.iter().filter(|w| r.split(' ').any(|rw| rw == **w)).count();
            (score > 0).then_some((score, *r))
        })
        .max_by_key(|x| x.0)
        .map(|x| x.1)
}

// ── soundcat.rs: kits, the pair check, safe lists, finding a sound, the palette ─────────────────────────────────────────────

pub const KITS: [(&str, &[&str]); 21] = [
    ("Kit Trap", &["trap", "witch house"]),
    ("Kit Electro 808", &["pop", "chiptune", "future bass"]),
    ("Kit House 909", &["house", "deep house", "trance", "edm", "big room"]),
    ("Kit Techno Hard", &["techno", "hardstyle", "acid techno"]),
    ("Kit Drum and Bass", &["drum and bass", "breakbeat", "neurofunk"]),
    ("Kit Industrial", &["dubstep", "riddim", "witch house", "techno"]),
    ("Kit LoFi", &["lofi"]),
    ("Kit Boom Bap", &["hip hop", "lofi"]),
    ("Kit Brushes", &["jazz", "folk", "ambient", "ballad"]),
    ("Kit Jazz", &["jazz"]),
    ("Kit Rock", &["rock"]),
    ("Kit Stadium Rock", &["rock", "cinematic"]),
    ("Kit Metal", &["metal"]),
    ("Kit Funk", &["disco", "funk"]),
    ("Kit Hyperpop", &["hyperpop"]),
    ("Kit New Wave", &["synthwave"]),
    ("Kit UK Garage", &["garage"]),
    ("Kit Dub", &["dub"]),
    ("Kit Dembow", &["reggaeton"]),
    ("Kit Afro Percussion", &["afrobeat"]),
    ("Deep 808", &["trap"]),
];

/// The kit for a drum part: words in the part's name first, then the genre's first kit, then by tempo. Always one of `KITS`.
pub fn kit_for(genre: &str, part_name: &str, bpm: f64) -> &'static str {
    let n = part_name.to_lowercase();
    let hints: [(&[&str], &str); 12] = [
        (&["brush"], "Kit Brushes"),
        (&["909"], "Kit House 909"),
        (&["808", "trap"], "Kit Trap"),
        (&["amen", "jungle", "dnb", "break"], "Kit Drum and Bass"),
        (&["conga", "bongo", "djembe", "afro", "shaker"], "Kit Afro Percussion"),
        (&["metal"], "Kit Metal"),
        (&["dembow", "reggaeton"], "Kit Dembow"),
        (&["garage", "2-step", "2step"], "Kit UK Garage"),
        (&["boom bap", "boombap"], "Kit Boom Bap"),
        (&["lofi", "lo-fi"], "Kit LoFi"),
        (&["jazz"], "Kit Jazz"),
        (&["funk", "disco"], "Kit Funk"),
    ];
    for (ws, kit) in hints {
        if ws.iter().any(|w| n.contains(w)) {
            return kit;
        }
    }
    let g = genre.trim().to_lowercase();
    if let Some(k) = KITS.iter().find(|k| k.1.contains(&g.as_str())) {
        return k.0;
    }
    if bpm > 0.0 && bpm < 112.0 {
        "Kit Electro 808"
    } else {
        "Kit House 909"
    }
}

/// May the patch named in a role table play `role`? (soundcat::pair_ok, measured on the PC: see the module notes)
pub fn pair_ok(role: &str, plugin: &str, name: &str) -> bool {
    !data().refused.iter().any(|(r, p, n)| r == role && p == plugin && n == name)
}

/// the entries of a role table that are safe, in order; when none is, the table unchanged (better an odd sound than none)
pub fn safe_list(role: &str, list: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let v: Vec<_> = list.iter().copied().filter(|(p, n)| pair_ok(role, p, n)).collect();
    if v.is_empty() {
        list.to_vec()
    } else {
        v
    }
}

/// The catalogue entry a picker's (plugin, name) means: by its label, its name or alias, or its choice string (case does not matter).
pub fn find_sound<'a>(cat: &'a [Sound], kind: &str, name: &str) -> Option<&'a Sound> {
    let w = name.trim().to_lowercase();
    if w.is_empty() {
        return None;
    }
    let of_kind = || cat.iter().filter(move |s| s.kind == kind);
    of_kind()
        .find(|s| s.label.to_lowercase() == w)
        .or_else(|| of_kind().find(|s| s.name.to_lowercase() == w || (!s.alias.is_empty() && s.alias.to_lowercase() == w)))
        .or_else(|| of_kind().find(|s| s.value.to_lowercase() == w))
}

/// Everything the model should know before it names roles, for a genre (soundcat::palette, as the PC wrote it for the bundled app;
/// a genre the PC was not asked about reads as no genre, which is what the picker makes of it)
pub fn palette(genre: &str) -> String {
    let p = &data().palettes;
    p.iter().find(|(g, _)| g == genre).or_else(|| p.iter().find(|(g, _)| g.is_empty())).map(|(_, t)| t.clone()).unwrap_or_default()
}

// ── novagen.rs: the Nova preset for a role ───────────────────────────────────────────────────────────────────────────────

/// genres where Nova takes the electronic bass, lead, chord and pluck parts
pub fn edm(genre: &str) -> bool {
    matches!(genre, "dubstep" | "riddim" | "future bass" | "house" | "deep house" | "bass house" | "drum and bass" | "breakbeat" | "trap" | "hyperpop" | "trance" | "garage" | "hardstyle" | "edm" | "big room" | "melodic dubstep" | "colour bass" | "neurofunk")
}

pub const AVOID: [&str; 1] = ["Siren Screech"];

pub fn nova_palette(genre: &str, role: &str) -> &'static [&'static str] {
    match (genre, role) {
        ("pop" | "reggaeton", "warm pad") => &["Aurora Pad", "Breathing Pad", "Shimmer Pad"],
        ("pop" | "reggaeton", "pluck") => &["Tropical Pluck", "Kalimba Pluck", "Crystal Pluck", "Water Pluck"],
        ("synthwave", "warm pad") => &["Wide Supersaw Pad", "Digital Pad", "Aurora Pad"],
        ("synthwave", "arp") => &["Saw Pluck", "Crystal Pluck", "Formant Pluck"],
        ("synthwave", "synth lead") => &["Saw Wail", "Brass Lead"],
        ("cinematic", "dark pad") => &["Dark Drone Pad", "Breathing Pad", "Glass Choir Pad"],
        ("ambient", "ambient pad") => &["Aurora Pad", "Shimmer Pad", "Glass Choir Pad", "Breathing Pad"],
        ("ambient", "warm pad") => &["Breathing Pad", "Organ Pad", "Digital Pad"],
        ("ambient", "bell") => &["Water Pluck", "Kalimba Pluck"],
        ("ambient", "texture") => &["Dark Drone Pad"],
        ("lofi" | "hip hop", "keys") => &["Lofi Keys"],
        ("lofi", "warm pad") => &["Breathing Pad", "Organ Pad"],
        ("techno" | "acid techno", "stab chord") => &["Detroit Stab"],
        ("techno", "texture") => &["Dark Drone Pad"],
        _ => &[],
    }
}

fn hs(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn families(genre: &str, role: &str) -> &'static [&'static str] {
    let dnb = matches!(genre, "drum and bass" | "breakbeat" | "neurofunk");
    let house = matches!(genre, "house" | "deep house" | "bass house" | "garage");
    match role {
        "wobble bass" => &["wobble", "growl", "fm"],
        "growl bass" if dnb => &["neuro", "reese"],
        "growl bass" if genre == "riddim" => &["riddim", "growl"],
        "growl bass" if genre == "future bass" => &["colour", "fm"],
        "growl bass" => &["growl", "talk", "riddim"],
        "sub bass" if matches!(genre, "trap" | "future bass" | "hyperpop") => &["sub"],
        "sub bass" => &["sub"],
        "rolling bass" | "pluck bass" if dnb => &["mid", "reese"],
        "rolling bass" | "pluck bass" if house => &["mid"],
        "rolling bass" | "pluck bass" => &["mid", "reese"],
        "acid bass" => &["mid"],
        "supersaw lead" => &["supersaw"],
        "laser lead" => &["screech"],
        "synth lead" if dnb => &["supersaw", "lead"],
        "synth lead" => &["lead", "pluck lead", "supersaw", "chip"],
        "brass" => &["brass"],
        "stab chord" => &["stab", "chord"],
        "chords" | "keys" if house => &["stab", "keys"],
        "chords" => &["chord"],
        "pluck" | "arp" => &["pluck"],
        "warm pad" | "ambient pad" | "dark pad" if genre == "future bass" || genre == "dubstep" || dnb => &["pad"],
        _ => &[],
    }
}

fn h(seed: u64, k: u64) -> f32 {
    let mut x = seed ^ k.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 31;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 29;
    (x & 0xFFFF) as f32 / 65535.0
}

fn nova_all() -> &'static [Preset] {
    &data().nova
}

fn nova_find(name: &str) -> Option<&'static Preset> {
    nova_all().iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

/// novagen::pick_for_part
pub fn pick_for_part(genre: &str, role: &str, part: usize, seed: u64, poly: Option<bool>) -> Option<&'static str> {
    let roll = |n: usize| if seed == 0 { part % n } else { (part + (h(seed, hs(role)) * 997.0) as usize) % n };
    let best = |c: Vec<&'static Preset>| -> (Vec<&'static Preset>, u8) {
        let top = c.iter().map(|p| score_voice(p.is_mono(), poly)).max().unwrap_or(0);
        (c.into_iter().filter(|p| score_voice(p.is_mono(), poly) == top).collect(), top)
    };
    if !edm(genre) {
        let c: Vec<&'static Preset> = nova_palette(genre, role).iter().filter_map(|n| nova_find(n)).collect();
        if c.is_empty() {
            return None;
        }
        let (c, _) = best(c);
        return Some(c[roll(c.len())].name.as_str());
    }
    let all = nova_all();
    let mut fallback: Option<&'static str> = None;
    for fam in families(genre, role) {
        let ok = |p: &&Preset| p.family == *fam && !AVOID.contains(&p.name.as_str());
        let mut c: Vec<&'static Preset> = all.iter().filter(|p| ok(p) && p.suits(genre)).collect();
        if c.is_empty() || !c.iter().any(|p| fits(p.is_mono(), poly)) {
            let wide: Vec<&'static Preset> = all.iter().filter(ok).collect();
            if c.is_empty() || wide.iter().any(|p| fits(p.is_mono(), poly)) {
                c = wide;
            }
        }
        if c.is_empty() {
            continue;
        }
        let (c, top) = best(c);
        let name = c[roll(c.len())].name.as_str();
        if top > 0 {
            return Some(name);
        }
        fallback.get_or_insert(name);
    }
    fallback
}

// ── recipes.rs: ranking the sound recipes (and compose.rs's Rng, emotion.rs's lyric lean) ───────────────────────────────────

pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) ^ 0xD1B54A32D192ED03 | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
}

const LEXICON: &[(&str, f32, f32)] = &[
    ("love", 0.6, 0.1), ("light", 0.4, 0.0), ("alive", 0.6, 0.4), ("tonight", 0.2, 0.3), ("dance", 0.5, 0.5), ("fly", 0.4, 0.3), ("free", 0.6, 0.3),
    ("shine", 0.5, 0.2), ("smile", 0.6, 0.1), ("home", 0.3, -0.1), ("sun", 0.4, 0.1), ("dream", 0.2, -0.1), ("hope", 0.5, 0.1), ("forever", 0.3, 0.1),
    ("fire", 0.1, 0.6), ("run", 0.0, 0.5), ("fight", -0.2, 0.7), ("rise", 0.3, 0.5), ("burn", -0.1, 0.6), ("scream", -0.3, 0.8),
    ("alone", -0.6, -0.2), ("cry", -0.6, 0.1), ("tears", -0.6, 0.0), ("dark", -0.5, 0.0), ("cold", -0.4, -0.1), ("lost", -0.5, 0.0), ("goodbye", -0.5, -0.1),
    ("broken", -0.6, 0.1), ("pain", -0.6, 0.3), ("rain", -0.3, -0.1), ("night", -0.1, 0.0), ("fall", -0.3, 0.1), ("gone", -0.5, -0.2), ("miss", -0.5, -0.1),
    ("hurt", -0.6, 0.2), ("die", -0.7, 0.2), ("empty", -0.6, -0.3), ("sorry", -0.4, -0.2), ("quiet", -0.1, -0.4), ("sleep", 0.0, -0.5),
];

/// emotion.rs lyric_lean
pub fn lyric_lean(text: &str) -> (f32, f32) {
    let t = text.to_lowercase();
    let (mut v, mut a, mut n) = (0.0f32, 0.0f32, 0);
    for w in t.split(|c: char| !c.is_alphabetic()) {
        if let Some((_, lv, la)) = LEXICON.iter().find(|(k, _, _)| *k == w || (w.len() > 4 && w.starts_with(k))) {
            v += lv;
            a += la;
            n += 1;
        }
    }
    if n == 0 {
        return (0.0, 0.0);
    }
    let k = 1.0 / libm::sqrtf(n as f32);
    ((v * k * 0.5).clamp(-0.4, 0.4), (a * k * 0.5).clamp(-0.4, 0.4))
}

fn recipe_role(song_role: &str) -> &'static str {
    let r = song_role.trim().to_lowercase();
    data().recipe_roles.iter().find(|(k, _)| *k == r).map(|(_, v)| v.as_str()).unwrap_or("")
}

fn words_of(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 1).map(|w| w.to_string()).collect()
}

pub fn genre_fit(r: &Recipe, genre: &str) -> f64 {
    let g = genre.trim().to_lowercase();
    if g.is_empty() {
        return 0.5;
    }
    if r.genres.iter().any(|x| *x == g) {
        return 1.0;
    }
    let words: &[String] = data().song_words.iter().find(|x| x.0 == g).map(|x| x.1.as_slice()).unwrap_or(&[]);
    if r.styles.iter().any(|s| words.contains(s) || *s == g) {
        return 0.8;
    }
    0.0
}

pub fn mood_of(words: &str) -> (Option<f32>, Option<f32>) {
    let w = words_of(words);
    let has = |xs: &[&str]| w.iter().any(|x| xs.contains(&x.as_str()));
    let mut v: Option<f32> = None;
    if has(&["dark", "darker", "aggressive", "angry", "heavy", "evil", "menacing", "filthy", "dirty", "nasty", "brutal", "tearout"]) {
        v = Some(-0.7);
    }
    if has(&["happy", "bright", "uplifting", "euphoric", "cute", "kawaii", "emotional", "melodic", "hopeful", "dreamy", "warm"]) {
        v = Some(v.map(|x| x + 0.9).unwrap_or(0.6));
    }
    if v.is_none() {
        let (lv, _) = lyric_lean(words);
        if lv.abs() > 0.05 {
            v = Some((lv * 2.0).clamp(-1.0, 1.0));
        }
    }
    let e = if has(&["calm", "soft", "chill", "gentle", "ambient", "quiet", "intro"]) {
        Some(0.3)
    } else if has(&["hard", "heavy", "big", "huge", "massive", "drop", "energetic", "intense", "loud"]) {
        Some(0.95)
    } else {
        None
    };
    (v, e)
}

pub fn score(r: &Recipe, role: &str, genre: &str, words: &str, energy: f64) -> Option<f64> {
    if r.is_master() {
        return None;
    }
    let want = recipe_role(role);
    if want.is_empty() || r.role != want {
        return None;
    }
    let rl = role.to_lowercase();
    let ws = words_of(&format!("{words} {role}"));
    let has = |w: &str| ws.iter().any(|x| x == w);
    let sub_role = rl.contains("sub") || rl.contains("808");
    let is_sub = r.has_tag("sub") || r.has_tag("808");
    if want == "bass" && sub_role != is_sub && !(is_sub && (has("sub") || has("808"))) {
        return None;
    }
    if want == "fx" && r.has_tag("impact") && !(has("impact") || has("boom") || has("hit")) {
        return None;
    }
    if want == "fx" && rl.contains("riser") && !r.has_tag("riser") {
        return None;
    }
    if r.has_tag("soundscape") && !(rl.contains("texture") || ["ambience", "soundscape", "drone", "atmosphere", "atmospheric"].into_iter().any(|w| has(w))) {
        return None;
    }
    let mut s = 4.0 * genre_fit(r, genre);
    let id_words = words_of(&format!("{} {}", r.id, r.name));
    const GENERIC: [&str; 12] = ["bass", "lead", "pad", "chord", "chords", "arp", "the", "a", "an", "and", "make", "use"];
    let role_ws = words_of(role);
    for (w, k) in words_of(words).into_iter().map(|w| (w, 1.0)).chain(role_ws.into_iter().map(|w| (w, 1.5))) {
        if GENERIC.contains(&w.as_str()) {
            continue;
        }
        if r.styles.iter().any(|x| *x == w) {
            s += 3.0 * k;
        } else if r.tags.iter().any(|x| *x == w) {
            s += 2.5 * k;
        } else if id_words.contains(&w) {
            s += 1.5 * k;
        }
    }
    let low = words.to_lowercase();
    for st in r.styles.iter().filter(|x| x.contains(' ')) {
        if low.contains(st.as_str()) {
            s += 2.0;
        }
    }
    let (v, e) = mood_of(words);
    if let Some(v) = v {
        s += 1.5 * (1.0 - (v - r.valence).abs() as f64 / 2.0);
    }
    let e = e.map(|x| x as f64).or(if energy >= 0.0 { Some(energy) } else { None });
    if let Some(e) = e {
        s += 1.0 - (e - r.energy as f64).abs();
    }
    Some(s + r.priority as f64)
}

pub fn rank(role: &str, genre: &str, words: &str, energy: f64) -> Vec<(f64, &'static Recipe)> {
    let mut v: Vec<(f64, &Recipe)> = data().recipes.iter().filter_map(|r| score(r, role, genre, words, energy).map(|s| (s, r))).collect();
    v.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    v
}

// ── the picker (ai_import.rs) ────────────────────────────────────────────────────────────────────────────────────────

/// (plugin, patch) for `role` in `genre`: the genre's table, else the general one, keeping only patches that play in tune and do not
/// clash; the part number picks among what is left. Drums have their own table.
pub fn pick(genre: &str, role: &str, part: usize, bpm: f64) -> (&'static str, &'static str) {
    if role == "drums" {
        return ("drums", kit_for(genre, "", bpm));
    }
    let from_genre = genre_candidates(genre, role).map(|l| safe_list(role, l)).filter(|l| l.iter().all(|(p, n)| pair_ok(role, p, n)));
    let list = match from_genre {
        Some(l) if !l.is_empty() => l,
        _ => safe_list(role, candidates(role)),
    };
    let list: Vec<(&'static str, &'static str)> = if acoustic_genre(genre) && list.iter().any(|x| x.0 != "nova") { list.into_iter().filter(|x| x.0 != "nova").collect() } else { list };
    list[part % list.len()]
}

/// genres that keep their acoustic / General MIDI sounds: Ling Nova never plays in them
pub fn acoustic_genre(genre: &str) -> bool {
    matches!(genre, "jazz" | "rock" | "folk" | "orchestral")
}

pub fn nova_for_part(genre: &str, role: &str, part: usize, seed: u64, poly: Option<bool>) -> Option<&'static str> {
    if role == "drums" || acoustic_genre(genre) {
        return None;
    }
    let cands: Vec<&'static str> = (0..3).filter_map(|k| pick_for_part(genre, role, part + k, seed, poly)).filter(|n| pair_ok(role, "nova", n) || (poly == Some(true) && nova_find(n).map_or(false, |p| !p.is_mono() && p.role == "chord"))).collect();
    let fit = |n: &&'static str| nova_find(n).map_or(true, |p| fits(p.is_mono(), poly));
    cands.iter().copied().find(|n| fit(&n)).or(cands.first().copied())
}

pub fn pick_seeded_part(genre: &str, role: &str, part: usize, bpm: f64, seed: u64, poly: Option<bool>) -> (String, String) {
    if let Some(n) = nova_for_part(genre, role, part, seed, poly) {
        return ("nova".into(), n.to_string());
    }
    let (p, n) = pick(genre, role, part, bpm);
    (p.to_string(), n.to_string())
}

const RECIPE_ROLES: [&str; 12] = ["arp", "pluck", "warm pad", "dark pad", "ambient pad", "stab chord", "riser", "texture", "sub bass", "rolling bass", "wobble bass", "growl bass"];

pub fn recipe_for_part(genre: &str, role: &str, part: usize, seed: u64, words: &str, avoid: &[String], poly: Option<bool>) -> Option<(String, String)> {
    if acoustic_genre(genre) || !RECIPE_ROLES.contains(&role) || genre.trim().is_empty() {
        return None;
    }
    let lw = format!(" {} ", words.to_lowercase());
    let extra: String = lw.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2 && !role.split(' ').any(|r| r == *w)).collect::<Vec<_>>().join(" ");
    let extra = format!(" {extra} ");
    let asks = |r: &Recipe| r.styles.iter().chain(r.tags.iter()).any(|s| s.len() > 2 && extra.contains(&format!(" {s} ")));
    let voiced = |r: &Recipe| r.mono.map_or(true, |m| fits(m, poly));
    let ranked: Vec<(f64, &Recipe)> = rank(role, genre, words, -1.0).into_iter().filter(|(_, r)| genre_fit(r, genre) >= 0.8 && !avoid.contains(&r.id) && voiced(r)).collect();
    let asked: Vec<(f64, &Recipe)> = ranked.iter().copied().filter(|(_, r)| asks(r)).collect();
    if role.contains("bass") && asked.is_empty() && !(genre == "trap" && role == "sub bass") {
        return None;
    }
    let pool = if asked.is_empty() { ranked } else { asked };
    let top = pool.first()?.0;
    let close: Vec<&Recipe> = pool.iter().filter(|(sc, _)| *sc >= top - 1.0).map(|(_, r)| *r).collect();
    let mut rng = Rng::new(seed.wrapping_add(part as u64 * 7919) ^ 0x5EC1_9E5);
    let r = close[(rng.next() % close.len() as u64) as usize];
    Some((r.id.clone(), r.name.clone()))
}

/// One pick: the dialog's plugin kind, the sound's label as the dialog lists it, the choice string the import takes, and the source in
/// words for the reason line.
#[derive(Clone, Debug, PartialEq)]
pub struct Pick {
    pub plugin: String,
    pub label: String,
    pub value: String,
    pub source: String,
    /// pick_mono: Some(true) a mono / legato Nova voice, Some(false) a poly one, None not a Nova sound
    pub mono: Option<bool>,
}

/// a (plugin, name) from the role tables as the catalogue lists it
pub fn resolve(cat: &[Sound], plugin: &str, name: &str) -> Pick {
    if plugin == "auto" {
        return Pick { plugin: "auto".into(), label: String::new(), value: "auto".into(), source: "General MIDI (soundfont or built-in)".into(), mono: None };
    }
    match find_sound(cat, plugin, name) {
        Some(s) => Pick { plugin: s.kind.clone(), label: s.label.clone(), value: s.value.clone(), source: s.why(), mono: s.mono },
        None => {
            let (value, mono) = if plugin == "recipe" {
                (format!("recipe:{name}"), data().recipes.iter().find(|r| r.id == name.trim()).and_then(|r| r.mono))
            } else {
                match song_find_patch(plugin, name) {
                    Some(p) => (p.2.clone(), p.3),
                    None => (format!("kind:{plugin}"), data().kinds.iter().find(|k| k.0 == plugin && k.1 == name).and_then(|k| k.2)),
                }
            };
            Pick { plugin: plugin.to_string(), label: name.to_string(), value, source: format!("{plugin}: {name}"), mono }
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub fn pick_full_part(cat: &[Sound], genre: &str, role: &str, part: usize, bpm: f64, seed: u64, words: &str, avoid: &mut Vec<String>, poly: Option<bool>) -> Pick {
    if role == "drums" {
        if matches!(genre, "orchestral" | "cinematic") {
            return resolve(cat, "auto", "");
        }
        let kit = kit_for(genre, words, bpm);
        return resolve(cat, "drums", kit);
    }
    if let Some((id, _)) = recipe_for_part(genre, role, part, seed, words, &avoid[..], poly) {
        let p = resolve(cat, "recipe", &id);
        avoid.push(id);
        return p;
    }
    let (plugin, name) = pick_seeded_part(genre, role, part, bpm, seed, poly);
    resolve(cat, &plugin, &name)
}

pub struct Choice {
    pub part: usize,
    pub role: String,
    pub plugin: String,
    pub patch: String,
    pub value: String,
    pub why: String,
}
pub struct Reply {
    pub style: String,
    pub parts: Vec<(usize, String)>,
    pub samples: Vec<(usize, String)>,
}

fn quoted_after(text: &str, key: &str) -> Option<String> {
    let k = text.find(key)? + key.len();
    let after = &text[k..];
    let q1 = after.find('"')?;
    let q2 = after[q1 + 1..].find('"')?;
    Some(after[q1 + 1..q1 + 1 + q2].to_string())
}

/// Read the model's answer. Tolerant on purpose: a JSON object when it is valid, otherwise any `"part": N ... "role": "x"`
/// pairs found in the text, so a slightly broken answer still yields every role the model did give.
pub fn parse_reply(raw: &str) -> Reply {
    let mut text = raw.to_string();
    while let (Some(a), Some(b)) = (text.find("<think>"), text.find("</think>")) {
        if b < a {
            break;
        }
        text.replace_range(a..b + "</think>".len(), "");
    }
    let mut r = Reply { style: String::new(), parts: vec![], samples: vec![] };
    if let (Some(a), Some(b)) = (text.find('{'), text.rfind('}')) {
        if b > a {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text[a..=b]) {
                r.style = v.get("style").and_then(|s| s.as_str()).unwrap_or("").to_string();
                if let Some(arr) = v.get("parts").and_then(|p| p.as_array()) {
                    for p in arr {
                        let part = p.get("part").and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f as u64)).or_else(|| x.as_str().and_then(|s| s.trim().parse().ok())));
                        let role = p.get("role").or_else(|| p.get("instrument")).and_then(|x| x.as_str());
                        if let (Some(part), Some(role)) = (part, role) {
                            r.parts.push((part as usize, role.to_string()));
                        }
                        if let (Some(part), Some(sample)) = (part, p.get("sample").and_then(|x| x.as_str())) {
                            r.samples.push((part as usize, sample.to_string()));
                        }
                    }
                }
                if !r.parts.is_empty() {
                    return r;
                }
            }
        }
    }
    let mut pos = 0;
    while let Some(i) = text[pos..].find("\"part\"") {
        let from = pos + i + 6;
        let rest = &text[from..];
        let seg = &rest[..rest.find("\"part\"").unwrap_or(rest.len())];
        let digits: String = seg.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
        if let (Ok(n), Some(role)) = (digits.parse::<usize>(), quoted_after(seg, "\"role\"")) {
            r.parts.push((n, role));
            if let Some(smp) = quoted_after(seg, "\"sample\"") {
                r.samples.push((n, smp));
            }
        }
        pos = from;
    }
    r.style = quoted_after(&text, "\"style\"").unwrap_or_default();
    r
}

/// like `choose_for`, rolled by `seed`: the Nova presets (and the parts the model gave no role) differ from import to import
pub fn choose_seeded(mid: &ImportedMidi, reply: &Reply, genre: &str, seed: u64) -> Vec<Choice> {
    let bpm = mid.bpm.unwrap_or(0.0);
    let melodic = mid.tracks.iter().filter(|t| t.samples == 0 && t.program.is_some()).count();
    let cap = (melodic / 3).max(2);
    let mut used: alloc::collections::BTreeMap<&'static str, usize> = Default::default();
    let cat = catalogue();
    let mut taken: Vec<String> = vec![];
    mid.tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.samples == 0)
        .map(|(i, t)| {
            let from_model = reply.parts.iter().find(|(p, _)| *p == i).and_then(|(_, r)| resolve_role(r));
            let acoustic = matches!(genre, "orchestral" | "cinematic" | "folk" | "jazz") && t.program.map_or(false, |p| p < 80);
            let from_model = if acoustic { None } else { from_model };
            if t.sampler && t.percussive {
                let words = sample_words(t, reply, i);
                return Choice { part: i, role: "drum sample".to_string(), plugin: "lib".to_string(), patch: words.clone(), value: format!("lib:{words}"), why: format!("drum sample: \"{words}\" from the library, else its own sample") };
            }
            let med = median_key(t);
            let pp = part_poly(t);
            let poly = if t.program.is_none() { None } else { pp.wants_poly() };
            let chordy = pp.is_poly() && pp.max >= 3;
            let from_model = match from_model {
                Some(r) if chordy && r.contains("lead") => None,
                x => x,
            };
            let (role, by_model) = match (t.program.is_none(), from_model) {
                (true, _) => ("drums", true),
                (false, Some("drums")) | (false, None) => (guess_role(t), false),
                (false, Some(r)) => {
                    let bassy = r.contains("bass");
                    let wrong_register = (bassy && med >= 60) || (!bassy && med > 0 && med < 43);
                    if wrong_register || used.get(r).copied().unwrap_or(0) >= cap {
                        (guess_role(t), false)
                    } else {
                        (r, true)
                    }
                },
            };
            let role: &'static str = if chordy && role.contains("lead") {
                let avg = t.notes.iter().map(|x| x.len).sum::<f64>() / t.notes.len().max(1) as f64;
                if avg > 1.5 {
                    "warm pad"
                } else {
                    "stab chord"
                }
            } else {
                role
            };
            if !t.program.is_none() {
                *used.entry(role).or_insert(0) += 1;
            }
            let words = format!("{} {} {}", t.name, t.plugin, reply.style);
            let p = pick_full_part(cat, genre, role, i, bpm, seed, &words, &mut taken, poly);
            let voice = match (p.mono, poly) {
                (Some(m), Some(pl)) => format!(" ({} part, {} voice{})", if pl { "poly" } else { "mono" }, if m { "mono" } else { "poly" }, if m && pl { ": set to poly on import" } else { "" }),
                _ => String::new(),
            };
            let why = format!("{role}{} - {}{voice}", if by_model { "" } else { " (guessed from name and range)" }, p.source);
            Choice { part: i, role: role.to_string(), plugin: p.plugin, patch: p.label, value: p.value, why }
        })
        .collect()
}

fn median_key(t: &ImportedTrack) -> u8 {
    let mut k: Vec<u8> = t.notes.iter().map(|n| n.key).collect();
    k.sort_unstable();
    k.get(k.len() / 2).copied().unwrap_or(0)
}

fn part(name: &str, program: Option<u8>, notes: Vec<Note>) -> ImportedTrack {
    ImportedTrack { name: name.into(), plugin: String::new(), program, notes, samples: 0, sampler: false, percussive: false }
}

/// One worked example (question, answer) built with the same code as the real question, so the shape always matches.
pub fn example() -> (String, String) {
    let kit: Vec<Note> = (0..64).flat_map(|b| [36u8, 42, 38, 42].into_iter().enumerate().map(move |(i, k)| Note::new(b as f64 + i as f64 * 0.25, 0.1, k, 0.8))).collect();
    let bass: Vec<Note> = (0..64).map(|b| Note::new(b as f64 * 0.5, 0.3, 36 + (b % 4) as u8 * 2, 0.9)).collect();
    let chords: Vec<Note> = (0..8).flat_map(|b| [52u8, 59, 64, 67].into_iter().map(move |k| Note::new(b as f64 * 4.0, 3.8, k, 0.7))).collect();
    let lead: Vec<Note> = (0..32).map(|b| Note::new(b as f64, 0.5, 72 + (b % 5) as u8, 0.85)).collect();
    let arp: Vec<Note> = (0..128).map(|b| Note::new(b as f64 * 0.25, 0.15, 60 + (b % 4) as u8 * 4, 0.7)).collect();
    let mid = ImportedMidi { tracks: vec![part("Kit", None, kit), part("Bass", Some(38), bass), part("Chords", Some(89), chords), part("Melody", Some(80), lead), part("Part 5", Some(0), arp)], bpm: Some(126.0), length_beats: 32.0 };
    let q = prompt("example.mid", &mid);
    let a = r#"{"style": "house", "parts": [{"part": 0, "role": "drums"}, {"part": 1, "role": "rolling bass"}, {"part": 2, "role": "warm pad"}, {"part": 3, "role": "supersaw lead"}, {"part": 4, "role": "arp"}]}"#.to_string();
    (q, a)
}

/// The worked example for a genre: a bass-music song for the club genres, else the house song of `example`.
pub fn example_for(genre: &str) -> (String, String) {
    if !edm(genre) {
        return example();
    }
    let kit: Vec<Note> = (0..32).flat_map(|b| [(0.0, 36u8), (1.0, 38), (0.5, 42), (1.5, 42)].into_iter().map(move |(o, k)| Note::new(b as f64 * 2.0 + o, 0.1, k, 0.85))).collect();
    let wob: Vec<Note> = (0..32).map(|b| Note::new(b as f64 * 2.0, 1.5, 40 + (b % 3) as u8, 0.9)).collect();
    let sub: Vec<Note> = (0..16).map(|b| Note::new(b as f64 * 4.0, 3.5, 28 + (b % 2) as u8 * 3, 0.85)).collect();
    let lead: Vec<Note> = (0..32).map(|b| Note::new(b as f64 * 2.0, 1.0, 74 + (b % 5) as u8, 0.85)).collect();
    let pluck: Vec<Note> = (0..128).map(|b| Note::new(b as f64 * 0.5, 0.2, 64 + (b % 4) as u8 * 3, 0.7)).collect();
    let pad: Vec<Note> = (0..8).flat_map(|b| [52u8, 55, 59, 62].into_iter().map(move |k| Note::new(b as f64 * 8.0, 7.8, k, 0.6))).collect();
    let mid = ImportedMidi { tracks: vec![part("Drums", None, kit), part("Wub", Some(38), wob), part("Low", Some(38), sub), part("Lead", Some(81), lead), part("Seq", Some(5), pluck), part("Atmos", Some(89), pad)], bpm: Some(140.0), length_beats: 64.0 };
    let q = prompt("example.mid", &mid);
    let a = r#"{"style": "dubstep", "parts": [{"part": 0, "role": "drums"}, {"part": 1, "role": "wobble bass"}, {"part": 2, "role": "sub bass"}, {"part": 3, "role": "supersaw lead"}, {"part": 4, "role": "pluck"}, {"part": 5, "role": "warm pad"}]}"#.to_string();
    (q, a)
}

/// The first question (GenreBrain): what kind of music is this?
pub fn genre_prompt(file: &str, mid: &ImportedMidi) -> String {
    format!("{}\nGenres to choose from: {}.\nWhat genre is this song? Answer with the genre only, as JSON like {{\"genre\": \"house\"}}.", describe(file, mid), GENRES.join(", "))
}

/// the genre a model named (exact, then containing), else `None`
pub fn parse_genre(reply: &str) -> Option<&'static str> {
    let l = reply.to_lowercase();
    let word = l.split("\"genre\"").nth(1).unwrap_or(&l).to_string();
    let mut best: Option<&'static str> = None;
    for g in GENRES {
        if word.contains(g) && best.map_or(true, |b| g.len() > b.len()) {
            best = Some(g);
        }
    }
    best
}

/// The question for the model: the parts, then the roles it may answer with.
pub fn prompt(file: &str, mid: &ImportedMidi) -> String {
    let drums = mid.tracks.iter().any(|t| t.percussive);
    format!(
        "{}\nRoles to choose from: {}.\nGive the role of every part. Use a variety of roles that fit together as one song.{}",
        describe(file, mid),
        ROLES.join(", "),
        if drums { "\nFor a drum or percussion part also give \"sample\": two or three words to look for a matching drum sample with in a sample library (like \"crash cymbal\", \"snare\", \"closed hat\", \"kick\", \"low tom\")." } else { "" }
    )
}

/// words to search a sample library with for a percussive part: the model's, else made from the part's own name
pub fn sample_words(t: &ImportedTrack, reply: &Reply, part: usize) -> String {
    if let Some((_, w)) = reply.samples.iter().find(|(p, _)| *p == part) {
        let w: String = w.chars().filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-').collect::<String>().trim().to_lowercase();
        if !w.is_empty() && w.len() < 40 {
            return w;
        }
    }
    t.name.chars().filter(|c| c.is_alphabetic() || *c == ' ' || *c == '-').collect::<String>().trim().to_lowercase()
}
