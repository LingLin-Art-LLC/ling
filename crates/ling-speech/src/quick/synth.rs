//! Phonemes to sound: a cascade formant synthesizer (after Klatt 1980) with rules for durations, formant transitions and pitch.
use super::g2p::*;
use alloc::{collections::VecDeque, vec::Vec};
use core::f32::consts::PI;

pub const RATE: usize = 24000;
/// control frame: 2.5 ms
const FRAME: usize = 60;

/// One phoneme of a clause with its place in the prosody.
#[derive(Clone, Copy, Debug)]
pub struct Phone {
    /// index into the phoneme list of g2p.rs
    pub p: u8,
    /// 0 none, 1 primary, 2 secondary (vowels)
    pub stress: u8,
    /// first phoneme of a word
    pub start: bool,
    /// the word carries a pitch accent (content words)
    pub accent: bool,
    /// how long against the usual: 1, more for long vowels and doubled consonants
    pub len: f32,
    /// the pitch at the start, middle and end of a vowel with a tone (0 = no tone)
    pub tone: [f32; 3],
    pub stop: Stop,
}
impl Phone {
    pub fn new(p: u8, stress: u8, start: bool, accent: bool) -> Phone {
        Phone { p, stress, start, accent, len: 1., tone: [0.; 3], stop: Stop::English }
    }
}

/// What follows the closure of a voiceless stop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stop {
    /// breath or not, by the rules of English
    English,
    /// no breath (Spanish p t k, pinyin b d g)
    Plain,
    Breath,
    /// nothing: not released
    Held,
}

// The sounds English does not have (64 up: vowels, 96 up: consonants), by their IPA sign.
const VOWELS: &[(char, [f32; 3], f32)] = &[
    ('a', [730., 1300., 2500.], 150.), ('ɑ', [700., 1100., 2500.], 150.), ('ɐ', [600., 1300., 2500.], 100.), ('e', [390., 2050., 2600.], 145.), ('ɛ', [550., 1800., 2550.], 145.), ('i', [285., 2250., 2950.], 135.),
    ('ɪ', [390., 1950., 2560.], 115.), ('o', [390., 780., 2450.], 145.), ('ɔ', [570., 880., 2500.], 145.), ('u', [310., 750., 2300.], 135.), ('ʊ', [390., 900., 2350.], 125.), ('y', [280., 1850., 2150.], 135.),
    ('ø', [390., 1520., 2250.], 145.), ('œ', [540., 1430., 2350.], 140.), ('ɯ', [330., 1300., 2350.], 120.), ('ɨ', [340., 1650., 2450.], 125.), ('ɿ', [380., 1380., 2650.], 130.), ('ɻ', [390., 1600., 2050.], 135.),
    ('ʌ', [610., 1030., 2550.], 140.), ('ɤ', [460., 1180., 2450.], 140.), ('ə', [490., 1400., 2500.], 90.), ('ɚ', [560., 1350., 1700.], 170.),
    ('ã', [640., 980., 2550.], 160.), ('ẽ', [580., 1600., 2550.], 160.), ('õ', [440., 760., 2500.], 160.), ('ĩ', [300., 2150., 2850.], 150.), ('ũ', [330., 780., 2300.], 150.),
];
const TS: u8 = 96;
const DZ: u8 = 97;
const TC: u8 = 98;
const TR: u8 = 99;
const SJ: u8 = 100;
const SR: u8 = 101;
const ZR: u8 = 102;
const X: u8 = 103;
const XJ: u8 = 104;
const NY: u8 = 105;
const TAP: u8 = 106;
const RV: u8 = 107;
const YW: u8 = 108;

/// The phoneme of an IPA sign.
pub fn ipa(c: char) -> Option<u8> {
    if let Some(i) = VOWELS.iter().position(|v| v.0 == c) {
        return Some(64 + i as u8);
    }
    Some(match c {
        'p' => P, 'b' => B, 't' => T, 'd' => D, 'k' => KK, 'ɡ' | 'g' => G, 'f' => F, 'v' => V, 's' => S, 'z' => Z, 'ʃ' => SH, 'ʒ' => ZH, 'ʧ' => CH, 'ʤ' => JH, 'h' => HH, 'm' => M, 'n' => N, 'ŋ' => NG, 'l' => L,
        'w' => W, 'j' => Y, 'ɹ' => R, 'ʦ' => TS, 'ʣ' => DZ, 'ʨ' => TC, 'ʈ' => TR, 'ɕ' => SJ, 'ʂ' => SR, 'ʐ' => ZR, 'x' => X, 'ç' => XJ, 'ɲ' => NY, 'ɾ' | 'r' => TAP, 'ʁ' => RV, 'ɥ' => YW,
        _ => return None,
    })
}
pub fn is_vowel(p: u8) -> bool {
    kind(p) == K::Vowel
}

/// How a clause ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    Fall,
    /// more follows: a comma
    Hold,
    Rise,
}

/// a noise band: centre, bandwidth, level
type Band = (f32, f32, f32);

#[derive(Clone, Copy)]
struct Seg {
    /// formant targets at the start and the end (differ in diphthongs)
    f: [[f32; 3]; 2],
    b: [f32; 3],
    av: f32,
    ah: f32,
    af: f32,
    /// nasal zero; NZ0 = not nasal
    nz: f32,
    band: [Band; 2],
    ms: f32,
    /// formants at the start boundary, and how far the pull of both boundaries reaches into the segment
    from: [f32; 3],
    to: [f32; 3],
    reach: [f32; 2],
    /// pitch (1 = base) this segment aims at
    f0: f32,
    /// a low buzz only (the closure of b d g)
    bar: bool,
}

const NZ0: f32 = 270.0;

#[derive(Clone, Copy, PartialEq)]
enum K {
    Vowel,
    Sonorant,
    Nasal,
    Stop,
    Affricate,
    Fric,
    H,
}

fn kind(p: u8) -> K {
    match p {
        0..=14 | 64..=95 => K::Vowel,
        L | R | W | Y | YW | ZR => K::Sonorant,
        M | N | NG | NY => K::Nasal,
        P | B | T | D | KK | G => K::Stop,
        CH | JH | TS | DZ | TC | TR => K::Affricate,
        HH | X => K::H,
        _ => K::Fric,
    }
}
fn voiced(p: u8) -> bool {
    !matches!(p, P | T | KK | CH | F | TH | S | SH | HH | TS | TC | TR | SJ | SR | X | XJ)
}

/// start formants, end formants, usual and shortest duration (Klatt 1979, 1980; Peterson and Barney 1952 for the vowels)
fn vowel(p: u8, stress: u8) -> ([f32; 3], [f32; 3], f32, f32) {
    if p >= 64 {
        let v = VOWELS[(p as usize - 64).min(VOWELS.len() - 1)];
        return (v.1, v.1, v.2, v.2 * 0.5);
    }
    if stress == 0 && (p == AH || p == IH) {
        return if p == AH { ([500., 1350., 2500.], [500., 1350., 2500.], 110., 45.) } else { ([420., 1750., 2550.], [420., 1750., 2550.], 110., 40.) };
    }
    let one = |f: [f32; 3], d, m| (f, f, d, m);
    match p {
        AA => one([730., 1100., 2450.], 240., 100.),
        AE => ([650., 1750., 2450.], [670., 1620., 2430.], 230., 90.),
        AH => one([640., 1200., 2500.], 140., 65.),
        AO => one([590., 880., 2500.], 240., 100.),
        AW => ([750., 1370., 2500.], [450., 1000., 2350.], 260., 110.),
        AY => ([750., 1230., 2500.], [380., 1950., 2600.], 250., 120.),
        EH => one([550., 1780., 2500.], 150., 70.),
        ER => one([480., 1280., 1600.], 180., 80.),
        EY => ([480., 1900., 2550.], [320., 2200., 2750.], 190., 95.),
        IH => one([410., 1920., 2560.], 135., 50.),
        IY => ([300., 2180., 2900.], [275., 2280., 3000.], 155., 65.),
        OW => ([540., 1050., 2350.], [370., 820., 2300.], 220., 90.),
        OY => ([550., 850., 2400.], [370., 1850., 2500.], 280., 140.),
        UH => one([450., 1080., 2300.], 160., 60.),
        _ => ([330., 1050., 2250.], [300., 900., 2200.], 210., 75.),
    }
}

/// formants, voicing, noise level, noise bands, usual and shortest duration
fn consonant(p: u8) -> ([f32; 3], f32, f32, [Band; 2], f32, f32) {
    let no = [(1000., 1000., 0.); 2];
    let s = [(5200., 1300., 0.8), (7200., 2500., 1.0)];
    let sh = [(2650., 600., 0.9), (3900., 1800., 0.8)];
    let f = [(7500., 6000., 0.7), (1500., 2000., 0.22)];
    let th = [(6000., 3500., 0.75), (1700., 1500., 0.05)];
    match p {
        L => ([360., 1000., 2850.], 0.75, 0., no, 80., 45.),
        R => ([330., 1080., 1450.], 0.75, 0., no, 80., 40.),
        W => ([290., 640., 2200.], 0.65, 0., no, 80., 50.),
        Y => ([265., 2200., 3050.], 0.65, 0., no, 70., 40.),
        M => ([300., 1150., 2200.], 0.6, 0., no, 75., 55.),
        N => ([300., 1550., 2600.], 0.6, 0., no, 70., 50.),
        NG => ([300., 2050., 2750.], 0.6, 0., no, 90., 60.),
        F => ([340., 1100., 2100.], 0., 0.16, f, 105., 70.),
        V => ([240., 1100., 2100.], 0.5, 0.07, f, 65., 45.),
        TH => ([320., 1350., 2550.], 0., 0.13, th, 95., 65.),
        DH => ([270., 1350., 2550.], 0.5, 0.05, th, 55., 35.),
        S => ([320., 1500., 2550.], 0., 0.42, s, 110., 65.),
        Z => ([240., 1500., 2550.], 0.42, 0.28, s, 80., 50.),
        SH => ([300., 1840., 2650.], 0., 0.5, sh, 110., 75.),
        ZH => ([260., 1840., 2650.], 0.42, 0.28, sh, 75., 50.),
        SJ => ([290., 2050., 2850.], 0., 0.48, [(3700., 900., 0.9), (5600., 2200., 0.8)], 110., 70.),
        SR => ([310., 1600., 2300.], 0., 0.5, [(2350., 500., 0.95), (3700., 1600., 0.6)], 110., 75.),
        ZR => ([310., 1450., 1950.], 0.6, 0.05, [(2350., 500., 0.9), (3700., 1600., 0.6)], 75., 50.),
        X => ([350., 1300., 2400.], 0., 0.34, [(1350., 600., 0.9), (3400., 2500., 0.15)], 90., 60.),
        XJ => ([290., 2150., 2850.], 0., 0.26, [(2750., 600., 1.0), (4300., 2000., 0.25)], 90., 60.),
        NY => ([290., 2100., 2800.], 0.6, 0., no, 85., 55.),
        YW => ([270., 1800., 2150.], 0.65, 0., no, 65., 40.),
        RV => ([480., 1200., 2450.], 0.5, 0.16, [(1300., 600., 0.9), (3000., 2500., 0.1)], 70., 45.),
        _ => ([300., 1500., 2500.], 0., 0., no, 60., 40.),
    }
}

/// Where the formants of a neighbouring vowel `v` point to at the edge of consonant `c`, and for how long (ms).
fn locus(c: u8, v: &[f32; 3]) -> ([f32; 3], f32) {
    let mix = |l: f32, k: f32, v: f32| l + k * (v - l);
    let f1 = mix(if matches!(kind(c), K::Nasal) { 350. } else { 250. }, 0.4, v[0]);
    match c {
        P | B | M | F | V => ([f1, mix(800., 0.65, v[1]), mix(2150., 0.4, v[2])], 45.),
        T | D | N | S | Z | TS | DZ | TAP => ([f1, mix(1800., 0.42, v[1]), mix(2700., 0.3, v[2])], 50.),
        TH | DH => ([f1, mix(1550., 0.45, v[1]), mix(2600., 0.4, v[2])], 45.),
        KK | G | NG | X | RV => {
            // the velar pinch: the second and third formants start together
            let f2 = if v[1] > 1500. { mix(2350., 0.4, v[1]) } else { mix(1500., 0.7, v[1]) };
            ([f1, f2, (f2 + 350.).max(mix(2200., 0.3, v[2])).min(v[2].max(f2 + 350.))], 60.)
        }
        _ => ([f1, mix(1950., 0.4, v[1]), mix(2700., 0.4, v[2])], 55.), // sh zh ch jh
    }
}

/// the noise of a release: bands, level, length
fn burst(c: u8, v: &[f32; 3]) -> ([Band; 2], f32, f32) {
    match c {
        P | B => ([(900., 1400., 0.6), (5000., 7000., 0.4)], 0.2, 7.),
        T | D => ([(4300., 1800., 0.9), (6500., 3000., 0.7)], 0.5, 11.),
        _ if v[1] > 1500. => ([(2750., 600., 1.0), (4500., 2500., 0.3)], 0.55, 18.),
        _ => ([((v[1] * 1.25).max(1250.), 450., 1.1), (3800., 2500., 0.2)], 0.5, 18.),
    }
}

/// The segments of a clause. `slow` is the stretch over the base speed (1 = about 175 words a minute).
fn plan(ph: &[Phone], end: End, slow: f32) -> Vec<Seg> {
    let n = ph.len();
    let blank = Seg { f: [[500., 1500., 2500.]; 2], b: [80., 100., 150.], av: 0., ah: 0., af: 0., nz: NZ0, band: [(1000., 1000., 0.); 2], ms: 0., from: [0.; 3], to: [0.; 3], reach: [0.; 2], f0: 1., bar: false };
    let is_v = |i: usize| i < n && kind(ph[i].p) == K::Vowel;
    // consonants keep more of their length than vowels when the speech is fast: they carry the words
    let squeeze = |d: f32, min: f32, floor: f32| if slow >= 1. { d * slow } else { (d * slow).max((min * 0.6).min(floor * 0.75)).min(d) };
    let tonal = ph.iter().any(|p| p.tone[0] > 0.);
    let last_v = (0..n).rev().find(|i| is_v(*i)).unwrap_or(n);
    let vowels_in = |i: usize| {
        let a = (0..=i).rev().find(|j| ph[*j].start).unwrap_or(0);
        let b = (i + 1..n).find(|j| ph[*j].start).unwrap_or(n);
        (a..b).filter(|j| is_v(*j)).count()
    };
    // the formants a consonant leans on: the next vowel or sonorant, else the one before
    let lean = |i: usize| -> [f32; 3] {
        let at = |j: usize, e: usize| match kind(ph[j].p) {
            K::Vowel => Some(if e == 0 { vowel(ph[j].p, ph[j].stress).0 } else { vowel(ph[j].p, ph[j].stress).1 }),
            K::Sonorant => Some(consonant(ph[j].p).0),
            _ => None,
        };
        (i + 1 < n).then(|| at(i + 1, 0)).flatten().or_else(|| i.checked_sub(1).and_then(|j| at(j, 1))).unwrap_or([500., 1500., 2500.])
    };
    let mut out: Vec<(Seg, u8, bool)> = Vec::new(); // segment, phoneme, resonates (the neighbours glide into it)
    let accents = ph.iter().filter(|p| p.accent && p.stress == 1).count().max(1) as f32;
    let (mut seen, mut f0) = (0., 1.04);
    for (i, &x) in ph.iter().enumerate() {
        let k = kind(x.p);
        let next = ph.get(i + 1);
        let final_v = i >= last_v;
        // pitch: slowly down, up on accented syllables, and the ending
        if k == K::Vowel {
            let down = 1.06 - 0.16 * seen / accents;
            f0 = down * if x.accent && x.stress == 1 { 1.16 } else { 0.98 };
            if x.accent && x.stress == 1 {
                seen += 1.;
            }
        }
        let tail = if final_v && i == last_v {
            match end {
                End::Fall => 0.8,
                End::Hold => 0.97,
                End::Rise => 1.45,
            }
        } else if i > last_v {
            match end {
                End::Fall => 0.74,
                End::Hold => 1.02,
                End::Rise => 1.6,
            }
        } else {
            0.
        };
        let lone = |p: Option<&Phone>| p.is_none_or(|p| p.start);
        // a tone: the sounds before its vowel start where it starts, those after it stay where it ends
        let toned = x.tone[0] > 0.;
        let fall = 1.04 - 0.14 * i as f32 / n as f32;
        if toned {
            f0 = fall * x.tone[0];
        } else if k != K::Vowel {
            if let Some(v) = (i + 1..n).take_while(|j| !ph[*j].start).find(|j| ph[*j].tone[0] > 0.) {
                f0 = fall * ph[v].tone[0];
            }
        }
        let turn = if !tonal || !toned || i != last_v { [1.; 3] } else if end == End::Rise { [1., 1.1, 1.35] } else if end == End::Fall { [0.97, 0.92, 0.88] } else { [1.; 3] };
        let tail = if tonal { 0. } else { tail };
        match k {
            K::Vowel => {
                let (a, b, d, min) = vowel(x.p, x.stress);
                let mut s = match x.stress {
                    1 => 1.0f32,
                    2 => 0.8,
                    _ => 0.6,
                };
                if !x.accent {
                    s *= 0.8;
                }
                // a voiced or no consonant after it makes a vowel long, a voiceless one short
                s *= match next {
                    Some(c) if !c.start && !voiced(c.p) => 0.75,
                    Some(c) if !c.start && matches!(kind(c.p), K::Nasal | K::Sonorant) => 0.85,
                    _ => 1.0,
                };
                s *= [1.0, 1.0, 0.88, 0.8, 0.75][vowels_in(i).min(4)];
                s *= if final_v { 1.15 } else { 0.72 };
                let foreign = x.p >= 64;
                if foreign {
                    // other languages give their syllables more even lengths
                    s = (if x.stress == 1 { 1.05 } else { 0.8 }) * if final_v { 1.3 } else { 1. };
                }
                let ms = squeeze((min + (d - min) * s) * x.len, min * s.min(1.), 32.);
                let mut seg = Seg { f: [a, b], av: if x.stress == 0 { 0.8 } else { 1.0 }, ms, f0, ..blank };
                seg.b = [if a[0] > 500. { 90. } else { 65. }, 100., if x.p == ER { 120. } else { 160. }];
                if "ãẽõĩũ".contains(VOWELS[(x.p as usize).clamp(64, 63 + VOWELS.len()) - 64].0) && foreign {
                    seg.nz = 520.;
                    seg.b = [150., 140., 200.];
                }
                if toned {
                    for (j, t) in x.tone.iter().enumerate() {
                        out.push((Seg { ms: ms / 3., f0: fall * t * turn[j], ..seg }, x.p, true));
                        f0 = fall * x.tone[j] * turn[j];
                    }
                } else if tail != 0. {
                    // half the vowel keeps its accent, the other half falls (or rises)
                    let mid: [f32; 3] = core::array::from_fn(|j| (a[j] + b[j]) / 2.);
                    out.push((Seg { f: [a, mid], ms: ms / 2., ..seg }, x.p, true));
                    out.push((Seg { f: [mid, b], ms: ms / 2., f0: tail, ..seg }, x.p, true));
                } else {
                    out.push((seg, x.p, true));
                }
            }
            _ if x.p == TAP => {
                // a tap, or a trill: three of them
                let v = lean(i);
                let one = Seg { f: [[370., (v[1] + 1400.) / 2., 2050.]; 2], b: [110., 150., 200.], av: 0.3, ms: squeeze(22., 20., 18.), f0, ..blank };
                let open = Seg { f: [[450., (v[1] + 1400.) / 2., 2300.]; 2], av: 0.75, ms: squeeze(20., 18., 16.), f0, ..blank };
                let taps = if x.len > 1.2 { 3 } else { 1 };
                for t in 0..taps {
                    out.push((one, x.p, true));
                    if t + 1 < taps || !next.is_some_and(|c| !c.start && kind(c.p) == K::Vowel) {
                        out.push((open, x.p, true));
                    }
                }
            }
            K::Sonorant | K::Nasal | K::Fric => {
                let (mut f, av, af, band, d, min) = consonant(x.p);
                if x.p == L && x.stop == Stop::English && !next.is_some_and(|c| !c.start && kind(c.p) == K::Vowel) {
                    f = [440., 830., 2650.]; // a dark l
                }
                if x.p == L && x.stop != Stop::English {
                    f = [350., 1450., 2750.]; // a clear one, everywhere
                }
                let mut s = if final_v { 1.25 } else if x.start { 1.0 } else { 0.85 };
                // in a cluster
                if next.is_some_and(|c| !c.start && kind(c.p) != K::Vowel) || (!x.start && i > 0 && kind(ph[i - 1].p) != K::Vowel) {
                    s *= 0.8;
                }
                let ms = squeeze((d * s).max(min * 0.8) * x.len, min * 0.8, if k == K::Fric { 45. } else { 30. });
                let nz = match x.p {
                    M => 900.,
                    N => 1500.,
                    NY => 2000.,
                    NG => 2600.,
                    _ => NZ0,
                };
                let b = if k == K::Nasal { [80., 220., 260.] } else if k == K::Fric { [160., 160., 220.] } else { [70., 100., 140.] };
                let av = if final_v && k == K::Fric { av * 0.6 } else { av };
                out.push((Seg { f: [f; 2], b, av, af, nz, band, ms, f0: if tail != 0. { tail } else { f0 }, ..blank }, x.p, k == K::Sonorant));
            }
            K::H => {
                let v = lean(i);
                let ms = squeeze(65., 45., 35.);
                let between = i > 0 && is_v(i - 1) && !x.start;
                out.push((Seg { f: [v; 2], b: [250., 160., 220.], av: if between { 0.3 } else { 0. }, ah: if x.p == X { 0.6 } else { 0.5 }, af: if x.p == X { 0.16 } else { 0. }, band: [(v[1].max(1000.), 350., 1.), (v[2] + 900., 1500., 0.2)], ms: if x.p == X { ms * 1.3 } else { ms }, f0, ..blank }, x.p, true));
            }
            K::Stop | K::Affricate => {
                let v = lean(i);
                let vo = voiced(x.p);
                let after_s = i > 0 && !x.start && ph[i - 1].p == S;
                let to_v = next.is_some_and(|c| !c.start && matches!(kind(c.p), K::Vowel | K::Sonorant));
                let from_v = i > 0 && matches!(kind(ph[i - 1].p), K::Vowel | K::Sonorant | K::Nasal);
                // t and d between vowels, the second one weak: a tap
                if x.stop == Stop::English && matches!(x.p, T | D) && !x.start && i > 0 && is_v(i - 1) && is_v(i + 1) && ph[i + 1].stress == 0 && !ph[i + 1].start && slow < 1.2 {
                    let t = if x.p == T { 0.12 } else { 0.06 };
                    out.push((Seg { f: [[260., 1750., 2650.]; 2], b: [100., 150., 200.], av: 0.22, af: t, band: burst(T, &v).0, ms: squeeze(30., 26., 24.), f0, ..blank }, x.p, false));
                    continue;
                }
                let mut close: f32 = match x.p {
                    P | B => 68.,
                    T | D => 55.,
                    CH | JH | TS | DZ | TC | TR => 50.,
                    _ => 58.,
                };
                if i == 0 {
                    close = if vo { 35. } else { 5. };
                } else if !x.start && !from_v {
                    close *= 0.7;
                }
                if vo {
                    close *= 0.9;
                }
                let close = squeeze(close * x.len, close, 32f32.min(close));
                let quiet = Seg { f: [[220., 1500., 2500.]; 2], f0: if tail != 0. { tail } else { f0 }, ..blank };
                out.push((Seg { av: if vo { 0.35 } else { 0. }, bar: true, ms: close, ..quiet }, x.p, false));
                if k == K::Affricate {
                    let (f, _, _, band, _, _) = consonant(match x.p {
                        TS | DZ => S,
                        TC => SJ,
                        TR => SR,
                        _ => SH,
                    });
                    let hiss = if vo { 50. } else if x.stop == Stop::Plain { 48. } else { 75. };
                    let ms = squeeze(hiss, 40f32.min(hiss), if vo { 32. } else { 45f32.min(hiss) });
                    out.push((Seg { f: [f; 2], av: if vo { 0.3 } else { 0. }, af: if vo { 0.38 } else { 0.55 }, band, ms, ..quiet }, x.p, false));
                    if x.stop == Stop::Breath {
                        let ms = squeeze(45., 40., 24.);
                        out.push((Seg { f: [v; 2], b: [280., 150., 200.], ah: 0.45, ms, ..quiet }, x.p, to_v));
                    }
                    continue;
                }
                // two stops in a row: only the last is released
                if x.stop == Stop::Held || next.is_some_and(|c| matches!(kind(c.p), K::Stop | K::Affricate) && !c.start) {
                    continue;
                }
                let (band, level, ms) = burst(x.p, &v);
                let weak = if to_v { 1.0 } else if lone(next) { 0.7 } else { 0.6 };
                out.push((Seg { f: [v; 2], av: if vo && to_v { 0.3 } else { 0. }, af: level * weak * if vo { 0.75 } else { 1. }, ah: if vo { 0. } else { 0.15 }, band, ms, ..quiet }, x.p, false));
                if !vo {
                    // aspiration
                    let strong = x.start || next.is_some_and(|c| c.stress != 0);
                    let vot = match (to_v, after_s) {
                        _ if x.stop == Stop::Plain => 9.,
                        _ if x.stop == Stop::Breath => 60.,
                        (_, true) => 6.,
                        (true, _) => (if x.p == P { 38. } else if x.p == T { 42. } else { 46. }) * if strong { 1.0 } else { 0.6 },
                        _ => 22.,
                    };
                    let ms = squeeze(vot, vot, vot.min(24.));
                    out.push((Seg { f: [v; 2], b: [280., 150., 200.], ah: if to_v { 0.45 } else { 0.18 }, ms, ..quiet }, x.p, to_v));
                }
            }
        }
    }
    // the formants at every boundary
    for i in 0..out.len() {
        let mid = |a: [f32; 3], b: [f32; 3]| core::array::from_fn::<f32, 3, _>(|j| (a[j] + b[j]) / 2.);
        let (cur, p, res) = out[i];
        if i == 0 {
            out[i].0.from = cur.f[0];
        }
        let Some(&(nx, np, nres)) = out.get(i + 1) else {
            out[i].0.to = cur.f[1];
            break;
        };
        let speed = (0.4 + 0.6 * slow).min(1.1);
        let (at, ta, tb) = match (res, nres) {
            (true, true) if cur.f[1] == nx.f[0] => (cur.f[1], 1., 1.),
            (true, true) => {
                let t = if matches!(kind(p), K::Sonorant) || matches!(kind(np), K::Sonorant) { 45. } else { 35. };
                (mid(cur.f[1], nx.f[0]), t, t)
            }
            (true, false) => {
                let (l, t) = locus(np, &cur.f[1]);
                (l, t, 15.)
            }
            (false, true) => {
                let (l, t) = locus(p, &nx.f[0]);
                (l, 15., t)
            }
            _ => (mid(cur.f[1], nx.f[0]), 10., 10.),
        };
        out[i].0.to = at;
        out[i].0.reach[1] = ta * speed;
        out[i + 1].0.from = at;
        out[i + 1].0.reach[0] = tb * speed;
    }
    out.into_iter().map(|s| s.0).collect()
}

/// a two-pole resonator with gain 1 at 0 Hz
#[derive(Clone, Copy, Default)]
struct Res {
    a: f32,
    b: f32,
    c: f32,
    y1: f32,
    y2: f32,
}
impl Res {
    fn set(&mut self, f: f32, bw: f32) {
        let r = libm::expf(-PI * bw / RATE as f32);
        self.c = -r * r;
        self.b = 2. * r * libm::cosf(2. * PI * f / RATE as f32);
        self.a = 1. - self.b - self.c;
    }
    #[inline(always)]
    fn run(&mut self, x: f32) -> f32 {
        let y = self.a * x + self.b * self.y1 + self.c * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
    /// the inverse filter (a zero pair)
    #[inline(always)]
    fn anti(&mut self, x: f32) -> f32 {
        let y = (x - self.b * self.y1 - self.c * self.y2) / self.a;
        self.y2 = self.y1;
        self.y1 = x;
        y
    }
    /// a band-pass whose peak is 1
    #[inline(always)]
    fn band(&mut self, x: f32) -> f32 {
        let w = x + self.b * self.y1 + self.c * self.y2;
        let y = (w - self.y2) * (1. + self.c) * 0.5;
        self.y2 = self.y1;
        self.y1 = w;
        y
    }
}

/// The running synthesizer: the filters keep their state from clause to clause.
pub struct Synth {
    segs: VecDeque<Seg>,
    at: f32, // ms into the first segment
    res: [Res; 8],
    np: Res,
    nz: Res,
    nzf: f32,
    fr: [Res; 2],
    phase: f32,
    f0: f32,
    base: f32,
    size: f32,
    av: f32,
    ah: f32,
    af: f32,
    tilt: f32,
    barred: f32,
    bar: f32,
    rng: u32,
    hp: (f32, f32),
}

impl Synth {
    /// `pitch` in Hz (110 a man, 190 a woman; the formants follow a little)
    pub fn new(pitch: f32) -> Synth {
        let mut s = Synth {
            segs: VecDeque::new(),
            at: 0.,
            res: [Res::default(); 8],
            np: Res::default(),
            nz: Res::default(),
            nzf: NZ0,
            fr: [Res::default(); 2],
            phase: 0.,
            f0: pitch,
            base: pitch,
            size: libm::powf(pitch / 115., 0.27).clamp(0.9, 1.25),
            av: 0.,
            ah: 0.,
            af: 0.,
            tilt: 0.,
            barred: 0.,
            bar: 0.,
            rng: 0x2545_f491,
            hp: (0., 0.),
        };
        for (r, (f, b)) in s.res[3..].iter_mut().zip([(3450., 250.), (4400., 300.), (5400., 600.), (6700., 900.), (8200., 1300.)]) {
            r.set(f * s.size.min(1.1), b);
        }
        s.np.set(NZ0, 100.);
        s.nz.set(NZ0, 100.);
        s
    }
    pub fn clause(&mut self, ph: &[Phone], end: End, slow: f32) {
        let mut segs = plan(ph, end, slow);
        if slow < 1. {
            // the shortest durations hold some of it back: ask for more until the clause is as fast as wanted
            let len = |s: &[Seg]| s.iter().map(|s| s.ms).sum::<f32>();
            let want = len(&plan(ph, end, 1.)) * slow;
            let mut ask = slow;
            for _ in 0..4 {
                ask *= want / len(&segs).max(1.);
                segs = plan(ph, end, ask);
            }
        }
        self.segs.extend(segs);
    }
    pub fn pause(&mut self, ms: f32) {
        let f = [500., 1500., 2500.];
        self.segs.push_back(Seg { f: [f; 2], b: [100., 120., 160.], av: 0., ah: 0., af: 0., nz: NZ0, band: [(1000., 1000., 0.); 2], ms, from: f, to: f, reach: [0.; 2], f0: 1., bar: false });
    }
    pub fn idle(&self) -> bool {
        self.segs.is_empty()
    }
    /// Append up to `frames` control frames (2.5 ms each) of sound.
    pub fn render(&mut self, frames: usize, out: &mut Vec<f32>) {
        for _ in 0..frames {
            while self.segs.front().is_some_and(|s| self.at >= s.ms) {
                self.at -= self.segs[0].ms;
                self.segs.pop_front();
            }
            let Some(s) = self.segs.front().copied() else {
                self.at = 0.;
                return;
            };
            self.frame(&s, out);
            self.at += FRAME as f32 * 1000. / RATE as f32;
        }
    }
    fn frame(&mut self, s: &Seg, out: &mut Vec<f32>) {
        let t = self.at;
        let u = (t / s.ms).clamp(0., 1.);
        // a diphthong rests, glides, rests
        let g = ((u - 0.2) / 0.65).clamp(0., 1.);
        let pull = |x: f32, reach: f32| if reach <= 0. { 0. } else { (1. - x / reach.min(s.ms)).max(0.) };
        let (pa, pb) = (pull(t, s.reach[0]), pull(s.ms - t, s.reach[1]));
        for j in 0..3 {
            let f = s.f[0][j] + (s.f[1][j] - s.f[0][j]) * g + (s.from[j] - s.f[0][j]) * pa + (s.to[j] - s.f[1][j]) * pb;
            self.res[j].set((f * self.size).clamp(180., 5000.), s.b[j]);
        }
        self.nzf += (s.nz - self.nzf) * if s.nz > self.nzf { 0.5 } else { 0.25 };
        if libm::fabsf(self.nzf - NZ0) < 2. {
            self.nzf = NZ0;
        }
        self.nz.set(self.nzf, if self.nzf == NZ0 { 100. } else { 100. + self.nzf * 0.1 });
        for (r, b) in self.fr.iter_mut().zip(&s.band) {
            r.set(b.0.min(10500.), b.1);
        }
        self.f0 += (self.base * s.f0 - self.f0) * 0.075;
        let silent = s.av == 0.;
        // a burst is sudden, a hiss swells
        let attack = if s.ms < 25. || s.af == 0. { 0.04 } else { 0.006 };
        for _ in 0..FRAME {
            // levels glide: voicing in 4 ms, noise in 1 to 7 ms
            self.av += (s.av - self.av) * if silent { 0.012 } else { 0.01 };
            self.ah += (s.ah - self.ah) * 0.015;
            self.af += (s.af - self.af) * attack;
            self.bar += (if s.bar { 1. } else { 0. } - self.bar) * 0.01;
            self.rng = self.rng.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = self.rng as i32 as f32 / 2147483648.;
            // the derivative of the glottal flow: t^2 - t^3 while open, 0 while closed
            self.phase += self.f0 / RATE as f32;
            if self.phase >= 1. {
                self.phase -= 1.;
            }
            let o = self.phase / 0.6;
            let pulse = if o < 1. { 2. * o - 3. * o * o } else { 0. };
            let last = self.tilt;
            self.tilt += (pulse - self.tilt) * 0.75;
            let voice = (self.tilt + 0.9 * (self.tilt - last)) * self.av;
            let breath = noise * (self.ah * if o < 1. || self.av < 0.1 { 1. } else { 0.5 } + 0.012 * self.av);
            let mut x = voice + breath * 0.55;
            x = self.nz.anti(self.np.run(x));
            for r in &mut self.res {
                x = r.run(x);
            }
            // the closure of b d g: only what the throat lets through
            self.barred += (x - self.barred) * 0.06;
            x += (self.barred * 1.5 - x) * self.bar;
            let n = noise * self.af;
            x += (self.fr[0].band(n) * s.band[0].2 + self.fr[1].band(n) * s.band[1].2) * 1.6;
            // no DC
            let y = x - self.hp.0 + 0.985 * self.hp.1;
            self.hp = (x, y);
            let y = y * 0.42;
            out.push(y / (1. + libm::fabsf(y) * 0.35));
        }
        // denormals would make the pauses the slow part
        if self.segs.len() <= 1 {
            for r in self.res.iter_mut().chain([&mut self.np, &mut self.nz]) {
                if libm::fabsf(r.y1) < 1e-15 {
                    (r.y1, r.y2) = (0., 0.);
                }
            }
        }
    }
}
