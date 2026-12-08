//! LingDesk on LingOS: the `ling-desk` remote desktop engine over the kernel's sockets,
//! screen and input. The engine runs on a "system" green thread (post-quantum signatures
//! need its 4 MiB stack), so a session goes on whatever app is in front, sign-in screen
//! included. It starts when the signed-in user opens LingDesk (or `lingdesk on` over SSH).
//!
//! * [`frame`], from `lingapp::present`: hands the engine the picture it asked for and
//!   applies remote input, at most one button change a frame (a click whose press and
//!   release arrive together is still a click);
//! * [`tap`], from `keyboard.rs`: the local keyboard, for the device being viewed;
//! * [`dispatch`]: the `desk_*` builtins, for the LingDesk app only -- they can hand over
//!   the machine, so no other program gets them.
//!
//! The key and the trusted devices are in `home/<user>/.lingdesk`, sealed by the keyring.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ling_crypto::lw::identity::IdentityKey;
use ling_desk::api::{self, Canvas, Val, View};
use ling_desk::engine::{Desk, Input, Io, Net, PORT};
use ling_desk::keys;

use crate::arch::timer::now_ms;
use crate::drivers::netstack as ns;
use crate::lingrt::{is_num, list_from, mk_str, num, to_f64, to_string};

/// The app's name in the kernel manifests (`[app.lingremote]`).
const APP: &str = "lingremote";
/// The app stopped drawing the remote screen this long ago: hang up.
const UNSEEN_MS: u64 = 15_000;

struct Kio {
    dir: String,
    /// sockets saying goodbye: (handle, since)
    closing: Vec<(usize, u64)>,
}

struct Svc {
    user: String,
    desk: Desk,
    io: Kio,
    view: View,
    /// keys held down on the device being viewed
    held: Vec<(u8, bool)>,
}

static mut SVC: Option<Svc> = None;
static mut BUSY: bool = false;
static mut LOOP: u64 = 0;

// the picture: the engine asks, the next present answers
static mut WANT: bool = false;
static mut SHOT: Option<(usize, usize, Vec<u32>)> = None;
static mut SPARE: Vec<u32> = Vec::new();
// remote input waiting for a frame, the buttons last applied, wheel steps
static mut INPUTS: VecDeque<Input> = VecDeque::new();
static mut BUTTONS: u8 = 0;
static mut WHEEL: i32 = 0;
// the local keyboard while the remote screen has it (until this time), and the last `desk_input`
static mut TAP_UNTIL: u64 = 0;
static mut TAPPED: Vec<u8> = Vec::new();
static mut SEEN: u64 = 0;

/// The service, one user at a time: the engine's coroutine can be switched out in the
/// middle of a socket call.
struct Guard;

impl Guard {
    fn take() -> Guard {
        unsafe {
            while BUSY {
                crate::coro::yield_now();
                crate::proc::sched::yield_now();
            }
            BUSY = true;
        }
        Guard
    }
    fn svc(&mut self) -> &mut Option<Svc> {
        unsafe { &mut *(&raw mut SVC) }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { BUSY = false };
    }
}

fn parse_ip(s: &str) -> Option<[u8; 4]> {
    s.parse::<core::net::Ipv4Addr>().ok().map(|a| a.octets())
}

impl Kio {
    fn sweep(&mut self) {
        let now = now_ms();
        self.closing.retain(|&(h, t)| {
            let done = ns::tcp_unacked_h(h) == 0 || ns::tcp_closed_h(h) || now.saturating_sub(t) > 3000;
            if done {
                ns::tcp_free_h(h);
            }
            !done
        });
    }
}

impl Io for Kio {
    fn now_ms(&mut self) -> u64 {
        now_ms()
    }
    fn listen(&mut self, on: bool) -> bool {
        // accept opens the listener
        if !on {
            ns::tcp_unlisten(PORT);
        }
        true
    }
    fn accept(&mut self) -> Option<usize> {
        ns::tcp_listen_accept(PORT, 1)
    }
    fn connect(&mut self, addr: &str, port: u16) -> Option<usize> {
        let (host, port) = match addr.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (addr, port),
        };
        ns::tcp_connect_begin_h(parse_ip(host).or_else(|| ns::dns_resolve(host))?, port)
    }
    fn state(&mut self, h: usize) -> Net {
        if ns::tcp_established_h(h) {
            Net::Open
        } else if ns::tcp_closed_h(h) {
            Net::Closed
        } else {
            Net::Connecting
        }
    }
    fn read(&mut self, h: usize, buf: &mut [u8]) -> usize {
        ns::tcp_read_h(h, buf, 1)
    }
    fn write(&mut self, h: usize, data: &[u8]) -> usize {
        let n = data.len().min(1400);
        if ns::tcp_writable_h(h, n) && ns::tcp_write_h(h, &data[..n]) {
            n
        } else {
            0
        }
    }
    fn close(&mut self, h: usize) {
        if ns::tcp_fin_h(h) {
            self.closing.push((h, now_ms()));
        } else {
            ns::tcp_free_h(h);
        }
    }
    fn beacon_send(&mut self, data: &[u8]) {
        ns::udp_broadcast(PORT, PORT, data);
    }
    fn beacon_recv(&mut self) -> Option<(String, Vec<u8>)> {
        let mut b = [0u8; 256];
        let (ip, n) = ns::udp_poll_from(PORT, &mut b)?;
        Some((core::net::Ipv4Addr::from(ip).to_string(), b[..n].to_vec()))
    }
    fn capture(&mut self, px: &mut Vec<u32>) -> Option<(usize, usize)> {
        unsafe {
            let shot = (*(&raw mut SHOT)).take();
            WANT = shot.is_none();
            let (w, h, p) = shot?;
            SPARE = core::mem::replace(px, p);
            Some((w, h))
        }
    }
    fn inject(&mut self, i: Input) {
        // PrtSc opens an overlay that waits for the person at the machine
        if matches!(i, Input::Key { code: 0x37, ext: true, .. }) {
            return;
        }
        let q = unsafe { &mut *(&raw mut INPUTS) };
        // moves that nothing has seen yet collapse into the newest
        if let (Some(Input::Mouse { buttons: a, .. }), Input::Mouse { buttons: b, .. }) = (q.back(), &i) {
            if a == b {
                q.pop_back();
            }
        }
        if q.len() < 1024 {
            q.push_back(i);
        }
    }
    fn parallel(&mut self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        crate::par::for_each(n, &|i| f(i));
    }
    fn cores(&self) -> usize {
        crate::par::cores()
    }
    fn load(&mut self, name: &str) -> Option<Vec<u8>> {
        crate::keyring::open("lingdesk", name.as_bytes(), &crate::lwp::sys::read_file(&self.dir, name)?)
    }
    fn save(&mut self, name: &str, data: &[u8]) -> bool {
        crate::keyring::seal("lingdesk", name.as_bytes(), data).is_some_and(|b| crate::lwp::sys::write_file(&self.dir, name, &b))
    }
    fn notice(&mut self, text: &str) {
        crate::console_write(format!("lingdesk: {text}\n").as_bytes());
        // the app's own bar says it when LingDesk is in front (the notice would cover its buttons)
        if crate::lingapp::active_app_name() != APP {
            crate::drivers::screenshot::notice(String::from("LingDesk"), text.to_string());
        }
    }
}

fn kio(user: &str) -> Kio {
    Kio { dir: format!("home/{user}/.lingdesk"), closing: Vec::new() }
}

/// The key file's state for the signed-in user: 0 none, 1 plain, 2 with a passphrase, 3 open.
fn key_state(g: &mut Guard) -> u8 {
    let Some(user) = crate::keyring::user() else { return 0 };
    if g.svc().as_ref().is_some_and(|s| s.user == user) {
        return 3;
    }
    match kio(&user).load("identity.key") {
        Some(f) if keys::needs_pass(&f) => 2,
        Some(_) => 1,
        None => 0,
    }
}

fn open(g: &mut Guard, pass: &str, name: &str) -> Result<(), String> {
    let user = crate::keyring::user().ok_or("sign in first")?;
    if g.svc().as_ref().is_some_and(|s| s.user == user) {
        return Ok(());
    }
    crate::lwp::sys::install_entropy();
    let mut io = kio(&user);
    let key = match io.load("identity.key") {
        Some(f) => keys::open(&f, pass)?,
        None => {
            // a file that is there but does not open is not a reason to make a new identity
            if crate::lwp::sys::read_file(&io.dir, "identity.key").is_some() {
                return Err("the key file belongs to another keyring".into());
            }
            if let Some(p) = api::pass_problem(pass) {
                return Err(p.into());
            }
            let _ = crate::vfs::mkdir(&io.dir);
            let k = IdentityKey::generate();
            let f = keys::seal(&k, pass).ok_or("not enough memory to seal the key")?;
            if !io.save("identity.key", &f) {
                return Err(format!("cannot write to {}", io.dir));
            }
            k
        },
    };
    let name = if name.is_empty() { format!("{user} on LingOS") } else { name.to_string() };
    let desk = Desk::new(key, &name, &mut io);
    // another account's engine (it signed out): its sessions end here
    if let Some(mut old) = g.svc().take() {
        let _ = old.desk.host(false, &mut old.io);
        old.desk.hang_up(&mut old.io);
        io.closing = old.io.closing;
    }
    *g.svc() = Some(Svc { user, desk, io, view: View::default(), held: Vec::new() });
    unsafe {
        if LOOP == 0 || !crate::coro::alive(LOOP) {
            LOOP = crate::coro::spawn_owned("lingdesk", false, "system", Box::new(run));
            if LOOP == 0 {
                *g.svc() = None;
                return Err("not enough memory for LingDesk".into());
            }
        }
    }
    Ok(())
}

fn run() {
    loop {
        {
            let mut g = Guard::take();
            if let Some(s) = g.svc() {
                s.keyboard();
                if s.desk.connecting() && now_ms().saturating_sub(unsafe { SEEN }) > UNSEEN_MS {
                    s.desk.hang_up(&mut s.io);
                }
                s.desk.tick(&mut s.io);
                s.io.sweep();
            }
        }
        crate::coro::sleep_ms(2);
    }
}

impl Svc {
    /// Local scancodes -> the device being viewed; let go of everything when the app lets go.
    fn keyboard(&mut self) {
        let bytes = core::mem::take(unsafe { &mut *(&raw mut TAPPED) });
        let mut ext = false;
        for b in bytes {
            if b == 0xE0 {
                ext = true;
                continue;
            }
            let (code, down) = (b & 0x7F, b & 0x80 == 0);
            // (E1 is Pause's odd sequence; E0 2A / E0 36 are fake shifts)
            if b != 0xE1 && code != 0 && !(ext && matches!(code, 0x2A | 0x36)) {
                self.held.retain(|k| *k != (code, ext));
                if down {
                    self.held.push((code, ext));
                }
                self.desk.send_input(Input::Key { code, ext, down });
            }
            ext = false;
        }
        if !self.held.is_empty() && now_ms() > unsafe { TAP_UNTIL } {
            for (code, ext) in core::mem::take(&mut self.held) {
                self.desk.send_input(Input::Key { code, ext, down: false });
            }
        }
    }
}

/// The device being viewed has the local keyboard.
pub fn has_keyboard() -> bool {
    let t = unsafe { TAP_UNTIL };
    t != 0 && now_ms() <= t
}

/// One byte from the keyboard's scancode ring.
#[inline]
pub fn tap(byte: u8) {
    if has_keyboard() {
        unsafe { (*(&raw mut TAPPED)).push(byte) };
    }
}

/// Wheel steps from the remote since the last frame.
pub fn take_wheel() -> i32 {
    unsafe { core::mem::take(&mut *(&raw mut WHEEL)) }
}

/// Every presented frame.
pub fn frame(px: &[u32], w: usize, h: usize) {
    unsafe {
        let q = &mut *(&raw mut INPUTS);
        let mut changed = false;
        while let Some(&i) = q.front() {
            match i {
                Input::Mouse { x, y, buttons } => {
                    if buttons != BUTTONS {
                        if changed {
                            break;
                        }
                        changed = true;
                        BUTTONS = buttons;
                    }
                    crate::drivers::mouse::usb_abs(x as f32 / 65535.0, y as f32 / 65535.0, buttons, true);
                },
                Input::Wheel(d) => WHEEL += d as i32,
                Input::Key { code, ext, down } => {
                    if ext {
                        crate::drivers::keyboard::irq_scancode(0xE0);
                    }
                    crate::drivers::keyboard::irq_scancode(if down { code } else { code | 0x80 });
                },
            }
            q.pop_front();
        }
        if WANT && px.len() >= w * h {
            WANT = false;
            let mut b = core::mem::take(&mut *(&raw mut SPARE));
            b.clear();
            b.extend(px[..w * h].iter().map(|p| p & 0xFF_FFFF));
            SHOT = Some((w, h, b));
        }
    }
}

fn from_val(v: Val) -> u64 {
    match v {
        Val::Num(n) => num(n),
        Val::Str(s) => mk_str(&s),
        Val::List(l) => list_from(l.into_iter().map(from_val).collect()),
    }
}

pub fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    if !name.starts_with(b"desk_") {
        return None;
    }
    let name = core::str::from_utf8(name).ok().filter(|n| api::NAMES.contains(n))?;
    if crate::coro::in_coro() || crate::lingapp::active_app_name() != APP {
        return Some(num(0.0));
    }
    let a: Vec<Val> = args.iter().map(|&v| if is_num(v) { Val::Num(to_f64(v)) } else { Val::Str(to_string(v)) }).collect();
    let text = |i: usize| a.get(i).map(Val::text).unwrap_or("");
    let mut g = Guard::take();
    unsafe { SEEN = now_ms() };
    match name {
        "desk_key" => return Some(num(key_state(&mut g) as f64)),
        "desk_open" => return Some(mk_str(&open(&mut g, text(0), text(1)).err().unwrap_or_default())),
        _ => {},
    }
    let Some(s) = g.svc() else { return Some(num(0.0)) };
    Some(match name {
        "desk_draw" => match crate::lingapp::canvas() {
            Some((px, w, h)) => num(s.view.draw(&s.desk, &mut Canvas { px, w, h, tag: 0 }, &a) as u8 as f64),
            None => num(0.0),
        },
        "desk_input" => {
            let keys = matches!(a.get(4), Some(Val::Num(n)) if *n != 0.0) && s.desk.watching();
            unsafe { TAP_UNTIL = if keys { now_ms() + 1000 } else { 0 } };
            s.view.pointer(&mut s.desk, &a);
            num(1.0)
        },
        _ => from_val(api::call(&mut s.desk, &mut s.io, name, &a).unwrap_or(Val::Num(0.0))),
    })
}

/// SSH: `lingdesk`, `lingdesk on|off`, for the account signed in at the screen.
pub fn command(arg: &str, user: &str) -> String {
    if crate::keyring::user().as_deref() != Some(user) {
        return String::from("lingdesk: sign in to the desktop as this user first\n");
    }
    let mut g = Guard::take();
    if matches!(arg.trim(), "on" | "off") {
        if key_state(&mut g) == 2 {
            return String::from("lingdesk: the key has a passphrase -- open LingDesk on the desktop first\n");
        }
        if let Err(e) = open(&mut g, "", "") {
            return format!("lingdesk: {e}\n");
        }
        if let Some(s) = g.svc() {
            let _ = s.desk.host(arg.trim() == "on", &mut s.io);
        }
    }
    let Some(s) = g.svc() else { return String::from("lingdesk: off (lingdesk on)\n") };
    let guest = match s.desk.guest() {
        Some((asking, p, _)) => format!("{} {}", p.name, if asking { "asks to connect" } else { "is connected" }),
        None => String::from("nobody"),
    };
    let on = if s.desk.hosting { "on" } else { "off" };
    format!("lingdesk: {on}\nid:       {}\npassword: {}\nguest:    {guest}\ntrusted:  {}\nviewing:  {}\n", keys::show_id(s.desk.id), s.desk.password, s.desk.devices.len(), s.desk.out_status)
}
