//! Maple bus: one standard controller on port A with a VMU in its first slot.

use super::mem::Bus;
use super::sh4::Mem;

const FN_CONTROLLER: u32 = 0x0100_0000;
const FN_MEMCARD: u32 = 0x0200_0000;
const FN_LCD: u32 = 0x0400_0000;
const FN_CLOCK: u32 = 0x0800_0000;

pub const VMU_SIZE: usize = 128 * 1024;

#[derive(Clone, Copy)]
pub struct Pad {
    /// Active-low button word, as the hardware reports it.
    pub buttons: u16,
    pub rt: u8,
    pub lt: u8,
    pub x: u8,
    pub y: u8,
}

impl Default for Pad {
    fn default() -> Self {
        Pad { buttons: 0xFFFF, rt: 0, lt: 0, x: 128, y: 128 }
    }
}

/// A freshly formatted VMU: root block 255, FAT 254, directory 241-253.
pub fn blank_vmu() -> Vec<u8> {
    let mut v = vec![0u8; VMU_SIZE];
    {
        let root = &mut v[255 * 512..];
        root[..16].fill(0x55);
        root[0x10] = 1; // custom colour
        root[0x11..0x15].fill(0xFF);
        root[0x30..0x38].copy_from_slice(&[0x20, 0x00, 0x01, 0x01, 0, 0, 0, 5]); // BCD date
        for (i, w) in [255u16, 0, 255, 254, 1, 253, 13, 0, 200, 0].into_iter().enumerate() {
            root[0x40 + i * 2..0x42 + i * 2].copy_from_slice(&w.to_le_bytes());
        }
    }
    let fat = &mut v[254 * 512..255 * 512];
    for i in 0..256usize {
        let e: u16 = match i {
            254 | 255 | 241 => 0xFFFA,
            242..=253 => i as u16 - 1,
            _ => 0xFFFC,
        };
        fat[i * 2..i * 2 + 2].copy_from_slice(&e.to_le_bytes());
    }
    v
}

fn devinfo(func: u32, data: [u32; 3], name: &str, power: (u16, u16)) -> Vec<u32> {
    let mut b = Vec::with_capacity(112);
    b.extend(func.to_le_bytes());
    for d in data {
        b.extend(d.to_le_bytes());
    }
    b.extend([0xFF, 0x00]); // all regions, connector up
    b.extend(format!("{name:<30}").bytes());
    b.extend(format!("{:<60}", "Emulated by ling-emu").bytes());
    b.extend(power.0.to_le_bytes());
    b.extend(power.1.to_le_bytes());
    b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
}

impl Bus {
    /// Run the Maple DMA command list at SB_MDSTAR.
    pub fn maple_dma(&mut self, mut at: u32) {
        for _ in 0..256 {
            let ctl = self.r32(at);
            let pattern = ctl >> 8 & 7;
            if pattern != 0 {
                // NOP / light-gun / reset patterns carry a single word
                at += 4;
                if ctl >> 31 != 0 {
                    break;
                }
                continue;
            }
            let dest = self.r32(at + 4) & 0x1FFF_FFE0;
            let words = (ctl & 0xFF) + 1;
            let req: Vec<u32> = (0..words).map(|i| self.r32(at + 8 + i * 4)).collect();
            let port = ctl >> 16 & 3;
            match self.maple_cmd(port, &req) {
                Some((code, data)) => {
                    let from = req[0] >> 8 & 0xFF;
                    let src = if from & 0x3F == 0 || from & 0x20 != 0 { from | 0x21 } else { from };
                    let hdr = code | (req[0] >> 16 & 0xFF) << 8 | src << 16 | (data.len() as u32) << 24;
                    self.w32(dest, hdr);
                    for (i, w) in data.iter().enumerate() {
                        self.w32(dest + 4 + i as u32 * 4, *w);
                    }
                },
                None => self.w32(dest, 0xFFFF_FFFF),
            }
            at += 8 + words * 4;
            if ctl >> 31 != 0 {
                break;
            }
        }
    }

    fn maple_cmd(&mut self, port: u32, req: &[u32]) -> Option<(u32, Vec<u32>)> {
        let (cmd, unit) = (req[0] & 0xFF, req[0] >> 8 & 0x3F);
        if port != 0 {
            return None;
        }
        let func = req.get(1).copied().unwrap_or(0);
        if unit == 0 || unit & 0x20 != 0 {
            return Some(match cmd {
                1 | 2 => (5, devinfo(FN_CONTROLLER, [0xFE06_0F00, 0, 0], "Dreamcast Controller", (430, 500))),
                3 | 4 => (7, vec![]),
                9 => {
                    let p = self.pad;
                    let w0 = p.buttons as u32 | (p.rt as u32) << 16 | (p.lt as u32) << 24;
                    (8, vec![FN_CONTROLLER, w0, p.x as u32 | (p.y as u32) << 8 | 0x8080_0000])
                },
                _ => (0xFD, vec![]),
            });
        }
        if unit != 1 {
            return None;
        }
        let block = req.get(2).map_or(0, |w| (w >> 24 | (w >> 8 & 0xFF00)) as usize & 0xFF);
        let phase = req.get(2).map_or(0, |w| (w >> 8 & 0xFF) as usize);
        Some(match (cmd, func) {
            (1 | 2, _) => (
                5,
                devinfo(
                    FN_MEMCARD | FN_LCD | FN_CLOCK,
                    [0x403F_7E7E, 0x0010_0500, 0x0041_0F00],
                    "Visual Memory",
                    (124, 130),
                ),
            ),
            (3 | 4, _) => (7, vec![]),
            (9, FN_CLOCK) => (8, vec![func, 0xFF]),
            (10, FN_MEMCARD) => {
                let root = &self.vmu[255 * 512 + 0x40..255 * 512 + 0x58];
                let mut d = vec![func];
                d.extend(root.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())));
                (8, d)
            },
            (10, FN_LCD) => (8, vec![func, 0x0002_1F2F]),
            (11, FN_MEMCARD) => {
                let mut d = vec![func, req[2]];
                d.extend(
                    self.vmu[block * 512..block * 512 + 512]
                        .chunks(4)
                        .map(|c| u32::from_le_bytes(c.try_into().unwrap())),
                );
                (8, d)
            },
            (12, FN_MEMCARD) => {
                let at = block * 512 + (phase & 3) * 128;
                for (i, w) in req[3..].iter().take(32).enumerate() {
                    self.vmu[at + i * 4..at + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
                }
                self.vmu_dirty = true;
                (7, vec![])
            },
            (12 | 13 | 14, _) => (7, vec![]), // LCD picture, write-complete, beep
            _ => (0xFE, vec![]),
        })
    }
}
