//! Dreamcast core: SH-4 interpreter, Holly/PowerVR2, AICA, Maple.
//!
//! Boots KallistiOS-style ELF files and disc images (.gdi, .cue, .cdi, .chd) with
//! the boot ROM's system calls emulated, so no BIOS dump is needed.

pub mod aica;
pub mod arm7;
pub mod bios;
pub mod disc;
pub mod maple;
pub mod mem;
pub mod pvr;
pub mod raster;
pub mod sh4;

use crate::{Core, System};
use mem::{Bus, CLOCK};
use sh4::Sh4;

/// Cycles between interrupt checks.
const SLICE: u64 = 256;
/// Instructions run per slice. A real SH-4 averages well under one per cycle
/// on game code (cache misses); at this rate a 30 fps full-screen Sofdec movie
/// still decodes in time, and much lower it starts dropping pictures.
const OPS: u64 = 192;

pub struct Dreamcast {
    pub cpu: Sh4,
    pub bus: Bus,
    fb: Vec<u32>,
    size: (usize, usize),
    pub cpu_ns: u128,
    /// Loudest sample of the last frame, for headless checks.
    pub peak: u16,
}

pub fn is_elf(b: &[u8]) -> bool {
    // 32-bit little-endian, machine 42 (SuperH)
    b.len() > 52 && b.starts_with(b"\x7FELF\x01\x01") && b[18] == 42
}

pub fn is_disc_path(path: &str) -> bool {
    let p = path.to_lowercase();
    p.ends_with(".gdi") || p.ends_with(".chd") || p.ends_with(".cdi") || p.ends_with(".cue")
}

impl Dreamcast {
    fn new(entry: u32) -> Dreamcast {
        let mut bus = Bus::new();
        bios::install(&mut bus);
        let mut cpu = Sh4::new();
        cpu.set_sr(0x4000_00F0);
        cpu.pc = entry;
        cpu.r[15] = 0x8C00_F400;
        cpu.vbr = 0x8C00_0000;
        Dreamcast { cpu, bus, fb: vec![0; 640 * 480], size: (640, 480), cpu_ns: 0, peak: 0 }
    }

    pub fn boot_elf(b: &[u8]) -> Result<Dreamcast, String> {
        if !is_elf(b) {
            return Err("not a Dreamcast (SH-4) ELF".into());
        }
        let u16_ = |i: usize| b.get(i..i + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap()) as usize);
        let u32_ = |i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()));
        let bad = "truncated ELF";
        let (entry, ph) = (u32_(24).ok_or(bad)?, u32_(28).ok_or(bad)? as usize);
        let (size, n) = (u16_(42).ok_or(bad)?, u16_(44).ok_or(bad)?);
        let mut dc = Self::new(entry);
        for i in 0..n {
            let f = |k: usize| u32_(ph + i * size + k).ok_or(bad);
            let (kind, off, addr, len) = (f(0)?, f(4)? as usize, f(8)? & 0x1FFF_FFFF, f(16)? as usize);
            if kind != 1 || len == 0 {
                continue;
            }
            let at = (addr as usize).wrapping_sub(0x0C00_0000);
            let src = off.checked_add(len).and_then(|e| b.get(off..e)).ok_or(bad)?;
            let end = at.checked_add(len).filter(|&e| e <= mem::RAM_SIZE).ok_or("ELF segment outside RAM")?;
            dc.bus.ram[at..end].copy_from_slice(src);
        }
        Ok(dc)
    }

    pub fn boot_disc(path: &str) -> Result<Dreamcast, String> {
        let mut disc = disc::Disc::open(path)?;
        let (ip, exe) = disc.boot()?;
        let mut dc = Self::new(0xAC01_0000);
        dc.bus.ram[0x8000..0x8000 + ip.len()].copy_from_slice(&ip);
        dc.bus.ram[0x10000..0x10000 + exe.len()].copy_from_slice(&exe);
        // console region and language follow the disc's area symbols (J/U/E)
        let area = String::from_utf8_lossy(&ip[0x30..0x38]).to_string();
        let region: &[u8; 5] = match () {
            _ if area.contains('U') => b"00110",
            _ if area.contains('J') => b"00000",
            _ => b"00211",
        };
        dc.bus.flash[0x1A000..0x1A005].copy_from_slice(region);
        bios::install(&mut dc.bus);
        dc.bus.gd.disc = Some(disc);
        Ok(dc)
    }

    /// Run until the next vertical blank (or 1/50 s if video is off).
    fn run(&mut self) {
        let start = self.bus.vblanks;
        let limit = self.bus.now + CLOCK / 50;
        while self.bus.vblanks == start && self.bus.now < limit {
            if !self.cpu.sleeping {
                for _ in 0..OPS {
                    self.cpu.step(&mut self.bus);
                    if self.cpu.sleeping {
                        break;
                    }
                }
            }
            self.bus.tick(SLICE);
            self.bus.interrupts(&mut self.cpu);
        }
    }
}

impl Core for Dreamcast {
    fn system(&self) -> System {
        System::Dreamcast
    }

    fn run_frame(&mut self) {
        let t = std::time::Instant::now();
        self.run();
        self.cpu_ns += t.elapsed().as_nanos();
        self.bus.pvr.finish_if_shown();
        self.size = self.bus.pvr.scanout(&mut self.fb);
        let out = &mut self.bus.aica.out;
        self.peak = out.iter().map(|s| s.0.unsigned_abs().max(s.1.unsigned_abs())).max().unwrap_or(0);
        if !out.is_empty() {
            crate::audio::push_stereo(aica::RATE, out);
            out.clear();
        }
    }

    fn framebuffer(&self) -> (&[u32], usize, usize) {
        (&self.fb, self.size.0, self.size.1)
    }

    /// 0 A · 1 B · 2 X · 3 Y · 4-7 d-pad U D L R · 8 Start · 9 L · 10 R
    fn set_button(&mut self, pad: usize, button: usize, down: bool) {
        if pad != 0 {
            return;
        }
        let p = &mut self.bus.pad;
        let bit = match button {
            0 => 2,
            1 => 1,
            2 => 10,
            3 => 9,
            4..=7 => button,
            8 => 3,
            9 => {
                p.lt = if down { 255 } else { 0 };
                return;
            },
            10 => {
                p.rt = if down { 255 } else { 0 };
                return;
            },
            _ => return,
        };
        if down {
            p.buttons &= !(1 << bit);
        } else {
            p.buttons |= 1 << bit;
        }
    }

    fn set_stick(&mut self, pad: usize, x: f32, y: f32) {
        if pad == 0 {
            let f = |v: f32| (128.0 + v.clamp(-1.0, 1.0) * 127.0) as u8;
            // the Dreamcast stick reads 0 at the top; callers pass up as +1
            (self.bus.pad.x, self.bus.pad.y) = (f(x), f(-y));
        }
    }

    fn status(&self) -> String {
        if let Some((pc, op)) = self.cpu.stuck {
            return if op == 0 {
                "program exited".into()
            } else {
                format!("cpu: undefined opcode {op:04X} at {pc:08X}")
            };
        }
        let mut s = format!("PVR2: {} renders · {} triangles", self.bus.pvr.renders, self.bus.pvr.last_tris);
        if self.bus.pvr.two_volume() {
            s += " · two-volume materials simplified";
        }
        if let Some(c) = self.bus.gd.unknown {
            s += &format!(" · GD-ROM command {c} missing");
        }
        s
    }

    fn take_save(&mut self) -> Option<Vec<u8>> {
        std::mem::take(&mut self.bus.vmu_dirty).then(|| self.bus.vmu.clone())
    }

    fn load_save(&mut self, data: &[u8]) {
        if data.len() == maple::VMU_SIZE {
            self.bus.vmu.copy_from_slice(data);
        }
    }
}
