//! English letter-to-sound: an exception list, then a decision tree per letter (g2p.bin, built by tools/make_g2p.py).
use alloc::vec::Vec;

macro_rules! phones {
    ($($n:ident $s:literal $i:literal),*) => {
        $(pub const $n: u8 = $i;)*
        const NAMES: &[(&str, u8)] = &[$(($s, $i)),*];
    };
}
phones!(AA "AA" 0, AE "AE" 1, AH "AH" 2, AO "AO" 3, AW "AW" 4, AY "AY" 5, EH "EH" 6, ER "ER" 7, EY "EY" 8, IH "IH" 9, IY "IY" 10, OW "OW" 11, OY "OY" 12, UH "UH" 13, UW "UW" 14,
    B "B" 15, CH "CH" 16, D "D" 17, DH "DH" 18, F "F" 19, G "G" 20, HH "HH" 21, JH "JH" 22, KK "K" 23, L "L" 24, M "M" 25, N "N" 26, NG "NG" 27, P "P" 28, R "R" 29, S "S" 30, SH "SH" 31,
    T "T" 32, TH "TH" 33, V "V" 34, W "W" 35, Y "Y" 36, Z "Z" 37, ZH "ZH" 38);

/// the ARPAbet name of a phoneme
pub fn name(p: u8) -> &'static str {
    NAMES.get(p as usize).map_or("", |n| n.0)
}

static DATA: &[u8] = include_bytes!("g2p.bin");
const FIRST: usize = 8;
const BUCKETS: usize = FIRST + 27 * 4;
const LABELS: usize = BUCKETS + 677 * 4;

fn u32_at(i: usize) -> usize {
    u32::from_le_bytes([DATA[i], DATA[i + 1], DATA[i + 2], DATA[i + 3]]) as usize
}

/// "HH AH0 L OW1" to codes: phoneme | stress << 6
pub fn arpa(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .filter_map(|p| {
            let b = p.trim_end_matches(['0', '1', '2']);
            let stress = if p.ends_with('1') { 1 } else if p.ends_with('2') { 2 } else { 0 };
            NAMES.iter().find(|n| n.0 == b).map(|n| n.1 | stress << 6)
        })
        .collect()
}

fn tables() -> (usize, usize) {
    let lab = u16::from_le_bytes([DATA[2], DATA[3]]) as usize;
    let nodes = LABELS + lab;
    (nodes, nodes + u32_at(4) * 4)
}

/// The exception list: words the rules get wrong, and words of user interfaces.
pub fn lookup(w: &[u8]) -> Option<&'static [u8]> {
    if w.len() < 2 || !w[0].is_ascii_lowercase() || !w[1].is_ascii_lowercase() {
        return None;
    }
    let b = (w[0] - b'a') as usize * 26 + (w[1] - b'a') as usize;
    let blob = tables().1;
    let (mut at, end) = (blob + u32_at(BUCKETS + b * 4), blob + u32_at(BUCKETS + b * 4 + 4));
    while at < end {
        let n = DATA[at] as usize;
        let k = DATA[at + 1 + n] as usize;
        let ph = at + 2 + n;
        if DATA[at + 1..at + 1 + n] == w[2..] {
            return Some(&DATA[ph..ph + k]);
        }
        at = ph + k;
    }
    None
}

/// The sounds of a lower-case word (a-z and ').
pub fn word(w: &[u8]) -> Vec<u8> {
    if let Some(p) = lookup(w) {
        return p.to_vec();
    }
    // a plural or possessive of a listed word ("yes" and "bias" are neither)
    for (end, least) in [(&b"'s"[..], 2), (b"s", 4)] {
        if let Some(p) = w.strip_suffix(end).filter(|s| s.len() >= least && !b"aiusy".contains(&s[s.len() - 1])).and_then(lookup) {
            let mut p = p.to_vec();
            match p.last().copied().unwrap_or(0) & 63 {
                S | Z | SH | ZH | CH | JH => p.extend([IH, Z]),
                P | T | KK | F | TH => p.push(S),
                _ => p.push(Z),
            }
            return p;
        }
    }
    const SETS: [&[u8]; 7] = [b"", b"aeiouy", b"eiy", b"lrmnw", b"bdgptkcq", b"sxzcj", b"aou"];
    const OFFS: [isize; 8] = [-4, -3, -2, -1, 1, 2, 3, 4];
    let nodes = tables().0;
    let mut out = Vec::new();
    for (i, &c) in w.iter().enumerate() {
        let t = match c {
            b'a'..=b'z' => (c - b'a') as usize,
            b'\'' => 26,
            _ => continue,
        };
        let mut n = u32_at(FIRST + t * 4);
        let label = loop {
            let v = u32_at(nodes + n * 4);
            let q = v & 511;
            if q == 511 {
                break v >> 9;
            }
            let x = usize::try_from(i as isize + OFFS[q / 33]).ok().and_then(|j| w.get(j)).copied();
            let yes = match q % 33 {
                s @ 0..=25 => x == Some(b'a' + s as u8),
                26 => x.is_none(),
                s => x.is_some_and(|x| SETS[s - 26].contains(&x)),
            };
            n += if yes { 1 } else { v >> 9 };
        };
        let mut at = LABELS;
        for _ in 0..label {
            at += 1 + DATA[at] as usize;
        }
        out.extend_from_slice(&DATA[at + 1..at + 1 + DATA[at] as usize]);
    }
    one_stress(&mut out);
    out
}

/// Exactly one primary stress (the trees look at one letter at a time).
fn one_stress(p: &mut [u8]) {
    let vowel = |x: u8| x & 63 <= UW;
    let Some(main) = p.iter().position(|x| x >> 6 == 1).or_else(|| p.iter().position(|x| x >> 6 == 2)).or_else(|| p.iter().position(|x| vowel(*x) && x & 63 != AH)).or_else(|| p.iter().position(|x| vowel(*x))) else { return };
    for (i, x) in p.iter_mut().enumerate() {
        if i == main {
            *x = *x & 63 | 1 << 6;
        } else if *x >> 6 == 1 {
            *x = *x & 63 | 2 << 6;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn words() {
        let plain = |v: Vec<u8>| -> Vec<u8> { v.iter().map(|x| x & 63).collect() };
        for (w, p) in [
            ("settings", "S EH T IH NG Z"),
            ("files", "F AY L Z"),
            ("button", "B AH T AH N"),
            ("battery", "B AE T ER IY"),
            ("wifi", "W AY F AY"),
            ("one", "W AH N"),
            ("eight", "EY T"),
            ("enter", "EH N T ER"),
            ("through", "TH R UW"),
            ("box", "B AA K S"),
            ("yes", "Y EH S"),
        ] {
            assert_eq!(plain(word(w.as_bytes())), plain(arpa(p)), "{w}");
        }
        // anything gives something, nothing panics
        for w in ["zzz", "qwerty", "'", "x'y", "supercalifragilistic", "bcdfg"] {
            word(w.as_bytes());
        }
    }
}
