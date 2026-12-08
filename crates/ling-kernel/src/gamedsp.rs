//! The pure parts of [`crate::gamekit`] (no kernel state, host-tested): sung-pitch detection,
//! note names and Standard MIDI Files as timed notes. Ports of ling-music's pitch.rs, note.rs
//! and midi.rs (which need std).

use alloc::string::String;
use alloc::vec::Vec;

/// One MIDI note: start and length in seconds, key number.
#[derive(Clone, Copy, Debug)]
pub struct Note {
    pub time: f64,
    pub dur: f64,
    pub key: u8,
}

/// The fundamental of a mono 48 kHz window (55..1000 Hz), 0 when quiet or unpitched.
/// McLeod's normalized autocorrelation as in ling-music, on every second sample (each pair
/// averaged): a quarter of the work, about 1 M multiplies for a 3072-sample window.
pub fn pitch_48k(win: &[f32]) -> f32 {
    let s: Vec<f32> = win.chunks_exact(2).map(|p| (p[0] + p[1]) * 0.5).collect();
    let n = s.len();
    if n < 256 {
        return 0.0;
    }
    // (a microphone's DC offset would look like a perfect period)
    let mean = s.iter().sum::<f32>() / n as f32;
    let s: Vec<f32> = s.iter().map(|x| x - mean).collect();
    let rms = libm::sqrtf(s.iter().map(|x| x * x).sum::<f32>() / n as f32);
    if rms < 2e-3 {
        return 0.0;
    }
    const RATE: f32 = 24_000.0;
    let lo = (RATE / 1000.0) as usize - 1;
    let hi = ((RATE / 55.0) as usize + 1).min(n / 2);
    if hi <= lo + 2 {
        return 0.0;
    }
    let mut nsdf = alloc::vec![0.0f32; hi + 1];
    for lag in lo..=hi {
        let (mut ac, mut m) = (0.0f32, 0.0f32);
        for (a, b) in s[..n - lag].iter().zip(&s[lag..]) {
            ac += a * b;
            m += a * a + b * b;
        }
        nsdf[lag] = if m > 0.0 { 2.0 * ac / m } else { 0.0 };
    }
    let top = nsdf[lo..=hi].iter().cloned().fold(0.0f32, f32::max);
    if top < 0.5 {
        return 0.0;
    }
    let Some(l) = (lo + 1..hi).find(|&l| nsdf[l] > top * 0.85 && nsdf[l] >= nsdf[l - 1] && nsdf[l] >= nsdf[l + 1]) else { return 0.0 };
    let (y0, y1, y2) = (nsdf[l - 1], nsdf[l], nsdf[l + 1]);
    let d = y0 - 2.0 * y1 + y2;
    let shift = if d.abs() > 1e-9 { 0.5 * (y0 - y2) / d } else { 0.0 };
    RATE / (l as f32 + shift)
}

/// "A#3" for a frequency; "" for none.
pub fn note_name(hz: f64) -> String {
    const N: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    if !(hz > 0.0) {
        return String::new();
    }
    let m = libm::round(69.0 + 12.0 * libm::log2(hz / 440.0)) as i32;
    alloc::format!("{}{}", N[m.rem_euclid(12) as usize], m.div_euclid(12) - 1)
}

/// The notes of a .mid file in start order, through its tempo map; None: not a readable file.
pub fn midi_notes(b: &[u8]) -> Option<Vec<Note>> {
    if b.len() < 14 || &b[..4] != b"MThd" {
        return None;
    }
    let be32 = |o: usize| b.get(o..o + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]) as usize);
    let div = u16::from_be_bytes([b[12], b[13]]);
    if div == 0 || div & 0x8000 != 0 {
        return None; // SMPTE timing
    }
    let mut tempo: Vec<(u64, u32)> = Vec::new();
    // (start tick, end tick, key)
    let mut raw: Vec<(u64, u64, u8)> = Vec::new();
    let mut off = 8usize.checked_add(be32(4)?)?;
    while let Some(len) = be32(off.checked_add(4)?) {
        let start = off + 8;
        let end = start.saturating_add(len).min(b.len());
        if &b[off..off + 4] == b"MTrk" {
            track(&b[start..end], &mut tempo, &mut raw);
        }
        off = end;
    }
    tempo.sort_by_key(|t| t.0);
    if tempo.first().map_or(true, |t| t.0 != 0) {
        tempo.insert(0, (0, 500_000));
    }
    let secs = |tick: u64| -> f64 {
        let mut s = 0.0;
        for (i, &(at, us)) in tempo.iter().enumerate() {
            if at >= tick {
                break;
            }
            let to = tempo.get(i + 1).map_or(u64::MAX, |t| t.0).min(tick);
            s += (to - at) as f64 / div as f64 * us as f64 / 1e6;
        }
        s
    };
    raw.sort();
    Some(raw.iter().map(|&(a, z, key)| Note { time: secs(a), dur: secs(z) - secs(a), key }).collect())
}

/// One MTrk body; a damaged one ends where it stops making sense.
fn track(t: &[u8], tempo: &mut Vec<(u64, u32)>, raw: &mut Vec<(u64, u64, u8)>) -> Option<()> {
    fn vlq(t: &[u8], i: &mut usize) -> Option<usize> {
        let mut v = 0usize;
        for _ in 0..4 {
            let x = *t.get(*i)?;
            *i += 1;
            v = v << 7 | (x & 0x7f) as usize;
            if x < 0x80 {
                break;
            }
        }
        Some(v)
    }
    let (mut i, mut tick, mut status) = (0usize, 0u64, 0u8);
    // sounding notes: (channel, key, start)
    let mut on: Vec<(u8, u8, u64)> = Vec::new();
    while i < t.len() {
        tick += vlq(t, &mut i)? as u64;
        let mut s = *t.get(i)?;
        if s >= 0x80 {
            i += 1;
            if s < 0xF0 {
                status = s;
            }
        } else {
            s = status; // running status
        }
        match s {
            0xFF => {
                let kind = *t.get(i)?;
                i += 1;
                let n = vlq(t, &mut i)?;
                let d = t.get(i..i + n)?;
                if kind == 0x51 && n == 3 {
                    tempo.push((tick, (d[0] as u32) << 16 | (d[1] as u32) << 8 | d[2] as u32));
                }
                i += n;
            },
            0xF0 | 0xF7 => i += vlq(t, &mut i)?,
            0x80..=0xEF => {
                let key = *t.get(i)?;
                i += 1;
                let kind = s >> 4;
                let ch = s & 15;
                if kind == 0xC || kind == 0xD {
                    continue;
                }
                let vel = *t.get(i)?;
                i += 1;
                if kind == 9 && vel > 0 {
                    on.push((ch, key, tick));
                } else if kind == 8 || kind == 9 {
                    if let Some(k) = on.iter().rposition(|n| n.0 == ch && n.1 == key) {
                        raw.push((on.remove(k).2, tick, key));
                    }
                }
            },
            _ => return None,
        }
    }
    Some(())
}
