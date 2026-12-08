//! English words as they are pronounced: the CMU Pronouncing Dictionary read into IPA syllables -- ling-daw cmudict.rs on LingOS.
//!
//! The desktop reads `assets/lexicon/cmudict.txt` (123k words, BSD-style license, notice in `assets/lingdaw/CMUDICT_LICENSE`); the
//! kernel embeds the same entries, parsed with the desktop's rules (NLTK layout, first pronunciation, words lowercased), as a sorted
//! zlib-compressed table (`assets/lingdaw/cmudict.z`, made by the host tool `aia-gen`: one line per word, the word's bytes then one
//! byte per phone, 0x80 + its index in the header's phone list). It is decompressed the first time a word is looked up and searched
//! by binary search (the same exact-match lookup as the desktop's HashMap). The ARPAbet -> IPA mapping and the syllable split are
//! the desktop code unchanged.
#![allow(dead_code)]
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

static CMU_Z: &[u8] = include_bytes!("../../../assets/lingdaw/cmudict.z");

struct Dict {
    raw: Vec<u8>,
    /// the phone names, by id - 0x80
    phones: Vec<String>,
    /// where each entry's line starts, in word order
    lines: Vec<u32>,
}

static mut DICT: Option<Dict> = None;

fn dict() -> &'static Dict {
    let slot = unsafe { &mut *(&raw mut DICT) };
    if slot.is_none() {
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(CMU_Z).unwrap_or_default();
        let mut phones = Vec::new();
        let mut lines = Vec::new();
        if raw.starts_with(b"CMU1\n") {
            let h_end = raw[5..].iter().position(|b| *b == b'\n').map(|p| p + 5).unwrap_or(raw.len());
            phones = core::str::from_utf8(&raw[5..h_end]).unwrap_or("").split(' ').map(String::from).collect();
            let mut at = h_end + 1;
            while at < raw.len() {
                lines.push(at as u32);
                at = raw[at..].iter().position(|b| *b == b'\n').map(|p| at + p + 1).unwrap_or(raw.len());
            }
        }
        *slot = Some(Dict { raw, phones, lines });
    }
    slot.as_ref().unwrap()
}

impl Dict {
    fn word_at(&self, i: usize) -> (&[u8], &[u8]) {
        let s = self.lines[i] as usize;
        let e = self.raw[s..].iter().position(|b| *b == b'\n').map(|p| s + p).unwrap_or(self.raw.len());
        let line = &self.raw[s..e];
        let w = line.iter().position(|b| *b >= 0x80).unwrap_or(line.len());
        (&line[..w], &line[w..])
    }
    fn get(&self, word: &str) -> Option<Vec<String>> {
        let key = word.as_bytes();
        let (mut lo, mut hi) = (0usize, self.lines.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let (w, ph) = self.word_at(mid);
            match w.cmp(key) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Some(ph.iter().map(|b| self.phones.get((*b - 0x80) as usize).cloned().unwrap_or_default()).collect()),
            }
        }
        None
    }
    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// is the dictionary there?
pub fn available() -> bool {
    !dict().is_empty()
}

fn is_vowel(p: &str) -> bool {
    p.chars().last().map(|c| c.is_ascii_digit()).unwrap_or(false)
}

fn ipa(p: &str) -> &'static str {
    let (base, stress) = match p.chars().last() {
        Some(c) if c.is_ascii_digit() => (&p[..p.len() - 1], c),
        _ => (p, ' '),
    };
    match base {
        "AA" => "ɑː",
        "AE" => "æ",
        "AH" => if stress == '0' { "ə" } else { "ʌ" },
        "AO" => "ɔː",
        "AW" => "aʊ",
        "AY" => "aɪ",
        "EH" => "ɛ",
        "ER" => if stress == '0' { "ɚ" } else { "ɜː" },
        "EY" => "eɪ",
        "IH" => "ɪ",
        "IY" => "iː",
        "OW" => "oʊ",
        "OY" => "ɔɪ",
        "UH" => "ʊ",
        "UW" => "uː",
        "B" => "b",
        "CH" => "tʃ",
        "D" => "d",
        "DH" => "ð",
        "F" => "f",
        "G" => "ɡ",
        "HH" => "h",
        "JH" => "dʒ",
        "K" => "k",
        "L" => "l",
        "M" => "m",
        "N" => "n",
        "NG" => "ŋ",
        "P" => "p",
        "R" => "ɹ",
        "S" => "s",
        "SH" => "ʃ",
        "T" => "t",
        "TH" => "θ",
        "V" => "v",
        "W" => "w",
        "Y" => "j",
        "Z" => "z",
        "ZH" => "ʒ",
        _ => "",
    }
}

/// a legal English onset (the consonants a syllable may start with)
fn legal_onset(c: &[&str]) -> bool {
    match c.len() {
        0 | 1 => !matches!(c.first(), Some(&"NG")),
        2 => {
            let (a, b) = (c[0], c[1]);
            (a == "S" && matches!(b, "P" | "T" | "K" | "M" | "N" | "L" | "W" | "F"))
                || (matches!(a, "P" | "B" | "K" | "G" | "F") && matches!(b, "L" | "R"))
                || (matches!(a, "T" | "D" | "TH" | "SH") && b == "R")
                || (matches!(a, "T" | "D" | "K" | "G" | "S" | "TH") && b == "W")
                || (matches!(a, "P" | "B" | "K" | "F" | "V" | "M" | "HH") && b == "Y")
        },
        3 => c[0] == "S" && matches!(c[1], "P" | "T" | "K") && matches!(c[2], "L" | "R" | "W" | "Y"),
        _ => false,
    }
}

/// ARPAbet phones -> IPA syllables (maximal legal onsets)
pub fn syllables(phones: &[String]) -> Vec<String> {
    let p: Vec<&str> = phones.iter().map(|s| s.as_str()).collect();
    let vowels: Vec<usize> = (0..p.len()).filter(|i| is_vowel(p[*i])).collect();
    if vowels.is_empty() {
        return vec![p.iter().map(|x| ipa(x)).collect()];
    }
    // where each syllable starts
    let mut starts = vec![0usize];
    for w in vowels.windows(2) {
        let (a, b) = (w[0], w[1]);
        let cons = &p[a + 1..b];
        let mut k = cons.len();
        // the longest tail of the cluster that is a legal onset
        for take in (0..=cons.len()).rev() {
            if legal_onset(&cons[cons.len() - take..]) {
                k = cons.len() - take;
                break;
            }
        }
        starts.push(a + 1 + k);
    }
    starts.push(p.len());
    starts.windows(2).map(|w| p[w[0]..w[1]].iter().map(|x| ipa(x)).collect::<String>()).filter(|s| !s.is_empty()).collect()
}

fn phones_of(word: &str) -> Option<Vec<String>> {
    let w: String = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'').to_lowercase().replace('’', "'");
    if w.is_empty() {
        return None;
    }
    let d = dict();
    d.get(&w).or_else(|| d.get(w.trim_end_matches('\'')))
}

/// a word's IPA syllables, if the dictionary knows it
pub fn lookup(word: &str) -> Option<Vec<String>> {
    let phones = phones_of(word)?;
    Some(syllables(&phones))
}

/// a word's stress per syllable (1 primary, 2 secondary, 0 none), if the dictionary knows it
#[allow(dead_code)]
pub fn stress(word: &str) -> Option<Vec<u8>> {
    let phones = phones_of(word)?;
    Some(phones.iter().filter_map(|p| p.chars().last().and_then(|c| c.to_digit(10)).map(|x| x as u8)).collect())
}
