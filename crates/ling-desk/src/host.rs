//! Desktop systems: std sockets and files, the engine's thread, and on Windows the
//! screen (GDI, the primary monitor) and SendInput. Elsewhere this device can view
//! others but has no screen to offer yet.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::engine::{Desk, Input, Io, Net, PORT};

enum Sock {
    Dialing(Receiver<Option<TcpStream>>),
    Open(TcpStream),
    Closed,
}

pub struct StdIo {
    dir: PathBuf,
    port: u16,
    t0: Instant,
    listener: Option<TcpListener>,
    udp: Option<UdpSocket>,
    socks: HashMap<usize, Sock>,
    next: usize,
    cores: usize,
    /// The last notice (the app shows it).
    pub notices: Vec<String>,
    /// Tests: a picture instead of the real screen, and the input it received.
    pub fake: Option<(usize, usize, Vec<u32>)>,
    pub injected: Vec<Input>,
    #[cfg(windows)]
    screen: win::Screen,
}

impl StdIo {
    pub fn new(dir: PathBuf, port: u16) -> StdIo {
        let udp = (port == PORT).then(beacon_socket).flatten();
        StdIo {
            dir,
            port,
            t0: Instant::now(),
            listener: None,
            udp,
            socks: HashMap::new(),
            next: 1,
            cores: std::thread::available_parallelism().map_or(1, |n| n.get()).min(8),
            notices: Vec::new(),
            fake: None,
            injected: Vec::new(),
            #[cfg(windows)]
            screen: win::Screen::default(),
        }
    }

    fn add(&mut self, s: Sock) -> usize {
        self.next += 1;
        self.socks.insert(self.next, s);
        self.next
    }

    /// The port really listened on (tests pass 0).
    pub fn local_port(&self) -> u16 {
        self.listener.as_ref().and_then(|l| l.local_addr().ok()).map_or(0, |a| a.port())
    }
}

fn beacon_socket() -> Option<UdpSocket> {
    let s = UdpSocket::bind(("0.0.0.0", PORT)).ok()?;
    s.set_broadcast(true).ok()?;
    s.set_nonblocking(true).ok()?;
    Some(s)
}

/// Where the key and the trusted devices live.
pub fn data_dir() -> PathBuf {
    let var = |n: &str| std::env::var_os(n).map(PathBuf::from);
    var("LINGDESK_DIR")
        .or_else(|| var("LOCALAPPDATA").map(|p| p.join("LingDesk")))
        .or_else(|| var("HOME").map(|p| p.join(".lingdesk")))
        .unwrap_or_else(|| PathBuf::from("lingdesk-data"))
}

pub fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
        .unwrap_or_else(|_| "Desktop".into())
}

impl Io for StdIo {
    fn now_ms(&mut self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    fn listen(&mut self, on: bool) -> bool {
        self.listener = None;
        if on {
            self.listener = TcpListener::bind(("0.0.0.0", self.port)).ok().filter(|l| l.set_nonblocking(true).is_ok());
        }
        self.listener.is_some() == on
    }

    fn accept(&mut self) -> Option<usize> {
        let (s, _) = self.listener.as_ref()?.accept().ok()?;
        s.set_nonblocking(true).ok()?;
        let _ = s.set_nodelay(true);
        Some(self.add(Sock::Open(s)))
    }

    fn connect(&mut self, addr: &str, port: u16) -> Option<usize> {
        let target = if addr.contains(':') { addr.to_string() } else { format!("{addr}:{port}") };
        let (tx, rx) = channel();
        // name lookup and connect wait, so they get a thread
        std::thread::spawn(move || {
            let s = target.to_socket_addrs().ok().and_then(|mut l| l.find_map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(6)).ok()));
            let s = s.filter(|s| s.set_nonblocking(true).is_ok());
            if let Some(s) = &s {
                let _ = s.set_nodelay(true);
            }
            let _ = tx.send(s);
        });
        Some(self.add(Sock::Dialing(rx)))
    }

    fn state(&mut self, h: usize) -> Net {
        let Some(s) = self.socks.get_mut(&h) else { return Net::Closed };
        if let Sock::Dialing(rx) = s {
            match rx.try_recv() {
                Ok(Some(t)) => *s = Sock::Open(t),
                Ok(None) => *s = Sock::Closed,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Net::Connecting,
                Err(_) => *s = Sock::Closed,
            }
        }
        if matches!(s, Sock::Open(_)) { Net::Open } else { Net::Closed }
    }

    fn read(&mut self, h: usize, buf: &mut [u8]) -> usize {
        let Some(s) = self.socks.get_mut(&h) else { return 0 };
        let Sock::Open(t) = s else { return 0 };
        match t.read(buf) {
            Ok(n) if n > 0 => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => 0,
            _ => {
                *s = Sock::Closed;
                0
            },
        }
    }

    fn write(&mut self, h: usize, data: &[u8]) -> usize {
        let Some(s) = self.socks.get_mut(&h) else { return 0 };
        let Sock::Open(t) = s else { return 0 };
        match t.write(data) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => 0,
            Err(_) => {
                *s = Sock::Closed;
                0
            },
        }
    }

    fn close(&mut self, h: usize) {
        self.socks.remove(&h);
    }

    fn beacon_send(&mut self, data: &[u8]) {
        if let Some(u) = &self.udp {
            let _ = u.send_to(data, ("255.255.255.255", PORT));
        }
    }

    fn beacon_recv(&mut self) -> Option<(String, Vec<u8>)> {
        let mut b = [0u8; 256];
        let (n, from) = self.udp.as_ref()?.recv_from(&mut b).ok()?;
        Some((from.ip().to_string(), b[..n].to_vec()))
    }

    fn capture(&mut self, px: &mut Vec<u32>) -> Option<(usize, usize)> {
        if let Some((w, h, p)) = &self.fake {
            px.clone_from(p);
            return Some((*w, *h));
        }
        #[cfg(windows)]
        return self.screen.grab(px);
        #[cfg(not(windows))]
        None
    }

    fn inject(&mut self, i: Input) {
        if self.fake.is_some() {
            self.injected.push(i);
            return;
        }
        #[cfg(windows)]
        self.screen.inject(i);
    }

    fn parallel(&mut self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..self.cores.min(n) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    f(i);
                });
            }
        });
    }

    fn cores(&self) -> usize {
        self.cores
    }

    fn load(&mut self, name: &str) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join(name)).ok()
    }

    fn save(&mut self, name: &str, data: &[u8]) -> bool {
        let (to, tmp) = (self.dir.join(name), self.dir.join(format!("{name}.new")));
        if std::fs::create_dir_all(&self.dir).is_err() || std::fs::write(&tmp, data).is_err() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &to).is_ok()
    }

    fn notice(&mut self, text: &str) {
        eprintln!("LingDesk: {text}");
        self.notices.push(text.to_string());
    }
}

pub struct Shared {
    pub desk: Desk,
    pub io: StdIo,
}

/// The engine on its own thread, for as long as the handle lives.
pub struct Running(Arc<Mutex<Shared>>);

impl Running {
    pub fn start(desk: Desk, io: StdIo) -> Running {
        let sh = Arc::new(Mutex::new(Shared { desk, io }));
        let weak = Arc::downgrade(&sh);
        std::thread::Builder::new()
            .name("lingdesk".into())
            .stack_size(16 << 20) // ML-DSA-87 is hungry, more so unoptimised
            .spawn(move || {
                #[cfg(windows)]
                win::real_pixels();
                while let Some(sh) = weak.upgrade() {
                    {
                        let mut g = sh.lock().unwrap_or_else(|e| e.into_inner());
                        let Shared { desk, io } = &mut *g;
                        desk.tick(io);
                    }
                    drop(sh);
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
            .expect("a thread for LingDesk");
        Running(sh)
    }

    pub fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(windows)]
pub use win::Keyboard;

#[cfg(windows)]
mod win {
    use crate::engine::{Desk, Input};
    use core::ffi::c_void;

    #[repr(C)]
    struct BmiHeader {
        size: u32,
        w: i32,
        h: i32,
        planes: u16,
        bits: u16,
        compression: u32,
        image: u32,
        xppm: i32,
        yppm: i32,
        used: u32,
        important: u32,
        colors: [u32; 1],
    }

    /// INPUT (x64 / arm64 layout): the type, then the mouse or keyboard union.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        kind: u32,
        _pad: u32,
        dx: i32,
        dy: i32,
        data: i32,
        flags: u32,
        time: u32,
        extra: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeyInput {
        kind: u32,
        _pad: u32,
        vk: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra: usize,
        _tail: u64,
    }
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(size_of::<MouseInput>() == 40 && size_of::<KeyInput>() == 40);

    #[link(name = "user32")]
    extern "system" {
        fn GetDC(hwnd: isize) -> isize;
        fn ReleaseDC(hwnd: isize, dc: isize) -> i32;
        fn GetSystemMetrics(i: i32) -> i32;
        fn SendInput(n: u32, inputs: *const c_void, size: i32) -> u32;
        fn SetThreadDpiAwarenessContext(c: isize) -> isize;
        fn GetAsyncKeyState(vk: i32) -> i16;
        fn MapVirtualKeyW(code: u32, map: u32) -> u32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(dc: isize) -> isize;
        fn CreateDIBSection(dc: isize, bmi: *const BmiHeader, usage: u32, bits: *mut *mut u32, section: isize, off: u32) -> isize;
        fn SelectObject(dc: isize, o: isize) -> isize;
        fn DeleteObject(o: isize) -> i32;
        fn DeleteDC(dc: isize) -> i32;
        fn BitBlt(dc: isize, x: i32, y: i32, w: i32, h: i32, src: isize, sx: i32, sy: i32, rop: u32) -> i32;
        fn GdiFlush() -> i32;
    }

    /// Capture and point in physical pixels whatever the display scaling.
    pub fn real_pixels() {
        unsafe { SetThreadDpiAwarenessContext(-4) };
    }

    #[derive(Default)]
    pub struct Screen {
        dc: isize,
        bmp: isize,
        bits: usize,
        size: (i32, i32),
        buttons: u8,
    }

    impl Screen {
        fn free(&mut self) {
            unsafe {
                if self.dc != 0 {
                    DeleteDC(self.dc);
                }
                if self.bmp != 0 {
                    DeleteObject(self.bmp);
                }
            }
            (self.dc, self.bmp, self.bits, self.size) = (0, 0, 0, (0, 0));
        }

        pub fn grab(&mut self, px: &mut Vec<u32>) -> Option<(usize, usize)> {
            unsafe {
                let (w, h) = (GetSystemMetrics(0), GetSystemMetrics(1));
                let desk = GetDC(0);
                if desk == 0 || w <= 0 || h <= 0 {
                    return None;
                }
                if self.size != (w, h) {
                    self.free();
                    // negative height: top row first
                    let bmi = BmiHeader { size: 40, w, h: -h, planes: 1, bits: 32, compression: 0, image: 0, xppm: 0, yppm: 0, used: 0, important: 0, colors: [0] };
                    let mut bits: *mut u32 = core::ptr::null_mut();
                    self.dc = CreateCompatibleDC(desk);
                    self.bmp = CreateDIBSection(desk, &bmi, 0, &mut bits, 0, 0);
                    if self.dc == 0 || self.bmp == 0 || bits.is_null() {
                        self.free();
                        ReleaseDC(0, desk);
                        return None;
                    }
                    SelectObject(self.dc, self.bmp);
                    self.bits = bits as usize;
                    self.size = (w, h);
                }
                // SRCCOPY | CAPTUREBLT (layered windows too)
                let ok = BitBlt(self.dc, 0, 0, w, h, desk, 0, 0, 0x40CC_0020);
                ReleaseDC(0, desk);
                GdiFlush();
                if ok == 0 {
                    return None; // the secure desktop (UAC, lock screen) is not ours to see
                }
                let n = w as usize * h as usize;
                // SAFETY: the DIB section holds w * h 32-bit pixels until `free`
                let src = core::slice::from_raw_parts(self.bits as *const u32, n);
                px.clear();
                px.extend(src.iter().map(|p| p & 0xFF_FFFF));
                Some((w as usize, h as usize))
            }
        }

        fn mouse(dx: i32, dy: i32, data: i32, flags: u32) {
            let m = MouseInput { kind: 0, _pad: 0, dx, dy, data, flags, time: 0, extra: 0 };
            unsafe { SendInput(1, &m as *const _ as *const c_void, size_of::<MouseInput>() as i32) };
        }

        pub fn inject(&mut self, i: Input) {
            match i {
                Input::Mouse { x, y, buttons } => {
                    // MOVE | ABSOLUTE, then each button that changed (down, up flags)
                    Self::mouse(x as i32, y as i32, 0, 0x8001);
                    for (bit, down, up) in [(1u8, 0x02, 0x04), (2, 0x08, 0x10), (4, 0x20, 0x40)] {
                        if (buttons ^ self.buttons) & bit != 0 {
                            Self::mouse(0, 0, 0, if buttons & bit != 0 { down } else { up });
                        }
                    }
                    self.buttons = buttons;
                },
                Input::Wheel(d) => Self::mouse(0, 0, d as i32 * 120, 0x800),
                Input::Key { code, ext, down } => {
                    let flags = 0x8 | (ext as u32) | if down { 0 } else { 0x2 };
                    let k = KeyInput { kind: 1, _pad: 0, vk: 0, scan: code as u16, flags, time: 0, extra: 0, _tail: 0 };
                    unsafe { SendInput(1, &k as *const _ as *const c_void, size_of::<KeyInput>() as i32) };
                },
            }
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            self.free();
        }
    }

    /// The keyboard of the person viewing, as scancodes for the other device.
    pub struct Keyboard {
        down: [bool; 256],
    }

    impl Default for Keyboard {
        fn default() -> Self {
            Keyboard { down: [false; 256] }
        }
    }

    impl Keyboard {
        /// Call every frame; `active` = our window has the keyboard. Otherwise all keys go up.
        pub fn poll(&mut self, d: &mut Desk, active: bool) {
            for vk in 8..255usize {
                // the generic Shift / Ctrl / Alt: their left and right keys are reported too
                if matches!(vk, 0x10..=0x12) {
                    continue;
                }
                let s = unsafe { GetAsyncKeyState(vk as i32) } as u16;
                let now = active && s & 0x8000 != 0;
                // pressed and released between two frames
                let tapped = active && !now && !self.down[vk] && s & 1 != 0;
                if now == self.down[vk] && !tapped {
                    continue;
                }
                self.down[vk] = now;
                let sc = unsafe { MapVirtualKeyW(vk as u32, 4) }; // VK -> scancode with its E0 prefix
                // keys that Windows maps to the number pad's codes without the prefix
                let ext = sc >> 8 == 0xE0 || matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D | 0x6F | 0xA3 | 0xA5);
                let code = (sc & 0x7F) as u8;
                if code == 0 || sc >> 8 == 0xE1 {
                    continue;
                }
                if tapped {
                    d.send_input(Input::Key { code, ext, down: true });
                }
                d.send_input(Input::Key { code, ext, down: now });
            }
        }
    }
}
