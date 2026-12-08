//! say <out.wav> [--rate 190] [--pitch 115] text ..      one text into a wav (and the phonemes on the screen)
//! say --list <lines.txt> <folder> [--rate ..]           every line into folder/q00.wav ..
use ling_speech::quick::{phonemes, speak, Lang, Opts, RATE};
use std::time::Instant;

fn save(path: &str, text: &str, o: &Opts) {
    let t = Instant::now();
    let mut it = speak(text, o);
    let mut x = it.next().unwrap_or_default();
    let first = t.elapsed();
    it.for_each(|c| x.extend(c));
    let (all, peak) = (t.elapsed(), x.iter().fold(0f32, |a, b| a.max(b.abs())));
    let rms = (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt();
    println!("{text}: {}\n    {:.2} s, first chunk {:.0} us, all {:.2} ms, peak {peak:.2} rms {rms:.3}", phonemes(text), x.len() as f32 / RATE as f32, first.as_secs_f64() * 1e6, all.as_secs_f64() * 1e3);
    let n = x.len() as u32 * 2;
    let mut w = Vec::new();
    w.extend(b"RIFF");
    w.extend((36 + n).to_le_bytes());
    w.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    w.extend(RATE.to_le_bytes());
    w.extend((RATE * 2).to_le_bytes());
    w.extend(b"\x02\0\x10\0data");
    w.extend(n.to_le_bytes());
    x.iter().for_each(|v| w.extend(((v.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()));
    std::fs::write(path, w).unwrap();
}

fn main() {
    let mut o = Opts::default();
    let mut a = std::env::args().skip(1);
    let mut rest = vec![];
    while let Some(x) = a.next() {
        match x.as_str() {
            "--rate" => o.rate = a.next().unwrap().parse().unwrap(),
            "--voice" => o = o.voice(a.next().unwrap().parse().unwrap()),
            "--lang" => o.lang = Lang::from_code(&a.next().unwrap()),
            "--pitch" => o.pitch = a.next().unwrap().parse().unwrap(),
            _ => rest.push(x),
        }
    }
    if rest[0] == "--ipa" {
        println!("{}", ling_speech::quick::ipa(o.lang.unwrap(), &rest[1..].join(" ")));
    } else if rest[0] == "--list" {
        for (i, l) in std::fs::read_to_string(&rest[1]).unwrap().lines().filter(|l| !l.is_empty()).enumerate() {
            save(&format!("{}/q{i:02}.wav", rest[2]), l, &o);
        }
    } else {
        save(&rest[0], &rest[1..].join(" "), &o);
    }
}
