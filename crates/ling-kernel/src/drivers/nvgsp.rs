//! NVIDIA GSP compute driver, stage 3 (x86-64, GA10x): boot GSP-RM 535.113.01 -- NVIDIA's
//! resource manager running on the card's own RISC-V "GSP" core -- after stage 2 (FWSEC-FRTS)
//! has carved out WPR2. Every later stage (memory, channels, compute) talks to the GPU through
//! GSP-RM's RPC queues, so this is the step that turns the card from "registers" into "a driver".
//!
//! Ported from nouveau (Linux v6.8, MIT licence, drivers/gpu/drm/nouveau/nvkm) and the
//! NVIDIA open-gpu-kernel-modules 535.113.01 headers nouveau carries (MIT):
//!  - subdev/gsp/r535.c: r535_gsp_oneinit (FB layout, radix3, libos/rmargs, WPR meta),
//!    r535_gsp_init / r535_gsp_booter_load, r535_gsp_shared_init, r535_gsp_cmdq_push,
//!    r535_gsp_msgq_wait / _msg_recv, r535_gsp_rpc_get / _push, r535_gsp_rpc_set_system_info,
//!    r535_gsp_rpc_set_registry, r535_gsp_rpc_get_gsp_static_info,
//!    r535_gsp_msg_run_cpu_sequencer, nvkm_gsp_radix3_sg, r535_gsp_elf_section;
//!  - subdev/gsp/ga102.c: ga102_gsp_booter_ctor (booter header v2 + signature), ga102_gsp_reset,
//!    the ga102_gsp_r535_113_01 heap sizes and ".fwsignature_ga10x";
//!  - falcon/ga100.c ga100_flcn_fw_signature (which booter signature), falcon/ga102.c
//!    (DMA load + BROM boot), falcon/gm200.c (disable / enable / fw_boot), engine/sec2/ga102.c
//!    (SEC2 at 0x840000, reset_pmc -- a no-op once GSP-RM owns the GPU: nouveau's mc is absent);
//!  - include/nvrm/535.113.01: GspFwWprMeta, LibosMemoryRegionInitArgument,
//!    GSP_ARGUMENTS_CACHED, msgqTxHeader/RxHeader, RM_RISCV_UCODE_DESC, GspSystemInfo,
//!    PACKED_REGISTRY_TABLE, GspStaticConfigInfo, rpc_run_cpu_sequencer_v17_00. Struct offsets
//!    below were taken from a C build of those very headers (gcc offsetof), not counted by hand.
//!
//! Like stage 2 the file has two halves: a pure top half (firmware files + register values in,
//! a plan with exact layouts and byte images out; unit-tested on the host against the real
//! linux-firmware files) and a kernel-only bottom half (`hw`) that reads the card, allocates the
//! DMA buffers and runs the sequence.
//!
//! Commands: `gpu gsp status` (reads only), `gpu gsp plan` (reads only, never writes a GPU
//! register), `gpu gsp run yes` (needs WPR2 from `gpu fwsec run yes` this power cycle),
//! `gpu gsp static` (one more GET_GSP_STATIC_INFO round trip once GSP-RM is up).

use super::nvfwsec;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

// ---- firmware --------------------------------------------------------------------------------

pub const FW_VERSION: &str = "535.113.01";
/// linux-firmware nvidia/ga102/gsp/<name>-535.113.01.bin (GA102..GA107 share them).
pub const FW_NAMES: [&str; 4] = ["gsp", "booter_load", "booter_unload", "bootloader"];
/// SHA-256 of the linux-firmware files (as downloaded from git.kernel.org linux-firmware.git).
pub const FW_SHA256: [(&str, &str, u64); 4] = [
    ("gsp", "e30231ec0d317021770e16c81ae2c0553f728d0344248827582f78132c9447d4", 38_061_600),
    ("booter_load", "3ab46bf4c70d72e8fc89d98e6bdc9b83a61954a586629d26b8b5653a620237e0", 59_768),
    ("booter_unload", "09240c83595856a0fe70d2ab3ec7325455cd8adfc48ec7b47f6fced1e5431beb", 39_544),
    ("bootloader", "076d2a0675131ad8a8de215c611ce4271289adcc03e2cf39995f9b29079e2136", 20_588),
];
/// GA10x section names in gsp-535.113.01.bin (ga102_gsp_r535_113_01.sig_section).
pub const SEC_IMAGE: &str = ".fwimage";
pub const SEC_SIG: &str = ".fwsignature_ga10x";
pub const SEC_VERSION: &str = ".fwversion";

// ---- registers -------------------------------------------------------------------------------

/// SEC2 falcon (ga102_sec2_new: "TOP info wasn't updated ... we override it here").
pub const SEC2: u32 = 0x0084_0000;
pub const SEC2_2: u32 = SEC2 + 0x1000;
/// Falcon "OS" register: GSP-RM's app version goes here after the booter (r535_gsp_booter_load).
pub const F_OS: u32 = 0x080;
/// Falcon interrupt status (r535_gsp_intr).
pub const F_IRQSTAT: u32 = 0x008;
/// GSP queue head 0: written (any value) to tell GSP-RM the command queue moved (cmdq_push).
pub const F_QUEUE_HEAD0: u32 = 0xC00;
/// CPUCTL alias (nvkm_falcon_v1_start / sequencer CORE_START when CPUCTL bit 6 is set).
pub const F_CPUCTL_ALIAS: u32 = 0x130;
/// ga102_gsp_reset: `nvkm_falcon_mask(falcon, 0x1668, 0x111, 0x111)` = BCR_CTRL, RISC-V core.
pub const R_BCR_RISCV: u32 = 0x111;
/// Booter fuse version registers (ga100_flcn_fw_signature), one per ucode id, by engine.
pub const REG_FUSE_SEC2_UCODE1: u32 = 0x0082_4140; // engine_id bit 0 (SEC2)
pub const REG_FUSE_PMU_UCODE1: u32 = 0x0082_4100; // engine_id bit 2
pub const REG_FUSE_GSP_UCODE1: u32 = 0x0082_41C0; // engine_id bit 10
/// Sequencer CORE_RESUME waits for this (r535_gsp_msg_run_cpu_sequencer).
pub const REG_SEC2_RESUME_DONE: u32 = 0x0011_80F8;
/// TU102+ BAR1 / BAR2 instance block registers (bar/tu102.c) -- read-only, for the report.
pub const REG_BAR1_BLOCK: u32 = 0x00B8_0F40; // nouveau tu102_bar_bar1_init
pub const REG_BAR2_BLOCK: u32 = 0x00B8_0F48; // nouveau tu102_bar_bar2_init

// ---- RPC numbers (rpc_global_enums.h) --------------------------------------------------------

pub const FN_FREE: u32 = 10;
pub const FN_UPDATE_BAR_PDE: u32 = 70;
pub const FN_GSP_RM_CONTROL: u32 = 76;
pub const FN_GSP_RM_ALLOC: u32 = 103;
pub const FN_GET_GSP_STATIC_INFO: u32 = 65;
pub const FN_CONTINUATION_RECORD: u32 = 71;
pub const FN_GSP_SET_SYSTEM_INFO: u32 = 72;
pub const FN_SET_REGISTRY: u32 = 73;
pub const EV_GSP_INIT_DONE: u32 = 0x1001;
pub const EV_RUN_CPU_SEQUENCER: u32 = 0x1002;
pub const EV_POST_EVENT: u32 = 0x1003;
pub const EV_RC_TRIGGERED: u32 = 0x1004;
pub const EV_MMU_FAULT_QUEUED: u32 = 0x1005;
pub const EV_OS_ERROR_LOG: u32 = 0x1006;
pub const EV_UCODE_LIBOS_PRINT: u32 = 0x100C;
pub const EV_PERF_BRIDGELESS_INFO_UPDATE: u32 = 0x100F;
pub const EV_GSP_SEND_USER_SHARED_DATA: u32 = 0x101B;
pub const EV_GSP_LOCKDOWN_NOTICE: u32 = 0x101D;

pub fn rpc_name(f: u32) -> &'static str {
    match f {
        FN_FREE => "FREE",
        FN_UPDATE_BAR_PDE => "UPDATE_BAR_PDE",
        FN_GSP_RM_CONTROL => "GSP_RM_CONTROL",
        FN_GSP_RM_ALLOC => "GSP_RM_ALLOC",
        FN_GET_GSP_STATIC_INFO => "GET_GSP_STATIC_INFO",
        FN_CONTINUATION_RECORD => "CONTINUATION_RECORD",
        FN_GSP_SET_SYSTEM_INFO => "GSP_SET_SYSTEM_INFO",
        FN_SET_REGISTRY => "SET_REGISTRY",
        EV_GSP_INIT_DONE => "GSP_INIT_DONE",
        EV_RUN_CPU_SEQUENCER => "GSP_RUN_CPU_SEQUENCER",
        EV_POST_EVENT => "POST_EVENT",
        EV_RC_TRIGGERED => "RC_TRIGGERED",
        EV_MMU_FAULT_QUEUED => "MMU_FAULT_QUEUED",
        EV_OS_ERROR_LOG => "OS_ERROR_LOG",
        EV_UCODE_LIBOS_PRINT => "UCODE_LIBOS_PRINT",
        EV_PERF_BRIDGELESS_INFO_UPDATE => "PERF_BRIDGELESS_INFO_UPDATE",
        EV_GSP_SEND_USER_SHARED_DATA => "GSP_SEND_USER_SHARED_DATA",
        EV_GSP_LOCKDOWN_NOTICE => "GSP_LOCKDOWN_NOTICE",
        _ => "?",
    }
}

// ---- little helpers --------------------------------------------------------------------------

fn le16(b: &[u8], o: usize) -> Result<u16, String> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| format!("offset {o:#x} is past the end ({} bytes)", b.len()))
}
fn le32(b: &[u8], o: usize) -> Result<u32, String> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| format!("offset {o:#x} is past the end ({} bytes)", b.len()))
}
fn le64(b: &[u8], o: usize) -> Result<u64, String> {
    Ok(le32(b, o)? as u64 | (le32(b, o + 4)? as u64) << 32)
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
pub fn align_up(x: u64, a: u64) -> u64 {
    (x + a - 1) & !(a - 1)
}
pub fn align_down(x: u64, a: u64) -> u64 {
    x & !(a - 1)
}
/// Buddy order (2^order 4 KiB frames) that holds `bytes`.
pub fn order_for(bytes: usize) -> usize {
    let mut o = 0;
    while (4096usize << o) < bytes {
        o += 1;
    }
    o
}
fn cstr(b: &[u8]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    b[..n].iter().map(|&c| if (0x20..0x7F).contains(&c) { c as char } else { '.' }).collect()
}

// ---- nvfw_bin_hdr + booter (ga102_gsp_booter_ctor) -------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BinHdr {
    pub magic: u32,
    pub version: u32,
    pub size: u32,
    pub header_offset: u32,
    pub data_offset: u32,
    pub data_size: u32,
}

/// struct nvfw_bin_hdr: NVIDIA's firmware container (magic 0x10de).
pub fn bin_hdr(b: &[u8]) -> Result<BinHdr, String> {
    let h = BinHdr { magic: le32(b, 0)?, version: le32(b, 4)?, size: le32(b, 8)?, header_offset: le32(b, 12)?, data_offset: le32(b, 16)?, data_size: le32(b, 20)? };
    if h.magic != 0x10DE {
        return Err(format!("bin header magic {:#x}, expected 0x10de", h.magic));
    }
    if h.data_offset as usize + h.data_size as usize > b.len() {
        return Err(format!("data {:#x}+{:#x} runs past the file ({} bytes)", h.data_offset, h.data_size, b.len()));
    }
    Ok(h)
}

/// A booter (load or unload) as ga102_gsp_booter_ctor sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Booter {
    pub hdr: BinHdr,
    // nvfw_hs_header_v2
    pub sig_prod_offset: u32,
    pub sig_prod_size: u32,
    pub meta_data_offset: u32,
    pub header_offset: u32,
    /// *(patch_loc): where in the image the chosen signature goes.
    pub loc: u32,
    /// *(patch_sig): added to sig_prod_offset.
    pub sig: u32,
    /// *(num_sig).
    pub sig_count: u32,
    pub sig_size: u32,
    // meta: fuse version, engine id mask, ucode id
    pub fuse_ver: u32,
    pub engine_id: u32,
    pub ucode_id: u32,
    // nvfw_hs_load_header_v2
    pub os_code_offset: u32,
    pub os_code_size: u32,
    pub os_data_offset: u32,
    pub os_data_size: u32,
    pub num_apps: u32,
    pub app0_offset: u32,
    pub app0_size: u32,
}

impl Booter {
    /// fw->imem_base_img / imem_size (IMEM gets app 0 at IMEM 0).
    pub fn imem_src(&self) -> u32 {
        self.app0_offset
    }
    pub fn imem_size(&self) -> u32 {
        self.app0_size
    }
    pub fn dmem_src(&self) -> u32 {
        self.os_data_offset
    }
    pub fn dmem_size(&self) -> u32 {
        self.os_data_size
    }
    /// fw->dmem_sign: the signature's offset inside DMEM (BROM PARAADDR0).
    pub fn dmem_sign(&self) -> u32 {
        self.loc - self.os_data_offset
    }
    /// fw->boot_addr = app[0].offset (BOOTVEC).
    pub fn boot_addr(&self) -> u32 {
        self.app0_offset
    }
}

pub fn parse_booter(b: &[u8]) -> Result<Booter, String> {
    let hdr = bin_hdr(b)?;
    let h = hdr.header_offset as usize;
    let sig_prod_offset = le32(b, h)?;
    let sig_prod_size = le32(b, h + 4)?;
    let patch_loc = le32(b, h + 8)? as usize;
    let patch_sig = le32(b, h + 12)? as usize;
    let meta_data_offset = le32(b, h + 16)?;
    let num_sig = le32(b, h + 24)? as usize;
    let header_offset = le32(b, h + 28)?;
    let loc = le32(b, patch_loc)?;
    let sig = le32(b, patch_sig)?;
    let sig_count = le32(b, num_sig)?;
    if sig_count == 0 || sig_count > 16 || sig_prod_size % sig_count != 0 {
        return Err(format!("booter: {sig_count} signatures in {sig_prod_size:#x} bytes"));
    }
    let m = meta_data_offset as usize;
    let l = header_offset as usize;
    let bt = Booter {
        hdr,
        sig_prod_offset,
        sig_prod_size,
        meta_data_offset,
        header_offset,
        loc,
        sig,
        sig_count,
        sig_size: sig_prod_size / sig_count,
        fuse_ver: le32(b, m)?,
        engine_id: le32(b, m + 4)?,
        ucode_id: le32(b, m + 8)?,
        os_code_offset: le32(b, l)?,
        os_code_size: le32(b, l + 4)?,
        os_data_offset: le32(b, l + 8)?,
        os_data_size: le32(b, l + 12)?,
        num_apps: le32(b, l + 16)?,
        app0_offset: le32(b, l + 20)?,
        app0_size: le32(b, l + 24)?,
    };
    if bt.num_apps == 0 {
        return Err(String::from("booter: no apps in the load header"));
    }
    let ds = hdr.data_size;
    for (what, off, len) in [("IMEM (app 0)", bt.app0_offset, bt.app0_size), ("DMEM (os data)", bt.os_data_offset, bt.os_data_size)] {
        if len == 0 || len % 256 != 0 || off % 256 != 0 {
            return Err(format!("booter: {what} {off:#x}+{len:#x} is not in 256-byte blocks (the falcon DMA moves 256 bytes)"));
        }
        if off as u64 + len as u64 > ds as u64 {
            return Err(format!("booter: {what} {off:#x}+{len:#x} runs past the image ({ds:#x})"));
        }
    }
    if bt.loc < bt.os_data_offset || bt.loc + bt.sig_size > bt.os_data_offset + bt.os_data_size {
        return Err(format!("booter: signature patch at {:#x} ({} bytes) is not inside DMEM {:#x}+{:#x}", bt.loc, bt.sig_size, bt.os_data_offset, bt.os_data_size));
    }
    let s0 = (bt.sig_prod_offset + bt.sig) as usize;
    if s0 + bt.sig_prod_size as usize > b.len() {
        return Err(String::from("booter: signatures run past the file"));
    }
    if bt.ucode_id == 0 {
        return Err(String::from("booter: ucode id 0"));
    }
    Ok(bt)
}

/// ga100_flcn_fw_signature: which fuse register counts this ucode's revocations.
pub fn booter_fuse_register(engine_id: u32, ucode_id: u32) -> Result<u32, String> {
    if ucode_id == 0 {
        return Err(String::from("ucode id 0"));
    }
    let base = if engine_id & 0x1 != 0 {
        REG_FUSE_SEC2_UCODE1
    } else if engine_id & 0x4 != 0 {
        REG_FUSE_PMU_UCODE1
    } else if engine_id & 0x400 != 0 {
        REG_FUSE_GSP_UCODE1
    } else {
        return Err(format!("engine id mask {engine_id:#x} has no SEC2/PMU/GSP bit"));
    };
    Ok(base + (ucode_id - 1) * 4)
}

fn fls(x: u32) -> u32 {
    32 - x.leading_zeros()
}

/// ga100_flcn_fw_signature: fuse register non-zero -> index fuse_ver - fls(reg) (an error if the
/// fuses are newer than the image); zero -> the last signature.
pub fn booter_sig_index(fuse_reg: u32, fuse_ver: u32, sig_nr: u32) -> Result<usize, String> {
    if fuse_reg & 0xFFF0_0000 == 0xBAD0_0000 {
        return Err(format!("fuse register reads {fuse_reg:#010x}: a PRI error, not a fuse count"));
    }
    let idx = if fuse_reg != 0 {
        let f = fls(fuse_reg);
        if fuse_ver < f {
            return Err(format!("the booter's fuse version {fuse_ver} is older than the card's fuses (fls({fuse_reg:#x}) = {f}): the card revoked this booter"));
        }
        fuse_ver - f
    } else {
        sig_nr - 1
    };
    if idx >= sig_nr {
        return Err(format!("signature index {idx} but the booter has {sig_nr}"));
    }
    Ok(idx as usize)
}

/// The image the falcon DMA reads: the data section with signature `idx` patched in at `loc`
/// (nvkm_falcon_fw_patch).
pub fn booter_image(b: &[u8], bt: &Booter, idx: usize) -> Result<Vec<u8>, String> {
    let d = bt.hdr.data_offset as usize;
    let mut img = b.get(d..d + bt.hdr.data_size as usize).ok_or("booter data past the file")?.to_vec();
    let s = (bt.sig_prod_offset + bt.sig) as usize + idx * bt.sig_size as usize;
    let sig = b.get(s..s + bt.sig_size as usize).ok_or("booter signature past the file")?;
    let at = bt.loc as usize;
    img.get_mut(at..at + sig.len()).ok_or("signature patch past the image")?.copy_from_slice(sig);
    Ok(img)
}

// ---- bootloader (RM_RISCV_UCODE_DESC, r535_gsp_rm_boot_ctor) --------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RiscvBl {
    pub hdr: BinHdr,
    pub version: u32,
    pub app_version: u32,
    pub manifest_offset: u32,
    pub manifest_size: u32,
    pub monitor_data_offset: u32,
    pub monitor_data_size: u32,
    pub monitor_code_offset: u32,
    pub monitor_code_size: u32,
    pub fb_reserved_size: u32,
}

pub fn parse_bootloader(b: &[u8]) -> Result<RiscvBl, String> {
    let hdr = bin_hdr(b)?;
    let h = hdr.header_offset as usize;
    if h + 84 > b.len() {
        return Err(String::from("bootloader: RM_RISCV_UCODE_DESC past the file"));
    }
    let r = RiscvBl {
        hdr,
        version: le32(b, h)?,
        app_version: le32(b, h + 28)?,
        manifest_offset: le32(b, h + 32)?,
        manifest_size: le32(b, h + 36)?,
        monitor_data_offset: le32(b, h + 40)?,
        monitor_data_size: le32(b, h + 44)?,
        monitor_code_offset: le32(b, h + 48)?,
        monitor_code_size: le32(b, h + 52)?,
        fb_reserved_size: le32(b, h + 76)?,
    };
    for (what, off, len) in [("manifest", r.manifest_offset, r.manifest_size), ("monitor data", r.monitor_data_offset, r.monitor_data_size), ("monitor code", r.monitor_code_offset, r.monitor_code_size)] {
        if off as u64 + len as u64 > hdr.data_size as u64 {
            return Err(format!("bootloader: {what} {off:#x}+{len:#x} past the data ({:#x})", hdr.data_size));
        }
    }
    Ok(r)
}

// ---- the GSP-RM ELF container (r535_gsp_elf_section) ------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub name: String,
    pub offset: u64,
    pub size: u64,
}

/// Section table of an ELF64 little-endian file, read through `read(offset, buf)` so the 38 MB
/// file never has to be in memory at once.
pub fn elf_sections(read: &mut dyn FnMut(u64, &mut [u8]) -> bool, file_len: u64) -> Result<Vec<Section>, String> {
    let mut eh = [0u8; 64];
    if !read(0, &mut eh) {
        return Err(String::from("could not read the ELF header"));
    }
    if &eh[0..4] != b"\x7fELF" || eh[4] != 2 || eh[5] != 1 {
        return Err(format!("not a little-endian ELF64 file (starts {:02x?})", &eh[..6]));
    }
    let shoff = le64(&eh, 0x28)?;
    let shentsize = le16(&eh, 0x3A)? as u64;
    let shnum = le16(&eh, 0x3C)? as u64;
    let shstrndx = le16(&eh, 0x3E)? as u64;
    if shentsize != 64 || shnum == 0 || shnum > 256 || shstrndx >= shnum || shoff + shnum * 64 > file_len {
        return Err(format!("ELF section table looks wrong (off {shoff:#x}, {shnum} x {shentsize}, strings {shstrndx})"));
    }
    let mut sh = vec![0u8; (shnum * 64) as usize];
    if !read(shoff, &mut sh) {
        return Err(String::from("could not read the ELF section table"));
    }
    let so = le64(&sh, (shstrndx * 64 + 0x18) as usize)?;
    let ss = le64(&sh, (shstrndx * 64 + 0x20) as usize)?;
    if ss > 0x1_0000 || so + ss > file_len {
        return Err(format!("ELF section names {so:#x}+{ss:#x} look wrong"));
    }
    let mut names = vec![0u8; ss as usize];
    if !read(so, &mut names) {
        return Err(String::from("could not read the ELF section names"));
    }
    let mut out = Vec::new();
    for i in 0..shnum as usize {
        let e = &sh[i * 64..i * 64 + 64];
        let n = le32(e, 0)? as usize;
        let offset = le64(e, 0x18)?;
        let size = le64(e, 0x20)?;
        let name = names.get(n..).map(cstr).unwrap_or_default();
        if le32(e, 4)? != 8 && offset + size > file_len {
            return Err(format!("ELF section {name} {offset:#x}+{size:#x} runs past the file"));
        }
        out.push(Section { name, offset, size });
    }
    Ok(out)
}

pub fn find_section<'a>(s: &'a [Section], name: &str) -> Result<&'a Section, String> {
    s.iter().find(|x| x.name == name).ok_or_else(|| format!("section '{name}' not found"))
}

// ---- FB layout (r535_gsp_oneinit "Calculate FB layout", ga102 heap sizes) -------------------

/// ga102_gsp_r535_113_01.wpr_heap
pub const HEAP_OS_CARVEOUT: u64 = 20 << 20;
pub const HEAP_BASE: u64 = 8 << 20;
pub const HEAP_MIN: u64 = 84 << 20;
/// gsp_fw_heap.h
pub const HEAP_PER_GB_FB: u64 = 96 << 10;
pub const HEAP_CLIENT_ALLOC: u64 = (48 << 10) * 2048;
/// sizeof(GspFwWprMeta)
pub const WPR_META_SIZE: u64 = 256;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WprLayout {
    pub fb_size: u64,
    pub vga_addr: u64,
    pub vga_size: u64,
    pub frts_addr: u64,
    pub frts_size: u64,
    pub boot_addr: u64,
    pub boot_size: u64,
    pub elf_addr: u64,
    pub elf_size: u64,
    pub heap_addr: u64,
    pub heap_size: u64,
    pub wpr2_addr: u64,
    pub wpr2_size: u64,
    /// gsp->fb.heap: the 1 MiB non-WPR heap just below WPR2.
    pub nonwpr_addr: u64,
    pub nonwpr_size: u64,
    /// meta->gspFwWprEnd = ALIGN_DOWN(vga_workspace, 128 KiB).
    pub wpr_end: u64,
}

pub fn wpr_layout(fb_size: u64, vga_reg: u32, boot_size: u64, elf_size: u64) -> Result<WprLayout, String> {
    let f = nvfwsec::layout(fb_size, vga_reg)?;
    let boot_addr = align_down(f.frts_addr - boot_size, 0x1000);
    let elf_addr = align_down(boot_addr - elf_size, 0x1_0000);
    let fb_gb = fb_size.div_ceil(1 << 30);
    let mut heap_size = HEAP_OS_CARVEOUT + HEAP_BASE + align_up(HEAP_PER_GB_FB * fb_gb, 1 << 20) + align_up(HEAP_CLIENT_ALLOC, 1 << 20);
    heap_size = heap_size.max(HEAP_MIN);
    let heap_addr = align_down(elf_addr - heap_size, 0x10_0000);
    let heap_size = align_down(elf_addr - heap_addr, 0x10_0000);
    let wpr2_addr = align_down(heap_addr - WPR_META_SIZE, 0x10_0000);
    let wpr2_size = f.frts_addr + f.frts_size - wpr2_addr;
    let nonwpr_size = 0x10_0000;
    let nonwpr_addr = wpr2_addr - nonwpr_size;
    Ok(WprLayout {
        fb_size,
        vga_addr: f.vga_addr,
        vga_size: f.vga_size,
        frts_addr: f.frts_addr,
        frts_size: f.frts_size,
        boot_addr,
        boot_size,
        elf_addr,
        elf_size,
        heap_addr,
        heap_size,
        wpr2_addr,
        wpr2_size,
        nonwpr_addr,
        nonwpr_size,
        wpr_end: align_down(f.vga_addr, 0x2_0000),
    })
}

/// The sysmem addresses GspFwWprMeta points at.
#[derive(Clone, Copy, Debug, Default)]
pub struct MetaAddrs {
    pub radix3_l0: u64,
    pub bootloader: u64,
    pub signature: u64,
    pub signature_size: u64,
}

pub const WPR_META_MAGIC: u64 = 0xdc3a_ae21_371a_60b3;
pub const WPR_META_REVISION: u64 = 1;

/// r535_gsp_wpr_meta_init: GspFwWprMeta, 256 bytes.
pub fn wpr_meta(l: &WprLayout, bl: &RiscvBl, a: &MetaAddrs) -> [u8; 256] {
    let mut m = [0u8; 256];
    let fields: [(usize, u64); 25] = [
        (0, WPR_META_MAGIC),
        (8, WPR_META_REVISION),
        (16, a.radix3_l0),               // sysmemAddrOfRadix3Elf
        (24, l.elf_size),                // sizeOfRadix3Elf
        (32, a.bootloader),              // sysmemAddrOfBootloader
        (40, bl.hdr.data_size as u64),   // sizeOfBootloader
        (48, bl.monitor_code_offset as u64), // bootloaderCodeOffset
        (56, bl.monitor_data_offset as u64), // bootloaderDataOffset
        (64, bl.manifest_offset as u64), // bootloaderManifestOffset
        (72, a.signature),               // sysmemAddrOfSignature
        (80, a.signature_size),          // sizeOfSignature
        (88, l.nonwpr_addr),             // gspFwRsvdStart
        (96, l.nonwpr_addr),             // nonWprHeapOffset
        (104, l.nonwpr_size),            // nonWprHeapSize
        (112, l.wpr2_addr),              // gspFwWprStart
        (120, l.heap_addr),              // gspFwHeapOffset
        (128, l.heap_size),              // gspFwHeapSize
        (136, l.elf_addr),               // gspFwOffset
        (144, l.boot_addr),              // bootBinOffset
        (152, l.frts_addr),              // frtsOffset
        (160, l.frts_size),              // frtsSize
        (168, l.wpr_end),                // gspFwWprEnd
        (176, l.fb_size),                // fbSize
        (184, l.vga_addr),               // vgaWorkspaceOffset
        (192, l.vga_size),               // vgaWorkspaceSize
    ];
    for (o, v) in fields {
        put64(&mut m, o, v);
    }
    // bootCount (200), partitionRpc* (208..240), verified (248): 0
    m
}

pub const WPR_META_FIELDS: [&str; 25] = [
    "magic",
    "revision",
    "sysmemAddrOfRadix3Elf",
    "sizeOfRadix3Elf",
    "sysmemAddrOfBootloader",
    "sizeOfBootloader",
    "bootloaderCodeOffset",
    "bootloaderDataOffset",
    "bootloaderManifestOffset",
    "sysmemAddrOfSignature",
    "sizeOfSignature",
    "gspFwRsvdStart",
    "nonWprHeapOffset",
    "nonWprHeapSize",
    "gspFwWprStart",
    "gspFwHeapOffset",
    "gspFwHeapSize",
    "gspFwOffset",
    "bootBinOffset",
    "frtsOffset",
    "frtsSize",
    "gspFwWprEnd",
    "fbSize",
    "vgaWorkspaceOffset",
    "vgaWorkspaceSize",
];

// ---- radix3 (nvkm_gsp_radix3_sg) ------------------------------------------------------------

/// Bytes of the three radix3 levels [L0, L1, L2] for an image of `len` bytes (each level a
/// physically contiguous, page-aligned buffer).
pub fn radix3_sizes(len: u64) -> [u64; 3] {
    let l2 = align_up((len / 4096) * 8, 4096);
    let l1 = align_up((l2 / 4096) * 8, 4096);
    let l0 = align_up((l1 / 4096) * 8, 4096);
    [l0, l1, l2]
}

/// The three levels as u64 arrays (zero-padded to their buffer sizes): L2 lists every 4 KiB page
/// of the image (`pages`), L1 every page of L2, L0 every page of L1. Meta points at L0.
pub fn radix3_tables(pages: &[u64], l1_addr: u64, l2_addr: u64) -> [Vec<u64>; 3] {
    let sizes = radix3_sizes(pages.len() as u64 * 4096);
    let mut l2 = vec![0u64; (sizes[2] / 8) as usize];
    l2[..pages.len()].copy_from_slice(pages);
    let mut l1 = vec![0u64; (sizes[1] / 8) as usize];
    for j in 0..(sizes[2] / 4096) as usize {
        l1[j] = l2_addr + 4096 * j as u64;
    }
    let mut l0 = vec![0u64; (sizes[0] / 8) as usize];
    for j in 0..(sizes[1] / 4096) as usize {
        l0[j] = l1_addr + 4096 * j as u64;
    }
    [l0, l1, l2]
}

// ---- libos + rmargs + shared queues ---------------------------------------------------------

/// r535_gsp_libos_id8: up to 8 characters, big-endian packed.
pub fn libos_id8(name: &str) -> u64 {
    name.bytes().take(8).fold(0u64, |id, c| (id << 8) | c as u64)
}

pub const LIBOS_KIND_CONTIGUOUS: u8 = 1;
pub const LIBOS_LOC_SYSMEM: u8 = 1;
/// Each libos log buffer is 64 KiB (r535_gsp_libos_init).
pub const LOG_SIZE: usize = 0x1_0000;
pub const LOG_NAMES: [&str; 3] = ["LOGINIT", "LOGINTR", "LOGRM"];

/// The libos argument page: LibosMemoryRegionInitArgument { id8, pa, size, kind, loc } x n (32 bytes each).
pub fn libos_args(regions: &[(&str, u64, u64)]) -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    for (i, (name, pa, size)) in regions.iter().enumerate() {
        let o = i * 32;
        put64(&mut b, o, libos_id8(name));
        put64(&mut b, o + 8, *pa);
        put64(&mut b, o + 16, *size);
        b[o + 24] = LIBOS_KIND_CONTIGUOUS;
        b[o + 25] = LIBOS_LOC_SYSMEM;
    }
    b
}

/// create_pte_array into a log buffer: page addresses from offset 8 (offset 0 is the put pointer).
pub fn log_ptes(buf: &mut [u8], phys: u64) {
    let n = buf.len() / 4096;
    for i in 0..n {
        put64(buf, 8 + i * 8, phys + (i as u64) * 4096);
    }
}

pub const QUEUE_SIZE: u64 = 0x4_0000;
/// msgqTxHeader field offsets.
pub const TX_SIZE: usize = 4;
pub const TX_MSG_SIZE: usize = 8;
pub const TX_MSG_COUNT: usize = 12;
pub const TX_WRITE_PTR: usize = 16;
pub const TX_FLAGS: usize = 20;
pub const TX_RX_HDR_OFF: usize = 24;
pub const TX_ENTRY_OFF: usize = 28;
/// msgqRxHeader.readPtr right after the 32-byte tx header (rxHdrOff).
pub const RX_READ_PTR: usize = 32;

/// r535_gsp_shared_init: [PTE page(s)][cmdq 256 KiB][msgq 256 KiB].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shm {
    pub pte_nr: u32,
    pub pte_size: u64,
    pub cmdq_off: u64,
    pub msgq_off: u64,
    pub total: u64,
    /// entries per queue: (size - entryOff) / msgSize
    pub cnt: u32,
}

pub fn shm_layout() -> Shm {
    let mut pte_nr = ((QUEUE_SIZE + QUEUE_SIZE) >> 12) as u32;
    pte_nr += (pte_nr as u64 * 8).div_ceil(4096) as u32;
    let pte_size = align_up(pte_nr as u64 * 8, 4096);
    Shm { pte_nr, pte_size, cmdq_off: pte_size, msgq_off: pte_size + QUEUE_SIZE, total: pte_size + 2 * QUEUE_SIZE, cnt: ((QUEUE_SIZE - 4096) / 4096) as u32 }
}

/// Fill the (zeroed) shared memory: PTEs for every page and the command queue's tx header.
pub fn shm_init(buf: &mut [u8], phys: u64, s: &Shm) {
    for i in 0..s.pte_nr as usize {
        put64(buf, i * 8, phys + ((i as u64) << 12));
    }
    let c = s.cmdq_off as usize;
    put32(buf, c, 0); // version
    put32(buf, c + TX_SIZE, QUEUE_SIZE as u32);
    put32(buf, c + TX_ENTRY_OFF, 4096);
    put32(buf, c + TX_MSG_SIZE, 4096);
    put32(buf, c + TX_MSG_COUNT, s.cnt);
    put32(buf, c + TX_WRITE_PTR, 0);
    put32(buf, c + TX_FLAGS, 1);
    put32(buf, c + TX_RX_HDR_OFF, RX_READ_PTR as u32);
}

/// r535_gsp_rmargs_init: GSP_ARGUMENTS_CACHED (80 bytes) in its own page.
pub fn rmargs(shm_phys: u64, s: &Shm) -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    put64(&mut b, 0, shm_phys); // sharedMemPhysAddr
    put32(&mut b, 8, s.pte_nr); // pageTableEntryCount
    put64(&mut b, 16, s.cmdq_off); // cmdQueueOffset
    put64(&mut b, 24, s.msgq_off); // statQueueOffset
    // srInitArguments: oldLevel 0, flags 0, bInPMTransition 0 (48..60); gpuInstance 0; profiler 0
    b
}

// ---- queue elements + RPC header (r535_gsp_cmdq_get / _push, r535_gsp_rpc_get) ---------------

/// struct r535_gsp_msg: auth tag 16, aad 16, checksum, sequence, elem_count, pad, data.
pub const MSG_HDR: usize = 48;
/// struct nvfw_gsp_rpc: header_version, signature, length, function, rpc_result,
/// rpc_result_private, sequence, spare.
pub const RPC_HDR: usize = 32;
pub const RPC_SIGNATURE: u32 = (b'C' as u32) << 24 | (b'P' as u32) << 16 | (b'R' as u32) << 8 | b'V' as u32;
pub const RPC_HEADER_VERSION: u32 = 0x0300_0000;
/// One RPC fits in at most 16 queue pages (r535_gsp_rpc_push).
pub const MAX_RPC_PAYLOAD: usize = 16 * 4096 - MSG_HDR - RPC_HDR;

/// XOR of the element as u64s, folded to 32 bits (cmdq_push).
pub fn element_checksum(e: &[u8]) -> u32 {
    let mut c = 0u64;
    for w in e.chunks_exact(8) {
        c ^= u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
    }
    (c >> 32) as u32 ^ c as u32
}

/// A complete command-queue element (whole 4 KiB pages) carrying one RPC.
pub fn rpc_element(func: u32, payload: &[u8], seq: u32) -> Result<Vec<u8>, String> {
    if payload.len() > MAX_RPC_PAYLOAD {
        return Err(format!("RPC {func} payload of {} bytes needs continuation records", payload.len()));
    }
    let argc = align_up((RPC_HDR + payload.len()) as u64, 8) as usize;
    let size = align_up((MSG_HDR + argc) as u64, 4096) as usize;
    let mut e = vec![0u8; size];
    let r = MSG_HDR;
    put32(&mut e, r, RPC_HEADER_VERSION);
    put32(&mut e, r + 4, RPC_SIGNATURE);
    put32(&mut e, r + 8, (RPC_HDR + payload.len()) as u32);
    put32(&mut e, r + 12, func);
    put32(&mut e, r + 16, 0xFFFF_FFFF);
    put32(&mut e, r + 20, 0xFFFF_FFFF);
    e[r + RPC_HDR..r + RPC_HDR + payload.len()].copy_from_slice(payload);
    put32(&mut e, 36, seq);
    put32(&mut e, 40, (size / 4096) as u32);
    let c = element_checksum(&e);
    put32(&mut e, 32, c);
    Ok(e)
}

/// A message from GSP-RM's queue (or one of ours, decoded).
#[derive(Clone, Debug)]
pub struct Msg {
    pub checksum: u32,
    pub checksum_ok: bool,
    pub sequence: u32,
    pub elem_count: u32,
    pub header_version: u32,
    pub signature: u32,
    pub length: u32,
    pub function: u32,
    pub rpc_result: u32,
    pub rpc_result_private: u32,
    pub data: Vec<u8>,
}

/// Decode `raw` (elem_count whole pages, already unwrapped from the ring).
pub fn parse_element(raw: &[u8]) -> Result<Msg, String> {
    let elem_count = le32(raw, 40)?;
    if elem_count == 0 || elem_count > 16 || raw.len() < elem_count as usize * 4096 {
        return Err(format!("queue element claims {elem_count} pages ({} bytes here)", raw.len()));
    }
    let checksum = le32(raw, 32)?;
    let mut z = raw[..elem_count as usize * 4096].to_vec();
    put32(&mut z, 32, 0);
    let r = MSG_HDR;
    let length = le32(raw, r + 8)?;
    if (length as usize) < RPC_HDR || r + length as usize > elem_count as usize * 4096 {
        return Err(format!("RPC length {length} does not fit {elem_count} pages"));
    }
    Ok(Msg {
        checksum,
        checksum_ok: element_checksum(&z) == checksum,
        sequence: le32(raw, 36)?,
        elem_count,
        header_version: le32(raw, r)?,
        signature: le32(raw, r + 4)?,
        length,
        function: le32(raw, r + 12)?,
        rpc_result: le32(raw, r + 16)?,
        rpc_result_private: le32(raw, r + 20)?,
        data: raw[r + RPC_HDR..r + length as usize].to_vec(),
    })
}

/// Entries used in a ring of `cnt` between our read pointer and their write pointer.
pub fn ring_used(rptr: u32, wptr: u32, cnt: u32) -> u32 {
    (wptr + cnt - rptr) % cnt
}
/// Entries free for us to write (one slot always stays empty).
pub fn ring_free(their_rptr: u32, wptr: u32, cnt: u32) -> u32 {
    (their_rptr + cnt - wptr - 1) % cnt
}

// ---- RPC payloads ----------------------------------------------------------------------------

pub const SYSTEM_INFO_SIZE: usize = 664;
pub const STATIC_INFO_SIZE: usize = 2168;
/// x86-64 TASK_SIZE (4-level paging), what nouveau passes as maxUserVa.
pub const MAX_USER_VA: u64 = 0x7FFF_FFFF_F000;

/// r535_gsp_rpc_set_system_info: GspSystemInfo. ACPI method data left invalid (bValid 0).
pub fn system_info(bar0: u64, bar1: u64, bar3: u64, bus: u8, dev: u8, func: u8) -> Vec<u8> {
    let mut b = vec![0u8; SYSTEM_INFO_SIZE];
    put64(&mut b, 0, bar0); // gpuPhysAddr
    put64(&mut b, 8, bar1); // gpuPhysFbAddr
    put64(&mut b, 16, bar3); // gpuPhysInstAddr
    put64(&mut b, 24, (bus as u64) << 8 | (dev as u64) << 3 | func as u64); // pci_dev_id
    put64(&mut b, 56, MAX_USER_VA); // maxUserVa
    put32(&mut b, 64, 0x08_8000); // pciConfigMirrorBase
    put32(&mut b, 68, 0x00_1000); // pciConfigMirrorSize
    b
}

/// The registry nouveau sends (r535_registry_entries), dword values only.
pub const REGISTRY: [(&str, u32); 2] = [("RMSecBusResetEnable", 1), ("RMForcePcieConfigSave", 1)];

/// r535_gsp_rpc_set_registry: PACKED_REGISTRY_TABLE { size, numEntries, entries[] } + names.
pub fn registry() -> Vec<u8> {
    let n = REGISTRY.len();
    let mut str_off = 8 + n * 16;
    let total = str_off + REGISTRY.iter().map(|(s, _)| s.len() + 1).sum::<usize>();
    let mut b = vec![0u8; total];
    put32(&mut b, 4, n as u32);
    for (i, (name, v)) in REGISTRY.iter().enumerate() {
        let e = 8 + i * 16;
        put32(&mut b, e, str_off as u32); // nameOffset
        b[e + 4] = 1; // type: dword
        put32(&mut b, e + 8, *v); // data
        put32(&mut b, e + 12, 4); // length
        b[str_off..str_off + name.len()].copy_from_slice(name.as_bytes());
        str_off += name.len() + 1;
    }
    put32(&mut b, 0, str_off as u32);
    b
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FbRegion {
    pub base: u64,
    pub limit: u64,
    pub reserved: u64,
    pub performance: u32,
    pub compressed: bool,
    pub iso: bool,
    pub protected: bool,
}

/// The parts of GspStaticConfigInfo the report shows (and later stages need).
#[derive(Clone, Debug, Default)]
pub struct StaticInfo {
    pub name: String,
    pub short_name: String,
    pub board_id: u32,
    pub chip_sku: String,
    pub project: String,
    pub gpc_mask: u32,
    pub gpcs: u32,
    pub tpcs: u32,
    pub fb_regions: Vec<FbRegion>,
    pub fb_length: u64,
    pub fbio_mask: u32,
    pub fb_bus_width: u32,
    pub fb_ram_type: u32,
    pub fbp_mask: u32,
    pub l2_cache_size: u32,
    pub sm_version: u32,
    pub max_warps_per_sm: u32,
    pub rt_cores: u32,
    pub is_mobile: bool,
    pub bar1_pde: u64,
    pub bar2_pde: u64,
    pub vbios_valid: bool,
    pub vbios_subvendor: u32,
    pub vbios_subdevice: u32,
    pub h_client: u32,
    pub h_device: u32,
    pub h_subdevice: u32,
}

pub fn parse_static_info(d: &[u8]) -> Result<StaticInfo, String> {
    if d.len() < STATIC_INFO_SIZE {
        return Err(format!("static info is {} bytes, expected {STATIC_INFO_SIZE}", d.len()));
    }
    let gpc_mask = le32(d, 292)?;
    let mut s = StaticInfo { gpc_mask, ..Default::default() };
    for g in 0..32usize {
        if gpc_mask & (1 << g) != 0 {
            s.gpcs += 1;
            s.tpcs += le32(d, 296 + g * 8 + 4)?.count_ones();
        }
    }
    s.board_id = le32(d, 808)?;
    s.chip_sku = cstr(&d[812..816]);
    s.project = cstr(&d[818..823]);
    let n = (le32(d, 840)? as usize).min(16);
    for i in 0..n {
        let r = 848 + i * 48;
        s.fb_regions.push(FbRegion {
            base: le64(d, r)?,
            limit: le64(d, r + 8)?,
            reserved: le64(d, r + 16)?,
            performance: le32(d, r + 24)?,
            compressed: d[r + 28] != 0,
            iso: d[r + 29] != 0,
            protected: d[r + 30] != 0,
        });
    }
    s.sm_version = le32(d, 1708)?;
    s.max_warps_per_sm = le32(d, 1708 + 12)?;
    s.rt_cores = le32(d, 1708 + 32)?;
    s.fb_length = le64(d, 1752)?;
    s.fbio_mask = le32(d, 1760)?;
    s.fb_bus_width = le32(d, 1764)?;
    s.fb_ram_type = le32(d, 1768)?;
    s.fbp_mask = le32(d, 1772)?;
    s.l2_cache_size = le32(d, 1776)?;
    s.name = cstr(&d[1820..1884]);
    s.short_name = cstr(&d[1884..1948]);
    s.is_mobile = d[2084] != 0;
    s.bar1_pde = le64(d, 2088)?;
    s.bar2_pde = le64(d, 2096)?;
    s.vbios_valid = d[2104] != 0;
    s.vbios_subvendor = le32(d, 2108)?;
    s.vbios_subdevice = le32(d, 2112)?;
    s.h_client = le32(d, 2152)?;
    s.h_device = le32(d, 2156)?;
    s.h_subdevice = le32(d, 2160)?;
    Ok(s)
}

impl StaticInfo {
    pub fn report(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("  GPU name        \"{}\" (short \"{}\")\n", self.name, self.short_name));
        s.push_str(&format!("  board id {:#x}, chip SKU \"{}\", project \"{}\", mobile {}\n", self.board_id, self.chip_sku, self.project, self.is_mobile));
        s.push_str(&format!("  graphics        {} GPCs (mask {:#x}), {} TPCs (x2 SMs = {} SMs), SM info v{:#x}, {} warps/SM, {} RT cores\n", self.gpcs, self.gpc_mask, self.tpcs, self.tpcs * 2, self.sm_version, self.max_warps_per_sm, self.rt_cores));
        s.push_str(&format!(
            "  memory          fb_length {:#x} ({} MiB), bus {} bits, RAM type {}, FBIO mask {:#x}, FBP mask {:#x}, L2 {} KiB\n",
            self.fb_length,
            self.fb_length >> 20,
            self.fb_bus_width,
            self.fb_ram_type,
            self.fbio_mask,
            self.fbp_mask,
            self.l2_cache_size >> 10
        ));
        for (i, r) in self.fb_regions.iter().enumerate() {
            s.push_str(&format!(
                "  FB region {i}     {:#011x}..{:#011x} ({} MiB) reserved {:#x} perf {} compr {} iso {} protected {}\n",
                r.base,
                r.limit,
                (r.limit.wrapping_add(1).wrapping_sub(r.base)) >> 20,
                r.reserved,
                r.performance,
                r.compressed as u8,
                r.iso as u8,
                r.protected as u8
            ));
        }
        s.push_str(&format!("  BAR1 PDE {:#x}, BAR2 PDE {:#x}; VBIOS valid {}, subsystem {:04x}:{:04x}\n", self.bar1_pde, self.bar2_pde, self.vbios_valid, self.vbios_subvendor, self.vbios_subdevice));
        s.push_str(&format!("  internal handles: client {:#x}, device {:#x}, subdevice {:#x}\n", self.h_client, self.h_device, self.h_subdevice));
        s
    }
}

// ---- the CPU sequencer (r535_gsp_msg_run_cpu_sequencer) -------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SeqOp {
    Write { addr: u32, val: u32 },
    Modify { addr: u32, mask: u32, val: u32 },
    Poll { addr: u32, mask: u32, val: u32, timeout: u32, error: u32 },
    DelayUs(u32),
    Store { addr: u32, index: u32 },
    CoreReset,
    CoreStart,
    CoreWaitForHalt,
    CoreResume,
}

/// rpc_run_cpu_sequencer_v17_00: bufferSizeDWord, cmdIndex, regSaveArea[8], commandBuffer[].
pub fn parse_sequencer(d: &[u8]) -> Result<Vec<SeqOp>, String> {
    let words = le32(d, 4)? as usize; // cmdIndex: dwords used in commandBuffer
    let w = |i: usize| le32(d, 40 + i * 4);
    let mut ops = Vec::new();
    let mut p = 0usize;
    while p < words {
        let op = w(p)?;
        let a = p + 1;
        let (o, n) = match op {
            0 => (SeqOp::Write { addr: w(a)?, val: w(a + 1)? }, 2),
            1 => (SeqOp::Modify { addr: w(a)?, mask: w(a + 1)?, val: w(a + 2)? }, 3),
            2 => (SeqOp::Poll { addr: w(a)?, mask: w(a + 1)?, val: w(a + 2)?, timeout: w(a + 3)?, error: w(a + 4)? }, 5),
            3 => (SeqOp::DelayUs(w(a)?), 1),
            4 => (SeqOp::Store { addr: w(a)?, index: w(a + 1)? }, 2),
            5 => (SeqOp::CoreReset, 0),
            6 => (SeqOp::CoreStart, 0),
            7 => (SeqOp::CoreWaitForHalt, 0),
            8 => (SeqOp::CoreResume, 0),
            x => return Err(format!("unknown sequencer opcode {x:#x} at dword {p}")),
        };
        ops.push(o);
        p = a + n;
        if ops.len() > 4096 {
            return Err(String::from("sequencer buffer has more than 4096 commands"));
        }
    }
    Ok(ops)
}

// ---- the plan --------------------------------------------------------------------------------

/// Register values the plan depends on (all reads).
#[derive(Clone, Copy, Default, Debug)]
pub struct Inputs {
    pub vram_mib: u32,
    pub vga_workspace: u32,
    pub wpr2_lo: u32,
    pub wpr2_hi: u32,
    pub sec2_fuse: u32,
    pub sec2_hwcfg: u32,
    pub gsp_riscv_cpuctl: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wpr2 {
    /// hi == 0: FWSEC-FRTS has not run this power cycle.
    Down,
    /// lo == the FRTS address: stage 2 done, booter not run yet -- ready.
    Frts,
    /// lo == the planned WPR2 start: the booter already ran (GSP-RM booted, or tried to).
    Booted,
    Other,
}

/// One DMA buffer the run allocates (frame allocator, below 4 GiB, zeroed).
#[derive(Clone, Debug)]
pub struct Buf {
    pub what: String,
    pub bytes: u64,
    pub order: usize,
    pub count: usize,
}

pub struct Plan {
    pub inputs: Inputs,
    pub layout: WprLayout,
    pub booter: Booter,
    pub unload: Option<Booter>,
    pub sig_reg: u32,
    pub sig_idx: usize,
    pub booter_image_crc: u32,
    pub bl: RiscvBl,
    pub image: Section,
    pub sig: Section,
    pub version: String,
    pub gsp_len: u64,
    pub radix3: [u64; 3],
    pub shm: Shm,
    pub chunk_order: usize,
    pub buffers: Vec<Buf>,
    pub wpr2: Wpr2,
    /// Things that make `run` refuse.
    pub blockers: Vec<String>,
}

/// fwimage is copied into chunks of 2^10 frames (4 MiB); radix3 lists their pages.
pub const IMAGE_CHUNK_ORDER: usize = 10;

pub fn wpr2_state(lo: u32, hi: u32, l: &WprLayout) -> Wpr2 {
    let a = nvfwsec::wpr2_addr(lo);
    if hi == 0 {
        Wpr2::Down
    } else if a == l.frts_addr {
        Wpr2::Frts
    } else if a == l.wpr2_addr {
        Wpr2::Booted
    } else {
        Wpr2::Other
    }
}

pub fn plan(load: &[u8], unload: Option<&[u8]>, bl_file: &[u8], sections: &[Section], gsp_len: u64, version: &str, inputs: Inputs) -> Result<Plan, String> {
    let booter = parse_booter(load)?;
    let unload = match unload {
        Some(u) => Some(parse_booter(u)?),
        None => None,
    };
    let sig_reg = booter_fuse_register(booter.engine_id, booter.ucode_id)?;
    let bl = parse_bootloader(bl_file)?;
    let image = find_section(sections, SEC_IMAGE)?.clone();
    let sig = find_section(sections, SEC_SIG)?.clone();
    if image.size == 0 || image.size % 4096 != 0 {
        return Err(format!("{SEC_IMAGE} is {:#x} bytes, not whole 4 KiB pages", image.size));
    }
    if sig.size == 0 || sig.size > 0x10000 {
        return Err(format!("{SEC_SIG} is {:#x} bytes", sig.size));
    }
    let layout = wpr_layout((inputs.vram_mib as u64) << 20, inputs.vga_workspace, bl.hdr.data_size as u64, image.size)?;
    let mut blockers = Vec::new();
    let (sig_idx, booter_image_crc) = match booter_sig_index(inputs.sec2_fuse, booter.fuse_ver, booter.sig_count) {
        Ok(i) => (i, nvfwsec::crc32(&booter_image(load, &booter, i)?)),
        Err(e) => {
            blockers.push(format!("booter signature: {e}"));
            (0, 0)
        },
    };
    if version.trim_end_matches('\0') != FW_VERSION {
        blockers.push(format!("{SEC_VERSION} says \"{version}\", this driver speaks {FW_VERSION}"));
    }
    if inputs.sec2_hwcfg != 0 && inputs.sec2_hwcfg & 0xFFF0_0000 != 0xBAD0_0000 {
        let (im, dm) = ((inputs.sec2_hwcfg & 0x1FF) << 8, ((inputs.sec2_hwcfg >> 9) & 0x1FF) << 8);
        if booter.imem_size() > im || booter.dmem_size() > dm {
            blockers.push(format!("booter (IMEM {:#x}, DMEM {:#x}) does not fit SEC2 (IMEM {im:#x}, DMEM {dm:#x})", booter.imem_size(), booter.dmem_size()));
        }
    }
    let wpr2 = wpr2_state(inputs.wpr2_lo, inputs.wpr2_hi, &layout);
    match wpr2 {
        Wpr2::Down => blockers.push(String::from("WPR2 is down: FWSEC-FRTS has not run this power cycle. Run `gpu fwsec run yes` first.")),
        Wpr2::Frts => {},
        Wpr2::Booted => blockers.push(String::from("WPR2 already starts at the planned GSP-RM WPR2: the booter has run this power cycle. Power the PC off fully to start over.")),
        Wpr2::Other => blockers.push(format!("WPR2 starts at {:#x}, neither FRTS ({:#x}) nor the planned WPR2 ({:#x})", nvfwsec::wpr2_addr(inputs.wpr2_lo), layout.frts_addr, layout.wpr2_addr)),
    }
    if inputs.gsp_riscv_cpuctl & 0x80 != 0 && inputs.gsp_riscv_cpuctl & 0xFFF0_0000 != 0xBAD0_0000 {
        blockers.push(format!("the GSP's RISC-V core is already active (RISCV_CPUCTL {:#x})", inputs.gsp_riscv_cpuctl));
    }
    let radix3 = radix3_sizes(image.size);
    let shm = shm_layout();
    let chunk = 4096u64 << IMAGE_CHUNK_ORDER;
    let full = (image.size / chunk) as usize;
    let rest = image.size % chunk;
    let mut buffers = vec![Buf { what: format!("{SEC_IMAGE} copy (radix3-mapped, any pages)"), bytes: chunk, order: IMAGE_CHUNK_ORDER, count: full }];
    if rest != 0 {
        buffers.push(Buf { what: format!("{SEC_IMAGE} copy, last piece"), bytes: rest, order: order_for(rest as usize), count: 1 });
    }
    let mut one = |what: &str, bytes: u64| buffers.push(Buf { what: String::from(what), bytes, order: order_for(bytes as usize), count: 1 });
    one("radix3 level 2 (one entry per image page)", radix3[2]);
    one("radix3 level 1", radix3[1]);
    one("radix3 level 0 (meta points here)", radix3[0]);
    one(".fwsignature_ga10x copy (ALIGN 256)", align_up(sig.size, 256));
    one("bootloader data (sysmemAddrOfBootloader)", bl.hdr.data_size as u64);
    one("booter_load image for the SEC2 DMA", booter.hdr.data_size as u64);
    one("GspFwWprMeta (SEC2 MAILBOX0/1)", 4096);
    one("libos argument page (GSP MAILBOX0/1)", 4096);
    for n in LOG_NAMES {
        buffers.push(Buf { what: format!("{n} log buffer"), bytes: LOG_SIZE as u64, order: order_for(LOG_SIZE), count: 1 });
    }
    let mut one = |what: &str, bytes: u64| buffers.push(Buf { what: String::from(what), bytes, order: order_for(bytes as usize), count: 1 });
    one("RMARGS (GSP_ARGUMENTS_CACHED)", 4096);
    one("shared queues: PTEs + cmdq 256 KiB + msgq 256 KiB", shm.total);
    Ok(Plan { inputs, layout, booter, unload, sig_reg, sig_idx, booter_image_crc, bl, image, sig, version: String::from(version.trim_end_matches('\0')), gsp_len, radix3, shm, chunk_order: IMAGE_CHUNK_ORDER, buffers, wpr2, blockers })
}

fn mb(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:#x} ({:.1} MiB)", n, n as f64 / (1u64 << 20) as f64)
    } else {
        format!("{:#x} ({} KiB)", n, n >> 10)
    }
}

impl Plan {
    pub fn total_buffer_bytes(&self) -> u64 {
        self.buffers.iter().map(|b| (4096u64 << b.order) * b.count as u64).sum()
    }

    pub fn report(&self) -> String {
        let (b, l, i) = (&self.booter, &self.layout, &self.inputs);
        let mut s = String::new();
        s.push_str("GSP-RM boot plan (stage 3)\n");
        s.push_str(&format!("gsp-{FW_VERSION}.bin: {} bytes, {SEC_VERSION} \"{}\"\n", self.gsp_len, self.version));
        s.push_str(&format!("  {SEC_IMAGE} at file {:#x}, {} = {} pages; {SEC_SIG} at {:#x}, {} bytes\n", self.image.offset, mb(self.image.size), self.image.size / 4096, self.sig.offset, self.sig.size));
        s.push_str(&format!(
            "booter_load: data {:#x}+{:#x}; IMEM <- image+{:#x} ({:#x} bytes) at IMEM 0, DMEM <- image+{:#x} ({:#x} bytes) at DMEM 0, BOOTVEC {:#x}\n",
            b.hdr.data_offset,
            b.hdr.data_size,
            b.imem_src(),
            b.imem_size(),
            b.dmem_src(),
            b.dmem_size(),
            b.boot_addr()
        ));
        s.push_str(&format!(
            "  {} signatures of {} bytes at file {:#x}; patch at image+{:#x} = DMEM+{:#x} (BROM PARAADDR0); fuse version {}, engine id {:#x}, ucode id {}\n",
            b.sig_count,
            b.sig_size,
            b.sig_prod_offset + b.sig,
            b.loc,
            b.dmem_sign(),
            b.fuse_ver,
            b.engine_id,
            b.ucode_id
        ));
        s.push_str(&format!(
            "  signature choice (ga100_flcn_fw_signature): fuse register {:#08x} = {:#x} -> {} -> index {} (file {:#x}); patched image crc32 {:08x}\n",
            self.sig_reg,
            i.sec2_fuse,
            if i.sec2_fuse != 0 { format!("fuse_ver {} - fls {}", b.fuse_ver, fls(i.sec2_fuse)) } else { String::from("no fuses burned: last signature") },
            self.sig_idx,
            b.sig_prod_offset + b.sig + self.sig_idx as u32 * b.sig_size,
            self.booter_image_crc
        ));
        if let Some(u) = &self.unload {
            s.push_str(&format!("booter_unload: parsed (IMEM {:#x}, DMEM {:#x}, {} sigs) -- not run by this stage\n", u.imem_size(), u.dmem_size(), u.sig_count));
        }
        let bl = &self.bl;
        s.push_str(&format!(
            "bootloader: RM_RISCV_UCODE_DESC v{}, data {:#x} bytes; manifest +{:#x}, monitor data +{:#x}, monitor code +{:#x}; appVersion {:#x} (-> GSP falcon 0x080)\n",
            bl.version, bl.hdr.data_size, bl.manifest_offset, bl.monitor_data_offset, bl.monitor_code_offset, bl.app_version
        ));
        s.push_str("registers read (read-only):\n");
        s.push_str(&format!("  {:#08x} usable FB size   = {} MiB\n", nvfwsec::REG_USABLE_FB_MB, i.vram_mib));
        s.push_str(&format!("  {:#08x} VGA workspace    = {:#010x}\n", nvfwsec::REG_VGA_WORKSPACE, i.vga_workspace));
        s.push_str(&format!("  {:#08x} WPR2 lo / hi     = {:#010x} / {:#010x} -> {:#x}..{:#x}\n", nvfwsec::REG_WPR2_LO, i.wpr2_lo, i.wpr2_hi, nvfwsec::wpr2_addr(i.wpr2_lo), nvfwsec::wpr2_addr(i.wpr2_hi)));
        s.push_str(&format!("  {:#08x} SEC2 HWCFG       = {:#010x} (IMEM {} KiB, DMEM {} KiB)\n", SEC2 + nvfwsec::F_HWCFG, i.sec2_hwcfg, ((i.sec2_hwcfg & 0x1FF) << 8) >> 10, (((i.sec2_hwcfg >> 9) & 0x1FF) << 8) >> 10));
        s.push_str("VRAM layout (r535_gsp_oneinit, GA102 heap: carveout 20 MiB + base 8 MiB + 96 KiB/GiB + 96 MiB clients, min 84 MiB):\n");
        let row = |s: &mut String, what: &str, a: u64, n: u64| s.push_str(&format!("  {what:<22} {a:#011x} .. {:#011x}  {}\n", a + n, mb(n)));
        row(&mut s, "non-WPR heap", l.nonwpr_addr, l.nonwpr_size);
        row(&mut s, "WPR2 (after booter)", l.wpr2_addr, l.wpr2_size);
        row(&mut s, "  GspFwWprMeta", l.wpr2_addr, WPR_META_SIZE);
        row(&mut s, "  GSP-RM heap", l.heap_addr, l.heap_size);
        row(&mut s, "  GSP-RM ELF image", l.elf_addr, l.elf_size);
        row(&mut s, "  GSP boot loader", l.boot_addr, l.boot_size);
        row(&mut s, "  FRTS (stage 2)", l.frts_addr, l.frts_size);
        row(&mut s, "VGA workspace", l.vga_addr, l.vga_size);
        s.push_str(&format!("  gspFwWprEnd {:#x}; fbSize {:#x}; everything below {:#x} ({} MiB) stays the OS's (the firmware framebuffer is at VRAM 0)\n", l.wpr_end, l.fb_size, l.nonwpr_addr, l.nonwpr_addr >> 20));
        s.push_str(&format!("radix3 for {SEC_IMAGE}: L0 {:#x}, L1 {:#x}, L2 {:#x} bytes\n", self.radix3[0], self.radix3[1], self.radix3[2]));
        s.push_str(&format!(
            "queues: {} PTEs ({:#x} bytes), cmdq at +{:#x}, msgq at +{:#x}, {} x 4 KiB entries each, total {:#x}\n",
            self.shm.pte_nr, self.shm.pte_size, self.shm.cmdq_off, self.shm.msgq_off, self.shm.cnt, self.shm.total
        ));
        s.push_str("sysmem DMA buffers to allocate (frame allocator, < 4 GiB, zeroed, kept while GSP-RM runs):\n");
        for x in &self.buffers {
            s.push_str(&format!("  {:>3} x order {:>2} ({:>7} KiB) for {:#x} bytes: {}\n", x.count, x.order, (4096u64 << x.order) >> 10, x.bytes, x.what));
        }
        s.push_str(&format!("  total {}\n", mb(self.total_buffer_bytes())));
        s.push_str(&format!("WPR2 state: {}\n", match self.wpr2 {
            Wpr2::Down => "DOWN (FWSEC-FRTS has not run this power cycle)",
            Wpr2::Frts => "FRTS only (stage 2 done) -- ready for the booter",
            Wpr2::Booted => "already extended to the GSP-RM layout (booter ran this power cycle)",
            Wpr2::Other => "unexpected",
        }));
        s
    }

    /// What `run` does, in order (printed by `gpu gsp run` without `yes`).
    pub fn steps(&self) -> String {
        let l = &self.layout;
        format!(
            "`gpu gsp run yes` does, in order:\n\
  1. save this plan to media/data/nvidia/gsp-report.txt (refuses if it cannot);\n\
  2. allocate + zero the DMA buffers above and stream {SEC_IMAGE} from the file into them -- no GPU access yet; any failure stops here;\n\
  3. PCI command: bus master on, INTx interrupts OFF (nothing here services GPU interrupts; it polls);\n\
  4. queue GSP_SET_SYSTEM_INFO + SET_REGISTRY in the command queue, ring GSP 0x110c00;\n\
  5. GSP falcon: engine reset + BCR_CTRL 0x111668 |= 0x111 (RISC-V core), MAILBOX0/1 = libos argument page;\n\
  6. SEC2 falcon (0x840000): reset, DMA-load booter_load, BROM regs, MAILBOX0/1 = GspFwWprMeta, start, wait <= 3 s for halt, MAILBOX0 must be 0;\n\
  7. GSP falcon 0x080 = appVersion; check RISC-V active; WPR2 should now start at {:#x};\n\
  8. poll the message queue <= 20 s for GSP_INIT_DONE (running any CPU sequencer GSP asks for, logging every event);\n\
  9. GET_GSP_STATIC_INFO round trip, print GPU name / FB regions / GPCs;\n\
 10. dump the libos logs (LOGINIT/LOGINTR/LOGRM) into the report + raw .bin files; save the report.\n\
Risk notes: steps 5-8 cannot be undone without a full power-off (WPR2 stays locked). Nothing here touches the display engine or BAR1, but once GSP-RM is up it owns the GPU: if it reprograms BAR1 the firmware framebuffer (this screen) may freeze -- the PC keeps running, use SSH; the report is on disk.\n",
            l.wpr2_addr
        )
    }
}

// ---- hardware (kernel only) ------------------------------------------------------------------

#[cfg(target_os = "none")]
pub use hw::{command, drain, live, rpc, save_report};

#[cfg(target_os = "none")]
mod hw {
    use super::*;
    use crate::arch::pci;
    use crate::arch::timer;
    use crate::drivers::nvfwsec::{
        F_BOOTVEC, F_CPUCTL, F_DMACTL, F_DMATRFBASE, F_DMATRFBASE1, F_DMATRFCMD, F_DMATRFFBOFFS, F_DMATRFMOFFS, F_ENGINE, F_FBIF_CTL, F_FBIF_TRANSCFG0, F_HWCFG, F_IRQMCLR, F_ITFEN, F_MAILBOX0, F_MAILBOX1, F_RESET_STATUS, F_RM, GSP, GSP2, REG_USABLE_FB_MB,
        REG_VGA_WORKSPACE, REG_WPR2_HI, REG_WPR2_LO, R_BCR_CTRL, R_BROM_ENGIDMASK, R_BROM_MOD_SEL, R_BROM_PARAADDR0, R_BROM_UCODE_ID, R_CPUCTL,
    };
    use crate::drivers::nvgpu::{self, Gpu};
    use core::sync::atomic::{fence, Ordering};
    use sha2::{Digest, Sha256};

    /// Data drives, in the order reports go to (as nvfwsec).
    const DATA_DIRS: [&str; 2] = ["media/data", "media/lingdata"];
    /// Where the firmware files may sit on a data drive (first one documented).
    const FW_DIRS: [&str; 3] = ["nvidia/firmware/ga102/gsp", "nvidia/ga102/gsp", "nvidia/firmware"];

    unsafe fn rd(bar0: u64, reg: u32) -> u32 {
        core::ptr::read_volatile((bar0 + reg as u64) as *const u32)
    }

    fn hex(d: &[u8]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    // ---- firmware files ----

    fn fw_path(name: &str) -> Option<String> {
        for d in DATA_DIRS {
            for sub in FW_DIRS {
                let p = format!("{d}/{sub}/{name}-{FW_VERSION}.bin");
                if crate::vfs::exists(&p) {
                    return Some(p);
                }
            }
        }
        None
    }

    struct Files {
        load: Vec<u8>,
        unload: Option<Vec<u8>>,
        bl: Vec<u8>,
        gsp_path: String,
        gsp_len: u64,
        sections: Vec<Section>,
        version: String,
        /// SHA-256 of the .fwimage section bytes (plan), to check the copy in RAM (run).
        image_sha: Option<[u8; 32]>,
        text: String,
    }

    fn load_files(hash: bool) -> Result<Files, String> {
        let mut text = String::from("firmware files:\n");
        let mut missing = Vec::new();
        for n in FW_NAMES {
            if fw_path(n).is_none() {
                missing.push(format!("{n}-{FW_VERSION}.bin"));
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "missing firmware: {}. Copy linux-firmware's nvidia/ga102/gsp/*-{FW_VERSION}.bin to media/data/{}/ (LINGDATA:/{}/ from Debian).",
                missing.join(", "),
                FW_DIRS[0],
                FW_DIRS[0]
            ));
        }
        let small = |n: &str, text: &mut String| -> Result<Vec<u8>, String> {
            let p = fw_path(n).unwrap();
            let d = crate::vfs::read(&p).ok_or_else(|| format!("could not read {p}"))?;
            let sha = crate::crypto::sha256(&d);
            let want = FW_SHA256.iter().find(|x| x.0 == n).unwrap();
            let ok = hex(&sha) == want.1 && d.len() as u64 == want.2;
            text.push_str(&format!("  {p}: {} bytes, sha256 {} {}\n", d.len(), hex(&sha), if ok { "(matches linux-firmware)" } else { "(DIFFERS from linux-firmware 535.113.01!)" }));
            if !ok {
                return Err(format!("{p} is not the linux-firmware {FW_VERSION} file (size {} / sha256 {})", d.len(), hex(&sha)));
            }
            Ok(d)
        };
        let load = small("booter_load", &mut text)?;
        let unload = Some(small("booter_unload", &mut text)?);
        let bl = small("bootloader", &mut text)?;
        let gsp_path = fw_path("gsp").unwrap();
        let r = crate::fs::media::open_range(&gsp_path).ok_or_else(|| format!("{gsp_path}: not a file on a mounted FAT/exFAT volume"))?;
        let gsp_len = r.size();
        let sections = elf_sections(&mut |o, b| r.read_at(o, b), gsp_len)?;
        let v = find_section(&sections, SEC_VERSION).ok().cloned();
        let version = match v {
            Some(v) if v.size < 64 => {
                let mut b = vec![0u8; v.size as usize];
                if r.read_at(v.offset, &mut b) { cstr(&b) } else { String::from("?") }
            },
            _ => String::from("?"),
        };
        let mut image_sha = None;
        if hash {
            let img = find_section(&sections, SEC_IMAGE)?.clone();
            let t0 = timer::now_us();
            let (mut hf, mut hi) = (Sha256::new(), Sha256::new());
            let mut buf = vec![0u8; 1 << 20];
            let mut off = 0u64;
            while off < gsp_len {
                let n = ((gsp_len - off) as usize).min(buf.len());
                if !r.read_at(off, &mut buf[..n]) {
                    return Err(format!("{gsp_path}: read failed at {off:#x}"));
                }
                hf.update(&buf[..n]);
                let (a, b) = (off.max(img.offset), (off + n as u64).min(img.offset + img.size));
                if a < b {
                    hi.update(&buf[(a - off) as usize..(b - off) as usize]);
                }
                off += n as u64;
            }
            let sha: [u8; 32] = hf.finalize().into();
            image_sha = Some(hi.finalize().into());
            let want = FW_SHA256[0];
            let ok = hex(&sha) == want.1 && gsp_len == want.2;
            text.push_str(&format!(
                "  {gsp_path}: {gsp_len} bytes, sha256 {} {} ({} ms to hash)\n",
                hex(&sha),
                if ok { "(matches linux-firmware)" } else { "(DIFFERS from linux-firmware 535.113.01!)" },
                (timer::now_us() - t0) / 1000
            ));
            if !ok {
                return Err(format!("{gsp_path} is not the linux-firmware {FW_VERSION} file"));
            }
        } else {
            text.push_str(&format!("  {gsp_path}: {gsp_len} bytes (not hashed)\n"));
        }
        text.push_str(&format!("  ELF sections: {}\n", sections.iter().filter(|s| !s.name.is_empty()).map(|s| format!("{} {:#x}+{:#x}", s.name, s.offset, s.size)).collect::<Vec<_>>().join(", ")));
        Ok(Files { load, unload, bl, gsp_path, gsp_len, sections, version, image_sha, text })
    }

    // ---- register state ----

    fn falcon_state(b: u64, name: &str, base: u32, base2: u32) -> String {
        unsafe {
            format!(
                "{name} falcon {base:#08x}: CPUCTL {:#010x}, MAILBOX0 {:#010x}, MAILBOX1 {:#010x}, OS {:#010x}, HWCFG {:#010x}, RESET_STATUS {:#010x}, IRQSTAT {:#010x}, BCR_CTRL {:#010x}, RISCV_CPUCTL {:#010x}\n",
                rd(b, base + F_CPUCTL),
                rd(b, base + F_MAILBOX0),
                rd(b, base + F_MAILBOX1),
                rd(b, base + F_OS),
                rd(b, base + F_HWCFG),
                rd(b, base + F_RESET_STATUS),
                rd(b, base + F_IRQSTAT),
                rd(b, base2 + R_BCR_CTRL),
                rd(b, base2 + R_CPUCTL)
            )
        }
    }

    fn state(g: &Gpu) -> String {
        let b = g.bar0;
        let mut s = falcon_state(b, "GSP ", GSP, GSP2);
        s.push_str(&falcon_state(b, "SEC2", SEC2, SEC2_2));
        let (lo, hi) = unsafe { (rd(b, REG_WPR2_LO), rd(b, REG_WPR2_HI)) };
        s.push_str(&format!("WPR2 lo {lo:#010x} hi {hi:#010x} -> {:#x}..{:#x}\n", nvfwsec::wpr2_addr(lo), nvfwsec::wpr2_addr(hi)));
        unsafe {
            s.push_str(&format!("BAR1 block {REG_BAR1_BLOCK:#08x} = {:#010x}, BAR2 block {REG_BAR2_BLOCK:#08x} = {:#010x} (read-only, for comparison before/after)\n", rd(b, REG_BAR1_BLOCK), rd(b, REG_BAR2_BLOCK)));
        }
        let cmd = g.loc.read32(0x04) & 0xFFFF;
        s.push_str(&format!("PCI command {cmd:#06x}: memory {}, bus master {}, INTx {}\n", if cmd & 2 != 0 { "on" } else { "OFF" }, if cmd & 4 != 0 { "on" } else { "off" }, if cmd & 0x400 != 0 { "disabled" } else { "enabled" }));
        s
    }

    fn read_plan(g: &Gpu, hash: bool) -> Result<(Plan, Files, String), String> {
        if g.boot0 == 0 || g.boot0 == 0xFFFF_FFFF {
            return Err(String::from("the card's registers are not readable (see `gpu`)"));
        }
        let cs = g.chipset();
        if !(0x172..=0x177).contains(&cs) {
            return Err(format!("chipset {cs:#x} ({}) is not GA102..GA107; this is the GA10x GSP-RM 535.113.01 path", nvgpu::chip_name(cs)));
        }
        let f = load_files(hash)?;
        let bt = parse_booter(&f.load)?;
        let fuse_reg = booter_fuse_register(bt.engine_id, bt.ucode_id)?;
        let b = g.bar0;
        let inputs = unsafe {
            Inputs {
                vram_mib: rd(b, REG_USABLE_FB_MB),
                vga_workspace: rd(b, REG_VGA_WORKSPACE),
                wpr2_lo: rd(b, REG_WPR2_LO),
                wpr2_hi: rd(b, REG_WPR2_HI),
                sec2_fuse: rd(b, fuse_reg),
                sec2_hwcfg: rd(b, SEC2 + F_HWCFG),
                gsp_riscv_cpuctl: rd(b, GSP2 + R_CPUCTL),
            }
        };
        let p = plan(&f.load, f.unload.as_deref(), &f.bl, &f.sections, f.gsp_len, &f.version, inputs)?;
        let mut s = format!(
            "gpu {:02x}:{:02x}.{} 10de:{:04x} {} PMC_BOOT_0 {:#010x}, BAR0 {:#x}, BAR1 {:#x}, BAR3 {:#x}\n",
            g.loc.bus,
            g.loc.device,
            g.loc.function,
            g.device_id,
            nvgpu::chip_name(cs),
            g.boot0,
            g.bar0,
            g.bar1,
            bar3(g)
        );
        s.push_str(&f.text);
        s.push_str(&state(g));
        s.push_str(&p.report());
        let free = crate::mm::frame::free_frame_count() as u64 * 4096;
        s.push_str(&format!("free frames now: {} MiB (needs {} MiB)\n", free >> 20, p.total_buffer_bytes() >> 20));
        Ok((p, f, s))
    }

    /// BAR3 (the "instance memory" BAR, gpuPhysInstAddr): config 0x1c/0x20 after the 64-bit BAR1.
    fn bar3(g: &Gpu) -> u64 {
        let lo = g.loc.read32(0x1C);
        if lo & 1 != 0 {
            return 0;
        }
        let hi = if (lo >> 1) & 3 == 2 { g.loc.read32(0x20) } else { 0 };
        (hi as u64) << 32 | (lo & 0xFFFF_FFF0) as u64
    }

    fn save(name: &str, data: &[u8]) -> Option<String> {
        for d in DATA_DIRS {
            if !crate::vfs::exists(d) {
                continue;
            }
            let _ = crate::vfs::mkdir(&format!("{d}/nvidia"));
            let p = format!("{d}/nvidia/{name}");
            if crate::vfs::write(&p, data) {
                let _ = crate::fs::media::flush(&p);
                if crate::vfs::read(&p).map(|r| r.len()) == Some(data.len()) {
                    return Some(p);
                }
            }
        }
        None
    }

    // ---- DMA buffers ----

    #[derive(Clone, Copy)]
    struct Dma {
        phys: u64,
        order: usize,
        len: usize,
    }

    impl Dma {
        fn new(len: usize) -> Option<Dma> {
            let order = order_for(len);
            let phys = crate::mm::frame::alloc_frames(order)?;
            if phys + (4096u64 << order) > 1 << 32 {
                crate::mm::frame::free_frames(phys, order);
                return None;
            }
            unsafe { core::ptr::write_bytes(phys as *mut u8, 0, 4096 << order) };
            Some(Dma { phys, order, len })
        }
        fn bytes(&self) -> &'static mut [u8] {
            unsafe { core::slice::from_raw_parts_mut(self.phys as *mut u8, self.len) }
        }
        fn put(&self, data: &[u8]) {
            self.bytes()[..data.len()].copy_from_slice(data);
        }
        fn put_u64s(&self, v: &[u64]) {
            for (i, x) in v.iter().enumerate() {
                self.bytes()[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes());
            }
        }
        fn free(self) {
            crate::mm::frame::free_frames(self.phys, self.order);
        }
    }

    /// Every buffer of one run. Kept (never freed) once the GPU has been told about them.
    struct Bufs {
        image: Vec<Dma>,
        r3: [Dma; 3],
        sig: Dma,
        bl: Dma,
        booter: Dma,
        meta: Dma,
        libos: Dma,
        logs: [Dma; 3],
        rmargs: Dma,
        shm: Dma,
    }

    fn alloc_all(p: &Plan, f: &Files, rep: &mut String) -> Result<Bufs, String> {
        let mut got: Vec<Dma> = Vec::new();
        let take = |len: usize, what: &str, got: &mut Vec<Dma>| -> Result<Dma, String> {
            match Dma::new(len) {
                Some(d) => {
                    got.push(d);
                    Ok(d)
                },
                None => Err(format!("could not allocate {len:#x} bytes (order {}) below 4 GiB for {what}", order_for(len))),
            }
        };
        let r = (|| -> Result<Bufs, String> {
            // the GSP-RM image, streamed straight from the file into the DMA pieces
            let rng = crate::fs::media::open_range(&f.gsp_path).ok_or("the gsp file went away")?;
            let chunk = 4096usize << p.chunk_order;
            let mut image = Vec::new();
            let mut off = 0u64;
            let mut hs = Sha256::new();
            let t0 = timer::now_us();
            while off < p.image.size {
                let n = ((p.image.size - off) as usize).min(chunk);
                let d = take(n, "the GSP-RM image", &mut got)?;
                if !rng.read_at(p.image.offset + off, d.bytes()) {
                    return Err(format!("read of {} failed at {:#x}", f.gsp_path, p.image.offset + off));
                }
                hs.update(&d.bytes()[..]);
                image.push(d);
                off += n as u64;
            }
            let sha: [u8; 32] = hs.finalize().into();
            rep.push_str(&format!("  {SEC_IMAGE}: {} pieces copied in {} ms, sha256 {}\n", image.len(), (timer::now_us() - t0) / 1000, hex(&sha)));
            if let Some(want) = f.image_sha {
                if want != sha {
                    return Err(format!("the {SEC_IMAGE} copy in RAM does not hash like the file did at plan time"));
                }
            }
            let mut pages = Vec::with_capacity((p.image.size / 4096) as usize);
            for d in &image {
                for k in 0..d.len.div_ceil(4096) {
                    pages.push(d.phys + k as u64 * 4096);
                }
            }
            let r3 = [take(p.radix3[0] as usize, "radix3 L0", &mut got)?, take(p.radix3[1] as usize, "radix3 L1", &mut got)?, take(p.radix3[2] as usize, "radix3 L2", &mut got)?];
            let t = radix3_tables(&pages, r3[1].phys, r3[2].phys);
            for k in 0..3 {
                r3[k].put_u64s(&t[k]);
            }
            let sig = take(align_up(p.sig.size, 256) as usize, "the signature", &mut got)?;
            if !rng.read_at(p.sig.offset, &mut sig.bytes()[..p.sig.size as usize]) {
                return Err(String::from("could not read the GA10x signature section"));
            }
            let bl = take(p.bl.hdr.data_size as usize, "the bootloader", &mut got)?;
            let o = p.bl.hdr.data_offset as usize;
            bl.put(&f.bl[o..o + p.bl.hdr.data_size as usize]);
            let img = booter_image(&f.load, &p.booter, p.sig_idx)?;
            let booter = take(img.len(), "the booter image", &mut got)?;
            booter.put(&img);
            let meta = take(4096, "GspFwWprMeta", &mut got)?;
            let libos = take(4096, "the libos arguments", &mut got)?;
            let logs = [take(LOG_SIZE, "LOGINIT", &mut got)?, take(LOG_SIZE, "LOGINTR", &mut got)?, take(LOG_SIZE, "LOGRM", &mut got)?];
            let rmargs = take(4096, "RMARGS", &mut got)?;
            let shm = take(p.shm.total as usize, "the queues", &mut got)?;
            Ok(Bufs { image, r3, sig, bl, booter, meta, libos, logs, rmargs, shm })
        })();
        if r.is_err() {
            for d in got {
                d.free();
            }
        }
        r
    }

    // ---- register access with a log (as nvfwsec) ----

    struct Hw {
        b: u64,
        log: String,
        quiet: bool,
    }

    #[derive(Clone, Copy)]
    struct Flcn {
        base: u32,
        base2: u32,
        name: &'static str,
        /// SEC2's reset_prep runs in disable too (ga102_sec2_flcn.reset_pmc); the PMC writes
        /// themselves are skipped exactly as nouveau skips them under GSP-RM (no mc subdev).
        reset_pmc: bool,
    }

    const GSP_F: Flcn = Flcn { base: GSP, base2: GSP2, name: "GSP", reset_pmc: false };
    const SEC2_F: Flcn = Flcn { base: SEC2, base2: SEC2_2, name: "SEC2", reset_pmc: true };

    impl Hw {
        fn rd(&self, reg: u32) -> u32 {
            unsafe { rd(self.b, reg) }
        }
        fn note(&mut self, s: &str) {
            self.log.push_str(s);
            self.log.push('\n');
        }
        fn wr(&mut self, reg: u32, v: u32, why: &str) {
            if !self.quiet {
                let old = self.rd(reg);
                self.log.push_str(&format!("    wr {reg:#08x} = {v:#010x} (was {old:#010x})  {why}\n"));
            }
            unsafe { core::ptr::write_volatile((self.b + reg as u64) as *mut u32, v) };
        }
        fn mask(&mut self, reg: u32, mask: u32, val: u32, why: &str) {
            let old = self.rd(reg);
            let v = (old & !mask) | val;
            if !self.quiet {
                self.log.push_str(&format!("    mask {reg:#08x}: {old:#010x} -> {v:#010x}  {why}\n"));
            }
            unsafe { core::ptr::write_volatile((self.b + reg as u64) as *mut u32, v) };
        }
        fn wait(&mut self, reg: u32, us: u64, what: &str, done: impl Fn(u32) -> bool) -> bool {
            let t0 = timer::now_us();
            loop {
                let v = self.rd(reg);
                if done(v) {
                    if !self.quiet {
                        self.log.push_str(&format!("    wait {what}: ok after {} us ({reg:#08x} = {v:#010x})\n", timer::now_us() - t0));
                    }
                    return true;
                }
                if timer::now_us() - t0 > us {
                    self.log.push_str(&format!("    wait {what}: TIMEOUT after {us} us ({reg:#08x} = {v:#010x})\n"));
                    return false;
                }
                unsafe { crate::arch::cpu::pause() };
            }
        }

        // ---- falcon (nouveau falcon/ga102.c, gm200.c, gp102.c) ----

        fn select(&mut self, f: Flcn) -> bool {
            if self.rd(f.base2 + R_BCR_CTRL) & 0x10 != 0 {
                self.wr(f.base2 + R_BCR_CTRL, 0, "BCR_CTRL: select the falcon core (ga102_flcn_select)");
                return self.wait(f.base2 + R_BCR_CTRL, 10_000, "core select valid", |v| v & 1 != 0);
            }
            true
        }
        fn reset_prep(&mut self, f: Flcn) {
            let _ = self.rd(f.base + F_RESET_STATUS);
            let t0 = timer::now_us();
            while self.rd(f.base + F_RESET_STATUS) & 0x8000_0000 == 0 && timer::now_us() - t0 < 150 {
                unsafe { crate::arch::cpu::pause() };
            }
            let v = self.rd(f.base + F_RESET_STATUS);
            self.log.push_str(&format!("    reset_prep {}: RESET_STATUS {v:#010x}\n", f.name));
        }
        fn wait_scrub(&mut self, f: Flcn) -> bool {
            self.mask(f.base + F_MAILBOX0, 0, 0, "touch MAILBOX0 (as nouveau)");
            self.wait(f.base + F_RESET_STATUS, 20_000, "memory scrubbing done", |v| v & 0x1000 == 0)
        }
        fn reset_eng(&mut self, f: Flcn) -> bool {
            self.reset_prep(f);
            self.mask(f.base + F_ENGINE, 1, 1, "ENGINE reset on (gp102_flcn_reset_eng)");
            timer::delay_us(10);
            self.mask(f.base + F_ENGINE, 1, 0, "ENGINE reset off");
            self.wait_scrub(f)
        }
        /// nvkm_falcon_reset = gm200_flcn_disable + gm200_flcn_enable.
        fn reset(&mut self, f: Flcn) -> bool {
            self.note(&format!("  {} reset: disable (gm200_flcn_disable)", f.name));
            if !self.select(f) {
                return false;
            }
            self.mask(f.base + F_ITFEN, 3, 0, "ITFEN off");
            self.wr(f.base + F_IRQMCLR, 0xFFFF_FFFF, "IRQMCLR: mask all falcon interrupts");
            if f.reset_pmc {
                self.reset_prep(f);
                self.note("    (PMC device disable skipped: nouveau has no mc subdev under GSP-RM)");
            }
            if !self.reset_eng(f) {
                return false;
            }
            self.note(&format!("  {} reset: enable (gm200_flcn_enable)", f.name));
            if !self.reset_eng(f) || !self.select(f) || !self.wait_scrub(f) {
                return false;
            }
            let boot0 = self.rd(0);
            self.wr(f.base + F_RM, boot0, "RM = PMC_BOOT_0");
            true
        }
        /// nvkm_falcon_dma_wr + ga102_flcn_dma (256-byte blocks).
        fn dma(&mut self, f: Flcn, phys: u64, src: u32, dst: u32, len: u32, imem: bool) -> bool {
            let (base, off0) = if imem { (phys, src) } else { (phys + src as u64, 0) };
            let cmd = (6 << 8) | if imem { 0x10 | 0x4 } else { 0 };
            self.wr(f.base + F_DMATRFBASE, (base >> 8) as u32, "DMATRFBASE = source >> 8");
            self.wr(f.base + F_DMATRFBASE1, 0, "DMATRFBASE1 = 0");
            self.log.push_str(&format!("    dma {} blocks, cmd {cmd:#x}, {} {dst:#x}..{:#x} from {:#x}+{off0:#x}\n", len / 256, if imem { "IMEM" } else { "DMEM" }, dst + len, base));
            let mut done = 0;
            while done < len {
                unsafe {
                    core::ptr::write_volatile((self.b + (f.base + F_DMATRFMOFFS) as u64) as *mut u32, dst + done);
                    core::ptr::write_volatile((self.b + (f.base + F_DMATRFFBOFFS) as u64) as *mut u32, off0 + done);
                    core::ptr::write_volatile((self.b + (f.base + F_DMATRFCMD) as u64) as *mut u32, cmd);
                }
                self.quiet = true;
                let ok = self.wait(f.base + F_DMATRFCMD, 100_000, "DMA block idle", |v| v & 2 != 0);
                self.quiet = false;
                if !ok {
                    self.log.push_str(&format!("    dma stopped at block {} ({:#x})\n", done / 256, dst + done));
                    return false;
                }
                done += 256;
            }
            true
        }
        /// ga102_gsp_reset: reset_eng, then switch the core to RISC-V.
        fn gsp_riscv_reset(&mut self) -> bool {
            self.note("  GSP reset into RISC-V mode (ga102_gsp_reset)");
            if !self.reset_eng(GSP_F) {
                return false;
            }
            self.mask(GSP2 + R_BCR_CTRL, R_BCR_RISCV, R_BCR_RISCV, "BCR_CTRL |= 0x111: RISC-V core, valid");
            true
        }
        fn riscv_active(&self) -> bool {
            self.rd(GSP2 + R_CPUCTL) & 0x80 != 0
        }
    }

    // ---- the running GSP-RM (queues) ----

    struct Session {
        bar0: u64,
        cmdq: u64,
        msgq: u64,
        cnt: u32,
        seq: u32,
        cmdq_wptr: u32,
        msgq_rptr: u32,
        libos: u64,
        logs: [u64; 3],
        app_version: u32,
        init_done: bool,
        info: Option<StaticInfo>,
        started_us: u64,
    }

    static mut SESSION: Option<Session> = None;

    fn session() -> Option<&'static mut Session> {
        unsafe { (*(&raw mut SESSION)).as_mut() }
    }

    unsafe fn rd32p(a: u64) -> u32 {
        core::ptr::read_volatile(a as *const u32)
    }
    unsafe fn wr32p(a: u64, v: u32) {
        core::ptr::write_volatile(a as *mut u32, v)
    }

    impl Session {
        fn their_cmdq_rptr(&self) -> u32 {
            unsafe { rd32p(self.msgq + RX_READ_PTR as u64) }
        }
        fn their_msgq_wptr(&self) -> u32 {
            unsafe { rd32p(self.msgq + TX_WRITE_PTR as u64) }
        }

        /// r535_gsp_cmdq_push: copy the element into the ring, publish wptr, ring the doorbell.
        fn send(&mut self, hw: &mut Hw, func: u32, payload: &[u8]) -> Result<(), String> {
            let e = rpc_element(func, payload, self.seq)?;
            let n = (e.len() / 4096) as u32;
            let t0 = timer::now_us();
            loop {
                let free = ring_free(self.their_cmdq_rptr() % self.cnt, self.cmdq_wptr, self.cnt);
                if free >= n {
                    break;
                }
                if timer::now_us() - t0 > 2_000_000 {
                    return Err(format!("command queue full for 2 s (GSP rptr {}, our wptr {})", self.their_cmdq_rptr(), self.cmdq_wptr));
                }
                unsafe { crate::arch::cpu::pause() };
            }
            for k in 0..n {
                let slot = (self.cmdq_wptr + k) % self.cnt;
                let dst = self.cmdq + 0x1000 + slot as u64 * 0x1000;
                unsafe { core::ptr::copy_nonoverlapping(e.as_ptr().add(k as usize * 4096), dst as *mut u8, 4096) };
            }
            self.cmdq_wptr = (self.cmdq_wptr + n) % self.cnt;
            fence(Ordering::SeqCst);
            unsafe { wr32p(self.cmdq + TX_WRITE_PTR as u64, self.cmdq_wptr) };
            fence(Ordering::SeqCst);
            hw.log.push_str(&format!("    cmdq <- {} ({func}) seq {} {} page(s), payload {} bytes, checksum {:#010x}; wptr {}\n", rpc_name(func), self.seq, n, payload.len(), le32(&e, 32).unwrap_or(0), self.cmdq_wptr));
            self.seq += 1;
            let q = hw.quiet;
            hw.quiet = true;
            hw.wr(GSP + F_QUEUE_HEAD0, 0, "doorbell");
            hw.quiet = q;
            Ok(())
        }

        /// r535_gsp_msgq_wait / _recv: one message, or None after `deadline` (timer us).
        fn recv(&mut self, deadline: u64) -> Result<Option<Msg>, String> {
            loop {
                let w = self.their_msgq_wptr();
                if w >= self.cnt {
                    return Err(format!("GSP's message write pointer {w} is out of range (queue of {})", self.cnt));
                }
                let used = ring_used(self.msgq_rptr, w, self.cnt);
                if used > 0 {
                    let first = self.msgq + 0x1000 + self.msgq_rptr as u64 * 0x1000;
                    let ec = unsafe { rd32p(first + 40) };
                    if ec == 0 || ec > 16 {
                        return Err(format!("message at slot {} claims {ec} pages", self.msgq_rptr));
                    }
                    if used >= ec {
                        fence(Ordering::SeqCst);
                        let mut raw = vec![0u8; ec as usize * 4096];
                        for k in 0..ec {
                            let slot = (self.msgq_rptr + k) % self.cnt;
                            let src = self.msgq + 0x1000 + slot as u64 * 0x1000;
                            unsafe { core::ptr::copy_nonoverlapping(src as *const u8, raw.as_mut_ptr().add(k as usize * 4096), 4096) };
                        }
                        self.msgq_rptr = (self.msgq_rptr + ec) % self.cnt;
                        fence(Ordering::SeqCst);
                        unsafe { wr32p(self.cmdq + RX_READ_PTR as u64, self.msgq_rptr) };
                        return parse_element(&raw).map(Some);
                    }
                }
                if timer::now_us() > deadline {
                    return Ok(None);
                }
                unsafe { crate::arch::cpu::pause() };
            }
        }
    }

    fn msg_line(m: &Msg) -> String {
        format!(
            "    msgq -> {} ({:#x}) seq {} {} page(s) len {} result {:#x}/{:#x}{}{}\n",
            rpc_name(m.function),
            m.function,
            m.sequence,
            m.elem_count,
            m.length,
            m.rpc_result,
            m.rpc_result_private,
            if m.checksum_ok { "" } else { " CHECKSUM MISMATCH" },
            if m.signature != RPC_SIGNATURE { " (bad signature)" } else { "" }
        )
    }

    /// Run a CPU sequencer GSP-RM asked for (every op logged).
    fn run_sequencer(hw: &mut Hw, s: &Session, data: &[u8]) -> Result<(), String> {
        let ops = parse_sequencer(data)?;
        hw.log.push_str(&format!("    sequencer: {} commands\n", ops.len()));
        for op in ops {
            match op {
                SeqOp::Write { addr, val } => hw.wr(addr, val, "seq REG_WRITE"),
                SeqOp::Modify { addr, mask, val } => hw.mask(addr, mask, val, "seq REG_MODIFY"),
                SeqOp::Poll { addr, mask, val, timeout, .. } => {
                    let us = if timeout == 0 { 4_000_000 } else { (timeout as u64).min(10_000_000) };
                    let _ = hw.rd(addr);
                    hw.wait(addr, us, "seq REG_POLL", move |v| v & mask == val);
                },
                SeqOp::DelayUs(us) => {
                    hw.log.push_str(&format!("    seq DELAY {us} us\n"));
                    timer::delay_us((us as u64).min(1_000_000));
                },
                SeqOp::Store { addr, index } => {
                    let v = hw.rd(addr);
                    hw.log.push_str(&format!("    seq REG_STORE {addr:#08x} = {v:#010x} -> slot {index}\n"));
                },
                SeqOp::CoreReset => {
                    hw.note("    seq CORE_RESET");
                    if !hw.reset(GSP_F) {
                        return Err(String::from("sequencer CORE_RESET: falcon reset timed out"));
                    }
                    hw.mask(GSP + F_FBIF_CTL, 0x80, 0x80, "FBIF_CTL physical");
                    hw.wr(GSP + F_DMACTL, 0, "DMACTL = 0");
                },
                SeqOp::CoreStart => {
                    hw.note("    seq CORE_START");
                    if hw.rd(GSP + F_CPUCTL) & 0x40 != 0 {
                        hw.wr(GSP + F_CPUCTL_ALIAS, 2, "CPUCTL_ALIAS = STARTCPU");
                    } else {
                        hw.wr(GSP + F_CPUCTL, 2, "CPUCTL = STARTCPU");
                    }
                },
                SeqOp::CoreWaitForHalt => {
                    hw.wait(GSP + F_CPUCTL, 2_000_000, "seq core halted", |v| v & 0x10 != 0);
                },
                SeqOp::CoreResume => {
                    hw.note("    seq CORE_RESUME");
                    if !hw.gsp_riscv_reset() {
                        return Err(String::from("sequencer CORE_RESUME: GSP reset timed out"));
                    }
                    hw.wr(GSP + F_MAILBOX0, s.libos as u32, "MAILBOX0 = libos args lo");
                    hw.wr(GSP + F_MAILBOX1, (s.libos >> 32) as u32, "MAILBOX1 = libos args hi");
                    if hw.rd(SEC2 + F_CPUCTL) & 0x40 != 0 {
                        hw.wr(SEC2 + F_CPUCTL_ALIAS, 2, "SEC2 CPUCTL_ALIAS = STARTCPU");
                    } else {
                        hw.wr(SEC2 + F_CPUCTL, 2, "SEC2 CPUCTL = STARTCPU");
                    }
                    if !hw.wait(REG_SEC2_RESUME_DONE, 2_000_000, "SEC2 resume (0x1180f8 bit 26)", |v| v & 0x0400_0000 != 0) {
                        return Err(String::from("sequencer CORE_RESUME: SEC2 timed out"));
                    }
                    let mb0 = hw.rd(SEC2 + F_MAILBOX0);
                    if mb0 != 0 {
                        return Err(format!("sequencer CORE_RESUME: SEC2 MAILBOX0 {mb0:#x}"));
                    }
                    hw.wr(GSP + F_OS, s.app_version, "GSP OS = appVersion");
                    if !hw.riscv_active() {
                        return Err(String::from("sequencer CORE_RESUME: RISC-V not active"));
                    }
                },
            }
        }
        Ok(())
    }

    /// Wait for `func` (handling every other message on the way, as r535_gsp_msg_recv).
    fn wait_for(hw: &mut Hw, s: &mut Session, func: u32, us: u64) -> Result<Msg, String> {
        wait_msg(hw, s, func, us, true)
    }

    /// Log one asynchronous message (an event GSP-RM sent on its own).
    fn event_line(hw: &mut Hw, m: &Msg) {
        match m.function {
            EV_OS_ERROR_LOG => {
                let x = le32(&m.data, 0).unwrap_or(0);
                let t = m.data.get(12..268).map(cstr).unwrap_or_default();
                hw.log.push_str(&format!("      Xid {x}: {t}\n"));
            },
            EV_UCODE_LIBOS_PRINT => {
                let t: String = m.data.iter().take(512).map(|&c| if (0x20..0x7F).contains(&c) || c == b'\n' { c as char } else { '.' }).collect();
                hw.log.push_str(&format!("      libos print: {t}\n"));
            },
            EV_RC_TRIGGERED => {
                // rpc_rc_triggered_v17_02: nv2080EngineType, chid, exceptType, scope
                let (e, c, x, sc) = (le32(&m.data, 0).unwrap_or(0), le32(&m.data, 4).unwrap_or(0), le32(&m.data, 8).unwrap_or(0), le32(&m.data, 12).unwrap_or(0));
                hw.log.push_str(&format!("      ROBUST CHANNEL ERROR: engine {e}, chid {c}, exception {x} (Xid), scope {sc}\n"));
            },
            _ => {
                let n = m.data.len().min(64);
                hw.log.push_str(&format!("      data[..{n}]: {}\n", hex(&m.data[..n])));
            },
        }
    }

    /// Wait for `func`; `strict` turns a non-zero rpc_result into an error (otherwise the caller
    /// decodes the reply's own status word).
    fn wait_msg(hw: &mut Hw, s: &mut Session, func: u32, us: u64, strict: bool) -> Result<Msg, String> {
        let deadline = timer::now_us() + us;
        let mut seen = 0u32;
        loop {
            // bounded even when messages never stop coming (recv only checks the clock when idle)
            seen += 1;
            if seen > 20_000 || timer::now_us() > deadline + 2_000_000 {
                return Err(format!("gave up waiting for {} after {seen} other messages", rpc_name(func)));
            }
            let Some(m) = s.recv(deadline)? else {
                return Err(format!("no {} within {} s (GSP RISC-V {}, msgq wptr {}, our rptr {})", rpc_name(func), us / 1_000_000, if hw.riscv_active() { "active" } else { "NOT active" }, s.their_msgq_wptr(), s.msgq_rptr));
            };
            hw.log.push_str(&msg_line(&m));
            if m.function == func {
                if strict && m.rpc_result != 0 {
                    return Err(format!("{} failed: rpc_result {:#x}", rpc_name(func), m.rpc_result));
                }
                return Ok(m);
            }
            if m.rpc_result != 0 {
                hw.log.push_str(&format!("      (rpc_result {:#x} for {})\n", m.rpc_result, rpc_name(m.function)));
            }
            match m.function {
                EV_RUN_CPU_SEQUENCER => run_sequencer(hw, s, &m.data)?,
                _ => event_line(hw, &m),
            }
        }
    }

    // ---- the session for later stages (nvbar1 = `gpu gsp fbfix`, nvcompute = `gpu compute`) ----

    /// BAR0 and GSP-RM's static info, when a session of this boot answered GSP_INIT_DONE.
    pub fn live() -> Option<(u64, StaticInfo)> {
        let s = session()?;
        if !s.init_done {
            return None;
        }
        Some((s.bar0, s.info.clone()?))
    }

    /// One RPC on the running session: send `payload` as `func` and wait up to `us` for the
    /// reply (other messages on the way are logged into `log`). The reply comes back even when
    /// its rpc_result is not 0, so the caller can name RM's status.
    pub fn rpc(func: u32, payload: &[u8], us: u64, log: &mut String) -> Result<Msg, String> {
        let s = session().ok_or("GSP-RM is not running in this boot (gpu fwsec run yes, gpu gsp run yes)")?;
        if !s.init_done {
            return Err(String::from("GSP-RM never reported GSP_INIT_DONE"));
        }
        let mut hw = Hw { b: s.bar0, log: String::new(), quiet: false };
        let r = s.send(&mut hw, func, payload).and_then(|_| wait_msg(&mut hw, s, func, us, false));
        if let Ok(m) = &r {
            hw.log.push_str(&msg_line(m));
        }
        log.push_str(&hw.log);
        r
    }

    /// Log whatever GSP-RM sent on its own (non-blocking): robust-channel errors, MMU faults, Xids.
    pub fn drain(log: &mut String) -> u32 {
        let Some(s) = session() else { return 0 };
        let mut hw = Hw { b: s.bar0, log: String::new(), quiet: false };
        let mut n = 0;
        while let Ok(Some(m)) = s.recv(timer::now_us()) {
            hw.log.push_str(&msg_line(&m));
            event_line(&mut hw, &m);
            n += 1;
            if n > 256 {
                break;
            }
        }
        log.push_str(&hw.log);
        n
    }

    /// The data drive report writer (media/data or media/lingdata), shared with the later stages.
    pub fn save_report(name: &str, data: &[u8]) -> Option<String> {
        save(name, data)
    }

    /// The libos log buffers: put pointer, non-empty extent, a hex dump of the start.
    fn log_dump(rep: &mut String, logs: [u64; 3], save_raw: bool) {
        for (k, name) in LOG_NAMES.iter().enumerate() {
            let b = unsafe { core::slice::from_raw_parts(logs[k] as *const u8, LOG_SIZE) };
            let put = u64::from_le_bytes(b[0..8].try_into().unwrap());
            let data = 8 + (LOG_SIZE / 4096) * 8;
            let last = b[data..].iter().rposition(|&c| c != 0).map(|i| i + data + 1).unwrap_or(data);
            rep.push_str(&format!("  {name}: put {put:#x}, data {:#x}..{last:#x} non-empty\n", data));
            let end = last.min(data + 512);
            for (i, c) in b[data..end].chunks(32).enumerate() {
                rep.push_str(&format!("    +{:05x}: {}\n", data + i * 32, hex(c)));
            }
            if save_raw {
                let fname = format!("gsp-{}.bin", name.to_ascii_lowercase());
                match save(&fname, b) {
                    Some(p) => rep.push_str(&format!("    raw buffer saved to {p}\n")),
                    None => rep.push_str("    (could not save the raw buffer)\n"),
                }
            }
        }
    }

    fn run(g: &Gpu) -> String {
        let (p, f, mut rep) = match read_plan(g, true) {
            Ok(x) => x,
            Err(e) => return format!("gpu gsp run: {e}\n"),
        };
        if session().is_some() {
            return format!("{rep}gpu gsp run: REFUSED. GSP-RM was already started by this boot of LingOS (see `gpu gsp status`).\n");
        }
        if !p.blockers.is_empty() {
            rep.push_str("gpu gsp run: REFUSED:\n");
            for b in &p.blockers {
                rep.push_str(&format!("  - {b}\n"));
            }
            return rep;
        }
        let need = p.total_buffer_bytes() + (64 << 20);
        let free = crate::mm::frame::free_frame_count() as u64 * 4096;
        if free < need {
            return format!("{rep}gpu gsp run: REFUSED. {} MiB free frames, needs {} MiB (with 64 MiB to spare).\n", free >> 20, need >> 20);
        }
        rep.push_str("\nRUN (gpu gsp run yes)\n");
        let Some(path) = save("gsp-report.txt", rep.as_bytes()) else {
            return format!("{rep}gpu gsp run: REFUSED. Could not write the report to media/data or media/lingdata; it must be on the drive before the GPU is touched.\n");
        };
        rep.push_str(&format!("  plan saved to {path} before any GPU write\n"));
        crate::console_write(b"gpu gsp: plan saved; copying the GSP-RM image to RAM...\n");

        // 2. buffers (no GPU access)
        let bufs = match alloc_all(&p, &f, &mut rep) {
            Ok(b) => b,
            Err(e) => {
                rep.push_str(&format!("  {e}\noutcome: NOT STARTED (nothing was written to the GPU; buffers freed)\n"));
                let _ = save("gsp-report.txt", rep.as_bytes());
                return rep;
            },
        };
        let l = &p.layout;
        let meta_addrs = MetaAddrs { radix3_l0: bufs.r3[0].phys, bootloader: bufs.bl.phys, signature: bufs.sig.phys, signature_size: bufs.sig.len as u64 };
        let meta = wpr_meta(l, &p.bl, &meta_addrs);
        bufs.meta.put(&meta);
        let regions = [(LOG_NAMES[0], bufs.logs[0].phys, LOG_SIZE as u64), (LOG_NAMES[1], bufs.logs[1].phys, LOG_SIZE as u64), (LOG_NAMES[2], bufs.logs[2].phys, LOG_SIZE as u64), ("RMARGS", bufs.rmargs.phys, 4096)];
        bufs.libos.put(&libos_args(&regions));
        for d in &bufs.logs {
            log_ptes(d.bytes(), d.phys);
        }
        shm_init(bufs.shm.bytes(), bufs.shm.phys, &p.shm);
        bufs.rmargs.put(&rmargs(bufs.shm.phys, &p.shm));
        fence(Ordering::SeqCst);
        rep.push_str("  buffers (physical):\n");
        rep.push_str(&format!("    image pieces {:#x}.. ({} x order {}), radix3 L0 {:#x} L1 {:#x} L2 {:#x}\n", bufs.image[0].phys, bufs.image.len(), bufs.image[0].order, bufs.r3[0].phys, bufs.r3[1].phys, bufs.r3[2].phys));
        rep.push_str(&format!("    signature {:#x}, bootloader {:#x}, booter {:#x}, WPR meta {:#x}, libos {:#x}\n", bufs.sig.phys, bufs.bl.phys, bufs.booter.phys, bufs.meta.phys, bufs.libos.phys));
        rep.push_str(&format!("    LOGINIT {:#x}, LOGINTR {:#x}, LOGRM {:#x}, RMARGS {:#x}, queues {:#x} (cmdq {:#x}, msgq {:#x})\n", bufs.logs[0].phys, bufs.logs[1].phys, bufs.logs[2].phys, bufs.rmargs.phys, bufs.shm.phys, bufs.shm.phys + p.shm.cmdq_off, bufs.shm.phys + p.shm.msgq_off));
        rep.push_str("  GspFwWprMeta:\n");
        for (k, name) in WPR_META_FIELDS.iter().enumerate() {
            rep.push_str(&format!("    {name:<26} {:#x}\n", u64::from_le_bytes(meta[k * 8..k * 8 + 8].try_into().unwrap())));
        }
        // from here the GPU knows about the buffers: they are never freed
        unsafe {
            *(&raw mut SESSION) = Some(Session {
                bar0: g.bar0,
                cmdq: bufs.shm.phys + p.shm.cmdq_off,
                msgq: bufs.shm.phys + p.shm.msgq_off,
                cnt: p.shm.cnt,
                seq: 0,
                cmdq_wptr: 0,
                msgq_rptr: 0,
                libos: bufs.libos.phys,
                logs: [bufs.logs[0].phys, bufs.logs[1].phys, bufs.logs[2].phys],
                app_version: p.bl.app_version,
                init_done: false,
                info: None,
                started_us: timer::now_us(),
            });
        }
        let s = session().unwrap();
        let mut hw = Hw { b: g.bar0, log: String::new(), quiet: false };
        let t0 = timer::now_us();

        // 3. PCI: bus master on, INTx off
        let cmd = g.loc.read32(0x04);
        let want = (cmd & 0xFFFF) | 0x4 | 0x400;
        if want != cmd & 0xFFFF {
            pci::write32(g.loc.bus, g.loc.device, g.loc.function, 0x04, want);
            hw.log.push_str(&format!("  PCI command {:#06x} -> {:#06x} (bus master on, INTx disabled)\n", cmd & 0xFFFF, g.loc.read32(0x04) & 0xFFFF));
        }

        // 4. the RPCs GSP-RM reads when it comes up (r535_gsp_oneinit)
        hw.note("  queue the boot RPCs");
        let si = system_info(g.bar0, g.bar1, bar3(g), g.loc.bus, g.loc.device, g.loc.function);
        let mut ok = s.send(&mut hw, FN_GSP_SET_SYSTEM_INFO, &si).and_then(|_| s.send(&mut hw, FN_SET_REGISTRY, &registry())).map_err(|e| hw.log.push_str(&format!("    {e}\n"))).is_ok();

        // 5. GSP into RISC-V mode, libos args in its mailboxes
        if ok {
            ok = hw.gsp_riscv_reset();
        }
        if ok {
            hw.wr(GSP + F_MAILBOX0, bufs.libos.phys as u32, "GSP MAILBOX0 = libos args lo");
            hw.wr(GSP + F_MAILBOX1, (bufs.libos.phys >> 32) as u32, "GSP MAILBOX1 = libos args hi");
        }

        // 6. booter_load on SEC2 (nvkm_falcon_fw_boot with ga102_flcn_fw)
        let mut verdict = String::new();
        if ok {
            ok = hw.reset(SEC2_F);
        }
        if ok {
            hw.note("  SEC2 load (ga102_flcn_fw_load)");
            hw.mask(SEC2 + F_FBIF_CTL, 0x80, 0x80, "FBIF_CTL: physical DMA without a context");
            hw.wr(SEC2 + F_DMACTL, 0, "DMACTL = 0");
            hw.mask(SEC2 + F_FBIF_TRANSCFG0, 0x0001_0007, (1 << 2) | 1, "FBIF_TRANSCFG(0): physical, coherent sysmem");
            let bt = &p.booter;
            ok = hw.dma(SEC2_F, bufs.booter.phys, bt.imem_src(), 0, bt.imem_size(), true) && hw.dma(SEC2_F, bufs.booter.phys, bt.dmem_src(), 0, bt.dmem_size(), false);
        }
        if ok {
            hw.note("  SEC2 boot (ga102_flcn_fw_boot + gm200_flcn_fw_boot)");
            let bt = &p.booter;
            hw.wr(SEC2_2 + R_BROM_PARAADDR0, bt.dmem_sign(), "BROM PARAADDR(0) = signature offset in DMEM");
            hw.wr(SEC2_2 + R_BROM_ENGIDMASK, bt.engine_id, "BROM ENGIDMASK");
            hw.wr(SEC2_2 + R_BROM_UCODE_ID, bt.ucode_id, "BROM CURR_UCODE_ID");
            hw.wr(SEC2_2 + R_BROM_MOD_SEL, 1, "BROM MOD_SEL = RSA3K");
            hw.wr(SEC2 + F_MAILBOX0, bufs.meta.phys as u32, "MAILBOX0 = GspFwWprMeta lo");
            hw.wr(SEC2 + F_MAILBOX1, (bufs.meta.phys >> 32) as u32, "MAILBOX1 = GspFwWprMeta hi");
            hw.wr(SEC2 + F_BOOTVEC, bt.boot_addr(), "BOOTVEC = app[0].offset");
            hw.wr(SEC2 + F_CPUCTL, 2, "CPUCTL = STARTCPU");
            ok = hw.wait(SEC2 + F_CPUCTL, 3_000_000, "SEC2 halted", |v| v & 0x10 != 0);
            let (m0, m1) = (hw.rd(SEC2 + F_MAILBOX0), hw.rd(SEC2 + F_MAILBOX1));
            hw.log.push_str(&format!("    SEC2 MAILBOX0 {m0:#010x} (0 = booter OK), MAILBOX1 {m1:#010x}\n"));
            if ok && m0 != 0 {
                ok = false;
                verdict = format!("FAILED: booter_load returned MAILBOX0 {m0:#x}");
            }
        }
        // 7. appVersion, RISC-V check, WPR2
        if ok {
            hw.wr(GSP + F_OS, p.bl.app_version, "GSP OS = appVersion (r535_gsp_booter_load)");
            let (lo, hi) = (hw.rd(REG_WPR2_LO), hw.rd(REG_WPR2_HI));
            hw.log.push_str(&format!("    WPR2 now lo {lo:#010x} hi {hi:#010x} -> {:#x}..{:#x} (planned start {:#x})\n", nvfwsec::wpr2_addr(lo), nvfwsec::wpr2_addr(hi), l.wpr2_addr));
            if !hw.riscv_active() {
                ok = false;
                verdict = String::from("FAILED: the booter returned 0 but the GSP RISC-V core is not active");
            }
        }
        rep.push_str(&hw.log);
        hw.log.clear();
        rep.push_str(&format!("  booter stage done after {} ms\n", (timer::now_us() - t0) / 1000));
        let _ = save("gsp-report.txt", rep.as_bytes());

        // 8. GSP_INIT_DONE
        if ok {
            crate::console_write(b"gpu gsp: booter done, waiting for GSP-RM (up to 20 s)...\n");
            hw.note("  wait for GSP_INIT_DONE");
            match wait_for(&mut hw, s, EV_GSP_INIT_DONE, 20_000_000) {
                Ok(_) => {
                    s.init_done = true;
                    hw.log.push_str(&format!("    GSP-RM is up after {} ms\n", (timer::now_us() - t0) / 1000));
                },
                Err(e) => {
                    ok = false;
                    verdict = format!("FAILED: {e}");
                },
            }
        }
        // 9. a real round trip
        if ok {
            hw.note("  GET_GSP_STATIC_INFO");
            let r = s.send(&mut hw, FN_GET_GSP_STATIC_INFO, &vec![0u8; STATIC_INFO_SIZE]).and_then(|_| wait_for(&mut hw, s, FN_GET_GSP_STATIC_INFO, 5_000_000));
            match r.and_then(|m| parse_static_info(&m.data)) {
                Ok(info) => {
                    hw.log.push_str("  static info:\n");
                    hw.log.push_str(&info.report());
                    s.info = Some(info);
                },
                Err(e) => {
                    ok = false;
                    verdict = format!("GSP-RM booted (INIT_DONE) but GET_GSP_STATIC_INFO failed: {e}");
                },
            }
        }
        // drain anything else that is already there (non-blocking)
        if s.init_done {
            while let Ok(Some(m)) = s.recv(timer::now_us()) {
                hw.log.push_str(&msg_line(&m));
            }
        }
        rep.push_str(&hw.log);
        rep.push_str(&format!("  sequence took {} ms\n", (timer::now_us() - t0) / 1000));
        rep.push_str("after:\n");
        rep.push_str(&state(g));
        rep.push_str("libos logs:\n");
        log_dump(&mut rep, s.logs, true);
        if verdict.is_empty() {
            verdict = if ok { String::from("SUCCESS: GSP-RM 535.113.01 is running and answered GET_GSP_STATIC_INFO") } else { String::from("FAILED: a step timed out (see above); no further writes were made") };
        }
        rep.push_str(&format!("outcome: {verdict}\n"));
        rep.push_str("  (DMA buffers stay allocated: GSP-RM may still read or write them. A failed run needs a full power-off before the next try.)\n");
        match save("gsp-report.txt", rep.as_bytes()) {
            Some(p) => rep.push_str(&format!("report saved to {p}\n")),
            None => rep.push_str("could not save the final report\n"),
        }
        rep
    }

    fn status(g: &Gpu) -> String {
        let mut s = String::from("GSP status (read-only)\n");
        s.push_str(&state(g));
        match session() {
            None => s.push_str("no GSP-RM session in this boot of LingOS (`gpu gsp plan`, then `gpu gsp run yes`)\n"),
            Some(x) => {
                let _ = x.bar0;
                s.push_str(&format!(
                    "session: started {} s ago, INIT_DONE {}, cmdq wptr {} (GSP read {}), msgq rptr {} (GSP wrote {}), {} RPCs sent\n",
                    (timer::now_us() - x.started_us) / 1_000_000,
                    if x.init_done { "yes" } else { "no" },
                    x.cmdq_wptr,
                    x.their_cmdq_rptr(),
                    x.msgq_rptr,
                    x.their_msgq_wptr(),
                    x.seq
                ));
                if let Some(i) = &x.info {
                    s.push_str(&i.report());
                }
                s.push_str("libos logs:\n");
                log_dump(&mut s, x.logs, false);
            },
        }
        s
    }

    fn static_info(g: &Gpu) -> String {
        let _ = g;
        let Some(s) = session() else { return String::from("gpu gsp static: GSP-RM is not running (gpu gsp run yes)\n") };
        if !s.init_done {
            return String::from("gpu gsp static: GSP-RM never reported INIT_DONE\n");
        }
        let mut hw = Hw { b: s.bar0, log: String::new(), quiet: false };
        let r = s.send(&mut hw, FN_GET_GSP_STATIC_INFO, &vec![0u8; STATIC_INFO_SIZE]).and_then(|_| wait_for(&mut hw, s, FN_GET_GSP_STATIC_INFO, 5_000_000)).and_then(|m| parse_static_info(&m.data));
        match r {
            Ok(i) => {
                let t = i.report();
                s.info = Some(i);
                format!("{}{}", hw.log, t)
            },
            Err(e) => format!("{}gpu gsp static: {e}\n", hw.log),
        }
    }

    /// `gpu gsp ...`
    pub fn command(arg: &str) -> String {
        let Some(g) = nvgpu::probe().first() else { return String::from("gpu gsp: no NVIDIA GPU\n") };
        let mut it = arg.split_whitespace();
        match (it.next(), it.next()) {
            (Some("status") | None, _) => status(g),
            (Some("plan"), _) => match read_plan(g, true) {
                Ok((p, _, mut s)) => {
                    if p.blockers.is_empty() {
                        s.push_str("ready: `gpu gsp run yes` would proceed.\n");
                    } else {
                        s.push_str("`gpu gsp run yes` would REFUSE:\n");
                        for b in &p.blockers {
                            s.push_str(&format!("  - {b}\n"));
                        }
                    }
                    s.push_str(&p.steps());
                    s + "(plan only: nothing was written to the GPU)\n"
                },
                Err(e) => format!("gpu gsp plan: {e}\n"),
            },
            (Some("run"), Some("yes")) => run(g),
            (Some("run"), _) => match read_plan(g, false) {
                Ok((p, _, _)) => format!("{}To do it: gpu gsp run yes\n", p.steps()),
                Err(e) => format!("gpu gsp run: {e}\n"),
            },
            (Some("static"), _) => static_info(g),
            (Some("fbfix"), _) => crate::drivers::nvbar1::command(arg.trim().strip_prefix("fbfix").unwrap_or("")),
            _ => String::from("usage: gpu gsp status | gpu gsp plan | gpu gsp run [yes] | gpu gsp static | gpu gsp fbfix [status|plan|run yes]\n"),
        }
    }
}
