//! The errors.ling-lang.org helper.
//!   lreport keygen <secret file> <public file>      refuses to overwrite
//!   lreport open <secret file> <in: base64> <out>   out: device, digest, then the text
//!   lreport redact <in> <out>
//!   lreport send <public file> <text file> <out>    a test report from a throwaway device
use ling_crypto::lw::identity::IdentityKey;
use ling_crypto::lw::kem1024::{KemSecret, SEED_LEN};
use std::fs;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn enc(d: &[u8]) -> String {
    let mut o = String::new();
    for c in d.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            o.push(B64[(v >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    o
}

fn dec(s: &str) -> Option<Vec<u8>> {
    let mut o = Vec::with_capacity(s.len() * 3 / 4);
    let (mut v, mut n) = (0u32, 0);
    for b in s.trim().bytes() {
        v = v << 6 | B64.iter().position(|x| *x == b)? as u32;
        n += 6;
        if n >= 8 {
            n -= 8;
            o.push((v >> n) as u8);
            v &= (1 << n) - 1;
        }
    }
    Some(o)
}

fn run() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    let e = |e: std::io::Error| e.to_string();
    match a[..] {
        ["keygen", sec, public] => {
            if fs::exists(sec).map_err(e)? || fs::exists(public).map_err(e)? {
                return Err("the key files already exist".into());
            }
            let seed = ling_crypto::rng::random_bytes::<SEED_LEN>();
            fs::write(sec, seed).map_err(e)?;
            fs::write(public, KemSecret::from_seed(&seed).public().as_bytes()).map_err(e)
        }
        ["open", sec, inp, out] => {
            let seed: [u8; SEED_LEN] = fs::read(sec).map_err(e)?.try_into().map_err(|_| "bad secret key file")?;
            let blob = dec(&fs::read_to_string(inp).map_err(e)?).ok_or("not base64")?;
            let r = ling_report::open(&KemSecret::from_seed(&seed), &blob)?;
            fs::write(out, format!("{}\n{}\n{}", r.device, r.digest, r.text)).map_err(e)
        }
        ["redact", inp, out] => fs::write(out, ling_report::redact(&fs::read_to_string(inp).map_err(e)?, &[])).map_err(e),
        ["send", public, text, out] => {
            let t = fs::read_to_string(text).map_err(e)?;
            let b = ling_report::seal(&IdentityKey::generate(), &fs::read(public).map_err(e)?, &t, &mut || {})?;
            fs::write(out, enc(&b)).map_err(e)
        }
        _ => Err("usage: lreport keygen|open|redact|send".into()),
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("lreport: {e}");
        std::process::exit(2);
    }
}
