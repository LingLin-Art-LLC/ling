//! Dreamcast system bus: memory map, Holly (interrupts, DMA), the SH-4's
//! on-chip peripherals (TMU, DMAC, INTC, store queues) and video timing.

use super::aica::Aica;
use super::disc::Gdrom;
use super::maple::{blank_vmu, Pad};
use super::pvr::Pvr;
use super::sh4::{Mem, Sh4, SR_BL};

pub const CLOCK: u64 = 200_000_000;
pub const RAM_SIZE: usize = 16 << 20;

/// Holly normal-interrupt bits (SB_ISTNRM).
pub mod irq {
    pub const RENDER_DONE: u32 = 7; // video, ISP, TSP
    pub const VBLANK_IN: u32 = 1 << 3;
    pub const VBLANK_OUT: u32 = 1 << 4;
    pub const HBLANK: u32 = 1 << 5;
    pub const YUV: u32 = 1 << 6;
    pub const PVR_DMA: u32 = 1 << 11;
    pub const MAPLE: u32 = 1 << 12;
    pub const CH2_DMA: u32 = 1 << 19;
    pub const SORT_DMA: u32 = 1 << 20;
}

pub struct Bus {
    pub ram: Box<[u8]>,
    /// Operand-cache-as-RAM window (CCR.ORA), used by some games as scratch.
    ocram: Box<[u8; 8192]>,
    pub flash: Box<[u8]>,
    pub pvr: Pvr,
    pub aica: Aica,
    pub gd: Gdrom,
    /// System bus registers 0x5F6800-0x5F7FFF.
    sb: Box<[u32; 0x600]>,
    /// SH-4 on-chip registers, stored raw by compacted address.
    ocr: std::collections::HashMap<u32, u32>,
    sq: [u32; 16],
    qacr: [u32; 2],
    pub now: u64,
    events: Vec<(u64, u32)>,
    tmu: [Tmu; 3],
    tstr: u32,
    /// DMAC channels: SAR, DAR, TCR, CHCR.
    dma: [[u32; 4]; 4],
    dmaor: u32,
    pub expevt: u32,
    pub intevt: u32,
    pub tra: u32,
    line: u32,
    line_at: u64,
    pub vblanks: u64,
    pub field: u32,
    pub pad: Pad,
    pub vmu: Vec<u8>,
    pub vmu_dirty: bool,
    /// Serial console output (SCIF), kept for probes and diagnostics.
    pub serial: Vec<u8>,
    pub unmapped: Option<u32>,
}

#[derive(Default, Clone, Copy)]
struct Tmu {
    cor: u32,
    /// Counter value at `at`; it counts down once every `4 << 2*tpsc` Pφ.
    cnt: u32,
    at: u64,
    tcr: u32,
}

impl Tmu {
    /// CPU cycles per tick: Pφ is a quarter of the CPU clock.
    fn div(&self) -> u64 {
        match self.tcr & 7 {
            n @ 0..=4 => 16 << (2 * n),
            _ => 16,
        }
    }
    fn sync(&mut self, now: u64, run: bool) {
        if !run {
            self.at = now;
            return;
        }
        let d = self.div();
        let ticks = (now - self.at) / d;
        self.at += ticks * d;
        if ticks <= self.cnt as u64 {
            self.cnt -= ticks as u32;
        } else {
            let over = ticks - self.cnt as u64 - 1;
            self.cnt = self.cor - (over % (self.cor as u64 + 1)) as u32;
            self.tcr |= 0x100; // UNF
        }
    }
}

impl Bus {
    pub fn new() -> Bus {
        let mut flash = vec![0xFFu8; 0x20000].into_boxed_slice();
        // factory partition: region (US), language, broadcast, system id
        flash[0x1A000..0x1A010].copy_from_slice(b"00110Dreamcast  ");
        flash[0x1A056..0x1A05E].copy_from_slice(b"LINGEMU\0");
        let mut b = Bus {
            ram: vec![0; RAM_SIZE].into_boxed_slice(),
            ocram: Box::new([0; 8192]),
            flash,
            pvr: Pvr::new(),
            aica: Aica::new(),
            gd: Gdrom::new(),
            sb: Box::new([0; 0x600]),
            ocr: Default::default(),
            sq: [0; 16],
            qacr: [0; 2],
            now: 0,
            events: Vec::new(),
            tmu: [Tmu { cor: !0, cnt: !0, at: 0, tcr: 0 }; 3],
            tstr: 0,
            dma: [[0; 4]; 4],
            dmaor: 0,
            expevt: 0,
            intevt: 0,
            tra: 0,
            line: 0,
            line_at: 0,
            vblanks: 0,
            field: 0,
            pad: Pad::default(),
            vmu: blank_vmu(),
            vmu_dirty: false,
            serial: Vec::new(),
            unmapped: None,
        };
        *b.sbr(0x689C) = 0xB; // SB_SBREV
        *b.sbr(0x7880) = 0x12; // SB_G2ID
        b
    }

    #[inline]
    fn sbr(&mut self, a: u32) -> &mut u32 {
        &mut self.sb[((a & 0xFFFF) as usize - 0x6800) >> 2]
    }

    /// Raise Holly interrupt bits `cycles` from now.
    pub fn raise_in(&mut self, cycles: u64, bits: u32) {
        self.events.push((self.now + cycles, bits));
    }

    /// External interrupt lines (GD-ROM bit 0, AICA bit 1).
    pub fn set_ext(&mut self, bit: u32, on: bool) {
        let r = self.sbr(0x6904);
        *r = if on { *r | bit } else { *r & !bit };
    }

    // ---- time ----------------------------------------------------------

    /// Advance the clock and everything that hangs off it.
    pub fn tick(&mut self, cycles: u64) {
        self.now += cycles;
        if !self.events.is_empty() {
            let now = self.now;
            let mut bits = 0;
            self.events.retain(|e| {
                if e.0 <= now {
                    bits |= e.1;
                }
                e.0 > now
            });
            *self.sbr(0x6900) |= bits;
        }
        for i in 0..3 {
            let run = self.tstr >> i & 1 != 0;
            self.tmu[i].sync(self.now, run);
        }
        let (lines, per) = self.pvr.line_timing();
        while self.now - self.line_at >= per {
            self.line_at += per;
            self.line += 1;
            if self.line >= lines {
                self.line = 0;
                self.field ^= 1;
            }
            let v = self.pvr.regs[0xCC >> 2];
            let mut bits = 0;
            if self.line == v & 0x3FF {
                bits |= irq::VBLANK_IN;
                self.vblanks += 1;
            }
            if self.line == v >> 16 & 0x3FF {
                bits |= irq::VBLANK_OUT;
            }
            let h = self.pvr.regs[0xC8 >> 2];
            match h >> 12 & 3 {
                0 if self.line == h & 0x3FF => bits |= irq::HBLANK,
                1 if h & 0x3FF != 0 && self.line % (h & 0x3FF) == 0 => bits |= irq::HBLANK,
                2 => bits |= irq::HBLANK,
                _ => {},
            }
            *self.sbr(0x6900) |= bits;
            self.pvr.set_spg_status(self.line, self.field);
            let ext = self.aica.run(per);
            self.set_ext(2, ext);
        }
    }

    /// Deliver the highest-priority pending interrupt, if unmasked.
    pub fn interrupts(&mut self, cpu: &mut Sh4) {
        if cpu.expevt != 0 {
            self.expevt = cpu.expevt;
            self.tra = cpu.tra;
            cpu.expevt = 0;
        }
        if cpu.sr & SR_BL != 0 && !cpu.sleeping {
            return;
        }
        let mask = cpu.sr >> 4 & 15;
        let (mut level, mut code) = (0, 0);
        let mut consider = |l: u32, c: u32| {
            if l > level {
                (level, code) = (l, c);
            }
        };
        let (n, e, x) = (*self.sbr(0x6900), *self.sbr(0x6904), *self.sbr(0x6908));
        for (base, l, c) in [(0x6930, 6, 0x320), (0x6920, 4, 0x360), (0x6910, 2, 0x3A0)] {
            if n & *self.sbr(base) | e & *self.sbr(base + 4) | x & *self.sbr(base + 8) != 0 {
                consider(l, c);
            }
        }
        let ipra = self.ocr.get(&0xD0_0004).copied().unwrap_or(0);
        let iprc = self.ocr.get(&0xD0_000C).copied().unwrap_or(0);
        for i in 0..3 {
            if self.tmu[i].tcr & 0x120 == 0x120 {
                consider(ipra >> (12 - 4 * i) & 15, 0x400 + 0x20 * i as u32);
            }
        }
        for i in 0..4 {
            if self.dma[i][3] & 6 == 6 {
                consider(iprc >> 8 & 15, 0x640 + 0x20 * i as u32);
            }
        }
        if level > mask {
            self.intevt = code;
            let pc = cpu.pc;
            cpu.enter(pc, 0x600);
        }
    }

    // ---- register blocks -------------------------------------------------

    fn sb_read(&mut self, a: u32) -> u32 {
        match a & 0xFFFF {
            0x6900 => {
                let (n, e, x) = (*self.sbr(0x6900), *self.sbr(0x6904), *self.sbr(0x6908));
                n & 0x3FFF_FFFF | ((e != 0) as u32) << 30 | ((x != 0) as u32) << 31
            },
            0x688C => 0, // SB_FFST: FIFOs always drained
            0x7018 => self.gd.alt_status(),
            0x709C => {
                self.set_ext(1, false);
                self.gd.alt_status()
            },
            0x7000..=0x70FF => 0,
            0x6800..=0x7FFF => *self.sbr(a),
            _ => 0,
        }
    }

    fn sb_write(&mut self, a: u32, v: u32) {
        let r = a & 0xFFFC;
        if !(0x6800..0x8000).contains(&r) {
            return;
        }
        match r {
            0x6900 | 0x6908 => *self.sbr(r) &= !v,
            0x6904 => {},
            0x6808 if v & 1 != 0 => {
                // channel-2 DMA: RAM → TA FIFO / texture memory
                let (dst, len) = (*self.sbr(0x6800), *self.sbr(0x6804));
                let src = self.dma[2][0];
                let dst = if dst & 0x03FF_FFFF == 0 { 0x1000_0000 } else { dst };
                self.copy_to_ta(src, dst, len);
                self.dma[2][0] = src.wrapping_add(len);
                self.dma[2][2] = 0;
                self.dma[2][3] |= 2;
                *self.sbr(0x6804) = 0;
                self.raise_in(200 + len as u64 / 4, irq::CH2_DMA);
            },
            0x6820 if v & 1 != 0 => {
                self.sort_dma();
                self.raise_in(500, irq::SORT_DMA);
            },
            0x6C18 if v & 1 != 0 => {
                if *self.sbr(0x6C14) & 1 != 0 {
                    let at = *self.sbr(0x6C04);
                    self.maple_dma(at);
                    // a controller poll takes a few hundred microseconds
                    self.raise_in(CLOCK / 4000, irq::MAPLE);
                }
            },
            0x7818 | 0x7838 | 0x7858 | 0x7878 if v & 1 != 0 => {
                let b = r & !0x1F;
                if *self.sbr(b + 0x14) & 1 == 0 {
                    return;
                }
                let (g2, ram, len) = (*self.sbr(b), *self.sbr(b + 4), *self.sbr(b + 8));
                let n = len & 0x01FF_FFE0;
                let to_ram = *self.sbr(b + 0xC) & 1 != 0;
                for i in (0..n).step_by(4) {
                    if to_ram {
                        let w = self.r32(g2 + i);
                        self.w32(ram + i, w);
                    } else {
                        let w = self.r32(ram + i);
                        self.w32(g2 + i, w);
                    }
                }
                *self.sbr(b) = g2 + n;
                *self.sbr(b + 4) = ram + n;
                if len >> 31 != 0 {
                    *self.sbr(b + 0x14) = 0;
                }
                let ch = (b >> 5) & 3;
                self.raise_in(200 + n as u64 * 8, 1 << (15 + ch));
            },
            0x7C18 if v & 1 != 0 => {
                let (pvr, ram, n) = (*self.sbr(0x7C00), *self.sbr(0x7C04), *self.sbr(0x7C08));
                let to_ram = *self.sbr(0x7C0C) & 1 != 0;
                for i in (0..n).step_by(4) {
                    let (s, d) = if to_ram { (pvr, ram) } else { (ram, pvr) };
                    let w = self.r32(s + i);
                    self.w32(d + i, w);
                }
                self.raise_in(200 + n as u64, irq::PVR_DMA);
            },
            0x7000..=0x70FF => {},
            // start registers read back 0: transfers complete immediately
            0x6808 | 0x6820 | 0x6C18 | 0x7818 | 0x7838 | 0x7858 | 0x7878 | 0x7C18 => {},
            0x689C | 0x7880 => {},
            _ => *self.sbr(r) = v,
        }
    }

    fn copy_to_ta(&mut self, src: u32, dst: u32, len: u32) {
        for i in (0..len).step_by(32) {
            let w: [u32; 8] = std::array::from_fn(|k| self.r32(src.wrapping_add(i + k as u32 * 4)));
            // FIFO windows ignore the offset; texture memory increments
            self.burst(dst.wrapping_add(i), &w);
        }
    }

    /// Sort-DMA: follow the per-depth linked lists of TA parameters.
    fn sort_dma(&mut self) {
        let (table, base) = (*self.sbr(0x6810), *self.sbr(0x6814));
        let wide = *self.sbr(0x6818) & 1 != 0;
        let shift = if *self.sbr(0x681C) & 1 != 0 { 5 } else { 0 };
        let mut at = table;
        for _ in 0..1 << 16 {
            let mut link = if wide { self.r32(at) } else { self.r16(at) as u32 };
            at += if wide { 4 } else { 2 };
            if link == 2 {
                break;
            }
            let mut guard = 0;
            while link != 1 && link != 2 && guard < 1 << 16 {
                let p = base.wrapping_add(link << shift);
                let (size, next) = (self.r32(p + 0x18) & 0xFF, self.r32(p + 0x1C));
                let size = if size == 0 { 0x100 } else { size };
                self.copy_to_ta(p, 0x1000_0000, size * 32);
                link = next;
                guard += 1;
            }
            if link == 2 {
                break;
            }
        }
    }

    /// A 32-byte write (store queue or DMA) to a physical address.
    fn burst(&mut self, a: u32, w: &[u32; 8]) {
        let p = a & 0x1FFF_FFE0;
        if p >> 24 & 0x1D == 0x10 && p & 0x0100_0000 == 0 {
            if p & 0x0080_0000 == 0 {
                let bits = self.pvr.ta_write(w);
                if bits != 0 {
                    self.raise_in(400, bits);
                }
            } else if self.pvr.yuv_write(w) {
                self.raise_in(400, irq::YUV);
            }
            return;
        }
        for (i, v) in w.iter().enumerate() {
            self.w32(p + i as u32 * 4, *v);
        }
    }

    fn ocr_read(&mut self, a: u32) -> u32 {
        let k = a & 0xFF_FFFF;
        match k {
            0x00_0020 => self.tra,
            0x00_0024 => self.expevt,
            0x00_0028 => self.intevt,
            0x00_0030 => 0x0402_05C1, // PVR: SH7091
            0x00_0038 => self.qacr[0],
            0x00_003C => self.qacr[1],
            0x80_001C => 0x10, // RFCR: pretend refresh has ticked
            0x80_0030 => {
                // PDTRA bits 8-9 report the video cable: 00 = VGA
                let d = self.ocr.get(&k).copied().unwrap_or(0);
                d & !0x300
            },
            0xA0_0000..=0xA0_003F => self.dma[(k >> 4 & 3) as usize][(k >> 2 & 3) as usize],
            0xA0_0040 => self.dmaor,
            0xD8_0004 => self.tstr,
            0xD8_0008..=0xD8_002B => {
                let (i, r) = (((k - 0xD8_0008) / 12) as usize, (k - 0xD8_0008) % 12);
                let run = self.tstr >> i & 1 != 0;
                let t = &mut self.tmu[i];
                t.sync(self.now, run);
                match r {
                    0 => t.cor,
                    4 => t.cnt,
                    _ => t.tcr,
                }
            },
            0xE8_0010 => 0x60, // SCFSR2: transmitter idle
            0xE8_001C | 0xE8_0014 => 0,
            _ => self.ocr.get(&k).copied().unwrap_or(0),
        }
    }

    fn ocr_write(&mut self, a: u32, v: u32) {
        let k = a & 0xFF_FFFF;
        match k {
            0x00_0020 => self.tra = v,
            0x00_0024 => self.expevt = v,
            0x00_0028 => self.intevt = v,
            0x00_0038 => self.qacr[0] = v,
            0x00_003C => self.qacr[1] = v,
            0xA0_0000..=0xA0_003F => {
                let (c, r) = ((k >> 4 & 3) as usize, (k >> 2 & 3) as usize);
                self.dma[c][r] = v;
                if r == 3 {
                    self.dmac_auto(c);
                }
            },
            0xA0_0040 => {
                self.dmaor = v;
                for c in 0..4 {
                    self.dmac_auto(c);
                }
            },
            0xD8_0004 => {
                for i in 0..3 {
                    let run = self.tstr >> i & 1 != 0;
                    self.tmu[i].sync(self.now, run);
                }
                self.tstr = v & 7;
            },
            0xD8_0008..=0xD8_002B => {
                let (i, r) = (((k - 0xD8_0008) / 12) as usize, (k - 0xD8_0008) % 12);
                let run = self.tstr >> i & 1 != 0;
                let t = &mut self.tmu[i];
                t.sync(self.now, run);
                match r {
                    0 => t.cor = v,
                    4 => t.cnt = v,
                    // UNF can only be cleared by software
                    _ => t.tcr = v & 0x3F | (t.tcr & v & 0x100),
                }
            },
            0xE8_000C => {
                if self.serial.len() < 1 << 20 {
                    self.serial.push(v as u8);
                }
            },
            _ => {
                self.ocr.insert(k, v);
            },
        }
    }

    /// Auto-request (software) DMA on an on-chip DMAC channel.
    fn dmac_auto(&mut self, c: usize) {
        let [mut s, mut d, n, ch] = self.dma[c];
        // DE set, TE clear, RS = auto-request, DMAOR.DME set
        if ch & 3 != 1 || ch >> 8 & 0xC != 4 || self.dmaor & 1 == 0 {
            return;
        }
        let unit = [8u32, 1, 2, 4, 32, 32, 32, 32][(ch >> 4 & 7) as usize];
        let step = |m: u32| match m & 3 {
            1 => unit,
            2 => unit.wrapping_neg(),
            _ => 0,
        };
        let (ss, ds) = (step(ch >> 12), step(ch >> 14));
        let n = if n == 0 { 1 << 24 } else { n };
        for _ in 0..n {
            match unit {
                1 => {
                    let v = self.r8(s);
                    self.w8(d, v);
                },
                2 => {
                    let v = self.r16(s);
                    self.w16(d, v);
                },
                _ => {
                    for k in (0..unit).step_by(4) {
                        let v = self.r32(s.wrapping_add(k));
                        self.w32(d.wrapping_add(k), v);
                    }
                },
            }
            s = s.wrapping_add(ss);
            d = d.wrapping_add(ds);
        }
        self.dma[c] = [s, d, 0, ch | 2];
    }

    // ---- slow paths ------------------------------------------------------

    #[inline(always)]
    fn is_ram(a: u32) -> bool {
        a < 0xE000_0000 && a >> 26 & 7 == 3 && a >> 26 != 0x1F
    }

    #[inline(never)]
    fn slow_read(&mut self, a: u32, size: u32) -> u32 {
        if a >= 0xE000_0000 {
            return match a >> 24 {
                0xE0..=0xE3 => self.sq[(a >> 2 & 15) as usize],
                0xFF => self.ocr_read(a),
                _ => 0,
            };
        }
        if a >> 26 == 0x1F {
            let i = Self::ocram_index(a);
            let w = u32::from_le_bytes(self.ocram[i & !3..(i & !3) + 4].try_into().unwrap());
            return w >> ((a & 3) * 8);
        }
        let p = a & 0x1FFF_FFFF;
        let sh = (p & 3) * 8;
        match p >> 24 {
            0x00 | 0x02 => {
                let q = p & 0xFF_FFFF;
                match q {
                    // boot ROM: only the system font exists
                    0x10_0020..=0x1F_FFFF => {
                        let i = (q & !3) as usize - 0x10_0020;
                        super::bios::FONT.get(i..i + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())) >> sh
                    },
                    0x20_0000..=0x21_FFFF => {
                        let i = (q & 0x1_FFFC) as usize;
                        u32::from_le_bytes(self.flash[i..i + 4].try_into().unwrap()) >> sh
                    },
                    0x5F_6800..=0x5F_7FFF => self.sb_read(q & !3) >> if size == 4 { 0 } else { sh },
                    0x5F_8000..=0x5F_9FFF => self.pvr.read_reg(q & 0x1FFC) >> sh,
                    0x70_0000..=0x70_FFFF => self.aica.read_reg(q & 0xFFFC) >> sh,
                    0x71_0000..=0x71_000B => self.aica.rtc(q & 0xC, self.now / CLOCK) >> sh,
                    0x80_0000..=0xFF_FFFF => self.aica.ram32(q) >> sh,
                    _ => 0,
                }
            },
            0x04 | 0x06 => self.pvr.vram32(p & 0x7F_FFFC) >> sh,
            0x05 | 0x07 => self.pvr.vram32(super::pvr::map32(p & 0x7F_FFFC)) >> sh,
            0x0C..=0x0F => unreachable!(),
            0x01 | 0x03 => 0xFFFF_FFFF, // no broadband adapter / expansion
            0x1F => self.ocr_read(p),
            _ => {
                self.unmapped.get_or_insert(a);
                0
            },
        }
    }

    fn ocram_index(a: u32) -> usize {
        ((a & 0xFFF) | (a >> 13 & 1) << 12) as usize
    }

    #[inline(never)]
    fn slow_write(&mut self, a: u32, v: u32, size: u32) {
        if a >= 0xE000_0000 {
            match a >> 24 {
                0xE0..=0xE3 => {
                    let r = &mut self.sq[(a >> 2 & 15) as usize];
                    *r = merge(*r, a, v, size);
                },
                0xFF => self.ocr_write(a, v),
                _ => {}, // cache / TLB address arrays
            }
            return;
        }
        if a >> 26 == 0x1F {
            let i = Self::ocram_index(a);
            self.ocram[i..i + size as usize].copy_from_slice(&v.to_le_bytes()[..size as usize]);
            return;
        }
        let p = a & 0x1FFF_FFFF;
        match p >> 24 {
            0x00 | 0x02 => {
                let q = p & 0xFF_FFFF;
                match q {
                    0x5F_6800..=0x5F_7FFF => self.sb_write(q, v),
                    0x5F_8000..=0x5F_9FFF => {
                        let bits = self.pvr.write_reg(q & 0x1FFC, v);
                        if bits != 0 {
                            let t = self.pvr.render_cycles;
                            self.raise_in(t, bits);
                        }
                    },
                    0x70_0000..=0x70_FFFF => {
                        self.aica.write_reg(q & 0xFFFF, v, size);
                        let on = self.aica.sh4_irq();
                        self.set_ext(2, on);
                    },
                    0x80_0000..=0xFF_FFFF => {
                        let i = (q & 0x1F_FFFF) as usize;
                        self.aica.ram[i..i + size as usize]
                            .copy_from_slice(&v.to_le_bytes()[..size as usize]);
                    },
                    _ => {},
                }
            },
            0x04 | 0x06 => self.pvr.vram_write(p & 0x7F_FFFF, v, size),
            0x05 | 0x07 => self.pvr.vram_write(super::pvr::map32(p & 0x7F_FFFF), v, size),
            0x10 | 0x12 => {
                // a lone 32-bit write into the FIFO: gather until 32 bytes
                if let Some(w) = self.pvr.fifo_gather(p, v) {
                    self.burst(p, &w);
                }
            },
            0x11 | 0x13 => {
                // direct texture path; LMMODE picks the 32- or 64-bit view
                let lm = *self.sbr(if p >> 24 == 0x11 { 0x6884 } else { 0x6888 });
                let t = p & 0x7F_FFFF;
                let t = if lm & 1 != 0 { super::pvr::map32(t) } else { t };
                self.pvr.vram_write(t, v, size);
            },
            0x1F => self.ocr_write(p, v),
            _ => {
                self.unmapped.get_or_insert(a);
            },
        }
    }
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

fn merge(old: u32, a: u32, v: u32, size: u32) -> u32 {
    let sh = (a & 3) * 8;
    let m = match size {
        1 => 0xFFu32,
        2 => 0xFFFF,
        _ => return v,
    } << sh;
    old & !m | v << sh & m
}

macro_rules! ram_rw {
    ($r:ident, $w:ident, $t:ty, $n:expr) => {
        #[inline(always)]
        fn $r(&mut self, a: u32) -> $t {
            if Bus::is_ram(a) {
                let i = a as usize & (RAM_SIZE - $n);
                // SAFETY: i is masked to an aligned offset inside `ram`
                unsafe { (self.ram.as_ptr().add(i) as *const $t).read_unaligned() }
            } else {
                self.slow_read(a, $n) as $t
            }
        }
        #[inline(always)]
        fn $w(&mut self, a: u32, v: $t) {
            if Bus::is_ram(a) {
                let i = a as usize & (RAM_SIZE - $n);
                // SAFETY: as above
                unsafe { (self.ram.as_mut_ptr().add(i) as *mut $t).write_unaligned(v) }
            } else {
                self.slow_write(a, v as u32, $n)
            }
        }
    };
}

impl Mem for Bus {
    #[inline(always)]
    fn fetch(&mut self, a: u32) -> u16 {
        self.r16(a)
    }
    ram_rw!(r8, w8, u8, 1);
    ram_rw!(r16, w16, u16, 2);
    ram_rw!(r32, w32, u32, 4);

    fn pref(&mut self, a: u32) {
        if a >> 26 == 0x38 {
            let q = (a >> 5 & 1) as usize;
            let w: [u32; 8] = self.sq[q * 8..q * 8 + 8].try_into().unwrap();
            let p = (self.qacr[q] & 0x1C) << 24 | a & 0x03FF_FFE0;
            self.burst(p, &w);
        }
    }

    fn hle(&mut self, cpu: &mut Sh4, op: u16) -> bool {
        op == super::bios::TRAP && super::bios::call(self, cpu)
    }
}
