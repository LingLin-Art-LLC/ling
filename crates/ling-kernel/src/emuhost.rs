//! `emu_*`: ling-emu's SNES, N64 and Dreamcast cores for Ling Arcade, the same code as on the PC (`ling-emu-os`, generated
//! from `ling-emu`). Reached from [`crate::hostcompat::dispatch`]. Discs are read in pieces from where they lie, sound goes
//! through [`mix_into`], and the picture's tiles are drawn on every core.
//!
//! Games: the image's homebrew, `home/<user>/Programs/Arcade/roms`, and a `roms` folder on any drive ([`drive_games`]).
//! Saves go next to the game; a bundled game's save goes to the user's own `roms` folder.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::lingrt::{boolean, list_from, mk_str, num, to_f64, to_string, truthy, UNIT};
use ling_emu_os::os::{Host, RawFile};
use ling_emu_os::System;

/// Memory the other cores may use while they draw a picture.
const ARENA: usize = 64 << 20;

static HOST: Host = Host {
    now_us: crate::arch::timer::now_us,
    unix: crate::clock::unix_now,
    open,
    read: |p| crate::vfs::read(&save_path(p)),
    write: |p, d| crate::vfs::write(&save_path(p), d),
    par,
    pump: crate::drivers::mixer::pump_from_gc,
    irq_off: || unsafe {
        let on = crate::arch::cpu::read_flags() & (1 << 9) != 0;
        crate::arch::cpu::cli();
        on
    },
    irq_restore: |on| {
        if on {
            unsafe { crate::arch::cpu::sti() }
        }
    },
    log: |s| crate::console_write(format!("emu: {s}\n").as_bytes()),
};

/// The app that loaded the game (appres.rs uid), and its data folder.
static OWNER: AtomicU32 = AtomicU32::new(0);
static LOADED: AtomicBool = AtomicBool::new(false);
static mut DATA: String = String::new();

fn par(n: usize, f: &(dyn Fn(usize) + Sync)) {
    if crate::mm::aparena::hold(ARENA) {
        crate::par::for_each(n, &|i| f(i));
    } else {
        (0..n).for_each(f);
    }
}

/// `apps/<name>/roms/x.sav` (a bundled game) -> the user's own folder.
fn save_path(p: &str) -> String {
    match p.strip_prefix("apps/").and_then(|r| r.split_once('/')) {
        Some((_, rest)) if p.ends_with(".sav") => format!("{}/{rest}", unsafe { &*(&raw const DATA) }),
        _ => String::from(p),
    }
}

struct Disc(crate::fs::media::MediaRange);
// SAFETY: the kernel drives the emulator from one core
unsafe impl Send for Disc {}
impl RawFile for Disc {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&self, at: u64, buf: &mut [u8]) -> bool {
        self.0.read_at(at, buf)
    }
}

enum Mem {
    Image(&'static [u8]),
    Own(Vec<u8>),
}
impl RawFile for Mem {
    fn size(&self) -> u64 {
        self.data().len() as u64
    }
    fn read_at(&self, at: u64, buf: &mut [u8]) -> bool {
        let at = at as usize;
        let Some(s) = at.checked_add(buf.len()).and_then(|e| self.data().get(at..e)) else { return false };
        buf.copy_from_slice(s);
        true
    }
}
impl Mem {
    fn data(&self) -> &[u8] {
        match self {
            Mem::Image(d) => d,
            Mem::Own(d) => d,
        }
    }
}

/// A file on a drive, wherever the program's path really lies.
fn on_drive(p: &str) -> Option<crate::fs::media::MediaRange> {
    use crate::fs::media::{is_media_path, open_range};
    let n = crate::vfs::norm(p);
    if is_media_path(&n) {
        return open_range(&n);
    }
    if let Some(f) = crate::vfs::storage_path(p).and_then(|c| open_range(&c)) {
        return Some(f);
    }
    let r = crate::vfs::resolve(p);
    let v = crate::vfs::package_volume().filter(|_| r.starts_with("home/"))?;
    open_range(&format!("media/{v}/{r}"))
}

fn open(p: &str) -> Option<Box<dyn RawFile>> {
    if let Some(f) = on_drive(p) {
        return Some(Box::new(Disc(f)));
    }
    if let Some(d) = crate::appfs::get(&crate::vfs::resolve(p)) {
        return Some(Box::new(Mem::Image(d)));
    }
    Some(Box::new(Mem::Own(crate::vfs::read(p)?)))
}

/// Part of a file without reading all of it (`read_file_bytes(path, offset, len)`); None when it is not on a drive.
pub fn read_part(p: &str, off: u64, len: usize) -> Option<Vec<u8>> {
    let f = on_drive(p)?;
    let mut b = alloc::vec![0; (f.size().saturating_sub(off) as usize).min(len)];
    f.read_at(off, &mut b).then_some(b)
}

/// Games in the `roms` folder of the user's Arcade data and of every drive, as full paths.
pub fn drive_games() -> Vec<String> {
    if !crate::keyring::is_unlocked() {
        return Vec::new();
    }
    let mut dirs: Vec<String> = alloc::vec![format!("{}/roms", crate::vfs::root())];
    dirs.extend(crate::fs::media::names().iter().map(|v| format!("media/{v}/roms")));
    let mut out = Vec::new();
    for d in dirs {
        out.extend(crate::vfs::list(&d).into_iter().filter(|e| !e.1).map(|e| format!("{d}/{}", e.0)));
    }
    out
}

/// App `uid` ended (appres.rs): its game is saved and its memory given back.
pub fn app_ended(uid: u32) {
    if LOADED.load(Ordering::Relaxed) && OWNER.load(Ordering::Relaxed) == uid {
        stop();
    }
}

fn stop() {
    if LOADED.swap(false, Ordering::Relaxed) {
        ling_emu_os::unload();
        crate::mm::aparena::unhold();
    }
}

/// Whether a game is loaded by the running app.
fn mine() -> bool {
    LOADED.load(Ordering::Relaxed) && OWNER.load(Ordering::Relaxed) == crate::appres::owner()
}

pub fn active() -> bool {
    LOADED.load(Ordering::Relaxed)
}

/// Add the game's next frames at 48 kHz to `out` (interleaved stereo).
pub fn mix_into(out: &mut [i16]) {
    let mut b = [0f32; 512];
    for part in out.chunks_mut(512) {
        let b = &mut b[..part.len()];
        ling_emu_os::audio::mix(b, 48_000.0);
        for (o, v) in part.iter_mut().zip(b.iter()) {
            *o = (*o as f32 + v * 32767.0).clamp(-32768.0, 32767.0) as i16;
        }
    }
}

fn load(p: &str) -> bool {
    stop();
    ling_emu_os::os::set_host(&HOST);
    unsafe { *(&raw mut DATA) = crate::vfs::root() };
    // a full path: the save is also written after the app's own folder scope is gone
    let n = crate::vfs::norm(p);
    let full = if crate::fs::media::is_media_path(&n) { n } else { crate::vfs::resolve(p) };
    match ling_emu_os::load_file(&full) {
        Ok(_) => {
            OWNER.store(crate::appres::owner(), Ordering::Relaxed);
            LOADED.store(true, Ordering::Relaxed);
            true
        },
        Err(e) => {
            crate::console_write(format!("emu: {full}: {e}\n").as_bytes());
            crate::mm::aparena::unhold();
            false
        },
    }
}

/// Fit the picture into the window: smooth for the Dreamcast, crisp pixels for the rest (as on the PC).
fn blit(x0: i64, y0: i64, dw: i64, dh: i64) -> bool {
    let Some((buf, gw, gh)) = crate::lingapp::surface() else { return false };
    let (gw, gh) = (gw as i64, gh as i64);
    let (dw, dh) = (dw.max(1), dh.max(1));
    let (cx0, cx1) = (x0.max(0), (x0 + dw).min(gw));
    let (cy0, cy1) = (y0.max(0), (y0 + dh).min(gh));
    if cx1 <= cx0 || cy1 <= cy0 {
        return true;
    }
    ling_emu_os::with_core(|c| {
        let smooth = c.system() == System::Dreamcast;
        let (fb, fw, fh) = c.framebuffer();
        if fw == 0 || fh == 0 {
            return;
        }
        let (w, span) = (gw as usize, (cx1 - cx0) as usize);
        let dst = &mut buf[cy0 as usize * w..cy1 as usize * w];
        if smooth {
            let at = ((cx0 - x0) as usize, (cy0 - y0) as usize);
            ling_emu_os::scale::smooth((fb, fw, fh), dst, w, (cx0 as usize, span), at, (dw as usize, dh as usize));
            return;
        }
        let cols: Vec<usize> = (cx0..cx1).map(|x| (x - x0) as usize * fw / dw as usize).collect();
        for (k, line) in dst.chunks_mut(w).enumerate() {
            let row = &fb[((cy0 - y0) as usize + k) * fh / dh as usize * fw..][..fw];
            for (d, &s) in line[cx0 as usize..][..span].iter_mut().zip(&cols) {
                *d = row[s];
            }
        }
    })
    .is_some()
}

/// The `emu_*` builtins; `None` for any other name.
pub fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    let f = |i: usize, d: f64| args.get(i).map(|&v| to_f64(v)).unwrap_or(d);
    Some(match name {
        b"emu_available" => boolean(true),
        b"emu_load" => boolean(args.first().is_some_and(|&p| load(&to_string(p).replace('\\', "/")))),
        b"emu_loaded" => boolean(mine()),
        b"emu_stop" => {
            if mine() {
                stop();
            }
            UNIT
        },
        b"emu_frame" | b"emu_blit" | b"emu_button" | b"emu_stick" | b"emu_flush" if !mine() => UNIT,
        b"emu_frame" => {
            ling_emu_os::frame();
            UNIT
        },
        b"emu_blit" => boolean(blit(f(0, 0.0) as i64, f(1, 0.0) as i64, f(2, 320.0) as i64, f(3, 240.0) as i64)),
        b"emu_button" => {
            let down = args.get(2).is_some_and(|&v| truthy(v));
            ling_emu_os::with_core(|c| c.set_button(f(0, 0.0) as usize, f(1, 0.0) as usize, down));
            UNIT
        },
        b"emu_stick" => {
            ling_emu_os::with_core(|c| c.set_stick(f(0, 0.0) as usize, f(1, 0.0) as f32, f(2, 0.0) as f32));
            UNIT
        },
        b"emu_flush" => {
            ling_emu_os::flush_save();
            UNIT
        },
        b"emu_status" => mk_str(&if mine() { ling_emu_os::status_line() } else { String::new() }),
        b"emu_fb_size" => {
            let (w, h) = if mine() { ling_emu_os::with_core(|c| (c.framebuffer().1, c.framebuffer().2)).unwrap_or((0, 0)) } else { (0, 0) };
            list_from(alloc::vec![num(w as f64), num(h as f64)])
        },
        _ => return None,
    })
}
