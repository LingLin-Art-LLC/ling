//! stt <whisper.bin> [--lang en] [--cores N] [--window S] [--sse] [--quiet] a.wav b.wav ..   (PCM16 wav, any rate, mono or stereo)
use ling_speech::{
    simd,
    stt::{resample, Options, Stt},
};
use std::time::Instant;

fn wav(p: &str) -> (Vec<f32>, u32) {
    let b = std::fs::read(p).expect(p);
    let (mut at, mut ch, mut rate) = (12, 1usize, 16000);
    loop {
        let n = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
        let d = &b[at + 8..(at + 8 + n).min(b.len())];
        match &b[at..at + 4] {
            b"fmt " => {
                ch = d[2] as usize;
                rate = u32::from_le_bytes(d[4..8].try_into().unwrap());
            }
            b"data" => return (d.chunks_exact(2 * ch).map(|f| f.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0).sum::<f32>() / ch as f32).collect(), rate),
            _ => {}
        }
        at += 8 + n + (n & 1);
    }
}

fn main() {
    let mut a = std::env::args().skip(1);
    let model = a.next().expect("usage: stt whisper.bin [options] x.wav ..");
    let (mut lang, mut cores, mut window, mut quiet, mut keep, mut sse) = (None, 8, 0, false, false, false);
    let mut files = vec![];
    while let Some(x) = a.next() {
        match x.as_str() {
            "--lang" => lang = a.next(),
            "--cores" => cores = a.next().unwrap().parse().unwrap(),
            "--window" => window = a.next().unwrap().parse().unwrap(),
            "--quiet" => quiet = true,
            "--keep" => keep = true,
            "--sse" => sse = true,
            _ => files.push(x),
        }
    }
    if !sse {
        simd::detect();
    }
    let bytes = std::fs::read(model).unwrap();
    let t = Instant::now();
    let stt = Stt::open(&bytes).expect("model");
    eprintln!("open {:.0} ms, avx2 {}, {cores} cores", t.elapsed().as_secs_f64() * 1e3, simd::avx2());
    let pool = simd::Threads::new(cores);
    for f in files {
        let (x, rate) = wav(&f);
        let t = Instant::now();
        let x = resample(&x, rate);
        let (mut last, mut gap) = (Instant::now(), 0f64);
        let o = Options { lang: lang.as_deref(), window_secs: window, keep_doubtful: keep };
        let r = stt
            .transcribe_with(&x, &o, &pool, &mut || {
                gap = gap.max(last.elapsed().as_secs_f64());
                last = Instant::now();
                false
            })
            .unwrap();
        let name = f.rsplit(['/', '\\']).next().unwrap().trim_end_matches(".wav");
        println!("{name}\t{}\t{:.0}\t{}", r.lang, t.elapsed().as_secs_f64() * 1e3, r.text);
        if !quiet {
            eprintln!("    {:?} longest gap {:.1} ms", r.windows, gap * 1e3);
        }
    }
}
