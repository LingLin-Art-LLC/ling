//! Big songs played straight from the disk: a WAV or FLAC on a data volume (several hundred
//! MB, a 24-bit / 96 kHz album track, a 1 GB recording) is never read or decoded whole. The
//! music library's `music_load` opens it here: the sound store gets a streamed sample
//! (`sfx::file_open`, it knows the whole length so `music_duration` is right) and a green
//! thread keeps ~6 s decoded ahead of the music voice and drops what lies more than ~2 s
//! behind it. `music_seek` inside the decoded window just moves; outside it the sample is
//! emptied at the target and the streamer decodes from there (WAV: straight to the byte,
//! FLAC: its SEEKTABLE, `flac::Reader::seek`). The spectrum taps (`music_fft_groups`,
//! `music_wave`) read the decoded window around the play position like any sample.
//!
//! Why: loading whole, a WAV went through `vfs::read` into one Vec (the heap's biggest block
//! is 64 MiB, so a WAV over that never played), then a second copy as 16-bit; a hi-res FLAC
//! was decoded whole first (seconds of a frozen window, and refused past the free memory).

use crate::codec::{q16, FlacPcm};
use crate::drivers::mediafile::{self, FileSrc};
use crate::drivers::sfx;
use alloc::boxed::Box;
use alloc::vec::Vec;

/// Files smaller than this still load whole (instant seeks, nothing to stream).
const MIN_BYTES: u64 = 24 << 20;
/// Seconds decoded ahead of the voice, and kept behind it (the spectrum's window, a short seek back).
const AHEAD_S: usize = 6;
const KEEP_S: usize = 2;

enum Dec {
    Wav { src: FileSrc, off: u64, len: u64, ch: usize, bits: u16, float: bool, at: u64 },
    Flac(Box<FlacPcm<FileSrc>>),
}

/// The newest stream: older ones that no longer play are released.
static mut NEWEST: usize = usize::MAX;

fn log(m: &str) {
    crate::console_write(alloc::format!("musicstream: {m}\n").as_bytes());
}

/// The data chunk of a RIFF/WAVE file read in pieces: (data offset, length, rate, channels,
/// bits, float). The length is the chunk's own (an over-4 GB "0xFFFFFFFF" is cut at the file end).
fn wav_header(src: &mut FileSrc) -> Option<(u64, u64, u32, usize, u16, bool)> {
    let size = src.len();
    let h = src.read(0, 12)?;
    if h.len() < 12 || &h[0..4] != b"RIFF" || &h[8..12] != b"WAVE" {
        return None;
    }
    let mut off = 12u64;
    let mut fmt: Option<(u32, usize, u16, bool)> = None;
    while off + 8 <= size {
        let c = src.read(off, 8)?;
        let sz = u32::from_le_bytes([c[4], c[5], c[6], c[7]]) as u64;
        let body = off + 8;
        if &c[0..4] == b"fmt " {
            let f = src.read(body, sz.min(40) as usize)?;
            if f.len() < 16 {
                return None;
            }
            let u16le = |o: usize| u16::from_le_bytes([f[o], f[o + 1]]);
            let mut tag = u16le(0);
            if tag == 0xFFFE && f.len() >= 26 {
                tag = u16le(24); // WAVE_FORMAT_EXTENSIBLE: the sub-format GUID's first word
            }
            let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
            fmt = Some((rate, u16le(2) as usize, u16le(14), tag == 3));
        } else if &c[0..4] == b"data" {
            let (rate, ch, bits, float) = fmt?;
            return Some((body, sz.min(size - body), rate, ch, bits, float));
        }
        off = body + sz + (sz & 1);
    }
    None
}

/// Stream `path` when it is a big WAV / FLAC on a data volume; None: load it the usual way.
pub fn open(path: &str) -> Option<usize> {
    let mut src = mediafile::open_source(path)?;
    if !src.is_ranged() || src.len() < MIN_BYTES {
        return None;
    }
    let head = src.read(0, 12)?;
    let (dec, rate, stereo, total) = if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        let (off, len, rate, ch, bits, float) = wav_header(&mut src)?;
        if rate == 0 || !(1..=8).contains(&ch) || !matches!(bits, 8 | 16 | 24 | 32) || (float && bits != 32) {
            return None;
        }
        let bpf = ch as u64 * bits as u64 / 8;
        (Dec::Wav { src, off, len, ch, bits, float, at: 0 }, rate, ch > 1, (len / bpf) as usize)
    } else {
        let d = FlacPcm::open(src)?;
        let total = d.frames() as usize;
        if total == 0 {
            return None; // no length in STREAMINFO: decode it whole as before
        }
        let (rate, stereo) = (d.rate, d.ch == 2);
        (Dec::Flac(Box::new(d)), rate, stereo, total)
    };
    let id = sfx::file_open(rate, stereo, total);
    unsafe { NEWEST = id };
    log(&alloc::format!("{path}: {} Hz {}, {:.1} s, streamed (sound {id})", rate, if stereo { "stereo" } else { "mono" }, total as f64 / rate as f64));
    // a system task: it ends by itself when its sample is released (the app quit, a newer song)
    let t = crate::coro::spawn_owned("music-stream", false, "system", Box::new(move || run(id, dec, rate as usize, stereo)));
    if t == 0 {
        sfx::release(id);
        return None;
    }
    Some(id)
}

/// Decode about a quarter second at the decoder's position; false at the end of the file.
fn decode_some(dec: &mut Dec, rate: usize, stereo: bool, out: &mut Vec<i16>) -> bool {
    match dec {
        Dec::Wav { src, off, len, ch, bits, float, at } => {
            let bps = *bits as usize / 8;
            let bpf = *ch * bps;
            let total = *len / bpf as u64;
            if *at >= total {
                return false;
            }
            let n = ((rate / 4).max(1024) as u64).min(total - *at) as usize;
            let Some(b) = src.read(*off + *at * bpf as u64, n * bpf) else { return false };
            let n = b.len() / bpf;
            let smp = |o: usize| -> i16 {
                let s = &b[o..o + bps];
                match bps {
                    1 => ((s[0] as i16) - 128) << 8,
                    2 => i16::from_le_bytes([s[0], s[1]]),
                    3 => i16::from_le_bytes([s[1], s[2]]),
                    _ if *float => q16(f32::from_le_bytes([s[0], s[1], s[2], s[3]]).clamp(-1.0, 1.0)),
                    _ => i16::from_le_bytes([s[2], s[3]]),
                }
            };
            for i in 0..n {
                let f = i * bpf;
                out.push(smp(f));
                if stereo {
                    out.push(smp(f + bps));
                }
            }
            *at += n as u64;
            n > 0
        },
        Dec::Flac(d) => {
            let more = d.step(8, &mut |l, r| {
                out.push(q16(l));
                if stereo {
                    out.push(q16(r));
                }
            });
            more
        },
    }
}

fn seek_dec(dec: &mut Dec, frame: usize) -> bool {
    match dec {
        Dec::Wav { at, .. } => {
            *at = frame as u64;
            true
        },
        Dec::Flac(d) => d.seek(frame as u64),
    }
}

fn run(id: usize, mut dec: Dec, rate: usize, stereo: bool) {
    let mut gen = 0u32;
    let mut eof = false;
    let mut pcm: Vec<i16> = Vec::with_capacity(rate);
    loop {
        let Some(p) = sfx::file_poll(id) else { break };
        if let Some(w) = p.want {
            gen = p.gen;
            eof = !seek_dec(&mut dec, w);
            continue;
        }
        gen = p.gen;
        // replaced by a newer song and not playing: let it go
        if unsafe { NEWEST } != id && p.at.is_none() {
            sfx::release(id);
            break;
        }
        let at = p.at.unwrap_or(p.base);
        if at > p.base + KEEP_S * rate {
            sfx::stream_trim(id, at - KEEP_S * rate);
        }
        if eof {
            match p.at {
                // repeat one: back to the start once the voice has played it all
                Some(a) if p.looping && a + 2 >= p.end => sfx::file_rewind(id),
                _ if !p.looping && p.open => sfx::stream_close(id),
                _ => crate::coro::sleep_ms(20),
            }
            continue;
        }
        if p.end >= at + AHEAD_S * rate {
            crate::coro::sleep_ms(15);
            continue;
        }
        pcm.clear();
        if !decode_some(&mut dec, rate, stereo, &mut pcm) {
            eof = true;
        }
        if !pcm.is_empty() {
            sfx::file_push(id, gen, &pcm);
        }
        crate::coro::yield_now();
    }
    log(&alloc::format!("sound {id} done"));
}
