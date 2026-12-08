//! The engine: one listener, one person controlling this device, one device this
//! one is viewing, the trusted devices, LAN discovery and the relay registration.
//! [`Desk::tick`] does what can be done now and returns.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ling_crypto::lw::hash::h256;
use ling_crypto::lw::identity::IdentityKey;
use ling_crypto::lw::kem1024::KemSecret;
use ling_h264::enc::{EncConfig, Encoder, Source};
use ling_h264::Decoder;

use crate::keys::{ct_eq, device_id, one_time_password, parse_id, show_id};
use crate::proto::{self, Sealed};

pub const PORT: u16 = 21987;
pub const RELAY_PORT: u16 = 21988;

const STATUS: u8 = 1;
const VIDEO: u8 = 2;
const FRAME: u8 = 3;
const ACK: u8 = 4;
const INPUT: u8 = 5;
const PING: u8 = 6;

const ASKING: u8 = 0;
const LET_IN: u8 = 1;
const REFUSED: u8 = 2;

const HANDSHAKE_MS: u64 = 20_000;
const ASK_MS: u64 = 60_000;
const DEAD_MS: u64 = 20_000;
const FRAME_MS: u64 = 33;
const MAX_WAITING: usize = 6;
const PASS_TRIES: u32 = 5;
const PASS_LOCK_MS: u64 = 60_000;

/// What a viewer may do.
pub const VIEW: u8 = 1;
pub const CONTROL: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Net {
    Connecting,
    Open,
    Closed,
}

/// Input for a desktop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Input {
    /// 0..=65535 across the screen; buttons bit 0 left, 1 right, 2 middle
    Mouse { x: u16, y: u16, buttons: u8 },
    Wheel(i8),
    /// PC scancode set 1 make code; `ext` = 0xE0-prefixed
    Key { code: u8, ext: bool, down: bool },
}

/// What the platform supplies. Nothing here may wait.
pub trait Io {
    fn now_ms(&mut self) -> u64;
    fn listen(&mut self, on: bool) -> bool;
    fn accept(&mut self) -> Option<usize>;
    /// Start connecting to `host` (or `host:port`, which overrides `port`).
    fn connect(&mut self, addr: &str, port: u16) -> Option<usize>;
    fn state(&mut self, h: usize) -> Net;
    fn read(&mut self, h: usize, buf: &mut [u8]) -> usize;
    fn write(&mut self, h: usize, data: &[u8]) -> usize;
    /// Close; what was written still goes out.
    fn close(&mut self, h: usize);
    fn beacon_send(&mut self, data: &[u8]);
    /// A beacon and the address it came from.
    fn beacon_recv(&mut self) -> Option<(String, Vec<u8>)>;
    /// The screen as 0x00RRGGBB into `px`; its size, or None when there is no new picture.
    fn capture(&mut self, px: &mut Vec<u32>) -> Option<(usize, usize)>;
    fn inject(&mut self, i: Input);
    /// Run `f(0..n)`, on several cores if there are any.
    fn parallel(&mut self, n: usize, f: &(dyn Fn(usize) + Sync));
    fn cores(&self) -> usize;
    fn load(&mut self, name: &str) -> Option<Vec<u8>>;
    fn save(&mut self, name: &str, data: &[u8]) -> bool;
    /// Tell the person at this device (a session began or ended, somebody asks).
    fn notice(&mut self, text: &str);
}

#[derive(Clone)]
pub struct Device {
    pub id: u64,
    pub perm: u8,
    pub public: Vec<u8>,
    pub name: String,
}

/// A device this one has connected to: the list in the app.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Machine {
    pub id: u64,
    pub name: String,
    /// the address typed for it; empty = found on the LAN or through the relay
    pub addr: String,
    /// it trusts this device's key: no password needed
    pub keyless: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    // this device as the host
    RelayDial,
    RelayNonce,
    RelayIdle,
    Hello,
    Login,
    Asking,
    Live,
    // this device as the viewer
    Dial { relay: bool },
    RelayGo,
    Answer,
    HostKey,
    Wait,
    Watching,
}

struct Conn {
    h: usize,
    phase: Phase,
    inb: Vec<u8>,
    out: Vec<u8>,
    sent: usize,
    sealed: Option<Sealed>,
    since: u64,
    heard: u64,
    pinged: u64,
    peer: Option<Device>,
    trusted: bool,
}

impl Conn {
    fn new(h: usize, phase: Phase, now: u64) -> Conn {
        Conn { h, phase, inb: Vec::new(), out: Vec::new(), sent: 0, sealed: None, since: now, heard: now, pinged: now, peer: None, trusted: false }
    }
    fn put(&mut self, kind: u8, body: &[u8]) {
        if let Some(s) = self.sealed.as_mut() {
            s.put(kind, body, &mut self.out);
        }
    }
    fn status(&mut self, code: u8, text: &str) {
        let mut b = alloc::vec![code];
        b.extend_from_slice(text.as_bytes());
        self.put(STATUS, &b);
    }
    /// LET_IN, permission, trusted, this device's name
    fn let_in(&mut self, perm: u8, name: &str) {
        let mut b = alloc::vec![LET_IN, perm, self.trusted as u8];
        b.extend_from_slice(name.as_bytes());
        self.put(STATUS, &b);
    }
    fn pump_out(&mut self, io: &mut dyn Io) {
        while self.sent < self.out.len() {
            let n = io.write(self.h, &self.out[self.sent..]);
            if n == 0 {
                return;
            }
            self.sent += n;
        }
        self.out.clear();
        self.sent = 0;
    }
    fn pump_in(&mut self, io: &mut dyn Io, now: u64) {
        let mut b = [0u8; 8192];
        // bounded: a fast sender must not hold up the desktop's frame
        for _ in 0..64 {
            let n = io.read(self.h, &mut b);
            if n == 0 {
                break;
            }
            self.heard = now;
            self.inb.extend_from_slice(&b[..n]);
        }
    }
    /// A viewer is (or may be) on this line; otherwise it is our idle relay line.
    fn guest(&self) -> bool {
        matches!(self.phase, Phase::Hello | Phase::Login | Phase::Asking | Phase::Live)
    }
    fn is(&self, phase: Phase, id: u64) -> bool {
        self.phase == phase && self.peer.as_ref().is_some_and(|p| p.id == id)
    }
}

/// The picture of the device being viewed.
#[derive(Default)]
pub struct Screen {
    pub px: Vec<u32>,
    pub w: usize,
    pub h: usize,
    pub seq: u64,
}

struct Video {
    enc: Box<Encoder>,
    size: (usize, usize),
    half: bool,
    last: u64,
    unacked: u32,
}

pub struct Desk {
    key: IdentityKey,
    pub id: u64,
    pub name: String,
    pub devices: Vec<Device>,
    pub machines: Vec<Machine>,
    known: Vec<(u64, [u8; 32])>,
    pub relay: String,
    pub hosting: bool,
    pub password: String,
    tries: u32,
    locked_until: u64,
    incoming: Vec<Conn>,
    relay_next: u64,
    pub relay_up: bool,
    video: Option<Video>,
    px: Vec<u32>,
    prev: Vec<u32>,
    held: Vec<(u8, bool)>,
    pointer: (u16, u16, u8),
    out: Option<Conn>,
    kem: Option<KemSecret>,
    want: u64,
    want_pass: String,
    want_addr: String,
    pub out_status: String,
    pub out_perm: u8,
    dec: Option<Box<Decoder>>,
    pub screen: Screen,
    last_mouse: (u16, u16, u8),
    /// (id, name, address, last heard)
    pub nearby: Vec<(u64, String, String, u64)>,
    beacon_at: u64,
}

fn clean(b: &[u8], max: usize) -> String {
    String::from_utf8_lossy(b).chars().filter(|c| !c.is_control()).take(max).collect()
}

impl Desk {
    pub fn new(key: IdentityKey, name: &str, io: &mut dyn Io) -> Desk {
        let id = device_id(&key.public().0);
        let mut d = Desk {
            key,
            id,
            name: clean(name.as_bytes(), 32).replace('|', " "),
            devices: Vec::new(),
            machines: Vec::new(),
            known: Vec::new(),
            relay: String::new(),
            hosting: false,
            password: one_time_password(),
            tries: 0,
            locked_until: 0,
            incoming: Vec::new(),
            relay_next: 0,
            relay_up: false,
            video: None,
            px: Vec::new(),
            prev: Vec::new(),
            held: Vec::new(),
            pointer: (0, 0, 0),
            out: None,
            kem: None,
            want: 0,
            want_pass: String::new(),
            want_addr: String::new(),
            out_status: String::new(),
            out_perm: 0,
            dec: None,
            screen: Screen::default(),
            last_mouse: (0, 0, 0),
            nearby: Vec::new(),
            beacon_at: 0,
        };
        d.load(io);
        d
    }

    // -- files: devices.bin (id, perm, name, key)*, known.bin (id, key hash)*, relay.txt,
    // machines.txt (id|keyless|address|name lines) --

    fn load(&mut self, io: &mut dyn Io) {
        const PK: usize = ling_crypto::lw::identity::PUBLIC_KEY_LEN;
        let b = io.load("devices.bin").unwrap_or_default();
        let mut p = 0;
        while p + 10 <= b.len() {
            let n = b[p + 9] as usize;
            let end = p + 10 + n + PK;
            if end > b.len() {
                break;
            }
            let id = u64::from_le_bytes(b[p..p + 8].try_into().unwrap_or_default());
            self.devices.push(Device { id, perm: b[p + 8], name: clean(&b[p + 10..p + 10 + n], 32), public: b[end - PK..end].to_vec() });
            p = end;
        }
        for c in io.load("known.bin").unwrap_or_default().chunks_exact(40) {
            let mut h = [0u8; 32];
            h.copy_from_slice(&c[8..]);
            self.known.push((u64::from_le_bytes(c[..8].try_into().unwrap_or_default()), h));
        }
        self.relay = clean(&io.load("relay.txt").unwrap_or_default(), 200);
        for l in String::from_utf8_lossy(&io.load("machines.txt").unwrap_or_default()).lines() {
            let mut f = l.splitn(4, '|');
            let (Some(id), Some(k), Some(addr), Some(name)) = (f.next().and_then(parse_id), f.next(), f.next(), f.next()) else { continue };
            self.machines.push(Machine { id, name: name.into(), addr: addr.into(), keyless: k == "1" });
        }
    }

    fn save_devices(&self, io: &mut dyn Io) -> bool {
        let mut b = Vec::new();
        for d in &self.devices {
            // at most 32 characters (`clean`), so at most 128 bytes
            b.extend_from_slice(&d.id.to_le_bytes());
            b.extend_from_slice(&[d.perm, d.name.len() as u8]);
            b.extend_from_slice(d.name.as_bytes());
            b.extend_from_slice(&d.public);
        }
        io.save("devices.bin", &b)
    }

    fn save_machines(&self, io: &mut dyn Io) -> bool {
        let mut t = String::new();
        for m in &self.machines {
            t += &format!("{:012}|{}|{}|{}\n", m.id, m.keyless as u8, m.addr, m.name);
        }
        io.save("machines.txt", t.as_bytes())
    }

    /// The device being viewed let us in: put it in the list, or bring its entry up to date.
    fn remember(&mut self, name: String, keyless: bool, io: &mut dyn Io) {
        let mut m = Machine { id: self.want, name, addr: self.want_addr.clone(), keyless };
        if m.name.trim().is_empty() {
            m.name = "Unnamed".into();
        }
        match self.machines.iter_mut().find(|o| o.id == m.id) {
            Some(o) if *o == m => return,
            Some(o) => *o = m,
            None => self.machines.push(m),
        }
        self.save_machines(io);
    }

    // -- commands --

    /// Take a device off the list. Its key stays pinned.
    pub fn drop_machine(&mut self, id: u64, io: &mut dyn Io) -> bool {
        self.machines.retain(|m| m.id != id);
        self.save_machines(io)
    }

    pub fn host(&mut self, on: bool, io: &mut dyn Io) -> Result<(), &'static str> {
        if on && !self.hosting && !io.listen(true) {
            return Err("cannot listen: is another LingDesk running?");
        }
        if !on && self.hosting {
            io.listen(false);
            for c in core::mem::take(&mut self.incoming) {
                self.ended(c, io);
            }
            self.relay_up = false;
        }
        self.hosting = on;
        Ok(())
    }

    pub fn set_relay(&mut self, addr: &str, io: &mut dyn Io) -> bool {
        self.relay = clean(addr.trim().as_bytes(), 200);
        self.incoming.retain(|c| {
            if !c.guest() {
                io.close(c.h);
            }
            c.guest()
        });
        self.relay_up = false;
        self.relay_next = 0;
        io.save("relay.txt", self.relay.as_bytes())
    }

    pub fn new_password(&mut self) {
        self.password = one_time_password();
        self.tries = 0;
    }

    /// `id` (found on the LAN, else at its saved address, else through the relay) or
    /// `id@address[:port]`.
    pub fn connect(&mut self, target: &str, pass: &str, io: &mut dyn Io) -> Result<(), &'static str> {
        self.hang_up(io);
        let (id, addr) = match target.split_once('@') {
            Some((i, a)) => (i, a.trim()),
            None => (target, ""),
        };
        let id = parse_id(id).ok_or("a device ID has 12 digits")?;
        if id == self.id {
            return Err("that is this device");
        }
        let near = self.nearby.iter().find(|n| n.0 == id).map(|n| n.2.clone());
        let saved = self.machines.iter().find(|m| m.id == id).map(|m| m.addr.clone()).unwrap_or_default();
        let want_addr = if addr.is_empty() { saved } else { clean(addr.as_bytes(), 200).replace('|', "") };
        let (addr, port, relay) = match near {
            _ if !addr.is_empty() => (addr.to_string(), PORT, false),
            Some(ip) => (ip, PORT, false),
            None if !want_addr.is_empty() => (want_addr.clone(), PORT, false),
            None if !self.relay.is_empty() => (self.relay.clone(), RELAY_PORT, true),
            None => return Err("not found on this network: use ID@address, or set a relay"),
        };
        let h = io.connect(&addr, port).ok_or("cannot reach that address")?;
        let now = io.now_ms();
        self.out = Some(Conn::new(h, Phase::Dial { relay }, now));
        self.want = id;
        self.want_addr = want_addr;
        self.want_pass = pass.trim().to_string();
        self.out_status = format!("Connecting to {}...", show_id(id));
        Ok(())
    }

    pub fn hang_up(&mut self, io: &mut dyn Io) {
        if let Some(mut c) = self.out.take() {
            c.pump_out(io);
            io.close(c.h);
        }
        self.kem = None;
        self.dec = None;
        self.want_pass.clear();
        self.out_status.clear();
        self.out_perm = 0;
        self.screen = Screen::default();
    }

    pub fn connecting(&self) -> bool {
        self.out.is_some()
    }

    pub fn watching(&self) -> bool {
        self.out.as_ref().is_some_and(|c| c.phase == Phase::Watching)
    }

    /// Input for the device being viewed.
    pub fn send_input(&mut self, i: Input) {
        if self.out_perm != CONTROL || !self.watching() {
            return;
        }
        let b = match i {
            Input::Mouse { x, y, buttons } => {
                if (x, y, buttons) == self.last_mouse {
                    return;
                }
                self.last_mouse = (x, y, buttons);
                let (x, y) = (x.to_le_bytes(), y.to_le_bytes());
                [0, x[0], x[1], y[0], y[1], buttons]
            },
            Input::Wheel(d) => [1, d as u8, 0, 0, 0, 0],
            Input::Key { code, ext, down } => [2, code, ext as u8, down as u8, 0, 0],
        };
        if let Some(c) = self.out.as_mut() {
            c.put(INPUT, &b);
        }
    }

    /// Whoever is asking to connect, else whoever is connected: (asking, device, trusted).
    pub fn guest(&self) -> Option<(bool, &Device, bool)> {
        let pick = |p: Phase| self.incoming.iter().find(|c| c.phase == p);
        let c = pick(Phase::Asking).or_else(|| pick(Phase::Live))?;
        Some((c.phase == Phase::Asking, c.peer.as_ref()?, c.trusted))
    }

    /// Answer the device that is asking: 0 refuses, [`VIEW`], [`CONTROL`]. `id` is the one the
    /// person was shown, so a click meant for one device never lets in another.
    pub fn decide(&mut self, id: u64, perm: u8, remember: bool, io: &mut dyn Io) {
        let Some(i) = self.incoming.iter().position(|c| c.is(Phase::Asking, id)) else { return };
        if perm == 0 {
            self.turn_away(i, "The request was declined", io);
            return;
        }
        self.let_in(i, perm.min(CONTROL), io);
        if remember {
            self.trust(id, io);
        }
    }

    /// Remember the connected device: from now on its key alone lets it in.
    pub fn trust(&mut self, id: u64, io: &mut dyn Io) -> bool {
        let Some(c) = self.incoming.iter_mut().find(|c| c.is(Phase::Live, id)) else { return false };
        let Some(p) = c.peer.clone() else { return false };
        c.trusted = true;
        // the viewer learns that it needs no password from now on
        c.let_in(p.perm, &self.name);
        self.devices.retain(|d| d.public != p.public);
        self.devices.push(p);
        self.save_devices(io)
    }

    /// Stop trusting a device; its session ends too.
    pub fn forget(&mut self, id: u64, io: &mut dyn Io) -> bool {
        self.devices.retain(|d| d.id != id);
        if let Some(i) = self.incoming.iter().position(|c| c.is(Phase::Live, id)) {
            self.turn_away(i, "The session was ended", io);
        }
        self.save_devices(io)
    }

    /// End the session controlling this device.
    pub fn kick(&mut self, io: &mut dyn Io) {
        if let Some(i) = self.incoming.iter().position(|c| c.phase == Phase::Live) {
            self.turn_away(i, "The session was ended", io);
        }
    }

    fn turn_away(&mut self, i: usize, why: &str, io: &mut dyn Io) {
        let mut c = self.incoming.remove(i);
        c.status(REFUSED, why);
        c.pump_out(io);
        self.ended(c, io);
    }

    /// A connection to this device is over: let go of every key it held.
    fn ended(&mut self, c: Conn, io: &mut dyn Io) {
        io.close(c.h);
        if c.phase != Phase::Live {
            return;
        }
        for (code, ext) in core::mem::take(&mut self.held) {
            io.inject(Input::Key { code, ext, down: false });
        }
        if self.pointer.2 != 0 {
            self.pointer.2 = 0;
            io.inject(Input::Mouse { x: self.pointer.0, y: self.pointer.1, buttons: 0 });
        }
        self.video = None;
        self.prev = Vec::new();
        self.px = Vec::new();
        io.notice(&format!("{} disconnected", c.peer.map(|p| p.name).unwrap_or_default()));
    }

    fn let_in(&mut self, i: usize, perm: u8, io: &mut dyn Io) {
        let key = |c: &Conn| c.peer.as_ref().map(|p| p.public.clone());
        let mut i = i;
        if let Some(j) = self.incoming.iter().position(|c| c.phase == Phase::Live) {
            if key(&self.incoming[j]) != key(&self.incoming[i]) {
                self.turn_away(i, "Somebody is already connected to that device", io);
                return;
            }
            // the same device again: its old line dropped
            self.turn_away(j, "Connected again from elsewhere", io);
            i -= (j < i) as usize;
        }
        let c = &mut self.incoming[i];
        c.phase = Phase::Live;
        c.let_in(perm, &self.name);
        self.video = None;
        if let Some(p) = c.peer.as_mut() {
            p.perm = perm;
            let what = if perm == CONTROL { "is controlling" } else { "is viewing" };
            io.notice(&format!("{} ({}) {what} this device", p.name, show_id(p.id)));
        }
    }

    // -- the loop --

    pub fn tick(&mut self, io: &mut dyn Io) {
        let now = io.now_ms();
        self.discover(io, now);
        if self.hosting {
            let mut guests = self.incoming.iter().filter(|c| c.guest()).count();
            for _ in 0..4 {
                let Some(h) = io.accept() else { break };
                if guests >= MAX_WAITING {
                    io.close(h);
                } else {
                    guests += 1;
                    self.incoming.push(Conn::new(h, Phase::Hello, now));
                }
            }
            if !self.relay.is_empty() && now >= self.relay_next && guests < MAX_WAITING && self.incoming.iter().all(Conn::guest) {
                self.relay_next = now + 10_000;
                self.relay_up = false;
                let relay = self.relay.clone();
                if let Some(h) = io.connect(&relay, RELAY_PORT) {
                    self.incoming.push(Conn::new(h, Phase::RelayDial, now));
                }
            }
        }
        // by handle: answering one connection can end another
        let lines: Vec<usize> = self.incoming.iter().map(|c| c.h).collect();
        for h in lines {
            let Err(why) = self.serve(h, io, now) else { continue };
            let Some(i) = self.incoming.iter().position(|c| c.h == h) else { continue };
            if !self.incoming[i].guest() {
                self.relay_up = false;
            }
            if why.is_empty() {
                let c = self.incoming.remove(i);
                self.ended(c, io);
            } else {
                self.turn_away(i, why, io);
            }
        }
        self.send_screen(io, now);
        if let Some(mut c) = self.out.take() {
            match self.view(&mut c, io, now) {
                Ok(()) => self.out = Some(c),
                Err(why) => {
                    io.close(c.h);
                    self.hang_up(io);
                    self.out_status = why;
                },
            }
        }
    }

    fn discover(&mut self, io: &mut dyn Io, now: u64) {
        if self.hosting && now >= self.beacon_at {
            self.beacon_at = now + 2000;
            io.beacon_send(format!("LDSK1|{:012}|{}", self.id, self.name).as_bytes());
        }
        for _ in 0..8 {
            let Some((ip, b)) = io.beacon_recv() else { break };
            let text = String::from_utf8_lossy(&b).into_owned();
            let mut f = text.splitn(3, '|');
            let (Some("LDSK1"), Some(id), Some(name)) = (f.next(), f.next().and_then(parse_id), f.next()) else { continue };
            if id == self.id {
                continue;
            }
            self.nearby.retain(|n| n.0 != id);
            if self.nearby.len() < 64 {
                self.nearby.push((id, clean(name.as_bytes(), 32), ip, now));
            }
        }
        self.nearby.retain(|n| now.saturating_sub(n.3) < 8000);
        self.nearby.sort_by_key(|n| n.0);
    }

    /// One connection to this device. `Err("")` = gone, `Err(why)` = tell the viewer why.
    fn serve(&mut self, h: usize, io: &mut dyn Io, now: u64) -> Result<(), &'static str> {
        let Some(mut i) = self.incoming.iter().position(|c| c.h == h) else { return Ok(()) };
        let c = &mut self.incoming[i];
        let net = io.state(h);
        c.pump_in(io, now);
        let limit = match c.phase {
            Phase::Asking => ASK_MS,
            Phase::Live | Phase::RelayIdle => u64::MAX,
            _ => HANDSHAKE_MS,
        };
        if now.saturating_sub(c.since) > limit {
            return Err(if c.phase == Phase::Asking { "Nobody answered at that device" } else { "" });
        }
        loop {
            let c = &mut self.incoming[i];
            match c.phase {
                Phase::RelayDial => {
                    if net != Net::Open {
                        break;
                    }
                    c.out.extend_from_slice(proto::RELAY_HOST);
                    c.phase = Phase::RelayNonce;
                },
                Phase::RelayNonce => {
                    if c.inb.len() < 32 {
                        break;
                    }
                    let mut n = [0u8; 32];
                    n.copy_from_slice(&c.inb[..32]);
                    c.inb.drain(..32);
                    c.out.extend_from_slice(&proto::relay_sign(&self.key, &n));
                    c.phase = Phase::RelayIdle;
                },
                // 'K' registered, 'P' still there, 'G' a viewer is on the line
                Phase::RelayIdle => {
                    if c.inb.is_empty() {
                        if now.saturating_sub(c.heard) > 60_000 {
                            return Err("");
                        }
                        break;
                    }
                    match c.inb.remove(0) {
                        b'K' | b'P' => self.relay_up = true,
                        b'G' => {
                            c.phase = Phase::Hello;
                            c.since = now;
                            self.relay_next = 0; // register the next line
                        },
                        _ => return Err(""),
                    }
                },
                Phase::Hello => {
                    if c.inb.len() < proto::HELLO {
                        break;
                    }
                    let hello: Vec<u8> = c.inb.drain(..proto::HELLO).collect();
                    c.sealed = Some(proto::answer(&hello, &self.key, &mut c.out).map_err(|_| "")?);
                    c.phase = Phase::Login;
                },
                Phase::Login | Phase::Asking | Phase::Live => {
                    let Some(s) = c.sealed.as_mut() else { return Err("") };
                    let Some((kind, b)) = s.take(&mut c.inb, proto::SMALL).map_err(|_| "")? else { break };
                    match (c.phase, kind) {
                        (Phase::Login, 0) => {
                            let th = s.th;
                            let l = proto::check_login(&b, &th, &self.key.public().0)?;
                            self.login(i, l, &th, io, now)?;
                            // it may have been turned away, or have ended an older session
                            match self.incoming.iter().position(|c| c.h == h) {
                                Some(k) => i = k,
                                None => return Ok(()),
                            }
                        },
                        (Phase::Login, _) => return Err(""),
                        (Phase::Live, ACK) => {
                            if let Some(v) = self.video.as_mut() {
                                v.unacked = v.unacked.saturating_sub(1);
                            }
                        },
                        (Phase::Live, INPUT) if c.peer.as_ref().is_some_and(|p| p.perm == CONTROL) => self.input(&b, io),
                        _ => {},
                    }
                },
                _ => return Err(""),
            }
        }
        let c = &mut self.incoming[i];
        if matches!(c.phase, Phase::Asking | Phase::Live) {
            if now.saturating_sub(c.pinged) > 3000 {
                c.pinged = now;
                c.put(PING, &[]);
            }
            if now.saturating_sub(c.heard) > DEAD_MS {
                return Err("");
            }
        }
        c.pump_out(io);
        if net == Net::Closed {
            return Err("");
        }
        Ok(())
    }

    /// A viewer proved its key. Trusted: in. Right password: in. No password: ask the person here.
    fn login(&mut self, i: usize, l: proto::Login, th: &[u8; 32], io: &mut dyn Io, now: u64) -> Result<(), &'static str> {
        let mut name = clean(&l.name, 32);
        if name.trim().is_empty() {
            name = String::from("Unnamed");
        }
        if let Some(d) = self.devices.iter().find(|d| d.public == l.public) {
            let perm = d.perm;
            self.incoming[i].peer = Some(Device { name, ..d.clone() });
            self.incoming[i].trusted = true;
            self.let_in(i, perm, io);
            return Ok(());
        }
        let with_pass = l.proof != [0; 32];
        if with_pass {
            if now < self.locked_until {
                return Err("Too many wrong passwords: wait a minute");
            }
            if !ct_eq(&l.proof, &proto::pass_proof(th, &self.password)) {
                self.tries += 1;
                if self.tries >= PASS_TRIES {
                    self.new_password();
                    self.locked_until = now + PASS_LOCK_MS;
                }
                return Err("Wrong password");
            }
            self.new_password(); // it works once
        } else if self.incoming.iter().any(|c| c.phase == Phase::Asking) {
            return Err("That device is busy answering somebody else");
        }
        let id = device_id(&l.public);
        let c = &mut self.incoming[i];
        c.peer = Some(Device { id, perm: 0, public: l.public, name: name.clone() });
        if with_pass {
            self.let_in(i, CONTROL, io);
        } else {
            c.phase = Phase::Asking;
            c.since = now;
            c.status(ASKING, "");
            io.notice(&format!("{name} ({}) asks to connect: open LingDesk to answer", show_id(id)));
        }
        Ok(())
    }

    fn input(&mut self, b: &[u8], io: &mut dyn Io) {
        let &[kind, b1, b2, b3, b4, b5] = b else { return };
        match kind {
            0 => {
                let (x, y) = (u16::from_le_bytes([b1, b2]), u16::from_le_bytes([b3, b4]));
                self.pointer = (x, y, b5 & 7);
                io.inject(Input::Mouse { x, y, buttons: b5 & 7 });
            },
            1 => io.inject(Input::Wheel(b1 as i8)),
            2 if b1 != 0 && b1 < 0x80 => {
                let (ext, down) = (b2 != 0, b3 != 0);
                self.held.retain(|k| *k != (b1, ext));
                if down {
                    self.held.push((b1, ext));
                }
                io.inject(Input::Key { code: b1, ext, down });
            },
            _ => {},
        }
    }

    fn send_screen(&mut self, io: &mut dyn Io, now: u64) {
        let Some(c) = self.incoming.iter_mut().find(|c| c.phase == Phase::Live) else { return };
        if let Some(v) = &self.video {
            // at most two pictures on the way: a slow line gets fewer frames, not a growing delay
            if v.unacked >= 2 || !c.out.is_empty() || now.saturating_sub(v.last) < FRAME_MS {
                return;
            }
        }
        let Some((w, h)) = io.capture(&mut self.px) else { return };
        if w < 32 || h < 32 || self.px.len() != w * h {
            return;
        }
        let fresh = !self.video.as_ref().is_some_and(|v| v.size == (w, h));
        if !fresh && self.px == self.prev {
            if let Some(v) = self.video.as_mut() {
                v.last = now;
            }
            return;
        }
        if fresh {
            // 4K goes out at half size
            let half = w > 2560;
            let (ew, eh) = if half { ((w / 2) & !1, (h / 2) & !1) } else { (w & !1, h & !1) };
            let slices = (io.cores() * 2).clamp(1, (eh / 32).max(1));
            // no periodic keyframes: the connection loses nothing
            let cfg = EncConfig { width: ew, height: eh, fps: 30, qp: 24, max_qp: 40, bitrate_kbps: 10_000, gop: u32::MAX, slices };
            let enc = Box::new(Encoder::new(cfg));
            c.put(VIDEO, &enc.avcc());
            self.video = Some(Video { enc, size: (w, h), half, last: now, unacked: 0 });
        }
        let Some(v) = self.video.as_mut() else { return };
        let k = if v.half { 2 } else { 1 };
        let src = Source { px: &self.px, stride: w, width: v.enc.config().width * k, height: v.enc.config().height * k };
        v.enc.begin_frame(now.saturating_sub(v.last).max(1) * 1000);
        v.last = now;
        {
            let enc: &Encoder = &v.enc;
            // SAFETY: every slice index runs once, between begin_frame and end_frame
            io.parallel(enc.slice_count(), &|i| unsafe { enc.encode_slice(i, &src) });
        }
        let p = v.enc.end_frame(&src);
        c.put(FRAME, p.data);
        v.unacked += 1;
        core::mem::swap(&mut self.px, &mut self.prev);
        c.pump_out(io);
    }

    /// The device being viewed. `Err(text)` ends it with that text shown.
    fn view(&mut self, c: &mut Conn, io: &mut dyn Io, now: u64) -> Result<(), String> {
        let net = io.state(c.h);
        c.pump_in(io, now);
        loop {
            match c.phase {
                Phase::Dial { relay } => {
                    if net != Net::Open {
                        break;
                    }
                    if relay {
                        c.out.extend_from_slice(proto::RELAY_VIEW);
                        c.out.extend_from_slice(&self.want.to_le_bytes());
                        c.phase = Phase::RelayGo;
                    } else {
                        self.say_hello(c);
                    }
                },
                Phase::RelayGo => {
                    if c.inb.is_empty() {
                        break;
                    }
                    if c.inb.remove(0) != b'G' {
                        return Err("That device is not online".into());
                    }
                    self.say_hello(c);
                },
                Phase::Answer => {
                    if c.inb.len() < proto::CT {
                        break;
                    }
                    let ct: Vec<u8> = c.inb.drain(..proto::CT).collect();
                    let kem = self.kem.take().ok_or("handshake failed")?;
                    c.sealed = Some(proto::agree(&kem, &ct)?);
                    c.phase = Phase::HostKey;
                },
                Phase::HostKey | Phase::Wait | Phase::Watching => {
                    let max = if c.phase == Phase::Watching { proto::LARGE } else { proto::SMALL };
                    let s = c.sealed.as_mut().ok_or("handshake failed")?;
                    let Some((kind, b)) = s.take(&mut c.inb, max)? else { break };
                    match (c.phase, kind) {
                        (Phase::HostKey, 0) => {
                            let th = s.th;
                            let pk = proto::check_host(&b, &th)?;
                            self.check_pin(&pk, io)?;
                            let l = proto::login(&self.key, &th, &pk, &self.want_pass, &self.name);
                            self.want_pass.clear();
                            c.put(0, &l);
                            c.phase = Phase::Wait;
                            self.out_status = "Signing in...".into();
                        },
                        (Phase::HostKey, _) => return Err("handshake failed".into()),
                        (_, STATUS) => match b.first() {
                            Some(&ASKING) => {
                                self.out_status = "Waiting for somebody to accept at that device...".into();
                                // it does not trust us (any more): ask for the password next time
                                let want = self.want;
                                if let Some(m) = self.machines.iter_mut().find(|m| m.id == want && m.keyless) {
                                    m.keyless = false;
                                    self.save_machines(io);
                                }
                            },
                            Some(&LET_IN) => {
                                c.phase = Phase::Watching;
                                self.out_perm = b.get(1).copied().unwrap_or(VIEW);
                                self.out_status = if self.out_perm == CONTROL { "Connected" } else { "Connected (view only)" }.into();
                                self.remember(clean(b.get(3..).unwrap_or(&[]), 32), b.get(2) == Some(&1), io);
                            },
                            _ => return Err(clean(b.get(1..).unwrap_or(&[]), 80)),
                        },
                        (Phase::Watching, VIDEO) => self.dec = Some(Box::new(Decoder::from_avcc(&b).map_err(|_| "unreadable video")?)),
                        (Phase::Watching, FRAME) => {
                            c.put(ACK, &[]);
                            self.picture(&b)?;
                        },
                        _ => {},
                    }
                },
                _ => return Err("handshake failed".into()),
            }
        }
        if matches!(c.phase, Phase::Wait | Phase::Watching) && now.saturating_sub(c.pinged) > 3000 {
            c.pinged = now;
            c.put(PING, &[]);
        }
        c.pump_out(io);
        if net == Net::Closed || now.saturating_sub(c.heard) > DEAD_MS {
            return Err(if matches!(c.phase, Phase::Dial { .. }) { "No answer from that device" } else { "The connection was lost" }.into());
        }
        Ok(())
    }

    fn say_hello(&mut self, c: &mut Conn) {
        let k = KemSecret::generate();
        c.out.extend_from_slice(&proto::hello(&k));
        self.kem = Some(k);
        c.phase = Phase::Answer;
    }

    /// Is this the key of the device we asked for? On first contact its HTMT id must be the
    /// one typed; after that it must be the very same key.
    fn check_pin(&mut self, pk: &[u8], io: &mut dyn Io) -> Result<(), &'static str> {
        const WRONG: &str = "WARNING: another device answered for that ID. Not connected.";
        let h = h256("LingDesk/1/pin", &[pk]);
        if let Some(k) = self.known.iter().find(|k| k.0 == self.want) {
            return if k.1 == h { Ok(()) } else { Err(WRONG) };
        }
        if device_id(pk) != self.want {
            return Err(WRONG);
        }
        self.known.push((self.want, h));
        let mut b = Vec::new();
        for (id, h) in &self.known {
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(h);
        }
        io.save("known.bin", &b);
        Ok(())
    }

    fn picture(&mut self, b: &[u8]) -> Result<(), &'static str> {
        let d = self.dec.as_mut().ok_or("unreadable video")?;
        d.decode_sample(b).map_err(|_| "unreadable video")?;
        let mut last = None;
        while let Some(f) = d.next_frame() {
            last = Some(f);
        }
        let Some(f) = last else { return Ok(()) };
        let (w, h) = (f.width as usize, f.height as usize);
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return Err("unreadable video");
        }
        let s = &mut self.screen;
        s.px.resize(w * h, 0);
        ling_h264::frame_to_rgba(&f, &mut s.px, w, h);
        (s.w, s.h) = (w, h);
        s.seq += 1;
        Ok(())
    }
}
