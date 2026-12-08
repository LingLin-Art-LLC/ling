//! Read-only files baked into the kernel image.
//!
//! `ling build` turns a kernel project's `[includes]` into `include_bytes!`
//! calls that [`register`] each file under its path relative to the project's
//! `embed_root` — e.g. `assets/font.ttf` for an app whose sources ask for exactly
//! that. Registration runs right after `.bss` is zeroed and before the program
//! starts, so this is a fixed static table: no heap needed yet.
//!
//! It stands in for a filesystem until LingOS can read the SD card: the Ling
//! runtime's `file_exists` / `read_file` / `font_load` / `fs_list` look here.

const MAX_FILES: usize = 4096;

static mut FILES: [(&str, &[u8]); MAX_FILES] = [("", &[]); MAX_FILES];
static mut COUNT: usize = 0;

/// Called by the generated `embedded::register()` for each baked-in file.
pub fn register(name: &'static str, data: &'static [u8]) {
    unsafe {
        if COUNT < MAX_FILES {
            (*(&raw mut FILES))[COUNT] = (name, data);
            COUNT += 1;
        }
    }
}

fn files() -> &'static [(&'static str, &'static [u8])] {
    unsafe { &(&*(&raw const FILES))[..COUNT] }
}

/// Strip leading `./` and turn `\` into `/`-equivalent matching.
fn same_path(stored: &str, asked: &str) -> bool {
    let mut a = asked;
    while let Some(rest) = a.strip_prefix("./") {
        a = rest;
    }
    if stored.len() != a.len() {
        return false;
    }
    stored.bytes().zip(a.bytes()).all(|(s, q)| s == q || (s == b'/' && q == b'\\'))
}

/// The contents of an embedded file, if `path` names one.
pub fn get(path: &str) -> Option<&'static [u8]> {
    files().iter().find(|(n, _)| same_path(n, path)).map(|(_, d)| *d)
}

pub fn exists(path: &str) -> bool {
    get(path).is_some()
}

/// Every embedded file's path, in registration order.
pub fn each_file(mut f: impl FnMut(&str)) {
    for (n, _) in files() {
        f(n);
    }
}

/// Is `path` a directory — i.e. a prefix of some embedded file?
pub fn is_dir(path: &str) -> bool {
    let p = path.trim_start_matches("./").trim_end_matches('/');
    if p.is_empty() || p == "." {
        return true;
    }
    files().iter().any(|(n, _)| n.len() > p.len() && n.starts_with(p) && n.as_bytes()[p.len()] == b'/')
}

/// Immediate children (files and sub-directories) of directory `path`.
pub fn list(path: &str, mut each: impl FnMut(&str, bool)) {
    let p = path.trim_start_matches("./").trim_end_matches('/');
    let prefix_len = if p.is_empty() || p == "." { 0 } else { p.len() + 1 };
    let mut seen_dirs: [&str; 64] = [""; 64];
    let mut nd = 0;
    for (n, _) in files() {
        if prefix_len > 0 && !(n.starts_with(p) && n.len() > p.len() && n.as_bytes()[p.len()] == b'/') {
            continue;
        }
        let rest = &n[prefix_len..];
        match rest.find('/') {
            None => each(rest, false),
            Some(i) => {
                let d = &rest[..i];
                if !seen_dirs[..nd].contains(&d) {
                    if nd < seen_dirs.len() {
                        seen_dirs[nd] = d;
                        nd += 1;
                    }
                    each(d, true);
                }
            },
        }
    }
}

// ── app packs ──

const MAX_PACKS: usize = 64;
/// The apps whose pack the boot loader brought.
static mut PACKS: [&str; MAX_PACKS] = [""; MAX_PACKS];
static mut PACK_COUNT: usize = 0;

fn word(d: &[u8], at: usize, n: usize) -> Option<usize> {
    let b = d.get(at..at.checked_add(n)?)?;
    usize::try_from(b.iter().rev().fold(0u64, |a, b| a << 8 | *b as u64)).ok()
}

/// The app a pack belongs to.
pub fn pack_app(d: &[u8]) -> Option<&str> {
    if d.get(..8)? != b"LINGPAK1" {
        return None;
    }
    core::str::from_utf8(d.get(16..16usize.checked_add(word(d, 12, 4)?)?)?).ok()
}

/// Register a pack's files (the layout: ling's src/main.rs, `make_pack`). A damaged pack is
/// refused before anything of it is registered. Returns the app's name.
pub fn add_pack(d: &'static [u8]) -> Option<&'static str> {
    if d.get(..8)? != b"LINGPAK1" {
        return None;
    }
    let (files, n) = (word(d, 8, 4)?, word(d, 12, 4)?);
    let app = core::str::from_utf8(d.get(16..16usize.checked_add(n)?)?).ok()?;
    for keep in [false, true] {
        let mut at = 16 + n;
        for _ in 0..files {
            let (len, off, size) = (word(d, at, 4)?, word(d, at + 4, 8)?, word(d, at + 12, 8)?);
            let name = core::str::from_utf8(d.get(at + 20..(at + 20).checked_add(len)?)?).ok()?;
            let data = d.get(off..off.checked_add(size)?)?;
            if keep {
                register(name, data);
            }
            at += 20 + len;
        }
    }
    unsafe {
        if PACK_COUNT < MAX_PACKS {
            (*(&raw mut PACKS))[PACK_COUNT] = app;
            PACK_COUNT += 1;
        }
    }
    Some(app)
}

/// The packs the boot loader put in memory (x86; before the program starts).
#[cfg(target_arch = "x86_64")]
pub fn load_packs() {
    crate::arch::bootmodule::each_module(|name, d| {
        if name.ends_with(".PAK") {
            add_pack(d);
        }
    });
}

/// Is this app part of this installation? Without any pack at all (a loader that knows none)
/// every app is: better an app without its files than an empty desktop.
pub fn has_app(app: &str) -> bool {
    let p = unsafe { &(&*(&raw const PACKS))[..PACK_COUNT] };
    // the wallet's background parts come and go with it
    let app = if app.starts_with("iso_") { "wallet" } else { app };
    p.is_empty() || p.contains(&app)
}
