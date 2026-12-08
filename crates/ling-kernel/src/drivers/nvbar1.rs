//! NVIDIA GSP driver, stage 3b: give the screen back after GSP-RM boots (`gpu gsp fbfix`).
//!
//! Why the screen freezes: before GSP-RM, BAR1 is in physical mode (0xb80f40 bit 31 clear;
//! 0x001fff00 on the user's card), so BAR1 offset X is VRAM address X and the firmware
//! framebuffer LingOS draws on (BAR1 + 0) is the surface the display engine scans out (VRAM 0,
//! inside FB region 0 that RM reserves). Booting GSP-RM points BAR1 at an instance block in RM's
//! heap (0xb80f40 = 0x801f5991 on the user's card; 0xb80f48 is BAR2) whose page directory
//! (GspStaticConfigInfo.bar1PdeBase, 0x1f44a9000) RM has only partly filled in: on the user's
//! card PD3[0] -> PD2 -> PD1 -> PD0 exist and PD0[0] points at a 64 KiB-page table
//! (0x1f44a5f2 -> 0x1f44a5f00), but BAR1 + 0 no longer reaches VRAM 0, so the scanout keeps
//! showing the last frame.
//!
//! In the GSP-RM split the client owns BAR1's mappings: nouveau r535 (bar/r535.c
//! r535_bar_bar1_init) wraps rm_bar1_pdb as the root of its own BAR1 VMM and maps through it.
//! This file does the same, carefully, because RM already put tables there:
//!  1. survey: walk PD3[0] -> PD2[0] -> PD1[0] -> every PD0 slot of BAR1 (both halves, and every
//!     big / small page table they point at) through PRAMIN, decode what each VA maps to, and
//!     read the MMU fault registers;
//!  2. build LingOS's own tables with 4 KiB PTEs (the formats the compute VA space ran with on
//!     the card) and either
//!     a. OWN TABLES: RM's subtree maps nothing but identity -> re-point PD3[0] at our PD2, as
//!        nouveau's BAR1 VMM ends up doing (it allocates its own PD2 under RM's PD3), or
//!     b. RELOCATE: RM maps something else near VA 0 -> keep it, hang our page tables off the
//!        highest run of empty slots of RM's PD0 and point LingOS's framebuffer driver at
//!        BAR1 + that VA (the same pixels, so the scanout shows what LingOS draws);
//!     otherwise refuse;
//!  3. tu102_vmm_flush (PAGE_ALL | HUB_ONLY | ALL_PDB) and verify through both paths; if the
//!     GPU still rejects BAR1 reads and the instance block's VA limit word is 0, set it to the
//!     BAR1 size and try once more; if that fails too, put RM's entries back.
//! Round 2 on the card (2026-11-27): 64 KiB PTEs in RM's table + 2 MiB PTEs, flushed, gave
//! 0xbad0ac4x on every BAR1 read; hence the 4 KiB tables of our own and the escalation.
//! Every VRAM write goes through the BAR0 PRAMIN window (nv50_instobj_wr32_slow); BAR1/BAR2 block
//! registers, RM's instance blocks and the display engine are never written.
//!
//! Commands: `gpu gsp fbfix status` (registers only), `gpu gsp fbfix survey` (reads VRAM through
//! PRAMIN: only the window register moves and is put back), `gpu gsp fbfix plan` (survey + the
//! writes it would make), `gpu gsp fbfix run yes` (saves fbfix-report.txt before writing).

use super::nvgsp::{align_up, FbRegion, StaticInfo};
use super::nvrm::{self, pde, pde_target, Mem};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// TU102+ BAR1 instance block register (bar/tu102.c): bit 31 = virtual mode on, 29:28 target,
/// 27:0 = instance block >> 12.
pub const REG_BAR1_BLOCK: u32 = 0x00B8_0F40; // nouveau tu102_bar_bar1_init (0xb80f48 is BAR2)

/// Where LingOS keeps its own VRAM (page tables, instance blocks, GR context buffers): 256 MiB in,
/// well inside the usable FB region (region 1 is 0x20d0000..0x1f28dffff on 8 GiB; region 0 below
/// it holds the scanout surface). Checked against GSP-RM's FB region list before use.
pub const VRAM_ARENA: u64 = 0x1000_0000;
pub const VRAM_ARENA_SIZE: u64 = 64 << 20;
/// The fbfix page tables: PD2, PD1, PD0 (one 4 KiB page each) at the start of the arena; only
/// used for levels RM left empty.
pub const FBFIX_TABLES: u64 = VRAM_ARENA;
pub const HUGE: u64 = 2 << 20;
pub const BIG: u64 = 64 << 10;
/// One PD1 entry (512 MiB) is all the survey walks.
pub const SURVEY_MAX: u64 = 512 << 20;

/// The arena (base, size) if a usable (not reserved, not protected) FB region holds it.
pub fn arena_ok(regions: &[FbRegion], base: u64, size: u64) -> Result<(), String> {
    for r in regions {
        if r.base <= base && base + size - 1 <= r.limit {
            if r.reserved != 0 || r.protected {
                return Err(format!("VRAM {base:#x}+{size:#x} is in FB region {:#x}..{:#x}, which RM marks reserved/protected", r.base, r.limit));
            }
            return Ok(());
        }
    }
    Err(format!("VRAM {base:#x}+{size:#x} is not inside one FB region GSP-RM reported"))
}

/// One VRAM operation of the fix.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Zero { pa: u64, len: u64, what: String },
    W64 { pa: u64, val: u64, why: String },
    /// `count` 4 KiB identity PTEs for VRAM pa0.. at `table` (written quietly, summarised).
    Ptes { table: u64, pa0: u64, count: u32, why: String },
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub block: u32,
    pub inst: u64,
    pub pd3: u64,
    pub bar1_len: u64,
    pub fb_off: u64,
    pub fb_bytes: u64,
    /// VRAM 0..map_end (2 MiB granular) covers the screen.
    pub map_end: u64,
    /// End of FB region 0 (the reserved region the scanout surface lives in).
    pub region0_end: u64,
    pub blockers: Vec<String>,
    pub notes: Vec<String>,
}

pub fn decode_block(v: u32) -> (bool, u32, u64) {
    (v & 0x8000_0000 != 0, (v >> 28) & 3, ((v & 0x0FFF_FFFF) as u64) << 12)
}

pub fn plan(block: u32, info: &StaticInfo, bar1_len: u64, fb_off: u64, fb_bytes: u64) -> Plan {
    let (virt, target, inst) = decode_block(block);
    let mut p = Plan { block, inst, pd3: info.bar1_pde, bar1_len, fb_off, fb_bytes, map_end: align_up(fb_off + fb_bytes, HUGE), region0_end: info.fb_regions.first().map(|r| r.limit + 1).unwrap_or(0), blockers: Vec::new(), notes: Vec::new() };
    if !virt {
        p.blockers.push(format!("BAR1 block {REG_BAR1_BLOCK:#x} = {block:#010x}: BAR1 is still in physical mode, the screen does not need this fix"));
    }
    if target != 0 {
        p.blockers.push(format!("the BAR1 instance block is not in VRAM (target {target})"));
    }
    if info.bar1_pde == 0 || info.bar1_pde & 0xFFF != 0 {
        p.blockers.push(format!("GSP-RM gave BAR1 PDE base {:#x} (not a 4 KiB-aligned VRAM page)", info.bar1_pde));
    }
    if fb_bytes == 0 {
        p.blockers.push(String::from("no framebuffer to map"));
    }
    if p.map_end > bar1_len.min(SURVEY_MAX) {
        p.blockers.push(format!("the framebuffer ends at {:#x}, past the BAR1 range this fix handles ({:#x})", p.map_end, bar1_len.min(SURVEY_MAX)));
    }
    match info.fb_regions.first() {
        Some(r) if r.base == 0 && p.map_end <= r.limit + 1 => p.notes.push(format!("VRAM 0..{:#x} lies in FB region 0 ({:#x}..{:#x}, reserved {:#x}): the scanout surface RM leaves alone", p.map_end, r.base, r.limit, r.reserved)),
        Some(r) => p.blockers.push(format!("VRAM 0..{:#x} is not inside FB region 0 ({:#x}..{:#x}); refusing to expose usable VRAM through BAR1", p.map_end, r.base, r.limit)),
        None => p.blockers.push(String::from("GSP-RM reported no FB regions")),
    }
    if let Err(e) = arena_ok(&info.fb_regions, FBFIX_TABLES, 0x1_0000) {
        p.blockers.push(e);
    }
    p
}

// ---- the survey ------------------------------------------------------------------------------

/// One PD0 slot (2 MiB of BAR1 VA): the raw dual entry and the tables it points at.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub k: usize,
    pub lo: u64,
    pub hi: u64,
    /// 64 KiB-page table (32 entries), when the low half is a table pointer.
    pub big: Option<(u64, Vec<u64>)>,
    /// 4 KiB-page table (512 entries), from the high half.
    pub small: Option<(u64, Vec<u64>)>,
}

impl Slot {
    pub fn empty(&self) -> bool {
        self.lo == 0 && self.hi == 0
    }
    /// lo is a 2 MiB PTE (bit 0 = IS_PTE / VALID).
    pub fn huge(&self) -> bool {
        self.lo & 1 != 0
    }
    /// What BAR1 VA `va` (inside this slot) maps to: (VRAM/sysmem address, PTE aperture).
    pub fn translate(&self, va: u64) -> Option<(u64, u64)> {
        let off = va & (HUGE - 1);
        if self.huge() {
            let (pa, aper, _) = nvrm::pte_decode(self.lo);
            return Some((pa + off, aper));
        }
        if let Some((_, t)) = &self.small {
            let e = t[(off >> 12) as usize];
            if e & 1 != 0 {
                let (pa, aper, _) = nvrm::pte_decode(e);
                return Some((pa + (off & 0xFFF), aper));
            }
        }
        if let Some((_, t)) = &self.big {
            let e = t[(off >> 16) as usize];
            if e & 1 != 0 {
                let (pa, aper, _) = nvrm::pte_decode(e);
                return Some((pa + (off & 0xFFFF), aper));
            }
        }
        None
    }
    pub fn valid_entries(&self) -> usize {
        self.huge() as usize + self.big.as_ref().map(|t| t.1.iter().filter(|e| *e & 1 != 0).count()).unwrap_or(0) + self.small.as_ref().map(|t| t.1.iter().filter(|e| *e & 1 != 0).count()).unwrap_or(0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Survey {
    /// PD3[0], PD2[0], PD1[0] raw, and the tables they point at (None = that level is empty).
    pub dirs: [u64; 3],
    pub pd2: Option<u64>,
    pub pd1: Option<u64>,
    pub pd0: Option<u64>,
    pub slots: Vec<Slot>,
}

/// Walk BAR1's tables for VA 0..`len` (one PD1 entry at most); `read(pa)` reads a VRAM u64.
/// Sysmem tables or other surprises are errors (nothing is decided on a guess).
pub fn survey(pd3: u64, len: u64, read: &mut dyn FnMut(u64) -> u64) -> Result<Survey, String> {
    let mut s = Survey { dirs: [0; 3], pd2: None, pd1: None, pd0: None, slots: Vec::new() };
    let mut table = Some(pd3);
    for lvl in 0..3 {
        let Some(t) = table else { break };
        let e = read(t);
        s.dirs[lvl] = e;
        table = match pde_target(e) {
            Some((a, Mem::Vram)) => Some(a),
            Some((a, Mem::Sys)) => return Err(format!("{}[0] = {e:#x} points at sysmem {a:#x}", ["PD3", "PD2", "PD1"][lvl])),
            None if e != 0 => return Err(format!("{}[0] = {e:#x} is invalid but not empty", ["PD3", "PD2", "PD1"][lvl])),
            None => None,
        };
        match lvl {
            0 => s.pd2 = table,
            1 => s.pd1 = table,
            _ => s.pd0 = table,
        }
    }
    let n = (len.min(SURVEY_MAX) / HUGE) as usize;
    for k in 0..n {
        let (lo, hi) = match s.pd0 {
            Some(pd0) => (read(pd0 + k as u64 * 16), read(pd0 + k as u64 * 16 + 8)),
            None => (0, 0),
        };
        let mut slot = Slot { k, lo, hi, big: None, small: None };
        if lo & 1 == 0 {
            match pde_target(lo) {
                Some((a, Mem::Vram)) => slot.big = Some((a, (0..32).map(|i| read(a + i * 8)).collect())),
                Some((a, Mem::Sys)) => return Err(format!("PD0[{k}] big-page table at sysmem {a:#x}")),
                None if lo != 0 => return Err(format!("PD0[{k}] low half {lo:#x} is invalid but not empty")),
                None => {},
            }
        }
        match pde_target(hi) {
            Some((a, Mem::Vram)) => slot.small = Some((a, (0..512).map(|i| read(a + i * 8)).collect())),
            Some((a, Mem::Sys)) => return Err(format!("PD0[{k}] small-page table at sysmem {a:#x}")),
            None if hi != 0 => return Err(format!("PD0[{k}] high half {hi:#x} is invalid but not empty")),
            None => {},
        }
        s.slots.push(slot);
    }
    Ok(s)
}

impl Survey {
    pub fn report(&self) -> String {
        let mut s = format!("  BAR1 tables: PD3[0] {:#x} -> PD2 {:?}; PD2[0] {:#x} -> PD1 {:?}; PD1[0] {:#x} -> PD0 {:?}\n", self.dirs[0], self.pd2.map(|a| format!("{a:#x}")), self.dirs[1], self.pd1.map(|a| format!("{a:#x}")), self.dirs[2], self.pd0.map(|a| format!("{a:#x}")));
        let empty = self.slots.iter().filter(|x| x.empty()).count();
        s.push_str(&format!("  {} PD0 slots of 2 MiB surveyed, {empty} empty\n", self.slots.len()));
        for x in self.slots.iter().filter(|x| !x.empty()) {
            s.push_str(&format!("  PD0[{}] (BAR1 {:#x}): lo {:#018x} hi {:#018x}", x.k, x.k as u64 * HUGE, x.lo, x.hi));
            if x.huge() {
                let (pa, aper, _) = nvrm::pte_decode(x.lo);
                s.push_str(&format!(" = 2 MiB PTE -> {pa:#x} aperture {aper} kind {:#x}\n", x.lo >> 56));
                continue;
            }
            s.push('\n');
            for (what, t, page) in [("64 KiB", &x.big, BIG), ("4 KiB", &x.small, 4096)] {
                let Some((a, e)) = t else { continue };
                let valid: Vec<(usize, u64)> = e.iter().enumerate().filter(|(_, v)| **v & 1 != 0).map(|(i, v)| (i, *v)).collect();
                let other = e.iter().filter(|v| **v != 0 && **v & 1 == 0).count();
                s.push_str(&format!("    {what} table {a:#x}: {} of {} valid, {other} invalid-but-nonzero (e.g. sparse)\n", valid.len(), e.len()));
                for (i, v) in valid.iter().take(8) {
                    let (pa, aper, _) = nvrm::pte_decode(*v);
                    let va = x.k as u64 * HUGE + *i as u64 * page;
                    s.push_str(&format!("      BAR1 {va:#x} -> {pa:#x} aperture {aper} raw {v:#018x}{}\n", if aper == 0 && pa == va { " (identity)" } else { "" }));
                }
                if valid.len() > 8 {
                    s.push_str(&format!("      ... {} more\n", valid.len() - 8));
                }
                if let Some((_, v)) = e.iter().enumerate().find(|(_, v)| **v != 0 && **v & 1 == 0) {
                    s.push_str(&format!("      first invalid-but-nonzero entry raw {v:#018x}\n"));
                }
            }
        }
        s
    }
}

/// What `run` will do. Both build LingOS's own 4 KiB page tables in the arena -- the exact entry
/// formats the compute VA space ran with on the card (round 2: PASS) -- because RM's
/// 64 KiB / 2 MiB entries at VA 0 did not work through BAR1 (round 2: every read 0xbad0ac4x).
#[derive(Clone, Debug, PartialEq)]
pub enum Strategy {
    /// nouveau r535_bar_bar1_init: RM's PD3 becomes the root of *our* tree. PD3[0] is re-pointed
    /// at our PD2 -> PD1 -> PD0 -> 4 KiB PTs mapping BAR1 VA 0..map_end 1:1 onto VRAM. Only taken
    /// when RM's subtree maps nothing but (at most) that same identity. `reuse`: PD3[0] already
    /// points at our PD2 (an earlier run in this boot): rewrite the entries, do not zero.
    OwnTables { reuse: bool },
    /// RM maps something else at VA 0: keep it, hang our 4 KiB PTs off the highest run of empty
    /// slots of RM's PD0 and point LingOS's framebuffer driver at BAR1 + `va`.
    Relocate { va: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fix {
    pub strategy: Strategy,
    /// Tables and PTEs (written first).
    pub ops: Vec<Op>,
    /// The entries that make them reachable, written last: (pa, old, new). Put back if the
    /// verification fails.
    pub roots: Vec<(u64, u64, u64)>,
    /// The CPU's new screen offset inside BAR1 (== fb_off unless relocated).
    pub screen_va: u64,
    pub why: String,
}

/// LingOS's BAR1 tables: PD2, PD1, PD0, then the page tables.
pub fn own_pd2() -> u64 {
    FBFIX_TABLES
}
pub fn own_pt(i: u64) -> u64 {
    FBFIX_TABLES + 0x3000 + i * 0x1000
}
pub const OWN_PTS_MAX: u64 = 13;
pub fn is_own(pa: u64) -> bool {
    (FBFIX_TABLES..FBFIX_TABLES + 0x1_0000).contains(&pa)
}

/// Every valid mapping the survey found that is not a 1:1 VRAM mapping below `region0_end` (the
/// shape LingOS maps itself) and not reached through LingOS's own tables: (BAR1 VA, raw entry).
pub fn foreign(sv: &Survey, region0_end: u64) -> Vec<(u64, u64)> {
    let mut v = Vec::new();
    for x in &sv.slots {
        let base = x.k as u64 * HUGE;
        if x.huge() {
            let (pa, aper, _) = nvrm::pte_decode(x.lo);
            if !(aper == 0 && pa == base && pa + HUGE <= region0_end) {
                v.push((base, x.lo));
            }
        }
        for (t, page) in [(&x.big, BIG), (&x.small, 4096)] {
            let Some((a, e)) = t else { continue };
            if is_own(*a) {
                continue;
            }
            for (i, raw) in e.iter().enumerate() {
                if raw & 1 == 0 {
                    continue;
                }
                let va = base + i as u64 * page;
                let (pa, aper, _) = nvrm::pte_decode(*raw);
                if !(aper == 0 && pa == va && pa + page <= region0_end) {
                    v.push((va, *raw));
                }
            }
        }
    }
    v
}

/// 4 KiB identity PTEs for VRAM `pa0`.. (`count` of them) at table `pt`.
fn ptes(ops: &mut Vec<Op>, pt: u64, pa0: u64, count: u32, what: String) {
    ops.push(Op::Ptes { table: pt, pa0, count, why: what });
}

/// Decide and build the writes; refuses on anything unexpected.
pub fn choose(sv: &Survey, p: &Plan) -> Result<Fix, String> {
    let n = (p.map_end / HUGE) as usize;
    if n as u64 > OWN_PTS_MAX {
        return Err(format!("the screen needs {n} page tables, the arena keeps room for {OWN_PTS_MAX}"));
    }
    if sv.slots.len() < n {
        return Err(String::from("the survey does not cover the screen"));
    }
    let f = foreign(sv, p.region0_end);
    if f.is_empty() {
        let (pd2, pd1, pd0) = (own_pd2(), own_pd2() + 0x1000, own_pd2() + 0x2000);
        let reuse = sv.pd2 == Some(pd2);
        let mut ops = Vec::new();
        if !reuse {
            for (a, w) in [(pd2, "PD2"), (pd1, "PD1"), (pd0, "PD0")] {
                ops.push(Op::Zero { pa: a, len: 4096, what: format!("LingOS BAR1 {w}") });
            }
            for k in 0..n as u64 {
                ops.push(Op::Zero { pa: own_pt(k), len: 4096, what: format!("LingOS BAR1 page table {k}") });
            }
        }
        for k in 0..n as u64 {
            ptes(&mut ops, own_pt(k), k * HUGE, 512, format!("BAR1 {:#x}..{:#x} -> VRAM 1:1 (4 KiB pages)", k * HUGE, (k + 1) * HUGE));
        }
        for k in 0..n as u64 {
            ops.push(Op::W64 { pa: pd0 + k * 16, val: 0, why: format!("PD0[{k}] big-page half: none") });
            ops.push(Op::W64 { pa: pd0 + k * 16 + 8, val: pde(own_pt(k), Mem::Vram), why: format!("PD0[{k}] small-page table -> {:#x}", own_pt(k)) });
        }
        ops.push(Op::W64 { pa: pd1, val: pde(pd0, Mem::Vram), why: format!("PD1[0] -> PD0 {pd0:#x}") });
        ops.push(Op::W64 { pa: pd2, val: pde(pd1, Mem::Vram), why: format!("PD2[0] -> PD1 {pd1:#x}") });
        let roots = vec![(p.pd3, sv.dirs[0], pde(pd2, Mem::Vram))];
        let why = if reuse {
            String::from("PD3[0] already points at LingOS's tables (an earlier run this boot): entries rewritten")
        } else if sv.dirs[0] == 0 {
            String::from("RM's PD3 is empty: LingOS's tree goes under it")
        } else {
            format!("RM's subtree under PD3[0] = {:#x} maps nothing but identity: PD3[0] is re-pointed at LingOS's tree, as nouveau's BAR1 VMM does", sv.dirs[0])
        };
        return Ok(Fix { strategy: Strategy::OwnTables { reuse }, ops, roots, screen_va: p.fb_off, why });
    }
    // foreign mappings: keep RM's tree, use its empty slots (or the ones LingOS took earlier)
    let Some(pd0) = sv.pd0 else { return Err(String::from("foreign mappings but no PD0?")) };
    let free = |x: &Slot| x.empty() || (x.lo == 0 && x.small.as_ref().map(|t| is_own(t.0)).unwrap_or(false));
    let mut k = sv.slots.len();
    while k >= n {
        let start = k - n;
        if sv.slots[start..k].iter().all(free) {
            let mut ops = Vec::new();
            let mut roots = Vec::new();
            for j in 0..n as u64 {
                ops.push(Op::Zero { pa: own_pt(j), len: 4096, what: format!("LingOS BAR1 page table {j}") });
                ptes(&mut ops, own_pt(j), j * HUGE, 512, format!("BAR1 {:#x} -> VRAM {:#x}.. (4 KiB pages)", (start as u64 + j) * HUGE, j * HUGE));
                let slot = &sv.slots[start + j as usize];
                roots.push((pd0 + (start as u64 + j) * 16 + 8, slot.hi, pde(own_pt(j), Mem::Vram)));
            }
            let va = start as u64 * HUGE;
            return Ok(Fix {
                strategy: Strategy::Relocate { va },
                ops,
                roots,
                screen_va: va + p.fb_off,
                why: format!("{} foreign mappings near VA 0 (first: BAR1 {:#x} = {:#x}) are kept; VRAM 0..{:#x} goes to BAR1 {va:#x} and LingOS draws there", f.len(), f[0].0, f[0].1, p.map_end),
            });
        }
        k -= 1;
    }
    Err(format!("RM maps {} other things in BAR1 and there are no {n} empty 2 MiB slots in a row", f.len()))
}

impl Plan {
    pub fn report(&self) -> String {
        let mut s = String::from("BAR1 screen fix (nouveau r535_bar_bar1_init: RM's PD3 as the root of our own BAR1 tables)\n");
        s.push_str(&format!("  BAR1 block {REG_BAR1_BLOCK:#x} = {:#010x}: instance block VRAM {:#x}; GSP-RM's BAR1 PD3 {:#x}; BAR1 {} MiB\n", self.block, self.inst, self.pd3, self.bar1_len >> 20));
        s.push_str(&format!("  screen: BAR1 + {:#x}, {} bytes = VRAM {:#x}.. (physical-mode identity); VRAM 0..{:#x} needs mapping\n", self.fb_off, self.fb_bytes, self.fb_off, self.map_end));
        for n in &self.notes {
            s.push_str(&format!("  {n}\n"));
        }
        s.push_str("  steps: PRAMIN self-test; survey RM's tables + MMU fault status; OWN TABLES (re-point PD3[0]) or RELOCATE (our PTs in RM's empty PD0 slots), 4 KiB PTEs;\n");
        s.push_str(&format!("         tables first, root entries last; flush {:#x} = PD3 >> 8, {:#x} = 0, {:#x} = {:#x}; verify (BAR1 vs PRAMIN + pixel test);\n", nvrm::REG_MMU_INVALIDATE_PDB, nvrm::REG_MMU_INVALIDATE_PDB_HI, nvrm::REG_MMU_INVALIDATE, nvrm::MMU_INVALIDATE_BAR));
        s.push_str("         if the reads still fail and the instance block's VA limit word is 0: set it to the BAR1 size, flush, verify again;\n");
        s.push_str("         still failing: the root entries and the limit word are put back as they were, the framebuffer driver is not re-pointed\n");
        s.push_str("  never touched: valid foreign BAR1 entries, BAR1/BAR2 block registers, display engine registers\n");
        s
    }
}

pub fn ops_text(ops: &[Op]) -> String {
    let mut s = String::new();
    for o in ops {
        match o {
            Op::Zero { pa, len, what } => s.push_str(&format!("    zero {pa:#x}+{len:#x}  {what}\n")),
            Op::W64 { pa, val, why } => s.push_str(&format!("    {pa:#011x} = {val:#018x}  {why}\n")),
            Op::Ptes { table, pa0, count, why } => s.push_str(&format!("    {table:#011x}: {count} PTEs {:#x}.. -> VRAM {pa0:#x}..  {why}\n", nvrm::pte(*pa0, Mem::Vram, false, false))),
        }
    }
    s
}

/// The MMU fault registers nouveau decodes (fault/tu102.c info fault at 0xb83080..0xb83090,
/// fault/gv100.c 0x100e4c..0x100e5c + PFB status 0x100a20): (register, value) pairs.
pub const FAULT_REGS: [u32; 11] = [0x100A20, 0x100E4C, 0x100E50, 0x100E54, 0x100E58, 0x100E5C, 0xB83080, 0xB83084, 0xB83088, 0xB8308C, 0xB83090];

/// gv100/tu102 MMU fault reasons (nouveau engine/fifo gv100_fifo_mmu_fault_reason).
pub fn fault_reason(r: u32) -> &'static str {
    match r {
        0 => "PDE",
        1 => "PDE_SIZE",
        2 => "PTE",
        3 => "VA_LIMIT_VIOLATION",
        4 => "UNBOUND_INST_BLOCK",
        5 => "PRIV_VIOLATION",
        6 => "RO_VIOLATION",
        7 => "WO_VIOLATION",
        8 => "PITCH_MASK_VIOLATION",
        9 => "WORK_CREATION",
        10 => "UNSUPPORTED_APERTURE",
        11 => "COMPRESSION_FAILURE",
        12 => "UNSUPPORTED_KIND",
        13 => "REGION_VIOLATION",
        14 => "POISONED",
        15 => "ATOMIC_VIOLATION",
        _ => "?",
    }
}

/// Decode (addrlo, addrhi, info0, insthi, info1) as tu102_fault_info_fault does.
pub fn fault_text(v: [u32; 5]) -> String {
    let [lo, hi, info0, insthi, info1] = v;
    format!(
        "addr {:#x}, inst {:#x}, engine {:#x}, valid {}, gpc {}, hub {}, access {}, client {:#x}, reason {} ({})",
        (hi as u64) << 32 | lo as u64,
        (insthi as u64) << 32 | (info0 & 0xFFFF_F000) as u64,
        info0 & 0xFF,
        info1 >> 31,
        (info1 >> 24) & 0x1F,
        (info1 >> 20) & 1,
        (info1 >> 16) & 0xF,
        (info1 >> 8) & 0x7F,
        info1 & 0x1F,
        fault_reason(info1 & 0x1F)
    )
}

// ---- hardware (kernel only) ------------------------------------------------------------------

#[cfg(target_os = "none")]
pub use hw::{applied, command, fault_status, pramin_selftest};

#[cfg(not(target_os = "none"))]
pub fn applied() -> bool {
    false
}

#[cfg(target_os = "none")]
mod hw {
    use super::*;
    use crate::arch::timer;
    use crate::drivers::nvgpu;
    use crate::drivers::nvgsp;
    use crate::drivers::nvrm::Pramin;

    static mut APPLIED: bool = false;

    /// True once `gpu gsp fbfix run yes` made the screen visible again in this boot.
    pub fn applied() -> bool {
        unsafe { APPLIED }
    }

    unsafe fn rd(b: u64, reg: u32) -> u32 {
        core::ptr::read_volatile((b + reg as u64) as *const u32)
    }

    fn wr(b: u64, reg: u32, v: u32, why: &str, log: &mut String) {
        let old = unsafe { rd(b, reg) };
        unsafe { core::ptr::write_volatile((b + reg as u64) as *mut u32, v) };
        log.push_str(&format!("    wr {reg:#08x} = {v:#010x} (was {old:#010x})  {why}\n"));
    }

    /// Prove the PRAMIN window reads VRAM before anything writes through it: the BAR1 instance
    /// block (from 0xb80f40) must hold GSP-RM's bar1PdeBase at +0x200. Reads only (the window
    /// register moves and is put back).
    pub fn pramin_selftest(bar0: u64, bar1_pde: u64) -> Result<String, String> {
        let block = unsafe { rd(bar0, REG_BAR1_BLOCK) };
        let (virt, target, inst) = decode_block(block);
        if !virt || target != 0 {
            return Err(format!("BAR1 block {block:#010x} is not a VRAM instance block; cannot check the PRAMIN window"));
        }
        let mut pr = Pramin::open(bar0);
        let pdb = pr.rd64(inst + 0x200);
        pr.close();
        let mut log = pr.log.clone();
        log.push_str(&format!("    PRAMIN self-test: BAR1 instance block {inst:#x} + 0x200 = {pdb:#018x}, GSP-RM bar1PdeBase {bar1_pde:#x}\n"));
        if pdb & 0x000F_FFFF_FFFF_F000 != bar1_pde {
            return Err(format!("{log}PRAMIN does not read VRAM as expected (instance block PDB {pdb:#x} != {bar1_pde:#x}); refusing to write VRAM through it"));
        }
        Ok(log)
    }

    fn inputs() -> Result<(nvgpu::Gpu, u64, StaticInfo, crate::drivers::framebuffer::FbInfo, Plan), String> {
        let g = nvgpu::probe().first().cloned().ok_or("no NVIDIA GPU")?;
        let (bar0, info) = nvgsp::live().ok_or("GSP-RM is not running in this boot: `gpu fwsec run yes`, then `gpu gsp run yes` (same power cycle)")?;
        let fb = crate::drivers::framebuffer::get().ok_or("LingOS has no framebuffer")?;
        if g.bar1_len == 0 || fb.addr < g.bar1 || fb.addr >= g.bar1 + g.bar1_len {
            return Err(format!("the screen at {:#x} is not in this card's BAR1 ({:#x}+{:#x})", fb.addr, g.bar1, g.bar1_len));
        }
        let block = unsafe { rd(bar0, REG_BAR1_BLOCK) };
        // after a relocation the framebuffer driver points elsewhere in BAR1; the pixels are VRAM 0..
        let fb_off = if applied() { unsafe { SCREEN_VRAM } } else { fb.addr - g.bar1 };
        let p = plan(block, &info, g.bar1_len, fb_off, fb.pitch as u64 * fb.height as u64);
        Ok((g, bar0, info, fb, p))
    }

    static mut SCREEN_VRAM: u64 = 0;

    fn do_survey(bar0: u64, p: &Plan, rep: &mut String) -> Result<Survey, String> {
        let mut pr = Pramin::open(bar0);
        let pdb = pr.rd64(p.inst + 0x200);
        rep.push_str(&format!("  BAR1 instance block {:#x}: PAGE_DIR_BASE {pdb:#018x}, limit word {:#x}\n", p.inst, pr.rd64(p.inst + 0x208)));
        if pdb & 0x000F_FFFF_FFFF_F000 != p.pd3 || pdb & 3 != 0 {
            pr.close();
            rep.push_str(&pr.log);
            return Err(format!("the BAR1 instance block's page directory ({:#x}) is not GSP-RM's bar1PdeBase ({:#x}) in VRAM", pdb & 0x000F_FFFF_FFFF_F000, p.pd3));
        }
        let r = survey(p.pd3, p.bar1_len, &mut |a| pr.rd64(a));
        pr.close();
        rep.push_str(&pr.log);
        let sv = r?;
        rep.push_str(&sv.report());
        Ok(sv)
    }

    fn status() -> String {
        let mut s = String::from("BAR1 screen fix status (registers only)\n");
        match inputs() {
            Ok((g, bar0, info, fb, p)) => {
                let (virt, _, inst) = decode_block(p.block);
                s.push_str(&format!("  BAR1 {:#x} ({} MiB); block {REG_BAR1_BLOCK:#x} = {:#010x} ({} mode, instance block {inst:#x}); BAR2 block 0xb80f48 = {:#010x}\n", g.bar1, g.bar1_len >> 20, p.block, if virt { "virtual" } else { "physical" }, unsafe { rd(bar0, 0xB8_0F48) }));
                s.push_str(&format!("  GSP-RM BAR1 PD3 {:#x}; screen {}x{} pitch {} at CPU {:#x} (BAR1 + {:#x})\n", info.bar1_pde, fb.width, fb.height, fb.pitch, fb.addr, fb.addr - g.bar1));
                s.push_str(&format!("  fix applied in this boot: {}\n", if applied() { "yes" } else { "no" }));
            },
            Err(e) => s.push_str(&format!("  {e}\n")),
        }
        s
    }

    /// The MMU fault registers, decoded (reads only; nothing is acknowledged).
    pub fn fault_status(bar0: u64) -> String {
        let v: Vec<u32> = FAULT_REGS.iter().map(|&r| unsafe { rd(bar0, r) }).collect();
        let mut s = format!("  MMU fault status (read-only): PFB intr 0x100a20 = {:#010x}\n", v[0]);
        s.push_str(&format!("    gv100 fault regs 0x100e4c..5c: {}\n", fault_text([v[1], v[2], v[3], v[4], v[5]])));
        s.push_str(&format!("    tu102 info fault 0xb83080..90: {}\n", fault_text([v[6], v[7], v[8], v[9], v[10]])));
        s
    }

    fn flush(bar0: u64, pd3: u64, log: &mut String) -> bool {
        wr(bar0, nvrm::REG_MMU_INVALIDATE_PDB, (pd3 >> 8) as u32, "MMU invalidate: PDB >> 8 (BAR1 PD3)", log);
        wr(bar0, nvrm::REG_MMU_INVALIDATE_PDB_HI, 0, "MMU invalidate: PDB hi", log);
        wr(bar0, nvrm::REG_MMU_INVALIDATE, nvrm::MMU_INVALIDATE_BAR, "MMU invalidate: PAGE_ALL | HUB_ONLY | ALL_PDB, trigger", log);
        let tf = timer::now_us();
        while timer::now_us() - tf < 2_000_000 {
            if unsafe { rd(bar0, nvrm::REG_MMU_INVALIDATE) } & 0x8000_0000 == 0 {
                log.push_str(&format!("    invalidate done after {} us\n", timer::now_us() - tf));
                return true;
            }
            unsafe { crate::arch::cpu::pause() };
        }
        log.push_str("    invalidate TIMED OUT (2 s)\n");
        false
    }

    /// Reads first (4 places); the pixel write test only when they already agree.
    fn verify(bar0: u64, cpu: u64, vram: u64, bytes: u64, rep: &mut String) -> bool {
        let mut pr = Pramin::open(bar0);
        let mut same = 0;
        for k in [0u64, bytes / 3, bytes / 2, bytes - 4] {
            let k = k & !3;
            let a = unsafe { core::ptr::read_volatile((cpu + k) as *const u32) };
            let b = pr.rd32(vram + k);
            let note = if a == b {
                ""
            } else if a & 0xFFFF_0000 == 0xBAD0_0000 || a & 0xFFF0_0000 == 0xBAD0_0000 {
                "  DIFFERENT (0xbad0.... = the GPU rejected the BAR1 access)"
            } else {
                "  DIFFERENT"
            };
            rep.push_str(&format!("  screen +{k:#x}: CPU {a:#010x}, VRAM {b:#010x}{note}\n"));
            same += (a == b) as u32;
        }
        let mut ok = false;
        if same == 4 {
            let k = (bytes - 4) & !3;
            let orig = pr.rd32(vram + k);
            unsafe { core::ptr::write_volatile((cpu + k) as *mut u32, orig ^ 0x0001_0101) };
            let t = timer::now_us();
            while timer::now_us() - t < 1000 {}
            let seen = pr.rd32(vram + k);
            unsafe { core::ptr::write_volatile((cpu + k) as *mut u32, orig) };
            ok = seen == orig ^ 0x0001_0101;
            rep.push_str(&format!("  write test (last pixel): wrote {:#010x} through BAR1, VRAM shows {seen:#010x} -> {}; restored {orig:#010x}\n", orig ^ 0x0001_0101, if ok { "ok" } else { "NOT SEEN" }));
        } else {
            rep.push_str("  (no write test: the reads already disagree)\n");
        }
        pr.close();
        rep.push_str(&pr.log);
        ok
    }

    fn apply(pr: &mut Pramin, ops: &[Op], rep: &mut String) -> u32 {
        let mut bad = 0;
        for o in ops {
            match o {
                Op::Zero { pa, len, what } => pr.zero(*pa, *len, what),
                Op::W64 { pa, val, why } => {
                    pr.wr64(*pa, *val, why);
                    if pr.rd64(*pa) != *val {
                        bad += 1;
                        rep.push_str(&format!("  READ-BACK MISMATCH at {pa:#x}\n"));
                    }
                },
                Op::Ptes { table, pa0, count, why } => {
                    for i in 0..*count as u64 {
                        let v = nvrm::pte(pa0 + i * 4096, Mem::Vram, false, false);
                        pr.put32(table + i * 8, v as u32);
                        pr.put32(table + i * 8 + 4, (v >> 32) as u32);
                    }
                    let mut miss = 0;
                    for i in 0..*count as u64 {
                        if pr.rd64(table + i * 8) != nvrm::pte(pa0 + i * 4096, Mem::Vram, false, false) {
                            miss += 1;
                        }
                    }
                    bad += miss;
                    rep.push_str(&format!("    vram {table:#011x}: {count} PTEs written ({:#x}..), {miss} read-back mismatches  {why}\n", nvrm::pte(*pa0, Mem::Vram, false, false)));
                },
            }
        }
        bad
    }

    fn run() -> String {
        let (g, bar0, info, fb, p) = match inputs() {
            Ok(x) => x,
            Err(e) => return format!("gpu gsp fbfix run: {e}\n"),
        };
        let mut rep = p.report();
        if applied() {
            return format!("{rep}gpu gsp fbfix run: already applied in this boot (the screen draws at {:#x})\n", fb.addr);
        }
        if !p.blockers.is_empty() {
            rep.push_str("gpu gsp fbfix run: REFUSED:\n");
            for b in &p.blockers {
                rep.push_str(&format!("  - {b}\n"));
            }
            return rep;
        }
        rep.push_str("\nRUN (gpu gsp fbfix run yes)\n");
        let Some(path) = nvgsp::save_report("fbfix-report.txt", rep.as_bytes()) else {
            return format!("{rep}gpu gsp fbfix run: REFUSED. Could not write the report to media/data or media/lingdata first.\n");
        };
        rep.push_str(&format!("  plan saved to {path} before any GPU write\n"));
        let t0 = timer::now_us();
        let refuse = |mut rep: String, e: String| -> String {
            rep.push_str(&format!("outcome: REFUSED: {e}; nothing was written (only the PRAMIN window moved and was put back)\n"));
            let _ = nvgsp::save_report("fbfix-report.txt", rep.as_bytes());
            rep
        };
        match pramin_selftest(bar0, info.bar1_pde) {
            Ok(l) => rep.push_str(&l),
            Err(e) => return refuse(rep, e),
        }
        rep.push_str(&fault_status(bar0));
        let sv = match do_survey(bar0, &p, &mut rep) {
            Ok(s) => s,
            Err(e) => return refuse(rep, e),
        };
        let fix = match choose(&sv, &p) {
            Ok(f) => f,
            Err(e) => return refuse(rep, e),
        };
        rep.push_str(&format!("  strategy: {:?}: {}\n", fix.strategy, fix.why));
        let new_cpu = g.bar1 + fix.screen_va;
        if new_cpu != fb.addr && new_cpu + p.fb_bytes > 1 << 32 {
            crate::arch::paging::map_wc(new_cpu, p.fb_bytes);
            rep.push_str(&format!("  CPU: mapped {new_cpu:#x}+{:#x} write-combining\n", p.fb_bytes));
        }
        let _ = nvgsp::save_report("fbfix-report.txt", rep.as_bytes());

        // 1. tables and PTEs, then the root entries
        let mut pr = Pramin::open(bar0);
        let mut bad = apply(&mut pr, &fix.ops, &mut rep);
        for &(pa, old, new) in &fix.roots {
            pr.wr64(pa, new, &format!("root entry (was {old:#x})"));
            if pr.rd64(pa) != new {
                bad += 1;
            }
        }
        let limit_word = pr.rd64(p.inst + 0x208);
        pr.close();
        rep.push_str(&pr.log);
        let mut log = String::new();
        let mut flushed = flush(bar0, p.pd3, &mut log);
        rep.push_str(&log);
        rep.push_str("  verify:\n");
        let mut ok = bad == 0 && flushed && verify(bar0, new_cpu, p.fb_off, p.fb_bytes, &mut rep);
        if !ok {
            rep.push_str(&fault_status(bar0));
        }
        // 2. still rejected: the instance block's VA limit word (0x208) is 0 on the user's card
        let mut limit_set = false;
        if !ok && bad == 0 && limit_word == 0 {
            rep.push_str(&format!("  escalation: BAR1 instance block VA limit word {:#x} + 0x208 is 0; setting it to the BAR1 size - 1 ({:#x}) as gf100_vmm_join_ writes it\n", p.inst, p.bar1_len - 1));
            let mut pr = Pramin::open(bar0);
            pr.wr64(p.inst + 0x208, p.bar1_len - 1, "BAR1 instance block VA limit");
            pr.close();
            rep.push_str(&pr.log);
            limit_set = true;
            let mut log = String::new();
            flushed = flush(bar0, p.pd3, &mut log);
            rep.push_str(&log);
            rep.push_str("  verify again:\n");
            ok = flushed && verify(bar0, new_cpu, p.fb_off, p.fb_bytes, &mut rep);
            if !ok {
                rep.push_str(&fault_status(bar0));
            }
        }
        // 3. success: point the framebuffer driver at the address that works; failure: put back
        if ok {
            if new_cpu != fb.addr {
                crate::drivers::framebuffer::rebase(new_cpu);
                rep.push_str(&format!("  framebuffer driver now draws at {new_cpu:#x} (was {:#x}); apps that mapped the old address need a restart\n", fb.addr));
            }
            unsafe {
                SCREEN_VRAM = p.fb_off;
                APPLIED = true;
            }
        } else {
            rep.push_str("  putting the root entries back (LingOS's tables stay in its arena, unreachable)\n");
            let mut pr = Pramin::open(bar0);
            for &(pa, old, _) in fix.roots.iter().rev() {
                pr.wr64(pa, old, "root entry put back");
            }
            if limit_set {
                pr.wr64(p.inst + 0x208, limit_word, "BAR1 instance block VA limit put back");
            }
            pr.close();
            rep.push_str(&pr.log);
            let mut log = String::new();
            flush(bar0, p.pd3, &mut log);
            rep.push_str(&log);
        }
        let mut ev = String::new();
        if nvgsp::drain(&mut ev) > 0 {
            rep.push_str("  GSP-RM messages:\n");
            rep.push_str(&ev);
        }
        rep.push_str(&format!("  took {} ms\n", (timer::now_us() - t0) / 1000));
        rep.push_str(&format!(
            "outcome: {}\n",
            if ok {
                format!("SUCCESS ({:?}{}): LingOS's screen is visible again (the next frame the desktop presents should appear)", fix.strategy, if limit_set { " + VA limit" } else { "" })
            } else {
                format!("FAILED: {bad} read-back mismatches, flush {}, BAR1 still does not reach VRAM (see the fault status); everything RM had was put back, the framebuffer driver was not re-pointed. A re-run in this boot starts from the same state", if flushed { "ok" } else { "timed out" })
            }
        ));
        match nvgsp::save_report("fbfix-report.txt", rep.as_bytes()) {
            Some(p) => rep.push_str(&format!("report saved to {p}\n")),
            None => rep.push_str("could not save the final report\n"),
        }
        rep
    }

    fn survey_or_plan(with_plan: bool) -> String {
        let (_g, bar0, info, _fb, p) = match inputs() {
            Ok(x) => x,
            Err(e) => return format!("gpu gsp fbfix: {e}\n"),
        };
        let mut s = p.report();
        for b in &p.blockers {
            s.push_str(&format!("  blocker: {b}\n"));
        }
        if !p.blockers.is_empty() && !with_plan {
            return s;
        }
        match pramin_selftest(bar0, info.bar1_pde) {
            Ok(l) => s.push_str(&l),
            Err(e) => return s + &e + "\n",
        }
        let sv = match do_survey(bar0, &p, &mut s) {
            Ok(x) => x,
            Err(e) => return format!("{s}  survey: {e}\n"),
        };
        if with_plan {
            s.push_str(&fault_status(bar0));
            match choose(&sv, &p) {
                Ok(f) => {
                    s.push_str(&format!("  strategy: {:?}: {}\n  VRAM writes ({}):\n", f.strategy, f.why, f.ops.len()));
                    s.push_str(&ops_text(&f.ops));
                    if p.blockers.is_empty() {
                        s.push_str("ready: `gpu gsp fbfix run yes` would do this.\n");
                    }
                },
                Err(e) => s.push_str(&format!("  `gpu gsp fbfix run yes` would REFUSE: {e}\n")),
            }
        }
        s + "(read-only: VRAM was read through PRAMIN; only the window register moved and was put back)\n"
    }

    /// `gpu gsp fbfix ...`
    pub fn command(arg: &str) -> String {
        let mut it = arg.split_whitespace();
        match (it.next(), it.next()) {
            (Some("status") | None, _) => status(),
            (Some("survey"), _) => survey_or_plan(false),
            (Some("plan"), _) => survey_or_plan(true),
            (Some("run"), Some("yes")) => run(),
            (Some("run"), _) => String::from("gpu gsp fbfix run: see `gpu gsp fbfix plan`; to do it: gpu gsp fbfix run yes\n"),
            _ => String::from("usage: gpu gsp fbfix [status | survey | plan | run yes]\n"),
        }
    }
}
