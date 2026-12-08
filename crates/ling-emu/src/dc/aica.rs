//! AICA sound chip: ARM7 sound CPU, timers, interrupts and the 64-channel
//! mixer (PCM16 / PCM8 / ADPCM, envelopes, pan, total level).
//!
//! Not implemented: the effects DSP, per-channel low-pass filter, LFO, CD audio.

use super::arm7::{Arm7, ArmBus};
use super::mem::CLOCK;

pub const RATE: u32 = 44100;
const ARAM: usize = 2 << 20;
/// Instructions per output sample: 22.58 MHz bus / 44.1 kHz ≈ 512 clocks.
const ARM_STEPS: u32 = 128;

#[derive(Clone, Copy, PartialEq)]
enum Eg {
    Attack,
    Decay,
    Sustain,
    Release,
    Off,
}

#[derive(Clone, Copy)]
struct Chan {
    eg: Eg,
    /// Envelope attenuation: 0 = full volume, 1023 = silent (96 dB).
    att: f32,
    pos: u32,
    frac: u32,
    cur: i32,
    prev: i32,
    // ADPCM decoder state
    pred: i32,
    step: i32,
    /// Decoder state at the loop start, restored on every wrap.
    loop_state: Option<(i32, i32)>,
    looped: bool,
}

pub struct Aica {
    pub ram: Box<[u8]>,
    core: Regs,
    arm: Arm7,
    acc: u64,
    samples: u64,
    pub out: Vec<(i16, i16)>,
    /// Output samples that hit full scale (diagnostics).
    pub clipped: u64,
    rtc_base: u32,
}

/// Register file plus interrupt state; split out so the ARM can borrow it.
struct Regs {
    r: Box<[u32; 0x1000]>,
    ch: [Chan; 64],
}

const SCIEB: usize = 0x289C >> 2;
const SCIPD: usize = 0x28A0 >> 2;
const MCIEB: usize = 0x28B4 >> 2;
const MCIPD: usize = 0x28B8 >> 2;

impl Regs {
    fn read(&mut self, a: u32) -> u32 {
        let a = a & 0x3FFC;
        match a {
            0x2808 => 0x900, // MIDI FIFOs empty
            0x2810 => {
                // drivers select a channel and read it back at once, so the
                // monitor has to be live rather than latched per sample
                let c = self.monitored();
                let st = match c.eg {
                    Eg::Attack => 0,
                    Eg::Decay => 1,
                    Eg::Sustain => 2,
                    _ => 3,
                };
                // a silent channel reads as all ones: "finished"
                let att = if c.att >= 959.0 { 0x1FFF } else { c.att as u32 };
                (std::mem::take(&mut c.looped) as u32) << 15 | st << 13 | att
            },
            0x2814 => match self.monitored().pos {
                u32::MAX => 0,
                p => p & 0xFFFF,
            },
            0x2D00 => self.level(),
            _ => self.r[a as usize >> 2],
        }
    }

    fn write(&mut self, a: u32, v: u32, size: u32) {
        let i = (a & 0x3FFC) as usize >> 2;
        let sh = (a & 3) * 8;
        // registers are 16 bits wide on a 32-bit stride
        let m = if size == 1 { 0xFF << sh } else { 0xFFFF_FFFF };
        let v = (self.r[i] & !m | v << sh & m) & 0xFFFF;
        match i << 2 {
            0x28A0 => self.r[SCIPD] |= v & 0x20,
            0x28A4 => self.r[SCIPD] &= !v,
            0x28B8 => self.r[MCIPD] |= v & 0x20,
            0x28BC => self.r[MCIPD] &= !v,
            0x2D00 | 0x2D04 | 0x2810 | 0x2814 => {},
            0x0000..=0x1FFF => {
                self.r[i] = v;
                if i & 31 == 0 && v & 0x8000 != 0 {
                    self.r[i] &= 0x7FFF;
                    // at once: a driver may key off and on again back to back
                    self.key_events();
                }
            },
            _ => self.r[i] = v,
        }
    }

    fn key_events(&mut self) {
        for i in 0..64 {
            let on = self.r[i * 32] & 0x4000 != 0;
            let c = &mut self.ch[i];
            if on && matches!(c.eg, Eg::Off | Eg::Release) {
                *c = Chan {
                    eg: Eg::Attack,
                    att: 640.0,
                    pos: 0,
                    frac: 1 << 18, // fetch the first sample right away
                    cur: 0,
                    prev: 0,
                    pred: 0,
                    step: 127,
                    loop_state: None,
                    looped: false,
                };
                c.pos = u32::MAX;
            } else if !on && c.eg != Eg::Off {
                c.eg = Eg::Release;
            }
        }
    }

    fn monitored(&mut self) -> &mut Chan {
        &mut self.ch[(self.r[0x280C >> 2] >> 8 & 63) as usize]
    }

    /// FIQ level of the lowest pending enabled interrupt, from SCILV0-2.
    fn level(&self) -> u32 {
        let p = self.r[SCIEB] & self.r[SCIPD];
        if p == 0 {
            return 0;
        }
        let b = p.trailing_zeros().min(7);
        (0..3).map(|k| (self.r[(0x28A8 >> 2) + k] >> b & 1) << k).sum()
    }
}

struct View<'a>(&'a mut [u8], &'a mut Regs);

impl ArmBus for View<'_> {
    fn r32(&mut self, a: u32) -> u32 {
        if a & 0x80_0000 != 0 {
            return self.1.read(a);
        }
        let i = a as usize & (ARAM - 4);
        u32::from_le_bytes(self.0[i..i + 4].try_into().unwrap())
    }
    fn r8(&mut self, a: u32) -> u8 {
        if a & 0x80_0000 != 0 {
            return (self.1.read(a) >> ((a & 3) * 8)) as u8;
        }
        self.0[a as usize & (ARAM - 1)]
    }
    fn w32(&mut self, a: u32, v: u32) {
        if a & 0x80_0000 != 0 {
            return self.1.write(a, v, 4);
        }
        let i = a as usize & (ARAM - 4);
        self.0[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn w8(&mut self, a: u32, v: u8) {
        if a & 0x80_0000 != 0 {
            return self.1.write(a, v as u32, 1);
        }
        self.0[a as usize & (ARAM - 1)] = v;
    }
}

impl Default for Aica {
    fn default() -> Self {
        Self::new()
    }
}

impl Aica {
    pub fn new() -> Aica {
        let mut r = Box::new([0u32; 0x1000]);
        r[0x2C00 >> 2] = 1; // ARM held in reset
        // the RTC counts seconds from 1950-01-01
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as u32);
        let quiet = Chan {
            eg: Eg::Off,
            att: 1023.0,
            pos: 0,
            frac: 0,
            cur: 0,
            prev: 0,
            pred: 0,
            step: 127,
            loop_state: None,
            looped: false,
        };
        Aica {
            ram: vec![0; ARAM].into_boxed_slice(),
            core: Regs { r, ch: [quiet; 64] },
            arm: Arm7::new(),
            acc: 0,
            samples: 0,
            out: Vec::new(),
            clipped: 0,
            rtc_base: unix.wrapping_add(631_152_000),
        }
    }

    pub fn ram32(&self, a: u32) -> u32 {
        let i = a as usize & (ARAM - 4);
        u32::from_le_bytes(self.ram[i..i + 4].try_into().unwrap())
    }

    pub fn rtc(&self, reg: u32, secs: u64) -> u32 {
        let t = self.rtc_base.wrapping_add(secs as u32);
        match reg {
            0 => t >> 16,
            4 => t & 0xFFFF,
            _ => 0,
        }
    }

    pub fn read_reg(&mut self, a: u32) -> u32 {
        self.core.read(a)
    }

    pub fn write_reg(&mut self, a: u32, v: u32, size: u32) {
        let was = self.core.r[0x2C00 >> 2] & 1;
        self.core.write(a, v, size);
        if was == 1 && self.core.r[0x2C00 >> 2] & 1 == 0 {
            self.arm = Arm7::new();
        }
    }

    pub fn sh4_irq(&self) -> bool {
        self.core.r[MCIEB] & self.core.r[MCIPD] & 0x7FF != 0
    }

    /// Advance by SH-4 cycles; returns the state of the SH-4 interrupt line.
    pub fn run(&mut self, cycles: u64) -> bool {
        self.acc += cycles * RATE as u64;
        while self.acc >= CLOCK {
            self.acc -= CLOCK;
            self.sample();
        }
        self.sh4_irq()
    }

    fn sample(&mut self) {
        self.samples += 1;
        let mut pend = 1 << 10; // one-sample interval
        for t in 0..3 {
            let r = &mut self.core.r[(0x2890 >> 2) + t];
            if self.samples & ((1 << (*r >> 8 & 7)) - 1) == 0 {
                let c = (*r & 0xFF) + 1;
                *r = *r & 0x700 | c & 0xFF;
                if c == 256 {
                    pend |= 0x40 << t;
                }
            }
        }
        self.core.r[SCIPD] |= pend;
        self.core.r[MCIPD] |= pend;
        if self.core.r[0x2C00 >> 2] & 1 == 0 {
            let mut v = View(&mut self.ram, &mut self.core);
            for _ in 0..ARM_STEPS {
                let fiq = v.1.r[SCIEB] & v.1.r[SCIPD] != 0;
                self.arm.step(&mut v, fiq);
            }
        }
        self.mix();
    }

    fn mix(&mut self) {
        let (mut l, mut r) = (0f32, 0f32);
        for i in 0..64 {
            if self.core.ch[i].eg == Eg::Off {
                continue;
            }
            let g: [u32; 11] = std::array::from_fn(|k| self.core.r[i * 32 + k]);
            let s = Self::voice(&self.ram, &mut self.core.ch[i], &g);
            let send = g[9] >> 8 & 15;
            if send == 0 {
                continue;
            }
            let tl = (g[10] >> 8 & 0xFF) as f32 * 0.375;
            let db = tl + (15 - send) as f32 * 3.0 + self.core.ch[i].att * (96.0 / 1024.0);
            let v = s * db_gain(db);
            let pan = g[9] & 15;
            let side = if pan == 15 { 0.0 } else { db_gain(pan as f32 * 3.0) };
            if g[9] & 16 != 0 {
                l += v;
                r += v * side;
            } else {
                l += v * side;
                r += v;
            }
        }
        let mvol = self.core.r[0x2800 >> 2] & 15;
        let m = if mvol == 0 { 0.0 } else { db_gain((15 - mvol) as f32 * 3.0) };
        self.clipped += ((l * m).abs().max((r * m).abs()) > 32767.0) as u64;
        self.out.push(((l * m) as i16, (r * m) as i16));
    }

    /// One output sample of a channel, before volume.
    fn voice(ram: &[u8], c: &mut Chan, g: &[u32; 11]) -> f32 {
        let oct = ((g[6] >> 11 & 15) as i32) << 28 >> 28;
        let base = 1024 + (g[6] & 0x3FF); // 1.0 = 1024
        let inc = if oct >= 0 { (base << oct) << 8 } else { (base << 8) >> -oct };
        Self::envelope(c, g, oct);
        if c.eg == Eg::Off {
            return 0.0;
        }
        c.frac += inc;
        while c.frac >= 1 << 18 {
            c.frac -= 1 << 18;
            c.prev = c.cur;
            c.pos = c.pos.wrapping_add(1);
            let (start, end) = (g[2], g[3]);
            let kind = g[0] >> 7 & 3;
            if c.pos >= end.max(1) {
                c.looped = true;
                if g[0] & 0x200 == 0 {
                    c.eg = Eg::Off;
                    c.att = 1023.0;
                    return 0.0;
                }
                c.pos = start;
            }
            // ADPCM loops restart the decoder as it was at the loop start;
            // kind 3 (streams) keeps decoding straight through
            if kind == 2 && c.pos == start {
                (c.pred, c.step) = *c.loop_state.get_or_insert((c.pred, c.step));
            }
            let sa = ((g[0] & 0x7F) << 16 | g[1]) as usize;
            c.cur = match kind {
                0 => {
                    let i = (sa + c.pos as usize * 2) & (ARAM - 2);
                    i16::from_le_bytes([ram[i], ram[i + 1]]) as i32
                },
                1 => (ram[(sa + c.pos as usize) & (ARAM - 1)] as i8 as i32) << 8,
                _ => {
                    let b = ram[(sa + c.pos as usize / 2) & (ARAM - 1)];
                    let n = (if c.pos & 1 == 0 { b & 15 } else { b >> 4 }) as i32;
                    let d = (c.step * ((n & 7) * 2 + 1)) >> 3;
                    let d = if n & 8 != 0 { -d } else { d };
                    c.pred = (c.pred + d).clamp(-32768, 32767);
                    const Q: [i32; 8] = [230, 230, 230, 230, 307, 409, 512, 614];
                    c.step = ((c.step * Q[n as usize & 7]) >> 8).clamp(127, 24576);
                    c.pred
                },
            };
        }
        let t = c.frac as f32 / (1 << 18) as f32;
        if g[0] & 0x400 != 0 {
            return 0.0; // SSCTL noise source: not implemented
        }
        c.prev as f32 + (c.cur - c.prev) as f32 * t
    }

    fn envelope(c: &mut Chan, g: &[u32; 11], oct: i32) {
        let (ar, d1, d2) = (g[4] & 31, g[4] >> 6 & 31, g[4] >> 11 & 31);
        let (rr, dl, krs) = (g[5] & 31, g[5] >> 5 & 31, (g[5] >> 10 & 15) as i32);
        let eff = |r: u32| -> u32 {
            if r == 0 {
                return 0;
            }
            let k = if krs == 15 { 0 } else { ((krs + oct).max(0) * 2) as u32 + (g[6] >> 9 & 1) };
            (r * 2 + k).min(63)
        };
        // full-range time halves every four rate steps
        let per_sample = |rate: u32, ms: f32| -> f32 {
            if rate < 2 {
                0.0
            } else {
                1024.0 * 1000.0 / (ms * 0.5f32.powf((rate - 2) as f32 / 4.0) * RATE as f32)
            }
        };
        match c.eg {
            Eg::Attack => {
                let r = eff(ar);
                if r >= 62 {
                    c.att = 0.0;
                } else {
                    c.att -= per_sample(r, 8100.0) * (c.att / 256.0 + 0.1);
                }
                if c.att <= 0.0 {
                    c.att = 0.0;
                    c.eg = Eg::Decay;
                }
            },
            Eg::Decay => {
                c.att += per_sample(eff(d1), 118_200.0);
                if c.att >= (dl * 32) as f32 {
                    c.eg = Eg::Sustain;
                }
            },
            Eg::Sustain => c.att += per_sample(eff(d2), 118_200.0),
            Eg::Release => c.att += per_sample(eff(rr), 118_200.0),
            Eg::Off => {},
        }
        if c.att >= 1023.0 {
            c.att = 1023.0;
            if matches!(c.eg, Eg::Release | Eg::Sustain | Eg::Decay) {
                c.eg = Eg::Off;
            }
        }
    }
}

/// 10^(-db/20) through a 1/16 dB table.
fn db_gain(db: f32) -> f32 {
    use std::sync::OnceLock;
    static T: OnceLock<Vec<f32>> = OnceLock::new();
    let t = T.get_or_init(|| (0..3200).map(|i| 10f32.powf(-(i as f32) / 320.0)).collect());
    t.get((db * 16.0) as usize).copied().unwrap_or(0.0)
}
