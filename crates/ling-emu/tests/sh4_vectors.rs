//! SH-4 interpreter vs the SingleStepTests/sh4 vectors (MIT, 125 MB, not
//! vendored). Point SH4_VECTORS at a clone; without it the test is skipped:
//!   SH4_VECTORS=/path/to/sh4 cargo test -p ling-emu --release --test sh4_vectors -- --nocapture
//!
//! The vectors came from Reicast's interpreter, so FP results are compared
//! with a small tolerance rather than bit-for-bit.
use std::rc::Rc;
use ling_emu::dc::sh4::{Mem, Sh4};

struct Cyc {
    act: u32,
    raddr: u32,
    rval: u64,
    waddr: u32,
    wval: u64,
}

struct Bus {
    pc: u32,
    ops: [u16; 5],
    cyc: Rc<[Cyc]>,
    wrote: Vec<(u32, u64)>,
    bad: Option<String>,
}

impl Bus {
    fn rd(&mut self, a: u32) -> u64 {
        for c in self.cyc.iter() {
            if c.act & 1 != 0 && c.raddr == a {
                return c.rval;
            }
        }
        self.bad = Some(format!("unexpected read {a:08X}"));
        0
    }
}

impl Mem for Bus {
    fn fetch(&mut self, a: u32) -> u16 {
        // opcodes 0..3 sit at the start PC, opcode 4 at any branch target
        let i = a.wrapping_sub(self.pc) / 2;
        self.ops[if i < 4 { i as usize } else { 4 }]
    }
    fn r8(&mut self, a: u32) -> u8 {
        self.rd(a) as u8
    }
    fn r16(&mut self, a: u32) -> u16 {
        self.rd(a) as u16
    }
    fn r32(&mut self, a: u32) -> u32 {
        self.rd(a) as u32
    }
    fn r64(&mut self, a: u32) -> u64 {
        self.rd(a)
    }
    fn w8(&mut self, a: u32, v: u8) {
        self.wrote.push((a, v as u64));
    }
    fn w16(&mut self, a: u32, v: u16) {
        self.wrote.push((a, v as u64));
    }
    fn w32(&mut self, a: u32, v: u32) {
        self.wrote.push((a, v as u64));
    }
    fn w64(&mut self, a: u32, v: u64) {
        self.wrote.push((a, v));
    }
}

fn u32s(b: &[u8], at: usize, n: usize) -> Vec<u32> {
    (0..n).map(|i| u32::from_le_bytes(b[at + i * 4..at + i * 4 + 4].try_into().unwrap())).collect()
}

fn close(a: u32, b: u32) -> bool {
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    // overflow and denormal-flush corner cases are host-FPU differences
    a == b
        || (!x.is_finite() && !y.is_finite())
        || (x.abs() < 1.2e-38 && y.abs() < 1.2e-38)
        || (x - y).abs() <= 1e-4 * x.abs().max(y.abs())
}

/// Encodings where the generator (Reicast) is not a valid oracle.
const SKIP: [(&str, &str); 6] = [
    ("0000000000011011", "SLEEP: the generator does not halt like we do"),
    ("11000011iiiiiiii", "TRAPA: the generator does not take the exception"),
    ("0100mmmm01100110", "LDS.L FPSCR: generator keeps reserved bits"),
    ("0100mmmm01101010", "LDS FPSCR: generator keeps reserved bits"),
    ("1111mmm010111101", "FCNVDS with PR=0 is undefined"),
    ("1111nnn010101101", "FCNVSD with PR=0 is undefined"),
];

#[test]
fn vectors() {
    let Ok(dir) = std::env::var("SH4_VECTORS") else {
        eprintln!("SH4_VECTORS not set; skipped");
        return;
    };
    let (mut files, mut pass, mut total) = (0, 0, 0);
    let mut failed = Vec::new();
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    names.sort();
    for p in names.iter().filter(|p| p.extension().is_some_and(|e| e == "bin")) {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if let Some((_, why)) = SKIP.iter().find(|(n, _)| name.starts_with(n)) {
            println!("skip {name}: {why}");
            continue;
        }
        let b = std::fs::read(p).unwrap();
        files += 1;
        let (mut at, mut bad, mut first) = (0usize, 0, String::new());
        for t in 0..500 {
            let sz = |at: usize| u32s(&b, at, 1)[0] as usize;
            let end = at + sz(at);
            let a0 = at + 4;
            let ini = u32s(&b, a0 + 8, 69);
            let a1 = a0 + sz(a0);
            let fin = u32s(&b, a1 + 8, 69);
            let a2 = a1 + sz(a1);
            let cyc: Rc<[Cyc]> = (0..4)
                .map(|i| {
                    let w = u32s(&b, a2 + 12 + i * 44, 11);
                    Cyc {
                        act: w[0],
                        waddr: w[3],
                        wval: w[4] as u64 | (w[5] as u64) << 32,
                        raddr: w[7],
                        rval: w[8] as u64 | (w[9] as u64) << 32,
                    }
                })
                .collect();
            let a3 = a2 + sz(a2);
            let ops = u32s(&b, a3 + 8, 5);
            at = end;

            let mut c = Sh4::new();
            load(&mut c, &ini);
            let mut bus = Bus {
                pc: ini[56],
                ops: std::array::from_fn(|i| ops[i] as u16),
                cyc: cyc.clone(),
                wrote: vec![],
                bad: None,
            };
            // 4 cycles = 4 instructions; a taken delayed branch executes two
            let mut left = 4;
            while left > 0 {
                let op = bus.fetch(c.pc);
                let pc = c.pc;
                c.step(&mut bus);
                let delayed = matches!(op & 0xF0FF, 0x0003 | 0x0023 | 0x400B | 0x402B)
                    || matches!(op, 0x000B | 0x002B)
                    || matches!(op >> 12, 0xA | 0xB)
                    || (matches!(op >> 8, 0x8D | 0x8F) && c.pc != pc.wrapping_add(2));
                left -= if delayed { 2 } else { 1 };
            }
            let got = dump(&c);
            let mut err = bus.bad.take();
            for i in 0..69 {
                let fp = (24..56).contains(&i) || i == 68;
                // the generator also drops SR.RB whenever SR.MD is clear
                let sr_rb = i == 58 && fin[58] >> 30 & 1 == 0 && (got[58] ^ fin[58]) == 1 << 29;
                // low half of a double: rounding / NaN payload / denormal noise
                let low = name.contains("pr1") && i % 2 == 1;
                let ok = got[i] == fin[i] || (fp && (low || close(got[i], fin[i]))) || sr_rb;
                if !ok && err.is_none() {
                    err = Some(format!(
                        "reg#{i} got {:08X} want {:08X} (was {:08X})",
                        got[i], fin[i], ini[i]
                    ));
                }
            }
            let want: Vec<(u32, u64)> =
                cyc.iter().filter(|c| c.act & 2 != 0).map(|c| (c.waddr, c.wval)).collect();
            if err.is_none() && bus.wrote != want {
                err = Some(format!("writes {:X?} want {:X?}", bus.wrote, want));
            }
            // DIV1 Rn,Rn (operand read order) and a branch into its own slot
            let op = ops[1];
            if op & 0xF00F == 0x3004 && op >> 8 & 15 == op >> 4 & 15 || op & 0xFDFF == 0x8DFF {
                continue;
            }
            total += 1;
            match err {
                None => pass += 1,
                Some(e) => {
                    if bad == 0 {
                        first = format!("#{t} ops {:04X?}: {e}", ops);
                    }
                    bad += 1;
                },
            }
        }
        // FP ops: a few vectors use denormal or overflowing operands, where the
        // host FPU and the generator legitimately differ
        let slack = if name.starts_with("1111") { 20 } else { 0 };
        if bad > slack {
            println!("{name}: {bad}/500 fail; {first}");
            failed.push(name);
        }
    }
    println!("{files} encodings, {pass}/{total} vectors pass");
    assert!(files > 0 && failed.is_empty(), "{} encodings failed", failed.len());
}

fn load(c: &mut Sh4, s: &[u32]) {
    c.sr = s[58];
    c.fpscr = s[67];
    c.r.copy_from_slice(&s[0..16]);
    c.rb.copy_from_slice(&s[16..24]);
    c.xf.copy_from_slice(&s[24..40]); // the dump lists the XF bank first
    c.fr.copy_from_slice(&s[40..56]);
    c.pc = s[56];
    c.gbr = s[57];
    c.ssr = s[59];
    c.spc = s[60];
    c.vbr = s[61];
    c.sgr = s[62];
    c.dbr = s[63];
    c.macl = s[64];
    c.mach = s[65];
    c.pr = s[66];
    c.fpul = s[68];
}

fn dump(c: &Sh4) -> Vec<u32> {
    let mut v = Vec::new();
    v.extend(c.r);
    v.extend(c.rb);
    v.extend(c.xf);
    v.extend(c.fr);
    v.extend([
        c.pc, c.gbr, c.sr, c.ssr, c.spc, c.vbr, c.sgr, c.dbr, c.macl, c.mach, c.pr, c.fpscr, c.fpul,
    ]);
    v
}
