//! An instant voice for a screen reader: text -> words -> phonemes -> formant synthesis, 24 kHz mono, no model file.
//!
//! ```ignore
//! for chunk in quick::speak("Settings, button", &Opts { rate: 300.0, ..Opts::default() }) {
//!     play(&chunk); // 20 ms of f32 samples at quick::RATE; drop the iterator to fall silent at once
//! }
//! ```
//! Text is worked off a clause at a time as the iterator runs, so the first sound of a whole page comes as fast as that of a word.
mod g2p;
mod lang;
mod synth;

use alloc::{format, string::String, vec::Vec};
pub use lang::Lang;
use synth::{End, Phone, Stop, Synth};

/// Samples per second of what [`speak`] yields.
pub const RATE: u32 = synth::RATE as u32;

#[derive(Clone, Copy, Debug)]
pub struct Opts {
    /// words a minute, 80 - 450 (175 is ordinary speech)
    pub rate: f32,
    /// the voice in Hz, 60 - 350 (110 a man, 190 a woman; the size of the mouth follows). See [`Opts::voice`].
    pub pitch: f32,
    /// 0 - 1
    pub volume: f32,
    /// name every punctuation mark, for proofreading
    pub punctuation: bool,
    /// The language of what does not show its own: digits, Latin letters without a telling word, Chinese characters alone. `None`: as the
    /// text around it, else English. Other scripts are always read in their language.
    pub lang: Option<Lang>,
}
impl Opts {
    /// 0 a man's voice, 0.5 between, 1 a woman's
    pub fn voice(mut self, v: f32) -> Opts {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        self.pitch = 110.0 * libm::powf(210.0 / 110.0, v);
        self
    }
}
impl Default for Opts {
    fn default() -> Self {
        Opts { rate: 190.0, pitch: 115.0, volume: 1.0, punctuation: false, lang: None }
    }
}

/// Speak a text. Yields chunks of at most 20 ms until done.
pub fn speak(text: &str, o: &Opts) -> Speech {
    Speech::new(text, o)
}

/// Speak a letter, symbol or key by its name: "a", "?", " ", "enter", "shift", "pgup", "f5".
pub fn speak_key(key: &str, o: &Opts) -> Speech {
    let name = match key {
        " " => "space",
        "\n" | "\r" => "enter",
        "\t" => "tab",
        "\u{8}" => "backspace",
        "\u{1b}" => "escape",
        "\u{7f}" => "delete",
        k => k,
    };
    Speech::new(name, o)
}

/// What the voice makes of a text in a language other than English, in IPA, for tests and tuning.
pub fn ipa(l: Lang, text: &str) -> String {
    lang::ipa(l, text)
}

/// The phonemes of a text in ARPAbet, for tests and tuning ("," marks a pause).
pub fn phonemes(text: &str) -> String {
    let mut t = Tok::new(text, false, None);
    let mut out = String::new();
    while let Some((ph, _, _)) = t.clause() {
        for (i, p) in ph.iter().enumerate() {
            if p.start && i > 0 {
                out.push_str("| ");
            }
            out.push_str(g2p::name(p.p));
            if p.stress > 0 {
                out.push((b'0' + p.stress) as char);
            }
            out.push(' ');
        }
        out.push_str(", ");
    }
    out
}

/// The running voice: an iterator over chunks of at most 20 ms.
pub struct Speech {
    tok: Tok,
    syn: Synth,
    slow: f32,
    volume: f32,
}
impl Speech {
    fn new(text: &str, o: &Opts) -> Speech {
        let num = |v: f32, lo: f32, hi: f32, or: f32| if v.is_finite() { v.clamp(lo, hi) } else { or };
        Speech { tok: Tok::new(text, o.punctuation, o.lang), syn: Synth::new(num(o.pitch, 60.0, 350.0, 115.0)), slow: 175.0 / num(o.rate, 80.0, 450.0, 190.0), volume: num(o.volume, 0.0, 1.0, 1.0) }
    }
}
impl Iterator for Speech {
    type Item = Vec<f32>;
    fn next(&mut self) -> Option<Vec<f32>> {
        let mut out = Vec::with_capacity(RATE as usize / 50);
        while out.is_empty() {
            while self.syn.idle() {
                let (ph, end, pause) = self.tok.clause()?;
                if !ph.is_empty() {
                    self.syn.clause(&ph, end, self.slow);
                    self.syn.pause((pause * self.slow).max(25.0));
                }
            }
            self.syn.render(8, &mut out);
        }
        out.iter_mut().for_each(|v| *v *= self.volume);
        Some(out)
    }
}

// ── text to words ────────────────────────────────────────────────────────────

struct Tok {
    text: Vec<char>,
    at: usize,
    /// the text is a single character: say its name
    alone: bool,
    /// say all punctuation
    all: bool,
    out: Vec<Phone>,
    /// the language of Latin letters, of digits, and of Chinese characters
    latin: Lang,
    digit: Lang,
    han: Lang,
}

const LETTERS: [&str; 26] = [
    "EY1", "B IY1", "S IY1", "D IY1", "IY1", "EH1 F", "JH IY1", "EY1 CH", "AY1", "JH EY1", "K EY1", "EH1 L", "EH1 M", "EH1 N", "OW1", "P IY1", "K Y UW1", "AA1 R", "EH1 S", "T IY1", "Y UW1", "V IY1",
    "D AH1 B AH0 L Y UW0", "EH1 K S", "W AY1", "Z IY1",
];

/// little words that carry no accent
const WEAK: &[&str] = &[
    "a", "an", "the", "of", "to", "and", "in", "is", "for", "at", "or", "as", "by", "with", "it", "are", "was", "be", "from", "that", "this", "your", "you", "its", "has", "have", "will", "can", "he",
    "she", "we", "they", "but", "if",
];

/// short forms that are said in full
fn full(w: &str) -> Option<&'static str> {
    Some(match w {
        "ctrl" => "control",
        "esc" => "escape",
        "del" => "delete",
        "ins" => "insert",
        "pgup" => "page up",
        "pgdn" | "pgdown" => "page down",
        "prtsc" | "prtscr" => "print screen",
        "cmd" => "command",
        "txt" => "text",
        "dir" => "directory",
        "tmp" => "temp",
        "vs" => "versus",
        "mr" => "mister",
        "mrs" => "missus",
        "dr" => "doctor",
        "etc" => "et cetera",
        "btn" => "button",
        "img" => "image",
        "msg" => "message",
        "pwd" => "password",
        "src" => "source",
        "cfg" => "config",
        "ok" => "o k",
        "id" => "i d",
        "tv" => "t v",
        _ => return None,
    })
}

/// what follows a number: (one, several)
fn unit(w: &str) -> Option<(&'static str, &'static str)> {
    Some(match w {
        "b" => ("byte", "bytes"),
        "kb" | "kib" => ("kilobyte", "kilobytes"),
        "mb" | "mib" => ("megabyte", "megabytes"),
        "gb" | "gib" => ("gigabyte", "gigabytes"),
        "tb" | "tib" => ("terabyte", "terabytes"),
        "ms" => ("millisecond", "milliseconds"),
        "s" | "sec" | "secs" => ("second", "seconds"),
        "min" | "mins" => ("minute", "minutes"),
        "h" | "hr" | "hrs" => ("hour", "hours"),
        "hz" => ("hertz", "hertz"),
        "khz" => ("kilohertz", "kilohertz"),
        "mhz" => ("megahertz", "megahertz"),
        "ghz" => ("gigahertz", "gigahertz"),
        "px" => ("pixel", "pixels"),
        "pt" => ("point", "points"),
        "mm" => ("millimeter", "millimeters"),
        "cm" => ("centimeter", "centimeters"),
        "km" => ("kilometer", "kilometers"),
        "kg" => ("kilogram", "kilograms"),
        "db" => ("decibel", "decibels"),
        "fps" => ("frame per second", "frames per second"),
        "wpm" => ("word per minute", "words per minute"),
        "x" => ("times", "times"),
        _ => return None,
    })
}

/// short words in capitals that are words, not initials
const CAPS: &[&str] = &[
    "no", "on", "off", "new", "all", "the", "and", "yes", "for", "you", "add", "cut", "end", "tab", "alt", "up", "go", "in", "to", "not", "ram", "run", "set", "out", "log", "top", "my", "it", "is", "are",
    "app", "key", "now", "get", "use", "old", "big", "red", "map", "bar", "row", "box",
];
/// longer ones that are initials all the same
const INITIALS: &[&str] = &["uefi", "hdmi", "ieee", "ios", "gpu", "cpu", "usb", "ui", "url", "ssid", "api", "gui"];

/// the name of a symbol
fn symbol(c: char) -> Option<&'static str> {
    Some(match c {
        ' ' | '\u{a0}' => "space",
        '\n' | '\r' => "new line",
        '\t' => "tab",
        '.' => "dot",
        ',' => "comma",
        ';' => "semicolon",
        ':' => "colon",
        '!' => "exclamation mark",
        '?' => "question mark",
        '\'' | '\u{2018}' | '\u{2019}' => "apostrophe",
        '"' | '\u{201c}' | '\u{201d}' => "quote",
        '(' => "left paren",
        ')' => "right paren",
        '[' => "left bracket",
        ']' => "right bracket",
        '{' => "left brace",
        '}' => "right brace",
        '<' => "less than",
        '>' => "greater than",
        '/' => "slash",
        '\\' => "backslash",
        '|' => "vertical bar",
        '-' => "dash",
        '\u{2013}' | '\u{2014}' => "long dash",
        '_' => "underscore",
        '+' => "plus",
        '=' => "equals",
        '*' => "star",
        '&' => "ampersand",
        '%' => "percent",
        '$' => "dollar",
        '\u{20ac}' => "euro",
        '\u{a3}' => "pound",
        '\u{a5}' => "yen",
        '\u{e3f}' => "baht",
        '#' => "hash",
        '@' => "at sign",
        '^' => "caret",
        '~' => "tilde",
        '`' => "backtick",
        '\u{b0}' => "degrees",
        '\u{d7}' => "times",
        '\u{f7}' => "divided by",
        '\u{2026}' => "ellipsis",
        '\u{2022}' | '\u{b7}' => "bullet",
        '\u{2190}' => "left arrow",
        '\u{2191}' => "up arrow",
        '\u{2192}' => "right arrow",
        '\u{2193}' => "down arrow",
        '\u{2713}' | '\u{2714}' => "check mark",
        '\u{2715}' | '\u{2717}' | '\u{2718}' => "cross",
        '\u{2605}' | '\u{2606}' => "star",
        '\u{25b6}' => "play",
        '\u{a9}' => "copyright",
        '\u{ae}' => "registered",
        '\u{2122}' => "trademark",
        _ => return None,
    })
}

/// a Latin letter without its accent
fn fold(c: char) -> Option<&'static str> {
    Some(match c {
        'à'..='å' | 'À'..='Å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' | 'Æ' => "ae",
        'ç' | 'Ç' | 'ć' | 'č' | 'Č' => "c",
        'è'..='ë' | 'È'..='Ë' | 'ē' | 'ė' | 'ę' | 'ě' => "e",
        'ì'..='ï' | 'Ì'..='Ï' | 'ī' | 'ı' | 'İ' => "i",
        'ñ' | 'Ñ' | 'ń' | 'ň' => "n",
        'ò'..='ö' | 'ø' | 'Ò'..='Ö' | 'Ø' | 'ō' | 'ő' => "o",
        'œ' | 'Œ' => "oe",
        'ù'..='ü' | 'Ù'..='Ü' | 'ū' | 'ů' | 'ű' => "u",
        'ý' | 'ÿ' | 'Ý' => "y",
        'ß' => "ss",
        'ś' | 'š' | 'Š' | 'ş' | 'Ş' => "s",
        'ź' | 'ż' | 'ž' | 'Ž' => "z",
        'ł' | 'Ł' => "l",
        'ğ' => "g",
        'ř' => "r",
        'đ' | 'ð' => "d",
        'þ' => "th",
        _ => return None,
    })
}

/// what to call writing this voice cannot read
fn script(c: char) -> Option<&'static str> {
    Some(match c as u32 {
        0x370..=0x3ff => "greek text",
        0x400..=0x52f => "russian text",
        0x590..=0x5ff => "hebrew text",
        0x600..=0x6ff | 0x750..=0x77f => "arabic text",
        0x900..=0x97f => "hindi text",
        0xe00..=0xe7f => "thai text",
        0xe80..=0xeff => "lao text",
        0x1000..=0x109f => "burmese text",
        0x1780..=0x17ff => "khmer text",
        0x3040..=0x30ff => "japanese text",
        0x1100..=0x11ff | 0xac00..=0xd7af => "korean text",
        0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x3ffff => "chinese text",
        0x1f000..=0x1faff | 0x2600..=0x27bf => "emoji",
        _ if c.is_alphabetic() => "foreign text",
        _ => return None,
    })
}

const ONES: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
];
const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];

fn number(n: u64) -> String {
    if n < 20 {
        return ONES[n as usize].into();
    }
    let join = |a: String, rest: u64| if rest == 0 { a } else { format!("{a} {}", number(rest)) };
    if n < 100 {
        return join(TENS[n as usize / 10].into(), n % 10);
    }
    let (size, name) = [(1_000_000_000_000, "trillion"), (1_000_000_000, "billion"), (1_000_000, "million"), (1000, "thousand"), (100, "hundred")].into_iter().find(|s| n >= s.0).unwrap_or((100, "hundred"));
    join(format!("{} {name}", number(n / size)), n % size)
}

fn digits(d: &str) -> String {
    d.bytes().map(|b| ONES[(b - b'0') as usize % 20]).collect::<Vec<_>>().join(" ")
}

/// A whole number as written: "007" and very long ones digit by digit, "2026" as a year.
fn spoken(d: &str, year: bool) -> String {
    if (d.len() > 1 && d.starts_with('0')) || d.len() > 12 {
        return digits(d);
    }
    let n: u64 = d.parse().unwrap_or(0);
    if year && d.len() == 4 && ((1100..2000).contains(&n) || (2010..2100).contains(&n)) {
        return match n % 100 {
            0 => format!("{} hundred", number(n / 100)),
            r @ 1..=9 => format!("{} oh {}", number(n / 100), number(r)),
            r => format!("{} {}", number(n / 100), number(r)),
        };
    }
    number(n)
}

fn ordinal(n: u64) -> String {
    let s = number(n);
    let cut = s.rfind(' ').map_or(0, |i| i + 1);
    let last = &s[cut..];
    let l = match last {
        "one" => "first".into(),
        "two" => "second".into(),
        "three" => "third".into(),
        "five" => "fifth".into(),
        "eight" => "eighth".into(),
        "nine" => "ninth".into(),
        "twelve" => "twelfth".into(),
        x if x.ends_with('y') => format!("{}ieth", &x[..x.len() - 1]),
        x => format!("{x}th"),
    };
    format!("{}{l}", &s[..cut])
}

impl Tok {
    fn new(text: &str, all: bool, want: Option<Lang>) -> Tok {
        let latin = lang::guess_latin(text, want.filter(|l| l.latin()).unwrap_or(Lang::En));
        // Japanese is never long without kana
        let kana = text.chars().any(|c| lang::script(c) == Some(Lang::Ja));
        let han = if kana || want == Some(Lang::Ja) { Lang::Ja } else { Lang::Zh };
        let own = text.chars().find_map(lang::script).map(|l| if l == Lang::Zh { han } else { l });
        let words = text.chars().any(|c| c.is_ascii_alphabetic());
        let digit = own.unwrap_or(if words { latin } else { want.unwrap_or(latin) });
        Tok { text: text.chars().collect(), at: 0, alone: text.trim().chars().count() == 1, all, out: Vec::new(), latin, digit, han }
    }
    /// Text in another language, through IPA.
    fn foreign(&mut self, l: Lang, text: &str) {
        // Chinese 1-5, Thai 6-9 and 0
        const TONES: [[f32; 3]; 10] =
            [[0.86, 0.78, 1.18], [1.28, 1.28, 1.28], [0.98, 1.04, 1.34], [0.86, 0.72, 0.78], [1.42, 1.18, 0.78], [0.95, 0.93, 0.9], [1.02, 1.0, 0.97], [0.9, 0.82, 0.76], [1.24, 1.3, 0.88], [1.1, 1.18, 1.32]];
        for w in lang::ipa(l, text).split(' ').filter(|w| !w.is_empty()) {
            let accent = w.contains('ˈ') || matches!(l, Lang::Zh | Lang::Th | Lang::Ja | Lang::Ko);
            let (first, mut stress, mut tone) = (self.out.len(), 2, [0.0; 3]);
            for c in w.chars() {
                let n = self.out.len();
                let last = self.out.last_mut().filter(|_| n > first);
                match (c, last) {
                    ('ˈ', _) => stress = 1,
                    ('0'..='9', _) => tone = TONES[c as usize - '0' as usize],
                    ('˩', _) => tone = [0.93, 0.92, 0.94],
                    ('˥', _) => tone = [1.14, 1.17, 1.14],
                    ('˧', _) => tone = [1.06, 1.02, 0.99],
                    ('ˑ', Some(p)) => p.len = 0.62,
                    ('ʱ', Some(p)) => p.stop = Stop::English,
                    ('ː', Some(p)) => p.len = if synth::is_vowel(p.p) { 1.7 } else { 1.8 },
                    ('ʰ', Some(p)) => p.stop = Stop::Breath,
                    ('\u{31a}', Some(p)) => p.stop = Stop::Held,
                    ('ʲ', Some(_)) => {
                        // softness: a short y
                        self.out.push(Phone { len: 0.5, ..Phone::new(g2p::Y, 0, false, accent) });
                    }
                    _ => {
                        let Some(p) = synth::ipa(c) else { continue };
                        let mut x = Phone { stop: Stop::Plain, ..Phone::new(p, 0, n == first, accent) };
                        if c == 'r' {
                            x.len = 1.5;
                        }
                        if synth::is_vowel(p) {
                            (x.stress, x.tone) = (stress, tone);
                            (stress, tone) = (2, [0.0; 3]);
                        }
                        self.out.push(x);
                    }
                }
            }
        }
    }
    fn peek(&self, k: usize) -> char {
        self.text.get(self.at + k).copied().unwrap_or('\0')
    }
    fn push(&mut self, codes: &[u8], accent: bool) {
        for (i, c) in codes.iter().enumerate() {
            self.out.push(Phone::new(c & 63, c >> 6, i == 0, accent));
        }
    }
    fn letter(&mut self, c: u8) {
        if c.is_ascii_alphabetic() {
            self.push(&g2p::arpa(LETTERS[(c.to_ascii_lowercase() - b'a') as usize]), true);
        }
    }
    /// plain lower-case words, as the tables above give them
    fn say(&mut self, words: &str) {
        for w in words.split_whitespace() {
            match w.as_bytes() {
                [c] => self.letter(*c),
                b => self.push(&g2p::word(b), !WEAK.contains(&w)),
            }
        }
    }
    /// a run of letters as written
    fn letters(&mut self, run: &str) {
        let low = run.to_ascii_lowercase();
        let w = low.trim_matches('\'');
        let b = w.as_bytes();
        if let [c] = b {
            // "a file" against the letter
            if run == "a" && !self.alone {
                return self.push(&g2p::arpa("AH0"), false);
            }
            return self.letter(*c);
        }
        if let Some(k) = full(w) {
            return self.say(k);
        }
        let upper = |s: &str| s.bytes().all(|c| c.is_ascii_uppercase());
        // "PCs"
        if (3..=5).contains(&run.len()) && run.ends_with('s') && upper(&run[..run.len() - 1]) {
            b[..b.len() - 1].iter().for_each(|c| self.letter(*c));
            return self.out.push(Phone::new(g2p::Z, 0, false, true));
        }
        let vowel = b.iter().any(|c| b"aeiouy".contains(c));
        if !vowel || INITIALS.contains(&w) || (upper(run) && b.len() <= 3 && !CAPS.contains(&w)) {
            return b.iter().for_each(|c| self.letter(*c));
        }
        // "WiFi", "readFile": the whole word when it is listed, else its parts
        if g2p::lookup(b).is_none() {
            let r = run.as_bytes();
            if let Some(i) = (1..r.len()).find(|i| r[i - 1].is_ascii_lowercase() && r[*i].is_ascii_uppercase()) {
                self.letters(&run[..i]);
                return self.letters(&run[i..]);
            }
        }
        self.push(&g2p::word(b), !WEAK.contains(&w))
    }
    fn take_digits(&mut self) -> String {
        let mut d = String::new();
        loop {
            let c = self.peek(0);
            if c.is_ascii_digit() {
                d.push(c);
            } else if c != ',' || d.is_empty() || !(1..=3).all(|k| self.peek(k).is_ascii_digit()) || self.peek(4).is_ascii_digit() {
                return d;
            }
            self.at += 1;
        }
    }
    fn number(&mut self, money: Option<(&str, &str)>) {
        let before = self.at;
        let d = self.take_digits();
        let plain = self.at - before == d.len();
        let two = |t: &Tok, k: usize| t.peek(k).is_ascii_digit() && t.peek(k + 1).is_ascii_digit() && !t.peek(k + 2).is_ascii_digit();
        // 10:45
        if self.peek(0) == ':' && d.len() <= 2 && two(self, 1) {
            let m = self.peek(1) as u64 * 10 + self.peek(2) as u64 - 11 * '0' as u64;
            self.at += 3;
            let h = spoken(&d, false);
            let t = match m {
                0 if self.peek(0) != ':' => format!("{h} o'clock"),
                0..=9 => format!("{h} oh {}", number(m)),
                _ => format!("{h} {}", number(m)),
            };
            self.say(&t);
            if self.peek(0) == ':' && two(self, 1) {
                self.at += 1;
            }
            return;
        }
        // 3rd, 60Hz, 16 GB
        let gap = (self.peek(0) == ' ') as usize;
        let tail = |t: &Tok, gap: usize| -> String { t.text.iter().skip(t.at + gap).take(6).take_while(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_lowercase()).collect() };
        if matches!(tail(self, 0).as_str(), "st" | "nd" | "rd" | "th") && d.len() <= 12 {
            self.at += 2;
            return self.say(&ordinal(d.parse().unwrap_or(0)));
        }
        let frac = self.peek(0) == '.' && self.peek(1).is_ascii_digit();
        let has_unit = unit(&tail(self, gap)).is_some();
        let mut t = spoken(&d, plain && !frac && money.is_none() && !has_unit && self.peek(0) != '%');
        let (mut one, mut parts) = (d == "1", 0);
        while self.peek(0) == '.' && self.peek(1).is_ascii_digit() {
            self.at += 1;
            let f = self.take_digits();
            // the digits of "3.14", the numbers of "192.168.0.12"
            let more = parts > 0 || (self.peek(0) == '.' && self.peek(1).is_ascii_digit());
            t = format!("{t} {} {}", if more { "dot" } else { "point" }, if more { spoken(&f, false) } else { digits(&f) });
            one = false;
            parts += 1;
        }
        self.say(&t);
        if let Some(m) = money {
            return self.say(if one { m.0 } else { m.1 });
        }
        let gap = (self.peek(0) == ' ') as usize;
        let w = tail(self, gap);
        if let Some(u) = unit(&w).filter(|_| gap == 0 || w.len() > 1) {
            self.at += gap + w.len();
            self.say(if one { u.0 } else { u.1 });
        }
    }

    /// The next clause: phonemes, how it ends, the pause after it in ms. `None` at the end of the text.
    fn clause(&mut self) -> Option<(Vec<Phone>, End, f32)> {
        if self.at >= self.text.len() {
            return None;
        }
        if self.alone {
            let c = self.text.iter().copied().find(|c| !c.is_whitespace()).unwrap_or(' ');
            if !c.is_ascii_alphanumeric() && lang::script(c).is_none() {
                self.at = self.text.len();
                self.say(symbol(c).or_else(|| fold(c)).or_else(|| script(c)).unwrap_or("symbol"));
                return Some((core::mem::take(&mut self.out), End::Fall, 60.0));
            }
        }
        let mut end = None;
        let mut seen = ""; // the foreign script just named
        while self.at < self.text.len() && end.is_none() {
            let c = self.peek(0);
            // a long text without any punctuation still has to breathe
            if self.out.len() > 120 && c == ' ' || self.out.len() > 600 {
                end = Some((End::Hold, 60.0));
                break;
            }
            // another script: the whole run of it
            if let Some(l) = lang::script(c) {
                let of = |c: char| lang::script(c).map(|l| if l == Lang::Zh { self.han } else { l });
                let l = if l == Lang::Zh { self.han } else { l };
                let mut run = String::new();
                while run.len() < 400 {
                    let c = self.text.get(self.at + run.chars().count()).copied().unwrap_or('\0');
                    // (Thai digits are read as digits; words of Russian and Korean keep their spaces)
                    if of(c) != Some(l) && !(c == ' ' && matches!(l, Lang::Ru | Lang::Ko) && !run.ends_with(' ')) || ('๐'..='๙').contains(&c) {
                        break;
                    }
                    run.push(c);
                }
                if run.is_empty() {
                    // Thai digits
                    let d: String = self.text[self.at..].iter().map_while(|c| (*c as u32).checked_sub('๐' as u32).filter(|d| *d < 10).map(|d| (b'0' + d as u8) as char)).collect();
                    self.at += d.len().max(1);
                    self.foreign(l, &lang::number(l, &d));
                } else {
                    self.at += run.chars().count();
                    self.foreign(l, &run);
                }
                seen = "";
                continue;
            }
            if self.latin != Lang::En && !self.alone && (c.is_ascii_alphabetic() || fold(c).is_some()) {
                let mut run = String::new();
                while run.len() < 60 {
                    let c = self.peek(0);
                    let joins = matches!(c, '\'' | '\u{2019}') && self.peek(1).is_alphabetic();
                    if !(c.is_ascii_alphabetic() || fold(c).is_some() || joins) {
                        break;
                    }
                    run.push(c);
                    self.at += 1;
                }
                // initials are spelled, names of keys stay English
                let initials = run.len() <= 4 && run.len() > 1 && run.bytes().all(|b| b.is_ascii_uppercase());
                if initials || full(&run.to_ascii_lowercase()).is_some() && run.len() > 2 {
                    self.letters(&run);
                } else {
                    self.foreign(self.latin, &run);
                }
                seen = "";
                continue;
            }
            if self.digit != Lang::En && !self.all && (c.is_ascii_digit()) {
                let l = self.digit;
                let d = self.take_digits();
                let mut parts = alloc::vec![lang::number(l, &d)];
                while matches!(self.peek(0), '.' | ':' | ',') && self.peek(1).is_ascii_digit() {
                    let c = self.peek(0);
                    self.at += 1;
                    parts.push(lang::sign(l, if c == ':' { ':' } else { '.' }).into());
                    let d = self.take_digits();
                    if c != ':' || d.trim_start_matches('0') != "" {
                        parts.push(lang::number(l, if c == ':' { d.trim_start_matches('0') } else { &d }));
                    }
                }
                if self.peek(0) == '%' {
                    self.at += 1;
                    let s = lang::sign(l, '%').into();
                    // Chinese puts it first
                    let i = if l == Lang::Zh { 0 } else { parts.len() };
                    parts.insert(i, s);
                }
                for p in parts {
                    for w in p.split(' ') {
                        self.foreign(l, w);
                    }
                }
                seen = "";
                continue;
            }
            if c.is_ascii_alphabetic() || fold(c).is_some() {
                let mut run = String::new();
                // (a "word" of a thousand letters is cut)
                while run.len() < 40 {
                    let c = self.peek(0);
                    if c.is_ascii_alphabetic() {
                        run.push(c);
                    } else if let Some(f) = fold(c) {
                        run.push_str(f);
                    } else if matches!(c, '\'' | '\u{2019}') && self.peek(1).is_ascii_alphabetic() {
                        run.push('\'');
                    } else {
                        break;
                    }
                    self.at += 1;
                }
                if run.eq_ignore_ascii_case("wi") && self.text[self.at..].iter().take(3).map(|c| c.to_ascii_lowercase()).eq(['-', 'f', 'i']) {
                    self.at += 3;
                    run = "wifi".into();
                }
                self.letters(&run);
                seen = "";
                continue;
            }
            if c.is_ascii_digit() {
                self.number(None);
                seen = "";
                continue;
            }
            let next = self.peek(1);
            let prev = if self.at > 0 { self.text[self.at - 1] } else { ' ' };
            let edge = next == '\0' || next.is_whitespace() || matches!(next, '"' | '\'' | ')' | '\u{201d}' | '\u{2019}' | '.' | '!' | '?');
            self.at += 1;
            if self.all && !c.is_whitespace() {
                self.say(symbol(c).unwrap_or(""));
            }
            match c {
                '.' if edge => end = Some((End::Fall, 220.0)),
                '!' | '\u{ff01}' | '\u{3002}' => end = Some((End::Fall, 220.0)),
                '?' | '\u{ff1f}' => end = Some((End::Rise, 220.0)),
                ',' | ';' | '\u{2014}' | '\u{2013}' | '\u{ff0c}' | '\u{3001}' => end = Some((End::Hold, 110.0)),
                ':' if edge => end = Some((End::Hold, 130.0)),
                '(' | ')' | '[' | ']' | '{' | '}' | '|' => end = Some((End::Hold, 70.0)),
                '\n' => end = Some((End::Fall, 160.0)),
                '\u{2026}' => end = Some((End::Hold, 220.0)),
                _ if self.all && symbol(c).is_some() => {}
                '-' if next.is_ascii_digit() && !prev.is_alphanumeric() => self.say("minus"),
                '-' if prev == ' ' && next == ' ' => end = Some((End::Hold, 90.0)),
                '.' if next.is_ascii_digit() && !prev.is_alphanumeric() => self.say("point"),
                '.' if next.is_alphanumeric() => self.say("dot"),
                '$' | '\u{20ac}' | '\u{a3}' | '\u{a5}' | '\u{e3f}' if next.is_ascii_digit() => self.number(Some(match c {
                    '$' => ("dollar", "dollars"),
                    '\u{20ac}' => ("euro", "euros"),
                    '\u{a3}' => ("pound", "pounds"),
                    '\u{a5}' => ("yen", "yen"),
                    _ => ("baht", "baht"),
                })),
                // Ctrl+C is "control C"; C++ and 2+2 have their plus
                '+' if prev.is_alphabetic() && next.is_alphanumeric() => {}
                '&' => self.say("and"),
                '@' => self.say("at"),
                '/' if prev == ' ' && next == ' ' => {}
                '%' | '+' | '=' | '/' | '\\' | '#' | '*' | '<' | '>' | '^' | '~' | '$' | '\u{20ac}' | '\u{a3}' | '\u{a5}' | '\u{e3f}' | '\u{b0}' | '\u{d7}' | '\u{f7}' | '\u{2190}'..='\u{2193}' | '\u{2713}' | '\u{2714}' | '\u{a9}' | '\u{ae}' | '\u{2122}' => {
                    // a row of them ("=====") once
                    if prev != c || c == '+' {
                        self.say(symbol(c).unwrap_or(""));
                    }
                }
                _ if c.is_whitespace() || symbol(c).is_some() => {}
                // other writing: its name, once
                _ => {
                    if let Some(mut s) = script(c) {
                        // kana and Chinese characters together are Japanese
                        if s == "chinese text" && (seen == "japanese text" || self.text[self.at..].iter().take(60).take_while(|c| script(**c).is_some()).any(|c| ('\u{3040}'..='\u{30ff}').contains(c))) {
                            s = "japanese text";
                        }
                        if s != seen {
                            self.say(s);
                            seen = s;
                        }
                    }
                }
            }
        }
        // the rest of "..." and the space after a comma belong to the pause
        while end.is_some() && (self.peek(0) == ' ' || !self.all && matches!(self.peek(0), '!' | '?') || !self.all && self.peek(0) == '.' && !self.peek(1).is_alphanumeric()) {
            self.at += 1;
        }
        let (e, p) = end.unwrap_or((End::Fall, 80.0));
        Some((core::mem::take(&mut self.out), e, p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbers() {
        assert_eq!(number(1_234_567), "one million two hundred thirty four thousand five hundred sixty seven");
        assert_eq!(number(100), "one hundred");
        assert_eq!(spoken("2026", true), "twenty twenty six");
        assert_eq!(spoken("1905", true), "nineteen oh five");
        assert_eq!(spoken("007", false), "zero zero seven");
        assert_eq!(ordinal(21), "twenty first");
        assert_eq!(ordinal(30), "thirtieth");
    }
    #[test]
    fn readings() {
        // written one way and the other: the same sounds
        for (a, b) in [
            ("Battery 50%", "battery fifty percent"),
            ("16GB", "sixteen gigabytes"),
            ("1 GB", "one gigabyte"),
            ("Ctrl+Shift+A", "control shift A"),
            ("$5", "five dollars"),
            ("kernel8.img", "kernel eight dot image"),
            ("USB", "U S B"),
            ("10:05", "ten oh five"),
            ("3.14", "three point one four"),
            ("10.0.0.12", "ten dot zero dot zero dot twelve"),
            ("3rd", "third"),
            ("1,000", "one thousand"),
            ("-5", "minus five"),
            ("C++", "C plus plus"),
            ("caf\u{e9}", "cafe"),
            ("\u{5d0}\u{5d1}", "hebrew text"),
            ("?", "question mark"),
            (" . ", "dot"),
            ("SAVE", "save"),
            ("ssh", "S S H"),
            ("\u{1f600}", "emoji"),
            ("\u{2fff}", "symbol"),
            ("WiFi", "wifi"),
            ("Wi-Fi", "wifi"),
        ] {
            assert_eq!(phonemes(a), phonemes(b), "{a}");
        }
        assert_eq!(phonemes("a"), "EY1 , ");
        assert!(phonemes("a file").starts_with("AH "));
        assert_eq!(phonemes(""), "");
    }
    #[test]
    fn sound() {
        for rate in [80.0, 175.0, 400.0, f32::NAN] {
            let o = Opts { rate, ..Opts::default() };
            for t in [
                "Settings, button", "", "   ", "?!...", "'", "''a''", "\u{0}\u{1}", "\u{e44}\u{e17}\u{e22} abc \u{6f22}", "999999999999999999999999", "1.2.3.4.5:6:7,8", "str zh pf tk", "\u{e9}", "1:02:03", "12th 0th",
            ] {
                for all in [false, true] {
                    let s: Vec<f32> = speak(t, &Opts { punctuation: all, ..o }).flatten().collect();
                    assert!(s.iter().all(|v| v.is_finite() && libm::fabsf(*v) <= 1.5), "{t}");
                }
            }
        }
        let len = |rate| speak("The quick brown fox jumps over the lazy dog", &Opts { rate, ..Opts::default() }).flatten().count() as f32 / RATE as f32;
        let (a, b) = (9.0 * 60.0 / len(175.0), 9.0 * 60.0 / len(400.0));
        assert!((140.0..230.0).contains(&a) && (330.0..480.0).contains(&b), "{a} {b} words a minute");
        for k in ["enter", " ", "x", "\u{1b}", "f5", "%"] {
            assert!(speak_key(k, &Opts::default()).flatten().any(|v| v > 0.1), "{k}");
        }
    }
}
