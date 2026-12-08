//! The Qwen3 decoder, used twice: the talker and the code predictor. Inputs are embeddings, the output is the normed hidden state.
use crate::file::File;
use crate::kern::*;
use crate::Error;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use ling_llm::quant::dot_f32;

/// the most positions one `forward` takes
pub const MAX_BATCH: usize = 16;
const HEADS: usize = 16;
const KV_HEADS: usize = 8;
const HD: usize = 128;
const QD: usize = HEADS * HD;
const KD: usize = KV_HEADS * HD;
const EPS: f32 = 1e-6;
const ROPE_BASE: f32 = 1_000_000.0;
/// positions per piece of the KV cache (two 256 KiB blocks a layer): memory follows the length of the utterance
const PIECE: usize = 64;

struct Layer<'a> {
    n1: &'a [f32],
    n2: &'a [f32],
    qn: &'a [f32],
    kn: &'a [f32],
    q: Mat<'a>,
    k: Mat<'a>,
    v: Mat<'a>,
    o: Mat<'a>,
    g: Mat<'a>,
    u: Mat<'a>,
    d: Mat<'a>,
}

pub struct Lm<'a> {
    pub dim: usize,
    ff: usize,
    layers: Vec<Layer<'a>>,
    norm: &'a [f32],
}

/// The KV cache and scratch space. Setting `pos` back forgets the later positions.
pub struct State {
    pub pos: usize,
    /// per layer, per piece: keys and values, `[kv head][position][HD]`
    kv: Vec<Vec<[Vec<f32>; 2]>>,
    rope: Vec<(f32, f32)>,
    x: Vec<f32>,
    h: Batch,
    a: Batch,
    f: Batch,
    q: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    up: Vec<f32>,
    out: Vec<f32>,
    scores: Vec<f32>,
}

impl<'a> Lm<'a> {
    pub(crate) fn open(f: &File<'a>, p: &str, n: usize, dim: usize, ff: usize) -> Result<Lm<'a>, Error> {
        let mut layers = Vec::new();
        for l in 0..n {
            let m = |s: &str, r, c| f.mat(&format!("{p}.{l}.{s}"), r, c);
            let v = |s: &str, n| f.vec(&format!("{p}.{l}.{s}"), n);
            layers.push(Layer {
                n1: v("n1", dim)?,
                n2: v("n2", dim)?,
                qn: v("qn", HD)?,
                kn: v("kn", HD)?,
                q: m("q", QD, dim)?,
                k: m("k", KD, dim)?,
                v: m("v", KD, dim)?,
                o: m("o", dim, QD)?,
                g: m("g", ff, dim)?,
                u: m("u", ff, dim)?,
                d: m("d", dim, ff)?,
            });
        }
        Ok(Lm { dim, ff, layers, norm: f.vec(&format!("{p}.norm"), dim)? })
    }

    pub fn state(&self, batch: usize) -> State {
        State {
            pos: 0,
            kv: self.layers.iter().map(|_| Vec::new()).collect(),
            rope: Vec::new(),
            x: vec![0.0; batch * self.dim],
            h: Batch::new(batch, self.dim),
            a: Batch::new(batch, QD),
            f: Batch::new(batch, self.ff),
            q: vec![0.0; batch * QD],
            k: vec![0.0; batch * KD],
            v: vec![0.0; batch * KD],
            up: vec![0.0; batch * self.ff],
            out: vec![0.0; batch * self.dim],
            scores: Vec::new(),
        }
    }

    /// Run the next `emb.len() / dim` positions; `hidden` gets the last one's normed output.
    pub fn forward(&self, par: &dyn Par, st: &mut State, emb: &[f32], hidden: &mut [f32]) {
        let (e, ff, b) = (self.dim, self.ff, emb.len() / self.dim);
        st.x[..b * e].copy_from_slice(emb);
        let end = st.pos + b;
        for p in st.rope.len() / (HD / 2)..end {
            rope_table(p, ROPE_BASE, HD / 2, &mut st.rope);
        }
        if st.scores.len() < HEADS * end {
            st.scores.resize(HEADS * end.next_multiple_of(PIECE), 0.0);
        }
        for (l, kv) in self.layers.iter().zip(&mut st.kv) {
            if par.stop() {
                return;
            }
            while kv.len() * PIECE < end {
                kv.push([vec![0.0; PIECE * KD], vec![0.0; PIECE * KD]]);
            }
            for t in 0..b {
                rmsnorm(&st.x[t * e..(t + 1) * e], l.n1, EPS, &mut st.h.x[t * e..(t + 1) * e]);
            }
            mul(par, &mut st.h, b, &mut [(&l.q, &mut st.q), (&l.k, &mut st.k), (&l.v, &mut st.v)]);
            for t in 0..b {
                let pos = st.pos + t;
                let cs = &st.rope[pos * HD / 2..(pos + 1) * HD / 2];
                let mut tmp = [0.0f32; HD];
                for q in st.q[t * QD..(t + 1) * QD].chunks_exact_mut(HD) {
                    rmsnorm(q, l.qn, EPS, &mut tmp);
                    rope(&mut tmp, cs);
                    q.copy_from_slice(&tmp);
                }
                let [kp, vp] = &mut kv[pos / PIECE];
                for h in 0..KV_HEADS {
                    let at = (h * PIECE + pos % PIECE) * HD;
                    let src = t * KD + h * HD..t * KD + (h + 1) * HD;
                    let k = &mut kp[at..at + HD];
                    rmsnorm(&st.k[src.clone()], l.kn, EPS, k);
                    rope(k, cs);
                    vp[at..at + HD].copy_from_slice(&st.v[src]);
                }
            }
            // attention: one job a head, unless there is too little to do
            let (q, kv, p0, sn) = (&st.q, &*kv, st.pos, st.scores.len() / HEADS);
            let (sc, out) = (Ptr::new(&mut st.scores), Ptr::new(&mut st.a.x));
            let head = |h: usize| {
                let kh = h / (HEADS / KV_HEADS);
                let at = |i: usize| (kh * PIECE + i % PIECE) * HD;
                for t in 0..b {
                    // SAFETY: each head has its own row of scores and its own slices of the output
                    let (s, o) = unsafe { (sc.slice(h * sn, p0 + t + 1), out.slice(t * QD + h * HD, HD)) };
                    let q = &q[t * QD + h * HD..t * QD + (h + 1) * HD];
                    for (i, s) in s.iter_mut().enumerate() {
                        *s = dot_f32(q, &kv[i / PIECE][0][at(i)..at(i) + HD]) * 0.088_388_35; // 1 / sqrt(HD)
                    }
                    softmax(s);
                    o.fill(0.0);
                    for (i, s) in s.iter().enumerate() {
                        let v = &kv[i / PIECE][1][at(i)..at(i) + HD];
                        o.iter_mut().zip(v).for_each(|(o, v)| *o += s * v);
                    }
                }
            };
            if b * end >= 48 {
                run(par, HEADS, &head);
            } else {
                (0..HEADS).for_each(head);
            }
            mul(par, &mut st.a, b, &mut [(&l.o, &mut st.out)]);
            st.x.iter_mut().zip(&st.out[..b * e]).for_each(|(x, o)| *x += o);
            for t in 0..b {
                rmsnorm(&st.x[t * e..(t + 1) * e], l.n2, EPS, &mut st.h.x[t * e..(t + 1) * e]);
            }
            mul(par, &mut st.h, b, &mut [(&l.g, &mut st.f.x), (&l.u, &mut st.up)]);
            silu_gate(&mut st.f.x[..b * ff], &st.up);
            mul(par, &mut st.f, b, &mut [(&l.d, &mut st.out)]);
            st.x.iter_mut().zip(&st.out[..b * e]).for_each(|(x, o)| *x += o);
        }
        st.pos = end;
        rmsnorm(&st.x[(b - 1) * e..b * e], self.norm, EPS, hidden);
    }
}
