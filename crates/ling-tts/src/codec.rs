//! The 12 Hz codec decoder: 16 codes in, 1920 samples (80 ms at 24 kHz) out. Every layer is causal, so each keeps the few past rows it
//! looks back on and the frames join without a seam: the output equals decoding the whole utterance at once.
use crate::file::File;
use crate::kern::*;
use crate::Error;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use ling_llm::quant::dot_f32;

/// samples per frame
pub const FRAME: usize = 1920;
/// codes per frame
pub const CODES: usize = 16;
const DIM: usize = 512;
const HEADS: usize = 16;
const HD: usize = 64;
const QD: usize = HEADS * HD;
/// positions a frame attends to, itself included
const WINDOW: usize = 72;

/// one or more same-shaped convolutions (the phases of a transposed one) and their bias
struct Conv<'a> {
    w: Vec<Panels<'a>>,
    bias: &'a [f32],
    dil: usize,
}
struct Snake<'a> {
    a: &'a [f32],
    r: &'a [f32],
}
struct Layer<'a> {
    n1: &'a [f32],
    n2: &'a [f32],
    s1: &'a [f32],
    s2: &'a [f32],
    qkv: Conv<'a>,
    o: Conv<'a>,
    gu: Conv<'a>,
    d: Conv<'a>,
}
struct Up<'a> {
    t: Conv<'a>,
    dw: &'a [f32],
    dwb: &'a [f32],
    ln: &'a [f32],
    lnb: &'a [f32],
    pw1: Conv<'a>,
    pw2: Conv<'a>,
    gamma: &'a [f32],
}
struct Block<'a> {
    s: Snake<'a>,
    t: Conv<'a>,
    res: Vec<(Snake<'a>, Conv<'a>, Snake<'a>, Conv<'a>)>,
}

pub struct Codec<'a> {
    books: &'a [f32],
    pre: Conv<'a>,
    inp: Conv<'a>,
    layers: Vec<Layer<'a>>,
    norm: &'a [f32],
    out: Conv<'a>,
    ups: Vec<Up<'a>>,
    d0: Conv<'a>,
    blocks: Vec<Block<'a>>,
    end_s: Snake<'a>,
    end: Conv<'a>,
}

/// What the layers remember of the frames so far.
pub struct State {
    pos: usize,
    /// per convolution, in the order they run
    hist: Vec<Vec<f32>>,
    dw: [Vec<f32>; 2],
    /// per layer `[head][slot][HD]`, the last [`WINDOW`] positions in a ring
    k: Vec<Vec<f32>>,
    v: Vec<Vec<f32>>,
}

/// Run `c` over the new rows `x`, with the rows before them in `hist` (kept up to date).
fn causal(par: &dyn Par, c: &Conv, hist: &mut Vec<f32>, x: &[f32]) -> Vec<f32> {
    let (ci, width) = (c.w[0].ci, c.w[0].panels * 16);
    let (rows, keep) = (x.len() / ci, (c.w[0].taps - 1) * c.dil * ci);
    let mut out = vec![0.0f32; rows * c.w.len() * width];
    if !c.bias.is_empty() {
        out.chunks_exact_mut(width).for_each(|r| r[..c.bias.len()].copy_from_slice(c.bias));
    }
    if keep == 0 {
        conv(par, &c.w, x, rows, c.dil, &mut out);
    } else {
        hist.resize(keep, 0.0); // silence before the first frame
        hist.extend_from_slice(x);
        conv(par, &c.w, hist, rows, c.dil, &mut out);
        hist.drain(..x.len());
    }
    out
}

fn snake_rows(par: &dyn Par, s: &Snake, x: &mut [f32]) {
    each_row(par, x, s.a.len(), s.a.len(), &|r| snake(r, s.a, s.r));
}

fn gelu(x: f32) -> f32 {
    x * 0.5 * (1.0 + libm::erff(x * core::f32::consts::FRAC_1_SQRT_2))
}

impl<'a> Codec<'a> {
    pub(crate) fn open(f: &File<'a>) -> Result<Codec<'a>, Error> {
        let cv = |n: &str, co: usize, k: usize, ci: usize, dil: usize, bias: bool| -> Result<Conv<'a>, Error> {
            Ok(Conv { w: vec![f.panels(n, co, k, ci)?], bias: if bias { f.vec(&format!("{n}.b"), co)? } else { &[] }, dil })
        };
        let tc = |n: &str, co: usize, k: usize, ci: usize, s: usize| -> Result<Conv<'a>, Error> {
            let w = (0..s).map(|j| f.panels(&format!("{n}.{j}"), co, k, ci)).collect::<Result<_, _>>()?;
            Ok(Conv { w, bias: f.vec(&format!("{n}.b"), co)?, dil: 1 })
        };
        let sn = |n: &str, c: usize| -> Result<Snake<'a>, Error> { Ok(Snake { a: f.vec(&format!("{n}.a"), c)?, r: f.vec(&format!("{n}.r"), c)? }) };
        let mut layers = Vec::new();
        for l in 0..8 {
            let v = |s: &str| f.vec(&format!("c.{l}.{s}"), DIM);
            let c = |s: &str, co, ci| cv(&format!("c.{l}.{s}"), co, 1, ci, 1, false);
            layers.push(Layer {
                n1: v("n1")?,
                n2: v("n2")?,
                s1: v("s1")?,
                s2: v("s2")?,
                qkv: c("qkv", 3 * QD, DIM)?,
                o: c("o", DIM, QD)?,
                gu: c("gu", 2048, DIM)?,
                d: c("d", DIM, 1024)?,
            });
        }
        let mut ups = Vec::new();
        for u in 0..2 {
            let n = |s: &str| format!("c.up{u}.{s}");
            ups.push(Up {
                t: tc(&n("t"), 1024, 1, 1024, 2)?,
                dw: f.vec(&n("dw"), 7 * 1024)?,
                dwb: f.vec(&n("dw.b"), 1024)?,
                ln: f.vec(&n("ln"), 1024)?,
                lnb: f.vec(&n("ln.b"), 1024)?,
                pw1: cv(&n("pw1"), 4096, 1, 1024, 1, true)?,
                pw2: cv(&n("pw2"), 1024, 1, 4096, 1, true)?,
                gamma: f.vec(&n("gamma"), 1024)?,
            });
        }
        let mut blocks = Vec::new();
        for (b, stride) in [8usize, 5, 4, 3].into_iter().enumerate() {
            let (ci, co) = (1536 >> b, 768 >> b);
            let mut res = Vec::new();
            for (r, dil) in [1usize, 3, 9].into_iter().enumerate() {
                let n = |s: &str| format!("c.b{b}.{r}.{s}");
                res.push((sn(&n("s1"), co)?, cv(&n("c1"), co, 7, co, dil, true)?, sn(&n("s2"), co)?, cv(&n("c2"), co, 1, co, 1, true)?));
            }
            blocks.push(Block { s: sn(&format!("c.b{b}.s"), ci)?, t: tc(&format!("c.b{b}.t"), co, 2, ci, stride)?, res });
        }
        Ok(Codec {
            books: f.vec("c.codebooks", CODES * 2048 * DIM)?,
            pre: cv("c.pre", 1024, 3, 512, 1, true)?,
            inp: cv("c.in", DIM, 1, 1024, 1, true)?,
            layers,
            norm: f.vec("c.norm", DIM)?,
            out: cv("c.out", 1024, 1, DIM, 1, true)?,
            ups,
            d0: cv("c.d0", 1536, 7, 1024, 1, true)?,
            blocks,
            end_s: sn("c.end.s", 96)?,
            end: cv("c.end", 1, 7, 96, 1, true)?,
        })
    }

    /// the state before the first frame of an utterance
    pub fn state(&self) -> State {
        let kv = || vec![vec![0.0; WINDOW * QD]; self.layers.len()];
        State { pos: 0, hist: vec![Vec::new(); 80], dw: [Vec::new(), Vec::new()], k: kv(), v: kv() }
    }

    /// The next 80 ms ([`FRAME`] samples at 24 kHz, -1 to 1).
    pub fn frame(&self, par: &dyn Par, st: &mut State, codes: &[u32; CODES]) -> Vec<f32> {
        let mut hist = st.hist.iter_mut();
        let mut run = |c: &Conv, x: &[f32]| causal(par, c, hist.next().expect("80 histories for 71 convolutions"), x);
        let mut z = vec![0.0f32; DIM];
        for (q, c) in codes.iter().enumerate() {
            let at = (q * 2048 + (*c as usize).min(2047)) * DIM;
            z.iter_mut().zip(&self.books[at..at + DIM]).for_each(|(z, b)| *z += b);
        }
        let x = run(&self.pre, &z);
        let mut x = run(&self.inp, &x);

        // the transformer, one position
        let (slot, have) = (st.pos % WINDOW, (st.pos + 1).min(WINDOW));
        let mut cs = Vec::new();
        rope_table(st.pos, 10000.0, HD / 2, &mut cs);
        st.pos += 1;
        let mut h = vec![0.0f32; DIM];
        for (l, (kc, vc)) in self.layers.iter().zip(st.k.iter_mut().zip(&mut st.v)) {
            rmsnorm(&x, l.n1, 1e-5, &mut h);
            let mut qkv = run(&l.qkv, &h);
            let (q, kv) = qkv.split_at_mut(QD);
            let (k, v) = kv.split_at_mut(QD);
            let mut a = vec![0.0f32; QD];
            for hd in 0..HEADS {
                let r = hd * HD..(hd + 1) * HD;
                rope(&mut q[r.clone()], &cs);
                rope(&mut k[r.clone()], &cs);
                let base = hd * WINDOW * HD;
                let at = base + slot * HD;
                kc[at..at + HD].copy_from_slice(&k[r.clone()]);
                vc[at..at + HD].copy_from_slice(&v[r.clone()]);
                let mut s = [0.0f32; WINDOW];
                for (i, s) in s[..have].iter_mut().enumerate() {
                    *s = dot_f32(&q[r.clone()], &kc[base + i * HD..base + (i + 1) * HD]) * 0.125;
                }
                softmax(&mut s[..have]);
                for (i, s) in s[..have].iter().enumerate() {
                    a[r.clone()].iter_mut().zip(&vc[base + i * HD..]).for_each(|(a, v)| *a += s * v);
                }
            }
            let o = run(&l.o, &a);
            x.iter_mut().zip(&o).zip(l.s1).for_each(|((x, o), s)| *x += o * s);
            rmsnorm(&x, l.n2, 1e-5, &mut h);
            let mut gu = run(&l.gu, &h);
            let (g, u) = gu.split_at_mut(1024);
            silu_gate(g, u);
            let o = run(&l.d, g);
            x.iter_mut().zip(&o).zip(l.s2).for_each(|((x, o), s)| *x += o * s);
        }
        rmsnorm(&x, self.norm, 1e-5, &mut h);
        x = run(&self.out, &h);

        // 12.5 -> 50 Hz: twice a doubling and a ConvNeXt block
        for (u, dh) in self.ups.iter().zip(&mut st.dw) {
            x = run(&u.t, &x);
            let rows = x.len() / 1024;
            dh.resize(6 * 1024, 0.0);
            dh.extend_from_slice(&x);
            let mut y = vec![0.0f32; rows * 1024];
            for (t, y) in y.chunks_exact_mut(1024).enumerate() {
                y.copy_from_slice(u.dwb);
                for k in 0..7 {
                    let (w, x) = (&u.dw[k * 1024..(k + 1) * 1024], &dh[(t + k) * 1024..(t + k + 1) * 1024]);
                    y.iter_mut().zip(w).zip(x).for_each(|((y, w), x)| *y += w * x);
                }
                let mean = y.iter().sum::<f32>() / 1024.0;
                let var = y.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / 1024.0;
                let inv = 1.0 / libm::sqrtf(var + 1e-6);
                y.iter_mut().zip(u.ln).zip(u.lnb).for_each(|((y, w), b)| *y = (*y - mean) * inv * w + b);
            }
            dh.drain(..rows * 1024);
            let mut y = run(&u.pw1, &y);
            each_row(par, &mut y, 128, 1500, &|r| r.iter_mut().for_each(|v| *v = gelu(*v)));
            let y = run(&u.pw2, &y);
            for (x, y) in x.chunks_exact_mut(1024).zip(y.chunks_exact(1024)) {
                x.iter_mut().zip(y).zip(u.gamma).for_each(|((x, y), g)| *x += y * g);
            }
        }

        // 50 Hz -> 24 kHz
        x = run(&self.d0, &x);
        for b in &self.blocks {
            snake_rows(par, &b.s, &mut x);
            x = run(&b.t, &x);
            for (s1, c1, s2, c2) in &b.res {
                let mut y = x.clone();
                snake_rows(par, s1, &mut y);
                let mut y = run(c1, &y);
                snake_rows(par, s2, &mut y);
                let y = run(c2, &y);
                x.iter_mut().zip(&y).for_each(|(x, y)| *x += y);
            }
        }
        snake_rows(par, &self.end_s, &mut x);
        // one output channel, the first of the panel's 16 columns
        run(&self.end, &x).chunks_exact(16).map(|r| r[0].clamp(-1.0, 1.0)).collect()
    }
}
