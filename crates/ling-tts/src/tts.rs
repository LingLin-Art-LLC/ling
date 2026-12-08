//! Text in, 80 ms pieces of speech out.
use crate::codec::{self, Codec, CODES, FRAME};
use crate::file::File;
use crate::kern::{exp, mul, Batch, Mat, Par};
use crate::lm::{self, Lm, MAX_BATCH};
use crate::Error;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use ling_llm::gguf::Value;
use ling_llm::Tokenizer;

const DIM: usize = 2048;
const PDIM: usize = 1024;
/// ids from here on are special tokens: never taken from the user's text
const FIRST_SPECIAL: u32 = 151643;
const TTS_PAD: u32 = 151671;
const TTS_BOS: u32 = 151672;
const TTS_EOS: u32 = 151673;
const CODEC_PAD: usize = 2148;
const CODEC_BOS: usize = 2149;
const CODEC_EOS: usize = 2150;
const THINK: usize = 2154;
const NOTHINK: usize = 2155;
const THINK_BOS: usize = 2156;
const THINK_EOS: usize = 2157;

const DEFAULT_VOICE: &str = "A warm, friendly young adult female voice with a clear, natural tone, speaking calmly at a relaxed conversational pace.";

/// A voice pinned by a sample the model made itself (made with examples/say.rs --codes; u16 codes, 16 a frame).
struct Pinned {
    voice: &'static str,
    codes: &'static [u8],
}
/// What the samples say.
const PINNED_TEXT: &str = "Hi, I'm glad you're here.";
const MALE: Pinned = Pinned {
    voice: "A calm, friendly adult man with a deep baritone voice, low pitch, warm and clear, speaking at a relaxed conversational pace.",
    codes: include_bytes!("male.codes"),
};
const ANDROGYNOUS: Pinned = Pinned {
    voice: "A light, gentle, high-tenor adult male voice, androgynous and soft, with little pitch movement, speaking calmly and evenly at a relaxed conversational pace.",
    codes: include_bytes!("andro.codes"),
};

/// Who speaks.
#[derive(Clone, Debug, PartialEq)]
pub enum Voice {
    /// the voice in the model file (a woman's)
    File,
    Male,
    Androgynous,
    /// any voice by its description: not pinned, so it varies from text to text
    Described(String),
}

/// The model, ready to speak. Cheap to keep: it borrows the file's bytes and owns only the tokenizer (some 60 MB).
pub struct Tts<'a> {
    tok: Tokenizer,
    /// token embeddings, text projection applied
    text: Mat<'a>,
    pub talker: Lm<'a>,
    head: Mat<'a>,
    pub pred: Lm<'a>,
    pred_in: Mat<'a>,
    pred_in_b: &'a [f32],
    /// code embeddings for the talker (16) and for the predictor (15)
    emb: Vec<Mat<'a>>,
    pemb: Vec<Mat<'a>>,
    pheads: Vec<Mat<'a>>,
    pub codec: Codec<'a>,
    voice: String,
    /// a sample of the voice the model made itself: every utterance is generated as its continuation, which pins the voice
    ref_text: String,
    ref_codes: Vec<[u32; CODES]>,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// 0 = always the likeliest code (for tests: greedy speech tends to drone or loop)
    pub temperature: f32,
    pub top_k: usize,
    /// the same text, seed and options give the same audio
    pub seed: u64,
    pub voice: Voice,
    /// longest piece of text spoken in one go, in characters (a CJK character counts as three)
    pub max_chars: usize,
}

impl Default for Options {
    fn default() -> Options {
        Options { temperature: 0.9, top_k: 50, seed: 1, voice: Voice::File, max_chars: 220 }
    }
}

/// One text being spoken. Drop it at any point to stop.
pub struct Session<'t, 'a> {
    tts: &'t Tts<'a>,
    opt: Options,
    lang: Option<usize>,
    /// pieces of text still to speak, last first
    todo: Vec<String>,
    active: bool,
    st: lm::State,
    pst: lm::State,
    cst: codec::State,
    hidden: Vec<f32>,
    /// the talker's next input, if the last frame has not been fed back yet
    next: Option<Vec<f32>>,
    seen: Vec<bool>,
    frames: usize,
    max_frames: usize,
    rng: u64,
    hb: Batch,
    pb: Batch,
    logits: Vec<f32>,
    /// the codes of every frame so far
    pub codes: Vec<[u32; CODES]>,
}

/// "en", "zh-CN", "Korean", ... to the model's language token; `None` ("auto", unknown) lets the model decide.
fn language(l: &str) -> Option<usize> {
    let l = l.to_ascii_lowercase();
    const L: [(&str, &str, usize); 10] = [
        ("zh", "chinese", 2055),
        ("en", "english", 2050),
        ("de", "german", 2053),
        ("it", "italian", 2070),
        ("pt", "portuguese", 2071),
        ("es", "spanish", 2054),
        ("ja", "japanese", 2058),
        ("ko", "korean", 2064),
        ("fr", "french", 2061),
        ("ru", "russian", 2069),
    ];
    let code = l.split(['-', '_']).next().unwrap_or("");
    L.iter().find(|(c, n, _)| code == *c || l == *n).map(|x| x.2)
}

/// The language a script gives away, for "auto" (Latin text stays with the model).
fn guess(text: &str) -> Option<usize> {
    let has = |a: char, b: char| text.chars().any(|c| (a..=b).contains(&c));
    if has('\u{3040}', '\u{30ff}') {
        language("ja")
    } else if has('\u{ac00}', '\u{d7a3}') {
        language("ko")
    } else if has('\u{4e00}', '\u{9fff}') {
        language("zh")
    } else if has('\u{0400}', '\u{04ff}') {
        language("ru")
    } else {
        None
    }
}

/// Cut a text into pieces of whole sentences, each about `max` characters at most (a longer sentence is cut at a comma or a space).
fn split(text: &str, max: usize) -> Vec<String> {
    let width = |s: &str| s.chars().map(|c| if c as u32 >= 0x1100 { 3 } else { 1 }).sum::<usize>();
    let cs: Vec<char> = text.chars().collect();
    let mut sentences: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &c) in cs.iter().enumerate() {
        let next = cs.get(i + 1).copied().unwrap_or(' ');
        cur.push(if c.is_whitespace() { ' ' } else { c });
        let w = width(&cur);
        let end = matches!(c, '。' | '！' | '？' | '\n') || (matches!(c, '.' | '!' | '?' | '…') && next.is_whitespace());
        let pause = matches!(c, '，' | '、' | '；' | '：') || (matches!(c, ',' | ';' | ':') && next.is_whitespace());
        if end || (pause && w > max * 2 / 3) || (c.is_whitespace() && w > max) || w > max * 2 {
            sentences.push(core::mem::take(&mut cur));
        }
    }
    sentences.push(cur);
    let mut out: Vec<String> = Vec::new();
    for s in sentences.iter().map(|s| s.trim()).filter(|s| s.chars().any(char::is_alphanumeric)) {
        match out.last_mut() {
            Some(l) if width(l) + width(s) <= max => {
                l.push(' ');
                l.push_str(s);
            }
            _ => out.push(s.into()),
        }
    }
    out
}

impl<'a> Tts<'a> {
    /// `data`: the whole file `tools/convert.py` made, 4-byte aligned, valid for as long as the engine is used.
    pub fn open(data: &'a [u8]) -> Result<Tts<'a>, Error> {
        let f = File::open(data)?;
        let tok = Tokenizer::from_gguf(&f.g).map_err(|e| format!("the voice model's tokenizer: {e:?}"))?;
        let n = |p: &str, n: usize, r: usize, c: usize| (0..n).map(|i| f.mat(&format!("{p}.{i}"), r, c)).collect::<Result<Vec<_>, _>>();
        let mut emb = vec![f.mat("emb.0", 3072, DIM)?];
        for i in 1..CODES {
            emb.push(f.mat(&format!("emb.{i}"), 2048, DIM)?);
        }
        let ref_codes: Vec<u32> = match f.g.get("voice.ref_codes") {
            Some(Value::Arr(v)) => v.iter().map(|v| (v.as_u64().unwrap_or(0) as u32).min(2047)).collect(),
            _ => Vec::new(),
        };
        Ok(Tts {
            tok,
            text: f.mat("text", 151936, DIM)?,
            talker: Lm::open(&f, "t", 28, DIM, 6144)?,
            head: f.mat("t.head", 3072, DIM)?,
            pred: Lm::open(&f, "p", 5, PDIM, 3072)?,
            pred_in: f.mat("p.in", PDIM, DIM)?,
            pred_in_b: f.vec("p.in.b", PDIM)?,
            emb,
            pemb: n("pemb", 15, 2048, PDIM)?,
            pheads: n("p.head", 15, 2048, PDIM)?,
            codec: Codec::open(&f)?,
            voice: f.g.get_str("voice.instruct").unwrap_or(DEFAULT_VOICE).into(),
            ref_text: f.g.get_str("voice.ref_text").unwrap_or("").into(),
            ref_codes: ref_codes.chunks_exact(CODES).map(|c| c.try_into().unwrap()).collect(),
        })
    }

    /// Speak `text`. `lang`: "en", "zh", "ja", "ko", "de", "fr", "es", "it", "pt", "ru" (also "zh-CN", "English"), or "auto".
    pub fn start(&self, text: &str, lang: &str) -> Session<'_, 'a> {
        self.start_with(text, lang, Options::default())
    }

    pub fn start_with(&self, text: &str, lang: &str, opt: Options) -> Session<'_, 'a> {
        let mut todo = split(text, opt.max_chars.max(20));
        todo.reverse();
        Session {
            tts: self,
            lang: language(lang).or_else(|| guess(text)),
            todo,
            active: false,
            st: self.talker.state(MAX_BATCH),
            pst: self.pred.state(2),
            cst: self.codec.state(),
            hidden: vec![0.0; DIM],
            next: None,
            seen: vec![false; 3072],
            frames: 0,
            max_frames: 0,
            rng: opt.seed,
            hb: Batch::new(1, DIM),
            pb: Batch::new(1, PDIM),
            logits: vec![0.0; 3072],
            codes: Vec::new(),
            opt,
        }
    }

    /// The talker's scores for a frame's first code (3072), from its hidden state.
    pub fn first_code_scores(&self, par: &dyn Par, hidden: &[f32]) -> Vec<f32> {
        let (mut b, mut out) = (Batch::new(1, DIM), vec![0.0; 3072]);
        b.x.copy_from_slice(hidden);
        mul(par, &mut b, 1, &mut [(&self.head, &mut out)]);
        out
    }

    /// Add the talker's input for a frame of codes to `out`.
    pub fn frame_emb(&self, codes: &[u32; CODES], out: &mut [f32]) {
        for (e, c) in self.emb.iter().zip(codes) {
            e.add_row(*c as usize, out);
        }
        self.text.add_row(TTS_PAD as usize, out);
    }

    /// The prompt's embeddings (`DIM` a position) and the number of text tokens in `text`.
    pub fn prompt(&self, text: &str, lang: Option<usize>, voice: &Voice) -> (Vec<f32>, usize) {
        let sample = |p: Pinned| -> (&str, &str, Vec<[u32; CODES]>) {
            let c: Vec<u32> = p.codes.chunks_exact(2).map(|b| (u16::from_le_bytes([b[0], b[1]]) as u32).min(2047)).collect();
            (p.voice, PINNED_TEXT, c.chunks_exact(CODES).map(|c| c.try_into().unwrap()).collect())
        };
        let (voice, ref_text, refs) = match voice {
            Voice::File => (self.voice.as_str(), self.ref_text.as_str(), self.ref_codes.clone()),
            Voice::Male => sample(MALE),
            Voice::Androgynous => sample(ANDROGYNOUS),
            Voice::Described(d) => (d.as_str(), "", Vec::new()),
        };
        // (text token, codec token) of each position
        let mut p: Vec<(u32, Option<usize>)> = Vec::new();
        let plain = |s: &str| self.tok.encode(s).into_iter().filter(|t| *t < FIRST_SPECIAL).collect::<Vec<_>>();
        let pin = !refs.is_empty();
        let voice = plain(&format!("user\n{}", voice));
        let special = |s: &str| self.tok.encode(s);
        p.extend(special("<|im_start|>").into_iter().chain(voice).chain(special("<|im_end|>\n<|im_start|>assistant\n")).map(|t| (t, None)));
        match lang {
            Some(l) => p.extend([THINK, THINK_BOS, l, THINK_EOS].map(|c| (TTS_PAD, Some(c)))),
            None => p.extend([NOTHINK, THINK_BOS, THINK_EOS].map(|c| (TTS_PAD, Some(c)))),
        }
        p.push((TTS_BOS, Some(CODEC_PAD)));
        let words = if pin { plain(&format!("{ref_text} {text}")) } else { plain(text) };
        let n = plain(text).len();
        p.extend(words.into_iter().chain([TTS_EOS]).map(|t| (t, Some(CODEC_PAD))));
        p.push((TTS_PAD, Some(CODEC_BOS)));
        let mut out = vec![0.0f32; (p.len() + refs.len()) * DIM];
        let mut rows = out.chunks_exact_mut(DIM);
        for ((t, c), o) in p.iter().zip(&mut rows) {
            self.text.add_row(*t as usize, o);
            if let Some(c) = c {
                self.emb[0].add_row(*c, o);
            }
        }
        // (zip above stops before taking a row it has no token for)
        for (f, o) in refs.iter().zip(rows) {
            self.frame_emb(f, o);
        }
        (out, n)
    }
}

/// temperature + top-k over `logits` (overwritten)
fn sample(logits: &mut [f32], opt: &Options, rng: &mut u64) -> usize {
    let best = |l: &[f32]| l.iter().enumerate().fold((0, f32::NEG_INFINITY), |a, (i, v)| if *v > a.1 { (i, *v) } else { a });
    let (top, max) = best(logits);
    if opt.temperature <= 0.0 {
        return top;
    }
    let mut cand: Vec<(f32, usize)> = logits.iter().enumerate().filter(|l| l.1.is_finite()).map(|(i, v)| (*v, i)).collect();
    let k = opt.top_k.max(1);
    if cand.len() > k {
        cand.select_nth_unstable_by(k - 1, |a, b| b.0.total_cmp(&a.0));
        cand.truncate(k);
    }
    cand.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    cand.iter_mut().for_each(|c| c.0 = exp((c.0 - max) / opt.temperature));
    // splitmix64
    *rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *rng;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let mut r = (z >> 40) as f32 / (1u64 << 24) as f32 * cand.iter().map(|c| c.0).sum::<f32>();
    for c in &cand {
        r -= c.0;
        if r < 0.0 {
            return c.1;
        }
    }
    top
}

impl Session<'_, '_> {
    /// The next 80 ms of speech (1920 samples, 24 kHz mono, -1 to 1), or `None` when everything has been said. The first call of each
    /// piece of text also reads the prompt.
    pub fn step(&mut self, par: &dyn Par) -> Option<Vec<f32>> {
        let t = self.tts;
        loop {
            if !self.active {
                let text = self.todo.pop()?;
                let (emb, n) = t.prompt(&text, self.lang, &self.opt.voice);
                self.st.pos = 0;
                for b in emb.chunks(MAX_BATCH * DIM) {
                    if par.stop() {
                        return None;
                    }
                    t.talker.forward(par, &mut self.st, b, &mut self.hidden);
                }
                self.cst = t.codec.state();
                self.seen.fill(false);
                self.next = None;
                self.frames = 0;
                // a guard against a generation that never ends: speech takes 2 to 6 frames a token
                self.max_frames = 50 + 12 * n;
                self.active = true;
            }
            if let Some(e) = self.next.take() {
                t.talker.forward(par, &mut self.st, &e, &mut self.hidden);
            }
            if par.stop() {
                return None;
            }
            // the first code
            self.hb.x.copy_from_slice(&self.hidden);
            mul(par, &mut self.hb, 1, &mut [(&t.head, &mut self.logits)]);
            for (l, _) in self.logits.iter_mut().zip(&self.seen).filter(|x| *x.1) {
                *l = if *l > 0.0 { *l / 1.05 } else { *l * 1.05 };
            }
            let eos = self.logits[CODEC_EOS];
            self.logits[2048..].fill(f32::NEG_INFINITY);
            if self.frames >= 2 {
                self.logits[CODEC_EOS] = eos;
            }
            let c0 = sample(&mut self.logits, &self.opt, &mut self.rng);
            if c0 == CODEC_EOS || self.frames >= self.max_frames {
                self.active = false;
                continue;
            }
            self.seen[c0] = true;
            self.frames += 1;

            // the other fifteen
            let mut codes = [0u32; CODES];
            codes[0] = c0 as u32;
            let mut e = vec![0.0f32; 2 * PDIM];
            mul(par, &mut self.hb, 1, &mut [(&t.pred_in, &mut e)]);
            e.iter_mut().zip(t.pred_in_b).for_each(|(e, b)| *e += b);
            t.pemb[0].add_row(c0, &mut e[PDIM..]);
            self.pst.pos = 0;
            for i in 1..CODES {
                t.pred.forward(par, &mut self.pst, &e, &mut self.pb.x);
                let l = &mut self.logits[..2048];
                mul(par, &mut self.pb, 1, &mut [(&t.pheads[i - 1], l)]);
                let c = sample(&mut self.logits[..2048], &self.opt, &mut self.rng);
                codes[i] = c as u32;
                if i < CODES - 1 {
                    e.truncate(PDIM);
                    e.fill(0.0);
                    t.pemb[i].add_row(c, &mut e);
                }
            }
            let mut n = vec![0.0f32; DIM];
            t.frame_emb(&codes, &mut n);
            self.next = Some(n);
            self.codes.push(codes);
            let pcm = t.codec.frame(par, &mut self.cst, &codes);
            debug_assert_eq!(pcm.len(), FRAME);
            return Some(pcm);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_cut_at_sentences() {
        assert_eq!(split("Hi there. It is 3.5 degrees!  Bye", 220), ["Hi there. It is 3.5 degrees! Bye"]);
        assert_eq!(split("One two three. Four five six. Seven.", 19), ["One two three.", "Four five six.", "Seven."]);
        assert_eq!(split("你好。今天天气很好！", 12), ["你好。", "今天天气很好！"]);
        assert!(split(" ... \n ", 100).is_empty());
        assert!(split(&"word ".repeat(200), 100).iter().all(|s| s.len() <= 105));
    }

    #[test]
    fn languages() {
        assert_eq!((language("zh-CN"), language("English"), language("auto")), (Some(2055), Some(2050), None));
        assert_eq!((guess("안녕"), guess("東京です"), guess("hello")), (Some(2064), Some(2058), None));
    }
}
