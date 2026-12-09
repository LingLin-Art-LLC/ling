//! iOS backend: UIKit, no storyboard, no Swift.
//!
//! UIKit owns the main thread (`UIApplicationMain` never returns), so the Ling
//! program runs on a thread of its own, the way Android runs it on
//! `android_main`. The classes are registered at run time with objc2's
//! ClassBuilder:
//!
//! - `LingAppDelegate` (UIResponder): builds the window, starts the program
//!   thread, tracks background / foreground;
//! - `LingViewController`: full screen, no status bar, any orientation;
//! - `LingView` (UIView): touches, the on-screen keyboard (UIKeyInput),
//!   hardware keys (UIPress), and a CADisplayLink that puts the latest frame on
//!   the view's layer as a CGImage.
//!
//! `present` (program thread) only fills a shared RGBA buffer; the display link
//! (main thread) turns it into an image, so UIKit is only touched on the main
//! thread.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use objc2::encode::{Encode, Encoding};
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol, Bool, ClassBuilder, Sel};
use objc2::{class, msg_send, sel};

use super::{state, Key, Layout, ScaleMode};

// ── CoreGraphics / UIKit / Foundation C API ──────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGSize {
    width: f64,
    height: f64,
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}
unsafe impl Encode for CGPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

type Id = *mut AnyObject;
const NIL: Id = std::ptr::null_mut();

#[link(name = "UIKit", kind = "framework")]
extern "C" {
    fn UIApplicationMain(argc: c_int, argv: *mut *mut c_char, principal: Id, delegate: Id) -> c_int;
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {
    static NSRunLoopCommonModes: Id;
    fn NSHomeDirectory() -> Id;
}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    static kCAFilterNearest: Id;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(cs: *mut c_void);
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
    ) -> *mut c_void;
    fn CGDataProviderRelease(p: *mut c_void);
    fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
        provider: *mut c_void,
        decode: *const f64,
        should_interpolate: bool,
        intent: i32,
    ) -> *mut c_void;
    fn CGImageRelease(image: *mut c_void);
}

/// RGBX bytes (our `to_rgba` order, alpha ignored): kCGImageAlphaNoneSkipLast, default byte order.
const BITMAP_RGBX: u32 = 5;

fn nsstring(s: &str) -> Id {
    let c = CString::new(s.replace('\0', "")).unwrap_or_default();
    unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

fn rust_string(ns: Id) -> String {
    if ns.is_null() {
        return String::new();
    }
    let p: *const c_char = unsafe { msg_send![ns, UTF8String] };
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

// ── state shared between the UIKit thread and the program thread ─────────────

/// The program, run on its own thread once UIKit is up.
static PROGRAM: OnceLock<fn()> = OnceLock::new();
/// The LingView (for the keyboard calls made from the program thread).
static VIEW: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// Set once the view has a size; `wait_for_surface` waits for it.
static READY: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
/// The app is in the background: the program thread waits in `pump`.
static BACKGROUND: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// The latest frame, RGBX, `w`×`h`; `fresh` until the display link has shown it.
struct Frame {
    px: Vec<u32>,
    w: usize,
    h: usize,
    fresh: bool,
}
static FRAME: Mutex<Frame> = Mutex::new(Frame { px: Vec::new(), w: 0, h: 0, fresh: false });

/// Pixels per point of the view (the screen's scale).
static SCALE: Mutex<f64> = Mutex::new(1.0);

// ── entry point ───────────────────────────────────────────────────────────────

/// Start UIKit and run `program` on its own thread. Never returns. Call it from
/// `main`; `program` typically calls [`unpack_bundle`] and then the runtime.
pub fn run(program: fn()) -> ! {
    let _ = PROGRAM.set(program);
    register_classes();
    let delegate = nsstring("LingAppDelegate");
    unsafe { UIApplicationMain(0, std::ptr::null_mut(), NIL, delegate) };
    std::process::exit(0)
}

/// Copy the program's files from the app bundle (`<App>.app/ling/`, listed in
/// `<App>.app/ling-assets.txt`) into `Library/Application Support/ling`, unless
/// this build's files are there already, and make that the working directory
/// (the bundle itself is read-only). Returns the folder.
pub fn unpack_bundle() -> PathBuf {
    let home = PathBuf::from(rust_string(unsafe { NSHomeDirectory() }));
    let dir = home.join("Library").join("Application Support").join("ling");
    let bundle: Id = unsafe { msg_send![class!(NSBundle), mainBundle] };
    let res = PathBuf::from(rust_string(unsafe { msg_send![bundle, resourcePath] }));
    if let Err(e) = copy_listed(&res, &dir) {
        eprintln!("ling: copying the app's files failed: {e}");
    }
    let _ = std::env::set_current_dir(&dir);
    dir
}

fn copy_listed(res: &Path, dir: &Path) -> std::io::Result<()> {
    let list = std::fs::read_to_string(res.join(super::ASSET_LIST))?;
    let stamp = dir.join(".ling-assets");
    if std::fs::read_to_string(&stamp).ok().as_deref() == Some(list.as_str()) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    for rel in list.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let dst = dir.join(rel);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        if let Err(e) = std::fs::copy(res.join("ling").join(rel), &dst) {
            eprintln!("ling: {rel}: {e}");
        }
    }
    std::fs::write(stamp, list)
}

// ── backend hooks used by mod.rs ──────────────────────────────────────────────

pub(crate) fn wait_for_surface() {
    let (m, cv) = &READY;
    let mut ready = m.lock().unwrap_or_else(|e| e.into_inner());
    while !*ready {
        ready = cv.wait(ready).unwrap_or_else(|e| e.into_inner());
    }
}

/// Input arrives on the main thread straight into the shared state; all the
/// program thread does here is wait while the app is in the background.
pub(crate) fn pump() {
    let (m, cv) = &BACKGROUND;
    let mut bg = m.lock().unwrap_or_else(|e| e.into_inner());
    while *bg && state().open {
        bg = cv.wait(bg).unwrap_or_else(|e| e.into_inner());
    }
}

pub(crate) fn present(buf: &[u32], w: usize, h: usize, mode: ScaleMode) {
    let (layout, bg) = {
        let mut st = state();
        let (sw, sh) = st.screen;
        st.layout = Layout::fit(w, h, sw, sh, mode);
        (st.layout, st.bg)
    };
    let mut f = FRAME.lock().unwrap_or_else(|e| e.into_inner());
    f.px.resize(layout.gw * layout.gh, 0);
    layout.blit(buf, &mut f.px, layout.gw, layout.gh, layout.gw, bg);
    f.w = layout.gw;
    f.h = layout.gh;
    f.fresh = true;
}

pub(crate) fn keyboard(show: bool) {
    let view = VIEW.load(Ordering::Acquire);
    if view.is_null() {
        return;
    }
    let sel = if show { sel!(becomeFirstResponder) } else { sel!(resignFirstResponder) };
    unsafe {
        let _: () = msg_send![view, performSelectorOnMainThread: sel, withObject: NIL, waitUntilDone: Bool::NO];
    }
}

// ── the classes ───────────────────────────────────────────────────────────────

fn register_classes() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // the view
        let mut v = ClassBuilder::new(c"LingView", AnyClass::get(c"UIView").expect("UIKit"))
            .expect("LingView already registered");
        v.add_method(sel!(touchesBegan:withEvent:), touches_began as extern "C-unwind" fn(_, _, _, _));
        v.add_method(sel!(touchesMoved:withEvent:), touches_moved as extern "C-unwind" fn(_, _, _, _));
        v.add_method(sel!(touchesEnded:withEvent:), touches_ended as extern "C-unwind" fn(_, _, _, _));
        v.add_method(sel!(touchesCancelled:withEvent:), touches_cancelled as extern "C-unwind" fn(_, _, _, _));
        v.add_method(sel!(lingTick:), tick as extern "C-unwind" fn(_, _, _));
        v.add_method(sel!(canBecomeFirstResponder), yes as extern "C-unwind" fn(_, _) -> _);
        v.add_method(sel!(hasText), yes as extern "C-unwind" fn(_, _) -> _);
        v.add_method(sel!(insertText:), insert_text as extern "C-unwind" fn(_, _, _));
        v.add_method(sel!(deleteBackward), delete_backward as extern "C-unwind" fn(_, _));
        v.add_method(sel!(pressesBegan:withEvent:), presses_began as extern "C-unwind" fn(_, _, _, _));
        v.add_method(sel!(pressesEnded:withEvent:), presses_ended as extern "C-unwind" fn(_, _, _, _));
        v.add_method(sel!(pressesCancelled:withEvent:), presses_ended as extern "C-unwind" fn(_, _, _, _));
        if let Some(p) = AnyProtocol::get(c"UIKeyInput") {
            v.add_protocol(p);
        }
        v.register();

        // the view controller
        let mut c = ClassBuilder::new(c"LingViewController", AnyClass::get(c"UIViewController").expect("UIKit"))
            .expect("LingViewController already registered");
        c.add_method(sel!(loadView), load_view as extern "C-unwind" fn(_, _));
        c.add_method(sel!(prefersStatusBarHidden), yes as extern "C-unwind" fn(_, _) -> _);
        c.add_method(sel!(prefersHomeIndicatorAutoHidden), yes as extern "C-unwind" fn(_, _) -> _);
        c.add_method(sel!(supportedInterfaceOrientations), all_orientations as extern "C-unwind" fn(_, _) -> _);
        c.register();

        // the app delegate
        let mut d = ClassBuilder::new(c"LingAppDelegate", AnyClass::get(c"UIResponder").expect("UIKit"))
            .expect("LingAppDelegate already registered");
        d.add_method(
            sel!(application:didFinishLaunchingWithOptions:),
            did_finish_launching as extern "C-unwind" fn(_, _, _, _) -> _,
        );
        d.add_method(sel!(applicationDidEnterBackground:), entered_background as extern "C-unwind" fn(_, _, _));
        d.add_method(sel!(applicationWillEnterForeground:), entering_foreground as extern "C-unwind" fn(_, _, _));
        d.add_method(sel!(applicationWillResignActive:), resign_active as extern "C-unwind" fn(_, _, _));
        d.add_method(sel!(applicationDidBecomeActive:), became_active as extern "C-unwind" fn(_, _, _));
        d.add_method(sel!(applicationWillTerminate:), will_terminate as extern "C-unwind" fn(_, _, _));
        if let Some(p) = AnyProtocol::get(c"UIApplicationDelegate") {
            d.add_protocol(p);
        }
        d.register();
    });
}

extern "C-unwind" fn yes(_this: &AnyObject, _sel: Sel) -> Bool {
    Bool::YES
}

/// UIInterfaceOrientationMaskAll: the program letterboxes itself in any orientation.
extern "C-unwind" fn all_orientations(_this: &AnyObject, _sel: Sel) -> usize {
    30
}

extern "C-unwind" fn did_finish_launching(_this: &AnyObject, _sel: Sel, _app: Id, _opts: Id) -> Bool {
    unsafe {
        let screen: Id = msg_send![class!(UIScreen), mainScreen];
        let bounds: CGRect = msg_send![screen, bounds];
        let window: Id = msg_send![class!(UIWindow), alloc];
        let window: Id = msg_send![window, initWithFrame: bounds];
        let vc: Id = msg_send![AnyClass::get(c"LingViewController").unwrap(), alloc];
        let vc: Id = msg_send![vc, init];
        let _: () = msg_send![window, setRootViewController: vc];
        let _: () = msg_send![window, makeKeyAndVisible];
        // the window and controller live as long as the app: never released
    }
    if let Some(program) = PROGRAM.get().copied() {
        std::thread::Builder::new()
            .name("ling".into())
            .stack_size(64 << 20)
            .spawn(program)
            .expect("start the program thread");
    }
    Bool::YES
}

extern "C-unwind" fn load_view(this: &AnyObject, _sel: Sel) {
    unsafe {
        let screen: Id = msg_send![class!(UIScreen), mainScreen];
        let bounds: CGRect = msg_send![screen, bounds];
        let scale: f64 = msg_send![screen, nativeScale];
        let view: Id = msg_send![AnyClass::get(c"LingView").unwrap(), alloc];
        let view: Id = msg_send![view, initWithFrame: bounds];
        let _: () = msg_send![view, setMultipleTouchEnabled: Bool::YES];
        let _: () = msg_send![view, setContentScaleFactor: scale];
        let black: Id = msg_send![class!(UIColor), blackColor];
        let _: () = msg_send![view, setBackgroundColor: black];
        // flexible width + height: follow rotations
        let _: () = msg_send![view, setAutoresizingMask: 2usize | 16usize];
        let layer: Id = msg_send![view, layer];
        let _: () = msg_send![layer, setMagnificationFilter: kCAFilterNearest];
        let _: () = msg_send![this, setView: view];
        VIEW.store(view, Ordering::Release);
        *SCALE.lock().unwrap_or_else(|e| e.into_inner()) = scale;

        // draw each screen refresh
        let link: Id = msg_send![class!(CADisplayLink), displayLinkWithTarget: view, selector: sel!(lingTick:)];
        let run_loop: Id = msg_send![class!(NSRunLoop), mainRunLoop];
        let _: () = msg_send![link, addToRunLoop: run_loop, forMode: NSRunLoopCommonModes];
    }
}

/// Main thread, once per screen refresh: note the view's size, show a new frame.
extern "C-unwind" fn tick(this: &AnyObject, _sel: Sel, _link: Id) {
    let scale = *SCALE.lock().unwrap_or_else(|e| e.into_inner());
    let bounds: CGRect = unsafe { msg_send![this, bounds] };
    let (sw, sh) = ((bounds.size.width * scale).round() as usize, (bounds.size.height * scale).round() as usize);
    if sw > 0 && sh > 0 {
        state().screen = (sw, sh);
        let (m, cv) = &READY;
        let mut ready = m.lock().unwrap_or_else(|e| e.into_inner());
        if !*ready {
            *ready = true;
            cv.notify_all();
        }
    }
    let (px, w, h) = {
        let mut f = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if !f.fresh || f.w == 0 || f.h == 0 {
            return;
        }
        f.fresh = false;
        (f.px.clone(), f.w, f.h)
    };
    unsafe {
        // the image owns a copy of the pixels; CoreGraphics frees it with the image
        let boxed: Box<Vec<u32>> = Box::new(px);
        let len = boxed.len() * 4;
        let data = boxed.as_ptr() as *const c_void;
        let info = Box::into_raw(boxed) as *mut c_void;
        unsafe extern "C" fn release(info: *mut c_void, _data: *const c_void, _size: usize) {
            drop(unsafe { Box::from_raw(info as *mut Vec<u32>) });
        }
        let provider = CGDataProviderCreateWithData(info, data, len, Some(release));
        let space = CGColorSpaceCreateDeviceRGB();
        let image = CGImageCreate(w, h, 8, 32, w * 4, space, BITMAP_RGBX, provider, std::ptr::null(), false, 0);
        CGColorSpaceRelease(space);
        CGDataProviderRelease(provider);
        if !image.is_null() {
            let layer: Id = msg_send![this, layer];
            let _: () = msg_send![layer, setContents: image as Id];
            CGImageRelease(image);
        }
    }
}

/// Each UITouch in `touches` (an NSSet) as (id, x, y) in screen pixels.
fn each_touch(view: &AnyObject, touches: Id, mut f: impl FnMut(i64, f32, f32)) {
    let scale = *SCALE.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let all: Id = msg_send![touches, allObjects];
        let n: usize = msg_send![all, count];
        for i in 0..n {
            let t: Id = msg_send![all, objectAtIndex: i];
            let p: CGPoint = msg_send![t, locationInView: view];
            f(t as i64, (p.x * scale) as f32, (p.y * scale) as f32);
        }
    }
}

extern "C-unwind" fn touches_began(this: &AnyObject, _sel: Sel, touches: Id, _ev: Id) {
    each_touch(this, touches, |id, x, y| state().touch(id, x, y, true));
}
extern "C-unwind" fn touches_moved(this: &AnyObject, _sel: Sel, touches: Id, _ev: Id) {
    each_touch(this, touches, |id, x, y| state().touch(id, x, y, true));
}
extern "C-unwind" fn touches_ended(this: &AnyObject, _sel: Sel, touches: Id, _ev: Id) {
    each_touch(this, touches, |id, x, y| state().touch(id, x, y, false));
}
extern "C-unwind" fn touches_cancelled(this: &AnyObject, _sel: Sel, touches: Id, _ev: Id) {
    each_touch(this, touches, |id, x, y| state().touch(id, x, y, false));
}

/// Text from the on-screen keyboard: characters, plus Enter as a key.
extern "C-unwind" fn insert_text(_this: &AnyObject, _sel: Sel, text: Id) {
    let s = rust_string(text);
    let mut st = state();
    for c in s.chars() {
        if c == '\n' {
            st.key(Key::Enter, true, false);
            st.key(Key::Enter, false, false);
        } else if !c.is_control() {
            st.chars.push(c as u32);
        }
    }
}

extern "C-unwind" fn delete_backward(_this: &AnyObject, _sel: Sel) {
    let mut st = state();
    st.key(Key::Backspace, true, false);
    st.key(Key::Backspace, false, false);
}

/// Hardware keyboards (iOS 13.4+): UIPress.key.keyCode is a USB HID usage.
fn each_press(presses: Id, mut f: impl FnMut(Key, Option<char>)) {
    unsafe {
        let all: Id = msg_send![presses, allObjects];
        let n: usize = msg_send![all, count];
        for i in 0..n {
            let press: Id = msg_send![all, objectAtIndex: i];
            let responds: Bool = msg_send![press, respondsToSelector: sel!(key)];
            if !responds.as_bool() {
                continue;
            }
            let key: Id = msg_send![press, key];
            if key.is_null() {
                continue;
            }
            let code: isize = msg_send![key, keyCode];
            let chars = rust_string(msg_send![key, characters]);
            let ch = chars.chars().next().filter(|c| !c.is_control());
            f(hid_key(code), ch);
        }
    }
}

extern "C-unwind" fn presses_began(_this: &AnyObject, _sel: Sel, presses: Id, _ev: Id) {
    each_press(presses, |k, ch| {
        let mut st = state();
        if k != Key::Unknown {
            st.key(k, true, false);
        }
        if let Some(c) = ch {
            st.chars.push(c as u32);
        }
    });
}

extern "C-unwind" fn presses_ended(_this: &AnyObject, _sel: Sel, presses: Id, _ev: Id) {
    each_press(presses, |k, _| {
        if k != Key::Unknown {
            state().key(k, false, false);
        }
    });
}

extern "C-unwind" fn entered_background(_this: &AnyObject, _sel: Sel, _app: Id) {
    *BACKGROUND.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
}
extern "C-unwind" fn entering_foreground(_this: &AnyObject, _sel: Sel, _app: Id) {
    let (m, cv) = &BACKGROUND;
    *m.lock().unwrap_or_else(|e| e.into_inner()) = false;
    cv.notify_all();
}
extern "C-unwind" fn resign_active(_this: &AnyObject, _sel: Sel, _app: Id) {
    let mut st = state();
    st.active = false;
    st.clear_touches();
}
extern "C-unwind" fn became_active(_this: &AnyObject, _sel: Sel, _app: Id) {
    state().active = true;
}
extern "C-unwind" fn will_terminate(_this: &AnyObject, _sel: Sel, _app: Id) {
    state().open = false;
    let (m, cv) = &BACKGROUND;
    *m.lock().unwrap_or_else(|e| e.into_inner()) = false;
    cv.notify_all();
}

/// USB HID keyboard usage (UIKeyboardHIDUsage) → minifb key.
fn hid_key(code: isize) -> Key {
    const LETTERS: [Key; 26] = [
        Key::A, Key::B, Key::C, Key::D, Key::E, Key::F, Key::G, Key::H, Key::I, Key::J, Key::K, Key::L, Key::M,
        Key::N, Key::O, Key::P, Key::Q, Key::R, Key::S, Key::T, Key::U, Key::V, Key::W, Key::X, Key::Y, Key::Z,
    ];
    const DIGITS: [Key; 10] =
        [Key::Key1, Key::Key2, Key::Key3, Key::Key4, Key::Key5, Key::Key6, Key::Key7, Key::Key8, Key::Key9, Key::Key0];
    const FKEYS: [Key; 12] =
        [Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8, Key::F9, Key::F10, Key::F11, Key::F12];
    match code {
        0x04..=0x1D => LETTERS[(code - 0x04) as usize],
        0x1E..=0x27 => DIGITS[(code - 0x1E) as usize],
        0x3A..=0x45 => FKEYS[(code - 0x3A) as usize],
        0x28 => Key::Enter,
        0x29 => Key::Escape,
        0x2A => Key::Backspace,
        0x2B => Key::Tab,
        0x2C => Key::Space,
        0x2D => Key::Minus,
        0x2E => Key::Equal,
        0x2F => Key::LeftBracket,
        0x30 => Key::RightBracket,
        0x31 => Key::Backslash,
        0x33 => Key::Semicolon,
        0x34 => Key::Apostrophe,
        0x35 => Key::Backquote,
        0x36 => Key::Comma,
        0x37 => Key::Period,
        0x38 => Key::Slash,
        0x39 => Key::CapsLock,
        0x49 => Key::Insert,
        0x4A => Key::Home,
        0x4B => Key::PageUp,
        0x4C => Key::Delete,
        0x4D => Key::End,
        0x4E => Key::PageDown,
        0x4F => Key::Right,
        0x50 => Key::Left,
        0x51 => Key::Down,
        0x52 => Key::Up,
        0xE0 => Key::LeftCtrl,
        0xE1 => Key::LeftShift,
        0xE2 => Key::LeftAlt,
        0xE3 => Key::LeftSuper,
        0xE4 => Key::RightCtrl,
        0xE5 => Key::RightShift,
        0xE6 => Key::RightAlt,
        0xE7 => Key::RightSuper,
        _ => Key::Unknown,
    }
}
