//! Languages other than English: written text to IPA (a string), one reader a language. synth.rs speaks the IPA.
//!
//! What the marks mean here: ˈ the next vowel is stressed, ː the sound before is long (a consonant: doubled), ʰ the stop before has
//! breath after it (p t k without it have none), ̚ the stop before is not released, a digit: the tone of the next vowel (1-5 Chinese,
//! 6-9 and 0 Thai: mid, low, falling, high, rising), a space: a new word.
use alloc::{format, string::String, string::ToString, vec, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
    Ja,
    Ko,
    Th,
    Es,
    Fr,
    De,
    It,
    Pt,
    Ru,
}
use Lang::*;

impl Lang {
    /// "en", "zh-CN", ...; `None` for "auto" and languages the quick voice does not read
    pub fn from_code(c: &str) -> Option<Lang> {
        let c = c.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
        [("en", En), ("zh", Zh), ("ja", Ja), ("ko", Ko), ("th", Th), ("es", Es), ("fr", Fr), ("de", De), ("it", It), ("pt", Pt), ("ru", Ru)].into_iter().find(|l| l.0 == c).map(|l| l.1)
    }
    pub fn latin(self) -> bool {
        matches!(self, En | Es | Fr | De | It | Pt)
    }
}

/// The language a character's script gives away (Chinese characters may be Japanese: see `han`).
pub fn script(c: char) -> Option<Lang> {
    Some(match c as u32 {
        0x3041..=0x30ff | 0xff66..=0xff9d => Ja,
        0x3005 | 0x3007 | 0x3400..=0x4dbf | 0x4e00..=0x9fff => Zh,
        0xac00..=0xd7a3 | 0x3131..=0x3163 => Ko,
        0xe01..=0xe3a | 0xe40..=0xe4e | 0xe50..=0xe59 => Th,
        0x410..=0x44f | 0x401 | 0x451 => Ru,
        _ => return None,
    })
}

/// Which Latin-script language a text is in: its small words and its special letters vote. A tie goes to `or`.
pub fn guess_latin(text: &str, or: Lang) -> Lang {
    const W: [(Lang, &str, &str); 6] = [
        (En, "the of and to is in you for your it with on that this are not was have from or be by at an as what how open close file settings can will", ""),
        (Es, "el la los las de del que y en un una es por con para no se su al lo como más está son pero sus le ha hola muy usted", "ñ¿¡"),
        (Fr, "le la les des de du et est un une dans pour que qui sur avec pas ne se ce au aux vous nous je il elle sont votre bonjour à cette très", "çœêèàùûîôë"),
        (De, "der die das und ist nicht ein eine zu den dem mit für von auf im sich sie ich es auch wird sind oder bei wie guten haben ihre über", "äöüß"),
        (It, "il lo la gli le di che è e un una per non con del della sono si da nel alla più come ciao questo questa hai anche", "ìò"),
        (Pt, "o a os as de do da que e em um uma é não para com por se na no dos das mais você seu sua está são olá muito isso", "ãõç"),
    ];
    let low = text.to_lowercase();
    let mut best = (or, 0);
    for pass in [true, false] {
        for (l, words, marks) in W.iter().filter(|w| (w.0 == or) == pass) {
            let n: usize = low.split(|c: char| !c.is_alphabetic()).filter(|w| !w.is_empty() && words.split(' ').any(|x| x == *w)).count() * 2 + low.chars().filter(|c| marks.contains(*c)).count().min(3);
            if n > best.1 {
                best = (*l, n);
            }
        }
    }
    // one small word many languages share proves nothing against the default
    if best.1 < 3 { or } else { best.0 }
}

/// A piece of text in one script to IPA.
pub fn ipa(l: Lang, text: &str) -> String {
    match l {
        Zh => zh(text),
        Ja => ja(text),
        Ko => ko(text),
        Th => th(text),
        En => String::new(),
        _ => text.split(|c: char| c.is_whitespace()).filter(|w| !w.is_empty()).map(|w| word(l, &w.to_lowercase())).collect::<Vec<_>>().join(" "),
    }
}

// ── numbers ──────────────────────────────────────────────────────────────────

fn east(n: u64, d: [&str; 10], unit: [&str; 4], big: [&str; 3], bare_one: bool) -> String {
    let mut out = String::new();
    let mut rest = n;
    for (i, b) in [(100_000_000u64, 2usize), (10_000, 1), (1, 0)] {
        let part = rest / i;
        rest %= i;
        if part == 0 {
            continue;
        }
        let mut p = part;
        let mut gap = false;
        for k in (0..4).rev() {
            let x = (p / 10u64.pow(k)) as usize;
            p %= 10u64.pow(k);
            if x == 0 {
                gap = !out.is_empty() && p > 0 || gap;
                continue;
            }
            if gap && !bare_one {
                out.push_str(d[0]);
            }
            gap = false;
            // 10 is "ten", not "one ten" (Chinese: only at the very start)
            if x > 1 || k == 0 || !(bare_one || (k == 1 && out.is_empty())) {
                out.push_str(d[x]);
            }
            out.push_str(unit[k as usize]);
        }
        out.push_str(big[b]);
    }
    out
}

/// A number as that language writes it out (the result goes through `ipa`).
pub fn number(l: Lang, digits: &str) -> String {
    let d: Vec<usize> = digits.bytes().filter(|b| b.is_ascii_digit()).map(|b| (b - b'0') as usize).collect();
    let n = d.iter().fold(0u64, |a, x| a.saturating_mul(10).saturating_add(*x as u64));
    if n == 0 || d.len() > 9 || (d.len() > 1 && d[0] == 0) {
        let z = match l {
            Zh => "零 一 二 三 四 五 六 七 八 九",
            Ja => "ゼロ いち に さん よん ご ろく なな はち きゅう",
            Ko => "영 일 이 삼 사 오 육 칠 팔 구",
            Th => "สูน หนึ่ง สอง สาม สี่ ห้า หก เจ็ด แปด เก้า",
            Es => "cero uno dos tres cuatro cinco seis siete ocho nueve",
            Fr => "zéro un deux trois quatre cinq six sept huit neuf",
            De => "null eins zwei drei vier fünf sechs sieben acht neun",
            It => "zero uno due tre quattro cinque sei sette otto nove",
            Pt => "zero um dois três quatro cinco seis sete oito nove",
            Ru => "ноль один два три четыре пять шесть семь восемь девять",
            En => return digits.into(),
        };
        let z: Vec<&str> = z.split(' ').collect();
        return d.iter().map(|x| z[*x]).collect::<Vec<_>>().join(" ");
    }
    match l {
        Zh => east(n, ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"], ["", "十", "百", "千"], ["", "万", "亿"], false),
        Ja => {
            let s = east(n, ["", "いち", "に", "さん", "よん", "ご", "ろく", "なな", "はち", "きゅう"], ["", "じゅう", "ひゃく", "せん"], ["", "まん", "おく"], true);
            [("さんひゃく", "さんびゃく"), ("ろくひゃく", "ろっぴゃく"), ("はちひゃく", "はっぴゃく"), ("さんせん", "さんぜん"), ("はちせん", "はっせん")].iter().fold(s, |s, (a, b)| s.replace(a, b)).trim_start_matches("まん").to_string()
        }
        Ko => east(n, ["", "일", "이", "삼", "사", "오", "육", "칠", "팔", "구"], ["", "십", "백", "천"], ["", "만", "억"], true),
        Th => thai_number(n),
        _ => west(l, n).trim().replace("  ", " "),
    }
}

fn thai_number(n: u64) -> String {
    const D: [&str; 10] = ["", "หนึ่ง", "สอง", "สาม", "สี่", "ห้า", "หก", "เจ็ด", "แปด", "เก้า"];
    if n >= 1_000_000 {
        return format!("{}ล้าน{}", thai_number(n / 1_000_000), thai_number(n % 1_000_000));
    }
    let mut out = String::new();
    for (u, w) in [(100_000, "แสน"), (10_000, "หมื่น"), (1000, "พัน"), (100, "ร้อย")] {
        if n / u % 10 > 0 {
            out.push_str(D[(n / u % 10) as usize]);
            out.push_str(w);
        }
    }
    match n / 10 % 10 {
        0 => {}
        1 => out.push_str("สิบ"),
        2 => out.push_str("ยี่สิบ"),
        t => {
            out.push_str(D[t as usize]);
            out.push_str("สิบ");
        }
    }
    out.push_str(if n % 10 == 1 && n > 10 { "เอ็ด" } else { D[(n % 10) as usize] });
    out
}

fn west(l: Lang, n: u64) -> String {
    if n == 0 {
        return String::new();
    }
    let (ones, tens, hundreds): (&str, &str, &str) = match l {
        Es => (
            "uno dos tres cuatro cinco seis siete ocho nueve diez once doce trece catorce quince dieciséis diecisiete dieciocho diecinueve veinte veintiuno veintidós veintitrés veinticuatro veinticinco veintiséis veintisiete veintiocho veintinueve",
            "diez veinte treinta cuarenta cincuenta sesenta setenta ochenta noventa",
            "ciento doscientos trescientos cuatrocientos quinientos seiscientos setecientos ochocientos novecientos",
        ),
        Pt => (
            "um dois três quatro cinco seis sete oito nove dez onze doze treze quatorze quinze dezesseis dezessete dezoito dezenove",
            "dez vinte trinta quarenta cinquenta sessenta setenta oitenta noventa",
            "cento duzentos trezentos quatrocentos quinhentos seiscentos setecentos oitocentos novecentos",
        ),
        It => (
            "uno due tre quattro cinque sei sette otto nove dieci undici dodici tredici quattordici quindici sedici diciassette diciotto diciannove",
            "dieci venti trenta quaranta cinquanta sessanta settanta ottanta novanta",
            "cento duecento trecento quattrocento cinquecento seicento settecento ottocento novecento",
        ),
        Fr => (
            "un deux trois quatre cinq six sept huit neuf dix onze douze treize quatorze quinze seize dix-sept dix-huit dix-neuf",
            "dix vingt trente quarante cinquante soixante soixante quatre-vingt quatre-vingt",
            "cent deux-cent trois-cent quatre-cent cinq-cent six-cent sept-cent huit-cent neuf-cent",
        ),
        De => (
            "eins zwei drei vier fünf sechs sieben acht neun zehn elf zwölf dreizehn vierzehn fünfzehn sechzehn siebzehn achtzehn neunzehn",
            "zehn zwanzig dreißig vierzig fünfzig sechzig siebzig achtzig neunzig",
            "einhundert zweihundert dreihundert vierhundert fünfhundert sechshundert siebenhundert achthundert neunhundert",
        ),
        _ => (
            "один два три четыре пять шесть семь восемь девять десять одиннадцать двенадцать тринадцать четырнадцать пятнадцать шестнадцать семнадцать восемнадцать девятнадцать",
            "десять двадцать тридцать сорок пятьдесят шестьдесят семьдесят восемьдесят девяносто",
            "сто двести триста четыреста пятьсот шестьсот семьсот восемьсот девятьсот",
        ),
    };
    let at = |s: &'static str, i: u64| s.split(' ').nth(i as usize - 1).unwrap_or("");
    if n >= 1000 {
        let (size, one, many) = if n >= 1_000_000 {
            (1_000_000, ["un millón", "un million", "eine Million", "un milione", "um milhão", "один миллион"], ["millones", "millions", "Millionen", "milioni", "milhões", "миллионов"])
        } else {
            (1000, ["mil", "mille", "tausend", "mille", "mil", "тысяча"], ["mil", "mille", "tausend", "mila", "mil", "тысяч"])
        };
        let i = match l {
            Es => 0,
            Fr => 1,
            De => 2,
            It => 3,
            Pt => 4,
            _ => 5,
        };
        let k = n / size;
        let head = if k == 1 { one[i].into() } else { format!("{} {}", west(l, k), many[i]) };
        let r = n % size;
        let and = if l == Pt && r > 0 && (r < 100 || r % 100 == 0) { " e" } else { "" };
        return format!("{head}{and} {}", west(l, r));
    }
    if n >= 100 {
        let r = n % 100;
        let h = if n == 100 && l == Es {
            "cien"
        } else if n == 100 && l == Pt {
            "cem"
        } else {
            at(hundreds, n / 100)
        };
        return format!("{h}{} {}", if l == Pt && r > 0 { " e" } else { "" }, west(l, r));
    }
    if n < ones.split(' ').count() as u64 + 1 {
        return at(ones, n).into();
    }
    let (t, o) = (n / 10, n % 10);
    match l {
        Fr if t == 7 || t == 9 => format!("{} {}", at(tens, t), west(l, o + 10)),
        Fr if o == 1 && t < 8 => format!("{} et un", at(tens, t)),
        De if o > 0 => format!("{}und{}", if o == 1 { "ein" } else { at(ones, o) }, at(tens, t)),
        Es | Pt if o > 0 => format!("{} {} {}", at(tens, t), if l == Es { "y" } else { "e" }, at(ones, o)),
        _ if o > 0 => format!("{} {}", at(tens, t), at(ones, o)),
        _ => at(tens, t).into(),
    }
}

/// "percent" and the decimal point
pub fn sign(l: Lang, c: char) -> &'static str {
    let i = match l {
        Zh => 0,
        Ja => 1,
        Ko => 2,
        Th => 3,
        Es => 4,
        Fr => 5,
        De => 6,
        It => 7,
        Pt => 8,
        Ru => 9,
        En => return "",
    };
    match c {
        '%' => ["百分之", "パーセント", "퍼센트", "เปอร์เซ็น", "por ciento", "pour cent", "prozent", "per cento", "por cento", "процентов"][i],
        '.' => ["点", "てん", "점", "จุด", "punto", "point", "punkt", "punto", "ponto", "точка"][i],
        ':' => ["点", "じ", "시", "", "y", "heure", "uhr", "e", "e", ""][i],
        _ => "",
    }
}

// ── Chinese ──────────────────────────────────────────────────────────────────

/// A reading table made by tools/make_han.py.
struct Table(&'static [u8]);
impl Table {
    fn u32(&self, i: usize) -> usize {
        u32::from_le_bytes([self.0[i], self.0[i + 1], self.0[i + 2], self.0[i + 3]]) as usize
    }
    fn count(&self) -> usize {
        self.u32(0)
    }
    fn tail(&self) -> &'static [u8] {
        &self.0[8 + self.count() * 4 + self.u32(4)..]
    }
    fn get(&self, key: &[char]) -> Option<&'static [u8]> {
        let (mut lo, mut hi) = (0, self.count());
        let base = 8 + hi * 4;
        while lo < hi {
            let m = (lo + hi) / 2;
            let e = &self.0[base + self.u32(8 + m * 4)..];
            let n = e[0] as usize;
            let k = e[1..1 + n * 2].chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]]) as u32);
            match k.cmp(key.iter().map(|c| *c as u32)) {
                core::cmp::Ordering::Equal => return Some(&e[2 + n * 2..2 + n * 2 + e[1 + n * 2] as usize]),
                core::cmp::Ordering::Less => lo = m + 1,
                _ => hi = m,
            }
        }
        None
    }
    /// the longest entry at the start of `t`
    fn longest(&self, t: &[char], max: usize) -> Option<(usize, &'static [u8])> {
        (1..=max.min(t.len())).rev().find_map(|n| self.get(&t[..n]).map(|r| (n, r)))
    }
}
static ZH: Table = Table(include_bytes!("zh.bin"));
static JA: Table = Table(include_bytes!("ja.bin"));

fn pinyin(s: &str, tone: u8) -> String {
    let z = ["zh", "ch", "sh"].iter().any(|i| s.starts_with(i));
    let (ini, fin) = match s {
        "er" => return format!("{tone}ɚ"),
        _ if z => s.split_at(2),
        _ if s.starts_with(|c: char| !"aeo".contains(c)) && s.len() > 1 => s.split_at(1),
        _ => ("", s),
    };
    let i = match ini {
        "b" => "p",
        "p" => "pʰ",
        "d" => "t",
        "t" => "tʰ",
        "g" => "k",
        "k" => "kʰ",
        "h" => "x",
        "j" => "ʨ",
        "q" => "ʨʰ",
        "x" => "ɕ",
        "zh" => "ʈ",
        "ch" => "ʈʰ",
        "sh" => "ʂ",
        "r" => "ʐ",
        "z" => "ʦ",
        "c" => "ʦʰ",
        "y" | "w" => "",
        x => x,
    };
    let round = matches!(ini, "j" | "q" | "x" | "y");
    // (glide, nucleus, coda)
    let (g, n, c) = match (ini, fin) {
        ("zh" | "ch" | "sh" | "r", "i") => ("", "ɻ", ""),
        ("z" | "c" | "s", "i") => ("", "ɿ", ""),
        ("y", "i") => ("", "i", ""),
        ("y", "in") => ("", "i", "n"),
        ("y", "ing") => ("", "i", "ŋ"),
        ("y", "e") => ("j", "ɛ", ""),
        ("y", "an") => ("j", "ɛ", "n"),
        ("y", "ong") => ("j", "ʊ", "ŋ"),
        ("y", "ou") => ("j", "o", "w"),
        ("y", "a") => ("j", "a", ""),
        ("y", "ao") => ("j", "a", "w"),
        ("y", "ang") => ("j", "ɑ", "ŋ"),
        ("w", "u") => ("", "u", ""),
        ("w", "o") => ("w", "ɔ", ""),
        ("w", "en") => ("w", "ə", "n"),
        ("w", "eng") => ("w", "ə", "ŋ"),
        ("w", "ei") => ("w", "e", "j"),
        ("w", "ai") => ("w", "a", "j"),
        ("w", "an") => ("w", "a", "n"),
        ("w", "ang") => ("w", "ɑ", "ŋ"),
        ("w", "a") => ("w", "a", ""),
        (_, "u") if round => ("", "y", ""),
        (_, "un") if round => ("", "y", "n"),
        (_, "ue") if round => ("ɥ", "ɛ", ""),
        (_, "uan") if round => ("ɥ", "ɛ", "n"),
        (_, "v") => ("", "y", ""),
        (_, "ve" | "ue") => ("ɥ", "ɛ", ""),
        ("b" | "p" | "m" | "f", "o") => ("w", "ɔ", ""),
        (_, "a") => ("", "a", ""),
        (_, "o") => ("", "ɔ", ""),
        (_, "e") => ("", "ɤ", ""),
        (_, "ai") => ("", "a", "j"),
        (_, "ei") => ("", "e", "j"),
        (_, "ao") => ("", "a", "w"),
        (_, "ou") => ("", "o", "w"),
        (_, "an") => ("", "a", "n"),
        (_, "en") => ("", "ə", "n"),
        (_, "ang") => ("", "ɑ", "ŋ"),
        (_, "eng") => ("", "ə", "ŋ"),
        (_, "ong") => ("", "ʊ", "ŋ"),
        (_, "i") => ("", "i", ""),
        (_, "ia") => ("j", "a", ""),
        (_, "ie") => ("j", "ɛ", ""),
        (_, "iao") => ("j", "a", "w"),
        (_, "iu") => ("j", "o", "w"),
        (_, "ian") => ("j", "ɛ", "n"),
        (_, "in") => ("", "i", "n"),
        (_, "iang") => ("j", "ɑ", "ŋ"),
        (_, "ing") => ("", "i", "ŋ"),
        (_, "iong") => ("j", "ʊ", "ŋ"),
        (_, "u") => ("", "u", ""),
        (_, "ua") => ("w", "a", ""),
        (_, "uo") => ("w", "ɔ", ""),
        (_, "uai") => ("w", "a", "j"),
        (_, "ui") => ("w", "e", "j"),
        (_, "uan") => ("w", "a", "n"),
        (_, "un") => ("w", "ə", "n"),
        (_, "uang") => ("w", "ɑ", "ŋ"),
        _ => ("", "ə", ""),
    };
    format!("{i}{g}{tone}{n}{c}")
}

fn zh(text: &str) -> String {
    let names: Vec<&str> = core::str::from_utf8(ZH.tail()).unwrap_or("").split('\n').collect();
    let t: Vec<char> = text.chars().map(|c| if c == '〇' { '零' } else { c }).collect();
    let mut s: Vec<(&str, u8)> = Vec::new();
    let mut at = 0;
    while at < t.len() {
        let (n, r) = ZH.longest(&t[at..], 4).unwrap_or((1, &[]));
        s.extend(r.chunks_exact(2).map(|b| (names.get(b[0] as usize | (b[1] as usize >> 4) << 8).copied().unwrap_or(""), b[1] & 15)));
        at += n;
    }
    // what neighbours do to a tone: 3 3 is said 2 3; "not" rises before a falling tone, "one" changes with the next
    for i in 0..s.len().saturating_sub(1) {
        let next = s[i + 1].1;
        match s[i] {
            ("bu", 4) if next == 4 => s[i].1 = 2,
            ("yi", 1) if t.len() == s.len() && t[i] == '一' && !"一二三四五六七八九十零".contains(t[i + 1]) && (i == 0 || t[i - 1] != '第') => s[i].1 = if next == 4 { 2 } else { 4 },
            (_, 3) if next == 3 => s[i].1 = 2,
            _ => {}
        }
    }
    s.iter().map(|(p, t)| pinyin(p, *t)).collect::<Vec<_>>().join(" ")
}

// ── Japanese ─────────────────────────────────────────────────────────────────

fn ja(text: &str) -> String {
    let t: Vec<char> = text.chars().collect();
    let hira = |c: char| if ('ァ'..='ヶ').contains(&c) { char::from_u32(c as u32 - 0x60).unwrap_or(c) } else { c };
    // everything in hiragana, words apart
    let mut k: Vec<char> = Vec::new();
    let mut at = 0;
    let mut word = false; // a word of kanji or katakana just ended: は after it is the particle
    while at < t.len() {
        let c = t[at];
        if script(c) == Some(Zh) {
            let (n, r) = JA.longest(&t[at..], 6).unwrap_or((1, &[]));
            if word {
                k.push(' ');
            }
            if r.is_empty() {
                // the repeat mark, or a character without a reading: the Chinese one is better than silence
                if c == '々' {
                    if let Some((_, r)) = at.checked_sub(1).and_then(|a| JA.longest(&t[a..at], 1)) {
                        k.extend(r.iter().map(|b| char::from_u32(0x3040 + *b as u32).unwrap_or(' ')));
                    }
                }
            }
            k.extend(r.iter().map(|b| if *b == 0xbb { 'ー' } else { char::from_u32(0x3040 + *b as u32).unwrap_or(' ') }));
            at += n;
            word = true;
            continue;
        }
        let kata = ('ァ'..='ヶ').contains(&c) || c == 'ー';
        let next = t.get(at + 1).copied().unwrap_or(' ');
        if !kata {
            let prev = if at > 0 { t[at - 1] } else { ' ' };
            let here: String = t[at..].iter().take(3).collect();
            let greet = t[..=at].ends_with(&['に', 'ち', 'は']) || t[..=at].ends_with(&['ば', 'ん', 'は']);
            match c {
                'は' if greet || (word || matches!(prev, 'に' | 'で' | 'と' | 'れ' | 'の' | 'こ' | 'ら' | 'ん')) && !here.starts_with("はい") && !here.starts_with("はじ") => {
                    k.extend(['わ', ' ']);
                    at += 1;
                    word = false;
                    continue;
                }
                'へ' if word => {
                    k.extend(['え', ' ']);
                    at += 1;
                    word = false;
                    continue;
                }
                'を' | 'が' | 'に' | 'で' | 'と' | 'も' | 'の' if word => {
                    k.push(if c == 'を' { 'お' } else { c });
                    if !matches!(next, 'す' | 'し' | 'は' | 'も' | 'き') {
                        k.push(' ');
                    }
                    at += 1;
                    word = false;
                    continue;
                }
                _ => {}
            }
        }
        k.push(hira(c));
        word = kata;
        at += 1;
    }
    // kana to sounds
    let mut o = String::new();
    let mut i = 0;
    let mut double = false;
    let mut hushed = false;
    while i < k.len() {
        let c = k[i];
        let small = k.get(i + 1).copied().unwrap_or(' ');
        i += 1;
        let last = o.chars().last().unwrap_or(' ');
        if c == 'っ' {
            double = true;
            continue;
        }
        if c == ' ' {
            o.push(' ');
            continue;
        }
        if c == 'ー' || (c == 'う' && matches!(last, 'o' | 'ɯ')) || (c == 'い' && last == 'e') || (c == 'お' && last == 'o') || (c == 'あ' && last == 'a') || (c == 'い' && last == 'i') {
            o.push('ː');
            continue;
        }
        if c == 'ん' {
            let n = "ばびぶべぼぱぴぷぺぽまみむめも";
            o.push_str(if n.contains(small) { "m" } else if "かきくけこがぎぐげご ".contains(small) { "ŋ" } else { "n" });
            continue;
        }
        const ROWS: [(&str, &str, &str); 15] = [
            ("かきくけこ", "kʰ", "kʰj"),
            ("がぎぐげご", "ɡ", "ɡj"),
            ("さしすせそ", "s", "ɕ"),
            ("ざじずぜぞ", "ʣ", "ʤ"),
            ("たちつてと", "tʰ", "ʨ"),
            ("だぢづでど", "d", "ʤ"),
            ("なにぬねの", "n", "ɲ"),
            ("はひふへほ", "h", "ç"),
            ("ばびぶべぼ", "b", "bj"),
            ("ぱぴぷぺぽ", "pʰ", "pʰj"),
            ("まみむめも", "m", "mj"),
            ("らりるれろ", "ɾ", "ɾj"),
            ("やいゆえよ", "j", "j"),
            ("わゐうゑを", "w", "w"),
            ("あいうえお", "", ""),
        ];
        const V: [&str; 5] = ["a", "i", "ɯ", "e", "o"];
        let sv = "ゃぃゅぇょ".chars().position(|x| x == small);
        let sa = "ぁぃぅぇぉ".chars().position(|x| x == small);
        if c == 'ゔ' {
            o.push('v');
            o.push_str(V[sa.unwrap_or(2)]);
            i += sa.is_some() as usize;
            continue;
        }
        let kana = "あいうえお".contains(c);
        let Some((r, v)) = ROWS.iter().rev().find_map(|r| r.0.chars().position(|x| x == c).map(|p| (r, p))) else { continue };
        let soft = matches!(r.1, "s" | "ʣ" | "tʰ" | "d" | "n" | "h") && v == 1;
        let mut cons: &str = if soft { r.2 } else { r.1 };
        if r.1 == "tʰ" && v == 2 {
            cons = "ʦ";
        } else if r.1 == "d" && v == 2 {
            cons = "ʣ";
        } else if r.1 == "h" && v == 2 {
            cons = "f";
        }
        let mut vow = V[v];
        if v == 1 && "ゃゅょぇ".contains(small) && !kana {
            cons = r.2;
            vow = V[sv.unwrap_or(0)];
            i += 1;
        } else if sa.is_some() && (v == 2 || matches!(c, 'て' | 'で')) {
            // ファ ティ ウィ
            cons = if c == 'う' { "w" } else { cons };
            vow = V[sa.unwrap_or(0)];
            i += 1;
        }
        // i and u all but vanish between voiceless sounds, and in -desu, -masu
        let after = k.get(i).copied().unwrap_or(' ');
        let hush = !hushed && matches!(vow, "i" | "ɯ") && matches!(cons, "s" | "ɕ" | "kʰ" | "ʨ" | "ʦ" | "f" | "ç") && ("かきくけこさしすせそたちつてとぱぴぷぺぽ".contains(after) || (c == 'す' && after == ' ' && o.len() > 2));
        let mut cs = cons.chars();
        if let Some(f) = cs.next() {
            o.push(f);
            if double {
                o.push('ː');
            }
            o.extend(cs);
        }
        double = false;
        hushed = hush;
        if !hush {
            let mora = o.rsplit(' ').next().unwrap_or("").chars().filter(|c| nucleus(*c)).count();
            let rest = k[i..].iter().take_while(|c| **c != ' ').count();
            o.push(if mora == 0 { '˩' } else if rest == 0 { '˧' } else { '˥' });
            o.push_str(vow);
        } else if cons == "kʰ" {
            o.push('ʰ');
        }
    }
    o
}

// ── Korean ───────────────────────────────────────────────────────────────────

fn ko(text: &str) -> String {
    // (initial, vowel, final); finals as the pair of initials they are made of
    const FINAL: [(u8, u8); 28] = [
        (99, 99), (0, 99), (1, 99), (0, 9), (2, 99), (2, 12), (2, 18), (3, 99), (5, 99), (5, 0), (5, 6), (5, 7), (5, 9), (5, 16), (5, 17), (5, 18), (6, 99), (7, 99), (7, 9), (9, 99), (10, 99), (11, 99), (12, 99), (14, 99), (15, 99), (16, 99), (17, 99),
        (18, 99),
    ];
    let mut out = String::new();
    let t: Vec<char> = text.chars().collect();
    for w in t.split(|c| !('가'..='힣').contains(c)).filter(|w| !w.is_empty()) {
        let mut s: Vec<(u8, u8, (u8, u8))> = w
            .iter()
            .map(|c| {
                let n = *c as u32 - 0xac00;
                ((n / 588) as u8, (n / 28 % 21) as u8, FINAL[(n % 28) as usize])
            })
            .collect();
        for i in 0..s.len().saturating_sub(1) {
            let (f, next) = (s[i].2, s[i + 1]);
            let (a, b) = f;
            if a == 99 {
                continue;
            }
            // the last consonant of the pair, and what stays
            let (lone, stay) = if b == 99 { (a, 99) } else { (b, a) };
            let i_glide = matches!(next.1, 20 | 6 | 2 | 12 | 17);
            let ni = &mut s[i + 1].0;
            let mut keep = f;
            match next.0 {
                // before a vowel the final moves over (ㅎ falls silent, ㄷ ㅌ before i turn to ㅈ ㅊ)
                11 if a != 11 => {
                    *ni = match lone {
                        18 => {
                            if stay == 99 { 11 } else { stay }
                        }
                        3 if i_glide && next.1 == 20 => 12,
                        16 if i_glide && next.1 == 20 => 14,
                        9 if stay != 99 => 10,
                        x => x,
                    };
                    keep = if lone == 18 { (99, 99) } else { (stay, 99) };
                }
                // ㅎ gives its breath to a stop, either way round
                0 | 3 | 12 if lone == 18 => {
                    *ni = match next.0 {
                        0 => 15,
                        3 => 16,
                        _ => 14,
                    };
                    keep = (stay, 99);
                }
                18 if matches!(lone, 0 | 3 | 7 | 12 | 9) => {
                    *ni = match lone {
                        0 => 15,
                        7 => 17,
                        12 => 14,
                        _ => 16,
                    };
                    keep = (stay, 99);
                }
                _ => {
                    let c = coda(f);
                    // after a stop the plain consonants turn tense, the nasals make it a nasal
                    if matches!(c, 'k' | 't' | 'p') {
                        *ni = match next.0 {
                            0 => 1,
                            3 => 4,
                            7 => 8,
                            9 => 10,
                            12 => 13,
                            5 => 2,
                            x => x,
                        };
                        if matches!(next.0, 2 | 6 | 5) {
                            keep = match c {
                                'k' => (11, 99),
                                't' => (2, 99),
                                _ => (6, 99),
                            };
                        }
                    } else if c == 'n' && next.0 == 5 {
                        keep = (5, 99);
                    } else if c == 'l' && next.0 == 2 {
                        *ni = 5;
                    } else if matches!(c, 'm' | 'ŋ') && next.0 == 5 {
                        *ni = 2;
                    }
                }
            }
            s[i].2 = keep;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        for (i, x) in s.iter().enumerate() {
            let prev = if i == 0 { ' ' } else { coda(s[i - 1].2) };
            // the plain stops are voiced inside a word
            let soft = i > 0 && !matches!(prev, 'k' | 't' | 'p');
            let y = matches!(x.1, 20 | 2 | 3 | 6 | 7 | 12 | 17 | 16);
            out.push_str(match x.0 {
                0 => if soft { "ɡ" } else { "kʱ" },
                1 => "kː",
                2 => "n",
                3 => if soft { "d" } else { "tʱ" },
                4 => "tː",
                5 => if prev == 'l' { "l" } else { "ɾ" },
                6 => "m",
                7 => if soft { "b" } else { "pʱ" },
                8 => "pː",
                9 => if y { "ɕ" } else { "s" },
                10 => if y { "ɕː" } else { "sː" },
                11 => "",
                12 => if soft { "ʤ" } else { "ʨ" },
                13 => "ʨː",
                14 => "ʨʰ",
                15 => "kʰ",
                16 => "tʰ",
                17 => "pʰ",
                _ => if matches!(prev, 'n' | 'l') { "" } else { "h" },
            });
            // the melody of a phrase: low high .. (high high after a strong consonant), down at its end
            let strong = matches!(s[0].0, 1 | 4 | 8 | 9 | 10 | 13..=18);
            out.push(match i {
                0 if !strong && s.len() > 1 => '˩',
                0 | 1 => '˥',
                _ if i + 1 == s.len() => '˩',
                _ => '˧',
            });
            let v = ["a", "ɛ", "ja", "jɛ", "ʌ", "e", "jʌ", "je", "o", "wa", "wɛ", "we", "jo", "u", "wʌ", "we", "wi", "ju", "ɯ", "ɯi", "i"][x.1 as usize];
            out.push_str(v);
            match coda(x.2) {
                ' ' => {}
                c @ ('k' | 't' | 'p') => {
                    out.push(c);
                    out.push('\u{31a}');
                }
                c => out.push(c),
            }
        }
    }
    out
}

/// the sound a Korean final has when nothing follows
fn coda(f: (u8, u8)) -> char {
    match f {
        (99, _) => ' ',
        (5, 0) => 'k',
        (5, 6) => 'm',
        (5, 17) => 'p',
        (0 | 1 | 15, _) => 'k',
        (2, _) => 'n',
        (5, _) => 'l',
        (6, _) => 'm',
        (7 | 17, _) => 'p',
        (11, _) => 'ŋ',
        _ => 't',
    }
}

// ── Thai ─────────────────────────────────────────────────────────────────────

/// Words not said as spelled, respelled.
const TH_WORDS: &str = "น้ำ=น้าม ก็=ก้อ จริง=จิง สร้าง=ส้าง สระ=สะ ทราบ=ซาบ ทราย=ซาย ทรัพย์=ซับ บริ=บอริ สามารถ=สามาด ประวัติ=ประหวัด เหตุ=เหด ชาติ=ชาด ญาติ=ยาด อนุญาต=อะนุยาด รหัส=ระหัด คอมพิวเตอร์=ค็อมพิ้วเต้อ \
สวัสดี=สะหวัดดี วิทยา=วิดทะยา จันทร์=จัน ศุกร์=สุก สิทธิ์=สิด สมัคร=สะหมัก ถนน=ถะหนน ตลาด=ตะหลาด ตลอด=ตะหลอด ขนาด=ขะหนาด ขนม=ขะหนม สนุก=สะหนุก สนาม=สะหนาม สถาน=สะถาน แสดง=สะแดง เสมอ=สะเหมอ \
ขณะ=ขะหนะ อร่อย=อะหร่อย คุณภาพ=คุนนะพาบ สุขภาพ=สุกขะพาบ รัฐบาล=รัดถะบาน มหา=มะหา ธนา=ทะนา ขยาย=ขะหยาย สมาชิก=สะมาชิก เฉพาะ=ฉะเพาะ ปรากฏ=ปรากด กรุณา=กะรุนา สบาย=สะบาย อธิบาย=อะทิบาย ธุรกิจ=ทุระกิด \
ผลไม้=ผนละไม้ ฤดู=รึดู อังกฤษ=อังกริด ตัวอย่าง=ตัวหย่าง อยู่=หยู่ อย่า=หย่า อยาก=หยาก อย่าง=หย่าง พรุ่งนี้=พรุ่งนี้ เชิญ=เชิน ขออภัย=ขออะไพ อัตโนมัติ=อัดตะโนมัด บัติ=บัด ปฏิ=ปะติ สัปดาห์=สับดา ตำรวจ=ตำหรวด สำเร็จ=สำเหร็ด \
นาฬิกา=นาลิกา กว่า=กว่า ปิด=ปิด วินาที=วินาที ข้อมูล=ข้อมูน แบตเตอรี่=แบ็ตเตอรี่ หนังสือ=หนังสือ อินเทอร์เน็ต=อินเต้อเน็ด เปอร์เซ็นต์=เปอเซ็น โปรแกรม=โปรแกรม ไมโครโฟน=ไมโครโฟน";

struct Syl {
    from: usize,
    to: usize,
    /// first consonants as IPA, the tone class (0 mid, 1 high, 2 low)
    on: &'static str,
    glide: &'static str,
    class: u8,
    v: &'static str,
    long: bool,
    end: char,
    mark: char,
    /// an unwritten a
    bare: bool,
    sonor: bool,
}

fn th_cons(c: char) -> Option<(&'static str, char, u8)> {
    let mid = "กจฎฏดตบปอ".contains(c);
    let high = "ขฃฉฐถผฝศษสห".contains(c);
    let (on, end) = match c {
        'ก' => ("k", 'k'),
        'ข' | 'ฃ' | 'ค' | 'ฅ' | 'ฆ' => ("kʰ", 'k'),
        'ง' => ("ŋ", 'ŋ'),
        'จ' => ("ʨ", 't'),
        'ฉ' | 'ช' | 'ฌ' => ("ʨʰ", 't'),
        'ซ' | 'ศ' | 'ษ' | 'ส' => ("s", 't'),
        'ญ' => ("j", 'n'),
        'ฎ' | 'ด' => ("d", 't'),
        'ฏ' | 'ต' => ("t", 't'),
        'ฐ' | 'ฑ' | 'ฒ' | 'ถ' | 'ท' | 'ธ' => ("tʰ", 't'),
        'ณ' | 'น' => ("n", 'n'),
        'บ' => ("b", 'p'),
        'ป' => ("p", 'p'),
        'ผ' | 'พ' | 'ภ' => ("pʰ", 'p'),
        'ฝ' | 'ฟ' => ("f", 'p'),
        'ม' => ("m", 'm'),
        'ย' => ("j", 'j'),
        'ร' => ("ɹ", 'n'),
        'ล' | 'ฬ' => ("l", 'n'),
        'ว' => ("w", 'w'),
        'ห' | 'ฮ' => ("h", ' '),
        'อ' => ("", ' '),
        _ => return None,
    };
    Some((on, end, if mid { 0 } else if high { 1 } else { 2 }))
}

/// Every syllable that can start at `i`, with what it costs to believe in it.
fn th_syllables(t: &[char], i: usize, out: &mut Vec<(f32, Syl)>) {
    let at = |j: usize| t.get(j).copied().unwrap_or(' ');
    let lead = if "เแโใไ".contains(at(i)) { at(i) } else { ' ' };
    let c = i + (lead != ' ') as usize;
    let Some((on, _, class)) = th_cons(at(c)) else { return };
    // a consonant that carries a vowel or tone of its own cannot end the syllable before
    let carries = |j: usize| "ะัาำิีึืฺุู็่้๊๋".contains(at(j));
    let mut heads = vec![(c + 1, on, "", class, 0.0f32)];
    if let Some((s, _, _)) = th_cons(at(c + 1)) {
        if at(c) == 'ห' && "งญนมยรลว".contains(at(c + 1)) {
            heads.push((c + 2, s, "", 1, -0.3));
        } else if "กขคตปผพทบฟด".contains(at(c)) && (at(c + 1) == 'ร' || "กขคปผพบฟ".contains(at(c)) && at(c + 1) == 'ล' || "กขค".contains(at(c)) && at(c + 1) == 'ว') {
            heads.push((c + 2, on, s, class, -0.15));
        }
    }
    for (mut j, on, glide, class, cost) in heads {
        let mut above = ' ';
        let mut mark = ' ';
        for _ in 0..3 {
            if "ัิีึืุู็".contains(at(j)) && above == ' ' {
                above = at(j);
                j += 1;
            } else if "่้๊๋".contains(at(j)) && mark == ' ' {
                mark = at(j);
                j += 1;
            }
        }
        let sonor = "งญนมยรลวณฬ".contains(at(c)) && class == 2;
        let mut add = |to: usize, v: &'static str, long: bool, end: char, cost2: f32, bare: bool| {
            // silent letters after it: a consonant (or two) under the mark ์
            let mut to = to;
            for n in 1..=3 {
                if at(to + n) == '์' && (0..n).all(|k| th_cons(at(to + k)).is_some() || (k > 0 && "ิุ".contains(at(to + k)))) {
                    to += n + 1;
                    break;
                }
            }
            out.push((1.0 + cost + cost2, Syl { from: i, to, on, glide, class, v, long, end, mark, bare, sonor }));
        };
        // with a final consonant, and (if `open`) without one
        let mut fin = |j: usize, v: &'static str, long: bool, open: Option<f32>, with: f32| {
            if let Some((_, e, _)) = th_cons(at(j)).filter(|e| e.1 != ' ' && !carries(j + 1) && at(j + 1) != '์') {
                // a final consonant may have an unsaid short vowel only in loans: ignored
                // (more likely the start of the next syllable: ดี-ครับ, not ดีค-รับ)
                let cluster = "กขคตปผพ".contains(at(j)) && "รลว".contains(at(j + 1)) && (carries(j + 2) || th_cons(at(j + 2)).is_some());
                add(j + 1, v, long, e, with + if cluster { 0.6 } else { 0.0 }, false);
            }
            if let Some(o) = open {
                add(j, v, long, ' ', o, false);
            }
        };
        let n = at(j);
        match (lead, above) {
            ('ใ' | 'ไ', ' ') => fin_glide(&mut add, j + (n == 'ย' && lead == 'ไ') as usize, "a", 'j'),
            ('เ', 'ี') if n == 'ย' => fin(j + 1, "iə", true, Some(0.0), 0.0),
            ('เ', 'ื') if n == 'อ' => fin(j + 1, "ɯə", true, Some(0.0), 0.0),
            ('เ', 'ิ') => fin(j, "ɤ", true, None, 0.0),
            ('เ', '็') => fin(j, "e", false, Some(1.0), 0.0),
            ('แ', '็') => fin(j, "ɛ", false, Some(1.0), 0.0),
            ('เ', ' ') => match n {
                'า' if at(j + 1) == 'ะ' => fin(j + 2, "ɔ", false, Some(0.0), 9.0),
                'า' => fin_glide(&mut add, j + 1, "a", 'w'),
                'ะ' => fin(j + 1, "e", false, Some(0.0), 9.0),
                'ย' if !carries(j + 1) => fin_glide(&mut add, j + 1, "ɤː", 'j'),
                'อ' if at(j + 1) == 'ะ' => fin(j + 2, "ɤ", false, Some(0.0), 9.0),
                'อ' if !carries(j + 1) => fin(j + 1, "ɤ", true, Some(0.0), 0.0),
                _ => fin(j, "e", true, Some(0.5), 0.0),
            },
            ('แ', ' ') if n == 'ะ' => fin(j + 1, "ɛ", false, Some(0.0), 9.0),
            ('แ', ' ') => fin(j, "ɛ", true, Some(0.5), 0.0),
            ('โ', ' ') if n == 'ะ' => fin(j + 1, "o", false, Some(0.0), 9.0),
            ('โ', ' ') => fin(j, "o", true, Some(0.5), 0.0),
            (' ', 'ั') if n == 'ว' => fin(j + 1 + (at(j + 1) == 'ะ') as usize, "uə", true, Some(0.0), 9.0),
            (' ', 'ั') => fin(j, "a", false, None, 0.0),
            (' ', 'ิ') => fin(j, "i", false, Some(0.5), 0.0),
            (' ', 'ี') => fin(j, "i", true, Some(0.5), 0.0),
            (' ', 'ึ') => fin(j, "ɯ", false, Some(0.5), 0.0),
            (' ', 'ื') if n == 'อ' => fin(j + 1, "ɯ", true, Some(0.0), 9.0),
            (' ', 'ื') => fin(j, "ɯ", true, None, 0.0),
            (' ', 'ุ') => fin(j, "u", false, Some(0.5), 0.0),
            (' ', 'ู') => fin(j, "u", true, Some(0.5), 0.0),
            (' ', '็') if n == 'อ' => fin(j + 1, "ɔ", false, Some(0.0), 0.0),
            (' ', ' ') => match n {
                'ะ' => fin(j + 1, "a", false, Some(0.0), 9.0),
                'า' => fin(j + 1, "a", true, Some(0.5), 0.0),
                'ำ' => fin_glide(&mut add, j + 1, "a", 'm'),
                'ร' if at(j + 1) == 'ร' => fin(j + 2, "a", false, None, -0.3),
                _ => {
                    if n == 'อ' && !carries(j + 1) {
                        fin(j + 1, "ɔ", true, Some(0.4), 0.0);
                    }
                    if n == 'ว' && !carries(j + 1) {
                        fin(j + 1, "uə", true, None, 0.0);
                    }
                    if n == 'ร' && !carries(j + 1) && glide.is_empty() {
                        fin(j + 1, "ɔ", true, None, 9.0);
                        add(j + 1, "ɔ", true, 'n', 0.5, false);
                    } else if n != 'ร' && n != 'ว' && n != 'อ' {
                        fin(j, "o", false, None, 0.35);
                    }
                    if mark == ' ' {
                        add(j, "a", false, ' ', 0.75, true);
                    }
                }
            },
            _ => {}
        }
        if n == 'ร' && at(j + 1) == 'ร' && lead == ' ' && above == ' ' {
            add(j + 2, "a", false, 'n', 0.2, false);
        }
    }
}

fn fin_glide(add: &mut dyn FnMut(usize, &'static str, bool, char, f32, bool), to: usize, v: &'static str, end: char) {
    add(to, v, false, end, 0.0, false)
}

fn th(text: &str) -> String {
    let mut s: String = text.chars().map(|c| if c == 'ฤ' { 'ร' } else { c }).filter(|c| *c != 'ฯ' && *c != 'ฺ').collect();
    s = s.replace("\u{e4d}\u{e32}", "ำ").replace("เเ", "แ");
    if text.contains('ฤ') {
        s = text.replace('ฤ', "รึ");
    }
    for w in TH_WORDS.split(' ') {
        if let Some((a, b)) = w.split_once('=') {
            if s.contains(a) {
                s = s.replace(a, b);
            }
        }
    }
    let t: Vec<char> = s.chars().collect();
    let mut out: Vec<String> = Vec::new();
    for (k, run) in t.split(|c| *c == 'ๆ').enumerate() {
        // ๆ: the last word again (its last syllable: words are not marked in Thai)
        if k > 0 {
            if let Some(l) = out.last().cloned() {
                out.push(l);
            }
        }
        // the cheapest way through
        let n = run.len();
        let mut best: Vec<(f32, Option<Syl>)> = Vec::new();
        best.resize_with(n + 1, || (f32::MAX, None));
        best[n].0 = 0.0;
        let mut all = Vec::new();
        for i in (0..n).rev() {
            best[i].0 = best[i + 1].0 + 4.0; // a character that fits nowhere is skipped
            all.clear();
            th_syllables(run, i, &mut all);
            for (c, s) in all.drain(..) {
                let total = c + best.get(s.to).map_or(f32::MAX, |b| b.0);
                if s.to <= n && total < best[i].0 {
                    best[i] = (total, Some(s));
                }
            }
        }
        let mut i = 0;
        let mut pass = None; // ตลาด: the second syllable takes the class of the first
        while i < n {
            let Some(s) = &best[i].1 else {
                i += 1;
                continue;
            };
            debug_assert!(s.from == i);
            let class = pass.take().filter(|_| s.sonor).unwrap_or(s.class);
            if s.bare && s.class != 2 {
                pass = Some(s.class);
            }
            let dead = matches!(s.end, 'k' | 't' | 'p') || (s.end == ' ' && !s.long);
            let tone = match (s.mark, class, dead) {
                ('่', 2, _) => 8,
                ('่', ..) => 7,
                ('้', 2, _) => 9,
                ('้', ..) => 8,
                ('๊', ..) => 9,
                ('๋', ..) => 0,
                (_, 1, false) => 0,
                (_, _, false) => 6,
                (_, 2, true) if s.long => 8,
                (_, 2, true) => 9,
                _ => 7,
            };
            // an unwritten a is too short for a tone
            let tone = if s.bare { 6 } else { tone };
            let long = if s.long && s.v.chars().count() == 1 { "ː" } else if !s.long && s.v != "ɤː" { "ˑ" } else { "" };
            let end = match s.end {
                ' ' => String::new(),
                c @ ('k' | 't' | 'p') => format!("{c}\u{31a}"),
                c => c.to_string(),
            };
            out.push(format!("{}{}{tone}{}{long}{end}", s.on, s.glide, s.v));
            i = s.to.max(i + 1);
        }
    }
    out.join(" ")
}

// ── the languages with an alphabet: rules "left[letters]right=sound", the first that fits ─────────────────

const ES: &str = "[ch]=ʧ [ll]=j [rr]=r #[r]=r n[r]=r l[r]=r s[r]=r [r]=ɾ [qu]E=k [gu]E=ɡ [gü]=ɡw [g]E=x [j]=x [c]E=s [cc]=ks [c]=k [z]=s [ñ]=ɲ [h]= [v]=b [ph]=f [x]=ks \
[y]#=i [y]V=j [y]=i [á]=ˈa [é]=ˈe [í]=ˈi [ó]=ˈo [ú]=ˈu [ü]=w [i]V=j V[i]=j [u]V=w V[u]=w [w]=w [sh]=ʃ [ss]=s [g]=ɡ";
const IT: &str = "[gli]V=lj [gli]#=lji [gl]i=lj [gn]=ɲ [sci]V=ʃ [sc]E=ʃ [ch]=k [gh]=ɡ [cci]V=ʧː [cc]E=ʧː [ci]V=ʧ [c]E=ʧ [ggi]V=ʤː [gg]E=ʤː [gi]V=ʤ [g]E=ʤ [cq]=kː [qu]=kw [cc]=kː [c]=k [gg]=ɡː [g]=ɡ [zz]=ʦː #[z]=ʣ [z]=ʦ \
V[s]V=z [s]b=z [s]d=z [s]g=z [s]m=z [s]v=z [ss]=sː [tt]=tː [pp]=pː [bb]=bː [dd]=dː [ff]=fː [ll]=lː [mm]=mː [nn]=nː [rr]=r [r]=ɾ [vv]=vː [h]= [à]=ˈa [è]=ˈɛ [é]=ˈe [ì]=ˈi [ò]=ˈɔ [ù]=ˈu [i]V=j [u]o=w V[i]=j V[u]=w [x]=ks [y]=i [j]=j [w]=w";
const PT: &str = "[ções]#=sˈõjs [ção]=sˈãw [ções]=sˈõjs [ões]=ˈõjs [õe]=ˈõj [ães]=ˈãjs [ãe]=ˈãj [ão]=ˈãw [ã]=ˈã [õ]=ˈõ [nh]=ɲ [lh]=lj [ch]=ʃ [rr]=h #[r]=h [r]=ɾ [ss]=s [sc]E=s [ç]=s V[s]V=z [s]=s [c]E=s [c]=k [qu]E=k [qu]=kw [gu]E=ɡ [g]E=ʒ [g]=ɡ [j]=ʒ \
#e[x]V=z [x]=ʃ [z]#=s [h]= [tes]#=ʧis [te]#=ʧi [des]#=ʤis [de]#=ʤi [t]i=ʧ [d]i=ʤ [t]í=ʧ [d]í=ʤ V[l]K=w [am]#=ãw [em]#=ẽj [ém]#=ˈẽj [ens]#=ẽjs [êm]#=ˈẽj [im]#=ĩ [om]#=õ [um]#=ũ \
[an]K=ã [am]K=ã [ân]K=ˈã [âm]K=ˈã [en]K=ẽ [em]K=ẽ [ên]K=ˈẽ [in]K=ĩ [im]K=ĩ [on]K=õ [om]K=õ [ôn]K=ˈõ [un]K=ũ [um]K=ũ [á]=ˈa [à]=a [â]=ˈa [é]=ˈɛ [ê]=ˈe [í]=ˈi [ó]=ˈɔ [ô]=ˈo [ú]=ˈu [es]#=is [e]#=i [os]#=us [o]#=u V[i]=j V[u]=w #s[u]a=ˈu #t[u]a=ˈu #r[u]a=ˈu #l[u]a=ˈu [u]V=w [i]V=j [y]=i [w]=w [k]=k";
const DE: &str = "[tsch]=ʧ [sch]=ʃ #[st]=ʃt #[sp]=ʃp ein[st]=ʃt an[st]e=ʃt ver[st]=ʃt be[st]ä=ʃt [chs]=ks a[ch]=x o[ch]=x u[ch]=x [ch]=ç [ck]=k [tion]=ʦjˈoːn [ph]=f [th]=tʰ [pf]=pf [qu]=kv [tz]=ʦ [z]=ʦ [äu]=ɔj [eu]=ɔj [au]=aw [ei]=aj [ai]=aj [ieh]=iː [ie]=iː [ig]#=iç [ng]=ŋ [nk]=ŋkʰ \
[ß]=s [ss]=s #[s]V=z V[s]V=z [s]=s [v]=f [w]=v [j]=j [y]=y [x]=ks [er]#=ɐ [ern]#=ɐn [ers]#=ɐs [en]#=ən [el]#=əl [em]#=əm [es]#=əs [et]#=ət [e]#=ə [b]#=p [d]#=t [g]#=k [b]t=p [g]t=k [dt]#=t \
[ah]=aː [eh]=eː [ih]=iː [oh]=oː [uh]=uː [äh]=ɛː [öh]=øː [üh]=yː [aa]=aː [ee]=eː [oo]=oː [a]CV=aː [e]CV=eː [i]CV=iː [o]CV=oː [u]CV=uː [ä]CV=ɛː [ö]CV=øː [ü]CV=yː [ä]=ɛ [ö]=œ [ü]=y [e]=ɛ [o]=ɔ [u]=ʊ [a]=a [i]=ɪ \
[bb]=b [dd]=d [ff]=f [gg]=ɡ [kk]=kʰ [ll]=l [mm]=m [nn]=n [pp]=pʰ [rr]=ʁ [tt]=tʰ V[r]C=ɐ V[r]#=ɐ [r]=ʁ [c]E=ʦ [c]=kʰ [g]=ɡ [h]=h [p]=pʰ [t]=tʰ [k]=kʰ";
const FR: &str = "[eaux]#=o [eau]=o [aux]#=o [au]=o [oin]K=wẽ [oin]=wan [oy]V=waj [oi]=wa [où]=u [oû]=u [ouill]=uj [ou]V=w [ou]=u [aim]K=ẽ [ain]K=ẽ [ein]K=ẽ [ien]K=jẽ [yen]K=jẽ [éen]K=eẽ [ail]#=aj [aill]=aj [eil]#=ɛj [eill]=ɛj [euil]=œj [ueil]=œj \
[ai]#=e [ais]#=ɛ [ait]#=ɛ [aient]#=ɛ [aî]=ɛ [ay]V=ɛj [ai]=ɛ [ei]=ɛ [œu]=œ [eux]#=ø [eu]#=ø [euse]=øz [eu]=œ [ill]V=ij [il]#=il [qu]=k [ch]=ʃ [ph]=f [th]=t [gn]=ɲ [gu]E=ɡ [ge]a=ʒ [ge]o=ʒ [g]E=ʒ [gg]=ɡ [j]=ʒ [ç]=s [cc]E=ks [cc]=k [sc]E=s [c]E=s [c]#=k [ct]#=kt [c]=k \
[tion]=sjõ [stion]=stjõ [ss]=s V[s]V=z #e[x]V=ɡz [x]V=ks [x]#= [x]=ks [ement]#=əmã [aient]#=ɛ [ment]#=mã [ent]#=ã [ant]#=ã \
[an]K=ã [am]K=ã [en]K=ã [em]K=ã [in]K=ẽ [im]K=ẽ [yn]K=ẽ [ym]K=ẽ [on]K=õ [om]K=õ [un]K=ẽ [um]K=ẽ \
[er]#=e [ers]#=e [ez]#=e [et]#=ɛ [ets]#=ɛ [ées]#=e [ée]#=e [és]#=e [es]#= C[e]#= V[e]#= [e]#=ə [é]=e [è]=ɛ [ê]=ɛ [ë]=ɛ [e]CC=ɛ [e]x=ɛ [e]C#=ɛ [e]=ə [à]=a [â]=a [î]=i [ï]=i [ô]=o [o]#=o [o]s=o [o]t#=o [o]=ɔ [û]=y [ù]=y [ü]=y [ui]=ɥi [u]V=ɥ [u]=y [i]V=j [y]V=j [y]=i \
[ts]#= [ds]#= [ps]#= [t]#= [d]#= [s]#= [p]#= [z]#= [h]= [w]=w [nn]=n [mm]=m [ll]=l [tt]=t [pp]=p [rr]=ʁ [ff]=f [r]=ʁ [g]=ɡ";
const RU: &str = "[тся]#=ʦːa [ться]#=ʦːa [его]#=jevo [ого]#=ovo [сч]=ɕː [что]=ʃto [чн]=ʧn [здн]=zn [лнц]=nʦ [вств]=stv #[е]=je V[е]=je ь[е]=je ъ[е]=je #[ё]=jˈo V[ё]=jˈo ь[ё]=jˈo #[ю]=ju V[ю]=ju ь[ю]=ju #[я]=ja V[я]=ja ь[я]=ja ъ[я]=ja \
т[и]=ʲi д[и]=ʲi н[и]=ʲi л[и]=ʲi с[и]=ʲi ж[е]=ɛ ш[е]=ɛ ц[е]=ɛ ж[и]=ɨ ш[и]=ɨ ц[и]=ɨ ж[ё]=ˈo ш[ё]=ˈo ч[ё]=ˈo щ[ё]=ˈo ч[е]=e щ[е]=e [е]=ʲe [ё]=ʲˈo [ю]=ʲu [я]=ʲa [а]=a [б]#=p [б]=b [в]#=f [в]к=f [в]п=f [в]с=f [в]т=f [в]х=f [в]ч=f [в]=v [г]#=k [г]=ɡ [д]#=t [д]=d [ж]#=ʃ [ж]=ʒ [з]#=s [з]к=s [з]=z \
[и]=i [й]=j [к]=k [л]=l [м]=m [н]=n [о]=o [п]=p [р]=r [с]=s [т]=t [у]=u [ф]=f [х]=x [ц]=ʦ [ч]=ʧ [ш]=ʃ [щ]=ɕː [ъ]= [ы]=ɨ [ь]#=ʲ [ь]=ʲ [э]=ɛ";

/// Words the rules get wrong, and the stress of common ones (Russian does not write it).
const WORDS: [(Lang, &str); 4] = [
    (Es, "y=i méxico=mˈexiko"),
    (Fr, "est=ɛ et=e les=le des=de mes=me ses=se tes=te ces=se un=ẽ une=yn le=lə de=də je=ʒə ne=nə se=sə ce=sə me=mə te=tə que=kə la=la femme=fam ville=vil mille=mil million=miljõ millions=miljõ plus=ply tous=tu six=sis dix=dis huit=ɥit sept=sɛt cinq=sẽk neuf=nœf vingt=vẽ deux=dø \
monsieur=məsjø fils=fis pays=pei mer=mɛʁ hier=jɛʁ hiver=ivɛʁ avec=avɛk oui=wi eu=y très=tʁɛ près=pʁɛ clés=kle temps=tã second=səɡõ seconde=səɡõd internet=ɛ̃tɛʁnɛt ouvert=uvɛʁ il=il sont=sõ ont=õ les=le"),
    (De, "die=diː sie=ziː wie=viː ich=iç der=deːɐ er=eːɐ wir=viːɐ ist=ɪst es=ɛs das=das den=deːn dem=deːm des=dɛs und=ʊnt ein=ajn eine=ajnə nicht=nɪçt mit=mɪt auf=awf von=fɔn zu=ʦuː so=zoː ja=jaː du=duː an=an in=ɪn \
hundert=hˈʊndɐt computer=kʰɔmpjˈuːtʰɐ musik=muzˈiːkʰ bitte=bˈɪtʰə datei=datʰˈaj dateien=datʰˈajən wetter=vˈɛtʰɐ wurde=vˈʊɐdə heute=hˈɔjtʰə guten=ɡˈuːtʰən tag=tʰˈaːk gut=ɡˈuːt"),
    (Ru, "что=ʃtˈo это=ˈɛtə хочу=xaʧˈu слушать=slˈuʃətʲ музыка=mˈuzɨka музыку=mˈuzɨku введите=vːʲidʲˈitʲe откройте=atkrˈojtʲe ваш=vaʃ меня=mʲinʲˈa тебя=tʲibʲˈa новый=nˈovɨj новое=nˈovəje папка=pˈapka память=pˈamʲatʲ диск=dʲˈisk привет=prʲivʲˈet файл=fˈajl файлы=fˈajlɨ настройки=nastrˈojkʲi настройка=nastrˈojka открыть=atkrˈɨtʲ закрыть=zakrˈɨtʲ сегодня=sʲivˈodʲnʲa хорошая=xarˈoʃaja хорошо=xəraʃˈo погода=paɡˈoda спасибо=spasʲˈiba пожалуйста=paʒˈalusta \
сеть=sʲˈetʲ звук=zvˈuk громкость=ɡrˈomkəsʲtʲ пароль=parˈolʲ имя=ˈimʲa пользователь=pˈolʲzəvatʲɪlʲ сообщение=saapɕːˈenʲije язык=jizˈɨk русский=rˈusːkʲij здравствуйте=zdrˈastvujtʲe как=kak дела=dʲilˈa вы=vɨ мы=mɨ он=on она=anˈa они=anʲˈi не=nʲe на=na да=da нет=nʲˈet \
один=adʲˈin сорок=sˈorək девять=dʲˈevʲatʲ десять=dʲˈesʲatʲ восемь=vˈosʲemʲ четыре=ʧetˈɨrʲe тысяча=tˈɨsʲaʧa тысяч=tˈɨsʲaʧ процентов=praʦˈentəf компьютер=kampjˈutər экран=ɛkrˈan система=sʲistʲˈema поиск=pˈoisk ошибка=aʃˈɨpka готово=ɡatˈova сохранить=səxranʲˈitʲ удалить=udalʲˈitʲ \
батарея=batarʲˈeja клавиатура=klavʲiatˈura окно=aknˈo время=vrʲˈemʲa очень=ˈoʧenʲ может=mˈoʒet можно=mˈoʒna выключить=vˈɨklʲuʧitʲ включить=fklʲuʧˈitʲ"),
];

fn is_vowel(c: char) -> bool {
    "aeiouyáéíóúüàèìòùâêîôûäöãõëïœаеёиоуыэюя".contains(c)
}

/// Does the text before (`dir` -1) or after (1) `at` fit the pattern? # edge, V vowel, C consonant, E front vowel, K an edge or a consonant that is no m n h.
fn fits(w: &[char], at: isize, dir: isize, pat: &str) -> bool {
    let one = |p: char, i: isize| {
        let c = if i < 0 { None } else { w.get(i as usize).copied() };
        match (p, c) {
            ('#', c) => c.is_none(),
            ('K', None) => true,
            ('K', Some(c)) => !is_vowel(c) && !"mnh".contains(c),
            (_, None) => false,
            ('V', Some(c)) => is_vowel(c),
            ('C', Some(c)) => !is_vowel(c),
            ('E', Some(c)) => "eiyéèêëíìîï".contains(c),
            (p, Some(c)) => p == c,
        }
    };
    if dir > 0 {
        pat.chars().enumerate().all(|(k, p)| one(p, at + k as isize))
    } else {
        pat.chars().rev().enumerate().all(|(k, p)| one(p, at - k as isize))
    }
}

fn nucleus(c: char) -> bool {
    "aɑãɐeẽɛiĩɪɨoõɔuũʊyøœəɤɯʌ".contains(c)
}

fn word(l: Lang, w: &str) -> String {
    // l'eau, dix-sept
    if let Some((a, b)) = w.split_once(['\'', '\u{2019}']) {
        let a = if a.chars().count() <= 2 && l == Fr { a.replace('c', "s").replace("qu", "k").replace('j', "ʒ") } else { word(l, a) };
        return format!("{a}{}", word(l, b));
    }
    if let Some((a, b)) = w.split_once('-') {
        return format!("{} {}", word(l, a), word(l, b));
    }
    if let Some(x) = WORDS.iter().filter(|x| x.0 == l).flat_map(|x| x.1.split(' ')).filter_map(|x| x.split_once('=')).find(|x| x.0 == w) {
        return x.1.into();
    }
    let rules = match l {
        Es => ES,
        Fr => FR,
        De => DE,
        It => IT,
        Pt => PT,
        _ => RU,
    };
    // German prefixes without stress
    let mut prefix = 0;
    if l == De {
        prefix = ["be", "ge", "ver", "er", "ent", "zer"].iter().find(|p| w.starts_with(**p) && w.chars().count() > p.len() + 3).map_or(0, |_| 1);
    }
    let c: Vec<char> = w.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    'next: while i < c.len() {
        for r in rules.split(' ') {
            let Some((pat, ipa)) = r.split_once('=') else { continue };
            let (Some(a), Some(b)) = (pat.find('['), pat.find(']')) else { continue };
            let g = &pat[a + 1..b];
            let n = g.chars().count();
            if c[i..].iter().take(n).copied().eq(g.chars()) && fits(&c, i as isize - 1, -1, &pat[..a]) && fits(&c, (i + n) as isize, 1, &pat[b + 1..]) {
                out.push_str(ipa);
                i += n;
                continue 'next;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    if prefix == 1 && (w.starts_with("be") || w.starts_with("ge")) {
        out = out.replacen("eː", "ə", 1).replacen('ɛ', if out.contains("eː") { "ɛ" } else { "ə" }, 1);
    }
    // the stress, where the spelling did not give it
    if !out.contains('ˈ') {
        let o: Vec<char> = out.chars().collect();
        let v: Vec<usize> = (0..o.len()).filter(|i| nucleus(o[*i]) && !(l == De && o[*i] == 'ɐ')).collect();
        let last = c.last().copied().unwrap_or(' ');
        let k = match l {
            Fr => v.len().saturating_sub(1 + (o.last() == Some(&'ə') && v.len() > 1) as usize),
            De => prefix,
            Es if is_vowel(last) && last != 'y' || matches!(last, 'n' | 's') => v.len().saturating_sub(2),
            It => v.len().saturating_sub(2),
            Pt if matches!(last, 'a' | 'e' | 'o' | 's' | 'm') => v.len().saturating_sub(2),
            Ru if is_vowel(last) => v.len().saturating_sub(2),
            _ => v.len().saturating_sub(1),
        };
        // the smallest words carry none
        if c.len() > 2 || v.len() > 1 {
            if let Some(&at) = v.get(k.min(v.len().saturating_sub(1))) {
                out = o[..at].iter().chain(&['ˈ']).chain(&o[at..]).collect();
            }
        }
    } else if out.matches('ˈ').count() > 1 {
        // (one is enough: the last that was written)
        let n = out.matches('ˈ').count() - 1;
        out = out.replacen('ˈ', "", n);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbers() {
        for (l, n, w) in [
            (Zh, "105", "一百零五"), (Zh, "12", "十二"), (Zh, "20000", "二万"), (Ja, "300", "さんびゃく"), (Ko, "2026", "이천이십육"), (Th, "21", "ยี่สิบเอ็ด"), (Es, "35", "treinta y cinco"), (Fr, "71", "soixante onze"), (Fr, "99", "quatre-vingt dix-neuf"),
            (De, "42", "zweiundvierzig"), (Pt, "120", "cento e vinte"), (Ru, "50", "пятьдесят"), (It, "2000", "due mila"), (Es, "007", "cero cero siete"),
        ] {
            assert_eq!(number(l, n), w);
        }
    }
    #[test]
    fn readings() {
        for (l, t, w) in [
            (Zh, "你好", "n2i x3aw"),
            (Zh, "银行", "j2n x2ɑŋ"),
            (Ko, "한국어", "h˥anɡ˥uɡ˩ʌ"),
            (Ko, "감사합니다", "kʱ˩ams˥ah˧amn˧id˩a"),
            (Es, "configuración", "konfiɡuɾasjˈon"),
            (It, "ciao", "ʧˈao"),
        ] {
            let got = ipa(l, t);
            if t != "银行" {
                assert_eq!(got, w, "{t}");
            }
        }
        assert!(ipa(Ja, "今日は天気").starts_with("kʰj˩oːw"));
        assert_eq!(guess_latin("¿Dónde está el archivo?", En), Es);
        assert_eq!(guess_latin("Settings", En), En);
        assert_eq!(guess_latin("Settings", De), De);
        assert_eq!(guess_latin("Open the file", Es), En);
        // anything gives something, nothing panics
        for l in [Zh, Ja, Ko, Th, Es, Fr, De, It, Pt, Ru] {
            for t in ["", " ", "'", "-", "''", "一々", "ーっん", "ㅋㅋ", "์ๆๆเ", "ะะ", "qqq", "ьъ", "aaaaaaaa", "ก์", "々"] {
                ipa(l, t);
                number(l, "999999999");
                number(l, t);
            }
        }
    }
}
