//! The `desk_*` builtins, the same on every platform. The runtimes convert their
//! values to [`Val`] and call [`call`] with the engine locked; opening the key,
//! drawing and the keyboard are the runtime's part (see `desk_open` / [`View`]).
//!
//! | builtin | answer |
//! |---|---|
//! | `desk_key()` | 0 no key yet, 1 a key, 2 a key with a passphrase, 3 already open |
//! | `desk_open(passphrase, name)` | "" or what went wrong (makes the key the first time) |
//! | `desk_state()` | `[id, password, hosting, relay, relay up, status, connecting, watching, permission]` |
//! | `desk_host(on)` | "" or what went wrong |
//! | `desk_newpass()`, `desk_relay(address)` | |
//! | `desk_connect("id" or "id@address", password)` | "" or what went wrong (then watch `desk_state`) |
//! | `desk_hangup()` | |
//! | `desk_guest()` | `[]`, or `["ask" or "live", id, name, permission, trusted]` |
//! | `desk_answer(id, permission, remember)` | permission 0 refuse, 1 view, 2 control |
//! | `desk_trust(id)`, `desk_forget(id)`, `desk_kick()` | |
//! | `desk_nearby()` | `[[id, name, address] ...]` |
//! | `desk_devices()` | `[[id, name, permission] ...]` |
//! | `desk_machines()` | devices connected to before: `[[id, name, address, no password needed, on this network] ...]` |
//! | `desk_drop(id)` | take one off that list |
//! | `desk_draw(x, y, w, h)` | 1 when the remote screen was drawn there (aspect kept) |
//! | `desk_input(x, y, buttons, wheel, keys)` | pointer in window pixels; keys 1 = send the keyboard |

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::engine::{Desk, Input, Io};
use crate::keys::{parse_id, show_id};

pub enum Val {
    Num(f64),
    Str(String),
    List(Vec<Val>),
}

impl Val {
    fn s(s: &str) -> Val {
        Val::Str(s.to_string())
    }
    fn b(b: bool) -> Val {
        Val::Num(b as u8 as f64)
    }
    fn num(&self) -> f64 {
        if let Val::Num(n) = self { *n } else { 0.0 }
    }
    pub fn text(&self) -> &str {
        if let Val::Str(s) = self { s } else { "" }
    }
}

/// Every builtin name (the compilers' tables).
pub const NAMES: &[&str] = &[
    "desk_key", "desk_open", "desk_state", "desk_host", "desk_newpass", "desk_relay", "desk_connect", "desk_hangup", "desk_guest", "desk_answer",
    "desk_trust", "desk_forget", "desk_kick", "desk_nearby", "desk_devices", "desk_machines", "desk_drop",
    "desk_draw", "desk_input",
];

/// What is wrong with a passphrase, for a new key.
pub fn pass_problem(p: &str) -> Option<&'static str> {
    (!p.is_empty() && p.chars().count() < 8).then_some("use at least 8 characters, or leave it empty")
}

/// The builtins that only need the engine; None = not one of them.
pub fn call(d: &mut Desk, io: &mut dyn Io, name: &str, a: &[Val]) -> Option<Val> {
    let text = |i: usize| a.get(i).map(Val::text).unwrap_or("");
    let num = |i: usize| a.get(i).map(Val::num).unwrap_or(0.0);
    let id = || parse_id(text(0)).unwrap_or(u64::MAX);
    let err = |r: Result<(), &'static str>| Val::s(r.err().unwrap_or(""));
    Some(match name {
        "desk_state" => Val::List(vec![
            Val::Str(show_id(d.id)),
            Val::s(&d.password),
            Val::b(d.hosting),
            Val::s(&d.relay),
            Val::b(d.relay_up),
            Val::s(&d.out_status),
            Val::b(d.connecting()),
            Val::b(d.watching()),
            Val::Num(d.out_perm as f64),
        ]),
        "desk_host" => err(d.host(num(0) != 0.0, io)),
        "desk_newpass" => {
            d.new_password();
            Val::Num(1.0)
        },
        "desk_relay" => Val::b(d.set_relay(text(0), io)),
        "desk_connect" => err(d.connect(text(0), text(1), io)),
        "desk_hangup" => {
            d.hang_up(io);
            Val::Num(1.0)
        },
        "desk_guest" => Val::List(match d.guest() {
            None => Vec::new(),
            Some((asking, p, trusted)) => {
                vec![Val::s(if asking { "ask" } else { "live" }), Val::Str(show_id(p.id)), Val::s(&p.name), Val::Num(p.perm as f64), Val::b(trusted)]
            },
        }),
        "desk_answer" => {
            d.decide(id(), num(1) as u8, num(2) != 0.0, io);
            Val::Num(1.0)
        },
        "desk_trust" => Val::b(d.trust(id(), io)),
        "desk_forget" => Val::b(d.forget(id(), io)),
        "desk_kick" => {
            d.kick(io);
            Val::Num(1.0)
        },
        "desk_nearby" => Val::List(d.nearby.iter().map(|n| Val::List(vec![Val::Str(show_id(n.0)), Val::s(&n.1), Val::s(&n.2)])).collect()),
        "desk_devices" => Val::List(d.devices.iter().map(|p| Val::List(vec![Val::Str(show_id(p.id)), Val::s(&p.name), Val::Num(p.perm as f64)])).collect()),
        "desk_machines" => Val::List(
            d.machines
                .iter()
                .map(|m| {
                    let near = d.nearby.iter().any(|n| n.0 == m.id);
                    Val::List(vec![Val::Str(show_id(m.id)), Val::s(&m.name), Val::s(&m.addr), Val::b(m.keyless), Val::b(near)])
                })
                .collect(),
        ),
        "desk_drop" => Val::b(d.drop_machine(id(), io)),
        _ => return None,
    })
}

/// A window's pixels.
pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: usize,
    pub h: usize,
    /// Or-ed into every pixel (the desktop runtime's "unlit" tag).
    pub tag: u32,
}

/// The remote screen in a window: its scaled picture and where it was drawn.
#[derive(Default)]
pub struct View {
    px: Vec<u32>,
    key: (u64, usize, usize),
    rect: (i64, i64, usize, usize),
    /// a button that went down on the picture keeps dragging outside it
    inside: bool,
}

impl View {
    pub fn draw(&mut self, d: &Desk, c: &mut Canvas, a: &[Val]) -> bool {
        let n = |i: usize| a.get(i).map(Val::num).unwrap_or(0.0);
        let s = &d.screen;
        let (bw, bh) = (n(2).clamp(0.0, 16384.0) as usize, n(3).clamp(0.0, 16384.0) as usize);
        self.rect.2 = 0;
        if s.w == 0 || bw < 16 || bh < 16 {
            return false;
        }
        let (w, h) = if bw * s.h <= bh * s.w { (bw, (bw * s.h / s.w).max(1)) } else { ((bh * s.w / s.h).max(1), bh) };
        if self.key != (s.seq, w, h) || self.px.len() != w * h {
            scale(&s.px, s.w, s.h, &mut self.px, w, h);
            self.key = (s.seq, w, h);
        }
        let (x, y) = (n(0) as i64 + (bw - w) as i64 / 2, n(1) as i64 + (bh - h) as i64 / 2);
        self.rect = (x, y, w, h);
        let (x0, x1) = (x.max(0), (x + w as i64).min(c.w as i64));
        if x0 >= x1 {
            return true;
        }
        for row in 0..h {
            let cy = y + row as i64;
            if cy < 0 || cy >= c.h as i64 {
                continue;
            }
            let from = &self.px[row * w + (x0 - x) as usize..][..(x1 - x0) as usize];
            let to = &mut c.px[cy as usize * c.w + x0 as usize..][..from.len()];
            for (o, p) in to.iter_mut().zip(from) {
                *o = (p & 0xFF_FFFF) | c.tag;
            }
        }
        true
    }

    /// `desk_input`'s pointer part.
    pub fn pointer(&mut self, d: &mut Desk, a: &[Val]) {
        let n = |i: usize| a.get(i).map(Val::num).unwrap_or(0.0);
        let (x, y, w, h) = self.rect;
        if w < 2 || h < 2 {
            return;
        }
        let (px, py) = (n(0) - x as f64, n(1) - y as f64);
        let over = px >= 0.0 && py >= 0.0 && px < w as f64 && py < h as f64;
        let buttons = n(2) as u8 & 7;
        if buttons == 0 || !self.inside {
            if !over {
                if self.inside {
                    self.inside = false;
                    self.send(d, px, py, 0);
                }
                return;
            }
            // a press that began outside the picture is not the remote's
            if !self.inside && buttons != 0 {
                return;
            }
            self.inside = true;
        }
        self.send(d, px, py, buttons);
        let wheel = n(3);
        if over && wheel != 0.0 {
            d.send_input(Input::Wheel(if wheel > 0.0 { 1 } else { -1 }));
        }
    }

    fn send(&self, d: &mut Desk, px: f64, py: f64, buttons: u8) {
        let at = |p: f64, n: usize| (p.clamp(0.0, (n - 1) as f64) * 65535.0 / (n - 1) as f64) as u16;
        d.send_input(Input::Mouse { x: at(px, self.rect.2), y: at(py, self.rect.3), buttons });
    }
}

/// Bilinear, 8-bit weights, sampled at pixel centres.
fn scale(src: &[u32], sw: usize, sh: usize, dst: &mut Vec<u32>, w: usize, h: usize) {
    dst.clear();
    if (sw, sh) == (w, h) {
        dst.extend_from_slice(src);
        return;
    }
    let map = |n: usize, s: usize| -> Vec<(usize, usize, u32)> {
        (0..n)
            .map(|i| {
                let p = (((2 * i + 1) * s * 128 / n) as i64 - 128).max(0) as usize;
                let a = (p >> 8).min(s - 1);
                (a, (a + 1).min(s - 1), (p & 255) as u32)
            })
            .collect()
    };
    // two channels at a time: 0x00RR00BB and 0x000000GG
    let mix = |a: u32, b: u32, f: u32| -> u32 {
        let rb = (((a & 0xFF00FF) * (256 - f) + (b & 0xFF00FF) * f) >> 8) & 0xFF00FF;
        let g = (((a & 0xFF00) * (256 - f) + (b & 0xFF00) * f) >> 8) & 0xFF00;
        rb | g
    };
    let xs = map(w, sw);
    dst.reserve(w * h);
    for (y0, y1, fy) in map(h, sh) {
        let (r0, r1) = (&src[y0 * sw..][..sw], &src[y1 * sw..][..sw]);
        dst.extend(xs.iter().map(|&(a, b, f)| mix(mix(r0[a], r0[b], f), mix(r1[a], r1[b], f), fy)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_keeps_flat_colour_and_size() {
        for (w, h) in [(7, 5), (64, 48), (100, 31), (33, 90)] {
            let mut out = Vec::new();
            scale(&vec![0xFF12_80FE; 64 * 48], 64, 48, &mut out, w, h);
            assert_eq!(out.len(), w * h);
            assert!(out.iter().all(|p| p & 0xFF_FFFF == 0x12_80FE));
        }
    }
}
