use alloc::string::{String, ToString};
use alloc::vec::Vec;

fn all(s: &str, f: impl Fn(u8) -> bool) -> bool {
    !s.is_empty() && s.bytes().all(f)
}

fn is_mac(w: &str) -> bool {
    [':', '-'].iter().any(|&c| w.split(c).count() == 6 && w.split(c).all(|p| p.len() == 2 && all(p, |b| b.is_ascii_hexdigit())))
}

fn is_ipv4(w: &str) -> bool {
    let h = w.split([':', '/']).next().unwrap_or("");
    h.split('.').count() == 4 && h.split('.').all(|p| p.len() <= 3 && all(p, |b| b.is_ascii_digit()))
}

fn is_ipv6(w: &str) -> bool {
    let h = w.split('/').next().unwrap_or("").trim_matches(|c| c == '[' || c == ']');
    let n = h.matches(':').count();
    (n >= 4 || (n >= 2 && h.contains("::"))) && all(h, |b| b.is_ascii_hexdigit() || b == b':') && h.bytes().any(|b| b.is_ascii_hexdigit())
}

fn is_email(w: &str) -> bool {
    match w.split_once('@') {
        Some((a, b)) => !a.is_empty() && b.contains('.') && b.len() > 3,
        None => false,
    }
}

/// A key, token or long id: 24 or more characters of one run mixing letters and digits.
fn is_token(w: &str) -> bool {
    w.split(['=', ':', '/', '?', '&', '.']).any(|p| {
        p.len() >= 24
            && all(p, |b| b.is_ascii_alphanumeric() || b"_-+~".contains(&b))
            && p.bytes().filter(u8::is_ascii_digit).count() >= 3
            && p.bytes().any(|b| b.is_ascii_alphabetic())
    })
}

fn word(w: &str) -> Option<&'static str> {
    if is_email(w) {
        Some("[email]")
    } else if is_mac(w) {
        Some("[mac]")
    } else if is_ipv4(w) || is_ipv6(w) {
        Some("[ip]")
    } else if is_token(w) {
        Some("[id]")
    } else {
        None
    }
}

fn key_is_private(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["ssid", "password", "passphrase", "passwd", "token", "secret", "cookie", "authorization", "serial", "uuid", "psk", "bssid"]
        .iter()
        .any(|p| k.contains(p))
}

/// `s` with addresses, e-mails, long ids, `home/<name>`, the values of private-looking lines (`ssid: ...`) and every
/// string in `names` (the account, the computer, the Wi-Fi) taken out.
pub fn redact(s: &str, names: &[&str]) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, line) in s.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        // "name: value", "name=value" or "name<TAB>value" whose name says it is private
        if let Some(p) = line.find([':', '=', '\t']) {
            if line[..p].len() < 60 && key_is_private(&line[..p]) && !line[p + 1..].trim().is_empty() {
                out.push_str(&line[..p + 1]);
                out.push_str(" [removed]");
                continue;
            }
        }
        for (j, w) in line.split(' ').enumerate() {
            if j > 0 {
                out.push(' ');
            }
            let cut = |c: char| "\"'`(),;<>[]{}\r\t".contains(c);
            let core = w.trim_matches(cut).trim_end_matches(['.', ':', '!', '?']);
            // "ip=10.0.0.2" keeps its name
            let core = match core.rsplit_once('=') {
                Some((_, v)) if word(v).is_some() => v,
                _ => core,
            };
            match word(core) {
                Some(r) => out.push_str(&w.replacen(core, r, 1)),
                None => out.push_str(w),
            }
        }
    }
    let mut names: Vec<String> = names.iter().map(|n| n.trim().to_string()).filter(|n| n.chars().count() >= 3).collect();
    names.sort_by_key(|n| core::cmp::Reverse(n.len()));
    for n in &names {
        out = replace_name(&out, n);
    }
    homes(&out)
}

/// Whole-word, any case (ASCII).
fn replace_name(s: &str, n: &str) -> String {
    let (low, nl) = (s.to_ascii_lowercase(), n.to_ascii_lowercase());
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    while let Some(p) = low[at..].find(&nl) {
        let (a, b) = (at + p, at + p + nl.len());
        let edge = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric());
        out.push_str(&s[at..a]);
        if edge(s[..a].chars().next_back()) && edge(s[b..].chars().next()) {
            out.push_str("[name]");
        } else {
            out.push_str(&s[a..b]);
        }
        at = b;
    }
    out.push_str(&s[at..]);
    out
}

fn homes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let hit = ["home/", "Users/", "Users\\"].iter().filter_map(|h| rest.find(h).map(|p| p + h.len())).min();
        let Some(p) = hit else { break };
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest.find(['/', '\\', ' ', '\n', '"', '\'', ')']).unwrap_or(rest.len());
        if end > 0 && !rest.starts_with("[name]") {
            out.push_str("[name]");
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn takes_private_things_out() {
        let t = redact(
            "dhcp: ip=192.168.0.11 gw 192.168.0.1, mac aa:bb:cc:dd:ee:0f\nwifi ssid: Moon House 5G\nopen home/ling/notes.txt\nmail me@site.org.\nkey sk-ant0123456789abcdefABCDEF99 end\nhello Ling, sling\nv6 fe80::1c2d:3ff\nSerial number\tABC123",
            &["ling", "x"],
        );
        for bad in ["192.168", "aa:bb", "Moon", "home/ling", "me@site", "sk-ant", "Ling", "fe80", "ABC123"] {
            assert!(!t.contains(bad), "{bad} left in:\n{t}");
        }
        assert!(t.contains("ip=[ip] gw [ip],") && t.contains("home/[name]/notes.txt") && t.contains("sling"), "{t}");
    }

    #[test]
    fn leaves_ordinary_logs_alone() {
        let s = "hda: codec 0:2 ready at 12:34:56\nPANIC: index out of bounds\n  at src/drivers/hda.rs:1042\nLingOS 2030.1.37 std::vec::Vec ที่นี่ 灵";
        assert_eq!(redact(s, &[]), s);
        assert_eq!(redact("", &["abc"]), "");
        redact("灵灵 É home/", &["éa", "灵灵灵"]);
    }
}
