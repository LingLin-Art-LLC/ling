//! ARM7DI interpreter (ARMv3, no Thumb) — the AICA sound CPU.

pub trait ArmBus {
    fn r32(&mut self, a: u32) -> u32;
    fn r8(&mut self, a: u32) -> u8;
    fn w32(&mut self, a: u32, v: u32);
    fn w8(&mut self, a: u32, v: u8);
}

const N: u32 = 1 << 31;
const Z: u32 = 1 << 30;
const C: u32 = 1 << 29;
const V: u32 = 1 << 28;
const MODE_FIQ: u32 = 0x11;

pub struct Arm7 {
    /// r15 holds the address of the instruction being executed + 8.
    pub r: [u32; 16],
    pub cpsr: u32,
    spsr: [u32; 6],
    /// r13-r14 per bank (usr, fiq, irq, svc, abt, und).
    bank: [[u32; 2]; 6],
    /// The inactive copy of r8-r12 (FIQ versus everyone else).
    hi: [u32; 5],
    next: u32,
}

fn bank_of(cpsr: u32) -> usize {
    match cpsr & 0x1F {
        0x11 => 1,
        0x12 => 2,
        0x13 => 3,
        0x17 => 4,
        0x1B => 5,
        _ => 0,
    }
}

impl Default for Arm7 {
    fn default() -> Self {
        Self::new()
    }
}

impl Arm7 {
    pub fn new() -> Arm7 {
        Arm7 { r: [0; 16], cpsr: 0xD3, spsr: [0; 6], bank: [[0; 2]; 6], hi: [0; 5], next: 0 }
    }

    fn set_cpsr(&mut self, v: u32) {
        let (a, b) = (bank_of(self.cpsr), bank_of(v));
        if a != b {
            self.bank[a] = [self.r[13], self.r[14]];
            [self.r[13], self.r[14]] = self.bank[b];
            if (a == 1) != (b == 1) {
                for i in 0..5 {
                    std::mem::swap(&mut self.r[8 + i], &mut self.hi[i]);
                }
            }
        }
        self.cpsr = v;
    }

    fn exception(&mut self, mode: u32, vector: u32, lr: u32) {
        let old = self.cpsr;
        let f = if mode == MODE_FIQ { 0x40 } else { 0 };
        self.set_cpsr(old & !0x1F | mode | 0x80 | f);
        self.spsr[bank_of(mode)] = old;
        self.r[14] = lr;
        self.next = vector;
    }

    pub fn step<B: ArmBus>(&mut self, b: &mut B, fiq: bool) {
        if fiq && self.cpsr & 0x40 == 0 {
            let lr = self.next.wrapping_add(4);
            self.exception(MODE_FIQ, 0x1C, lr);
        }
        let pc = self.next;
        let op = b.r32(pc);
        self.next = pc.wrapping_add(4);
        self.r[15] = pc.wrapping_add(8);
        if self.cond(op >> 28) {
            self.exec(b, op);
        }
    }

    fn cond(&self, c: u32) -> bool {
        let f = |b: u32| self.cpsr & b != 0;
        let r = match c >> 1 {
            0 => f(Z),
            1 => f(C),
            2 => f(N),
            3 => f(V),
            4 => f(C) && !f(Z),
            5 => f(N) == f(V),
            6 => !f(Z) && f(N) == f(V),
            _ => return c == 14,
        };
        r != (c & 1 != 0)
    }

    fn set(&mut self, d: usize, v: u32) {
        self.r[d] = v;
        if d == 15 {
            self.next = v & !3;
        }
    }

    /// Barrel shifter; returns (value, carry out).
    fn shift(&self, op: u32, by_reg: bool) -> (u32, bool) {
        let mut v = self.r[(op & 15) as usize];
        let c = self.cpsr & C != 0;
        let kind = op >> 5 & 3;
        let n = if by_reg {
            if op & 15 == 15 {
                v = v.wrapping_add(4);
            }
            let n = self.r[(op >> 8 & 15) as usize] & 0xFF;
            if n == 0 {
                return (v, c);
            }
            n
        } else {
            match (kind, op >> 7 & 31) {
                (0, 0) => return (v, c),
                (3, 0) => return (v >> 1 | (c as u32) << 31, v & 1 != 0), // RRX
                (_, 0) => 32,
                (_, n) => n,
            }
        };
        match kind {
            0 => match n {
                1..=31 => (v << n, v >> (32 - n) & 1 != 0),
                32 => (0, v & 1 != 0),
                _ => (0, false),
            },
            1 => match n {
                1..=31 => (v >> n, v >> (n - 1) & 1 != 0),
                32 => (0, v >> 31 != 0),
                _ => (0, false),
            },
            2 => {
                let n = n.min(32);
                (((v as i32 as i64) >> n) as u32, (v as i32 as i64) >> (n - 1) & 1 != 0)
            },
            _ => {
                let r = v.rotate_right(n & 31);
                (r, r >> 31 != 0)
            },
        }
    }

    fn exec<B: ArmBus>(&mut self, b: &mut B, op: u32) {
        let rn = (op >> 16 & 15) as usize;
        let rd = (op >> 12 & 15) as usize;
        match op >> 25 & 7 {
            0 if op & 0xF0 == 0x90 => {
                let rm = self.r[(op & 15) as usize];
                if op >> 24 & 1 != 0 {
                    // SWP / SWPB
                    let a = self.r[rn];
                    if op >> 22 & 1 != 0 {
                        let v = b.r8(a);
                        b.w8(a, rm as u8);
                        self.r[rd] = v as u32;
                    } else {
                        let v = b.r32(a & !3).rotate_right((a & 3) * 8);
                        b.w32(a & !3, rm);
                        self.r[rd] = v;
                    }
                } else {
                    // MUL / MLA: destination sits in the Rn field
                    let mut v = rm.wrapping_mul(self.r[(op >> 8 & 15) as usize]);
                    if op >> 21 & 1 != 0 {
                        v = v.wrapping_add(self.r[rd]);
                    }
                    self.r[rn] = v;
                    if op >> 20 & 1 != 0 {
                        self.cpsr = self.cpsr & !(N | Z) | v & N | if v == 0 { Z } else { 0 };
                    }
                }
            },
            0 | 1 => self.alu(op, rn, rd),
            2 | 3 => {
                let off = if op >> 25 & 1 != 0 { self.shift(op, false).0 } else { op & 0xFFF };
                let base = self.r[rn];
                let moved = if op >> 23 & 1 != 0 { base.wrapping_add(off) } else { base.wrapping_sub(off) };
                let pre = op >> 24 & 1 != 0;
                let a = if pre { moved } else { base };
                let byte = op >> 22 & 1 != 0;
                if op >> 20 & 1 != 0 {
                    let v = if byte { b.r8(a) as u32 } else { b.r32(a & !3).rotate_right((a & 3) * 8) };
                    if !pre || op >> 21 & 1 != 0 {
                        self.r[rn] = moved;
                    }
                    self.set(rd, v);
                } else {
                    let v = self.r[rd].wrapping_add(if rd == 15 { 4 } else { 0 });
                    if byte {
                        b.w8(a, v as u8)
                    } else {
                        b.w32(a & !3, v)
                    }
                    if !pre || op >> 21 & 1 != 0 {
                        self.r[rn] = moved;
                    }
                }
            },
            4 => self.block(b, op, rn),
            5 => {
                let t = self.r[15].wrapping_add(((op << 8) as i32 >> 6) as u32);
                if op >> 24 & 1 != 0 {
                    self.r[14] = self.next;
                }
                self.next = t;
            },
            7 if op >> 24 & 1 != 0 => {
                let lr = self.next;
                self.exception(0x13, 8, lr);
            },
            _ => {
                let lr = self.next;
                self.exception(0x1B, 4, lr);
            },
        }
    }

    fn block<B: ArmBus>(&mut self, b: &mut B, op: u32, rn: usize) {
        let n = (op & 0xFFFF).count_ones() * 4;
        let base = self.r[rn];
        let (up, pre) = (op >> 23 & 1 != 0, op >> 24 & 1 != 0);
        let end = if up { base.wrapping_add(n) } else { base.wrapping_sub(n) };
        let mut a = if up { base } else { end };
        if pre == up {
            a = a.wrapping_add(4);
        }
        let load = op >> 20 & 1 != 0;
        let s = op >> 22 & 1 != 0;
        // S without a PC load transfers the user-mode registers
        let user = s && !(load && op >> 15 & 1 != 0);
        let saved = self.cpsr;
        if user {
            self.set_cpsr(saved & !0x1F | 0x1F);
        }
        let wb = op >> 21 & 1 != 0;
        if wb && load {
            self.r[rn] = end;
        }
        for i in (0..16).filter(|i| op >> i & 1 != 0) {
            if load {
                let v = b.r32(a & !3);
                self.set(i, v);
            } else {
                b.w32(a & !3, self.r[i].wrapping_add(if i == 15 { 4 } else { 0 }));
            }
            a = a.wrapping_add(4);
        }
        if wb && !load {
            self.r[rn] = end;
        }
        if user {
            self.set_cpsr(saved);
        } else if s {
            let v = self.spsr[bank_of(self.cpsr)];
            self.set_cpsr(v);
        }
    }

    fn alu(&mut self, op: u32, rn: usize, rd: usize) {
        let s = op >> 20 & 1 != 0;
        let code = op >> 21 & 15;
        let imm = op >> 25 & 1 != 0;
        let by_reg = !imm && op >> 4 & 1 != 0;
        let (y, sc) = if imm {
            let r = (op >> 8 & 15) * 2;
            let v = (op & 0xFF).rotate_right(r);
            (v, if r == 0 { self.cpsr & C != 0 } else { v >> 31 != 0 })
        } else {
            self.shift(op, by_reg)
        };
        if !s && (8..12).contains(&code) {
            // MRS / MSR
            let sp = op >> 22 & 1 != 0;
            let k = bank_of(self.cpsr);
            if op >> 21 & 1 == 0 {
                self.r[rd] = if sp { self.spsr[k] } else { self.cpsr };
            } else {
                let mut m = 0;
                if op >> 16 & 1 != 0 {
                    m |= 0xFF;
                }
                if op >> 19 & 1 != 0 {
                    m |= 0xFF00_0000;
                }
                if sp {
                    self.spsr[k] = self.spsr[k] & !m | y & m;
                } else {
                    let v = self.cpsr & !m | y & m;
                    self.set_cpsr(v);
                }
            }
            return;
        }
        let x = self.r[rn].wrapping_add(if by_reg && rn == 15 { 4 } else { 0 });
        let ci = (self.cpsr & C != 0) as u64;
        // every arithmetic op is an add with carry of possibly inverted inputs
        let add = |p: u32, q: u32, c: u64| {
            let t = p as u64 + q as u64 + c;
            let r = t as u32;
            (r, t >> 32 != 0, ((p ^ r) & (q ^ r)) >> 31 != 0)
        };
        let v0 = self.cpsr & V != 0;
        let (r, c, v) = match code {
            0 | 8 => (x & y, sc, v0),
            1 | 9 => (x ^ y, sc, v0),
            2 | 10 => add(x, !y, 1),
            3 => add(!x, y, 1),
            4 | 11 => add(x, y, 0),
            5 => add(x, y, ci),
            6 => add(x, !y, ci),
            7 => add(!x, y, ci),
            12 => (x | y, sc, v0),
            13 => (y, sc, v0),
            14 => (x & !y, sc, v0),
            _ => (!y, sc, v0),
        };
        if s {
            if rd == 15 && !(8..12).contains(&code) {
                let v = self.spsr[bank_of(self.cpsr)];
                self.set_cpsr(v);
            } else {
                self.cpsr = self.cpsr & 0x0FFF_FFFF
                    | r & N
                    | if r == 0 { Z } else { 0 }
                    | if c { C } else { 0 }
                    | if v { V } else { 0 };
            }
        }
        if !(8..12).contains(&code) {
            self.set(rd, r);
        }
    }
}
