//! Compressed audio for the sound store (`drivers::sfx`): Ogg Vorbis, MP3 and FLAC,
//! decoded into interleaved 16-bit PCM when a file is loaded. FLAC is decoded frame by
//! frame through [`FlacPcm`] (from memory or a file read in pieces), into [`pcm::Chunked`]
//! storage, so a long or hi-res file never needs one allocation over the heap's 64 MiB block.
//! Every FLAC consumer goes through here: the sound store (`music_load`, `sound_load`,
//! `audio_bgm`, Horizon's `hx_audio_*`), LingStationX's audio clips (`lingdaw::rec`), and the
//! media player's FLAC-in-MKV / MP4 tracks (`flac::Packets`).

pub mod flac;
pub mod flac_enc;
pub mod pcm;
pub mod vorbis;

use alloc::vec::Vec;

/// What kind of audio file the bytes are, by their magic.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        Some("ogg")
    } else if flac::is_flac(bytes) {
        // also with ID3v2 tags in front (taggers that treat FLAC like MP3)
        Some("flac")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some("wav")
    } else if (bytes.len() >= 10 && &bytes[..3] == b"ID3") || ling_mpa::frame_info(bytes).is_some() {
        // MPEG audio (MP3 / MP2), with or without an ID3v2 tag
        Some("mp3")
    } else {
        None
    }
}

/// Decode an Ogg Vorbis, MP3 or FLAC file whole: (rate, channels 1-2, interleaved i16).
/// (The sound store and LingStationX decode FLAC through [`FlacPcm`] instead: no size limit.)
pub fn decode(bytes: &[u8]) -> Option<(u32, u8, Vec<i16>)> {
    let (rate, ch, pcm) = match sniff(bytes)? {
        "ogg" => vorbis::decode(bytes)?,
        "flac" => flac::decode(bytes)?,
        "mp3" => {
            let (r, c, p) = ling_mpa::decode_file(bytes)?;
            (r, c as u8, p)
        },
        _ => return None,
    };
    if ch == 0 || rate == 0 {
        return None;
    }
    if ch <= 2 {
        return Some((rate, ch, pcm));
    }
    // more channels: keep front left / right
    let n = ch as usize;
    let mut st = Vec::with_capacity(pcm.len() / n * 2);
    for f in pcm.chunks_exact(n) {
        st.push(f[0]);
        st.push(f[1]);
    }
    Some((rate, 2, st))
}

// ── FLAC to mixer-ready PCM ──────────────────────────────────────────────────

/// Heap bytes a decoded sound may take: what is free now, less 256 MiB for everything else.
pub fn pcm_budget() -> usize {
    (crate::mm::frame::free_frame_count() * 4096).saturating_sub(256 << 20)
}

/// A FLAC stream decoded to one or two channels of -1..1 frames: more than two channels are
/// folded down to stereo, 88.2 kHz and up halved (once or twice, a windowed-sinc low-pass
/// first) to 44.1 / 48 kHz -- the mixer runs at 48 kHz, and a 96 kHz song held at full rate
/// would take twice the memory for sound nobody hears.
pub struct FlacPcm<S: flac::Source> {
    r: flac::Reader<S>,
    /// Output rate and channels (1 or 2).
    pub rate: u32,
    pub ch: usize,
    halve: Vec<pcm::Halver>,
}

impl<S: flac::Source> FlacPcm<S> {
    pub fn open(src: S) -> Option<Self> {
        let r = flac::Reader::open(src)?;
        let ch = if r.info.channels == 1 { 1 } else { 2 };
        let (mut rate, mut n) = (r.info.rate, 0);
        while rate >= 88_200 {
            rate /= 2;
            n += 1;
        }
        let halve = (0..n).map(|_| pcm::Halver::new(ch)).collect();
        Some(FlacPcm { r, rate, ch, halve })
    }

    pub fn info(&self) -> flac::StreamInfo {
        self.r.info
    }

    /// Output frames the whole stream makes (0: unknown).
    pub fn frames(&self) -> u64 {
        self.r.info.total >> self.halve.len()
    }

    /// Decode it all: `emit(l, r)` for each output frame (r == l for mono) until it returns
    /// false (out of memory: then None); `tick()` every 16 FLAC frames (a coroutine yields).
    /// Some(frames emitted), None when nothing decoded.
    pub fn run(&mut self, tick: &mut dyn FnMut(), emit: &mut dyn FnMut(f32, f32) -> bool) -> Option<u64> {
        let bps = self.r.info.bps;
        let scale = 1.0 / (1u64 << (bps - 1)) as f32;
        let mut frames = 0u64;
        let mut k = 0u32;
        while self.r.next_frame() {
            let (c, nch) = (&self.r.chans, self.r.nch);
            for i in 0..self.r.block {
                let (l, r) = match nch {
                    1 => (c[0][i] as f32 * scale, c[0][i] as f32 * scale),
                    2 => (c[0][i] as f32 * scale, c[1][i] as f32 * scale),
                    _ => downmix(c, nch, i, scale),
                };
                let mut f = [l, r];
                let mut out = true;
                for h in self.halve.iter_mut() {
                    let mut o = [0f32; 2];
                    if !h.push(&f, &mut o) {
                        out = false;
                        break;
                    }
                    f = o;
                }
                if out {
                    if !emit(f[0], if self.ch == 1 { f[0] } else { f[1] }) {
                        return None;
                    }
                    frames += 1;
                }
            }
            k += 1;
            if k % 16 == 0 {
                tick();
            }
        }
        if frames == 0 {
            return None;
        }
        Some(frames)
    }

    /// Decode up to `flac_frames` FLAC frames, `emit(l, r)` for each output frame (as in
    /// [`FlacPcm::run`]); false once the stream has ended. The music streamer
    /// (`drivers::musicstream`) calls this a piece at a time as playback goes.
    pub fn step(&mut self, flac_frames: usize, emit: &mut dyn FnMut(f32, f32)) -> bool {
        let bps = self.r.info.bps;
        let scale = 1.0 / (1u64 << (bps - 1)) as f32;
        for _ in 0..flac_frames {
            if !self.r.next_frame() {
                return false;
            }
            // after a seek: the samples of this frame before the target
            let skip = core::mem::take(&mut self.r.skip) as usize;
            let (c, nch) = (&self.r.chans, self.r.nch);
            for i in skip.min(self.r.block)..self.r.block {
                let (l, r) = match nch {
                    1 => (c[0][i] as f32 * scale, c[0][i] as f32 * scale),
                    2 => (c[0][i] as f32 * scale, c[1][i] as f32 * scale),
                    _ => downmix(c, nch, i, scale),
                };
                let mut f = [l, r];
                let mut out = true;
                for h in self.halve.iter_mut() {
                    let mut o = [0f32; 2];
                    if !h.push(&f, &mut o) {
                        out = false;
                        break;
                    }
                    f = o;
                }
                if out {
                    emit(f[0], if self.ch == 1 { f[0] } else { f[1] });
                }
            }
        }
        true
    }

    /// Go to output frame `frame` (the next [`FlacPcm::step`] starts there; the halvers start over).
    pub fn seek(&mut self, frame: u64) -> bool {
        let n = self.halve.len();
        for h in self.halve.iter_mut() {
            *h = pcm::Halver::new(self.ch);
        }
        self.r.seek(frame << n)
    }
}

/// 3-8 FLAC channels (its fixed layouts) to stereo: centre and surrounds at -3 dB, LFE left out.
fn downmix(c: &[Vec<i32>], nch: usize, i: usize, scale: f32) -> (f32, f32) {
    let g = |k: usize| c[k][i] as f32 * scale;
    const H: f32 = 0.7071;
    let (l, r) = match nch {
        3 => (g(0) + H * g(2), g(1) + H * g(2)),
        4 => (g(0) + H * g(2), g(1) + H * g(3)),
        5 => (g(0) + H * g(2) + H * g(3), g(1) + H * g(2) + H * g(4)),
        6 => (g(0) + H * g(2) + H * g(4), g(1) + H * g(2) + H * g(5)),
        7 => (g(0) + H * g(2) + H * g(5) + 0.5 * g(4), g(1) + H * g(2) + H * g(6) + 0.5 * g(4)),
        _ => (g(0) + H * g(2) + H * g(4) + H * g(6), g(1) + H * g(2) + H * g(5) + H * g(7)),
    };
    // keep the fold-down from clipping: scale by the most the left sum can reach
    let norm = match nch {
        3 | 4 => 1.0 / (1.0 + H),
        5 | 6 => 1.0 / (1.0 + 2.0 * H),
        7 => 1.0 / (1.5 + 2.0 * H),
        _ => 1.0 / (1.0 + 3.0 * H),
    };
    (l * norm, r * norm)
}

/// -1..1 to 16-bit, rounded (a 16-bit FLAC comes back exactly as it was).
#[inline(always)]
pub fn q16(v: f32) -> i16 {
    libm::roundf(v * 32768.0).clamp(-32768.0, 32767.0) as i16
}

/// A FLAC file to 16-bit PCM in pieces: (rate, channels 1-2, samples). None when it is not
/// FLAC, nothing decodes, or it would not fit [`pcm_budget`].
pub fn flac_to_pcm16<S: flac::Source>(src: S, tick: &mut dyn FnMut()) -> Option<(u32, u8, pcm::Chunked<i16>)> {
    let mut d = FlacPcm::open(src)?;
    let ch = d.ch;
    let total = d.frames() as usize * ch;
    if total * 2 > pcm_budget() {
        crate::console_write(alloc::format!("codec: FLAC of {} MB decoded is more than the free memory allows
", total * 2 >> 20).as_bytes());
        return None;
    }
    let mut data = pcm::Chunked::with_total(total)?;
    let mut buf: Vec<i16> = Vec::with_capacity(8192);
    let budget = pcm_budget() / 2;
    let ok = d.run(tick, &mut |l, r| {
        buf.push(q16(l));
        if ch == 2 {
            buf.push(q16(r));
        }
        if buf.len() >= 8190 {
            if data.len() > budget || !data.push_slice(&buf) {
                return false;
            }
            buf.clear();
        }
        true
    });
    ok?;
    if !data.push_slice(&buf) {
        return None;
    }
    data.shrink();
    Some((d.rate, ch as u8, data))
}
