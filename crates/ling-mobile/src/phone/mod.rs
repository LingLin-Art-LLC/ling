//! The phone window: minifb's API (the parts Ling uses) over a full-screen
//! framebuffer, for Android and iOS. Built on every platform so its maths is
//! tested on the desktop (with a headless backend there).
//!
//! How a frame reaches the screen: the program draws into its own `u32`
//! framebuffer (0x00RRGGBB) and calls `update_with_buffer`. The backend picks a
//! surface geometry with the screen's aspect ratio that contains the buffer
//! (letterboxed for `AspectRatioStretch`), copies the buffer in, and lets the
//! compositor scale it to the display. Touches come back through the same
//! mapping, so the program sees them in framebuffer pixels, like a mouse.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

mod key;
pub use key::Key;

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "ios")]
pub mod ios;
#[cfg(target_os = "ios")]
use ios as backend;
#[cfg(target_os = "android")]
use android as backend;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod headless;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use headless as backend;

/// The file listing every file an app package carries for the program, one
/// path per line after a `# <stamp>` line; written by `ling build`, read at
/// first launch to unpack the files (Android's AAssetManager can't list folders).
pub const ASSET_LIST: &str = "ling-assets.txt";

// ── minifb's public types ─────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
pub enum Scale {
    FitScreen,
    X1,
    X2,
    X4,
    X8,
    X16,
    X32,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum KeyRepeat {
    Yes,
    No,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum MouseMode {
    Pass,
    Clamp,
    Discard,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum CursorStyle {
    Arrow,
    Ibeam,
    Crosshair,
    ClosedHand,
    OpenHand,
    ResizeLeftRight,
    ResizeUpDown,
    ResizeAll,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScaleMode {
    Stretch,
    AspectRatioStretch,
    Center,
    UpperLeft,
}

#[derive(Clone, Copy, Debug)]
pub struct WindowOptions {
    pub borderless: bool,
    pub title: bool,
    pub resize: bool,
    pub scale: Scale,
    pub scale_mode: ScaleMode,
    pub topmost: bool,
    pub transparency: bool,
    pub none: bool,
}

impl Default for WindowOptions {
    fn default() -> Self {
        WindowOptions {
            borderless: false,
            title: true,
            resize: false,
            scale: Scale::X1,
            scale_mode: ScaleMode::Stretch,
            topmost: false,
            transparency: false,
            none: false,
        }
    }
}

pub trait InputCallback {
    fn add_char(&mut self, uni_char: u32);
    fn set_key_state(&mut self, _key: Key, _state: bool) {}
}

#[derive(Debug)]
pub enum Error {
    MenusNotSupported,
    MenuExists(String),
    WindowCreate(String),
    UpdateFailed(String),
}

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::MenusNotSupported => write!(f, "menus are not supported on this platform"),
            Error::MenuExists(m) => write!(f, "menu already exists: {m}"),
            Error::WindowCreate(m) => write!(f, "failed to create window: {m}"),
            Error::UpdateFailed(m) => write!(f, "failed to update window: {m}"),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

// ── input state shared by the platform backends ───────────────────────────────

/// One finger on the screen, in framebuffer pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Touch {
    pub id: i64,
    pub x: f32,
    pub y: f32,
}

/// Where the framebuffer sits on the surface: the surface buffers are `gw`×`gh`
/// with the framebuffer (`bw`×`bh`) placed at (`ox`, `oy`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub gw: usize,
    pub gh: usize,
    pub ox: usize,
    pub oy: usize,
    pub bw: usize,
    pub bh: usize,
}

impl Layout {
    /// Fit a `bw`×`bh` framebuffer onto a `sw`×`sh` screen. `Stretch` fills the
    /// screen (distorting); every other mode keeps square pixels and pads the
    /// short axis, centred (`UpperLeft` pads right/bottom).
    pub fn fit(bw: usize, bh: usize, sw: usize, sh: usize, mode: ScaleMode) -> Layout {
        let (bw, bh) = (bw.max(1), bh.max(1));
        if mode == ScaleMode::Stretch || sw == 0 || sh == 0 {
            return Layout { gw: bw, gh: bh, ox: 0, oy: 0, bw, bh };
        }
        // compare bw/bh with sw/sh without floats: bw*sh vs sw*bh
        let (gw, gh) = if bw * sh >= sw * bh {
            (bw, (bw * sh + sw / 2) / sw) // buffer is wider: pad top/bottom
        } else {
            ((bh * sw + sh / 2) / sh, bh) // buffer is taller: pad left/right
        };
        let (gw, gh) = (gw.max(bw), gh.max(bh));
        let (ox, oy) = if mode == ScaleMode::UpperLeft { (0, 0) } else { ((gw - bw) / 2, (gh - bh) / 2) };
        Layout { gw, gh, ox, oy, bw, bh }
    }

    /// A screen position (`sx`, `sy` on a `sw`×`sh` screen) in framebuffer pixels.
    pub fn to_buffer(&self, sx: f32, sy: f32, sw: f32, sh: f32) -> (f32, f32) {
        let gx = if sw > 0.0 { sx * self.gw as f32 / sw } else { sx };
        let gy = if sh > 0.0 { sy * self.gh as f32 / sh } else { sy };
        (gx - self.ox as f32, gy - self.oy as f32)
    }

    /// Copy a 0x00RRGGBB framebuffer into an RGBA8888 surface buffer
    /// (`dst_w`×`dst_h`, `stride` pixels per row), filling the padding with `bg`.
    pub fn blit(&self, src: &[u32], dst: &mut [u32], dst_w: usize, dst_h: usize, stride: usize, bg: u32) {
        let bg = to_rgba(bg);
        for y in 0..dst_h {
            let row = &mut dst[y * stride..y * stride + dst_w];
            let by = y.wrapping_sub(self.oy);
            if by >= self.bh {
                row.fill(bg);
                continue;
            }
            let src_row = &src[by * self.bw..by * self.bw + self.bw];
            let x0 = self.ox.min(dst_w);
            let x1 = (self.ox + self.bw).min(dst_w);
            row[..x0].fill(bg);
            for (d, s) in row[x0..x1].iter_mut().zip(src_row) {
                *d = to_rgba(*s);
            }
            row[x1..].fill(bg);
        }
    }
}

/// 0x00RRGGBB → little-endian RGBA8888 (bytes R, G, B, 255).
#[inline]
pub fn to_rgba(c: u32) -> u32 {
    0xFF00_0000 | ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

pub(crate) struct State {
    pub open: bool,
    pub active: bool,
    pub keys_down: BTreeSet<Key>,
    pub keys_pressed: Vec<(Key, bool)>, // (key, is_repeat) since the last update
    pub keys_released: Vec<Key>,
    pub chars: Vec<u32>,
    pub key_events: Vec<(Key, bool)>,
    pub touches: Vec<Touch>,
    pub mouse: Option<(f32, f32)>,
    pub mouse_down: [bool; 3],
    pub scroll: Option<(f32, f32)>,
    pub layout: Layout,
    pub screen: (usize, usize),
    pub bg: u32,
    pub want_keyboard: Option<bool>,
    /// fingers that touched down since the program's last frame
    pub fresh: Vec<i64>,
    /// fingers lifted in the same frame they touched down: kept for one frame so
    /// a quick tap is still seen as a press
    pub deferred_up: Vec<i64>,
}

static STATE: Mutex<State> = Mutex::new(State {
    open: true,
    active: true,
    keys_down: BTreeSet::new(),
    keys_pressed: Vec::new(),
    keys_released: Vec::new(),
    chars: Vec::new(),
    key_events: Vec::new(),
    touches: Vec::new(),
    mouse: None,
    mouse_down: [false; 3],
    scroll: None,
    layout: Layout { gw: 1, gh: 1, ox: 0, oy: 0, bw: 1, bh: 1 },
    screen: (0, 0),
    bg: 0,
    want_keyboard: None,
    fresh: Vec::new(),
    deferred_up: Vec::new(),
});

pub(crate) fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))] // the headless backend feeds no input
impl State {
    pub fn key(&mut self, k: Key, down: bool, repeat: bool) {
        if down {
            self.keys_down.insert(k);
            self.keys_pressed.push((k, repeat));
        } else {
            self.keys_down.remove(&k);
            self.keys_released.push(k);
        }
        if !repeat {
            self.key_events.push((k, down));
        }
    }

    /// A finger moved to screen position (`sx`, `sy`): record it in framebuffer pixels.
    pub fn touch(&mut self, id: i64, sx: f32, sy: f32, down: bool) {
        let (sw, sh) = (self.screen.0 as f32, self.screen.1 as f32);
        let (x, y) = self.layout.to_buffer(sx, sy, sw, sh);
        if !down && self.fresh.contains(&id) {
            // a tap shorter than a frame: lift it after the program has seen it
            if let Some(t) = self.touches.iter_mut().find(|t| t.id == id) {
                (t.x, t.y) = (x, y);
            }
            self.deferred_up.push(id);
        } else if !down {
            self.touches.retain(|t| t.id != id);
        } else if let Some(t) = self.touches.iter_mut().find(|t| t.id == id) {
            (t.x, t.y) = (x, y);
        } else {
            self.touches.push(Touch { id, x, y });
            self.fresh.push(id);
        }
        // the first finger down drives the mouse; it stays where it was lifted
        let primary = self.touches.first().map(|t| t.id).unwrap_or(id);
        if id == primary {
            self.mouse = Some((x, y));
        }
        self.mouse_down[0] = !self.touches.is_empty();
        self.mouse_down[2] = self.touches.len() >= 2; // two fingers = right button
    }

    pub fn clear_touches(&mut self) {
        self.touches.clear();
        self.fresh.clear();
        self.deferred_up.clear();
        self.mouse_down = [false; 3];
    }

    /// A new frame: lift the quick taps the last frame showed, and start
    /// counting fresh touches again.
    pub fn next_frame(&mut self) {
        self.fresh.clear();
        if !self.deferred_up.is_empty() {
            let up = std::mem::take(&mut self.deferred_up);
            self.touches.retain(|t| !up.contains(&t.id));
            self.mouse_down[0] = !self.touches.is_empty();
            self.mouse_down[2] = self.touches.len() >= 2;
        }
    }
}

// ── the window ────────────────────────────────────────────────────────────────

pub struct Window {
    width: usize,
    height: usize,
    scale_mode: ScaleMode,
    callback: Option<Box<dyn InputCallback>>,
    frame_time: Option<Duration>,
    last_frame: Instant,
    // what the program saw this frame (cleared by update)
    pressed: Vec<(Key, bool)>,
    released: Vec<Key>,
    scroll: Option<(f32, f32)>,
}

impl fmt::Debug for Window {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("Window").field(&format_args!("..")).finish()
    }
}

impl Window {
    /// The phone has one full-screen surface: "opening" a window claims it at the
    /// framebuffer size `width`×`height` (waiting for the surface if the app is
    /// still starting).
    ///
    /// The picture always keeps its aspect ratio: a desktop window can be sized
    /// to the framebuffer, but a phone screen can't, so `Stretch` would distort.
    pub fn new(_name: &str, width: usize, height: usize, mut opts: WindowOptions) -> Result<Window> {
        if opts.scale_mode == ScaleMode::Stretch {
            opts.scale_mode = ScaleMode::AspectRatioStretch;
        }
        backend::wait_for_surface();
        let mut st = state();
        st.open = true;
        st.layout = Layout::fit(width, height, st.screen.0, st.screen.1, opts.scale_mode);
        drop(st);
        Ok(Window {
            width: width.max(1),
            height: height.max(1),
            scale_mode: opts.scale_mode,
            callback: None,
            frame_time: None,
            last_frame: Instant::now(),
            pressed: Vec::new(),
            released: Vec::new(),
            scroll: None,
        })
    }

    pub fn set_title(&mut self, _title: &str) {}
    pub fn get_window_handle(&self) -> *mut std::ffi::c_void {
        std::ptr::null_mut()
    }
    pub fn set_position(&mut self, _x: isize, _y: isize) {}
    pub fn get_position(&self) -> (isize, isize) {
        (0, 0)
    }
    pub fn topmost(&self, _topmost: bool) {}
    pub fn set_background_color(&mut self, red: u8, green: u8, blue: u8) {
        state().bg = (red as u32) << 16 | (green as u32) << 8 | blue as u32;
    }
    pub fn set_cursor_visibility(&mut self, _visibility: bool) {}
    pub fn set_cursor_style(&mut self, _cursor: CursorStyle) {}
    pub fn set_key_repeat_delay(&mut self, _delay: f32) {}
    pub fn set_key_repeat_rate(&mut self, _rate: f32) {}

    pub fn limit_update_rate(&mut self, time: Option<Duration>) {
        self.frame_time = time;
    }
    pub fn set_target_fps(&mut self, fps: usize) {
        self.frame_time = match fps {
            0 => None,
            n => Some(Duration::from_secs_f64(1.0 / n as f64)),
        };
    }

    pub fn update_with_buffer(&mut self, buffer: &[u32], width: usize, height: usize) -> Result<()> {
        if buffer.len() < width * height {
            return Err(Error::UpdateFailed(format!(
                "buffer holds {} pixels, {}x{} needs {}",
                buffer.len(),
                width,
                height,
                width * height
            )));
        }
        self.width = width.max(1);
        self.height = height.max(1);
        self.pump();
        backend::present(buffer, self.width, self.height, self.scale_mode);
        self.pace();
        Ok(())
    }

    pub fn update(&mut self) {
        self.pump();
        self.pace();
    }

    fn pump(&mut self) {
        state().next_frame();
        backend::pump();
        let mut st = state();
        let (sw, sh) = st.screen;
        st.layout = Layout::fit(self.width, self.height, sw, sh, self.scale_mode);
        self.pressed = std::mem::take(&mut st.keys_pressed);
        self.released = std::mem::take(&mut st.keys_released);
        self.scroll = st.scroll.take();
        let chars = std::mem::take(&mut st.chars);
        let events = std::mem::take(&mut st.key_events);
        drop(st);
        if let Some(cb) = self.callback.as_mut() {
            for (k, down) in events {
                cb.set_key_state(k, down);
            }
            for c in chars {
                cb.add_char(c);
            }
        }
    }

    fn pace(&mut self) {
        if let Some(ft) = self.frame_time {
            let el = self.last_frame.elapsed();
            if el < ft {
                std::thread::sleep(ft - el);
            }
        }
        self.last_frame = Instant::now();
    }

    pub fn is_open(&self) -> bool {
        state().open
    }
    pub fn is_active(&mut self) -> bool {
        state().active
    }

    /// The framebuffer size: touches are reported in framebuffer pixels, so the
    /// "client area" is the framebuffer itself.
    pub fn get_size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn get_mouse_pos(&self, mode: MouseMode) -> Option<(f32, f32)> {
        let (x, y) = state().mouse?;
        let (w, h) = (self.width as f32, self.height as f32);
        match mode {
            MouseMode::Pass => Some((x, y)),
            MouseMode::Clamp => Some((x.clamp(0.0, w - 1.0), y.clamp(0.0, h - 1.0))),
            MouseMode::Discard => (x >= 0.0 && y >= 0.0 && x < w && y < h).then_some((x, y)),
        }
    }
    pub fn get_unscaled_mouse_pos(&self, mode: MouseMode) -> Option<(f32, f32)> {
        self.get_mouse_pos(mode)
    }
    pub fn get_mouse_down(&self, button: MouseButton) -> bool {
        let st = state();
        match button {
            MouseButton::Left => st.mouse_down[0],
            MouseButton::Middle => st.mouse_down[1],
            MouseButton::Right => st.mouse_down[2],
        }
    }
    pub fn get_scroll_wheel(&self) -> Option<(f32, f32)> {
        self.scroll
    }

    pub fn get_keys(&self) -> Vec<Key> {
        state().keys_down.iter().copied().collect()
    }
    pub fn get_keys_pressed(&self, repeat: KeyRepeat) -> Vec<Key> {
        self.pressed
            .iter()
            .filter(|(_, r)| repeat == KeyRepeat::Yes || !*r)
            .map(|(k, _)| *k)
            .collect()
    }
    pub fn get_keys_released(&self) -> Vec<Key> {
        self.released.clone()
    }
    pub fn is_key_down(&self, key: Key) -> bool {
        state().keys_down.contains(&key)
    }
    pub fn is_key_pressed(&self, key: Key, repeat: KeyRepeat) -> bool {
        self.pressed.iter().any(|(k, r)| *k == key && (repeat == KeyRepeat::Yes || !*r))
    }
    pub fn is_key_released(&self, key: Key) -> bool {
        self.released.contains(&key)
    }

    pub fn set_input_callback(&mut self, callback: Box<dyn InputCallback>) {
        self.callback = Some(callback);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        state().clear_touches();
    }
}

// ── phone extras (not in minifb) ──────────────────────────────────────────────

/// Every finger currently on the screen, in framebuffer pixels.
pub fn touches() -> Vec<Touch> {
    state().touches.clone()
}

/// Show or hide the on-screen keyboard. Typed text arrives through the window's
/// key and character input, the same as a hardware keyboard.
pub fn show_keyboard(show: bool) {
    state().want_keyboard = Some(show);
    backend::keyboard(show);
}

/// The screen size in physical pixels (0×0 before the surface exists).
pub fn screen_size() -> (usize, usize) {
    state().screen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_letterboxes_wide_buffer_on_tall_screen() {
        // 320x180 game on a 1080x2400 portrait phone: pad top and bottom
        let l = Layout::fit(320, 180, 1080, 2400, ScaleMode::AspectRatioStretch);
        assert_eq!((l.gw, l.ox), (320, 0));
        assert_eq!(l.gh, 711); // 320 * 2400 / 1080, rounded
        assert_eq!(l.oy, (711 - 180) / 2);
    }

    #[test]
    fn fit_pillarboxes_tall_buffer_on_wide_screen() {
        let l = Layout::fit(100, 200, 2000, 1000, ScaleMode::AspectRatioStretch);
        assert_eq!((l.gw, l.gh, l.ox, l.oy), (400, 200, 150, 0));
    }

    #[test]
    fn stretch_uses_buffer_size() {
        let l = Layout::fit(320, 180, 1080, 2400, ScaleMode::Stretch);
        assert_eq!((l.gw, l.gh, l.ox, l.oy), (320, 180, 0, 0));
    }

    #[test]
    fn touch_maps_back_to_buffer_pixels() {
        let l = Layout::fit(100, 200, 2000, 1000, ScaleMode::AspectRatioStretch);
        // screen centre → buffer centre
        let (x, y) = l.to_buffer(1000.0, 500.0, 2000.0, 1000.0);
        assert!((x - 50.0).abs() < 0.01 && (y - 100.0).abs() < 0.01);
        // left edge of the picture (screen x = 150 * 5)
        let (x, _) = l.to_buffer(750.0, 0.0, 2000.0, 1000.0);
        assert!(x.abs() < 0.01);
    }

    #[test]
    fn blit_converts_and_pads() {
        let l = Layout { gw: 4, gh: 3, ox: 1, oy: 1, bw: 2, bh: 1 };
        let src = [0x00112233, 0x00445566];
        let mut dst = [0u32; 5 * 3]; // stride 5
        l.blit(&src, &mut dst, 4, 3, 5, 0x000000FF);
        let bg = to_rgba(0x0000_00FF);
        assert_eq!(dst[0], bg);
        assert_eq!(dst[5], bg);
        assert_eq!(dst[6], 0xFF332211);
        assert_eq!(dst[7], 0xFF665544);
        assert_eq!(dst[8], bg);
        assert_eq!(dst[9], 0); // past the row width: untouched
    }

    #[test]
    fn quick_tap_lasts_one_frame() {
        let mut st = State {
            open: true,
            active: true,
            keys_down: BTreeSet::new(),
            keys_pressed: Vec::new(),
            keys_released: Vec::new(),
            chars: Vec::new(),
            key_events: Vec::new(),
            touches: Vec::new(),
            mouse: None,
            mouse_down: [false; 3],
            scroll: None,
            layout: Layout::fit(100, 100, 100, 100, ScaleMode::Stretch),
            screen: (100, 100),
            bg: 0,
            want_keyboard: None,
            fresh: Vec::new(),
            deferred_up: Vec::new(),
        };
        st.next_frame();
        st.touch(7, 10.0, 20.0, true);
        st.touch(7, 10.0, 20.0, false); // lifted before the frame
        assert!(st.mouse_down[0], "the tap is visible this frame");
        assert_eq!(st.mouse, Some((10.0, 20.0)));
        st.next_frame();
        assert!(!st.mouse_down[0], "and released the next");
        // a held finger lifts immediately
        st.touch(8, 1.0, 1.0, true);
        st.next_frame();
        st.touch(8, 1.0, 1.0, false);
        assert!(!st.mouse_down[0]);
    }

    #[test]
    fn rgba_order() {
        assert_eq!(to_rgba(0x00FF0000).to_le_bytes(), [0xFF, 0, 0, 0xFF]);
    }
}
