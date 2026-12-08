//! NVIDIA GPU compute runtime (x86-64, GA10x under GSP-RM): one bring-up that keeps the stage-4 channel (nvcompute.rs) alive
//! and turns it into a reusable device -- GPU memory (VRAM, plus GPU-visible system memory), modules from embedded sm_86
//! cubins, kernel launches queued many to a pushbuffer with a semaphore fence, timeouts that report the MMU fault registers --
//! that ling-sd's offload (`ling_sd::gpu::Device`) and the `gpu selftest` run on.
//!
//! * **Bring-up** ([`ensure_up`]): `gpu fwsec run yes` -> `gpu gsp run yes` -> (`gpu gsp fbfix run yes`, best effort, for the
//!   screen) -> `gpu compute run yes` (its probe kernel must PASS) -> this runtime. Safe to call when (partly) up; refuses
//!   cleanly without an NVIDIA GPU (QEMU, VirtualBox, the Pi build has none of this).
//! * **Memory**: BAR1 is not usable for CPU access (GSP-RM owns it; see nvbar1.rs), so the CPU never touches VRAM except page
//!   tables through PRAMIN. Data goes through *staging*: CPU memcpy into coherent system memory the GPU maps, then this
//!   runtime's own copy kernel (nvcu_rt.cu `rt_copy`) carries it into VRAM; reads go the other way. The VRAM heap (FB region
//!   1 after LingOS's 64 MiB arena, up to 256 MiB short of RM's reserved top) is mapped once at bring-up into GPU VA
//!   0x4_0000_0000.. with 2 MiB pages (or 4 KiB pages: `gpu rt pages 4k`); system memory buffers (2 MiB chunks below 4 GiB)
//!   are mapped on demand at 0x2_0000_0000... Our VA space's PD1 (nvcompute.rs V_PD1) gets entries 16..48 pointing at PD0
//!   tables at the start of the heap.
//! * **Launches**: QMD V03_00 + cbuf0 per launch (nvcompute.rs builders), `SEND_PCAS_A` + `SEND_SIGNALING_PCAS2_B`, then
//!   `WAIT_FOR_IDLE` (clc7c0.h 0x0110) so every launch sees the previous one's writes; a segment ends with a host semaphore
//!   release (WFI) whose payload is the fence sequence number, submitted as one GPFIFO entry (nvcompute::kick).
//!
//! Commands: `gpu selftest` (vector add, GEMM, copy bandwidth, ling-sd layers vs the CPU), `gpu rt [status|up|pages 2m|4k]`,
//! `gpu auto [on|boot|off]` (persisted in lingfs `/gpu`: on = bring the GPU up the first time an app wants it, boot = also at
//! desktop start; off by default -- the bring-up takes the screen until `gpu gsp fbfix` works on the card).
//!
//! Host tests (scratchpad): the VA / table / push / range-allocator builders below.

use super::nvcompute::{self, Kernel, Launch};
use super::nvgsp::align_up;
use super::nvrm::{self, Mem};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// nvcu_rt.cu for sm_86: rt_copy, rt_fill, rt_vadd, rt_sgemm.
pub const RT_CUBIN: &[u8] = include_bytes!("nvcu_rt.sm86.cubin");

// ---- GPU VA layout (our VA space; nvcompute: PD1[1] = the setup pages, PD1[8] = RM's reserved 512 MiB) --------------------

pub const VA_SYS: u64 = 0x2_0000_0000;
pub const VA_SYS_END: u64 = 0x4_0000_0000;
pub const VA_VRAM: u64 = 0x4_0000_0000;
pub const VA_VRAM_END: u64 = 0x6_0000_0000;
pub const PD1_FIRST: usize = 16;
pub const PD1_END: usize = 48;
pub const HUGE: u64 = 2 << 20;

// ---- VRAM layout ---------------------------------------------------------------------------------------------------------

/// The heap starts right after LingOS's VRAM arena (nvbar1.rs, 256 MiB + 64 MiB).
pub const HEAP_BASE: u64 = super::nvbar1::VRAM_ARENA + super::nvbar1::VRAM_ARENA_SIZE;
/// Its first 40 MiB are page tables: 32 PD0s (one per PD1 entry 16..48) and, for 4 KiB pages, one PT per 2 MiB of VA.
pub const TABLES: u64 = 40 << 20;
pub const PT4K_BASE: u64 = HEAP_BASE + 0x2_0000;
/// Data from here.
pub const VRAM_DATA: u64 = HEAP_BASE + TABLES;
/// Kept free below the end of RM's usable FB region.
pub const MARGIN: u64 = 256 << 20;

/// PD0 table for PD1 entry `i` (16..48).
pub fn pd0_table(i: usize) -> u64 {
    HEAP_BASE + (i - PD1_FIRST) as u64 * 0x1000
}

/// The 4 KiB-page table for the 2 MiB of VA at `va` (VA_SYS..VA_VRAM_END: 8192 slots).
pub fn pt4k(va: u64) -> u64 {
    PT4K_BASE + ((va - VA_SYS) >> 21) * 0x1000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pages {
    Huge2M,
    Small4K,
}

/// The VRAM heap [base, end) inside the usable FB region that holds HEAP_BASE (GSP-RM's region list), 2 MiB aligned, at most
/// the 8 GiB VA window.
pub fn heap_range(regions: &[super::nvgsp::FbRegion]) -> Result<(u64, u64), String> {
    let r = regions.iter().find(|r| r.base <= HEAP_BASE && HEAP_BASE <= r.limit).ok_or("no FB region holds the VRAM heap's start")?;
    if r.reserved != 0 || r.protected {
        return Err(format!("FB region {:#x}..{:#x} (the heap's) is reserved/protected", r.base, r.limit));
    }
    let end = ((r.limit + 1).saturating_sub(MARGIN) & !(HUGE - 1)).min(VRAM_DATA + (VA_VRAM_END - VA_VRAM));
    if end < VRAM_DATA + (256 << 20) {
        return Err(format!("the usable FB region ends at {:#x}: less than 256 MiB for a heap", r.limit + 1));
    }
    Ok((VRAM_DATA, end))
}

/// PD1[16..48] -> their PD0 tables.
pub fn pd1_writes() -> Vec<(u64, u64)> {
    (PD1_FIRST..PD1_END).map(|i| (nvcompute::V_PD1 + i as u64 * 8, nvrm::pde(pd0_table(i), Mem::Vram))).collect()
}

/// The VRAM words that map [va, va + len) to `pa` (both 2 MiB aligned) -- or unmap it (`pa` None).
pub fn map_writes(va: u64, pa: Option<u64>, len: u64, mem: Mem, pages: Pages) -> Result<Vec<(u64, u64)>, String> {
    if va & (HUGE - 1) != 0 || len & (HUGE - 1) != 0 || pa.map(|p| p & (HUGE - 1) != 0).unwrap_or(false) {
        return Err(format!("mapping {va:#x}+{len:#x} is not 2 MiB aligned"));
    }
    if va < VA_SYS || va + len > VA_VRAM_END {
        return Err(format!("mapping {va:#x}+{len:#x} is outside the runtime's VA windows"));
    }
    let mut w = Vec::new();
    let mut off = 0;
    while off < len {
        let v = va + off;
        let e = pd0_table(nvrm::idx_pd1(v)) + nvrm::idx_pd0(v) as u64 * 16;
        match (pa, pages) {
            (None, _) => {
                w.push((e, 0));
                w.push((e + 8, 0));
            },
            (Some(p), Pages::Huge2M) => {
                // gp100 PD0 dual entry: the low half is a 2 MiB PTE (IS_PTE / VALID bit 0), the high half no small table
                w.push((e + 8, 0));
                w.push((e, nvrm::pte(p + off, mem, false, false)));
            },
            (Some(p), Pages::Small4K) => {
                let pt = pt4k(v);
                for i in 0..512u64 {
                    w.push((pt + i * 8, nvrm::pte(p + off + i * 4096, mem, false, false)));
                }
                w.push((e, 0));
                w.push((e + 8, nvrm::pde(pt, Mem::Vram)));
            },
        }
        off += HUGE;
    }
    Ok(w)
}

/// First-fit allocator over [base, end) (free list sorted by address, neighbours merged).
#[derive(Clone, Debug)]
pub struct Ranges {
    free: Vec<(u64, u64)>,
    pub total: u64,
}

impl Ranges {
    pub fn new(base: u64, end: u64) -> Ranges {
        Ranges { free: vec![(base, end)], total: end - base }
    }
    pub fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let size = align_up(size.max(1), align);
        for i in 0..self.free.len() {
            let (s, e) = self.free[i];
            let a = align_up(s, align);
            if a + size <= e {
                let mut repl = Vec::new();
                if a > s {
                    repl.push((s, a));
                }
                if a + size < e {
                    repl.push((a + size, e));
                }
                self.free.splice(i..i + 1, repl);
                return Some(a);
            }
        }
        None
    }
    pub fn free(&mut self, at: u64, size: u64, align: u64) {
        let (s, e) = (at, at + align_up(size.max(1), align));
        let i = self.free.iter().position(|r| r.0 > s).unwrap_or(self.free.len());
        self.free.insert(i, (s, e));
        // merge with the right, then the left neighbour
        if i + 1 < self.free.len() && self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 = self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 = self.free[i].1;
            self.free.remove(i);
        }
    }
    pub fn free_bytes(&self) -> u64 {
        self.free.iter().map(|r| r.1 - r.0).sum()
    }
    pub fn largest(&self) -> u64 {
        self.free.iter().map(|r| r.1 - r.0).max().unwrap_or(0)
    }
}

// ---- pushbuffer --------------------------------------------------------------------------------------------------------

/// AMPERE_COMPUTE_B WAIT_FOR_IDLE (clc7c0.h).
pub const C7C0_WAIT_FOR_IDLE: u32 = 0x0110;

/// The methods of one pushbuffer segment.
#[derive(Default, Debug, Clone)]
pub struct Push {
    pub w: Vec<u32>,
}

impl Push {
    fn m(&mut self, subc: u32, mthd: u32, data: &[u32]) {
        self.w.push(nvcompute::mthd_inc(subc, mthd, data.len() as u32));
        self.w.extend_from_slice(data);
    }
    /// The compute object and its state (every segment starts with it, as the probe's did).
    pub fn header(&mut self) {
        use nvcompute::*;
        self.m(SUBC_COMPUTE, C7C0_SET_OBJECT, &[nvrm::AMPERE_COMPUTE_B]);
        self.m(SUBC_COMPUTE, C7C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, &[(SHARED_WINDOW >> 32) as u32, SHARED_WINDOW as u32]);
        self.m(SUBC_COMPUTE, C7C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, &[(LOCAL_WINDOW >> 32) as u32, LOCAL_WINDOW as u32]);
        self.m(SUBC_COMPUTE, C7C0_INVALIDATE_SHADER_CACHES_NO_WFI, &[1 | (1 << 4) | (1 << 12)]);
    }
    /// One grid (QMD at `qmd_va`), then wait for the engine to go idle so the next one sees its writes.
    pub fn launch(&mut self, qmd_va: u64) {
        use nvcompute::*;
        self.m(SUBC_COMPUTE, C7C0_SEND_PCAS_A, &[(qmd_va >> 8) as u32]);
        self.m(SUBC_COMPUTE, C7C0_SEND_SIGNALING_PCAS2_B, &[PCAS_ACTION_INVALIDATE_COPY_SCHEDULE]);
        self.m(SUBC_COMPUTE, C7C0_WAIT_FOR_IDLE, &[0]);
    }
    /// The fence: host semaphore release of `payload` at `va` after wait-for-idle.
    pub fn fence(&mut self, va: u64, payload: u32) {
        self.m(nvcompute::SUBC_HOST, nvcompute::C56F_SEM_ADDR_LO, &[va as u32, (va >> 32) as u32, payload, 0, nvcompute::SEM_EXECUTE_RELEASE_WFI]);
    }
}

/// Dwords one launch adds (for room checks).
pub const LAUNCH_DWORDS: usize = 6;

/// The QMD of a launch of `k` (code at `code_va`, constant bank 0 at `cb_va` of `cb_len` bytes).
pub fn launch_desc(k: &Kernel, code_va: u64, cb_va: u64, cb_len: usize, grid: [u32; 3], block: [u32; 3], scratch_va: u64) -> Launch {
    Launch {
        program_va: code_va,
        cbuf0_va: cb_va,
        cbuf0_size: cb_len as u32,
        grid,
        block,
        // ptxas' count + the 2 registers the hardware reserves, in allocation units of 8 (as the probe, verified)
        regs: align_up(k.regs as u64 + 2, 8) as u32,
        barriers: k.barriers,
        shared: k.shared,
        release_va: scratch_va,
        release_payload: 0,
        sass_version: 0x86,
    }
}

/// Why a kernel cannot be launched by this runtime, if it cannot: section names a loader binding only bank 0 cannot serve
/// (constant bank 2/3, local memory, relocations into the code).
pub fn unsupported(cubin: &[u8], name: &str) -> Option<String> {
    let names = section_names(cubin);
    for bad in [format!(".nv.constant2.{name}"), format!(".nv.constant3.{name}"), format!(".nv.local.{name}"), format!(".rel.text.{name}"), format!(".rela.text.{name}")] {
        if names.iter().any(|n| *n == bad) {
            return Some(format!("{name} uses {bad}, which this loader does not bind (recompile without it)"));
        }
    }
    None
}

/// Every section name of an ELF64 file (empty when it is not one).
pub fn section_names(b: &[u8]) -> Vec<String> {
    let rd = |o: usize, n: usize| -> u64 { b.get(o..o + n).map(|s| s.iter().rev().fold(0u64, |a, &x| a << 8 | x as u64)).unwrap_or(0) };
    if b.get(0..4) != Some(b"\x7fELF") {
        return Vec::new();
    }
    let (shoff, shnum, shstr) = (rd(0x28, 8) as usize, rd(0x3C, 2) as usize, rd(0x3E, 2) as usize);
    let str_off = rd(shoff + shstr * 64 + 0x18, 8) as usize;
    (0..shnum.min(512))
        .map(|i| {
            let n = str_off + rd(shoff + i * 64, 4) as usize;
            let e = b.get(n..).and_then(|t| t.iter().position(|&c| c == 0)).map(|p| n + p).unwrap_or(n);
            String::from_utf8_lossy(b.get(n..e).unwrap_or(&[])).into_owned()
        })
        .collect()
}

// ---- the `/gpu` settings (lingfs) ----------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auto {
    Off,
    /// bring the GPU up the first time an app wants it
    OnDemand,
    /// also at desktop start
    Boot,
}

pub fn parse_settings(text: &str) -> (Auto, Pages) {
    let mut a = Auto::Off;
    let mut p = Pages::Huge2M;
    for l in text.lines() {
        match l.trim() {
            "auto=on" => a = Auto::OnDemand,
            "auto=boot" => a = Auto::Boot,
            "auto=off" => a = Auto::Off,
            "pages=4k" => p = Pages::Small4K,
            "pages=2m" => p = Pages::Huge2M,
            _ => {},
        }
    }
    (a, p)
}

pub fn settings_text(a: Auto, p: Pages) -> String {
    format!("auto={}\npages={}\n", match a { Auto::Off => "off", Auto::OnDemand => "on", Auto::Boot => "boot" }, if p == Pages::Small4K { "4k" } else { "2m" })
}

// ---- hardware (kernel only) ----------------------------------------------------------------------------------------------

#[cfg(target_os = "none")]
pub use hw::*;

/// Off-target (host tests) the runtime is never up.
#[cfg(not(target_os = "none"))]
pub fn up() -> bool {
    false
}

#[cfg(target_os = "none")]
mod hw {
    use super::*;
    use crate::arch::timer;
    use crate::drivers::nvgsp;
    use crate::drivers::nvrm::Pramin;
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use core::sync::atomic::{fence, AtomicBool, Ordering};
    use ling_sd::gpu::Buf;

    const CHUNK: u64 = HUGE;

    /// Physically separate 2 MiB chunks below 4 GiB (identity-mapped for the CPU), contiguous in GPU VA.
    struct SysBuf {
        chunks: Vec<u64>,
    }

    impl SysBuf {
        fn new(bytes: u64) -> Option<SysBuf> {
            let n = bytes.div_ceil(CHUNK) as usize;
            let mut chunks = Vec::new();
            for _ in 0..n {
                match crate::mm::frame::alloc_frames(9) {
                    Some(p) if p + CHUNK <= 1 << 32 => chunks.push(p),
                    other => {
                        if let Some(p) = other {
                            crate::mm::frame::free_frames(p, 9);
                        }
                        for c in chunks {
                            crate::mm::frame::free_frames(c, 9);
                        }
                        return None;
                    },
                }
            }
            for &c in &chunks {
                unsafe { core::ptr::write_bytes(c as *mut u8, 0, CHUNK as usize) };
            }
            Some(SysBuf { chunks })
        }
        fn len(&self) -> u64 {
            self.chunks.len() as u64 * CHUNK
        }
        fn release(self) {
            for c in self.chunks {
                crate::mm::frame::free_frames(c, 9);
            }
        }
        /// CPU address of byte `off` (valid up to the end of its chunk).
        fn at(&self, off: u64) -> u64 {
            self.chunks[(off / CHUNK) as usize] + off % CHUNK
        }
        fn put(&self, mut off: u64, mut data: &[u8]) {
            while !data.is_empty() {
                let n = ((CHUNK - off % CHUNK) as usize).min(data.len());
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.at(off) as *mut u8, n) };
                data = &data[n..];
                off += n as u64;
            }
        }
        fn get(&self, mut off: u64, mut out: &mut [u8]) {
            while !out.is_empty() {
                let n = ((CHUNK - off % CHUNK) as usize).min(out.len());
                unsafe { core::ptr::copy_nonoverlapping(self.at(off) as *const u8, out.as_mut_ptr(), n) };
                out = &mut out[n..];
                off += n as u64;
            }
        }
        fn rd32(&self, off: u64) -> u32 {
            unsafe { core::ptr::read_volatile(self.at(off) as *const u32) }
        }
    }

    // control buffer layout (3 chunks): fence page, pushbuffer, QMD ring | constant bank ring | code
    const SEM: u64 = 0;
    const SCRATCH: u64 = 0x10;
    const PUSH: u64 = 0x1000;
    const PUSH_END: u64 = 0x10_0000;
    const QMDS: u64 = 0x10_0000;
    const QMD_MAX: u64 = 4096;
    const CBUF: u64 = 0x20_0000;
    const CBUF_END: u64 = 0x40_0000;
    const CODE: u64 = 0x40_0000;
    const CODE_END: u64 = 0x60_0000;
    const STAGING: u64 = 32 << 20;

    struct Loaded {
        cubin: usize,
        k: Kernel,
        code: u64,
    }

    enum Mapping {
        Vram { pa: u64, size: u64 },
        Sys { va: u64, buf: SysBuf },
    }

    struct Rt {
        bar0: u64,
        name: String,
        pages: Pages,
        ctl: SysBuf,
        ctl_va: u64,
        stg: SysBuf,
        stg_va: u64,
        heap: (u64, u64),
        vram: Ranges,
        sysva: Ranges,
        bufs: BTreeMap<u64, Mapping>,
        next_id: u64,
        kernels: Vec<Loaded>,
        code_off: u64,
        k_copy: u32,
        // the queue
        seg: Push,
        push_off: u64,
        qmd_n: u64,
        cbuf_off: u64,
        stg_off: u64,
        seq: u32,
        // counters
        launches: u64,
        submits: u64,
        waits_us: u64,
        broken: Option<String>,
        log: String,
    }

    static mut RT: Option<Rt> = None;
    static USING: AtomicBool = AtomicBool::new(false);
    static mut LAST_ERR: Option<String> = None;
    static mut SETTINGS: Option<(Auto, Pages)> = None;

    fn rt() -> Option<&'static mut Rt> {
        unsafe { (*(&raw mut RT)).as_mut() }
    }

    /// The runtime is up and has not failed.
    pub fn up() -> bool {
        rt().map(|r| r.broken.is_none()).unwrap_or(false)
    }

    /// "NVIDIA GeForce RTX 3060 Ti" once GSP-RM answered (static info), else "".
    pub fn name() -> String {
        if let Some(r) = rt() {
            return r.name.clone();
        }
        nvgsp::live().map(|(_, i)| i.name).unwrap_or_default()
    }

    /// The last bring-up / runtime error, if any.
    pub fn last_error() -> Option<String> {
        if let Some(r) = rt() {
            if let Some(b) = &r.broken {
                return Some(b.clone());
            }
        }
        unsafe { (*(&raw const LAST_ERR)).clone() }
    }

    pub fn settings() -> (Auto, Pages) {
        if let Some(s) = unsafe { *(&raw const SETTINGS) } {
            return s;
        }
        let mut buf = [0u8; 256];
        let s = match crate::fs::lingfs::read_file_all("/gpu", &mut buf) {
            Ok(Some(n)) => parse_settings(core::str::from_utf8(&buf[..n]).unwrap_or("")),
            _ => (Auto::Off, Pages::Huge2M),
        };
        unsafe { *(&raw mut SETTINGS) = Some(s) };
        s
    }

    fn save_settings(a: Auto, p: Pages) -> bool {
        unsafe { *(&raw mut SETTINGS) = Some((a, p)) };
        crate::fs::lingfs::write_file_any("/gpu", settings_text(a, p).as_bytes()).is_ok()
    }

    /// An NVIDIA GPU is on the PCI bus (cheap after the first call).
    pub fn present() -> bool {
        static mut P: Option<bool> = None;
        unsafe {
            if let Some(v) = P {
                return v;
            }
            let v = !crate::drivers::nvgpu::probe().is_empty();
            P = Some(v);
            v
        }
    }

    /// For apps: is the GPU ready, or (with `gpu auto on`) can it be brought up now? Brings it up when allowed.
    pub fn want() -> bool {
        if up() {
            return true;
        }
        if !present() || settings().0 == Auto::Off || unsafe { (*(&raw const LAST_ERR)).is_some() } {
            return false;
        }
        ensure_up().is_ok()
    }

    /// From the first desktop frame: `gpu auto boot` brings the GPU up.
    pub fn boot() {
        if present() && settings().0 == Auto::Boot {
            let r = ensure_up();
            crate::console_write(match &r {
                Ok(_) => b"gpu: compute runtime up (gpu auto boot)\n" as &[u8],
                Err(_) => b"gpu: auto bring-up failed (gpu rt status)\n",
            });
        }
    }

    fn mmu_flush(bar0: u64) -> Result<(), String> {
        unsafe {
            let w = |reg: u32, v: u32| core::ptr::write_volatile((bar0 + reg as u64) as *mut u32, v);
            w(nvrm::REG_MMU_INVALIDATE_PDB, (nvcompute::V_PD3 >> 8) as u32);
            w(nvrm::REG_MMU_INVALIDATE_PDB_HI, 0);
            w(nvrm::REG_MMU_INVALIDATE, nvrm::MMU_INVALIDATE_ALL);
        }
        let t0 = timer::now_us();
        while unsafe { core::ptr::read_volatile((bar0 + nvrm::REG_MMU_INVALIDATE as u64) as *const u32) } & 0x8000_0000 != 0 {
            if timer::now_us() - t0 > 2_000_000 {
                return Err(String::from("the GPU MMU did not finish a TLB invalidate in 2 s"));
            }
            unsafe { crate::arch::cpu::pause() };
        }
        Ok(())
    }

    fn write_tables(bar0: u64, w: &[(u64, u64)]) -> Result<(), String> {
        let mut pr = Pramin::open(bar0);
        for &(a, v) in w {
            pr.put32(a, v as u32);
            pr.put32(a + 4, (v >> 32) as u32);
        }
        // read back a sample (every 64th word and the last)
        let bad = w.iter().enumerate().filter(|(i, _)| i % 64 == 0 || *i + 1 == w.len()).filter(|(_, (a, v))| pr.rd64(*a) != *v).count();
        pr.close();
        if bad != 0 {
            return Err(format!("{bad} page-table words did not read back through PRAMIN"));
        }
        Ok(())
    }

    /// Bring the GPU up as far as it is not (see the module doc). The text is the log of what ran.
    pub fn ensure_up() -> Result<String, String> {
        if up() {
            return Ok(String::from("gpu: the compute runtime is already up\n"));
        }
        if let Some(r) = rt() {
            return Err(format!("gpu: the runtime failed earlier in this boot ({}); power the PC off and on", r.broken.clone().unwrap_or_default()));
        }
        if !present() {
            return Err(String::from("gpu: no NVIDIA GPU in this machine"));
        }
        let mut log = String::new();
        let r = (|| -> Result<(), String> {
            if nvgsp::live().is_none() {
                crate::console_write(b"gpu: starting the GPU (FWSEC, GSP-RM)...\n");
                let a = crate::drivers::nvfwsec::command("run yes");
                log.push_str(last_lines(&a, 3));
                let b = nvgsp::command("run yes");
                log.push_str(last_lines(&b, 4));
                if nvgsp::live().is_none() {
                    return Err(String::from("GSP-RM did not come up (media/data/nvidia/gsp-report.txt)"));
                }
                // the screen: GSP-RM took BAR1; give it back if the fix applies (best effort)
                if !crate::drivers::nvbar1::applied() {
                    let f = crate::drivers::nvbar1::command("run yes");
                    log.push_str(last_lines(&f, 2));
                }
            }
            if !nvcompute::channel_ready() {
                crate::console_write(b"gpu: compute channel + probe kernel...\n");
                let c = nvcompute::command("run yes");
                log.push_str(last_lines(&c, 2));
                if !nvcompute::channel_ready() {
                    return Err(format!("the compute channel's probe kernel did not pass ({})", nvcompute::last_result()));
                }
            }
            init(&mut log)
        })();
        match r {
            Ok(()) => {
                unsafe { *(&raw mut LAST_ERR) = None };
                log.push_str(&status());
                let _ = nvgsp::save_report("runtime-report.txt", log.as_bytes());
                Ok(log)
            },
            Err(e) => {
                log.push_str(&format!("gpu: bring-up failed: {e}\n"));
                unsafe { *(&raw mut LAST_ERR) = Some(e.clone()) };
                let _ = nvgsp::save_report("runtime-report.txt", log.as_bytes());
                Err(log)
            },
        }
    }

    fn last_lines(s: &str, n: usize) -> &str {
        let mut i = s.len();
        for _ in 0..=n {
            match s[..i.saturating_sub(1)].rfind('\n') {
                Some(p) => i = p + 1,
                None => return s,
            }
        }
        &s[i..]
    }

    /// The runtime on top of the live channel.
    fn init(log: &mut String) -> Result<(), String> {
        let (bar0, info) = nvgsp::live().ok_or("GSP-RM is not running")?;
        let heap = heap_range(&info.fb_regions)?;
        let pages = settings().1;
        let ctl = SysBuf::new(CODE_END).ok_or("no RAM below 4 GiB for the control buffer (6 MiB in 2 MiB pieces)")?;
        let Some(stg) = SysBuf::new(STAGING) else {
            ctl.release();
            return Err(String::from("no RAM below 4 GiB for the staging buffer (32 MiB)"));
        };
        let mut sysva = Ranges::new(VA_SYS, VA_SYS_END);
        let ctl_va = sysva.alloc(ctl.len(), HUGE).unwrap();
        let stg_va = sysva.alloc(stg.len(), HUGE).unwrap();
        // the tables: PD0s (and the 4 KiB PTs) zeroed, PD1[16..48], the system memory buffers, the whole VRAM heap
        let t0 = timer::now_us();
        let mut pr = Pramin::open(bar0);
        pr.zero(HEAP_BASE, 0x2_0000, "runtime PD0 tables");
        pr.close();
        let mut w = pd1_writes();
        for (i, &c) in ctl.chunks.iter().enumerate() {
            w.extend(map_writes(ctl_va + i as u64 * CHUNK, Some(c), CHUNK, Mem::Sys, pages)?);
        }
        for (i, &c) in stg.chunks.iter().enumerate() {
            w.extend(map_writes(stg_va + i as u64 * CHUNK, Some(c), CHUNK, Mem::Sys, pages)?);
        }
        w.extend(map_writes(VA_VRAM, Some(heap.0), heap.1 - heap.0, Mem::Vram, pages)?);
        let n = w.len();
        write_tables(bar0, &w)?;
        mmu_flush(bar0)?;
        log.push_str(&format!(
            "gpu rt: {} page-table words in {} ms ({} pages); VRAM heap {:#x}..{:#x} ({} MiB) at GPU VA {VA_VRAM:#x}; control {ctl_va:#x}, staging {stg_va:#x} ({} MiB)\n",
            n,
            (timer::now_us() - t0) / 1000,
            if pages == Pages::Huge2M { "2 MiB" } else { "4 KiB" },
            heap.0,
            heap.1,
            (heap.1 - heap.0) >> 20,
            STAGING >> 20
        ));
        unsafe {
            *(&raw mut RT) = Some(Rt {
                bar0,
                name: info.name.clone(),
                pages,
                ctl,
                ctl_va,
                stg,
                stg_va,
                heap,
                vram: Ranges::new(heap.0, heap.1),
                sysva,
                bufs: BTreeMap::new(),
                next_id: 1,
                kernels: Vec::new(),
                code_off: 0,
                k_copy: 0,
                seg: Push::default(),
                push_off: PUSH,
                qmd_n: 0,
                cbuf_off: 0,
                stg_off: 0,
                seq: 0,
                launches: 0,
                submits: 0,
                waits_us: 0,
                broken: None,
                log: String::new(),
            })
        };
        let r = rt().unwrap();
        // the copy kernel, then a proof that the queue, staging and VRAM work: fill VRAM through staging, read it back
        let check = (|| -> Result<(), String> {
            r.k_copy = r.load(RT_CUBIN, "rt_copy")?;
            let b = r.alloc(1 << 20).ok_or("no VRAM for the bring-up check")?;
            let pat: Vec<u8> = (0..1u32 << 20).map(|i| (i * 7 + 3) as u8).collect();
            r.write(&b, 0, &pat)?;
            let mut back = vec![0u8; 1 << 20];
            r.read(&b, 0, &mut back)?;
            r.free(b);
            if back != pat {
                let bad = back.iter().zip(pat.iter()).position(|(a, b)| a != b).unwrap_or(0);
                return Err(format!("VRAM check: 1 MiB written through staging + rt_copy read back wrong from byte {bad:#x} ({:#x}, want {:#x})", back[bad], pat[bad]));
            }
            Ok(())
        })();
        match check {
            Ok(()) => {
                log.push_str("gpu rt: VRAM check passed (1 MiB there and back through the copy kernel)\n");
                Ok(())
            },
            Err(e) => {
                r.broken = Some(e.clone());
                Err(e)
            },
        }
    }

    impl Rt {
        fn fail(&mut self, e: String) -> String {
            let mut s = e.clone();
            s.push_str(&format!("\n  fence {:#x} (want {:#x}), GP_GET {:?}, {} launches, {} submits\n", self.ctl.rd32(SEM), self.seq, nvcompute::gp_get(), self.launches, self.submits));
            s.push_str(&crate::drivers::nvbar1::fault_status(self.bar0));
            let mut ev = String::new();
            nvgsp::drain(&mut ev);
            if !ev.is_empty() {
                s.push_str("  GSP-RM messages:\n");
                s.push_str(&ev);
            }
            let _ = nvgsp::save_report("runtime-error.txt", s.as_bytes());
            self.broken = Some(e.clone());
            e
        }

        fn ok(&self) -> Result<(), String> {
            match &self.broken {
                Some(e) => Err(format!("the GPU failed earlier: {e}")),
                None => Ok(()),
            }
        }

        /// Submit the queued segment (if any) with a fence; returns its sequence number.
        fn flush(&mut self) -> Result<u32, String> {
            self.ok()?;
            if self.seg.w.is_empty() {
                return Ok(self.seq);
            }
            self.seq = self.seq.wrapping_add(1);
            let seq = self.seq;
            let mut seg = core::mem::take(&mut self.seg);
            seg.fence(self.ctl_va + SEM, seq);
            let bytes: Vec<u8> = seg.w.iter().flat_map(|w| w.to_le_bytes()).collect();
            if self.push_off + bytes.len() as u64 > PUSH_END {
                return Err(self.fail(String::from("pushbuffer overflow (a segment bigger than the push area)")));
            }
            self.ctl.put(self.push_off, &bytes);
            fence(Ordering::SeqCst);
            let gp = nvcompute::gp_entry(self.ctl_va + self.push_off, seg.w.len() as u32);
            self.push_off = align_up(self.push_off + bytes.len() as u64, 16);
            let t0 = timer::now_us();
            loop {
                match nvcompute::kick(gp) {
                    Ok(()) => break,
                    Err(e) if e.contains("full") && timer::now_us() - t0 < 2_000_000 => unsafe { crate::arch::cpu::pause() },
                    Err(e) => return Err(self.fail(format!("submit: {e}"))),
                }
            }
            self.submits += 1;
            Ok(seq)
        }

        /// Wait until fence `seq` is released (up to 20 s; GSP-RM's messages are drained meanwhile).
        fn wait(&mut self, seq: u32) -> Result<(), String> {
            let t0 = timer::now_us();
            let mut last = t0;
            loop {
                let v = self.ctl.rd32(SEM);
                if (v.wrapping_sub(seq) as i32) >= 0 {
                    self.waits_us += timer::now_us() - t0;
                    return Ok(());
                }
                let now = timer::now_us();
                if now - t0 > 20_000_000 {
                    return Err(self.fail(format!("the GPU did not finish (fence {seq:#x}) within 20 s")));
                }
                if now - last > 10_000 {
                    last = now;
                    let mut ev = String::new();
                    if nvgsp::drain(&mut ev) > 0 {
                        self.log.push_str(&ev);
                        if self.log.len() > 16 << 10 {
                            let cut = self.log.len() - (8 << 10);
                            self.log.drain(..cut);
                        }
                    }
                    // let the desktop run during long kernels (only from a coroutine: the app's or LingDiffusion's)
                    if crate::coro::in_coro() {
                        ling_sd::kern::pump();
                    }
                }
                unsafe { crate::arch::cpu::pause() };
            }
        }

        /// Everything queued has run; the rings start over.
        fn sync_all(&mut self) -> Result<(), String> {
            let seq = self.flush()?;
            self.wait(seq)?;
            self.push_off = PUSH;
            self.qmd_n = 0;
            self.cbuf_off = 0;
            self.stg_off = 0;
            Ok(())
        }

        fn load(&mut self, cubin: &'static [u8], name: &str) -> Result<u32, String> {
            let key = cubin.as_ptr() as usize;
            if let Some(i) = self.kernels.iter().position(|l| l.cubin == key && l.k.name == name) {
                return Ok(i as u32);
            }
            if let Some(e) = unsupported(cubin, name) {
                return Err(e);
            }
            let k = nvcompute::parse_cubin(cubin, name)?;
            if k.sm != 86 {
                return Err(format!("{name} is sm_{}, this runtime loads sm_86", k.sm));
            }
            if k.shared > 48 << 10 {
                return Err(format!("{name} needs {} bytes of shared memory (at most 48 KiB static)", k.shared));
            }
            let code = align_up(self.code_off, 256);
            let len = k.text.len() as u64;
            if CODE + code + len + 1024 > CODE_END {
                return Err(String::from("the code area (2 MiB) is full"));
            }
            self.ctl.put(CODE + code, &k.text);
            self.ctl.put(CODE + code + len, &[0u8; 1024]); // the prefetcher reads past the end
            self.code_off = code + len + 1024;
            self.kernels.push(Loaded { cubin: key, k, code: self.ctl_va + CODE + code });
            Ok(self.kernels.len() as u32 - 1)
        }

        fn launch(&mut self, id: u32, grid: [u32; 3], block: [u32; 3], params: &[u64]) -> Result<(), String> {
            self.ok()?;
            let l = self.kernels.get(id as usize).ok_or("no such kernel")?;
            let threads = block[0] as u64 * block[1] as u64 * block[2] as u64;
            if threads == 0 || threads > 1024 || grid.iter().any(|&g| g == 0) || grid[1] > 65535 || grid[2] > 65535 {
                return Err(format!("{}: bad launch shape grid {grid:?} block {block:?}", l.k.name));
            }
            let regs = align_up(l.k.regs as u64 + 2, 8);
            if regs * threads > 65536 {
                return Err(format!("{}: {} registers x {threads} threads is more than an SM has", l.k.name, regs));
            }
            let cb = nvcompute::build_cbuf0(&l.k, block, grid, params)?;
            let cb_len = align_up(cb.len() as u64, 256);
            if self.qmd_n >= QMD_MAX || CBUF + self.cbuf_off + cb_len > CBUF_END || self.push_off + ((self.seg.w.len() + 64) * 4) as u64 > PUSH_END {
                self.sync_all()?;
            }
            let l = &self.kernels[id as usize];
            let cb_at = CBUF + self.cbuf_off;
            self.ctl.put(cb_at, &cb);
            self.cbuf_off += cb_len;
            let qmd_at = QMDS + self.qmd_n * 256;
            self.qmd_n += 1;
            let q = nvcompute::build_qmd(&launch_desc(&l.k, l.code, self.ctl_va + cb_at, cb.len(), grid, block, self.ctl_va + SCRATCH));
            self.ctl.put(qmd_at, &q);
            if self.seg.w.is_empty() {
                self.seg.header();
            }
            self.seg.launch(self.ctl_va + qmd_at);
            self.launches += 1;
            Ok(())
        }

        fn copy(&mut self, dst: u64, src: u64, n: u64) -> Result<(), String> {
            let blocks = n.div_ceil(16 * 256).clamp(1, 4096) as u32;
            self.launch(self.k_copy, [blocks, 1, 1], [256, 1, 1], &[dst, src, n])
        }

        fn alloc(&mut self, bytes: usize) -> Option<Buf> {
            if self.broken.is_some() {
                return None;
            }
            let size = align_up(bytes.max(1) as u64, 256);
            let id = self.next_id;
            if let Some(pa) = self.vram.alloc(size, 256) {
                self.next_id += 1;
                self.bufs.insert(id, Mapping::Vram { pa, size });
                return Some(Buf { va: VA_VRAM + (pa - self.heap.0), bytes, id });
            }
            // VRAM full: GPU-visible system memory (slower: the GPU reads it over PCIe)
            let buf = SysBuf::new(size)?;
            let Some(va) = self.sysva.alloc(buf.len(), HUGE) else {
                buf.release();
                return None;
            };
            let mut w = Vec::new();
            for (i, &c) in buf.chunks.iter().enumerate() {
                w.extend(map_writes(va + i as u64 * CHUNK, Some(c), CHUNK, Mem::Sys, self.pages).ok()?);
            }
            if write_tables(self.bar0, &w).and_then(|_| mmu_flush(self.bar0)).is_err() {
                self.sysva.free(va, buf.len(), HUGE);
                buf.release();
                return None;
            }
            self.next_id += 1;
            self.bufs.insert(id, Mapping::Sys { va, buf });
            Some(Buf { va, bytes, id })
        }

        fn free(&mut self, b: Buf) {
            match self.bufs.remove(&b.id) {
                // in-order execution: whatever uses this VRAM next is queued after every launch that used it
                Some(Mapping::Vram { pa, size }) => self.vram.free(pa, size, 256),
                Some(Mapping::Sys { va, buf }) => {
                    // the GPU may still be reading it: wait, unmap, then give the RAM back
                    if self.sync_all().is_ok() {
                        let len = buf.len();
                        if let Ok(w) = map_writes(va, None, len, Mem::Sys, self.pages) {
                            if write_tables(self.bar0, &w).and_then(|_| mmu_flush(self.bar0)).is_ok() {
                                self.sysva.free(va, len, HUGE);
                                buf.release();
                                return;
                            }
                        }
                    }
                    // could not prove the GPU is done with it: leak it rather than let the GPU write freed RAM
                    core::mem::forget(buf);
                },
                None => {},
            }
        }

        fn write(&mut self, b: &Buf, off: usize, data: &[u8]) -> Result<(), String> {
            self.ok()?;
            if off + data.len() > b.bytes {
                return Err(String::from("write past the end of a GPU buffer"));
            }
            let mut done = 0;
            while done < data.len() {
                let n = (data.len() - done).min(STAGING as usize);
                if self.stg_off + n as u64 > STAGING {
                    self.sync_all()?;
                }
                let at = self.stg_off;
                self.stg.put(at, &data[done..done + n]);
                fence(Ordering::SeqCst);
                // (the launch may drain the queue and reset the rings first: the region stays ours either way)
                self.copy(b.va + (off + done) as u64, self.stg_va + at, n as u64)?;
                self.stg_off = self.stg_off.max(align_up(at + n as u64, 256));
                done += n;
            }
            Ok(())
        }

        fn read(&mut self, b: &Buf, off: usize, out: &mut [u8]) -> Result<(), String> {
            self.ok()?;
            if off + out.len() > b.bytes {
                return Err(String::from("read past the end of a GPU buffer"));
            }
            let mut done = 0;
            while done < out.len() {
                let n = (out.len() - done).min(STAGING as usize);
                if self.stg_off + n as u64 > STAGING {
                    self.sync_all()?;
                }
                let at = self.stg_off;
                self.copy(self.stg_va + at, b.va + (off + done) as u64, n as u64)?;
                self.sync_all()?;
                self.stg.get(at, &mut out[done..done + n]);
                done += n;
            }
            Ok(())
        }
    }

    // ---- the device handle (ling_sd::gpu::Device; also the entry point for a later GPU rasterizer in g3d) ----

    /// A handle on the runtime. Calls are serialized (one user at a time: a second concurrent user gets errors).
    pub struct NvDev;

    fn with_rt<R>(d: R, f: impl FnOnce(&mut Rt) -> R) -> R {
        let Some(r) = rt() else { return d };
        if USING.swap(true, Ordering::Acquire) {
            return d;
        }
        let v = f(r);
        USING.store(false, Ordering::Release);
        v
    }

    impl ling_sd::gpu::Device for NvDev {
        fn name(&self) -> String {
            name()
        }
        fn alloc(&mut self, bytes: usize) -> Option<Buf> {
            with_rt(None, |r| r.alloc(bytes))
        }
        fn free(&mut self, b: Buf) {
            with_rt((), |r| r.free(b))
        }
        fn write(&mut self, b: &Buf, off: usize, data: &[u8]) -> Result<(), String> {
            with_rt(Err(String::from("the GPU runtime is busy or down")), |r| r.write(b, off, data))
        }
        fn read(&mut self, b: &Buf, off: usize, out: &mut [u8]) -> Result<(), String> {
            with_rt(Err(String::from("the GPU runtime is busy or down")), |r| r.read(b, off, out))
        }
        fn kernel(&mut self, cubin: &'static [u8], name: &str) -> Result<u32, String> {
            with_rt(Err(String::from("the GPU runtime is busy or down")), |r| r.load(cubin, name))
        }
        fn launch(&mut self, k: u32, grid: [u32; 3], block: [u32; 3], params: &[u64]) -> Result<(), String> {
            with_rt(Err(String::from("the GPU runtime is busy or down")), |r| r.launch(k, grid, block, params))
        }
        fn sync(&mut self) -> Result<(), String> {
            with_rt(Err(String::from("the GPU runtime is busy or down")), |r| r.sync_all())
        }
    }

    /// A device handle when the runtime is up (for ling-sd, and later g3d's GPU rasterizer: same calls, its own cubin).
    pub fn device() -> Option<Box<dyn ling_sd::gpu::Device>> {
        up().then(|| Box::new(NvDev) as Box<dyn ling_sd::gpu::Device>)
    }

    // ---- status, selftest, commands ----

    pub fn status() -> String {
        let mut s = String::from("GPU compute runtime\n");
        let (a, p) = settings();
        s.push_str(&format!("  auto bring-up: {} (gpu auto on|boot|off), pages {}\n", match a { Auto::Off => "off", Auto::OnDemand => "on first use", Auto::Boot => "at desktop start" }, if p == Pages::Huge2M { "2 MiB" } else { "4 KiB" }));
        match rt() {
            Some(r) => {
                s.push_str(&format!(
                    "  {}: {}; VRAM heap {} MiB, {} MiB free (largest {} MiB); {} buffers; {} kernels loaded; {} launches in {} submits, {} ms waiting\n",
                    r.name,
                    match &r.broken { None => String::from("up"), Some(e) => format!("FAILED: {e}") },
                    (r.heap.1 - r.heap.0) >> 20,
                    r.vram.free_bytes() >> 20,
                    r.vram.largest() >> 20,
                    r.bufs.len(),
                    r.kernels.len(),
                    r.launches,
                    r.submits,
                    r.waits_us / 1000
                ));
                if !r.log.is_empty() {
                    s.push_str("  recent GSP-RM messages:\n");
                    s.push_str(&r.log);
                }
            },
            None => {
                s.push_str(&format!("  not up{}\n", if present() { "" } else { " (no NVIDIA GPU)" }));
                if let Some(e) = unsafe { (*(&raw const LAST_ERR)).clone() } {
                    s.push_str(&format!("  last bring-up error: {e}\n"));
                }
                s.push_str(&format!("  GSP-RM {}, compute channel {}\n", if nvgsp::live().is_some() { "running" } else { "not running" }, if nvcompute::channel_ready() { "ready" } else { "not set up" }));
            },
        }
        s
    }

    fn rel_l2(a: &[f32], b: &[f32]) -> f64 {
        let (mut n, mut d) = (0f64, 0f64);
        for (x, y) in a.iter().zip(b.iter()) {
            n += ((x - y) as f64) * ((x - y) as f64);
            d += (*y as f64) * (*y as f64);
        }
        libm::sqrt(n / d.max(1e-30))
    }

    struct Lcg(u64);
    impl Lcg {
        fn f(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    fn f32_bytes(v: &[f32]) -> &[u8] {
        unsafe { core::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) }
    }

    /// `gpu selftest`: bring up, then vector add, GEMM, copy bandwidth and three ling-sd layers, each against the CPU.
    pub fn selftest() -> String {
        let mut s = String::from("gpu selftest\n");
        match ensure_up() {
            Ok(l) => s.push_str(&l),
            Err(e) => return s + &e,
        }
        if USING.load(Ordering::Acquire) {
            return s + "the GPU is in use (a generation?): try again when it is done\n";
        }
        let mut pass = true;
        let r = with_rt(Err(String::from("the runtime is busy")), |r| -> Result<String, String> {
            let mut o = String::new();
            let mut g = Lcg(0x5EED);
            // 1. vector add
            let kv = r.load(RT_CUBIN, "rt_vadd")?;
            let n = 1usize << 20;
            let a: Vec<f32> = (0..n).map(|_| g.f()).collect();
            let b: Vec<f32> = (0..n).map(|_| g.f()).collect();
            let (ba, bb, bc) = (r.alloc(n * 4).ok_or("alloc")?, r.alloc(n * 4).ok_or("alloc")?, r.alloc(n * 4).ok_or("alloc")?);
            let t0 = timer::now_us();
            r.write(&ba, 0, f32_bytes(&a))?;
            r.write(&bb, 0, f32_bytes(&b))?;
            r.sync_all()?;
            let t1 = timer::now_us();
            r.launch(kv, [1024, 1, 1], [256, 1, 1], &[ba.va, bb.va, bc.va, n as u64])?;
            r.sync_all()?;
            let t2 = timer::now_us();
            let mut c = vec![0f32; n];
            r.read(&bc, 0, unsafe { core::slice::from_raw_parts_mut(c.as_mut_ptr() as *mut u8, n * 4) })?;
            let t3 = timer::now_us();
            let bad = (0..n).filter(|&i| c[i] != a[i] + b[i]).count();
            o.push_str(&format!("  vector add, 1M floats: {} ({bad} wrong); upload 8 MB {} us ({:.0} MB/s), kernel {} us, download 4 MB {} us ({:.0} MB/s)\n", if bad == 0 { "PASS" } else { "FAIL" }, t1 - t0, 8e6 / (t1 - t0).max(1) as f64, t2 - t1, t3 - t2, 4e6 / (t3 - t2).max(1) as f64));
            for x in [ba, bb, bc] {
                r.free(x);
            }
            if bad != 0 {
                return Err(o);
            }
            // 2. GEMM 256 x 256 x 256 (rt_sgemm) against the CPU
            let kg = r.load(RT_CUBIN, "rt_sgemm")?;
            let (m, nn, k) = (256usize, 256usize, 256usize);
            let am: Vec<f32> = (0..m * k).map(|_| g.f()).collect();
            let bm: Vec<f32> = (0..k * nn).map(|_| g.f()).collect();
            let (da, db, dc) = (r.alloc(m * k * 4).ok_or("alloc")?, r.alloc(k * nn * 4).ok_or("alloc")?, r.alloc(m * nn * 4).ok_or("alloc")?);
            r.write(&da, 0, f32_bytes(&am))?;
            r.write(&db, 0, f32_bytes(&bm))?;
            r.sync_all()?;
            let t0 = timer::now_us();
            r.launch(kg, [(nn / 16) as u32, (m / 16) as u32, 1], [256, 1, 1], &[da.va, db.va, dc.va, m as u64, nn as u64, k as u64])?;
            r.sync_all()?;
            let tk = timer::now_us() - t0;
            let mut cm = vec![0f32; m * nn];
            r.read(&dc, 0, unsafe { core::slice::from_raw_parts_mut(cm.as_mut_ptr() as *mut u8, m * nn * 4) })?;
            let t0 = timer::now_us();
            let mut want = vec![0f32; m * nn];
            for i in 0..m {
                for kk in 0..k {
                    let av = am[i * k + kk];
                    for j in 0..nn {
                        want[i * nn + j] += av * bm[kk * nn + j];
                    }
                }
            }
            let tc = timer::now_us() - t0;
            let e = rel_l2(&cm, &want);
            o.push_str(&format!("  GEMM 256x256x256: {} (rel L2 {e:.1e}); GPU {tk} us ({:.1} GFLOPS incl. launch), CPU (1 core) {tc} us\n", if e < 1e-5 { "PASS" } else { "FAIL" }, 2.0 * 16_777_216.0 / tk.max(1) as f64 / 1e3));
            for x in [da, db, dc] {
                r.free(x);
            }
            if e >= 1e-5 {
                return Err(o);
            }
            // 3. copy bandwidth: 32 MB into VRAM and back
            let big: Vec<u8> = (0..32usize << 20).map(|i| (i ^ (i >> 11)) as u8).collect();
            let bv = r.alloc(big.len()).ok_or("alloc")?;
            let t0 = timer::now_us();
            r.write(&bv, 0, &big)?;
            r.sync_all()?;
            let t1 = timer::now_us();
            let mut back = vec![0u8; big.len()];
            r.read(&bv, 0, &mut back)?;
            let t2 = timer::now_us();
            r.free(bv);
            let okc = back == big;
            o.push_str(&format!("  32 MB to VRAM and back: {}; up {:.0} MB/s, down {:.0} MB/s (memcpy + GPU copy)\n", if okc { "PASS" } else { "FAIL" }, 33.5e6 / (t1 - t0).max(1) as f64, 33.5e6 / (t2 - t1).max(1) as f64));
            if !okc {
                return Err(o);
            }
            Ok(o)
        });
        match r {
            Ok(o) => s.push_str(&o),
            Err(e) => {
                pass = false;
                s.push_str(&e);
                s.push('\n');
            },
        }
        // 4. ling-sd's layers through ling_sd::gpu, against its own CPU path
        if pass {
            s.push_str(&sd_layers());
        }
        s.push_str(&status());
        let _ = nvgsp::save_report("selftest-report.txt", s.as_bytes());
        s
    }

    fn sd_layers() -> String {
        use ling_sd::act::Act;
        use ling_sd::ops::{Aff, Conv, Eng, In, Lin, Wts, W16, W32};
        let mut s = String::new();
        // ling-sd's CPU path on every core (as LingDiffusion runs it), for the comparison
        crate::drivers::diffusion::hooks();
        let own = ling_sd::gpu::device_name().is_empty();
        if own && !ling_sd::gpu::set_device(Box::new(NvDev)) {
            return format!("  ling-sd kernels: {}\n", ling_sd::gpu::error().unwrap_or_default());
        }
        let mut g = Lcg(0xD1FF);
        let mut halves = |n: usize, sc: f32| -> Vec<u16> { (0..n).map(|_| ling_sd::f16::from_f32(g.f() * sc)).collect() };
        let (k, n, t) = (640usize, 640usize, 1024usize);
        let mut lw = halves(n.div_ceil(16) * k * 16, 0.04);
        let mut cw = halves(9 * n.div_ceil(16) * k * 16, 0.013);
        let mut g2 = Lcg(0xACE);
        let mut act = |h: usize, w: usize, c: usize| {
            let mut a = Act::new(h, w, c);
            for p in a.pieces_mut() {
                for v in p.iter_mut() {
                    *v = g2.f();
                }
            }
            a
        };
        let x = act(32, 32, k);
        let q = act(1, t, n);
        let kk = act(1, t, n);
        let vv = act(1, t, n);
        let lin = Lin { k, n, npan: n.div_ceil(16), w: Wts { h: W16 { ptr: lw.as_mut_ptr(), len: lw.len() }, f: W32::NONE }, bias: Some(vec![0.1; n.div_ceil(16) * 16]) };
        let conv = Conv { cin: k, n, npan: n.div_ceil(16), w: Wts { h: W16 { ptr: cw.as_mut_ptr(), len: cw.len() }, f: W32::NONE }, bias: vec![0.05; n.div_ceil(16) * 16] };
        let aff = Aff { sc: vec![1.1; k], sh: vec![-0.1; k] };
        let run = |gpu: bool| -> (Vec<Vec<f32>>, u64) {
            ling_sd::gpu::set_enabled(gpu);
            let mut e = Eng::new();
            let t0 = timer::now_us();
            let a = e.linear(&lin, &x, None);
            let b = e.conv3(&conv, In { x: &x, up: false, aff: Some(&aff), silu: true }, 1, None, None);
            let c = e.attention(&q, &kk, &vv, 8, false);
            let out = vec![a.to_vec(), b.to_vec(), c.to_vec()];
            (out, timer::now_us() - t0)
        };
        let (gpu, tg) = run(true);
        let err = ling_sd::gpu::error();
        let (cpu, tc) = run(false);
        ling_sd::gpu::set_enabled(true);
        let names = ["linear 1024x640->640", "conv 3x3 32x32 640->640 (GN+SiLU folded)", "attention 1024x1024, 8 heads"];
        let mut all = err.is_none();
        for i in 0..3 {
            let e = rel_l2(&gpu[i], &cpu[i]);
            all &= e < 1e-5;
            s.push_str(&format!("  ling-sd {}: {} (rel L2 {e:.1e})\n", names[i], if e < 1e-5 { "PASS" } else { "FAIL" }));
        }
        s.push_str(&format!("  ling-sd layers: GPU {} ms (first use: includes the weight upload), CPU {} ms (cores lent to ling-sd: {}){}\n", tg / 1000, tc / 1000, ling_sd::kern::cores(), err.map(|e| format!("; GPU error: {e}")).unwrap_or_default()));
        s.push_str(if all { "selftest: PASS\n" } else { "selftest: FAIL\n" });
        if own {
            ling_sd::gpu::clear_device();
        }
        drop((lw, cw));
        s
    }

    /// `gpu selftest`, `gpu rt ...`, `gpu auto ...` (from nvgpu::command).
    pub fn command(arg: &str) -> String {
        let mut it = arg.split_whitespace();
        match (it.next(), it.next(), it.next()) {
            (Some("selftest"), ..) => selftest(),
            (Some("rt"), Some("up"), _) => match ensure_up() {
                Ok(s) => s,
                Err(e) => e,
            },
            (Some("rt"), Some("pages"), Some(v)) => {
                let p = if v == "4k" { Pages::Small4K } else { Pages::Huge2M };
                let ok = save_settings(settings().0, p);
                format!("gpu rt: {} pages from the next bring-up{}\n", if p == Pages::Huge2M { "2 MiB" } else { "4 KiB" }, if ok { "" } else { " (could not save /gpu)" })
            },
            (Some("rt"), ..) => status(),
            (Some("auto"), Some(v), _) => {
                let a = match v {
                    "on" => Auto::OnDemand,
                    "boot" => Auto::Boot,
                    _ => Auto::Off,
                };
                let ok = save_settings(a, settings().1);
                format!(
                    "gpu auto: {}{}\n",
                    match a { Auto::Off => "off (apps use the GPU only after `gpu rt up`)", Auto::OnDemand => "on: the GPU starts the first time an app wants it (LingDiffusion)", Auto::Boot => "boot: the GPU starts with the desktop" },
                    if ok { "" } else { " -- could not save /gpu" }
                )
            },
            (Some("auto"), None, _) => status(),
            _ => String::from("usage: gpu selftest | gpu rt [status|up|pages 2m|4k] | gpu auto [on|boot|off]\n"),
        }
    }
}
