//! Android backend: NativeActivity (android-activity) + a software-locked
//! ANativeWindow. No Java: the APK's manifest names NativeActivity and this
//! library.
//!
//! The Ling program runs on android-activity's `android_main` thread. Events are
//! pumped whenever the program presents a frame (`update_with_buffer`), so its
//! own main loop drives everything, as on the desktop. While the app is in the
//! background (no surface) the pump blocks, which pauses the program.

use std::ffi::CString;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub use android_activity;
pub use android_activity::AndroidApp;
use android_activity::input::{Axis, InputEvent, KeyAction, KeyMapChar, Keycode, MotionAction};
use android_activity::ndk::hardware_buffer_format::HardwareBufferFormat;
use android_activity::{InputStatus, MainEvent, PollEvent};

use super::{state, Key, Layout, ScaleMode, ASSET_LIST};

static APP: Mutex<Option<AndroidApp>> = Mutex::new(None);

fn app() -> Option<AndroidApp> {
    APP.lock().unwrap_or_else(|e| e.into_inner()).clone()
}


/// Start-up for a Ling APK, called first thing in `android_main`: keeps the app
/// handle for the window, sends stdout/stderr to logcat (tag `ling`), unpacks the
/// program and its resources from the APK into the app's private folder, and
/// makes that folder the working directory. Returns the folder.
pub fn start(app: AndroidApp) -> PathBuf {
    redirect_stdio_to_logcat();
    *APP.lock().unwrap_or_else(|e| e.into_inner()) = Some(app.clone());
    let dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp"))
        .join("ling");
    if let Err(e) = unpack_assets(&app, &dir) {
        eprintln!("ling: unpacking the app's files failed: {e}");
    }
    let _ = std::env::set_current_dir(&dir);
    dir
}

/// Copy every asset named in `ling-assets.txt` into `dir`, unless the same list
/// was unpacked there already (the list carries the build's stamp).
fn unpack_assets(app: &AndroidApp, dir: &Path) -> std::io::Result<()> {
    let am = app.asset_manager();
    let list_name = CString::new(ASSET_LIST).unwrap();
    let mut list = String::new();
    match am.open(&list_name) {
        Some(mut a) => {
            a.read_to_string(&mut list)?;
        },
        None => return Ok(()),
    }
    let stamp = dir.join(".ling-assets");
    if std::fs::read_to_string(&stamp).ok().as_deref() == Some(list.as_str()) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    for rel in list.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        // assets are stored under assets/ling/<rel>
        let Ok(name) = CString::new(format!("ling/{rel}")) else { continue };
        let Some(mut a) = am.open(&name) else {
            eprintln!("ling: asset {rel} is missing from the APK");
            continue;
        };
        let mut bytes = Vec::new();
        a.read_to_end(&mut bytes)?;
        let dst = dir.join(rel);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(dst, bytes)?;
    }
    std::fs::write(stamp, list)
}

fn redirect_stdio_to_logcat() {
    use std::os::fd::FromRawFd;
    #[link(name = "log")]
    extern "C" {
        fn __android_log_write(prio: i32, tag: *const libc::c_char, text: *const libc::c_char) -> i32;
    }
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        libc::dup2(fds[1], 1);
        libc::dup2(fds[1], 2);
        libc::close(fds[1]);
        let file = std::fs::File::from_raw_fd(fds[0]);
        std::thread::spawn(move || {
            let tag = CString::new("ling").unwrap();
            for line in std::io::BufReader::new(file).lines() {
                let Ok(line) = line else { break };
                let text = CString::new(line.replace('\0', "")).unwrap_or_default();
                __android_log_write(4 /* INFO */, tag.as_ptr(), text.as_ptr());
            }
        });
    }
}

// ── backend hooks used by lib.rs ──────────────────────────────────────────────

pub(crate) fn wait_for_surface() {
    pump();
}

/// Handle pending lifecycle and input events. Blocks while there is no surface
/// (the app is in the background) until it comes back or the app is closed.
pub(crate) fn pump() {
    let Some(app) = app() else { return };
    poll(&app, Some(Duration::ZERO));
    while app.native_window().is_none() && state().open {
        poll(&app, None);
    }
}

/// Input is waiting in the queue (NativeActivity's AInputQueue_getEvent blocks
/// on an empty queue, so it is only drained after an InputAvailable event).
static INPUT_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn poll(app: &AndroidApp, timeout: Option<Duration>) {
    app.poll_events(timeout, |ev| {
        if let PollEvent::Main(m) = ev {
            let mut st = state();
            match m {
                MainEvent::InputAvailable => INPUT_PENDING.store(true, Ordering::Relaxed),
                // a new or resized surface starts with its own size and format (often
                // 16-bit RGB565): set ours again on the next frame
                MainEvent::InitWindow { .. } | MainEvent::TerminateWindow { .. } | MainEvent::WindowResized { .. } => {
                    *GEOMETRY.lock().unwrap_or_else(|e| e.into_inner()) = (0, 0, 0);
                },
                MainEvent::GainedFocus => st.active = true,
                MainEvent::LostFocus => {
                    st.active = false;
                    st.clear_touches();
                },
                MainEvent::Destroy => st.open = false,
                _ => {},
            }
        }
    });
    if let Some(w) = app.native_window() {
        state().screen = (w.width().max(0) as usize, w.height().max(0) as usize);
    }
    if INPUT_PENDING.swap(false, Ordering::Relaxed) {
        if let Ok(mut it) = app.input_events_iter() {
            while it.next(|ev| input(app, ev)) {}
        }
    }
}

fn input(app: &AndroidApp, ev: &InputEvent) -> InputStatus {
    match ev {
        InputEvent::MotionEvent(m) => {
            let mut st = state();
            let at = |i: usize| {
                let p = m.pointer_at_index(i);
                (p.pointer_id() as i64, p.axis_value(Axis::X), p.axis_value(Axis::Y))
            };
            match m.action() {
                MotionAction::Down | MotionAction::PointerDown => {
                    let (id, x, y) = at(m.pointer_index());
                    st.touch(id, x, y, true);
                },
                MotionAction::Up | MotionAction::PointerUp => {
                    let (id, x, y) = at(m.pointer_index());
                    st.touch(id, x, y, false);
                },
                MotionAction::Move => {
                    for i in 0..m.pointer_count() {
                        let (id, x, y) = at(i);
                        st.touch(id, x, y, true);
                    }
                },
                MotionAction::Cancel => st.clear_touches(),
                MotionAction::HoverMove => {
                    let (_, x, y) = at(0);
                    let (sw, sh) = (st.screen.0 as f32, st.screen.1 as f32);
                    st.mouse = Some(st.layout.to_buffer(x, y, sw, sh));
                },
                MotionAction::Scroll => {
                    let p = m.pointer_at_index(0);
                    st.scroll = Some((p.axis_value(Axis::Hscroll), p.axis_value(Axis::Vscroll)));
                },
                _ => return InputStatus::Unhandled,
            }
            InputStatus::Handled
        },
        InputEvent::KeyEvent(k) => {
            let code = k.key_code();
            let Some(key) = map_key(code) else {
                // volume, power, media keys: leave them to the system
                return InputStatus::Unhandled;
            };
            let down = k.action() == KeyAction::Down;
            let ch = if down {
                app.device_key_character_map(k.device_id())
                    .ok()
                    .and_then(|map| map.get(code, k.meta_state()).ok())
                    .and_then(|c| match c {
                        KeyMapChar::Unicode(c) if !c.is_control() => Some(c as u32),
                        _ => None,
                    })
            } else {
                None
            };
            let mut st = state();
            if key != Key::Unknown {
                st.key(key, down, k.repeat_count() > 0);
            }
            if let Some(c) = ch {
                st.chars.push(c);
            }
            InputStatus::Handled
        },
        _ => InputStatus::Unhandled,
    }
}

/// The surface whose geometry was last set, and to what (a new surface after
/// the app returns from the background starts at its own size again).
static GEOMETRY: Mutex<(usize, usize, usize)> = Mutex::new((0, 0, 0));
static FORMAT_WARNED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn present(buf: &[u32], w: usize, h: usize, mode: ScaleMode) {
    let Some(app) = app() else { return };
    let Some(win) = app.native_window() else { return };
    let (sw, sh) = (win.width().max(0) as usize, win.height().max(0) as usize);
    let layout = Layout::fit(w, h, sw, sh, mode);
    let bg = {
        let mut st = state();
        st.screen = (sw, sh);
        st.layout = layout;
        st.bg
    };
    let want = (win.ptr().as_ptr() as usize, layout.gw, layout.gh);
    {
        let mut g = GEOMETRY.lock().unwrap_or_else(|e| e.into_inner());
        if *g != want {
            if let Err(e) = win.set_buffers_geometry(
                layout.gw as i32,
                layout.gh as i32,
                Some(HardwareBufferFormat::R8G8B8A8_UNORM),
            ) {
                eprintln!("ling: setting the surface size failed: {e}");
            }
            *g = want;
        }
    }
    let Ok(mut lock) = win.lock(None) else { return };
    if lock.format().bytes_per_pixel() != Some(4) {
        // not ours yet: ask for RGBA8888 again (it applies from the next buffer)
        *GEOMETRY.lock().unwrap_or_else(|e| e.into_inner()) = (0, 0, 0);
        if FORMAT_WARNED.fetch_add(1, Ordering::Relaxed) == 30 {
            eprintln!("ling: the surface stays {:?}, not 32-bit; frames are not shown", lock.format());
        }
        return;
    }
    let (dw, dh, stride) = (lock.width(), lock.height(), lock.stride());
    let bits = lock.bits() as *mut u32;
    if bits.is_null() || stride < dw {
        return;
    }
    // SAFETY: a locked 32-bit buffer holds `stride * height` pixels.
    let dst = unsafe { std::slice::from_raw_parts_mut(bits, stride * dh) };
    layout.blit(buf, dst, dw, dh, stride, bg);
    // unlocked and posted when `lock` drops
}

pub(crate) fn keyboard(show: bool) {
    if let Some(app) = app() {
        if show {
            app.show_soft_input(true);
        } else {
            app.hide_soft_input(false);
        }
    }
}

/// Android key code → minifb key. `None` for keys the system should handle
/// (volume, power, media); `Some(Key::Unknown)` for keys the app takes but that
/// have no minifb name (their text still arrives as characters).
fn map_key(c: Keycode) -> Option<Key> {
    use Keycode as K;
    Some(match c {
        K::VolumeUp | K::VolumeDown | K::VolumeMute | K::Power | K::Camera | K::Mute | K::Home
        | K::AppSwitch | K::MediaPlayPause | K::MediaPlay | K::MediaPause | K::MediaStop
        | K::MediaNext | K::MediaPrevious | K::MediaRewind | K::MediaFastForward | K::Headsethook
        | K::Assist | K::VoiceAssist | K::BrightnessUp | K::BrightnessDown | K::Sleep | K::Wakeup => {
            return None
        },
        // the back gesture/button is Escape, the usual "leave this screen" key
        K::Back | K::Escape => Key::Escape,
        K::Keycode0 => Key::Key0,
        K::Keycode1 => Key::Key1,
        K::Keycode2 => Key::Key2,
        K::Keycode3 => Key::Key3,
        K::Keycode4 => Key::Key4,
        K::Keycode5 => Key::Key5,
        K::Keycode6 => Key::Key6,
        K::Keycode7 => Key::Key7,
        K::Keycode8 => Key::Key8,
        K::Keycode9 => Key::Key9,
        K::A => Key::A,
        K::B => Key::B,
        K::C => Key::C,
        K::D => Key::D,
        K::E => Key::E,
        K::F => Key::F,
        K::G => Key::G,
        K::H => Key::H,
        K::I => Key::I,
        K::J => Key::J,
        K::K => Key::K,
        K::L => Key::L,
        K::M => Key::M,
        K::N => Key::N,
        K::O => Key::O,
        K::P => Key::P,
        K::Q => Key::Q,
        K::R => Key::R,
        K::S => Key::S,
        K::T => Key::T,
        K::U => Key::U,
        K::V => Key::V,
        K::W => Key::W,
        K::X => Key::X,
        K::Y => Key::Y,
        K::Z => Key::Z,
        K::F1 => Key::F1,
        K::F2 => Key::F2,
        K::F3 => Key::F3,
        K::F4 => Key::F4,
        K::F5 => Key::F5,
        K::F6 => Key::F6,
        K::F7 => Key::F7,
        K::F8 => Key::F8,
        K::F9 => Key::F9,
        K::F10 => Key::F10,
        K::F11 => Key::F11,
        K::F12 => Key::F12,
        K::DpadUp => Key::Up,
        K::DpadDown => Key::Down,
        K::DpadLeft => Key::Left,
        K::DpadRight => Key::Right,
        K::DpadCenter | K::Enter => Key::Enter,
        K::NumpadEnter => Key::NumPadEnter,
        K::Apostrophe => Key::Apostrophe,
        K::Grave => Key::Backquote,
        K::Backslash => Key::Backslash,
        K::Comma => Key::Comma,
        K::Equals => Key::Equal,
        K::LeftBracket => Key::LeftBracket,
        K::RightBracket => Key::RightBracket,
        K::Minus => Key::Minus,
        K::Period => Key::Period,
        K::Semicolon => Key::Semicolon,
        K::Slash => Key::Slash,
        K::Del => Key::Backspace,
        K::ForwardDel => Key::Delete,
        K::MoveHome => Key::Home,
        K::MoveEnd => Key::End,
        K::Insert => Key::Insert,
        K::Menu => Key::Menu,
        K::PageUp => Key::PageUp,
        K::PageDown => Key::PageDown,
        K::Break => Key::Pause,
        K::Space => Key::Space,
        K::Tab => Key::Tab,
        K::NumLock => Key::NumLock,
        K::CapsLock => Key::CapsLock,
        K::ScrollLock => Key::ScrollLock,
        K::ShiftLeft => Key::LeftShift,
        K::ShiftRight => Key::RightShift,
        K::CtrlLeft => Key::LeftCtrl,
        K::CtrlRight => Key::RightCtrl,
        K::AltLeft => Key::LeftAlt,
        K::AltRight => Key::RightAlt,
        K::MetaLeft => Key::LeftSuper,
        K::MetaRight => Key::RightSuper,
        K::Numpad0 => Key::NumPad0,
        K::Numpad1 => Key::NumPad1,
        K::Numpad2 => Key::NumPad2,
        K::Numpad3 => Key::NumPad3,
        K::Numpad4 => Key::NumPad4,
        K::Numpad5 => Key::NumPad5,
        K::Numpad6 => Key::NumPad6,
        K::Numpad7 => Key::NumPad7,
        K::Numpad8 => Key::NumPad8,
        K::Numpad9 => Key::NumPad9,
        K::NumpadDot => Key::NumPadDot,
        K::NumpadDivide => Key::NumPadSlash,
        K::NumpadMultiply => Key::NumPadAsterisk,
        K::NumpadSubtract => Key::NumPadMinus,
        K::NumpadAdd => Key::NumPadPlus,
        // gamepad buttons on Android arrive as keys: A/B as Space/Escape-like actions
        K::ButtonA => Key::Space,
        K::ButtonB => Key::Escape,
        K::ButtonStart => Key::Enter,
        _ => Key::Unknown,
    })
}
