//! Host-runtime builtins the music / crypto games call (Crypto Donuts, Karaoke Hero and the programs
//! in ling/examples): the microphone (`mic_*`, `music_mic_pitch`), note names, MIDI files as note bars,
//! torus-knot fingerprints (`knot_points` / `knot_label`) and the line-drawn ui_* widgets. Semantics
//! follow `ling/src/runtime/mod.rs`. Reached from the tail of [`crate::lingapp::dispatch`].
//!
//! The microphone is mixer.rs's capture: it stays off until someone is signed in, stops 5 s after the
//! last read (a parked app), and here also the moment the app that opened it ends. Reads go through
//! `mixer::audio_in_since`, so they never take samples away from LingStationX's recorder, and never
//! return anything recorded before this app's `mic_open`. The Pi has no capture path: no microphone.

use alloc::string::String;
use alloc::vec::Vec;

use crate::gamedsp::{midi_notes, note_name, Note};
use crate::lingrt::{boolean, list_from, mk_str, num, to_f64, to_string, UNIT};

fn f(args: &[u64], i: usize, d: f64) -> f64 {
    args.get(i).map(|&v| to_f64(v)).unwrap_or(d)
}

fn s(args: &[u64], i: usize) -> String {
    args.get(i).map(|&v| to_string(v)).unwrap_or_default()
}

// ── microphone ───────────────────────────────────────────────────────────────

struct Mic {
    /// The app that opened it (appres.rs uid).
    owner: u32,
    open: bool,
    /// Another program was recording already: leave the capture running at the end.
    shared: bool,
    /// Capture frame at `mic_open`: nothing older is ever read.
    first: u64,
    /// Next frame `mic_capture` takes.
    next: u64,
    /// What `mic_capture` collected (mono, 48 kHz, the last 2 s).
    rec: Vec<f32>,
}

static mut MIC: Mic = Mic { owner: 0, open: false, shared: false, first: 0, next: 0, rec: Vec::new() };
const REC_MAX: usize = 96_000;
/// The window pitch and level are measured over (64 ms).
const WIN: usize = 3072;

/// The running app's open microphone (not one another app left open).
fn mic() -> Option<&'static mut Mic> {
    let m = unsafe { &mut *(&raw mut MIC) };
    (m.open && m.owner == crate::appres::owner()).then_some(m)
}

#[cfg(target_arch = "x86_64")]
fn mic_open() -> bool {
    use crate::drivers::mixer;
    let who = crate::appres::owner();
    let m = unsafe { &mut *(&raw mut MIC) };
    let again = m.open && m.owner == who;
    if m.open && !again {
        mic_shut();
    }
    let busy = mixer::capture_in_use();
    if !mixer::audio_in_start() {
        if !busy && !again {
            mixer::audio_in_stop(); // nothing keeps asking for a microphone that is not there
        }
        return false;
    }
    if !again {
        let at = mixer::audio_in_since(u64::MAX, 0).1;
        *m = Mic { owner: who, open: true, shared: busy, first: at, next: at, rec: Vec::new() };
    }
    true
}

#[cfg(not(target_arch = "x86_64"))]
fn mic_open() -> bool {
    false
}

fn mic_shut() {
    let m = unsafe { &mut *(&raw mut MIC) };
    #[cfg(target_arch = "x86_64")]
    if m.open && !m.shared {
        crate::drivers::mixer::audio_in_stop();
    }
    m.open = false;
    m.rec = Vec::new();
}

/// Captured mono samples from frame `from` on, at most the newest `max`, and the frame after them.
#[cfg(target_arch = "x86_64")]
fn since(from: u64, max: usize) -> (Vec<f32>, u64) {
    crate::drivers::mixer::audio_in_since(from, max)
}
#[cfg(not(target_arch = "x86_64"))]
fn since(from: u64, _max: usize) -> (Vec<f32>, u64) {
    (Vec::new(), from)
}

fn mic_window() -> Vec<f32> {
    mic().map(|m| since(m.first, WIN).0).unwrap_or_default()
}

/// App `uid` ended (appres.rs): its microphone goes off and what it recorded is dropped.
pub fn app_ended(uid: u32) {
    let m = unsafe { &*(&raw const MIC) };
    if m.open && m.owner == uid {
        mic_shut();
    }
}

// ── MIDI files: one entry per path, the index is the handle ──────────────────

static mut MIDIS: Vec<(String, Vec<Note>)> = Vec::new();

fn midi_load(path: &str) -> f64 {
    let all = unsafe { &mut *(&raw mut MIDIS) };
    let key = crate::vfs::resolve(path);
    let Some(notes) = crate::vfs::read(path).and_then(|b| midi_notes(&b)) else { return -1.0 };
    match all.iter().position(|m| m.0 == key) {
        Some(i) => {
            all[i].1 = notes;
            i as f64
        },
        None => {
            all.push((key, notes));
            (all.len() - 1) as f64
        },
    }
}

fn midi(args: &[u64]) -> &'static [Note] {
    let id = f(args, 0, -1.0);
    let all = unsafe { &*(&raw const MIDIS) };
    if id < 0.0 {
        return &[];
    }
    all.get(id as usize).map(|m| &m.1[..]).unwrap_or(&[])
}

// ── widgets: drawn with lingapp's own pen calls ──────────────────────────────

fn pen(c: u32) {
    let ch = |sh: u32| num(((c >> sh) & 255) as f64);
    let _ = crate::lingapp::dispatch(b"set_color", &[ch(16), ch(8), ch(0)]);
}

fn line(x0: f64, y0: f64, x1: f64, y1: f64) {
    let _ = crate::lingapp::dispatch(b"draw_line", &[num(x0), num(y0), num(x1), num(y1)]);
}

fn poly(pts: &[(f64, f64)]) {
    let l = list_from(pts.iter().flat_map(|p| [num(p.0), num(p.1)]).collect());
    let _ = crate::lingapp::dispatch(b"draw_poly", &[l]);
}

fn rect(x: f64, y: f64, w: f64, h: f64) {
    if w > 0.0 && h > 0.0 {
        poly(&[(x, y), (x + w, y), (x + w, y + h), (x, y + h)]);
    }
}

/// The ui_* theme's colour `t`: 0 primary, 2 track, 5 background.
fn themed(t: usize) -> u32 {
    let th = crate::compat::theme();
    (0..3).fold(0, |c, k| c << 8 | th[t * 3 + k].clamp(0.0, 255.0) as u32)
}

/// The colour in arguments `i..i+3`, else the theme's primary.
fn color(args: &[u64], i: usize) -> u32 {
    if args.len() < i + 3 {
        return themed(0);
    }
    (0..3).fold(0, |c, k| c << 8 | f(args, i + k, 0.0).clamp(0.0, 255.0) as u32)
}

fn shade(c: u32, k: f64) -> u32 {
    let ch = |sh: u32| ((((c >> sh) & 255) as f64 * k) as u32) << sh;
    ch(16) | ch(8) | ch(0)
}

fn bevel(x: f64, y: f64, w: f64, h: f64, b: f64) -> [(f64, f64); 8] {
    let b = b.min(w * 0.5).min(h * 0.5);
    let (r, d) = (x + w, y + h);
    [(x + b, y), (r - b, y), (r, y + b), (r, d - b), (r - b, d), (x + b, d), (x, d - b), (x, y + b)]
}

fn outline(p: &[(f64, f64)]) {
    for i in 0..p.len() {
        let (a, b) = (p[i], p[(i + 1) % p.len()]);
        line(a.0, a.1, b.0, b.1);
    }
}

fn counter(x: f64, y: f64, w: f64, h: f64, value: f64, digits: usize, on: u32, off: u32) {
    const SEG: [u8; 10] = [0x7E, 0x30, 0x6D, 0x79, 0x33, 0x5B, 0x5F, 0x70, 0x7F, 0x7B];
    let (t, mut v) = (w * 0.12, libm::fabs(value) as u64);
    for i in (0..digits).rev() {
        let mask = SEG[(v % 10) as usize];
        v /= 10;
        let dx = x + i as f64 * w * 1.35;
        let (mid, up) = (y + h * 0.5, h * 0.5 - 1.5 * t);
        let bars = [
            (dx + t, mid - 0.5 * t, w - 2.0 * t, t),
            (dx, y + t, t, up),
            (dx, mid + 0.5 * t, t, up),
            (dx + t, y + h - t, w - 2.0 * t, t),
            (dx + w - t, mid + 0.5 * t, t, up),
            (dx + w - t, y + t, t, up),
            (dx + t, y, w - 2.0 * t, t),
        ];
        for (bit, r) in bars.iter().enumerate() {
            pen(if mask >> bit & 1 == 1 { on } else { off });
            rect(r.0, r.1, r.2, r.3);
        }
    }
}

/// The builtins this module implements; `None` for any other name.
pub fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    let (x, y, w, h) = (f(args, 0, 0.0), f(args, 1, 0.0), f(args, 2, 0.0), f(args, 3, 0.0));
    Some(match name {
        b"mic_open" => num(mic_open() as i32 as f64),
        b"mic_close" => {
            if mic().is_some() {
                mic_shut();
            }
            UNIT
        },
        b"mic_rms" => {
            let v = mic_window();
            num(libm::sqrt(v.iter().map(|&a| (a * a) as f64).sum::<f64>() / v.len().max(1) as f64))
        },
        b"mic_peak" => num(mic_window().iter().fold(0.0f32, |m, a| m.max(a.abs())) as f64),
        b"music_mic_pitch" => num(crate::gamedsp::pitch_48k(&mic_window()) as f64),
        // what came in since the last call joins the recording (the last 2 s are kept)
        b"mic_capture" => num(match mic() {
            Some(m) => {
                let (v, at) = since(m.next, REC_MAX);
                m.next = at;
                m.rec.extend_from_slice(&v);
                let extra = m.rec.len().saturating_sub(REC_MAX);
                m.rec.drain(..extra);
                m.rec.len() as f64
            },
            None => 0.0,
        }),
        b"mic_clear" => {
            if let Some(m) = mic() {
                m.rec.clear();
                m.next = since(u64::MAX, 0).1;
            }
            num(0.0)
        },
        b"mic_seed" => {
            let b: Vec<u8> = mic().map(|m| m.rec.iter().flat_map(|a| a.to_le_bytes()).collect()).unwrap_or_default();
            mk_str(&ling_crypto::geo::holo_hash(&b).iter().map(|x| alloc::format!("{x:02x}")).collect::<String>())
        },
        b"music_note_name" => mk_str(&note_name(x)),
        b"music_midi_load" => num(midi_load(&s(args, 0).replace('\\', "/"))),
        b"music_midi_count" => num(midi(args).len() as f64),
        b"music_midi_notes" => list_from(midi(args).iter().flat_map(|n| [num(n.time), num(n.key as f64)]).collect()),
        b"music_midi_bars" => list_from(midi(args).iter().flat_map(|n| [num(n.time), num(n.key as f64), num(n.dur)]).collect()),
        b"music_fft" => {
            let bands = f(args, 1, 16.0).clamp(1.0, 256.0) as usize;
            let v = if x < 0.0 { alloc::vec![0.0f32; bands] } else { crate::drivers::sfx::fft_groups(x as usize, 2048, bands) };
            list_from(v.into_iter().map(|a| num(a as f64)).collect())
        },
        b"knot_points" => {
            let k = ling_crypto::geo::KnotShape::from_bytes(s(args, 0).as_bytes());
            list_from(k.points.iter().flatten().map(|&c| num(c as f64)).collect())
        },
        b"knot_label" => mk_str(&ling_crypto::geo::KnotShape::from_bytes(s(args, 0).as_bytes()).label()),
        b"ui_hot" => {
            let (mx, my) = crate::lingapp::app_mouse_xy();
            boolean(mx >= x && mx <= x + w && my >= y && my <= y + h)
        },
        // corner brackets in the pen colour
        b"ui_frame" => {
            let l = f(args, 4, 14.0).min(w * 0.5).min(h * 0.5);
            for (cx, cy, dx, dy) in [(x, y, l, l), (x + w, y, -l, l), (x, y + h, l, -l), (x + w, y + h, -l, -l)] {
                line(cx, cy, cx + dx, cy);
                line(cx, cy, cx, cy + dy);
            }
            UNIT
        },
        b"ui_bar" | b"ui_panel" | b"ui_counter" => {
            let keep = crate::lingapp::gfx_color();
            match name {
                b"ui_bar" => {
                    let frac = (f(args, 4, 0.0) / f(args, 5, 1.0).max(1e-6)).clamp(0.0, 1.0);
                    pen(themed(2));
                    outline(&[(x, y), (x + w, y), (x + w, y + h), (x, y + h)]);
                    pen(color(args, 6));
                    rect(x + 1.0, y + 1.0, w * frac - 2.0, h - 2.0);
                },
                b"ui_panel" => {
                    let (b, c) = (f(args, 4, 12.0), color(args, 5));
                    let (p, hb) = (bevel(x, y, w, h, b), 16f64.min(h * 0.25));
                    pen(themed(5));
                    poly(&p);
                    pen(shade(c, 0.35));
                    poly(&[(x + b, y), (x + w * 0.4, y), (x + w * 0.4 - 6.0, y + hb), (x + b, y + hb)]);
                    pen(c);
                    outline(&p);
                    line(x + b, y + hb, x + w - b, y + hb);
                },
                _ => counter(x, y, w, h, f(args, 4, 0.0), f(args, 5, 4.0).clamp(1.0, 18.0) as usize, color(args, 6), shade(themed(2), 0.5)),
            }
            pen(keep);
            UNIT
        },
        _ => return None,
    })
}
