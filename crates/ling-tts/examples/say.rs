//! Host tool: speak a text into a WAV file and time it, or check the engine against the Python reference.
//!
//!     say <model.bin> <out.wav> <lang> <text> [--threads n] [--seed n] [--temp t] [--voice male | androgynous | female | a description] [--codes out.json] [--portable]
//!     say <model.bin> --bench [--threads n]
//!     say <model.bin> --check <dir>     (files written by tools/reference.py)
use ling_llm::quant::{set_simd, SIMD_AVX2, SIMD_VNNI};
use ling_tts::lm::MAX_BATCH as B;
use ling_tts::{Options, Par, Tts, Voice};
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::Arc;
use std::time::Instant;

/// Worker threads that spin between rounds, like LingOS's worker cores. A round does not wait for a worker that has not taken part in
/// it, so a busy machine that keeps a thread off its core costs less.
struct Pool {
    s: Arc<Shared>,
    threads: usize,
}
type Job = *const (dyn Fn(usize) + Sync);
struct Shared {
    /// the round workers may join, 0 = none
    open: AtomicUsize,
    job: std::cell::UnsafeCell<(Option<Job>, usize)>,
    next: AtomicUsize,
    /// workers inside a round (or looking whether there is one)
    busy: AtomicUsize,
    rounds: AtomicUsize,
    stop: std::sync::atomic::AtomicBool,
}
unsafe impl Sync for Shared {}
unsafe impl Send for Shared {}

impl Pool {
    fn new(threads: usize) -> Pool {
        let s = Arc::new(Shared {
            open: AtomicUsize::new(0),
            job: std::cell::UnsafeCell::new((None, 0)),
            next: AtomicUsize::new(0),
            busy: AtomicUsize::new(0),
            rounds: AtomicUsize::new(0),
            stop: false.into(),
        });
        for _ in 1..threads {
            let s = s.clone();
            std::thread::spawn(move || {
                let (mut seen, mut spins) = (0, 0u32);
                while !s.stop.load(Relaxed) {
                    let r = s.open.load(SeqCst);
                    if r == 0 || r == seen {
                        spins += 1;
                        if spins > 20000 {
                            std::thread::yield_now();
                        } else {
                            std::hint::spin_loop();
                        }
                        continue;
                    }
                    s.busy.fetch_add(1, SeqCst);
                    // still open: the caller now waits for `busy`, so the job stays valid
                    if s.open.load(SeqCst) == r {
                        let (f, n) = unsafe { *s.job.get() };
                        s.work(f.unwrap(), n);
                        (seen, spins) = (r, 0);
                    }
                    s.busy.fetch_sub(1, SeqCst);
                }
            });
        }
        Pool { s, threads }
    }
}
impl Shared {
    fn work(&self, f: Job, n: usize) {
        loop {
            let i = self.next.fetch_add(1, Relaxed);
            if i >= n {
                break;
            }
            unsafe { (*f)(i) };
        }
    }
}
impl Par for Pool {
    fn run(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        // the job outlives the round: this function waits for every worker that joined
        let f: Job = unsafe { std::mem::transmute(f) };
        unsafe { *self.s.job.get() = (Some(f), n) };
        self.s.next.store(0, SeqCst);
        self.s.open.store(self.s.rounds.fetch_add(1, Relaxed) + 1, SeqCst);
        self.s.work(f, n);
        self.s.open.store(0, SeqCst);
        while self.s.busy.load(SeqCst) != 0 {
            std::hint::spin_loop();
        }
    }
    fn cores(&self) -> usize {
        self.threads
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.s.stop.store(true, Relaxed);
    }
}

fn wav(path: &str, pcm: &[f32]) {
    let n = pcm.len() as u32 * 2;
    let mut b = Vec::new();
    b.extend(b"RIFF");
    b.extend((36 + n).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend([16, 0, 0, 0, 1, 0, 1, 0]);
    b.extend(24000u32.to_le_bytes());
    b.extend(48000u32.to_le_bytes());
    b.extend([2, 0, 16, 0]);
    b.extend(b"data");
    b.extend(n.to_le_bytes());
    b.extend(pcm.iter().flat_map(|s| ((s * 32767.0) as i16).to_le_bytes()));
    std::fs::write(path, b).unwrap();
}

fn f32s(p: &str) -> Vec<f32> {
    std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
}

/// Counts the heap, to report what the engine needs besides the file.
struct Heap;
static HEAP: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
unsafe impl std::alloc::GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        PEAK.fetch_max(HEAP.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        std::alloc::System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        HEAP.fetch_sub(l.size(), Relaxed);
        std::alloc::System.dealloc(p, l)
    }
}
#[global_allocator]
static ALLOC: Heap = Heap;

/// signal-to-error ratio in dB
fn snr(want: &[f32], got: &[f32]) -> f64 {
    let s: f64 = want.iter().map(|v| (*v as f64).powi(2)).sum();
    let e: f64 = want.iter().zip(got).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum();
    10.0 * (s / e).log10()
}

fn check(t: &Tts, dir: &str, par: &Pool) {
    let voice = std::fs::read_to_string(format!("{dir}/voice.txt")).unwrap();
    let text = std::fs::read_to_string(format!("{dir}/text.txt")).unwrap();
    let codes: Vec<[u32; 16]> =
        std::fs::read(format!("{dir}/codes.u32")).unwrap().chunks_exact(64).map(|f| std::array::from_fn(|i| u32::from_le_bytes(f[i * 4..i * 4 + 4].try_into().unwrap()))).collect();
    let pre = f32s(&format!("{dir}/pre.f32"));
    let (p, _) = t.prompt(&text, Some(2050), &Voice::Described(voice.clone()));
    println!("prompt: {} positions, reference {}; embeddings {:.1} dB", p.len() / 2048, pre.len() / 2048, snr(&pre, &p));
    assert_eq!(p.len(), pre.len());
    let mut st = t.codec.state();
    let t0 = Instant::now();
    let pcm: Vec<f32> = codes.iter().flat_map(|c| t.codec.frame(par, &mut st, c)).collect();
    println!("codec decoder: {} frames, {:.1} dB against the reference, {:.1} ms a frame", codes.len(), snr(&f32s(&format!("{dir}/wav.f32")), &pcm), t0.elapsed().as_secs_f64() * 1e3 / codes.len() as f64);
    // the reference's codes fed to the talker: how far quantization moves each step's choice
    let want = f32s(&format!("{dir}/hidden.f32"));
    let (mut st, mut h) = (t.talker.state(B), vec![0.0; 2048]);
    p.chunks(B * 2048).for_each(|b| t.talker.forward(par, &mut st, b, &mut h));
    let (mut db, mut kl, mut top, n) = (0.0, 0.0, 0, want.len() / 2048);
    for (i, w) in want.chunks_exact(2048).enumerate() {
        if i > 0 {
            let mut e = vec![0.0; 2048];
            t.frame_emb(&codes[i - 1], &mut e);
            t.talker.forward(par, &mut st, &e, &mut h);
        }
        let probs = |h: &[f32]| {
            let mut l = t.first_code_scores(par, h);
            l.truncate(2048);
            ling_tts::kern::softmax(&mut l);
            l
        };
        let (a, b) = (probs(w), probs(&h));
        let best = |p: &[f32]| (0..p.len()).max_by(|x, y| p[*x].total_cmp(&p[*y]));
        top += (best(&a) == best(&b)) as usize;
        kl += a.iter().zip(&b).map(|(a, b)| if *a > 1e-9 { (a * (a / b.max(1e-12)).ln()) as f64 } else { 0.0 }).sum::<f64>() / n as f64;
        db += snr(w, &h) / n as f64;
    }
    println!("talker on the reference's codes: hidden states {db:.1} dB, first code KL {kl:.4} nats, same best code in {top} of {n} steps");
    let mut s = t.start_with(&text, "en", Options { temperature: 0.0, voice: Voice::Described(voice), ..Options::default() });
    while s.codes.len() < codes.len() && s.step(par).is_some() {}
    let same = s.codes.iter().zip(&codes).take_while(|(a, b)| a == b).count();
    let first = s.codes.iter().zip(&codes).take_while(|(a, b)| a[0] == b[0]).count();
    println!("greedy generation: {} frames, reference {}; the first {same} frames agree in all 16 codes, {first} in the first code", s.codes.len(), codes.len());
}

/// Where a frame's time goes: the talker, the predictor's 15 passes, the codec decoder. Median and best of 60 (on a machine that is
/// busy with other work the best is nearer to what the engine can do).
fn bench(t: &Tts, par: &Pool, map: &[u8]) {
    // the talker and the predictor stream their weights from memory, so this is what bounds them
    let gig = &map[..1 << 30];
    let read = |gig: &[u8]| {
        let t0 = Instant::now();
        par.run(gig.len() >> 18, &|i| {
            let (_, w, _) = unsafe { gig[i << 18..(i + 1) << 18].align_to::<u64>() };
            std::hint::black_box(w.iter().fold(0, |a, b| a ^ b));
        });
        gig.len() as f64 / 1e9 / t0.elapsed().as_secs_f64()
    };
    let mut gb: Vec<f64> = (0..7).map(|_| read(gig)).collect();
    gb.sort_by(f64::total_cmp);
    println!("memory: median {:.0} GB/s, best {:.0} GB/s", gb[3], gb[6]);
    let time = |name: &str, n: usize, per: usize, f: &mut dyn FnMut(usize)| {
        let mut ms: Vec<f64> = (0..n)
            .map(|i| {
                let t0 = Instant::now();
                f(i);
                t0.elapsed().as_secs_f64() * 1e3 / per as f64
            })
            .collect();
        ms.sort_by(f64::total_cmp);
        println!("{name}: median {:.1} ms, best {:.1} ms", ms[n / 2], ms[0]);
    };
    let (mut st, mut pst, mut cst) = (t.talker.state(B), t.pred.state(2), t.codec.state());
    let (mut h, mut ph) = (vec![0.0; 2048], vec![0.0; 1024]);
    let x: Vec<f32> = (0..2048 * B).map(|i| ((i * 37 % 101) as f32 - 50.0) / 500.0).collect();
    time("prompt, a position", 96 / B, B, &mut |_| t.talker.forward(par, &mut st, &x, &mut h));
    time("talker, a frame", 60, 1, &mut |_| t.talker.forward(par, &mut st, &x[..2048], &mut h));
    time("predictor, a frame", 60, 1, &mut |_| {
        pst.pos = 0;
        (0..15).for_each(|i| t.pred.forward(par, &mut pst, &x[..if i == 0 { 2048 } else { 1024 }], &mut ph));
    });
    time("codec decoder, a frame", 60, 1, &mut |i| drop(t.codec.frame(par, &mut cst, &[i as u32 * 30; 16])));
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let opt = |n: &str| a.iter().position(|x| x == n).and_then(|i| a.get(i + 1)).cloned();
    if std::is_x86_feature_detected!("avx2") && !a.iter().any(|x| x == "--portable") {
        set_simd(if std::is_x86_feature_detected!("avx512vnni") && std::is_x86_feature_detected!("avx512vl") { SIMD_VNNI } else { SIMD_AVX2 });
    }
    let map = unsafe { memmap2::Mmap::map(&std::fs::File::open(&a[1]).unwrap()).unwrap() };
    // page everything in, so the timings are the engine's
    std::hint::black_box(map.iter().step_by(4096).fold(0u8, |a, b| a ^ b));
    let t0 = Instant::now();
    let tts = Tts::open(&map).unwrap();
    println!("open: {:.2} s; heap {} MB, {} MB at its peak", t0.elapsed().as_secs_f64(), HEAP.load(Relaxed) >> 20, PEAK.swap(0, Relaxed) >> 20);
    let par = Pool::new(opt("--threads").map_or(8, |n| n.parse().unwrap()));
    if let Some(d) = opt("--check") {
        return check(&tts, &d, &par);
    }
    if a.iter().any(|x| x == "--bench") {
        return bench(&tts, &par, &map);
    }
    let mut o = Options { voice: match opt("--voice").as_deref() { None | Some("female") => Voice::File, Some("male") => Voice::Male, Some("androgynous") => Voice::Androgynous, Some(d) => Voice::Described(d.into()) }, ..Options::default() };
    if let Some(s) = opt("--seed") {
        o.seed = s.parse().unwrap();
    }
    if let Some(t) = opt("--temp") {
        o.temperature = t.parse().unwrap();
    }
    let t0 = Instant::now();
    let mut s = tts.start_with(&a[4], &a[3], o);
    let (mut pcm, mut first, mut worst) = (Vec::new(), 0.0, 0.0f64);
    let mut last = t0;
    while let Some(p) = s.step(&par) {
        if pcm.is_empty() {
            first = t0.elapsed().as_secs_f64();
        } else {
            worst = worst.max(last.elapsed().as_secs_f64());
        }
        last = Instant::now();
        pcm.extend(p);
    }
    let (took, secs) = (t0.elapsed().as_secs_f64(), pcm.len() as f64 / 24000.0);
    println!("{secs:.2} s of speech in {took:.2} s: real-time factor {:.2}; first audio after {first:.2} s, slowest later step {:.0} ms", took / secs, worst * 1e3);
    println!("heap while speaking: {} MB at its peak", PEAK.load(Relaxed) >> 20);
    wav(&a[2], &pcm);
    if let Some(p) = opt("--codes") {
        std::fs::write(p, format!("{:?}", s.codes)).unwrap();
    }
}
