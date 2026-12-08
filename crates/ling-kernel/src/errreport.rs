//! "Report a problem" (LingOS apps/lingreport): a report for errors.ling-lang.org, signed with ML-DSA-87, paid for
//! with HTMT work and sealed to the server's key (crate ling-report). Nothing is sent until the person presses Send,
//! and the log that goes along is exactly the text the app showed them, private things taken out first.
//!
//! The signing key is made for reports only and kept in `home/<user>/.lingreport`, sealed by the keyring. The builtins
//! answer the report app only: the log can tell a lot about its owner.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ling_crypto::lw::identity::IdentityKey;

use crate::lingrt::{mk_str, num, to_string, truthy};

const APP: &str = "lingreport";
const URL: &str = "https://errors.ling-lang.org/api/report";
/// The server's public key; its secret half is only in errors.ling-lang.org/keys on the server.
static SERVER: &[u8] = include_bytes!("../../ling-report/server.pub");
const LOG_HEAD: usize = 4 * 1024;
const LOG_TAIL: usize = 40 * 1024;

/// The log as shown to the person (what `os_report_send` attaches).
static mut LOG: String = String::new();
/// "" nothing yet, "working", "ok <code>" or "error <why>"
static mut STATE: String = String::new();

fn state() -> &'static mut String {
    unsafe { &mut *(&raw mut STATE) }
}

fn raw_log() -> Vec<u8> {
    #[cfg(target_arch = "x86_64")]
    return crate::drivers::serial::klog();
    #[cfg(not(target_arch = "x86_64"))]
    Vec::new()
}

fn hostname() -> String {
    crate::vfs::read("/hostname").map(|b| String::from_utf8_lossy(&b).trim().to_string()).unwrap_or_default()
}

/// The start and the end of the log since boot, whole lines, private things out.
fn gather(user: &str) -> String {
    let raw = String::from_utf8_lossy(&raw_log()).replace('\r', "");
    let cut = |mut i: usize| {
        while !raw.is_char_boundary(i) {
            i += 1;
        }
        raw[i..].find('\n').map_or(raw.len(), |n| i + n + 1)
    };
    let text = if raw.len() > LOG_HEAD + LOG_TAIL {
        format!("{}[...]\n{}", &raw[..cut(LOG_HEAD)], &raw[cut(raw.len() - LOG_TAIL)..])
    } else {
        raw
    };
    ling_report::redact(&text, &[user, &hostname(), &crate::wifi::ssid()])
}

fn key(user: &str) -> Result<IdentityKey, String> {
    use crate::lwp::sys::{read_file, write_file};
    let dir = format!("home/{user}/.lingreport");
    if let Some(f) = read_file(&dir, "key") {
        // (an unreadable one, from before a keyring reset, is replaced: it only names this device to the server)
        if let Some(Ok(seed)) = crate::keyring::open(APP, b"key", &f).map(<[u8; 32]>::try_from) {
            return Ok(IdentityKey::from_seed(&seed));
        }
    }
    let k = IdentityKey::generate();
    let sealed = crate::keyring::seal(APP, b"key", &k.seed()[..]).ok_or("sign in first")?;
    let _ = crate::vfs::mkdir(&dir);
    if !write_file(&dir, "key", &sealed) {
        return Err(format!("cannot write to {dir}"));
    }
    Ok(k)
}

fn base64url(d: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut o = String::with_capacity(d.len() * 4 / 3 + 4);
    for c in d.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            o.push(T[(v >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    o
}

// The Specs report (hwinfo) is x86 only.
#[cfg(not(target_arch = "x86_64"))]
fn machine() -> String {
    String::from("Raspberry Pi")
}

/// CPU and board, from the Specs report.
#[cfg(target_arch = "x86_64")]
fn machine() -> String {
    let rep = crate::drivers::hwinfo::report();
    let get = |node: &str, key: &str| {
        crate::drivers::hwinfo::nodes(&rep).into_iter().find(|n| n.0 == node).and_then(|n| n.1.into_iter().find(|r| r.0 == key)).map(|r| r.1)
    };
    [get("CPU", "Name"), get("Motherboard", "Product")].into_iter().flatten().collect::<Vec<_>>().join(", ")
}

fn send(user: &str, title: &str, what: &str, contact: &str, log: &str) -> Result<String, String> {
    crate::lwp::sys::install_entropy();
    let text = serde_json::json!({
        "title": title,
        "what": what,
        "contact": contact,
        "version": format!("LingOS {} ({})", env!("CARGO_PKG_VERSION"), if cfg!(target_arch = "x86_64") { "x86-64" } else { "Raspberry Pi" }),
        "machine": machine(),
        "log": log,
    })
    .to_string();
    let blob = ling_report::seal(&key(user)?, SERVER, &text, &mut crate::coro::yield_now)?;
    let (status, _, body) = crate::lingsock::request_full("POST", URL, "Content-Type: text/plain\nUser-Agent: LingOS\n", base64url(&blob).as_bytes(), 4096)?;
    let body = String::from_utf8_lossy(&body);
    match body.trim().strip_prefix("ok ") {
        Some(code) if status == 200 && code.len() == 24 && code.bytes().all(|b| b.is_ascii_hexdigit()) => Ok(code.to_string()),
        _ => Err(match body.trim().strip_prefix("error ") {
            Some(e) => e.chars().take(120).collect(),
            None => format!("the server did not take it (code {status})"),
        }),
    }
}

/// `os_report_log()`, `os_report_send(title, what, contact, with_log)`, `os_report_state()`.
pub fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    if !name.starts_with(b"os_report_") {
        return None;
    }
    let user = crate::keyring::user().filter(|_| crate::keyring::at_screen() && crate::lingapp::active_app_name() == APP);
    let Some(user) = user else { return Some(mk_str("")) };
    let s = |i: usize, max: usize| args.get(i).map(|&v| to_string(v)).unwrap_or_default().trim().chars().take(max).collect::<String>();
    Some(match name {
        b"os_report_log" => {
            let l = gather(&user);
            unsafe { LOG = l.clone() };
            mk_str(&l)
        },
        b"os_report_state" => mk_str(state()),
        b"os_report_send" => {
            if state() == "working" {
                return Some(num(0.0));
            }
            let (title, what, contact) = (s(0, 120), s(1, 6000), s(2, 120));
            let log = if args.get(3).is_some_and(|&v| truthy(v)) { unsafe { (*(&raw const LOG)).clone() } } else { String::new() };
            *state() = String::from("working");
            // a "system" thread: it finishes if the app is closed meanwhile, and its 4 MiB stack fits ML-DSA-87
            let id = crate::coro::spawn_owned(
                APP,
                false,
                "system",
                Box::new(move || {
                    *state() = match send(&user, &title, &what, &contact, &log) {
                        Ok(code) => format!("ok {code}"),
                        Err(e) => format!("error {e}"),
                    };
                }),
            );
            if id == 0 {
                *state() = String::from("error not enough memory");
            }
            num(1.0)
        },
        _ => return None,
    })
}
