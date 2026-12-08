//! Hitachi SH-4 interpreter (SH7091, the Dreamcast main CPU), little-endian.
//!
//! Generic over [`Mem`] so the same code runs the console and the
//! SingleStepTests vectors (`tests/sh4_vectors.rs`).
//!
//! `pc` always points at the instruction *after* the one executing, so the
//! manual's "PC+4" is `self.pc + 2` here. Branches run their delay slot inline.

pub trait Mem: 'static {
    fn fetch(&mut self, a: u32) -> u16;
    fn r8(&mut self, a: u32) -> u8;
    fn r16(&mut self, a: u32) -> u16;
    fn r32(&mut self, a: u32) -> u32;
    fn r64(&mut self, a: u32) -> u64 {
        self.r32(a) as u64 | (self.r32(a.wrapping_add(4)) as u64) << 32
    }
    fn w8(&mut self, a: u32, v: u8);
    fn w16(&mut self, a: u32, v: u16);
    fn w32(&mut self, a: u32, v: u32);
    fn w64(&mut self, a: u32, v: u64) {
        self.w32(a, v as u32);
        self.w32(a.wrapping_add(4), (v >> 32) as u32);
    }
    /// PREF @Rn — flushes a store queue when the address is in P4's SQ window.
    fn pref(&mut self, _a: u32) {}
    /// Undefined opcode: return true if the host handled it (BIOS HLE traps).
    fn hle(&mut self, _cpu: &mut Sh4, _op: u16) -> bool {
        false
    }
}

pub const SR_T: u32 = 1;
const SR_S: u32 = 1 << 1;
const SR_Q: u32 = 1 << 8;
const SR_M: u32 = 1 << 9;
pub const SR_BL: u32 = 1 << 28;
pub const SR_RB: u32 = 1 << 29;
pub const SR_MD: u32 = 1 << 30;
const SR_MASK: u32 = 0x7000_83F3;
const FP_PR: u32 = 1 << 19;
const FP_SZ: u32 = 1 << 20;
const FP_FR: u32 = 1 << 21;

// ---- dispatch -------------------------------------------------------------
//
// One handler per instruction form: each is `exec` with the deciding opcode
// bits known at compile time, so the decoding folds away.

type Handler<M> = fn(&mut Sh4, &mut M, u16);

/// Table slot of an opcode: its top nibble and low byte.
#[inline(always)]
fn key(op: u16) -> usize {
    (op >> 4 & 0xF00 | op & 0xFF) as usize
}

/// Drop the key bits that are operands, so those slots share one handler.
const fn form(k: u16) -> u16 {
    match k >> 8 {
        0x0 | 0x4 | 0xF => k,
        0x2 | 0x3 | 0x6 => k & 0xF0F,
        _ => k & 0xF00,
    }
}

fn run<M: Mem, const K: u16>(c: &mut Sh4, m: &mut M, op: u16) {
    let op = match K >> 8 {
        0x0 | 0x4 | 0xF => op & 0xF00,
        0x2 | 0x3 | 0x6 => op & 0xFF0,
        _ => op & 0xFFF,
    };
    c.exec(m, (K & 0xF00) << 4 | op | K & 0xFF);
}

macro_rules! table {
    ($($h:literal)*) => { table!(@rows [] $($h)*) };
    (@rows [$($done:tt)*]) => { [$($done)*] };
    (@rows [$($done:tt)*] $h:literal $($rest:literal)*) => {
        table!(@rows [$($done)* table!(@hi $h 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15),] $($rest)*)
    };
    (@hi $h:literal $($a:literal)*) => { [$(table!(@lo $h $a)),*] };
    (@lo $h:literal $a:literal) => { table!(@each $h $a 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15) };
    (@each $h:literal $a:literal $($b:literal)*) => { table!(@fns [$h $a] $($b)*) };
    (@fns $k:tt $($b:literal)*) => { [$(table!(@one $k $b)),*] };
    (@one [$h:literal $a:literal] $b:literal) => { run::<M, { form($h << 8 | $a << 4 | $b) }> as Handler<M> };
}

struct Table<M>(std::marker::PhantomData<M>);

impl<M: Mem> Table<M> {
    const ROWS: [[[Handler<M>; 16]; 16]; 16] = table!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    const T: &'static [Handler<M>; 4096] = &{
        let mut t = [Self::ROWS[0][0][0]; 4096];
        let mut i = 0;
        while i < 4096 {
            t[i] = Self::ROWS[i >> 8][i >> 4 & 15][i & 15];
            i += 1;
        }
        t
    };
}

pub struct Sh4 {
    /// Active general registers; `rb` is the inactive bank of R0-R7.
    pub r: [u32; 16],
    pub rb: [u32; 8],
    /// Active FP bank (FR) and the other one (XF), as raw bits.
    pub fr: [u32; 16],
    pub xf: [u32; 16],
    pub pc: u32,
    pub sr: u32,
    pub pr: u32,
    pub gbr: u32,
    pub vbr: u32,
    pub ssr: u32,
    pub spc: u32,
    pub sgr: u32,
    pub dbr: u32,
    pub mach: u32,
    pub macl: u32,
    pub fpscr: u32,
    pub fpul: u32,
    pub sleeping: bool,
    /// First undefined instruction met: (pc, opcode).
    pub stuck: Option<(u32, u16)>,
    /// Pending EXPEVT / TRA values the bus copies into its registers.
    pub expevt: u32,
    pub tra: u32,
}

#[inline(always)]
fn f(x: u32) -> f32 {
    f32::from_bits(x)
}

#[inline(always)]
fn single(x: f64) -> u32 {
    (x as f32).to_bits()
}

impl Default for Sh4 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sh4 {
    pub fn new() -> Sh4 {
        Sh4 {
            r: [0; 16],
            rb: [0; 8],
            fr: [0; 16],
            xf: [0; 16],
            pc: 0xA000_0000,
            sr: 0x7000_00F0,
            pr: 0,
            gbr: 0,
            vbr: 0,
            ssr: 0,
            spc: 0,
            sgr: 0,
            dbr: 0,
            mach: 0,
            macl: 0,
            fpscr: 0x0004_0001,
            fpul: 0,
            sleeping: false,
            stuck: None,
            expevt: 0,
            tra: 0,
        }
    }

    fn bank1(sr: u32) -> bool {
        sr & (SR_MD | SR_RB) == SR_MD | SR_RB
    }

    pub fn set_sr(&mut self, v: u32) {
        let v = v & SR_MASK;
        if Self::bank1(v) != Self::bank1(self.sr) {
            for i in 0..8 {
                std::mem::swap(&mut self.r[i], &mut self.rb[i]);
            }
        }
        self.sr = v;
    }

    pub fn set_fpscr(&mut self, v: u32) {
        let v = v & 0x003F_FFFF;
        if (v ^ self.fpscr) & FP_FR != 0 {
            std::mem::swap(&mut self.fr, &mut self.xf);
        }
        self.fpscr = v;
    }

    /// Enter an exception or interrupt handler.
    pub fn enter(&mut self, spc: u32, vector: u32) {
        self.spc = spc;
        self.ssr = self.sr;
        self.sgr = self.r[15];
        self.set_sr(self.sr | SR_MD | SR_RB | SR_BL);
        self.pc = self.vbr.wrapping_add(vector);
        self.sleeping = false;
    }

    #[inline(always)]
    fn set_t(&mut self, t: bool) {
        self.sr = (self.sr & !SR_T) | t as u32;
    }

    #[inline(always)]
    fn t(&self) -> bool {
        self.sr & SR_T != 0
    }

    #[inline(always)]
    fn dr(&self, n: usize) -> f64 {
        let n = n & 14;
        f64::from_bits((self.fr[n] as u64) << 32 | self.fr[n + 1] as u64)
    }

    #[inline(always)]
    fn set_dr(&mut self, n: usize, v: f64) {
        let (n, b) = (n & 14, v.to_bits());
        self.fr[n] = (b >> 32) as u32;
        self.fr[n + 1] = b as u32;
    }

    /// 64-bit FMOV register: odd numbers name the XD (other-bank) pairs.
    /// The first register of the pair sits at the lower memory address.
    #[inline(always)]
    fn pair(&self, n: usize) -> u64 {
        let b = if n & 1 != 0 { &self.xf } else { &self.fr };
        b[n & 14] as u64 | (b[(n & 14) + 1] as u64) << 32
    }

    #[inline(always)]
    fn set_pair(&mut self, n: usize, v: u64) {
        let b = if n & 1 != 0 { &mut self.xf } else { &mut self.fr };
        b[n & 14] = v as u32;
        b[(n & 14) + 1] = (v >> 32) as u32;
    }

    #[inline(always)]
    pub fn step<M: Mem>(&mut self, m: &mut M) {
        let op = m.fetch(self.pc);
        self.pc = self.pc.wrapping_add(2);
        Table::<M>::T[key(op)](self, m, op);
    }

    /// Run the delay slot, then continue at `target`.
    #[inline(always)]
    fn jump<M: Mem>(&mut self, m: &mut M, target: u32) {
        let op = m.fetch(self.pc);
        self.pc = self.pc.wrapping_add(2);
        if op != 0x0009 {
            Table::<M>::T[key(op)](self, m, op);
        }
        self.pc = target;
    }

    #[inline(never)]
    fn illegal<M: Mem>(&mut self, m: &mut M, op: u16) {
        if m.hle(self, op) {
            return;
        }
        let at = self.pc.wrapping_sub(2);
        if self.stuck.is_none() {
            self.stuck = Some((at, op));
        }
        self.expevt = 0x180;
        self.enter(at, 0x100);
    }

    #[inline(always)]
    fn exec<M: Mem>(&mut self, m: &mut M, op: u16) {
        let n = (op >> 8 & 15) as usize;
        let mm = (op >> 4 & 15) as usize;
        let d4 = (op & 15) as u32;
        let i8s = op as u8 as i8 as i32 as u32;
        let d8 = (op & 255) as u32;
        macro_rules! r {
            ($i:expr) => {
                self.r[$i]
            };
        }
        match op >> 12 {
            0x0 => self.op0(m, op, n, mm),
            0x1 => m.w32(r!(n).wrapping_add(d4 * 4), r!(mm)),
            0x2 => match op & 15 {
                0x0 => m.w8(r!(n), r!(mm) as u8),
                0x1 => m.w16(r!(n), r!(mm) as u16),
                0x2 => m.w32(r!(n), r!(mm)),
                0x4 => {
                    let (a, v) = (r!(n).wrapping_sub(1), r!(mm));
                    m.w8(a, v as u8);
                    r!(n) = a;
                },
                0x5 => {
                    let (a, v) = (r!(n).wrapping_sub(2), r!(mm));
                    m.w16(a, v as u16);
                    r!(n) = a;
                },
                0x6 => {
                    let (a, v) = (r!(n).wrapping_sub(4), r!(mm));
                    m.w32(a, v);
                    r!(n) = a;
                },
                0x7 => {
                    // DIV0S
                    let (q, mb) = (r!(n) >> 31, r!(mm) >> 31);
                    self.sr = (self.sr & !(SR_Q | SR_M | SR_T)) | q << 8 | mb << 9 | (q ^ mb);
                },
                0x8 => self.set_t(r!(n) & r!(mm) == 0),
                0x9 => r!(n) &= r!(mm),
                0xA => r!(n) ^= r!(mm),
                0xB => r!(n) |= r!(mm),
                0xC => {
                    let x = r!(n) ^ r!(mm);
                    self.set_t(x.to_le_bytes().contains(&0));
                },
                0xD => r!(n) = r!(n) >> 16 | r!(mm) << 16,
                0xE => self.macl = (r!(n) as u16 as u32) * (r!(mm) as u16 as u32),
                0xF => self.macl = (r!(n) as i16 as i32 * r!(mm) as i16 as i32) as u32,
                _ => self.illegal(m, op),
            },
            0x3 => {
                let (a, b) = (r!(n), r!(mm));
                match op & 15 {
                    0x0 => self.set_t(a == b),
                    0x2 => self.set_t(a >= b),
                    0x3 => self.set_t(a as i32 >= b as i32),
                    0x4 => self.div1(n, mm),
                    0x5 => {
                        let p = a as u64 * b as u64;
                        self.mach = (p >> 32) as u32;
                        self.macl = p as u32;
                    },
                    0x6 => self.set_t(a > b),
                    0x7 => self.set_t(a as i32 > b as i32),
                    0x8 => r!(n) = a.wrapping_sub(b),
                    0xA => {
                        let (x, c1) = a.overflowing_sub(b);
                        let (x, c2) = x.overflowing_sub(self.sr & 1);
                        r!(n) = x;
                        self.set_t(c1 | c2);
                    },
                    0xB => {
                        let (x, v) = (a as i32).overflowing_sub(b as i32);
                        r!(n) = x as u32;
                        self.set_t(v);
                    },
                    0xC => r!(n) = a.wrapping_add(b),
                    0xD => {
                        let p = (a as i32 as i64 * b as i32 as i64) as u64;
                        self.mach = (p >> 32) as u32;
                        self.macl = p as u32;
                    },
                    0xE => {
                        let (x, c1) = a.overflowing_add(b);
                        let (x, c2) = x.overflowing_add(self.sr & 1);
                        r!(n) = x;
                        self.set_t(c1 | c2);
                    },
                    0xF => {
                        let (x, v) = (a as i32).overflowing_add(b as i32);
                        r!(n) = x as u32;
                        self.set_t(v);
                    },
                    _ => self.illegal(m, op),
                }
            },
            0x4 => self.op4(m, op, n, mm),
            0x5 => r!(n) = m.r32(r!(mm).wrapping_add(d4 * 4)),
            0x6 => {
                let b = r!(mm);
                match op & 15 {
                    0x0 => r!(n) = m.r8(b) as i8 as u32,
                    0x1 => r!(n) = m.r16(b) as i16 as u32,
                    0x2 => r!(n) = m.r32(b),
                    0x3 => r!(n) = b,
                    0x4 => {
                        let v = m.r8(b) as i8 as u32;
                        r!(mm) = b.wrapping_add(1);
                        r!(n) = v;
                    },
                    0x5 => {
                        let v = m.r16(b) as i16 as u32;
                        r!(mm) = b.wrapping_add(2);
                        r!(n) = v;
                    },
                    0x6 => {
                        let v = m.r32(b);
                        r!(mm) = b.wrapping_add(4);
                        r!(n) = v;
                    },
                    0x7 => r!(n) = !b,
                    0x8 => r!(n) = (b & 0xFFFF_0000) | (b as u16).swap_bytes() as u32,
                    0x9 => r!(n) = b.rotate_left(16),
                    0xA => {
                        let (x, c1) = 0u32.overflowing_sub(b);
                        let (x, c2) = x.overflowing_sub(self.sr & 1);
                        r!(n) = x;
                        self.set_t(c1 | c2);
                    },
                    0xB => r!(n) = b.wrapping_neg(),
                    0xC => r!(n) = b as u8 as u32,
                    0xD => r!(n) = b as u16 as u32,
                    0xE => r!(n) = b as i8 as u32,
                    _ => r!(n) = b as i16 as u32,
                }
            },
            0x7 => r!(n) = r!(n).wrapping_add(i8s),
            0x8 => match n {
                0x0 => m.w8(r!(mm).wrapping_add(d4), r!(0) as u8),
                0x1 => m.w16(r!(mm).wrapping_add(d4 * 2), r!(0) as u16),
                0x4 => r!(0) = m.r8(r!(mm).wrapping_add(d4)) as i8 as u32,
                0x5 => r!(0) = m.r16(r!(mm).wrapping_add(d4 * 2)) as i16 as u32,
                0x8 => self.set_t(r!(0) == i8s),
                0x9 | 0xB => {
                    if self.t() == (n == 9) {
                        self.pc = self.pc.wrapping_add(2).wrapping_add(i8s << 1);
                    }
                },
                0xD | 0xF => {
                    if self.t() == (n == 0xD) {
                        let t = self.pc.wrapping_add(2).wrapping_add(i8s << 1);
                        self.jump(m, t);
                    }
                },
                _ => self.illegal(m, op),
            },
            0x9 => r!(n) = m.r16(self.pc.wrapping_add(2).wrapping_add(d8 * 2)) as i16 as u32,
            0xA | 0xB => {
                let d = ((op << 4) as i16 as i32 >> 3) as u32;
                let t = self.pc.wrapping_add(2).wrapping_add(d);
                if op >> 12 == 0xB {
                    self.pr = self.pc.wrapping_add(2);
                }
                self.jump(m, t);
            },
            0xC => match n {
                0x0 => m.w8(self.gbr.wrapping_add(d8), r!(0) as u8),
                0x1 => m.w16(self.gbr.wrapping_add(d8 * 2), r!(0) as u16),
                0x2 => m.w32(self.gbr.wrapping_add(d8 * 4), r!(0)),
                0x3 => {
                    self.tra = d8 << 2;
                    self.expevt = 0x160;
                    self.enter(self.pc, 0x100);
                },
                0x4 => r!(0) = m.r8(self.gbr.wrapping_add(d8)) as i8 as u32,
                0x5 => r!(0) = m.r16(self.gbr.wrapping_add(d8 * 2)) as i16 as u32,
                0x6 => r!(0) = m.r32(self.gbr.wrapping_add(d8 * 4)),
                0x7 => r!(0) = (self.pc.wrapping_add(2) & !3).wrapping_add(d8 * 4),
                0x8 => self.set_t(r!(0) & d8 == 0),
                0x9 => r!(0) &= d8,
                0xA => r!(0) ^= d8,
                0xB => r!(0) |= d8,
                _ => {
                    let a = self.gbr.wrapping_add(r!(0));
                    let v = m.r8(a);
                    match n {
                        0xC => self.set_t(v & d8 as u8 == 0),
                        0xD => m.w8(a, v & d8 as u8),
                        0xE => m.w8(a, v ^ d8 as u8),
                        _ => m.w8(a, v | d8 as u8),
                    }
                },
            },
            0xD => r!(n) = m.r32((self.pc.wrapping_add(2) & !3).wrapping_add(d8 * 4)),
            0xE => r!(n) = i8s,
            _ => self.opf(m, op, n, mm),
        }
    }

    fn div1(&mut self, n: usize, mm: usize) {
        let old_q = self.sr & SR_Q != 0;
        let mbit = self.sr & SR_M != 0;
        let b = self.r[mm];
        let hi = self.r[n] >> 31 != 0;
        let a = self.r[n] << 1 | (self.sr & 1);
        let (x, carry) = if old_q == mbit { a.overflowing_sub(b) } else { a.overflowing_add(b) };
        self.r[n] = x;
        let q = hi ^ mbit ^ carry;
        self.sr = (self.sr & !(SR_Q | SR_T)) | (q as u32) << 8 | (q == mbit) as u32;
    }

    #[inline(always)]
    fn op0<M: Mem>(&mut self, m: &mut M, op: u16, n: usize, mm: usize) {
        let r0 = self.r[0];
        let ea = r0.wrapping_add(self.r[n]);
        let eb = r0.wrapping_add(self.r[mm]);
        match op & 15 {
            0x4 => return m.w8(ea, self.r[mm] as u8),
            0x5 => return m.w16(ea, self.r[mm] as u16),
            0x6 => return m.w32(ea, self.r[mm]),
            0x7 => {
                self.macl = self.r[n].wrapping_mul(self.r[mm]);
                return;
            },
            0xC => {
                self.r[n] = m.r8(eb) as i8 as u32;
                return;
            },
            0xD => {
                self.r[n] = m.r16(eb) as i16 as u32;
                return;
            },
            0xE => {
                self.r[n] = m.r32(eb);
                return;
            },
            0xF => return self.mac_l(m, n, mm),
            _ => {},
        }
        if op & 0x8F == 0x82 {
            self.r[n] = self.rb[mm & 7]; // STC Rm_BANK,Rn
            return;
        }
        match op & 0xFF {
            0x02 => self.r[n] = self.sr,
            0x12 => self.r[n] = self.gbr,
            0x22 => self.r[n] = self.vbr,
            0x32 => self.r[n] = self.ssr,
            0x42 => self.r[n] = self.spc,
            0x03 | 0x23 => {
                let t = self.pc.wrapping_add(2).wrapping_add(self.r[n]);
                if op & 0xFF == 0x03 {
                    self.pr = self.pc.wrapping_add(2);
                }
                self.jump(m, t);
            },
            0x83 => m.pref(self.r[n]),
            0x93 | 0xA3 | 0xB3 => {}, // OCBI / OCBP / OCBWB: no cache model
            0xC3 => m.w32(self.r[n], r0),
            0x0A => self.r[n] = self.mach,
            0x1A => self.r[n] = self.macl,
            0x2A => self.r[n] = self.pr,
            0x3A => self.r[n] = self.sgr,
            0x5A => self.r[n] = self.fpul,
            0x6A => self.r[n] = self.fpscr,
            0xFA => self.r[n] = self.dbr,
            0x29 => self.r[n] = self.sr & 1,
            _ => match op {
                0x0008 => self.set_t(false),
                0x0018 => self.set_t(true),
                0x0028 => {
                    self.mach = 0;
                    self.macl = 0;
                },
                0x0048 => self.sr &= !SR_S,
                0x0058 => self.sr |= SR_S,
                0x0038 | 0x0009 => {}, // LDTLB (no MMU) / NOP
                0x0019 => self.sr &= !(SR_M | SR_Q | SR_T),
                0x000B => {
                    let t = self.pr;
                    self.jump(m, t);
                },
                0x001B => self.sleeping = true,
                0x002B => {
                    // the slot sees the restored SR but still the old R0-R7 bank
                    let (t, sr, old) = (self.spc, self.ssr & SR_MASK, self.sr);
                    self.sr = sr;
                    self.jump(m, t);
                    let sr = self.sr;
                    self.sr = old;
                    self.set_sr(sr);
                },
                _ => self.illegal(m, op),
            },
        }
    }

    fn mac_l<M: Mem>(&mut self, m: &mut M, n: usize, mm: usize) {
        let a = m.r32(self.r[n]) as i32 as i64;
        self.r[n] = self.r[n].wrapping_add(4);
        let b = m.r32(self.r[mm]) as i32 as i64;
        self.r[mm] = self.r[mm].wrapping_add(4);
        let mut acc = ((self.mach as u64) << 32 | self.macl as u64) as i64;
        if self.sr & SR_S != 0 {
            // saturate to 48 bits
            acc = (acc << 16 >> 16).saturating_add(a * b);
            acc = acc.clamp(-(1 << 47), (1 << 47) - 1);
        } else {
            acc = acc.wrapping_add(a * b);
        }
        self.mach = (acc >> 32) as u32;
        self.macl = acc as u32;
    }

    fn mac_w<M: Mem>(&mut self, m: &mut M, n: usize, mm: usize) {
        let a = m.r16(self.r[n]) as i16 as i64;
        self.r[n] = self.r[n].wrapping_add(2);
        let b = m.r16(self.r[mm]) as i16 as i64;
        self.r[mm] = self.r[mm].wrapping_add(2);
        if self.sr & SR_S != 0 {
            let s = self.macl as i32 as i64 + a * b;
            let c = s.clamp(i32::MIN as i64, i32::MAX as i64);
            if c != s {
                self.mach |= 1;
            }
            self.macl = c as u32;
        } else {
            let acc = ((self.mach as u64) << 32 | self.macl as u64).wrapping_add((a * b) as u64);
            self.mach = (acc >> 32) as u32;
            self.macl = acc as u32;
        }
    }

    #[inline(always)]
    fn op4<M: Mem>(&mut self, m: &mut M, op: u16, n: usize, mm: usize) {
        let v = self.r[n];
        match op & 15 {
            0xC | 0xD => {
                let s = self.r[mm];
                let arith = op & 15 == 0xC;
                self.r[n] = if s >> 31 == 0 {
                    v << (s & 31)
                } else if s & 31 == 0 {
                    if arith { (v as i32 >> 31) as u32 } else { 0 }
                } else if arith {
                    (v as i32 >> (32 - (s & 31))) as u32
                } else {
                    v >> (32 - (s & 31))
                };
                return;
            },
            0xF => return self.mac_w(m, n, mm),
            _ => {},
        }
        macro_rules! push {
            ($v:expr) => {{
                let x = $v;
                let a = v.wrapping_sub(4);
                m.w32(a, x);
                self.r[n] = a;
            }};
        }
        macro_rules! pop {
            () => {{
                let x = m.r32(v);
                self.r[n] = v.wrapping_add(4);
                x
            }};
        }
        // banked register moves
        match op & 0x8F {
            0x83 => return push!(self.rb[mm & 7]),
            0x87 => {
                self.rb[mm & 7] = pop!();
                return;
            },
            0x8E => {
                self.rb[mm & 7] = v;
                return;
            },
            _ => {},
        }
        match op & 0xFF {
            0x00 | 0x20 => {
                self.set_t(v >> 31 != 0);
                self.r[n] = v << 1;
            },
            0x01 => {
                self.set_t(v & 1 != 0);
                self.r[n] = v >> 1;
            },
            0x21 => {
                self.set_t(v & 1 != 0);
                self.r[n] = (v as i32 >> 1) as u32;
            },
            0x04 => {
                self.set_t(v >> 31 != 0);
                self.r[n] = v.rotate_left(1);
            },
            0x05 => {
                self.set_t(v & 1 != 0);
                self.r[n] = v.rotate_right(1);
            },
            0x24 => {
                self.r[n] = v << 1 | (self.sr & 1);
                self.set_t(v >> 31 != 0);
            },
            0x25 => {
                self.r[n] = v >> 1 | (self.sr & 1) << 31;
                self.set_t(v & 1 != 0);
            },
            0x08 => self.r[n] = v << 2,
            0x18 => self.r[n] = v << 8,
            0x28 => self.r[n] = v << 16,
            0x09 => self.r[n] = v >> 2,
            0x19 => self.r[n] = v >> 8,
            0x29 => self.r[n] = v >> 16,
            0x10 => {
                self.r[n] = v.wrapping_sub(1);
                self.set_t(v == 1);
            },
            0x11 => self.set_t(v as i32 >= 0),
            0x15 => self.set_t(v as i32 > 0),
            0x1B => {
                let b = m.r8(v);
                self.set_t(b == 0);
                m.w8(v, b | 0x80);
            },
            0x0B | 0x2B => {
                if op & 0xFF == 0x0B {
                    self.pr = self.pc.wrapping_add(2);
                }
                self.jump(m, v);
            },
            0x02 => push!(self.mach),
            0x12 => push!(self.macl),
            0x22 => push!(self.pr),
            0x32 => push!(self.sgr),
            0x52 => push!(self.fpul),
            0x62 => push!(self.fpscr),
            0xF2 => push!(self.dbr),
            0x03 => push!(self.sr),
            0x13 => push!(self.gbr),
            0x23 => push!(self.vbr),
            0x33 => push!(self.ssr),
            0x43 => push!(self.spc),
            0x06 => self.mach = pop!(),
            0x16 => self.macl = pop!(),
            0x26 => self.pr = pop!(),
            0x56 => self.fpul = pop!(),
            0x66 => {
                let x = pop!();
                self.set_fpscr(x);
            },
            0xF6 => self.dbr = pop!(),
            0x07 => {
                let x = pop!();
                self.set_sr(x);
            },
            0x17 => self.gbr = pop!(),
            0x27 => self.vbr = pop!(),
            0x37 => self.ssr = pop!(),
            0x47 => self.spc = pop!(),
            0x0A => self.mach = v,
            0x1A => self.macl = v,
            0x2A => self.pr = v,
            0x5A => self.fpul = v,
            0x6A => self.set_fpscr(v),
            0xFA => self.dbr = v,
            0x0E => self.set_sr(v),
            0x1E => self.gbr = v,
            0x2E => self.vbr = v,
            0x3E => self.ssr = v,
            0x4E => self.spc = v,
            _ => self.illegal(m, op),
        }
    }

    #[inline(always)]
    fn opf<M: Mem>(&mut self, m: &mut M, op: u16, n: usize, mm: usize) {
        let dbl = self.fpscr & FP_PR != 0;
        let sz = self.fpscr & FP_SZ != 0;
        macro_rules! arith {
            ($o:tt) => {
                if dbl {
                    let v = self.dr(n) $o self.dr(mm);
                    self.set_dr(n, v)
                } else {
                    self.fr[n] = (f(self.fr[n]) $o f(self.fr[mm])).to_bits()
                }
            };
        }
        match op & 15 {
            0x0 => arith!(+),
            0x1 => arith!(-),
            0x2 => arith!(*),
            0x3 => arith!(/),
            0x4 => {
                let t = if dbl { self.dr(n) == self.dr(mm) } else { f(self.fr[n]) == f(self.fr[mm]) };
                self.set_t(t);
            },
            0x5 => {
                let t = if dbl { self.dr(n) > self.dr(mm) } else { f(self.fr[n]) > f(self.fr[mm]) };
                self.set_t(t);
            },
            0x6 | 0x8 | 0x9 => {
                let b = self.r[mm];
                let a = if op & 15 == 6 { b.wrapping_add(self.r[0]) } else { b };
                if sz {
                    let v = m.r64(a);
                    self.set_pair(n, v);
                } else {
                    self.fr[n] = m.r32(a);
                }
                if op & 15 == 9 {
                    self.r[mm] = b.wrapping_add(if sz { 8 } else { 4 });
                }
            },
            0x7 | 0xA | 0xB => {
                let b = self.r[n];
                let a = match op & 15 {
                    7 => b.wrapping_add(self.r[0]),
                    0xA => b,
                    _ => b.wrapping_sub(if sz { 8 } else { 4 }),
                };
                if sz {
                    m.w64(a, self.pair(mm));
                } else {
                    m.w32(a, self.fr[mm]);
                }
                if op & 15 == 0xB {
                    self.r[n] = a;
                }
            },
            0xC => {
                if sz {
                    let v = self.pair(mm);
                    self.set_pair(n, v);
                } else {
                    self.fr[n] = self.fr[mm];
                }
            },
            0xE => {
                // single rounding; f64 holds the product exactly and is far
                // cheaper than a software fma
                let v = f(self.fr[0]) as f64 * f(self.fr[mm]) as f64 + f(self.fr[n]) as f64;
                self.fr[n] = single(v);
            },
            0xD => match mm {
                0x0 => self.fr[n] = self.fpul,
                0x1 => self.fpul = self.fr[n],
                0x2 => {
                    let i = self.fpul as i32;
                    if dbl {
                        self.set_dr(n, i as f64);
                    } else {
                        self.fr[n] = (i as f32).to_bits();
                    }
                },
                0x3 => {
                    let v = if dbl { self.dr(n) } else { f(self.fr[n]) as f64 };
                    self.fpul = if v.is_nan() { 0x8000_0000 } else { v as i32 as u32 };
                },
                0x4 => self.fr[if dbl { n & 14 } else { n }] ^= 0x8000_0000,
                0x5 => self.fr[if dbl { n & 14 } else { n }] &= 0x7FFF_FFFF,
                0x6 => {
                    if dbl {
                        let v = self.dr(n).sqrt();
                        self.set_dr(n, v);
                    } else {
                        self.fr[n] = f(self.fr[n]).sqrt().to_bits();
                    }
                },
                0x7 => self.fr[n] = single(1.0 / (f(self.fr[n]) as f64).sqrt()),
                0x8 => self.fr[n] = 0,
                0x9 => self.fr[n] = 0x3F80_0000,
                0xA => {
                    let v = f(self.fpul) as f64;
                    self.set_dr(n, v);
                },
                0xB => self.fpul = single(self.dr(n)),
                0xE => {
                    // FIPR FVm,FVn
                    let (a, b) = (n & 12, (n & 3) * 4);
                    let mut s = 0f64;
                    for i in 0..4 {
                        s += f(self.fr[a + i]) as f64 * f(self.fr[b + i]) as f64;
                    }
                    self.fr[a + 3] = single(s);
                },
                0xF => {
                    if n & 1 == 0 {
                        // FSCA FPUL,DRn
                        let (s, c) = fsca(self.fpul as u16);
                        self.fr[n] = s.to_bits();
                        self.fr[n + 1] = c.to_bits();
                    } else if n & 3 == 1 {
                        // FTRV XMTRX,FVn
                        let b = n & 12;
                        let v: [f32; 4] = std::array::from_fn(|i| f(self.fr[b + i]));
                        for i in 0..4 {
                            let x = f(self.xf[i]) * v[0]
                                + f(self.xf[4 + i]) * v[1]
                                + f(self.xf[8 + i]) * v[2]
                                + f(self.xf[12 + i]) * v[3];
                            self.fr[b + i] = x.to_bits();
                        }
                    } else if op == 0xFBFD {
                        self.set_fpscr(self.fpscr ^ FP_FR);
                    } else if op == 0xF3FD {
                        self.fpscr ^= FP_SZ;
                    } else {
                        self.illegal(m, op);
                    }
                },
                _ => self.illegal(m, op),
            },
            _ => self.illegal(m, op),
        }
    }
}

/// FSCA: sine and cosine of a 16-bit angle (65536 = full turn), exact at the
/// quadrant points like the hardware table.
fn fsca(a: u16) -> (f32, f32) {
    use std::sync::OnceLock;
    static T: OnceLock<Vec<f32>> = OnceLock::new();
    let t = T.get_or_init(|| {
        (0..65536u32)
            .map(|i| match i {
                0 | 0x8000 => 0.0,
                0x4000 => 1.0,
                0xC000 => -1.0,
                _ => (i as f64 * std::f64::consts::TAU / 65536.0).sin() as f32,
            })
            .collect()
    });
    (t[a as usize], t[a.wrapping_add(0x4000) as usize])
}
