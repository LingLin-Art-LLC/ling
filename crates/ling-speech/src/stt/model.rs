//! The Whisper network: weights from a `whisper.bin` (tools/convert_whisper.py), encoder, and decoder with a key/value cache.
//!
//! Weights stay fp16 where the caller put them, already packed in panels of 16 outputs. A job of the encoder widens a panel once and uses
//! it for its 48 rows; the decoder (one row at a time) multiplies straight from fp16.
use super::Error;
use crate::simd::{self, Par, Slots, P};
use alloc::{vec, vec::Vec};

/// rows of a matrix one job takes
const CH: usize = 48;
/// width of an attention head in every Whisper
const HD: usize = 64;

/// A packed fp16 weight matrix: panels of 16 outputs, each `k` (inputs) x 16.
#[derive(Clone, Copy)]
struct Mat<'a> {
    d: &'a [u8],
    k: usize,
    n: usize,
}
struct Lin<'a> {
    w: Mat<'a>,
    b: Vec<f32>,
}
struct Norm {
    w: Vec<f32>,
    b: Vec<f32>,
}
struct Attn<'a> {
    ln: Norm,
    q: Lin<'a>,
    k: Lin<'a>,
    v: Lin<'a>,
    out: Lin<'a>,
}
struct Layer<'a> {
    attn: Attn<'a>,
    cross: Option<Attn<'a>>,
    ln: Norm,
    fc1: Lin<'a>,
    fc2: Lin<'a>,
}

pub(crate) struct Model<'a> {
    pub mels: usize,
    pub width: usize,
    heads: usize,
    pub vocab: usize,
    pub audio_ctx: usize,
    pub text_ctx: usize,
    pub eot: u32,
    pub sot: u32,
    pub langs: Vec<[u8; 4]>,
    pub suppress: Vec<u32>,
    words: Vec<u8>,
    word_at: Vec<u32>,
    conv1: Lin<'a>,
    conv2: Lin<'a>,
    enc_pos: Vec<f32>,
    enc: Vec<Layer<'a>>,
    enc_ln: Norm,
    dec_pos: Vec<f32>,
    dec: Vec<Layer<'a>>,
    dec_ln: Norm,
    emb: Mat<'a>,
}

/// What a running transcription borrows from the caller: cores, scratch memory, and the abort / yield callback.
pub(crate) struct Run<'c> {
    par: &'c dyn Par,
    cores: usize,
    slots: Slots,
    scratch: Vec<f32>,
    per: usize,
    abort: &'c mut dyn FnMut() -> bool,
}

impl<'c> Run<'c> {
    pub fn new(m: &Model, par: &'c dyn Par, abort: &'c mut dyn FnMut() -> bool) -> Run<'c> {
        let cores = par.cores().clamp(1, 64);
        // a widened panel (at most 4 x width, or 3 taps x width, inputs) or the scores of CH rows
        let per = (m.width * 4 * 16).max(CH * (m.audio_ctx + 15) / 16 * 16 + CH * 16).next_multiple_of(16);
        Run { par, cores, slots: Slots::new(cores), scratch: vec![0f32; per * cores], per, abort }
    }
    pub fn check(&mut self) -> Result<(), Error> {
        if (self.abort)() {
            Err(Error::Aborted)
        } else {
            Ok(())
        }
    }
    /// jobs in rounds of a few milliseconds; between rounds the caller gets the CPU (and may abort). A job gets a scratch buffer.
    fn jobs(&mut self, n: usize, f: &(dyn Fn(usize, *mut f32) + Sync)) -> Result<(), Error> {
        let round = self.cores * 4;
        let mut at = 0;
        while at < n {
            let m = round.min(n - at);
            let (slots, sp, per) = (&self.slots, P(self.scratch.as_mut_ptr()), self.per);
            let job = move |j: usize| {
                let s = slots.claim();
                f(at + j, sp.at(s * per));
                slots.release(s);
            };
            if m == 1 {
                job(0)
            } else {
                self.par.run(m, &job);
            }
            at += m;
            self.check()?;
        }
        Ok(())
    }
}

/// `out (m x w.n) = x (m x w.k) * w + b`
fn linear(r: &mut Run, x: &[f32], l: &Lin, out: &mut [f32]) -> Result<(), Error> {
    matmul(r, x, &l.w, &l.b, out)
}

fn matmul(r: &mut Run, x: &[f32], w: &Mat, b: &[f32], out: &mut [f32]) -> Result<(), Error> {
    let (k, n, m) = (w.k, w.n, x.len() / w.k);
    assert!(out.len() >= m * n && w.d.len() >= n.div_ceil(16) * k * 32 && (b.is_empty() || b.len() == n));
    let o = P(out.as_mut_ptr());
    let bias = |p: usize| if b.is_empty() { core::ptr::null() } else { b[p * 16..].as_ptr() };
    let panels = n.div_ceil(16);
    let mr = simd::mr();
    if m <= mr {
        // a row or a few: split the panels, at least ~256 K multiplications a job
        let per = (262_144 / (k * 16 * m)).max(1);
        return r.jobs(panels.div_ceil(per), &|j, _| {
            for p in j * per..((j + 1) * per).min(panels) {
                // SAFETY: sizes asserted above; every panel writes its own columns
                unsafe { simd::tile(m, k, x.as_ptr(), k, w.d.as_ptr().add(p * k * 32), true, bias(p), o.at(p * 16), n, (n - p * 16).min(16)) }
            }
        });
    }
    r.jobs(m.div_ceil(CH), &|j, buf| {
        let rows = j * CH..((j + 1) * CH).min(m);
        for p in 0..panels {
            let src = &w.d[p * k * 32..][..k * 32];
            // SAFETY: the scratch holds at least 4 x width x 16 floats and k is at most that wide; jobs write their own rows
            unsafe {
                simd::widen(src.as_chunks::<2>().0, core::slice::from_raw_parts_mut(buf, k * 16));
                let mut i = rows.start;
                while i < rows.end {
                    let h = mr.min(rows.end - i);
                    simd::tile(h, k, x.as_ptr().add(i * k), k, buf as *const u8, false, bias(p), o.at(i * n + p * 16), n, (n - p * 16).min(16));
                    i += h;
                }
            }
        }
    })
}

fn norm(x: &[f32], l: &Norm, out: &mut [f32]) {
    let w = l.w.len();
    for (s, d) in x.chunks_exact(w).zip(out.chunks_exact_mut(w)) {
        simd::layer_norm(s, &l.w, &l.b, d);
    }
}

/// Keys and values of an attention, packed for the GEMM kernels: keys in panels of 16 positions (64 x 16), values as 4 panels a head
/// (position x 16). Rows can be appended, so it is the decoder's cache too.
pub(crate) struct Kv {
    pub len: usize,
    cap: usize,
    k: Vec<f32>,
    v: Vec<f32>,
}

impl Kv {
    fn new(heads: usize, cap: usize) -> Kv {
        let cap = cap.next_multiple_of(16);
        Kv { len: 0, cap, k: vec![0.0; heads * cap * HD], v: vec![0.0; heads * cap * HD] }
    }
    fn push(&mut self, k: &[f32], v: &[f32]) {
        let heads = self.k.len() / self.cap / HD;
        for (k, v) in k.chunks_exact(heads * HD).zip(v.chunks_exact(heads * HD)) {
            let t = self.len;
            assert!(t < self.cap);
            for h in 0..heads {
                let base = h * self.cap * HD;
                for d in 0..HD {
                    self.k[base + t / 16 * 16 * HD + d * 16 + t % 16] = k[h * HD + d];
                    self.v[base + d / 16 * self.cap * 16 + t * 16 + d % 16] = v[h * HD + d];
                }
            }
            self.len += 1;
        }
    }
}

/// `out = softmax(q k^T / 8) v`, head by head
fn attend(r: &mut Run, q: &[f32], kv: &Kv, heads: usize, out: &mut [f32]) -> Result<(), Error> {
    let w = heads * HD;
    let (m, n) = (q.len() / w, kv.len);
    assert!(out.len() >= q.len() && n > 0);
    let ld = n.next_multiple_of(16);
    let parts = m.div_ceil(CH);
    let o = P(out.as_mut_ptr());
    let mr = simd::mr();
    // a short decoder row is too small to hand out
    let group = if m == 1 { heads.div_ceil((n * w / 65_536).max(1)) } else { 1 };
    r.jobs((heads * parts).div_ceil(group), &|j, buf| {
        for j in j * group..((j + 1) * group).min(heads * parts) {
            let (h, rows) = (j / parts, j % parts * CH..((j % parts + 1) * CH).min(m));
            let (kp, vp) = (&kv.k[h * kv.cap * HD..], &kv.v[h * kv.cap * HD..]);
            // SAFETY: the scratch holds CH x ld; every job writes its own rows of its own head
            unsafe {
                for p in 0..ld / 16 {
                    let panel = kp[p * 16 * HD..].as_ptr() as *const u8;
                    let mut i = rows.start;
                    while i < rows.end {
                        let c = mr.min(rows.end - i);
                        simd::tile(c, HD, q.as_ptr().add(i * w + h * HD), w, panel, false, core::ptr::null(), buf.add((i - rows.start) * ld + p * 16), ld, (n - p * 16).min(16));
                        i += c;
                    }
                }
                for i in 0..rows.len() {
                    simd::softmax(core::slice::from_raw_parts_mut(buf.add(i * ld), n), 0.125);
                }
                for p in 0..HD / 16 {
                    let panel = vp[p * kv.cap * 16..].as_ptr() as *const u8;
                    let mut i = rows.start;
                    while i < rows.end {
                        let c = mr.min(rows.end - i);
                        simd::tile(c, n, buf.add((i - rows.start) * ld), ld, panel, false, core::ptr::null(), o.at(i * w + h * HD + p * 16), w, 16);
                        i += c;
                    }
                }
            }
        }
    })
}

// ── loading ──────────────────────────────────────────────────────────────────

struct Loader<'a, 'f> {
    fetch: &'f mut dyn FnMut(u64, usize) -> Result<&'a [u8], Error>,
    table: &'a [u8],
    next: usize,
}

impl<'a> Loader<'a, '_> {
    fn raw(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let e = self.table.get(self.next * 16..self.next * 16 + 16).ok_or(Error::Model("too few tensors"))?;
        self.next += 1;
        let (off, n) = (u64::from_le_bytes(e[..8].try_into().unwrap()), u64::from_le_bytes(e[8..].try_into().unwrap()));
        if n != len as u64 {
            return Err(Error::Model("a tensor has the wrong size"));
        }
        let d = (self.fetch)(off, len)?;
        if d.len() != len {
            return Err(Error::Model("the file ends early"));
        }
        Ok(d)
    }
    fn vec(&mut self, n: usize) -> Result<Vec<f32>, Error> {
        Ok(self.raw(n * 4)?.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect())
    }
    fn mat(&mut self, k: usize, n: usize) -> Result<Mat<'a>, Error> {
        Ok(Mat { d: self.raw(n.div_ceil(16) * k * 32)?, k, n })
    }
    fn lin(&mut self, k: usize, n: usize, bias: bool) -> Result<Lin<'a>, Error> {
        Ok(Lin { w: self.mat(k, n)?, b: if bias { self.vec(n)? } else { Vec::new() } })
    }
    fn norm(&mut self, n: usize) -> Result<Norm, Error> {
        Ok(Norm { w: self.vec(n)?, b: self.vec(n)? })
    }
    fn attn(&mut self, w: usize) -> Result<Attn<'a>, Error> {
        Ok(Attn { ln: self.norm(w)?, q: self.lin(w, w, true)?, k: self.lin(w, w, false)?, v: self.lin(w, w, true)?, out: self.lin(w, w, true)? })
    }
    fn layer(&mut self, w: usize, cross: bool) -> Result<Layer<'a>, Error> {
        Ok(Layer {
            attn: self.attn(w)?,
            cross: if cross { Some(self.attn(w)?) } else { None },
            ln: self.norm(w)?,
            fc1: self.lin(w, 4 * w, true)?,
            fc2: self.lin(4 * w, w, true)?,
        })
    }
}

impl<'a> Model<'a> {
    /// `fetch(offset, len)` gives a piece of the file; every tensor is asked for once, whole (the largest is 53 MB in `base`).
    pub fn load(fetch: &mut dyn FnMut(u64, usize) -> Result<&'a [u8], Error>) -> Result<Model<'a>, Error> {
        let h = fetch(0, 64)?;
        if h.len() != 64 || &h[..8] != b"LINGSTT1" {
            return Err(Error::Model("not a whisper.bin for ling-speech"));
        }
        let u = |i: usize| u32::from_le_bytes(h[8 + i * 4..12 + i * 4].try_into().unwrap());
        let [data, mels, width, heads, n_enc, n_dec, vocab, audio_ctx, text_ctx] = core::array::from_fn(|i| u(i) as usize);
        let (eot, sot, n_lang, n_t, tab) = (u(9), u(10), u(11) as usize, u(12) as usize, u(13) as usize);
        if width != heads * HD || heads == 0 || width > 1280 || mels > 128 || audio_ctx != 1500 || text_ctx > 448 || n_enc > 32 || n_dec > 32 || n_t > 4096 || 64 + n_t * 16 + tab > data || data > 16 << 20 {
            return Err(Error::Model("an unexpected model shape"));
        }
        // (special tokens sit at fixed places after <|startoftranscript|>; see mod.rs)
        if n_lang != 99 || eot + 1 != sot || sot as usize + 106 + 1501 > vocab + 1 || vocab > 60_000 {
            return Err(Error::Model("an unexpected vocabulary"));
        }
        let head = fetch(0, data)?;
        if head.len() != data {
            return Err(Error::Model("the file ends early"));
        }
        let bad = Error::Model("a broken vocabulary table");
        let t = &head[64 + n_t * 16..][..tab];
        let langs = t.get(..n_lang * 4).ok_or(bad.clone())?.as_chunks::<4>().0.to_vec();
        let mut at = n_lang * 4;
        let ns = u32::from_le_bytes(t.get(at..at + 4).ok_or(bad.clone())?.try_into().unwrap()) as usize;
        at += 4;
        let suppress: Vec<u32> = t.get(at..at + ns.min(9999) * 4).ok_or(bad.clone())?.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
        if suppress.iter().any(|s| *s as usize >= vocab) {
            return Err(bad);
        }
        at += ns * 4;
        let (mut words, mut word_at) = (Vec::with_capacity(tab), vec![0u32]);
        for _ in 0..eot {
            let n = *t.get(at).ok_or(bad.clone())? as usize;
            words.extend_from_slice(t.get(at + 1..at + 1 + n).ok_or(bad.clone())?);
            word_at.push(words.len() as u32);
            at += 1 + n;
        }
        let mut l = Loader { fetch, table: &head[64..64 + n_t * 16], next: 0 };
        let w = width;
        let m = Model {
            mels,
            width,
            heads,
            vocab,
            audio_ctx,
            text_ctx,
            eot,
            sot,
            langs,
            suppress,
            words,
            word_at,
            conv1: l.lin(3 * mels, w, true)?,
            conv2: l.lin(3 * w, w, true)?,
            enc_pos: l.vec(audio_ctx * w)?,
            enc: (0..n_enc).map(|_| l.layer(w, false)).collect::<Result<_, _>>()?,
            enc_ln: l.norm(w)?,
            dec_pos: l.vec(text_ctx * w)?,
            dec: (0..n_dec).map(|_| l.layer(w, true)).collect::<Result<_, _>>()?,
            dec_ln: l.norm(w)?,
            emb: l.mat(w, vocab)?,
        };
        Ok(m)
    }

    /// the bytes of a text token (a token can be part of a character)
    pub fn word(&self, t: u32) -> &[u8] {
        if t >= self.eot {
            return &[];
        }
        &self.words[self.word_at[t as usize] as usize..self.word_at[t as usize + 1] as usize]
    }

    fn mlp(&self, r: &mut Run, l: &Layer, x: &mut [f32], a: &mut [f32], wide: &mut [f32]) -> Result<(), Error> {
        let n = x.len();
        norm(x, &l.ln, a);
        linear(r, &a[..n], &l.fc1, wide)?;
        simd::gelu(&mut wide[..4 * n]);
        linear(r, &wide[..4 * n], &l.fc2, a)?;
        simd::add(x, &a[..n]);
        Ok(())
    }

    /// `mel`: 2 x `ctx` frames of `mels`. Gives what the decoder attends to: one `Kv` per decoder layer.
    pub fn encode(&self, r: &mut Run, mel: &[f32], ctx: usize) -> Result<Vec<Kv>, Error> {
        let w = self.width;
        // the two convolutions as matrix products over three neighbouring frames
        let gather = |src: &[f32], c: usize, stride: usize| -> Vec<f32> {
            let n = src.len() / c;
            let mut g = vec![0f32; n.div_ceil(stride) * 3 * c];
            for (i, row) in g.chunks_exact_mut(3 * c).enumerate() {
                for tap in 0..3 {
                    let t = i * stride + tap;
                    if t >= 1 && t <= n {
                        row[tap * c..(tap + 1) * c].copy_from_slice(&src[(t - 1) * c..t * c]);
                    }
                }
            }
            g
        };
        let mut a = vec![0f32; 2 * ctx * w];
        linear(r, &gather(&mel[..2 * ctx * self.mels], self.mels, 1), &self.conv1, &mut a)?;
        simd::gelu(&mut a);
        let mut x = vec![0f32; ctx * w];
        linear(r, &gather(&a, w, 2), &self.conv2, &mut x)?;
        simd::gelu(&mut x);
        simd::add(&mut x, &self.enc_pos[..ctx * w]);
        let n = ctx * w;
        let (mut q, mut k, mut v) = (vec![0f32; n], vec![0f32; n], vec![0f32; n]);
        let mut wide = vec![0f32; 4 * n];
        let mut kv = Kv::new(self.heads, ctx);
        for l in &self.enc {
            norm(&x, &l.attn.ln, &mut a);
            linear(r, &a[..n], &l.attn.q, &mut q)?;
            linear(r, &a[..n], &l.attn.k, &mut k)?;
            linear(r, &a[..n], &l.attn.v, &mut v)?;
            kv.len = 0;
            kv.push(&k, &v);
            attend(r, &q, &kv, self.heads, &mut a)?;
            linear(r, &a[..n], &l.attn.out, &mut v)?;
            simd::add(&mut x, &v);
            self.mlp(r, l, &mut x, &mut a, &mut wide)?;
        }
        drop(wide);
        norm(&x, &self.enc_ln, &mut a);
        let mut out = Vec::with_capacity(self.dec.len());
        for l in &self.dec {
            let c = l.cross.as_ref().expect("decoder layers have one");
            linear(r, &a[..n], &c.k, &mut k)?;
            linear(r, &a[..n], &c.v, &mut v)?;
            let mut kv = Kv::new(self.heads, ctx);
            kv.push(&k, &v);
            out.push(kv);
        }
        Ok(out)
    }

    pub fn cache(&self) -> Vec<Kv> {
        self.dec.iter().map(|_| Kv::new(self.heads, self.text_ctx)).collect()
    }

    /// One token in; with `logits` (vocab long), the scores of the next one out.
    pub fn decode(&self, r: &mut Run, token: u32, own: &mut [Kv], cross: &[Kv], logits: Option<&mut [f32]>) -> Result<(), Error> {
        let w = self.width;
        let pos = own[0].len;
        let t = token as usize;
        let mut x: Vec<f32> = (0..w)
            .map(|d| {
                let i = (t / 16 * w * 16 + d * 16 + t % 16) * 2;
                simd::h2f(u16::from_le_bytes([self.emb.d[i], self.emb.d[i + 1]])) + self.dec_pos[pos * w + d]
            })
            .collect();
        let (mut a, mut q, mut k, mut v, mut wide) = (vec![0f32; w], vec![0f32; w], vec![0f32; w], vec![0f32; w], vec![0f32; 4 * w]);
        for (i, l) in self.dec.iter().enumerate() {
            norm(&x, &l.attn.ln, &mut a);
            linear(r, &a, &l.attn.q, &mut q)?;
            linear(r, &a, &l.attn.k, &mut k)?;
            linear(r, &a, &l.attn.v, &mut v)?;
            own[i].push(&k, &v);
            attend(r, &q, &own[i], self.heads, &mut a)?;
            linear(r, &a, &l.attn.out, &mut v)?;
            simd::add(&mut x, &v);
            let c = l.cross.as_ref().expect("decoder layers have one");
            norm(&x, &c.ln, &mut a);
            linear(r, &a, &c.q, &mut q)?;
            attend(r, &q, &cross[i], self.heads, &mut a)?;
            linear(r, &a, &c.out, &mut v)?;
            simd::add(&mut x, &v);
            self.mlp(r, l, &mut x, &mut a, &mut wide)?;
        }
        if let Some(o) = logits {
            norm(&x, &self.dec_ln, &mut a);
            matmul(r, &a, &self.emb, &[], o)?;
        }
        Ok(())
    }
}
