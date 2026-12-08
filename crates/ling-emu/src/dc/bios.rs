//! High-level replacements for the boot ROM's system calls, so no BIOS dump
//! is needed. Each vector in low RAM points at a stub made of an undefined
//! opcode that traps to [`call`], followed by `rts; nop`.

use super::mem::Bus;
use super::sh4::{Mem, Sh4};

/// Stand-in for the boot ROM's 12x24 Latin font, rasterized from VT323
/// (SIL OFL, see font-LICENSE.txt). The Japanese glyphs are blank.
pub static FONT: &[u8] = include_bytes!("font.bin");

pub const TRAP: u16 = 0xFFFD;
const STUBS: u32 = 0x8C00_1000;
const VECTORS: [u32; 6] = [0xB0, 0xB4, 0xB8, 0xBC, 0xC0, 0xE0];
/// System id + region block copied out of flash by SYSINFO.
const SYSID: u32 = 0x8C00_0068;

pub fn install(b: &mut Bus) {
    for (i, v) in VECTORS.iter().enumerate() {
        let at = STUBS + i as u32 * 16;
        b.w32(0x8C00_0000 + v, at);
        b.w16(at, TRAP);
        b.w16(at + 2, 0x000B);
        b.w16(at + 4, 0x0009);
    }
    sysinfo_init(b);
}

fn sysinfo_init(b: &mut Bus) {
    for i in 0..8 {
        let v = b.flash[0x1A056 + i as usize];
        b.w8(SYSID + i, v);
    }
    for i in 0..5 {
        let v = b.flash[0x1A000 + i as usize];
        b.w8(SYSID + 8 + i, v);
    }
}

pub fn call(b: &mut Bus, c: &mut Sh4) -> bool {
    let at = c.pc.wrapping_sub(2) & 0x1FFF_FFFF | 0x8000_0000;
    let i = at.wrapping_sub(STUBS) / 16;
    let (r4, r5, r6, r7) = (c.r[4], c.r[5], c.r[6], c.r[7]);
    c.r[0] = match i {
        0 => match r7 {
            0 => {
                sysinfo_init(b);
                0
            },
            3 => SYSID,
            _ => !0,
        },
        // ROM font: selector in r1; lock always succeeds.
        1 => {
            if c.r[1] == 0 {
                0xA010_0020
            } else {
                0
            }
        },
        2 => flash(b, r4, r5, r6, r7),
        3 | 4 if r6 == !0 => 0, // MISC
        3 | 4 => super::disc::syscall(b, r4, r5, r7),
        5 => {
            // exit to BIOS menu: nothing to return to, so halt
            c.stuck.get_or_insert((c.pr, 0));
            c.sleeping = true;
            0
        },
        _ => return false,
    };
    true
}

fn flash(b: &mut Bus, r4: u32, r5: u32, r6: u32, func: u32) -> u32 {
    const PARTS: [(u32, u32); 5] =
        [(0x1A000, 0x2000), (0x18000, 0x2000), (0x1C000, 0x4000), (0x10000, 0x8000), (0, 0x10000)];
    match func {
        0 => match PARTS.get(r4 as usize) {
            Some(p) => {
                b.w32(r5, p.0);
                b.w32(r5 + 4, p.1);
                0
            },
            None => !0,
        },
        1 if r4 < 0x20000 => {
            let n = r6.min(0x20000 - r4);
            for i in 0..n {
                let v = b.flash[(r4 + i) as usize];
                b.w8(r5 + i, v);
            }
            n
        },
        2 if r4 < 0x20000 => {
            let n = r6.min(0x20000 - r4);
            for i in 0..n {
                b.flash[(r4 + i) as usize] &= b.r8(r5 + i);
            }
            n
        },
        3 => match PARTS.iter().find(|p| p.0 == r4) {
            Some(p) => {
                b.flash[p.0 as usize..(p.0 + p.1) as usize].fill(0xFF);
                0
            },
            None => !0,
        },
        _ => !0,
    }
}
