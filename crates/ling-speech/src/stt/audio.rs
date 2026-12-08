//! Getting microphone audio ready: resampling to 16 kHz, finding phrases, and the log-mel spectrogram.
use alloc::{vec, vec::Vec};
use core::f32::consts::PI;

/// Streaming mono resampler from any rate (48000, 44100, 8000 ..) to 16 kHz: a polyphase windowed sinc.
pub struct Resampler {
    up: usize,
    down: usize,
    half: usize,
    table: Vec<f32>, // up phases x (2 * half) taps
    hist: Vec<f32>,
    pos: usize, // where the next output lies after hist[half - 1], in 1/up samples
}

impl Resampler {
    pub fn new(rate: u32) -> Resampler {
        let rate = rate.clamp(4000, 384_000) as usize;
        let (mut a, mut b) = (rate, 16000);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let (up, down) = (16000 / a, rate / a);
        let fc = (16000.0 / rate as f32).min(1.0) * 0.92;
        let half = libm::ceilf(16.0 / fc) as usize;
        let mut table = vec![0f32; up * 2 * half];
        for (ph, row) in table.chunks_exact_mut(2 * half).enumerate() {
            let mut sum = 0.0;
            for (i, t) in row.iter_mut().enumerate() {
                let d = i as f32 - (half as f32 - 1.0) - ph as f32 / up as f32;
                let x = PI * d * fc;
                let w = 0.5 + 0.5 * libm::cosf(PI * (d / half as f32).clamp(-1.0, 1.0));
                *t = w * if libm::fabsf(x) < 1e-6 { 1.0 } else { libm::sinf(x) / x };
                sum += *t;
            }
            row.iter_mut().for_each(|t| *t /= sum);
        }
        Resampler { up, down, half, table, hist: vec![0.0; half - 1], pos: 0 }
    }
    /// Take the next input samples, append the 16 kHz ones they complete (the output runs about 1 ms behind the input).
    pub fn feed(&mut self, x: &[f32], out: &mut Vec<f32>) {
        if self.up == self.down {
            return out.extend_from_slice(x);
        }
        self.hist.extend_from_slice(x);
        let n = 2 * self.half;
        while self.pos / self.up + n <= self.hist.len() {
            let t = &self.table[self.pos % self.up * n..][..n];
            out.push(self.hist[self.pos / self.up..][..n].iter().zip(t).map(|(a, b)| a * b).sum());
            self.pos += self.down;
        }
        let d = (self.pos / self.up).min(self.hist.len());
        self.hist.drain(..d);
        self.pos -= d * self.up;
    }
}

/// Resample a whole clip to 16 kHz.
pub fn resample(x: &[f32], rate: u32) -> Vec<f32> {
    let mut r = Resampler::new(rate);
    let mut out = Vec::with_capacity((x.len() as u64 * 16000 / rate.max(1) as u64) as usize + 16);
    r.feed(x, &mut out);
    if r.up != r.down {
        r.feed(&vec![0.0; r.half], &mut out);
    }
    out
}

const FRAME: usize = 320; // 20 ms

/// How periodic 40 ms are at voice pitch (70 - 400 Hz): 0 = noise, 1 = a steady tone.
fn periodicity(x: &[f32]) -> f32 {
    // 4 kHz is plenty for a pitch
    let mut d = [0f32; 160];
    let n = (x.len() / 4).min(160);
    for (i, v) in d[..n].iter_mut().enumerate() {
        *v = x[i * 4..i * 4 + 4].iter().sum::<f32>() * 0.25;
    }
    let mean = d[..n].iter().sum::<f32>() / n.max(1) as f32;
    d[..n].iter_mut().for_each(|v| *v -= mean);
    let mut best = 0f32;
    for lag in 10..=57usize {
        if lag + 40 > n {
            break;
        }
        let (mut ab, mut aa, mut bb) = (0f32, 1e-9f32, 1e-9f32);
        for i in 0..n - lag {
            ab += d[i] * d[i + lag];
            aa += d[i] * d[i];
            bb += d[i + lag] * d[i + lag];
        }
        best = best.max(ab / libm::sqrtf(aa * bb));
    }
    best
}

/// RMS of a frame after a high-pass (hum and rumble hardly count)
fn level(x: &[f32], last: &mut f32) -> f32 {
    let mut s = 0.0;
    for &v in x {
        let h = v - 0.95 * *last;
        *last = v;
        s += h * h;
    }
    libm::sqrtf(s / x.len().max(1) as f32)
}

#[derive(Clone, Debug)]
pub struct VadConfig {
    /// a frame is loud when it is this many times over the background noise
    pub ratio: f32,
    /// and over this level (RMS after the high-pass, full scale = 1)
    pub floor: f32,
    /// silence that ends a phrase
    pub end_ms: u32,
    /// shortest loud stretch that counts as a phrase
    pub min_ms: u32,
    /// a phrase is cut here at the latest (Whisper's window is 30 s)
    pub max_ms: u32,
    /// sound kept from before the start
    pub pre_ms: u32,
}
impl Default for VadConfig {
    fn default() -> Self {
        VadConfig { ratio: 3.0, floor: 0.0015, end_ms: 700, min_ms: 160, max_ms: 28_000, pre_ms: 300 }
    }
}

/// What [`Vad::feed`] found.
#[derive(Clone, Debug, PartialEq)]
pub enum VadEvent {
    /// somebody started to speak (show "listening")
    Start,
    /// the phrase is over: 16 kHz samples for `Stt::transcribe`
    Phrase(Vec<f32>),
    /// what `Start` announced was only a click or a bump
    Dropped,
}

/// An energy-based phrase detector over 16 kHz mono audio, with an adaptive noise floor.
pub struct Vad {
    cfg: VadConfig,
    buf: Vec<f32>, // the samples since the last whole frame
    keep: Vec<f32>,
    noise: f32,
    last: f32,
    speaking: bool,
    run: u32,   // loud frames in a row while waiting
    loud: u32,  // loud frames in the phrase
    quiet: u32, // quiet frames since the last loud one
    frames: u32,
    level: f32,
}

impl Vad {
    pub fn new(cfg: VadConfig) -> Vad {
        Vad { cfg, buf: Vec::new(), keep: Vec::new(), noise: 0.003, last: 0.0, speaking: false, run: 0, loud: 0, quiet: 0, frames: 0, level: 0.0 }
    }
    pub fn speaking(&self) -> bool {
        self.speaking
    }
    /// the last 20 ms, for a level meter
    pub fn level(&self) -> f32 {
        self.level
    }
    /// Feed any number of samples; `on` gets the events in order.
    pub fn feed(&mut self, x: &[f32], on: &mut dyn FnMut(VadEvent)) {
        self.buf.extend_from_slice(x);
        let buf = core::mem::take(&mut self.buf);
        let mut it = buf.chunks_exact(FRAME);
        for f in &mut it {
            self.frame(f, on);
        }
        self.buf = it.remainder().to_vec();
    }
    /// The microphone was switched off (push to talk released): whatever was being said is the phrase.
    pub fn finish(&mut self, on: &mut dyn FnMut(VadEvent)) {
        if self.speaking {
            let b = core::mem::take(&mut self.buf);
            self.keep.extend_from_slice(&b);
            self.end(on);
        }
        self.buf.clear();
        self.keep.clear();
        self.run = 0;
    }
    fn end(&mut self, on: &mut dyn FnMut(VadEvent)) {
        self.speaking = false;
        self.run = 0;
        let p = core::mem::take(&mut self.keep);
        on(if self.loud * 20 >= self.cfg.min_ms { VadEvent::Phrase(p) } else { VadEvent::Dropped });
    }
    fn frame(&mut self, f: &[f32], on: &mut dyn FnMut(VadEvent)) {
        let l = level(f, &mut self.last);
        self.level = l;
        // the floor drops at once and creeps up (slower while somebody speaks), so a fan that starts is learned in some seconds
        let creep = if self.speaking { 1.003 } else { 1.012 };
        self.noise = if l < self.noise { self.noise * 0.8 + l * 0.2 } else { (self.noise * creep).min(l) }.max(1e-5);
        let ratio = if self.speaking { self.cfg.ratio * 0.6 } else { self.cfg.ratio };
        let loud = l > self.cfg.floor && l > self.noise * ratio;
        self.keep.extend_from_slice(f);
        if !self.speaking {
            self.run = if loud { self.run + 1 } else { 0 };
            if self.run >= 3 {
                self.speaking = true;
                self.loud = self.run;
                self.quiet = 0;
                self.frames = self.run;
                on(VadEvent::Start);
            } else {
                let cap = self.cfg.pre_ms as usize * 16 + 3 * FRAME;
                if self.keep.len() > cap {
                    self.keep.drain(..self.keep.len() - cap);
                }
            }
            return;
        }
        self.frames += 1;
        if loud {
            self.loud += 1;
            self.quiet = 0;
        } else {
            self.quiet += 1;
        }
        if self.quiet * 20 >= self.cfg.end_ms || self.frames * 20 >= self.cfg.max_ms {
            self.end(on);
        }
    }
}

/// What a clip contains.
#[derive(Clone, Copy, Debug, Default)]
pub struct Content {
    /// the loudest 20 ms (RMS after the high-pass)
    pub peak: f32,
    /// milliseconds that stand out from the background
    pub loud_ms: u32,
    /// milliseconds of those with a pitch
    pub voiced_ms: u32,
    /// the loudest over the quietest part
    pub contrast: f32,
}

pub fn content(x: &[f32]) -> Content {
    let mut last = x.first().copied().unwrap_or(0.0);
    let lv: Vec<f32> = x.chunks_exact(FRAME).map(|f| level(f, &mut last)).collect();
    if lv.is_empty() {
        return Content::default();
    }
    let mut s = lv.clone();
    s.sort_unstable_by(|a, b| a.total_cmp(b));
    let (bg, peak) = (s[s.len() / 20], s[s.len() - 1 - s.len() / 100]);
    // a phrase cut without any pause has no background in it: then a tenth of the peak is the bar
    let bar = (bg * 2.0).min(peak * 0.5).max(peak * 0.1);
    let mut c = Content { peak, contrast: peak / bg.max(1e-6), ..Content::default() };
    for (i, l) in lv.iter().enumerate() {
        if *l > bar {
            c.loud_ms += 20;
            if periodicity(&x[i * FRAME..(i * FRAME + 640).min(x.len())]) > 0.6 {
                c.voiced_ms += 20;
            }
        }
    }
    c
}

// ── log-mel ──────────────────────────────────────────────────────────────────

const N_FFT: usize = 400;
pub(crate) const HOP: usize = 160;

/// mixed-radix complex FFT (400 = 2^4 * 5^2) of `n` points of `x` taken with `stride`
fn fft(x: &[(f32, f32)], stride: usize, n: usize, out: &mut [(f32, f32)], tw: &[(f32, f32)]) {
    if n == 1 {
        out[0] = x[0];
        return;
    }
    let r = if n % 5 == 0 { 5 } else { 2 };
    let m = n / r;
    for q in 0..r {
        fft(&x[q * stride..], stride * r, m, &mut out[q * m..(q + 1) * m], tw);
    }
    let step = N_FFT / n;
    for k in 0..m {
        let t: [(f32, f32); 5] = core::array::from_fn(|q| if q < r { out[q * m + k] } else { (0.0, 0.0) });
        for j in 0..r {
            let (mut re, mut im) = t[0];
            for (q, t) in t.iter().enumerate().take(r).skip(1) {
                let w = tw[(q * (k + j * m) * step) % N_FFT];
                re += t.0 * w.0 - t.1 * w.1;
                im += t.0 * w.1 + t.1 * w.0;
            }
            out[j * m + k] = (re, im);
        }
    }
}

/// Slaney-scale triangular filters, as (first bin, weights)
fn filters(n_mels: usize) -> Vec<(usize, Vec<f32>)> {
    let step = libm::log(6.4) / 27.0;
    let hz = |m: f64| if m >= 15.0 { 1000.0 * libm::exp(step * (m - 15.0)) } else { m * 200.0 / 3.0 };
    let top = 15.0 + libm::log(8.0) / step;
    let f = |i: usize| hz(top * i as f64 / (n_mels + 1) as f64);
    (0..n_mels)
        .map(|i| {
            let (a, b, c) = (f(i), f(i + 1), f(i + 2));
            let w: Vec<f32> = (0..=N_FFT / 2).map(|k| k as f64 * 40.0).map(|h| (((h - a) / (b - a)).min((c - h) / (c - b)).max(0.0) * 2.0 / (c - a)) as f32).collect();
            let first = w.iter().position(|v| *v > 0.0).unwrap_or(0);
            let end = w.iter().rposition(|v| *v > 0.0).map_or(first, |e| e + 1);
            (first, w[first..end].to_vec())
        })
        .collect()
}

/// Whisper's log-mel spectrogram as `frames` rows of `n_mels`; frames past the audio are silence.
pub(crate) fn log_mel(x: &[f32], n_mels: usize, frames: usize) -> Vec<f32> {
    let tw: Vec<(f32, f32)> = (0..N_FFT).map(|i| -2.0 * core::f64::consts::PI * i as f64 / N_FFT as f64).map(|a| (libm::cos(a) as f32, libm::sin(a) as f32)).collect();
    let filt = filters(n_mels);
    // reflected at the start, silence after the end
    let at = |i: isize| x.get(i.unsigned_abs()).copied().unwrap_or(0.0);
    let mut mel = vec![-10f32; frames * n_mels];
    let used = frames.min((x.len() + N_FFT / 2) / HOP + 1);
    let mut a = [(0f32, 0f32); N_FFT];
    let mut b = [(0f32, 0f32); N_FFT];
    let mut t = 0;
    while t < used {
        // two real frames in one complex FFT
        for i in 0..N_FFT {
            let w = 0.5 - 0.5 * tw[i].0;
            let p = (t * HOP + i) as isize - (N_FFT / 2) as isize;
            a[i] = (at(p) * w, at(p + HOP as isize) * w);
        }
        fft(&a, 1, N_FFT, &mut b, &tw);
        for which in 0..2 {
            if t + which >= used {
                break;
            }
            let pw = |k: usize| {
                let (p, q) = (b[k], b[(N_FFT - k) % N_FFT]);
                let (re, im) = if which == 0 { (p.0 + q.0, p.1 - q.1) } else { (p.1 + q.1, q.0 - p.0) };
                (re * re + im * im) * 0.25
            };
            for (m, (first, w)) in filt.iter().enumerate() {
                let s: f32 = w.iter().enumerate().map(|(i, w)| w * pw(first + i)).sum();
                mel[(t + which) * n_mels + m] = libm::log10f(s.max(1e-10));
            }
        }
        t += 2;
    }
    let mx = mel.iter().fold(f32::MIN, |a, &b| a.max(b));
    mel.iter_mut().for_each(|v| *v = (v.max(mx - 8.0) + 4.0) / 4.0);
    mel
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tone(hz: f32, rate: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| 0.5 * libm::sin(2.0 * core::f64::consts::PI * hz as f64 * i as f64 / rate as f64) as f32).collect()
    }
    #[test]
    fn resampler() {
        for rate in [48000u32, 44100, 96000, 22050, 8000, 16000] {
            let x = tone(1000.0, rate as f32, rate as usize);
            let whole = resample(&x, rate);
            assert!((whole.len() as i64 - 16000).abs() < 8, "{rate}: {}", whole.len());
            let want = tone(1000.0, 16000.0, 16000);
            let e = whole[200..15000].iter().zip(&want[200..]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(e < 0.01, "{rate}: off by {e}");
            // in small pieces: the same samples
            let mut r = Resampler::new(rate);
            let mut o = Vec::new();
            x.chunks(7).for_each(|c| r.feed(c, &mut o));
            assert!(o.iter().zip(&whole).all(|(a, b)| (a - b).abs() < 1e-5), "{rate} in pieces");
            assert!(o.len() + 40 > whole.len());
        }
        // what 16 kHz cannot hold is gone, not folded down
        let hi = resample(&tone(10500.0, 48000.0, 48000), 48000);
        assert!(hi[100..15900].iter().all(|v| v.abs() < 0.01));
    }
    #[test]
    fn mel_peak() {
        let m = log_mel(&tone(1000.0, 16000.0, 16000), 80, 200);
        let row = &m[50 * 80..51 * 80];
        let best = (0..80).max_by(|a, b| row[*a].total_cmp(&row[*b])).unwrap();
        // 1 kHz is mel 15 of 45.2 -> filter 26 of 81
        assert!((24..=27).contains(&best), "{best}");
        assert!(m[150 * 80..].iter().all(|v| *v == m[199 * 80]));
    }
    fn noise(n: usize, a: f32) -> Vec<f32> {
        let mut s = 1u32;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (s as i32 as f32 / 2147483648.0) * a
            })
            .collect()
    }
    #[test]
    fn phrases() {
        let mut x = noise(16000 * 2, 0.002);
        let word = |x: &mut Vec<f32>, ms: usize| x.extend((0..ms * 16).map(|i| 0.1 * (libm::sinf(i as f32 * 0.05) + libm::sinf(i as f32 * 0.4))));
        word(&mut x, 400);
        x.extend(noise(16 * 300, 0.002)); // a pause inside the phrase
        word(&mut x, 500);
        x.extend(noise(16000 * 2, 0.002));
        word(&mut x, 70); // a bump
        x.extend(noise(16000 * 2, 0.002));
        let mut v = Vad::new(VadConfig::default());
        let mut ev = Vec::new();
        x.chunks(333).for_each(|c| v.feed(c, &mut |e| ev.push(e)));
        assert_eq!(ev.len(), 4);
        let VadEvent::Phrase(p) = &ev[1] else { panic!() };
        let ms = p.len() / 16;
        assert!((2100..2400).contains(&ms), "{ms}"); // 300 before + 1200 + 700 after
        assert_eq!(ev[3], VadEvent::Dropped);
        // steady noise, however loud, is learned
        let mut n = 0;
        let mut v = Vad::new(VadConfig::default());
        v.feed(&noise(16000 * 60, 0.2), &mut |e| n += matches!(e, VadEvent::Phrase(_)) as u32);
        assert!(n <= 1, "{n}");
    }
}
