//! Whisper speech-to-text (tiny / base, multilingual) for dictation.
//!
//! ```ignore
//! let stt = Stt::open(bytes)?;                                  // whisper.bin, from tools/convert_whisper.py
//! simd::set_avx2(cpu_and_os_have_it);
//! let mut rs = Resampler::new(48_000);
//! let mut vad = Vad::new(VadConfig::default());
//! // for every microphone buffer:
//! rs.feed(&mic, &mut pcm16k);
//! vad.feed(&pcm16k, &mut |e| if let VadEvent::Phrase(p) = e { queue.push(p) });
//! // for every phrase:
//! let (text, lang) = stt.transcribe(&phrase, Some("en"), &cores, &mut || user_pressed_escape())?;
//! ```
//! Silence and noise give an empty text (see [`Quality`]).
mod audio;
mod model;

pub use crate::simd::{Par, Serial};
pub use audio::{content, resample, Content, Resampler, Vad, VadConfig, VadEvent};

use alloc::{string::String, vec, vec::Vec};
use model::{Kv, Model, Run};

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    /// the abort callback said stop
    Aborted,
    /// the model file is not usable
    Model(&'static str),
    /// Whisper does not know this language code
    Language,
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            Error::Aborted => f.write_str("cancelled"),
            Error::Model(m) => write!(f, "speech model: {m}"),
            Error::Language => f.write_str("the speech model does not know this language"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options<'o> {
    /// `None`: detect. `Some("th")`: that language. `Some("en,th,zh")`: detect, but only among these (much safer on short phrases).
    pub lang: Option<&'o str>,
    /// Seconds of sound the encoder looks at, at least (the clip is padded with silence to this). 30 is what Whisper was trained on;
    /// less is faster in proportion but more error-prone. 0 = the default, 30.
    pub window_secs: u32,
    /// return what was heard even when it looks like a hallucination on noise
    pub keep_doubtful: bool,
}
impl Default for Options<'_> {
    fn default() -> Self {
        Options { lang: None, window_secs: 0, keep_doubtful: false }
    }
}

/// How sure the model was of one window, for diagnostics.
#[derive(Clone, Debug, Default)]
pub struct Quality {
    /// Whisper's probability that nobody speaks
    pub no_speech: f32,
    /// mean log-probability of the tokens
    pub avg_logprob: f32,
    /// how well the text compresses (a loop gives a high number)
    pub compression: f32,
    pub tokens: usize,
    pub lang_prob: f32,
    /// the text was thrown away
    pub rejected: bool,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Transcript {
    pub text: String,
    pub lang: String,
    pub windows: Vec<Quality>,
}

/// Speech-to-text over a converted model. Holds no copy of the weights: they stay in the caller's memory, as fp16.
pub struct Stt<'a> {
    m: Model<'a>,
}

const RATE: usize = 16000;
/// temperatures tried in turn while the answer looks broken
const TEMPS: [f32; 4] = [0.0, 0.2, 0.4, 0.7];

impl<'a> Stt<'a> {
    /// The whole file in memory.
    pub fn open(bytes: &'a [u8]) -> Result<Stt<'a>, Error> {
        Stt::open_parts(&mut |off, len| {
            let off = usize::try_from(off).map_err(|_| Error::Model("the file ends early"))?;
            bytes.get(off..).and_then(|b| b.get(..len)).ok_or(Error::Model("the file ends early"))
        })
    }
    /// The same when the file cannot be one block of memory: `fetch(offset, len)` reads that part somewhere and lends it. It is called
    /// for the 64-byte header, the tables (about 0.5 MB), then once per tensor (147 MB altogether for `base`, the largest 53 MB).
    pub fn open_parts(fetch: &mut dyn FnMut(u64, usize) -> Result<&'a [u8], Error>) -> Result<Stt<'a>, Error> {
        Ok(Stt { m: Model::load(fetch)? })
    }
    /// the language codes the model knows ("en", "zh", "th" ..)
    pub fn languages(&self) -> impl Iterator<Item = &str> + '_ {
        self.m.langs.iter().map(|l| code(l))
    }

    /// 16 kHz mono samples to (text, language code). `abort` is called every few milliseconds on the calling core, so it can also hand
    /// the CPU back to the desktop for a moment; returning true stops with [`Error::Aborted`].
    pub fn transcribe(&self, samples: &[f32], lang: Option<&str>, par: &dyn Par, abort: &mut dyn FnMut() -> bool) -> Result<(String, String), Error> {
        let t = self.transcribe_with(samples, &Options { lang, ..Options::default() }, par, abort)?;
        Ok((t.text, t.lang))
    }

    /// [`Stt::transcribe`] with options, reporting how sure the model was.
    pub fn transcribe_with(&self, samples: &[f32], o: &Options, par: &dyn Par, abort: &mut dyn FnMut() -> bool) -> Result<Transcript, Error> {
        let first = self.m.sot + 1;
        let mut allowed: Vec<u32> = Vec::new();
        for want in o.lang.unwrap_or("").split(',').map(|s| s.trim()).filter(|s| !s.is_empty() && *s != "auto") {
            // "zh-CN", "pt_BR": the part before the region
            let w = want.split(['-', '_']).next().unwrap_or(want);
            allowed.push(first + self.m.langs.iter().position(|l| code(l).eq_ignore_ascii_case(w)).ok_or(Error::Language)? as u32);
        }
        let mut out = Transcript::default();
        if let [one] = allowed[..] {
            out.lang = code(&self.m.langs[(one - first) as usize]).into();
        }
        let c = content(samples);
        if c.peak < 4e-4 || c.loud_ms < 60 {
            return Ok(out); // silence
        }
        let mut r = Run::new(&self.m, par, abort);
        r.check()?;
        for part in windows(samples) {
            let c = content(part);
            if c.peak < 4e-4 || c.loud_ms < 60 {
                continue;
            }
            let (q, lang) = self.window(&mut r, part, o, &allowed, &c)?;
            if !q.rejected && !q.text.is_empty() {
                if !out.text.is_empty() && !matches!(code(&self.m.langs[(lang - first) as usize]), "zh" | "ja" | "th" | "lo" | "km" | "my" | "bo") {
                    out.text.push(' ');
                }
                out.text.push_str(&q.text);
            }
            if !q.rejected && allowed.len() != 1 {
                out.lang = code(&self.m.langs[(lang - first) as usize]).into();
                allowed = vec![lang]; // the rest of a long clip is in the same language
            }
            out.windows.push(q);
        }
        Ok(out)
    }

    fn window(&self, r: &mut Run, x: &[f32], o: &Options, allowed: &[u32], c: &Content) -> Result<(Quality, u32), Error> {
        let m = &self.m;
        // <|startoftranscript|>, 99 languages, translate, transcribe, startoflm, startofprev, nospeech, notimestamps, timestamps ..
        let (first, transcribe, nospeech, notime) = (m.sot + 1, m.sot + 101, m.sot + 104, m.sot + 105);
        let window = if o.window_secs == 0 { 30 } else { o.window_secs.clamp(1, 30) as usize };
        // at least 1 s of silence after the speech, or the model runs on
        let ctx = (window * 50).max(x.len() / 320 + 50).min(m.audio_ctx);
        // quiet microphones: to a sensible level (the features are relative, but the floor is not)
        let peak = x.iter().fold(0f32, |a, b| a.max(libm::fabsf(*b)));
        let gain = if peak < 0.25 { (0.25 / peak.max(1e-6)).min(30.0) } else { 1.0 };
        let scaled: Vec<f32> = x.iter().map(|v| v * gain).collect();
        let mel = audio::log_mel(&scaled, m.mels, ctx * 2);
        drop(scaled);
        r.check()?;
        let cross = m.encode(r, &mel, ctx)?;
        let mut own = m.cache();
        let mut logits = vec![0f32; m.vocab];
        m.decode(r, m.sot, &mut own, &cross, Some(&mut logits))?;
        let mut q = Quality { no_speech: prob(&logits, nospeech as usize), ..Quality::default() };
        // the language
        let pool: Vec<u32> = if allowed.is_empty() { (first..first + m.langs.len() as u32).collect() } else { allowed.to_vec() };
        let best = pool.iter().copied().max_by(|a, b| logits[*a as usize].total_cmp(&logits[*b as usize])).unwrap_or(first);
        let z: f32 = pool.iter().map(|l| libm::expf(logits[*l as usize] - logits[best as usize])).sum();
        q.lang_prob = 1.0 / z;
        m.decode(r, best, &mut own, &cross, None)?;
        m.decode(r, transcribe, &mut own, &cross, None)?;
        m.decode(r, notime, &mut own, &cross, Some(&mut logits))?;
        let start = own[0].len;
        let begin = logits.clone();
        let mut rng = 0x9e37_79b9u32;
        let mut kept: Option<Quality> = None;
        for temp in TEMPS {
            own.iter_mut().for_each(|k| k.len = start);
            logits.copy_from_slice(&begin);
            let t = self.decode_text(r, &mut own, &cross, &mut logits, temp, &mut rng)?;
            let cand = Quality { avg_logprob: t.1, compression: compression(t.0.trim()), tokens: t.2, text: t.0.trim().into(), ..q.clone() };
            let fine = cand.compression <= 2.4 && cand.avg_logprob >= -1.0;
            let silent = cand.no_speech > 0.6;
            let better = kept.as_ref().is_none_or(|k| score(&cand) > score(k));
            if better {
                kept = Some(cand);
            }
            if fine || silent {
                break;
            }
        }
        let mut q = kept.unwrap_or(q);
        q.rejected = !o.keep_doubtful && doubtful(&q, c);
        Ok((q, best))
    }

    /// (text, mean log-probability, tokens)
    fn decode_text(&self, r: &mut Run, own: &mut [Kv], cross: &[Kv], logits: &mut [f32], temp: f32, rng: &mut u32) -> Result<(String, f32, usize), Error> {
        let m = &self.m;
        let (mut bytes, mut sum, mut n) = (Vec::new(), 0f32, 0usize);
        while n < 224 && own[0].len < m.text_ctx {
            // only text tokens and the end: no timestamps, no other specials, none of Whisper's non-speech symbols
            let l = &mut logits[..=m.eot as usize];
            let all = log_sum(l);
            m.suppress.iter().for_each(|s| if *s < m.eot { l[*s as usize] = f32::NEG_INFINITY });
            if n == 0 {
                l[220] = f32::NEG_INFINITY; // a lone blank
                l[m.eot as usize] = f32::NEG_INFINITY;
            }
            let mut best = 0;
            for (i, v) in l.iter().enumerate() {
                if *v > l[best] {
                    best = i;
                }
            }
            if temp > 0.0 {
                let top = l[best];
                let z: f32 = l.iter().map(|v| libm::expf((v - top) / temp)).sum();
                *rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let mut pick = (*rng >> 8) as f32 / 16777216.0 * z;
                for (i, v) in l.iter().enumerate() {
                    pick -= libm::expf((v - top) / temp);
                    if pick <= 0.0 {
                        best = i;
                        break;
                    }
                }
            }
            sum += l[best] - all;
            n += 1;
            if best as u32 == m.eot {
                break;
            }
            bytes.extend_from_slice(m.word(best as u32));
            // a loop: no need to wait for its 224 tokens
            if n % 24 == 0 && compression(&String::from_utf8_lossy(&bytes)) > 3.0 {
                break;
            }
            m.decode(r, best as u32, own, cross, Some(logits))?;
        }
        let text: String = String::from_utf8_lossy(&bytes).chars().filter(|c| *c != char::REPLACEMENT_CHARACTER).collect();
        Ok((text, sum / n.max(1) as f32, n))
    }
}

fn code(l: &[u8; 4]) -> &str {
    core::str::from_utf8(l).unwrap_or("").trim_end_matches('\0')
}

fn log_sum(l: &[f32]) -> f32 {
    let top = l.iter().fold(f32::MIN, |a, b| a.max(*b));
    top + libm::logf(l.iter().map(|v| libm::expf(v - top)).sum())
}
fn prob(l: &[f32], i: usize) -> f32 {
    libm::expf(l[i] - log_sum(l))
}
fn score(q: &Quality) -> f32 {
    q.avg_logprob - if q.compression > 2.4 { 2.0 } else { 0.0 }
}

/// What Whisper says when nobody speaks: lines from the ends of subtitled videos. Compared without case and punctuation.
const PHANTOMS: &[&str] = &[
    "you", "thank you", "thanks", "thanks for watching", "thank you for watching", "thank you very much", "thank you so much", "bye", "bye bye", "so", "the", "oh", "okay", "i", "a", "hmm", "mm", "uh",
    "please subscribe", "subscribe", "thank you so much for watching", "thank you very much for watching", "ご視聴ありがとうございました", "ありがとうございました", "おやすみなさい", "チャンネル登録をお願いいたします", "谢谢大家", "谢谢", "谢谢观看", "請不吝點贊訂閱轉發打賞支持明鏡與點點欄目",
    "字幕由amaraorg社区提供", "字幕志愿者李宗盛", "시청해주셔서감사합니다", "감사합니다", "구독과좋아요부탁드립니다", "ขอบคุณครับ", "ขอบคุณที่รับชม", "продолжение следует", "субтитры сделал dimatorzok", "untertitel der amaraorgcommunity", "sous-titres réalisés par la communauté damaraorg",
];

fn phantom(t: &str) -> bool {
    let plain = |s: &str| -> String { s.chars().filter(|c| c.is_alphanumeric() || ('\u{e00}'..'\u{e80}').contains(c)).flat_map(|c| c.to_lowercase()).collect() };
    let p = plain(t);
    p.is_empty() || PHANTOMS.iter().any(|x| plain(x) == p)
}

/// Is this text a hallucination on silence, noise or music?
fn doubtful(q: &Quality, c: &Content) -> bool {
    if q.text.is_empty() || q.compression > 2.4 || !q.text.chars().any(|c| c.is_alphanumeric()) {
        return true;
    }
    // sound without any pitch (a fan, keys, hiss, but also whispering) has to convince
    let voiced = c.voiced_ms >= 100;
    let bar = if voiced { -1.0 } else { -0.7 };
    if q.avg_logprob < -1.3 || (q.no_speech > 0.6 && q.avg_logprob < bar) || (!voiced && q.no_speech > 0.6) {
        return true;
    }
    phantom(&q.text) && (q.no_speech > 0.5 || !voiced || q.avg_logprob < -0.8)
}

/// Text length over the size a simple LZ77 coder would need: about what zlib gives on the few hundred bytes of a window.
fn compression(t: &str) -> f32 {
    let b = t.as_bytes();
    let (mut i, mut cost) = (0, 11f32);
    while i < b.len() {
        let mut best = 0;
        for j in 0..i {
            let mut n = 0;
            while i + n < b.len() && n < 258 && b[j + n] == b[i + n] {
                n += 1;
            }
            best = best.max(n);
        }
        if best >= 4 {
            cost += 2.3;
            i += best;
        } else {
            cost += 0.85;
            i += 1;
        }
    }
    b.len() as f32 / cost
}

/// Cut a long clip into pieces of at most 29 s, at its quietest moments.
fn windows(x: &[f32]) -> Vec<&[f32]> {
    let mut out = Vec::new();
    let mut rest = x;
    while rest.len() > 29 * RATE {
        let energy = |i: usize| rest[i..i + RATE / 5].iter().map(|v| v * v).sum::<f32>();
        let cut = (18 * RATE..(28 * RATE)).step_by(RATE / 20).min_by(|a, b| energy(*a).total_cmp(&energy(*b))).unwrap_or(28 * RATE) + RATE / 10;
        let (a, b) = rest.split_at(cut);
        out.push(a);
        rest = b;
    }
    out.push(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loops_compress() {
        assert!(compression("Use only the white inner stalks, serve with a cream dressing.") < 1.5);
        assert!(compression(&"and then ".repeat(20)) > 3.0);
        assert!(compression("") < 0.1);
    }
    #[test]
    fn phantoms() {
        assert!(phantom(" Thank you for watching!"));
        assert!(phantom("ご視聴ありがとうございました。"));
        assert!(!phantom("thank you for the cake"));
    }
    #[test]
    fn cuts_at_the_pause() {
        let mut x = vec![0.1f32; 40 * RATE];
        x[22 * RATE..22 * RATE + 8000].fill(0.0);
        let w = windows(&x);
        assert_eq!(w.len(), 2);
        assert!((22 * RATE..23 * RATE).contains(&w[0].len()));
        assert_eq!(w[0].len() + w[1].len(), x.len());
    }
    #[test]
    fn junk_is_refused() {
        assert!(Stt::open(b"").is_err());
        assert!(Stt::open(&[0; 4096]).is_err());
        let mut h = vec![0xffu8; 4096];
        h[..8].copy_from_slice(b"LINGSTT1");
        assert!(Stt::open(&h).is_err());
    }
}
