//! The accessibility suite: a screen reader, reading aloud, dictation and live captions. All of it
//! runs on this machine (crates ling-speech and ling-tts); nothing is sent anywhere, and nothing
//! heard or read is written to disk. Every tool is OFF until its owner switches it on in
//! Settings > Accessibility (kept in their home: Programs/LingOS/a11y.conf).
//!
//! What keeps it safe:
//!  - **Listening needs a signed-in, unlocked session.** Dictation and captions stop, and what they
//!    heard is wiped, the moment the screen locks; mixer.rs refuses the microphone itself then, so
//!    no bug here can open it at the sign-in screen.
//!  - **Passwords are neither spoken nor dictated.** In a password box a key says "star", dictated
//!    text is refused, and text drawn while a program shows a password (`a11y_quiet`) is not kept.
//!  - **Dictated text is only text**: no Enter, no control characters, so it never runs a command.
//!    It goes to the program that had the screen when the person spoke, or nowhere.
//!  - **A sign is on the screen the whole time the microphone is on** (drawn by the kernel, over
//!    every program).
//!  - At the sign-in screen only the instant voice works, only if it was switched on there (its
//!    switch, or Ctrl+Alt+S). It speaks; it hears nothing.
//!
//! The screen reader needs no help from programs: while it is on, the text every program draws is
//! noted with its place (one frame's worth, in memory). It says what the pointer rests on, what is
//! typed, and steps through the lines of the screen with Ctrl+Alt+Up / Down; Ctrl+Alt+Enter clicks
//! the line it is on.

use crate::arch::timer::now_ms;
use crate::drivers::{ime, mixer, sfx};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use ling_speech::{quick, stt};

// ── settings ──

#[derive(Clone, Copy, Default)]
struct Conf {
    reader: bool,
    aloud: bool,
    /// reading aloud with the natural (Qwen) voice
    natural: bool,
    dictation: bool,
    captions: bool,
    /// words a minute
    rate: f32,
    /// the voice: 0 a man's, 0.5 androgynous, 1 a woman's
    voice: f32,
    /// index into LANGS: what reading, dictation and captions expect
    lang: usize,
}

/// The languages offered in Settings (code, its own name). The natural voice has all but Thai.
const LANGS: [(&str, &str); 12] = [
    ("auto", "Automatic"),
    ("en", "English"),
    ("zh", "中文"),
    ("th", "ไทย"),
    ("ko", "한국어"),
    ("ja", "日本語"),
    ("es", "Español"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("it", "Italiano"),
    ("pt", "Português"),
    ("ru", "Русский"),
];

fn lang() -> &'static str {
    LANGS[conf().lang.min(LANGS.len() - 1)].0
}

static mut CONF: Conf = Conf { reader: false, aloud: false, natural: false, dictation: false, captions: false, rate: 190.0, voice: 0.5, lang: 0 };
/// The voice at the sign-in screen (for the machine: no one is signed in there).
static mut LOGIN: Option<bool> = None;
const LOGIN_PATH: &str = "/a11y-login";

fn conf() -> &'static mut Conf {
    unsafe { &mut *(&raw mut CONF) }
}

fn unlocked() -> bool {
    crate::keyring::at_screen()
}

fn login_voice() -> bool {
    unsafe {
        if LOGIN.is_none() && crate::fs::lingfs::is_mounted() {
            let mut b = [0u8; 8];
            LOGIN = Some(matches!(crate::fs::lingfs::read_file_all(LOGIN_PATH, &mut b), Ok(Some(n)) if b[..n].starts_with(b"on")));
        }
        LOGIN.unwrap_or(false)
    }
}

/// Is the screen reader on right now (the person's switch, or the sign-in screen's)?
pub fn reading() -> bool {
    if unlocked() {
        conf().reader
    } else {
        login_voice()
    }
}

fn conf_path() -> String {
    format!("{}/Programs/LingOS/a11y.conf", crate::vfs::home())
}

/// The signed-in person's choices (after sign-in). No file: everything off.
pub fn load() {
    // (right after sign-in: the desktop says "screen unlocked" a frame later)
    if !crate::keyring::is_unlocked() {
        return;
    }
    let mut c = Conf { rate: 190.0, voice: 0.5, ..Default::default() };
    if let Some(b) = crate::vfs::read(&conf_path()) {
        for l in core::str::from_utf8(&b).unwrap_or("").lines() {
            let Some((k, v)) = l.split_once('=') else { continue };
            let on = v == "1";
            match k {
                "reader" => c.reader = on,
                "aloud" => c.aloud = on,
                "natural" => c.natural = on,
                "dictation" => c.dictation = on,
                "captions" => c.captions = on,
                "voice" => c.voice = v.parse().unwrap_or(50.0f32).clamp(0.0, 100.0) / 100.0,
                "lang" => c.lang = LANGS.iter().position(|l| l.0 == v).unwrap_or(0),
                "rate" => c.rate = v.parse().unwrap_or(190.0f32).clamp(80.0, 450.0),
                _ => {},
            }
        }
    }
    // the voice used to sign in stays on for this session: switching it off there is one key
    if login_voice() {
        c.reader = true;
    }
    *conf() = c;
}

fn save() {
    let c = conf();
    let home = crate::vfs::home();
    crate::vfs::mkdir(&format!("{home}/Programs"));
    crate::vfs::mkdir(&format!("{home}/Programs/LingOS"));
    let t = format!(
        "reader={}\naloud={}\nnatural={}\ndictation={}\ncaptions={}\nrate={}\nvoice={}\nlang={}\n",
        c.reader as u8, c.aloud as u8, c.natural as u8, c.dictation as u8, c.captions as u8, c.rate as u32, (c.voice * 100.0 + 0.5) as u32, lang()
    );
    crate::vfs::write(&conf_path(), t.as_bytes());
}

fn get(what: &str) -> bool {
    let c = conf();
    match what {
        "login" => login_voice(),
        "reader" => reading(),
        _ if !unlocked() => false,
        "aloud" => c.aloud,
        "natural" => c.natural,
        "dictation" => c.dictation,
        "captions" => c.captions,
        "listening" => unsafe { LISTEN },
        _ => false,
    }
}

/// A switch (Settings, the sign-in screen, a shortcut). Locked: only the sign-in voice.
fn set(what: &str, on: bool) {
    if what == "login" {
        unsafe { LOGIN = Some(on) };
        let _ = crate::fs::lingfs::write_file_any(LOGIN_PATH, if on { b"on" } else { b"off" });
        return;
    }
    if !unlocked() {
        return;
    }
    let c = conf();
    match what {
        "reader" => {
            c.reader = on;
            if !on {
                hush();
                unsafe { *(&raw mut HOVER) = (0, 0, 0, String::new()) };
                // off means off: the sign-in voice would bring it back at every unlock
                if login_voice() {
                    set("login", false);
                }
            }
        },
        "aloud" => {
            c.aloud = on;
            if !on {
                aloud_stop();
            }
        },
        "natural" => {
            c.natural = on;
            if !on {
                aloud_stop();
            }
        },
        "dictation" => {
            c.dictation = on;
            if !on {
                listen(false);
                // nothing already heard is typed any more
                unsafe {
                    (*(&raw mut WORDS)).clear();
                    (*(&raw mut QUEUE)).retain(|j| !j.0);
                }
            }
        },
        "captions" => {
            c.captions = on;
            unsafe {
                (*(&raw mut CAPTION)).0.clear();
                (*(&raw mut QUEUE)).retain(|j| j.0);
            }
        },
        "all" if !on => {
            for w in ["dictation", "captions", "natural", "aloud", "reader", "login"] {
                set(w, false);
            }
            hush();
            return;
        },
        _ => return,
    }
    save();
}

// ── the instant voice ──

/// The sound speaking now.
static mut VOICE: Option<usize> = None;

fn hush() {
    if let Some(s) = unsafe { VOICE.take() } {
        sfx::release(s);
    }
}

fn play_pcm(x: impl Iterator<Item = Vec<f32>>) {
    hush();
    let s = sfx::stream_open(quick::RATE as u32, false);
    for c in x {
        let pcm: Vec<i16> = c.iter().map(|v| (v.clamp(-1.0, 1.0) * 32000.0) as i16).collect();
        sfx::stream_push(s, &pcm);
    }
    sfx::stream_close(s);
    let _ = sfx::play(s, 1.0, 0.0, false, 1.0, false);
    unsafe { VOICE = Some(s) };
}

fn opts() -> quick::Opts {
    // (nobody is signed in at the sign-in screen: the plain voice)
    if !unlocked() {
        return quick::Opts { rate: 180.0, ..Default::default() };
    }
    quick::Opts { rate: conf().rate, lang: quick::Lang::from_code(lang()), ..Default::default() }.voice(conf().voice)
}

/// Say it now (what was being said stops).
pub fn say(t: &str) {
    let t: String = t.chars().take(400).collect();
    if !t.trim().is_empty() {
        play_pcm(quick::speak(&t, &opts()));
    }
}

// ── the text on the screen ──

#[derive(Clone)]
struct Item {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    t: String,
}

static mut NOW: Vec<Item> = Vec::new();
static mut SHOWN: Vec<Item> = Vec::new();
static mut QUIET: bool = false;

/// Is drawn text wanted at all? (asked by every text call: one flag when everything is off)
pub fn noting() -> bool {
    unsafe { NOTING && !QUIET }
}
static mut NOTING: bool = false;

/// A program drew `t` (screen pixels).
pub fn note(x: f64, y: f64, w: f64, h: f64, t: &str) {
    let n = unsafe { &mut *(&raw mut NOW) };
    if n.len() < 4000 && !t.trim().is_empty() {
        n.push(Item { x: x as i32, y: y as i32, w: w as i32, h: h as i32, t: t.chars().take(300).collect() });
    }
}

/// `a11y_quiet(on)`: text drawn until `off` is not kept (a password shown on request).
pub fn quiet(on: bool) {
    unsafe { QUIET = on };
}

/// The screen as lines, top to bottom: pieces side by side on one line are joined.
fn lines() -> Vec<Item> {
    let mut v = unsafe { (*(&raw const SHOWN)).clone() };
    v.sort_by_key(|i| (i.y + i.h / 2, i.x));
    let mut out: Vec<Item> = Vec::new();
    for i in v {
        let mid = i.y + i.h / 2;
        // the same text drawn twice (a shadow, fake bold) counts once
        if out.iter().rev().take(12).any(|o| o.t == i.t && (o.x - i.x).abs() < 4 && (o.y - i.y).abs() < 4) {
            continue;
        }
        match out.iter_mut().rev().take(12).find(|o| (o.y + o.h / 2 - mid).abs() <= i.h.min(o.h) / 2 && i.x >= o.x + o.w - 4 && i.x - (o.x + o.w) < i.h.max(12) * 2) {
            Some(o) => {
                if !o.t.ends_with(' ') && i.x - (o.x + o.w) > 2 {
                    o.t.push(' ');
                }
                o.t.push_str(&i.t);
                o.w = i.x + i.w - o.x;
            },
            None => out.push(i),
        }
    }
    out
}

/// Dots or stars standing for a password.
fn spoken(t: &str) -> String {
    let s = t.trim();
    if s.len() > 2 && s.chars().all(|c| matches!(c, '*' | '\u{2022}' | '\u{25cf}')) {
        return String::from("hidden");
    }
    s.to_string()
}

static mut REVIEW: Option<(i32, i32)> = None;

/// Ctrl+Alt+Up / Down: the line before / after the last one said.
fn step(down: bool) {
    let l = lines();
    let at = unsafe { REVIEW };
    let i = match at {
        None => l.first(),
        Some((x, y)) if down => l.iter().find(|i| (i.y, i.x) > (y, x)),
        Some((x, y)) => l.iter().rev().find(|i| (i.y, i.x) < (y, x)),
    };
    match i {
        Some(i) => {
            unsafe { REVIEW = Some((i.x, i.y)) };
            say(&spoken(&i.t));
        },
        None => say(if down { "end of screen" } else { "top of screen" }),
    }
}

/// A click the reader makes: the place and how many more frames (pressed, then released).
static mut CLICK: Option<(f64, f64, u8)> = None;

/// The pointer while the reader clicks for someone (lingapp's `mouse_state`).
pub fn pointer() -> Option<(f64, f64, u8)> {
    unsafe { CLICK.map(|(x, y, n)| (x, y, if n == 2 || n == 3 { 1 } else { 0 })) }
}

// ── shortcuts: Ctrl+Alt+ S reader, R read aloud, D dictation, C captions, Up / Down / Enter ──

pub fn hotkey(k: u8) -> bool {
    match k {
        b's' => {
            let on = !reading();
            let what = if unlocked() { "reader" } else { "login" };
            set(what, on);
            say(if on { "Screen reader on" } else { "Screen reader off" });
        },
        b'r' if tool("aloud", "Read aloud") => {
            if unsafe { ALOUD } {
                aloud_stop();
            } else {
                aloud_start();
            }
        },
        b'd' if tool("dictation", "Dictation") => listen(!unsafe { LISTEN }),
        b'c' if unlocked() => {
            let on = !conf().captions;
            set("captions", on);
            hint(if on { "Live captions on" } else { "Live captions off" });
        },
        b'u' if reading() => step(false),
        b'n' if reading() => step(true),
        b'\r' if reading() => {
            if let Some((x, y)) = unsafe { REVIEW } {
                if let Some(i) = lines().iter().find(|i| (i.x, i.y) == (x, y)) {
                    unsafe { CLICK = Some(((i.x + i.w.min(40) / 2) as f64, (i.y + i.h / 2) as f64, 4)) };
                }
            }
        },
        b's' | b'r' | b'd' | b'c' | b'u' | b'n' | b'\r' => {},
        _ => return false,
    }
    true
}

/// A shortcut of a tool that is switched off says so instead of doing anything.
fn tool(what: &str, name: &str) -> bool {
    if get(what) {
        return true;
    }
    if unlocked() {
        hint(&format!("{name} is off (Settings > Accessibility)"));
    }
    false
}

static mut HINT: (String, u64) = (String::new(), 0);

fn hint(t: &str) {
    unsafe { *(&raw mut HINT) = (t.to_string(), now_ms() + 3000) };
    if reading() {
        say(t);
    }
}

// ── passwords ──

static mut SECRET_AT: u64 = 0;

/// `a11y_secret()`: this frame the keyboard is in a password box.
pub fn secret() {
    unsafe { SECRET_AT = now_ms() };
}

fn in_secret(app: &str) -> bool {
    !unlocked() || app == "wallet" || ime::field(app).is_some_and(|f| f.secret) || now_ms().saturating_sub(unsafe { SECRET_AT }) < 500
}

/// What was just typed (the text added this frame).
pub fn typed(app: &str, t: &str) {
    if !reading() || t.is_empty() {
        return;
    }
    if in_secret(app) {
        play_pcm(quick::speak("star", &quick::Opts { rate: 300.0, ..opts() }));
        return;
    }
    if let Some(c) = t.chars().last() {
        play_pcm(quick::speak_key(c.encode_utf8(&mut [0u8; 4]), &opts()));
    }
}

// ── every frame ──

static mut WAS_OPEN: bool = false;
static mut WAS: (String, bool) = (String::new(), false);
static mut HOVER: (i32, i32, u64, String) = (0, 0, 0, String::new());

/// From `present`, with the pointer in screen pixels: what is under it, the program's name, and
/// dictated words on their way into `out` (the keyboard's text).
pub fn frame(app: &str, mx: f64, my: f64, out: &mut String) {
    let open = unlocked();
    unsafe {
        if !open && (WAS_OPEN || LISTEN || !(&*(&raw const QUEUE)).is_empty() || !(&*(&raw const WORDS)).is_empty()) {
            wipe();
        }
        WAS_OPEN = open;
        let now = &mut *(&raw mut NOW);
        let shown = &mut *(&raw mut SHOWN);
        NOTING = reading() || (open && conf().aloud);
        if !NOTING {
            now.clear();
            shown.clear();
        } else if !now.is_empty() {
            core::mem::swap(now, shown);
            now.clear();
        }
        if let Some(c) = &mut *(&raw mut CLICK) {
            c.2 -= 1;
            if c.2 == 0 {
                CLICK = None;
            }
        }
    }
    words_out(app, out);
    if open && conf().captions {
        stt_start();
    }
    if !reading() {
        return;
    }
    let was = unsafe { &mut *(&raw mut WAS) };
    if was.0 != app || was.1 != open {
        *was = (app.to_string(), open);
        unsafe { REVIEW = None };
        if open {
            say(app);
        }
    }
    // what the pointer has rested on for a moment
    let h = unsafe { &mut *(&raw mut HOVER) };
    let (x, y) = (mx as i32, my as i32);
    if (x, y) != (h.0, h.1) {
        (h.0, h.1, h.2) = (x, y, now_ms());
    } else if h.2 != 0 && now_ms().saturating_sub(h.2) > 180 {
        h.2 = 0;
        if let Some(i) = lines().iter().find(|i| x >= i.x - 4 && x < i.x + i.w + 4 && y >= i.y - 3 && y < i.y + i.h + 3) {
            if i.t != h.3 {
                h.3 = i.t.clone();
                unsafe { REVIEW = Some((i.x, i.y)) };
                say(&spoken(&i.t));
            }
        } else {
            h.3.clear();
        }
    }
}

/// Locked or signed out: everything heard, read and waiting goes.
fn wipe() {
    listen(false);
    aloud_stop();
    unsafe {
        (*(&raw mut NOW)).clear();
        (*(&raw mut SHOWN)).clear();
        (*(&raw mut QUEUE)).iter_mut().for_each(|j| j.1.fill(0.0));
        (*(&raw mut QUEUE)).clear();
        (*(&raw mut WORDS)).clear();
        (*(&raw mut CAPTION)).0.clear();
        (*(&raw mut TAP)).fill(0.0);
        TAP_R = TAP_W;
        STT_GEN += 1;
    }
}

/// What the kernel draws over the screen: the microphone sign, a hint, the captions.
pub fn overlay() -> (Option<&'static str>, String, String) {
    unsafe {
        let mic = if LISTEN { Some(if (*(&raw const MODEL)).is_some() { "Microphone on: dictation (Ctrl+Alt+D stops)" } else { "Microphone on: getting ready..." }) } else { None };
        let h = &*(&raw const HINT);
        let c = &*(&raw const CAPTION);
        (mic, if now_ms() < h.1 { h.0.clone() } else { String::new() }, if unlocked() && conf().captions && now_ms() < c.1 { c.0.clone() } else { String::new() })
    }
}

// ── speech to text: dictation (the microphone) and live captions (what the speakers play) ──

static mut LISTEN: bool = false;
static mut LISTEN_APP: String = String::new();
static mut HEARD_AT: u64 = 0;
/// Phrases to transcribe: (dictation?, 16 kHz sound).
static mut QUEUE: VecDeque<(bool, Vec<f32>)> = VecDeque::new();
/// Dictated words waiting for the keyboard.
static mut WORDS: String = String::new();
static mut CAPTION: (String, u64) = (String::new(), 0);
static mut STT_TASK: u64 = 0;
/// Bumped by `wipe`: a transcription begun before it is thrown away.
static mut STT_GEN: u32 = 0;
static mut MODEL: Option<stt::Stt<'static>> = None;

fn listen(on: bool) {
    unsafe {
        if on == LISTEN {
            return;
        }
        if on {
            let app = crate::lingapp::active_app_name();
            if in_secret(&app) {
                return hint("Dictation does not type into password boxes");
            }
            if mixer::capture_in_use() {
                return hint("Another program is using the microphone");
            }
            hush();
            if !mixer::audio_in_start() {
                return hint(&format!("No microphone: {}", mixer::capture_error()));
            }
            *(&raw mut LISTEN_APP) = app;
            HEARD_AT = now_ms();
            LISTEN = true;
            stt_start();
        } else {
            LISTEN = false;
            mixer::audio_in_stop();
            if unlocked() {
                hint("Microphone off");
            }
        }
    }
}

/// Dictated words go in as if typed -- text only, and only where they were meant for.
fn words_out(app: &str, out: &mut String) {
    unsafe {
        if LISTEN && *(&raw const LISTEN_APP) != app {
            // another program came up: the microphone does not follow
            listen(false);
        }
        let w = &mut *(&raw mut WORDS);
        if w.is_empty() {
            return;
        }
        if *(&raw const LISTEN_APP) == app && !in_secret(app) {
            out.extend(w.chars().filter(|c| !c.is_control()));
        }
        w.clear();
    }
}

/// The mixer's output, for captions: a ring of mono 48 kHz (filled only while they are on).
const TAP_LEN: usize = 48_000 * 20;
static mut TAP: Vec<f32> = Vec::new();
static mut TAP_W: usize = 0;
static mut TAP_R: usize = 0;

/// From the mixer, for every block it plays (interleaved stereo). Never allocates.
pub fn out_push(b: &[i16]) {
    unsafe {
        let t = &mut *(&raw mut TAP);
        if !CONF.captions || t.len() != TAP_LEN || !unlocked() {
            return;
        }
        for f in b.chunks_exact(2) {
            t[TAP_W % TAP_LEN] = (f[0] as f32 + f[1] as f32) / 65536.0;
            TAP_W += 1;
        }
    }
}

struct Cores;
impl ling_speech::simd::Par for Cores {
    fn cores(&self) -> usize {
        cores()
    }
    fn run(&self, jobs: usize, job: &(dyn Fn(usize) + Sync)) {
        crate::par::for_each(jobs, &|i| job(i));
    }
}

/// Between rounds of speech work: the desktop gets its turn every 40 ms. (Yielding each round gave
/// it a whole frame each time, thousands of times a phrase: minutes for a second's work.)
fn breathe() {
    static mut LAST: u64 = 0;
    unsafe {
        if now_ms().saturating_sub(LAST) >= 40 {
            crate::coro::yield_now();
            LAST = now_ms();
        }
    }
}

fn cores() -> usize {
    crate::par::cores().clamp(1, 16)
}

fn set_simd() {
    #[cfg(target_arch = "x86_64")]
    ling_speech::simd::set_avx2(crate::arch::cpudrv::simd_level() != 0);
}

/// A model file from models/ on a data volume, into the RAM above 4 GiB.
fn read_model(name: &str, go: &dyn Fn() -> bool) -> Result<(&'static mut [u8], usize), String> {
    let path = crate::fs::media::names().iter().map(|v| format!("media/{v}/models/{name}")).find(|p| crate::fs::media::exists(p)).ok_or_else(|| format!("{name} is not in models/ on a data drive"))?;
    let f = crate::fs::media::open_range(&path).ok_or_else(|| format!("{path} could not be opened"))?;
    let len = f.size() as usize;
    let (p, cap) = crate::mm::highmem::alloc(len, len).ok_or_else(|| format!("{name} needs {} MB of free memory above 4 GB", len >> 20))?;
    let buf = unsafe { core::slice::from_raw_parts_mut(p, len) };
    for (i, c) in buf.chunks_mut(1 << 20).enumerate() {
        if !go() || !f.read_at((i as u64) << 20, c) {
            crate::mm::highmem::free(p, cap);
            return Err(format!("{name} could not be read"));
        }
        breathe();
    }
    Ok((buf, cap))
}

fn stt_wanted() -> bool {
    unlocked() && (unsafe { LISTEN } || conf().captions)
}

fn stt_start() {
    unsafe {
        if STT_TASK != 0 && crate::coro::alive(STT_TASK) {
            return;
        }
        STT_TASK = crate::coro::spawn_owned("a11y_stt", false, "system", Box::new(stt_task));
    }
}

fn stt_task() {
    let mem = match read_model("whisper.bin", &stt_wanted) {
        Ok(m) => m,
        // switched off while it loaded: not an error
        Err(_) if !stt_wanted() => return,
        Err(why) => return stt_fail(&why),
    };
    let (base, cap) = (mem.0.as_mut_ptr(), mem.1);
    match stt::Stt::open(mem.0) {
        Ok(m) => unsafe { *(&raw mut MODEL) = Some(m) },
        Err(_) => {
            crate::mm::highmem::free(base, cap);
            return stt_fail("whisper.bin is not a model this LingOS reads");
        },
    }
    unsafe {
        let mut v = Vec::new();
        v.resize(TAP_LEN, 0.0f32);
        *(&raw mut TAP) = v;
        TAP_R = TAP_W;
    }
    let cfg = || stt::VadConfig { max_ms: 12_000, ..Default::default() };
    let (mut mic, mut spk) = (stt::Vad::new(cfg()), stt::Vad::new(stt::VadConfig { max_ms: 6_000, end_ms: 400, ..Default::default() }));
    let (mut mic_rs, mut spk_rs) = (stt::Resampler::new(48_000), stt::Resampler::new(48_000));
    let mut gen = unsafe { STT_GEN };
    while stt_wanted() {
        let mut x = Vec::new();
        unsafe {
            if LISTEN {
                let b = mixer::audio_in_read(48_000);
                mic_rs.feed(&b, &mut x);
                mic.feed(&x, &mut |e| if let stt::VadEvent::Phrase(p) = e { (*(&raw mut QUEUE)).push_back((true, p)) });
                if mic.speaking() {
                    HEARD_AT = now_ms();
                } else if now_ms().saturating_sub(HEARD_AT) > 60_000 {
                    // nobody has spoken for a minute: the microphone does not stay open
                    listen(false);
                }
            }
            if conf().captions {
                TAP_R = TAP_R.max(TAP_W.saturating_sub(TAP_LEN));
                let b: Vec<f32> = (TAP_R..TAP_W).map(|i| (&*(&raw const TAP))[i % TAP_LEN]).collect();
                TAP_R += b.len();
                x.clear();
                spk_rs.feed(&b, &mut x);
                spk.feed(&x, &mut |e| if let stt::VadEvent::Phrase(p) = e { (*(&raw mut QUEUE)).push_back((false, p)) });
            }
            let q = &mut *(&raw mut QUEUE);
            // captions that fell behind are dropped: late ones would be about something else
            while q.iter().filter(|j| !j.0).count() > 2 {
                let i = q.iter().position(|j| !j.0).unwrap_or(0);
                q.remove(i);
            }
            if gen != STT_GEN {
                break;
            }
            if let Some((dict, mut pcm)) = q.pop_front() {
                set_simd();
                let (t0, secs) = (now_ms(), pcm.len() as f32 / 16000.0);
                let r = (*(&raw const MODEL)).as_ref().map(|m| {
                    m.transcribe(&pcm, Some(lang()), &Cores, &mut || {
                        breathe();
                        // (true = stop)
                        !stt_wanted() || gen != STT_GEN
                    })
                });
                crate::console_write(format!("a11y: {secs:.1} s of sound to text in {} ms
", now_ms() - t0).as_bytes());
                pcm.fill(0.0);
                if let (Some(Ok((t, _))), true) = (r, gen == STT_GEN && unlocked()) {
                    let t = t.trim();
                    if !t.is_empty() && dict && conf().dictation {
                        let w = &mut *(&raw mut WORDS);
                        w.push_str(t);
                        w.push(' ');
                    } else if !t.is_empty() && !dict {
                        *(&raw mut CAPTION) = (t.to_string(), now_ms() + 3000 + t.chars().count() as u64 * 60);
                    }
                }
                continue;
            }
            gen = STT_GEN;
        }
        crate::coro::sleep_ms(60);
    }
    // no one listens any more: the model's memory goes back, what was heard is gone
    unsafe {
        *(&raw mut MODEL) = None;
        *(&raw mut TAP) = Vec::new();
        (*(&raw mut QUEUE)).clear();
    }
    crate::mm::highmem::free(base, cap);
}

fn stt_fail(why: &str) {
    listen(false);
    conf().captions = false;
    if unlocked() {
        hint(&format!("Speech to text: {why}"));
    }
    crate::console_write(format!("a11y: {why}\n").as_bytes());
}

// ── reading aloud ──

static mut ALOUD: bool = false;
static mut ALOUD_GEN: u32 = 0;

fn aloud_stop() {
    unsafe {
        if ALOUD {
            hush();
        }
        ALOUD = false;
        ALOUD_GEN += 1;
    }
}

/// The screen's text, from the line last said (or the top).
fn aloud_start() {
    let l = lines();
    let from = unsafe { REVIEW }.and_then(|(x, y)| l.iter().position(|i| (i.x, i.y) == (x, y))).unwrap_or(0);
    let text: Vec<String> = l[from.min(l.len())..].iter().map(|i| spoken(&i.t)).filter(|t| t != "hidden").collect();
    if text.is_empty() {
        return hint("No text to read here");
    }
    unsafe {
        ALOUD = true;
        ALOUD_GEN += 1;
    }
    let gen = unsafe { ALOUD_GEN };
    let natural = conf().natural;
    let _ = crate::coro::spawn_owned(
        "a11y_aloud",
        false,
        "system",
        Box::new(move || {
            // (the natural voice knows no Thai: the instant one does)
            let thai = lang() == "th" || text.iter().any(|t| t.chars().any(|c| ('\u{e01}'..='\u{e5b}').contains(&c)));
            if !natural || thai || !aloud_natural(gen, &text) {
                aloud_quick(gen, &text);
            }
            unsafe {
                if ALOUD_GEN == gen {
                    ALOUD = false;
                }
            }
        }),
    );
}

fn aloud_on(gen: u32) -> bool {
    unlocked() && unsafe { ALOUD && ALOUD_GEN == gen }
}

/// Wait until `s` has played `secs` of sound (or reading stopped).
fn wait_played(gen: u32, secs: f64) {
    let end = now_ms() + (secs * 1000.0) as u64;
    while aloud_on(gen) && now_ms() < end {
        crate::coro::sleep_ms(30);
    }
}

fn aloud_quick(gen: u32, text: &[String]) {
    for t in text {
        if !aloud_on(gen) {
            return;
        }
        let x: Vec<Vec<f32>> = quick::speak(t, &opts()).collect();
        let n: usize = x.iter().map(|c| c.len()).sum();
        play_pcm(x.into_iter());
        wait_played(gen, n as f64 / quick::RATE as f64 + 0.12);
    }
}

/// The cores, for the reading with this number: it stops as soon as the reading does.
struct TtsCores(u32);
impl ling_tts::Par for TtsCores {
    fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        crate::par::for_each(n, &|i| f(i));
    }
    fn cores(&self) -> usize {
        cores()
    }
    fn pump(&self) {
        breathe();
    }
    fn stop(&self) -> bool {
        !aloud_on(self.0)
    }
}

/// The language to tell the natural voice: the chosen one for text in its script, else the model decides.
fn natural_lang(t: &str) -> &'static str {
    let wide = t.chars().any(|c| c as u32 >= 0x370 && c.is_alphabetic());
    match lang() {
        l @ ("zh" | "ja" | "ko" | "ru") if wide => l,
        l @ ("en" | "es" | "fr" | "de" | "it" | "pt") if !wide => l,
        _ => "auto",
    }
}

/// The natural voice (Qwen3-TTS). False when it cannot: the instant voice reads then.
fn aloud_natural(gen: u32, text: &[String]) -> bool {
    // one copy of the 1.6 GB model at a time: the reading before this one lets go of its first
    static mut LOADED: bool = false;
    unsafe {
        while LOADED {
            if !aloud_on(gen) {
                return true;
            }
            crate::coro::sleep_ms(30);
        }
        LOADED = true;
        let r = aloud_model(gen, text);
        LOADED = false;
        r
    }
}

fn aloud_model(gen: u32, text: &[String]) -> bool {
    hint("Getting the natural voice ready...");
    let mem = match read_model("qwen3-tts.bin", &|| aloud_on(gen)) {
        Ok(m) => m,
        Err(why) => {
            if aloud_on(gen) {
                hint(&why);
            }
            return !aloud_on(gen);
        },
    };
    let (base, cap) = (mem.0.as_mut_ptr(), mem.1);
    crate::drivers::llm::set_simd();
    let ok = match ling_tts::Tts::open(mem.0) {
        Ok(tts) => {
            // a few lines at a time: long enough to sound natural, short enough to start soon
            let mut left = text.iter().peekable();
            let mut busy_until = 0u64;
            while aloud_on(gen) && left.peek().is_some() {
                let mut part = String::new();
                while let Some(t) = left.next_if(|t| part.is_empty() || part.len() + t.len() < 160) {
                    part.push_str(t);
                    part.push_str(if t.ends_with(['.', '!', '?', ',', ':']) { " " } else { ". " });
                }
                // slower than real time on many machines, so each part is made whole before it plays
                // (while the one before it is still being heard)
                let mut pcm: Vec<f32> = Vec::new();
                let voice = match conf().voice {
                    v if v < 0.34 => ling_tts::Voice::Male,
                    v if v < 0.67 => ling_tts::Voice::Androgynous,
                    _ => ling_tts::Voice::File,
                };
                let mut s = tts.start_with(&part, natural_lang(&part), ling_tts::Options { voice, ..Default::default() });
                while aloud_on(gen) {
                    match s.step(&TtsCores(gen)) {
                        Some(c) => pcm.extend_from_slice(&c),
                        None => break,
                    }
                    breathe();
                }
                crate::console_write(format!("a11y: {:.1} s of natural voice made
", pcm.len() as f32 / 24000.0).as_bytes());
                wait_played(gen, busy_until.saturating_sub(now_ms()) as f64 / 1000.0);
                if aloud_on(gen) {
                    busy_until = now_ms() + pcm.len() as u64 / 24 + 80;
                    play_pcm(core::iter::once(pcm));
                }
            }
            wait_played(gen, busy_until.saturating_sub(now_ms()) as f64 / 1000.0);
            true
        },
        Err(why) => {
            crate::console_write(format!("a11y: {why}\n").as_bytes());
            false
        },
    };
    crate::mm::highmem::free(base, cap);
    ok
}

// ── builtins ──

/// `a11y_*` (any program: the two that keep passwords out, and saying something when the reader is
/// on) and `os_a11y_*` (the desktop only: the switches).
pub fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    use crate::lingrt::{boolean, num, to_f64, to_string, truthy, UNIT};
    let s = |i: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default();
    let on = |i: usize| args.get(i).is_some_and(|&v| truthy(v));
    let desk = crate::lingapp::active_app_name() == "desktop" && !crate::coro::in_coro();
    Some(match name {
        b"a11y_quiet" => {
            quiet(on(0));
            UNIT
        },
        b"a11y_secret" => {
            secret();
            UNIT
        },
        b"a11y_say" => {
            if reading() && !crate::coro::in_coro() {
                say(&s(0));
            }
            UNIT
        },
        b"os_a11y_get" => boolean(get(&s(0))),
        b"os_a11y_rate" => num(conf().rate as f64),
        b"os_a11y_voice" => num((conf().voice * 100.0 + 0.5) as u32 as f64),
        b"os_a11y_lang" => num(conf().lang as f64),
        b"os_a11y_lang_count" => num(LANGS.len() as f64),
        b"os_a11y_lang_name" => crate::lingrt::mk_str(LANGS[(args.first().map(|&v| to_f64(v)).unwrap_or(0.0).max(0.0) as usize).min(LANGS.len() - 1)].1),
        b"os_a11y_set" | b"os_a11y_load" | b"os_a11y_rate_set" | b"os_a11y_voice_set" | b"os_a11y_lang_set" if !desk => UNIT,
        b"os_a11y_voice_set" if unlocked() => {
            conf().voice = args.first().map(|&v| to_f64(v)).unwrap_or(0.0).clamp(0.0, 100.0) as f32 / 100.0;
            save();
            // heard at once, reader on or off: that is how one picks a voice
            say(match lang() {
                "zh" => "这是我的声音。",
                "th" => "นี่คือเสียงของฉัน",
                "ko" => "제 목소리입니다.",
                "ja" => "これは私の声です。",
                "es" => "Esta es mi voz.",
                "fr" => "Voici ma voix.",
                "de" => "Das ist meine Stimme.",
                "it" => "Questa è la mia voce.",
                "pt" => "Esta é a minha voz.",
                "ru" => "Это мой голос.",
                _ => "This is my voice.",
            });
            UNIT
        },
        b"os_a11y_lang_set" if unlocked() => {
            conf().lang = (args.first().map(|&v| to_f64(v)).unwrap_or(0.0).max(0.0) as usize) % LANGS.len();
            save();
            UNIT
        },
        b"os_a11y_set" => {
            set(&s(0), on(1));
            UNIT
        },
        b"os_a11y_rate_set" => {
            conf().rate = args.first().map(|&v| to_f64(v)).unwrap_or(190.0).clamp(80.0, 450.0) as f32;
            save();
            UNIT
        },
        b"os_a11y_load" => {
            load();
            UNIT
        },
        _ => return None,
    })
}
