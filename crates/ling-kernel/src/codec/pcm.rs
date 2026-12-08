//! Decoded sound held in pieces. The kernel heap is a buddy allocator whose biggest block is
//! 64 MiB (and a request is rounded up to a power of two), so one `Vec` cannot hold a long
//! song: a 7-minute 44.1 kHz stereo track is 74 MB as 16-bit. [`Chunked`] keeps the samples
//! in fixed-size pieces (one piece when it fits, so short sounds cost nothing extra) and
//! indexes like a slice. Streams drop pieces off the front as they are played.

use alloc::vec::Vec;
use core::ops::Index;

/// Bytes per piece: just under 1 MiB so the heap's 8-byte header keeps it in a 1 MiB block.
const PIECE_BYTES: usize = (1 << 20) - 64;
/// The most a single piece may be when the total is known up front (one block of 32 MiB:
/// a 64 MiB block is the heap's whole largest order and often not free).
const ONE_MAX_BYTES: usize = (32 << 20) - 64;

pub struct Chunked<T: Copy> {
    pieces: Vec<Vec<T>>,
    /// Elements per piece (every piece but the last is full).
    per: usize,
    /// Elements dropped off the front of the first piece.
    head: usize,
    len: usize,
}

impl<T: Copy> Default for Chunked<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy> Chunked<T> {
    fn piece_elems() -> usize {
        (PIECE_BYTES / core::mem::size_of::<T>().max(1)).max(1)
    }

    pub fn new() -> Self {
        Chunked { pieces: Vec::new(), per: Self::piece_elems(), head: 0, len: 0 }
    }

    /// Room for `n` elements: one piece when that is small enough, else 1 MiB pieces as they fill.
    pub fn with_total(n: usize) -> Option<Self> {
        let mut c = Self::new();
        if n > 0 && n * core::mem::size_of::<T>() <= ONE_MAX_BYTES {
            let mut v = Vec::new();
            v.try_reserve_exact(n).ok()?;
            c.per = n;
            c.pieces.push(v);
        }
        Some(c)
    }

    /// One piece holding `v` as it is.
    pub fn from_vec(v: Vec<T>) -> Self {
        let per = v.len().max(1);
        let len = v.len();
        Chunked { pieces: alloc::vec![v], per, head: 0, len }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    pub fn get(&self, i: usize) -> Option<&T> {
        if i >= self.len {
            return None;
        }
        let j = self.head + i;
        if self.pieces.len() == 1 {
            return self.pieces[0].get(j);
        }
        self.pieces.get(j / self.per)?.get(j % self.per)
    }

    /// Bytes allocated.
    pub fn bytes(&self) -> usize {
        self.pieces.iter().map(|p| p.capacity() * core::mem::size_of::<T>()).sum()
    }

    /// The samples as one slice when they are in one piece (short sounds, anything loaded whole).
    pub fn as_slice(&self) -> Option<&[T]> {
        match self.pieces.len() {
            0 => Some(&[]),
            1 => Some(&self.pieces[0][self.head..self.head + self.len]),
            _ => None,
        }
    }

    /// The samples copied into one `Vec` (None when that does not fit one allocation).
    pub fn to_vec(&self) -> Option<Vec<T>> {
        let mut v = Vec::new();
        v.try_reserve_exact(self.len).ok()?;
        let mut first = true;
        for p in &self.pieces {
            let s = if first { &p[self.head.min(p.len())..] } else { &p[..] };
            first = false;
            let want = self.len - v.len();
            v.extend_from_slice(&s[..s.len().min(want)]);
        }
        Some(v)
    }

    /// Append; false when the memory for it could not be had (nothing of `x` is then kept).
    pub fn push_slice(&mut self, mut x: &[T]) -> bool {
        let start_len = self.len;
        let start_pieces = self.pieces.len();
        let start_last = self.pieces.last().map(|p| p.len()).unwrap_or(0);
        while !x.is_empty() {
            let need_new = match self.pieces.last() {
                None => true,
                Some(p) => p.len() >= self.per,
            };
            if need_new {
                let mut v = Vec::new();
                if v.try_reserve_exact(self.per).is_err() {
                    // undo what this call added
                    self.pieces.truncate(start_pieces);
                    if let Some(p) = self.pieces.last_mut() {
                        p.truncate(start_last);
                    }
                    self.len = start_len;
                    return false;
                }
                self.pieces.push(v);
            }
            let p = self.pieces.last_mut().unwrap();
            let room = (self.per - p.len()).min(x.len());
            p.extend_from_slice(&x[..room]);
            self.len += room;
            x = &x[room..];
        }
        true
    }

    #[inline(always)]
    pub fn push(&mut self, v: T) -> bool {
        self.push_slice(core::slice::from_ref(&v))
    }

    /// Drop the first `n` elements (a stream's played part); whole pieces are freed.
    pub fn drain_front(&mut self, n: usize) {
        let n = n.min(self.len);
        self.head += n;
        self.len -= n;
        while self.pieces.len() > 1 && self.head >= self.per {
            self.pieces.remove(0);
            self.head -= self.per;
        }
        if self.len == 0 && self.pieces.len() == 1 && self.head >= self.pieces[0].len() {
            // the one piece is used up: start it over
            self.pieces[0].clear();
            self.head = 0;
        }
    }

    /// Give back the unused tail of the last piece.
    pub fn shrink(&mut self) {
        if self.pieces.len() == 1 {
            // one piece: its size is its length, so indexing stays right
            let p = &mut self.pieces[0];
            p.shrink_to_fit();
            self.per = p.len().max(1);
        }
    }
}

impl<T: Copy> Index<usize> for Chunked<T> {
    type Output = T;
    #[inline(always)]
    fn index(&self, i: usize) -> &T {
        let j = self.head + i;
        if self.pieces.len() == 1 {
            return &self.pieces[0][j];
        }
        &self.pieces[j / self.per][j % self.per]
    }
}

/// 2:1 decimation with a windowed-sinc low-pass (cut at a quarter of the input rate), per
/// channel, streaming: 88.2 / 96 / 176.4 / 192 kHz sources become 44.1 / 48 kHz before they
/// are stored (half the memory, and no aliasing from the mixer's linear interpolation).
pub struct Halver {
    ch: usize,
    c: [f32; HALF_TAPS],
    hist: Vec<f32>,
    /// Input frames seen (the phase: every second one makes an output).
    n: u64,
}

const HALF_TAPS: usize = 31;

fn half_coefs() -> [f32; HALF_TAPS] {
    let mut c = [0f32; HALF_TAPS];
    let m = (HALF_TAPS - 1) as f32 / 2.0;
    let mut sum = 0.0;
    for (i, v) in c.iter_mut().enumerate() {
        let x = i as f32 - m;
        let sinc = if x == 0.0 { 0.5 } else { libm::sinf(core::f32::consts::PI * 0.5 * x) / (core::f32::consts::PI * x) };
        // Blackman window
        let w = 0.42 - 0.5 * libm::cosf(2.0 * core::f32::consts::PI * i as f32 / (HALF_TAPS - 1) as f32) + 0.08 * libm::cosf(4.0 * core::f32::consts::PI * i as f32 / (HALF_TAPS - 1) as f32);
        *v = sinc * w;
        sum += *v;
    }
    for v in c.iter_mut() {
        *v /= sum;
    }
    c
}

impl Halver {
    pub fn new(ch: usize) -> Self {
        Halver { ch, c: half_coefs(), hist: alloc::vec![0.0; ch * HALF_TAPS], n: 0 }
    }

    /// One input frame (`ch` samples, -1..1); Some(output frame) every second call.
    #[inline]
    pub fn push(&mut self, frame: &[f32], out: &mut [f32]) -> bool {
        let ch = self.ch;
        // shift the history (31 taps: cheap next to the decode)
        self.hist.copy_within(ch.., 0);
        let at = (HALF_TAPS - 1) * ch;
        self.hist[at..at + ch].copy_from_slice(&frame[..ch]);
        self.n += 1;
        if self.n % 2 == 1 {
            return false;
        }
        for k in 0..ch {
            let mut s = 0.0;
            for (t, &cv) in self.c.iter().enumerate() {
                s += cv * self.hist[t * ch + k];
            }
            out[k] = s;
        }
        true
    }
}
