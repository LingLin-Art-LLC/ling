//! NVIDIA GSP compute driver, stage 4 (x86-64, GA10x): on top of a running GSP-RM session
//! (stage 3), create our own RM objects, a GPU virtual address space, a GPFIFO channel on the
//! graphics/compute runlist with AMPERE_COMPUTE_B bound, and launch a first CUDA kernel.
//!
//! The sequence is nouveau r535's (Linux v6.8, MIT):
//!  - subdev/gsp/r535.c r535_gsp_client_ctor / r535_gsp_device_ctor / r535_gsp_subdevice_ctor
//!    (NV01_ROOT, NV01_DEVICE_0, NV20_SUBDEVICE_0 over GSP_RM_ALLOC), r535_gsp_rpc_rm_free;
//!  - subdev/mmu/r535.c r535_mmu_promote_vmm: FERMI_VASPACE_A, then
//!    NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES with our PD3/PD2/PD1 (we own the page
//!    tables, RM owns the 512 MiB at 4 GiB below our PD1);
//!  - engine/fifo/r535.c r535_fifo_runl_ctor (GET_DEVICE_INFO_TABLE, CE_GET_FAULT_METHOD_BUFFER_
//!    SIZE on RM's internal subdevice), r535_chan_ramfc_write (AMPERE_CHANNEL_GPFIFO_A with
//!    NV_CHANNEL_ALLOC_PARAMS, then NVA06F_CTRL_CMD_BIND + NVA06F_CTRL_CMD_GPFIFO_SCHEDULE);
//!  - engine/gr/r535.c r535_gr_oneinit (the golden-context channel: context buffer sizes from
//!    INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO, NV2080_CTRL_CMD_GPU_PROMOTE_CTX, one 3D
//!    object to make RM build the golden image, then free both) and r535_gr_chan_new /
//!    r535_gr_promote_ctx for the real channel; r535_gr_obj_ctor for the compute object;
//!  - fifo/chan.c + mmu/vmmgv100.c: the instance block gets zeroed and joined (PDB) before the
//!    channel RPC; vfn/ga100.c: the usermode doorbell at BAR0 0xbb0090; fifo/r535.c
//!    r535_chan_doorbell_handle = runlist << 16 | chid (RM's GET_WORK_SUBMIT_TOKEN is asked too).
//! Not in nouveau (its kernel stops at the channel; the user-space driver builds QMDs), taken
//! from NVIDIA's MIT class headers (open-gpu-doc): clc7c0.h (AMPERE_COMPUTE_B methods),
//! clc7c0qmd.h (QMD V03_00 bit positions), clc56f.h (host semaphore methods, GP entry format).
//!
//! The kernel is a hand-written PTX file (nvcompute_probe.ptx) assembled by CUDA 12.8 ptxas for
//! sm_86; the cubin is embedded and parsed here (.text.<k>, .nv.info.<k> parameter bank,
//! .nv.constant0.<k>, register count from the .text section's sh_info). The same PTX for sm_89
//! was run on the dev box's RTX 4090 with the CUDA driver API (expected output + the driver's
//! constant bank 0 contents, which is where c[0x0][0x118] = 0 below comes from).
//!
//! Commands: `gpu compute status` (reads only), `gpu compute plan` (RM reads only: three
//! GSP_RM_CONTROL queries on RM's internal subdevice, no GPU register writes), `gpu compute run
//! yes` (saves media/data/nvidia/compute-report.txt before acting).

use super::nvgsp::align_up;
use super::nvrm::{self, CtxBuf, Mem};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

// ---- the kernel ------------------------------------------------------------------------------

pub const PROBE_CUBIN: &[u8] = include_bytes!("nvcompute_probe.sm86.cubin");
pub const PROBE_PTX: &str = include_str!("nvcompute_probe.ptx");
pub const PROBE_NAME: &str = "ling_probe";
pub const PROBE_THREADS: u32 = 32;
pub const PROBE_MAGIC: u32 = 0x4C49_4E47; // "LING"

/// What the probe kernel must leave in the result buffer: out[t] = t * 3 + 7, out[32] = magic.
pub fn probe_expected() -> Vec<u32> {
    let mut v: Vec<u32> = (0..PROBE_THREADS).map(|t| t * 3 + 7).collect();
    v.push(PROBE_MAGIC);
    v
}

fn le16(b: &[u8], o: usize) -> Result<u16, String> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| format!("cubin: offset {o:#x} past the end"))
}
fn le32(b: &[u8], o: usize) -> Result<u32, String> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| format!("cubin: offset {o:#x} past the end"))
}
fn le64(b: &[u8], o: usize) -> Result<u64, String> {
    Ok(le32(b, o)? as u64 | (le32(b, o + 4)? as u64) << 32)
}

#[derive(Clone, Debug, PartialEq)]
pub struct KParam {
    pub ordinal: u16,
    pub offset: u16,
    pub size: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Kernel {
    pub name: String,
    pub sm: u32,
    pub text: Vec<u8>,
    pub regs: u32,
    pub barriers: u32,
    pub shared: u32,
    /// .nv.constant0.<k>: its size and initial contents (driver area + parameters).
    pub cbuf0: Vec<u8>,
    /// EIATTR_PARAM_CBANK: where the parameters start in constant bank 0, and their size.
    pub param_base: u16,
    pub param_size: u16,
    pub params: Vec<KParam>,
}

/// Parse a CUDA cubin (ELF64) for kernel `name`.
pub fn parse_cubin(b: &[u8], name: &str) -> Result<Kernel, String> {
    if b.get(0..4) != Some(b"\x7fELF") || b.get(4) != Some(&2) {
        return Err(String::from("cubin: not an ELF64 file"));
    }
    let flags = le32(b, 0x30)?;
    let shoff = le64(b, 0x28)? as usize;
    let shentsize = le16(b, 0x3A)? as usize;
    let shnum = le16(b, 0x3C)? as usize;
    let shstrndx = le16(b, 0x3E)? as usize;
    if shentsize != 64 || shnum == 0 || shnum > 256 {
        return Err(format!("cubin: {shnum} sections of {shentsize} bytes"));
    }
    let sh = |i: usize| -> Result<(u32, u32, u64, u64, u64, u32), String> {
        let o = shoff + i * 64;
        Ok((le32(b, o)?, le32(b, o + 4)?, le64(b, o + 8)?, le64(b, o + 0x18)?, le64(b, o + 0x20)?, le32(b, o + 0x2C)?))
    };
    let (_, _, _, str_off, _, _) = sh(shstrndx)?;
    let sname = |n: u32| -> String {
        let s = str_off as usize + n as usize;
        let e = b[s.min(b.len())..].iter().position(|&c| c == 0).map(|p| s + p).unwrap_or(b.len());
        String::from_utf8_lossy(&b[s.min(e)..e]).into_owned()
    };
    let mut text = None;
    let mut info = None;
    let mut cb0 = None;
    let mut shared = 0u32;
    for i in 0..shnum {
        let (n, _ty, fl, off, size, sinfo) = sh(i)?;
        let nm = sname(n);
        let data = || b.get(off as usize..(off + size) as usize).map(|d| d.to_vec()).ok_or_else(|| format!("cubin: section {nm} past the end"));
        if nm == format!(".text.{name}") {
            text = Some((data()?, fl, sinfo));
        } else if nm == format!(".nv.info.{name}") {
            info = Some(data()?);
        } else if nm == format!(".nv.constant0.{name}") {
            cb0 = Some(data()?);
        } else if nm == format!(".nv.shared.{name}") {
            shared = size as u32;
        }
    }
    let (text, tflags, tinfo) = text.ok_or_else(|| format!("cubin: no .text.{name}"))?;
    let info = info.ok_or_else(|| format!("cubin: no .nv.info.{name}"))?;
    let cbuf0 = cb0.ok_or_else(|| format!("cubin: no .nv.constant0.{name}"))?;
    let mut k = Kernel {
        name: String::from(name),
        sm: (flags & 0xFF) as u32,
        text,
        regs: tinfo >> 24,
        barriers: ((tflags >> 20) & 0x7F) as u32,
        shared,
        cbuf0,
        param_base: 0,
        param_size: 0,
        params: Vec::new(),
    };
    // .nv.info records: format byte (1 NVAL, 2 BVAL, 3 HVAL, 4 SVAL), attribute byte, then a u16
    // (the value for HVAL, the payload size for SVAL)
    let mut o = 0;
    let mut have_cbank = false;
    while o + 4 <= info.len() {
        let (fmt, attr, v) = (info[o], info[o + 1], le16(&info, o + 2)? as usize);
        o += 4;
        if fmt != 4 {
            continue;
        }
        let p = &info[o..(o + v).min(info.len())];
        match attr {
            0x0A if p.len() >= 8 => {
                // EIATTR_PARAM_CBANK: symbol, offset u16, size u16
                k.param_base = le16(p, 4)?;
                k.param_size = le16(p, 6)?;
                have_cbank = true;
            },
            0x17 if p.len() >= 12 => {
                // EIATTR_KPARAM_INFO: index u32, ordinal u16, offset u16, flags u32 (size = 31:18)
                let fl = le32(p, 8)?;
                k.params.push(KParam { ordinal: le16(p, 4)?, offset: le16(p, 6)?, size: (fl >> 18) as u16 });
            },
            _ => {},
        }
        o += v;
    }
    if !have_cbank {
        return Err(String::from("cubin: no EIATTR_PARAM_CBANK (where do the parameters go?)"));
    }
    k.params.sort_by_key(|p| p.ordinal);
    if k.regs == 0 || k.regs > 255 {
        return Err(format!("cubin: register count {}", k.regs));
    }
    if k.cbuf0.len() < k.param_base as usize + k.param_size as usize {
        return Err(String::from("cubin: parameters run past .nv.constant0"));
    }
    Ok(k)
}

// ---- QMD V03_00 (clc7c0qmd.h) ----------------------------------------------------------------

pub const QMD_SIZE: usize = 256;

/// MW(hi:lo) on the 2048-bit QMD.
pub fn qmd_set(q: &mut [u8; QMD_SIZE], hi: u32, lo: u32, v: u64) {
    let w = hi - lo + 1;
    assert!(w <= 64 && hi < 2048);
    for i in 0..w {
        let bit = lo + i;
        let (byte, sh) = ((bit / 8) as usize, bit % 8);
        if (v >> i) & 1 != 0 {
            q[byte] |= 1 << sh;
        } else {
            q[byte] &= !(1 << sh);
        }
    }
}
pub fn qmd_get(q: &[u8; QMD_SIZE], hi: u32, lo: u32) -> u64 {
    let mut v = 0u64;
    for i in 0..(hi - lo + 1) {
        let bit = lo + i;
        if q[(bit / 8) as usize] >> (bit % 8) & 1 != 0 {
            v |= 1 << i;
        }
    }
    v
}

/// gv100_sm_config_smem_size (the SM's shared-memory carve-out in 4 KiB units + 1).
pub fn sm_config_smem(size: u32) -> u64 {
    let s = if size > 64 << 10 {
        96 << 10
    } else if size > 32 << 10 {
        64 << 10
    } else if size > 16 << 10 {
        32 << 10
    } else if size > 8 << 10 {
        16 << 10
    } else {
        8 << 10
    };
    (s / 4096 + 1) as u64
}

#[derive(Clone, Copy, Debug)]
pub struct Launch {
    pub program_va: u64,
    pub cbuf0_va: u64,
    pub cbuf0_size: u32,
    pub grid: [u32; 3],
    pub block: [u32; 3],
    pub regs: u32,
    pub barriers: u32,
    pub shared: u32,
    pub release_va: u64,
    pub release_payload: u32,
    pub sass_version: u32,
}

/// The QMD fields this launch sets: (name, hi, lo, value). Bit positions from clc7c0qmd.h.
pub fn qmd_fields(l: &Launch) -> Vec<(&'static str, u32, u32, u64)> {
    let smem = align_up(l.shared as u64, 256);
    vec![
        ("QMD_GROUP_ID", 133, 128, 0x3F),
        ("SM_GLOBAL_CACHING_ENABLE", 134, 134, 1),
        ("INVALIDATE_TEXTURE_HEADER_CACHE", 186, 186, 1),
        ("INVALIDATE_TEXTURE_SAMPLER_CACHE", 187, 187, 1),
        ("INVALIDATE_TEXTURE_DATA_CACHE", 188, 188, 1),
        ("INVALIDATE_SHADER_DATA_CACHE", 189, 189, 1),
        ("INVALIDATE_INSTRUCTION_CACHE", 190, 190, 1),
        ("INVALIDATE_SHADER_CONSTANT_CACHE", 191, 191, 1),
        ("CWD_MEMBAR_TYPE (L1_SYSMEMBAR)", 369, 368, 1),
        ("API_VISIBLE_CALL_LIMIT (NO_CHECK)", 378, 378, 1),
        ("CTA_RASTER_WIDTH", 415, 384, l.grid[0] as u64),
        ("CTA_RASTER_HEIGHT", 431, 416, l.grid[1] as u64),
        ("CTA_RASTER_DEPTH", 463, 448, l.grid[2] as u64),
        ("SHARED_MEMORY_SIZE", 561, 544, smem),
        ("MIN_SM_CONFIG_SHARED_MEM_SIZE", 567, 562, sm_config_smem(8 << 10)),
        ("MAX_SM_CONFIG_SHARED_MEM_SIZE", 574, 569, sm_config_smem(96 << 10)),
        ("QMD_VERSION", 579, 576, 0),
        ("QMD_MAJOR_VERSION", 583, 580, 3),
        ("CTA_THREAD_DIMENSION0", 607, 592, l.block[0] as u64),
        ("CTA_THREAD_DIMENSION1", 623, 608, l.block[1] as u64),
        ("CTA_THREAD_DIMENSION2", 639, 624, l.block[2] as u64),
        ("CONSTANT_BUFFER_VALID(0)", 640, 640, 1),
        ("REGISTER_COUNT_V", 656, 648, l.regs as u64),
        ("TARGET_SM_CONFIG_SHARED_MEM_SIZE", 662, 657, sm_config_smem(l.shared)),
        ("BARRIER_COUNT", 767, 763, l.barriers as u64),
        ("RELEASE0_ADDRESS_LOWER", 799, 768, l.release_va & 0xFFFF_FFFF),
        ("RELEASE0_ADDRESS_UPPER", 807, 800, l.release_va >> 32),
        ("RELEASE0_MEMBAR_TYPE (FE_SYSMEMBAR)", 819, 819, 1),
        ("RELEASE0_ENABLE", 823, 823, 1),
        ("RELEASE0_STRUCTURE_SIZE (ONE_WORD)", 831, 830, 1),
        ("RELEASE0_PAYLOAD_LOWER", 863, 832, l.release_payload as u64),
        ("CONSTANT_BUFFER_ADDR_LOWER(0)", 1055, 1024, l.cbuf0_va & 0xFFFF_FFFF),
        ("CONSTANT_BUFFER_ADDR_UPPER(0)", 1072, 1056, l.cbuf0_va >> 32),
        ("CONSTANT_BUFFER_SIZE_SHIFTED4(0)", 1087, 1075, (l.cbuf0_size >> 4) as u64),
        ("PROGRAM_ADDRESS_LOWER", 1567, 1536, l.program_va & 0xFFFF_FFFF),
        ("PROGRAM_ADDRESS_UPPER", 1584, 1568, l.program_va >> 32),
        ("SASS_VERSION", 1663, 1656, l.sass_version as u64),
    ]
}

pub fn build_qmd(l: &Launch) -> [u8; QMD_SIZE] {
    let mut q = [0u8; QMD_SIZE];
    for (_, hi, lo, v) in qmd_fields(l) {
        qmd_set(&mut q, hi, lo, v);
    }
    q
}

// ---- pushbuffer (clc56f.h NVC56F_DMA_*: SEC_OP 31:29, COUNT 28:16, SUBCHANNEL 15:13, ADDRESS 11:0)

pub fn mthd_inc(subc: u32, mthd: u32, count: u32) -> u32 {
    (1 << 29) | (count << 16) | (subc << 13) | (mthd >> 2)
}

pub const SUBC_HOST: u32 = 0;
pub const SUBC_COMPUTE: u32 = 1;

// AMPERE_COMPUTE_B (clc7c0.h)
pub const C7C0_SET_OBJECT: u32 = 0x0000;
pub const C7C0_SET_SHADER_SHARED_MEMORY_WINDOW_A: u32 = 0x02A0;
pub const C7C0_SEND_PCAS_A: u32 = 0x02B4;
pub const C7C0_SEND_SIGNALING_PCAS2_B: u32 = 0x02C0;
pub const C7C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A: u32 = 0x07B0;
pub const C7C0_INVALIDATE_SHADER_CACHES_NO_WFI: u32 = 0x1698;
pub const PCAS_ACTION_INVALIDATE_COPY_SCHEDULE: u32 = 3;
// AMPERE_CHANNEL_GPFIFO_A (clc56f.h)
pub const C56F_SEM_ADDR_LO: u32 = 0x005C;
/// SEM_EXECUTE: OPERATION_RELEASE (2:0 = 1) | RELEASE_WFI_EN (20:20) | PAYLOAD_SIZE_32BIT.
pub const SEM_EXECUTE_RELEASE_WFI: u32 = 1 | (1 << 20);
/// The shader shared / local memory windows (generic addresses), at the top of the low 4 GiB as
/// mesa's nvc0/nvk put them; our VAs stay below 0xfe000000.
pub const SHARED_WINDOW: u64 = 0xFE00_0000;
pub const LOCAL_WINDOW: u64 = 0xFF00_0000;

/// (dwords, one line per method for the report).
pub fn build_push(qmd_va: u64, sem_va: u64, sem_payload: u32) -> (Vec<u32>, Vec<String>) {
    let mut p = Vec::new();
    let mut d = Vec::new();
    let mut m = |p: &mut Vec<u32>, subc: u32, mthd: u32, data: &[u32], what: &str| {
        p.push(mthd_inc(subc, mthd, data.len() as u32));
        p.extend_from_slice(data);
        d.push(format!("subch {subc} {mthd:#06x} x{}: {:x?}  {what}", data.len(), data));
    };
    m(&mut p, SUBC_COMPUTE, C7C0_SET_OBJECT, &[nvrm::AMPERE_COMPUTE_B], "SET_OBJECT AMPERE_COMPUTE_B (engine 0)");
    m(&mut p, SUBC_COMPUTE, C7C0_SET_SHADER_SHARED_MEMORY_WINDOW_A, &[(SHARED_WINDOW >> 32) as u32, SHARED_WINDOW as u32], "SET_SHADER_SHARED_MEMORY_WINDOW_A/B");
    m(&mut p, SUBC_COMPUTE, C7C0_SET_SHADER_LOCAL_MEMORY_WINDOW_A, &[(LOCAL_WINDOW >> 32) as u32, LOCAL_WINDOW as u32], "SET_SHADER_LOCAL_MEMORY_WINDOW_A/B");
    m(&mut p, SUBC_COMPUTE, C7C0_INVALIDATE_SHADER_CACHES_NO_WFI, &[1 | (1 << 4) | (1 << 12)], "INVALIDATE_SHADER_CACHES_NO_WFI instruction | global data | constant");
    m(&mut p, SUBC_COMPUTE, C7C0_SEND_PCAS_A, &[(qmd_va >> 8) as u32], "SEND_PCAS_A = QMD >> 8");
    m(&mut p, SUBC_COMPUTE, C7C0_SEND_SIGNALING_PCAS2_B, &[PCAS_ACTION_INVALIDATE_COPY_SCHEDULE], "SEND_SIGNALING_PCAS2_B INVALIDATE_COPY_SCHEDULE (launch)");
    m(&mut p, SUBC_HOST, C56F_SEM_ADDR_LO, &[sem_va as u32, (sem_va >> 32) as u32, sem_payload, 0, SEM_EXECUTE_RELEASE_WFI], "SEM_ADDR_LO/HI, SEM_PAYLOAD_LO/HI, SEM_EXECUTE release after wait-for-idle");
    (p, d)
}

/// NVC56F_GP_ENTRY0/1: GET 31:2 | GET_HI 7:0 | LENGTH (dwords) 30:10.
pub fn gp_entry(va: u64, dwords: u32) -> [u32; 2] {
    [(va as u32) & !3, ((va >> 32) as u32 & 0xFF) | (dwords << 10)]
}

/// Volta+ USERD (clc56f.h Nvc56fControl): GPGet at 0x88, GPPut at 0x8c.
pub const USERD_GP_GET: u64 = 0x88;
pub const USERD_GP_PUT: u64 = 0x8C;
pub const USERD_SIZE: u64 = 0x200;

// ---- layout ----------------------------------------------------------------------------------

/// Our handles (nouveau's patterns: 0xc1d00000 | n client, 0xde1d0000 device, 0x5d1d0000
/// subdevice, 0x90f10000 VA space, 0xf1f00000 | chid channels, 0x97000000 3D object).
pub const H_CLIENT: u32 = 0xC1D0_0001;
pub const H_DEVICE: u32 = 0xDE1D_0000;
pub const H_SUBDEVICE: u32 = 0x5D1D_0000;
pub const H_VASPACE: u32 = 0x90F1_0000;
pub const H_GOLDEN_CHAN: u32 = 0xF1F0_0000;
pub const H_3D: u32 = 0x9700_0000;
pub const CHID: u32 = 1;
pub const H_CHAN: u32 = 0xF1F0_0000 | CHID;
pub const H_COMPUTE: u32 = 0xC7C0_0000;

/// VRAM (inside nvbar1::VRAM_ARENA; the first 64 KiB are the fbfix tables).
pub const V_PD3: u64 = super::nvbar1::VRAM_ARENA + 0x1_0000;
pub const V_PD2: u64 = V_PD3 + 0x1000;
pub const V_PD1: u64 = V_PD3 + 0x2000;
pub const V_PD0: u64 = V_PD3 + 0x3000;
pub const V_GOLDEN: u64 = super::nvbar1::VRAM_ARENA + 0x2_0000; // inst +0, userd +0x1000, mthdbuf +0x2000 (0x5000)
pub const V_CHAN: u64 = super::nvbar1::VRAM_ARENA + 0x3_0000; // inst +0, userd +0x1000
pub const V_PTS: u64 = super::nvbar1::VRAM_ARENA + 0x4_0000; // page tables, 4 KiB each
pub const V_PTS_MAX: u64 = 192;
pub const V_CTX: u64 = super::nvbar1::VRAM_ARENA + 0x10_0000; // GR context buffers
pub const V_END: u64 = super::nvbar1::VRAM_ARENA + super::nvbar1::VRAM_ARENA_SIZE;

/// GPU VAs: everything under PD1[1] (512 MiB at 0x20000000), i.e. one PD0.
pub const VA_BASE: u64 = 0x2000_0000;
pub const VA_PUSH: u64 = VA_BASE;
pub const VA_GPFIFO: u64 = VA_BASE + 0x1000;
pub const VA_QMD: u64 = VA_BASE + 0x2000;
pub const VA_CODE: u64 = VA_BASE + 0x3000;
pub const VA_CBUF: u64 = VA_BASE + 0x4000;
pub const VA_RESULT: u64 = VA_BASE + 0x5000;
pub const VA_SEM: u64 = VA_BASE + 0x6000; // +0 host semaphore, +0x10 QMD release
pub const DATA_PAGES: u64 = 7;
pub const VA_CTX: u64 = VA_BASE + 0x0100_0000;
pub const VA_END: u64 = VA_BASE + 0x2000_0000;
/// The VA limit RM and the instance block get (49 bits, nouveau's gp100 VMM).
pub const VA_LIMIT: u64 = 1 << 49;
pub const GPFIFO_ENTRIES: u32 = 512;

/// The three directory levels RM gets (r535_mmu_promote_vmm: PD3 0x20 bytes shift 47, PD2 and
/// PD1 0x1000 bytes shifts 38 / 29, aperture 1 = VRAM).
pub fn rsvd_levels() -> [nvrm::PdeLevel; 3] {
    [
        nvrm::PdeLevel { phys: V_PD3, size: 0x20, aperture: 1, page_shift: 0x2F },
        nvrm::PdeLevel { phys: V_PD2, size: 0x1000, aperture: 1, page_shift: 0x26 },
        nvrm::PdeLevel { phys: V_PD1, size: 0x1000, aperture: 1, page_shift: 0x1D },
    ]
}

/// One mapping in our VA space (4 KiB pages).
#[derive(Clone, Debug, PartialEq)]
pub struct Map {
    pub va: u64,
    pub pa: u64,
    pub len: u64,
    pub mem: Mem,
    pub privileged: bool,
    pub ro: bool,
    pub what: String,
}

/// A GR context buffer placed in VRAM and (unless nonmapped) in our VA space.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub buf: CtxBuf,
    pub pa: u64,
    pub va: u64,
}

/// Place every context buffer (physically aligned to its page size, VA-aligned to `align`).
pub fn place_ctxbufs(bufs: &[CtxBuf]) -> Result<Vec<Placed>, String> {
    let (mut pa, mut va) = (V_CTX, VA_CTX);
    let mut v = Vec::new();
    for b in bufs {
        // UNRESTRICTED_PRIV_ACCESS_MAP shares nothing: it is a separate buffer of the same size
        let p = align_up(pa, 1 << b.page);
        let a = align_up(va, 1u64 << b.align.max(12));
        let size = align_up(b.size, 4096);
        if p + size > V_END {
            return Err(format!("GR context buffers need more than the {} MiB VRAM arena ({} at {p:#x}+{size:#x})", (V_END - V_CTX) >> 20, b.name));
        }
        if a + size > VA_END {
            return Err(format!("GR context buffers do not fit the 512 MiB VA window ({})", b.name));
        }
        v.push(Placed { buf: *b, pa: p, va: a });
        pa = p + size;
        va = a + size;
    }
    Ok(v)
}

/// The promote entries for one channel (r535_gr_promote_ctx): golden = every buffer allocated
/// (PRIV_ACCESS_MAP unmapped); later channels get new non-global buffers (`own`) and reuse the
/// global ones (no bInitialize, UNRESTRICTED_PRIV_ACCESS_MAP skipped).
pub fn promote_entries(golden: bool, placed: &[Placed], own: &[Placed]) -> Vec<nvrm::PromoteEntry> {
    let mut v = Vec::new();
    for (i, g) in placed.iter().enumerate() {
        let alloc = golden || !g.buf.global;
        let p = if alloc && !golden { &own[i] } else { g };
        let mut e = nvrm::PromoteEntry { buffer_id: p.buf.id, initialize: p.buf.init && alloc, ..Default::default() };
        if alloc {
            if p.buf.id == nvrm::BUF_PRIV_ACCESS_MAP {
                e.nonmapped = true;
            }
        } else if p.buf.id == nvrm::BUF_UNRESTRICTED_PRIV_ACCESS_MAP {
            continue;
        }
        if !e.nonmapped {
            e.va = p.va;
        }
        if e.initialize {
            e.phys = p.pa;
            e.size = p.buf.size;
            e.phys_attr = 4;
        }
        v.push(e);
    }
    v
}

/// The page tables for `maps`: PD1[1] -> PD0, PD0[i] (small half) -> PT i, PT entries.
/// Returns (table writes as (pa, value)), with PTs at V_PTS + slot * 4 KiB in the order slots
/// are first used. PD0/PTs are VRAM; the caller zeroes them first.
pub fn table_writes(maps: &[Map]) -> Result<(Vec<(u64, u64, String)>, Vec<u64>), String> {
    let mut w = Vec::new();
    let mut slots: Vec<usize> = Vec::new();
    for m in maps {
        if m.va < VA_BASE || m.va + m.len > VA_END || m.va & 0xFFF != 0 || m.pa & 0xFFF != 0 {
            return Err(format!("mapping {} {:#x}+{:#x} is outside the window or unaligned", m.what, m.va, m.len));
        }
        let mut off = 0;
        while off < m.len {
            let va = m.va + off;
            let s = nvrm::idx_pd0(va);
            let k = match slots.iter().position(|&x| x == s) {
                Some(k) => k,
                None => {
                    if slots.len() as u64 >= V_PTS_MAX {
                        return Err(String::from("more page tables than the arena keeps room for"));
                    }
                    slots.push(s);
                    slots.len() - 1
                },
            };
            let pt = V_PTS + k as u64 * 0x1000;
            w.push((pt + nvrm::idx_pt(va) as u64 * 8, nvrm::pte(m.pa + off, m.mem, m.privileged, m.ro), format!("PTE {va:#x} -> {} {:#x}", if m.mem == Mem::Vram { "VRAM" } else { "sysmem" }, m.pa + off)));
            off += 4096;
        }
    }
    let mut dirs = Vec::new();
    for (k, &s) in slots.iter().enumerate() {
        let pt = V_PTS + k as u64 * 0x1000;
        // dual PDE: low 8 bytes = big-page table (none), high 8 bytes = small-page table
        dirs.push((V_PD0 + s as u64 * 16 + 8, nvrm::pde(pt, Mem::Vram), format!("PD0[{s}] small PT -> {pt:#x}")));
    }
    let pts: Vec<u64> = (0..slots.len()).map(|k| V_PTS + k as u64 * 0x1000).collect();
    w.extend(dirs);
    w.push((V_PD1 + nvrm::idx_pd1(VA_BASE) as u64 * 8, nvrm::pde(V_PD0, Mem::Vram), format!("PD1[{}] -> PD0 {V_PD0:#x}", nvrm::idx_pd1(VA_BASE))));
    Ok((w, pts))
}

/// The two directory entries above PD1 (PD3[0] -> PD2, PD2[0] -> PD1).
pub fn root_writes() -> Vec<(u64, u64, String)> {
    vec![(V_PD2, nvrm::pde(V_PD1, Mem::Vram), format!("PD2[0] -> PD1 {V_PD1:#x}")), (V_PD3, nvrm::pde(V_PD2, Mem::Vram), format!("PD3[0] -> PD2 {V_PD2:#x}"))]
}

/// The cbuf0 image: the cubin's .nv.constant0 + blockDim / gridDim at 0x0 / 0xc (as the CUDA
/// driver fills them; the dev box's driver also leaves c[0x0][0x118], the memory descriptor
/// sm_80+ code loads with ULDC.64, at 0) + the parameters.
pub fn build_cbuf0(k: &Kernel, block: [u32; 3], grid: [u32; 3], params: &[u64]) -> Result<Vec<u8>, String> {
    let mut c = k.cbuf0.clone();
    c.resize(align_up(c.len() as u64, 256) as usize, 0);
    for (i, v) in block.iter().chain(grid.iter()).enumerate() {
        c[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    if params.len() != k.params.len() {
        return Err(format!("{} takes {} parameters, got {}", k.name, k.params.len(), params.len()));
    }
    for (p, v) in k.params.iter().zip(params) {
        let o = k.param_base as usize + p.offset as usize;
        match p.size {
            4 => c[o..o + 4].copy_from_slice(&(*v as u32).to_le_bytes()),
            8 => c[o..o + 8].copy_from_slice(&v.to_le_bytes()),
            n => return Err(format!("parameter {} is {n} bytes", p.ordinal)),
        }
    }
    Ok(c)
}

/// What the probe launch needs, built from the embedded cubin (host-testable).
pub struct Prepared {
    pub kernel: Kernel,
    pub cbuf0: Vec<u8>,
    pub qmd: [u8; QMD_SIZE],
    pub launch: Launch,
    pub push: Vec<u32>,
    pub push_desc: Vec<String>,
    pub gp: [u32; 2],
}

pub const SEM_PAYLOAD: u32 = 0x5EAF_0001;
pub const QMD_RELEASE_PAYLOAD: u32 = 0x0D0E_0001;

pub fn prepare(seq: u32) -> Result<Prepared, String> {
    let kernel = parse_cubin(PROBE_CUBIN, PROBE_NAME)?;
    if kernel.sm != 86 {
        return Err(format!("the embedded cubin is sm_{}, the card is sm_86", kernel.sm));
    }
    if kernel.text.len() > 4096 {
        return Err(String::from("the kernel's code is bigger than its 4 KiB page"));
    }
    let block = [PROBE_THREADS, 1, 1];
    let grid = [1, 1, 1];
    let cbuf0 = build_cbuf0(&kernel, block, grid, &[VA_RESULT, PROBE_MAGIC as u64])?;
    let launch = Launch {
        program_va: VA_CODE,
        cbuf0_va: VA_CBUF,
        cbuf0_size: cbuf0.len() as u32,
        grid,
        block,
        // ptxas' count + the 2 registers the hardware reserves, in allocation units of 8
        regs: align_up(kernel.regs as u64 + 2, 8) as u32,
        barriers: kernel.barriers,
        shared: kernel.shared,
        release_va: VA_SEM + 0x10,
        release_payload: QMD_RELEASE_PAYLOAD.wrapping_add(seq),
        sass_version: 0x86,
    };
    let qmd = build_qmd(&launch);
    let (push, push_desc) = build_push(VA_QMD, VA_SEM, SEM_PAYLOAD.wrapping_add(seq));
    let gp = gp_entry(VA_PUSH + 0, push.len() as u32);
    Ok(Prepared { kernel, cbuf0, qmd, launch, push, push_desc, gp })
}

/// The static part of the plan (no GPU needed).
pub fn plan_text(p: &Prepared) -> String {
    let k = &p.kernel;
    let mut s = String::from("stage 4: RM objects, VA space, GPFIFO channel, AMPERE_COMPUTE_B, one CUDA kernel\n");
    s.push_str("objects (GSP_RM_ALLOC, parent -> handle class):\n");
    for (parent, h, c, what) in [
        (H_CLIENT, H_CLIENT, nvrm::NV01_ROOT, "our client (NV0000_ALLOC_PARAMETERS hClient, processID ~0)"),
        (H_CLIENT, H_DEVICE, nvrm::NV01_DEVICE_0, "device 0 (hClientShare = client)"),
        (H_DEVICE, H_SUBDEVICE, nvrm::NV20_SUBDEVICE_0, "subdevice 0"),
        (H_DEVICE, H_VASPACE, nvrm::FERMI_VASPACE_A, "VA space, index GPU_NEW; then COPY_SERVER_RESERVED_PDES"),
        (H_DEVICE, H_GOLDEN_CHAN, nvrm::AMPERE_CHANNEL_GPFIFO_A, "golden-context channel (chid 0), freed after the 3D object"),
        (H_GOLDEN_CHAN, H_3D, nvrm::AMPERE_B, "3D object: RM builds the golden GR context; freed"),
        (H_DEVICE, H_CHAN, nvrm::AMPERE_CHANNEL_GPFIFO_A, "our channel (chid 1, GR runlist), BIND + SCHEDULE + PROMOTE_CTX"),
        (H_CHAN, H_COMPUTE, nvrm::AMPERE_COMPUTE_B, "compute object on subchannel 1"),
    ] {
        s.push_str(&format!("  {parent:#010x} -> {h:#010x} {} ({c:#06x})  {what}\n", nvrm::class_name(c)));
    }
    s.push_str(&format!("VRAM (LingOS arena {:#x}..{:#x}, written through PRAMIN): PD3 {V_PD3:#x} PD2 {V_PD2:#x} PD1 {V_PD1:#x} PD0 {V_PD0:#x}, page tables from {V_PTS:#x},\n", super::nvbar1::VRAM_ARENA, V_END));
    s.push_str(&format!("  golden channel inst {V_GOLDEN:#x} / USERD {:#x} / method buffer {:#x}+0x5000, our channel inst {V_CHAN:#x} / USERD {:#x}, GR context buffers from {V_CTX:#x}\n", V_GOLDEN + 0x1000, V_GOLDEN + 0x2000, V_CHAN + 0x1000));
    s.push_str(&format!(
        "GPU VA: RM reserved {:#x}..{:#x} (PD1[8], RM's page tables); ours under PD1[1]: pushbuffer {VA_PUSH:#x}, GPFIFO {VA_GPFIFO:#x} ({GPFIFO_ENTRIES} entries), QMD {VA_QMD:#x}, code {VA_CODE:#x},\n  cbuf0 {VA_CBUF:#x}, result {VA_RESULT:#x}, semaphores {VA_SEM:#x}, context buffers from {VA_CTX:#x} (4 KiB pages; data in sysmem below 4 GiB, coherent)\n",
        nvrm::RM_RSVD_VA,
        nvrm::RM_RSVD_VA + nvrm::RM_RSVD_SIZE - 1
    ));
    s.push_str(&format!(
        "kernel {} (sm_{}): {} bytes of code, {} registers (QMD gets {}), {} barriers, {} bytes shared, cbuf0 {} bytes, parameters at c[0x0][{:#x}] ({} bytes): {:?}\n",
        k.name,
        k.sm,
        k.text.len(),
        k.regs,
        p.launch.regs,
        k.barriers,
        k.shared,
        p.cbuf0.len(),
        k.param_base,
        k.param_size,
        k.params
    ));
    s.push_str("QMD V03_00 fields:\n");
    for (n, hi, lo, v) in qmd_fields(&p.launch) {
        s.push_str(&format!("  {n:<40} MW({hi}:{lo}) = {v:#x}\n"));
    }
    s.push_str(&format!("pushbuffer ({} dwords), GPFIFO entry {:#010x} {:#010x}:\n", p.push.len(), p.gp[0], p.gp[1]));
    for d in &p.push_desc {
        s.push_str(&format!("  {d}\n"));
    }
    s.push_str(&format!("submit: USERD GP_PUT (+{USERD_GP_PUT:#x}) = 1 through PRAMIN, then ring doorbell {:#x} with runlist << 16 | chid (nouveau r535), RM's work submit token, the ga100 layout, and last the runlist INTERNAL_DOORBELL, 0.4 s each until the channel moves; poll the semaphore\n", nvrm::REG_DOORBELL));
    s.push_str(&format!("expect: out[t] = t*3+7 for t < 32, out[32] = {PROBE_MAGIC:#x}\n"));
    s
}

// ---- hardware (kernel only) ------------------------------------------------------------------

#[cfg(target_os = "none")]
pub use hw::{channel_ready, command, gp_get, kick, last_result};

#[cfg(target_os = "none")]
mod hw {
    use super::*;
    use crate::arch::timer;
    use crate::drivers::nvbar1;
    use crate::drivers::nvgpu;
    use crate::drivers::nvgsp::{self, StaticInfo};
    use crate::drivers::nvrm::{nv_status, Pramin};
    use core::sync::atomic::{fence, Ordering};

    #[derive(Clone, Copy)]
    struct Dma {
        phys: u64,
    }
    impl Dma {
        fn new(len: usize) -> Option<Dma> {
            let order = crate::drivers::nvgsp::order_for(len);
            let phys = crate::mm::frame::alloc_frames(order)?;
            if phys + (4096u64 << order) > 1 << 32 {
                crate::mm::frame::free_frames(phys, order);
                return None;
            }
            unsafe { core::ptr::write_bytes(phys as *mut u8, 0, 4096 << order) };
            Some(Dma { phys })
        }
        fn put(&self, off: u64, data: &[u8]) {
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (self.phys + off) as *mut u8, data.len()) };
        }
        fn rd32(&self, off: u64) -> u32 {
            unsafe { core::ptr::read_volatile((self.phys + off) as *const u32) }
        }
        fn wr32(&self, off: u64, v: u32) {
            unsafe { core::ptr::write_volatile((self.phys + off) as *mut u32, v) }
        }
    }

    /// What one boot set up (kept: the GPU knows these buffers).
    struct State {
        bar0: u64,
        data: Dma,
        mthdbuf: Dma,
        token: u32,
        /// RM's channel id (RAMFC + 0xe8) and the GR runlist (device info table).
        chid: u32,
        gr: nvrm::DevInfo,
        put: u32,
        runs: u32,
        last: String,
    }
    static mut STATE: Option<State> = None;
    static mut TRIED: bool = false;

    fn state() -> Option<&'static mut State> {
        unsafe { (*(&raw mut STATE)).as_mut() }
    }

    unsafe fn rd(b: u64, reg: u32) -> u32 {
        core::ptr::read_volatile((b + reg as u64) as *const u32)
    }
    fn wr(b: u64, reg: u32, v: u32, why: &str, log: &mut String) {
        let old = unsafe { rd(b, reg) };
        unsafe { core::ptr::write_volatile((b + reg as u64) as *mut u32, v) };
        log.push_str(&format!("    wr {reg:#08x} = {v:#010x} (was {old:#010x})  {why}\n"));
    }

    // ---- RM calls ----

    fn alloc(log: &mut String, parent: u32, h: u32, class: u32, params: &[u8]) -> Result<(), String> {
        log.push_str(&format!("  RM_ALLOC {h:#010x} {} ({class:#06x}) under {parent:#010x}, {} param bytes\n", nvrm::class_name(class), params.len()));
        let m = nvgsp::rpc(nvgsp::FN_GSP_RM_ALLOC, &nvrm::alloc_rpc(H_CLIENT, parent, h, class, params), 5_000_000, log)?;
        let st = nvrm::alloc_status(&m.data);
        if m.rpc_result != 0 || st != 0 {
            return Err(format!("RM_ALLOC {} {h:#x} failed: status {} (rpc_result {})", nvrm::class_name(class), nv_status(st), nv_status(m.rpc_result)));
        }
        Ok(())
    }

    fn control(log: &mut String, client: u32, obj: u32, cmd: u32, params: &[u8]) -> Result<Vec<u8>, String> {
        log.push_str(&format!("  RM_CONTROL {} ({cmd:#010x}) on {obj:#010x} (client {client:#010x}), {} param bytes\n", nvrm::ctrl_name(cmd), params.len()));
        let m = nvgsp::rpc(nvgsp::FN_GSP_RM_CONTROL, &nvrm::control_rpc(client, obj, cmd, params), 5_000_000, log)?;
        let (st, p) = nvrm::control_reply(&m.data);
        if m.rpc_result != 0 || st != 0 {
            return Err(format!("RM_CONTROL {} failed: status {} (rpc_result {})", nvrm::ctrl_name(cmd), nv_status(st), nv_status(m.rpc_result)));
        }
        Ok(p.to_vec())
    }

    fn free(log: &mut String, h: u32) {
        log.push_str(&format!("  RM_FREE {h:#010x}\n"));
        match nvgsp::rpc(nvgsp::FN_FREE, &nvrm::free_rpc(H_CLIENT, h), 5_000_000, log) {
            Ok(m) => {
                let st = nvrm::free_status(&m.data);
                if st != 0 || m.rpc_result != 0 {
                    log.push_str(&format!("    free status {} (rpc_result {})\n", nv_status(st), nv_status(m.rpc_result)));
                }
            },
            Err(e) => log.push_str(&format!("    free: {e}\n")),
        }
    }

    /// RM facts the plan needs (RM reads only, on RM's internal subdevice).
    struct Facts {
        gr: nvrm::DevInfo,
        mthdbuf_size: u32,
        ctxbufs: Vec<CtxBuf>,
        text: String,
    }

    fn facts(info: &StaticInfo) -> Result<Facts, String> {
        let mut log = String::new();
        let (c, sd) = (info.h_client, info.h_subdevice);
        let mut all = Vec::new();
        let mut base = 0;
        loop {
            let p = control(&mut log, c, sd, nvrm::NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE, &nvrm::device_info_params(base))?;
            let (v, more) = nvrm::parse_device_info(&p)?;
            base += v.len() as u32;
            all.extend(v);
            if !more || base > 256 {
                break;
            }
        }
        let mut text = String::from("RM facts (internal subdevice):\n");
        for d in &all {
            text.push_str(&format!("  engine RM type {:#x}: runlist {} (PRI base {:#x}), eng desc {:#x}\n", d.rm_engine, d.runlist, d.runlist_pri_base, d.eng_desc));
        }
        let gr = *all.iter().find(|d| d.rm_engine == nvrm::ENGINE_GR0).ok_or("RM reported no GR0 engine")?;
        let p = control(&mut log, c, sd, nvrm::NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE, &[0u8; 4])?;
        let mthdbuf_size = nvrm::rd32(&p, 0);
        let p = control(&mut log, c, sd, nvrm::NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO, &vec![0u8; 1600])?;
        let ctxbufs = nvrm::gr_ctxbufs(&p)?;
        text.push_str(&format!("  GR0: runlist {}, method buffer {mthdbuf_size:#x} bytes\n", gr.runlist));
        for b in &ctxbufs {
            text.push_str(&format!("  ctx {:<30} id {:2} size {:#9x} page 2^{} align 2^{} global {} init {} ro {}\n", b.name, b.id, b.size, b.page, b.align, b.global as u8, b.init as u8, b.ro as u8));
        }
        text.push_str(&log);
        Ok(Facts { gr, mthdbuf_size, ctxbufs, text })
    }

    fn header() -> Result<(nvgpu::Gpu, u64, StaticInfo), String> {
        let g = nvgpu::probe().first().cloned().ok_or("no NVIDIA GPU")?;
        let (bar0, info) = nvgsp::live().ok_or("GSP-RM is not running in this boot: `gpu fwsec run yes`, then `gpu gsp run yes` (same power cycle)")?;
        nvbar1::arena_ok(&info.fb_regions, nvbar1::VRAM_ARENA, nvbar1::VRAM_ARENA_SIZE)?;
        Ok((g, bar0, info))
    }

    fn plan_all() -> Result<(u64, StaticInfo, Facts, Prepared, Vec<Placed>, Vec<Placed>, String), String> {
        let (_g, bar0, info) = header()?;
        let f = facts(&info)?;
        let p = prepare(0)?;
        let golden = place_ctxbufs(&f.ctxbufs)?;
        // our channel's own MAIN / PATCH (non-global) go after the golden set
        let last = golden.last().map(|x| x.pa + align_up(x.buf.size, 4096)).unwrap_or(V_CTX);
        let last_va = golden.last().map(|x| x.va + align_up(x.buf.size, 4096)).unwrap_or(VA_CTX);
        let mut own = Vec::new();
        let (mut pa, mut va) = (last, last_va);
        for g in &golden {
            let a = align_up(pa, 1 << g.buf.page);
            let v = align_up(va, 1u64 << g.buf.align.max(12));
            let size = align_up(g.buf.size, 4096);
            own.push(Placed { buf: g.buf, pa: a, va: v });
            if !g.buf.global {
                if a + size > V_END || v + size > VA_END {
                    return Err(String::from("our channel's context buffers do not fit the arena"));
                }
                pa = a + size;
                va = v + size;
            }
        }
        let mut s = plan_text(&p);
        s.push_str(&f.text);
        s.push_str("GR context buffers (golden set, then our channel's own MAIN/PATCH):\n");
        for x in golden.iter().chain(own.iter().filter(|x| !x.buf.global)) {
            s.push_str(&format!("  {:<30} VRAM {:#x}+{:#x} VA {:#x}\n", x.buf.name, x.pa, x.buf.size, x.va));
        }
        s.push_str(&format!("doorbell token (computed) = runlist {} << 16 | chid {CHID} = {:#x} (RM's GET_WORK_SUBMIT_TOKEN wins if it answers)\n", f.gr.runlist, f.gr.runlist << 16 | CHID));
        s.push_str(&format!("BAR1 screen fix applied this boot: {} (`gpu gsp fbfix run yes`; compute does not need it, it never touches BAR1)\n", if nvbar1::applied() { "yes" } else { "no" }));
        Ok((bar0, info, f, p, golden, own, s))
    }

    /// A runlist PRI base that looks like a BAR0 offset (the device info table's RUNLIST_PRI_BASE).
    fn runlist_regs_ok(ra: u32) -> bool {
        ra >= 0x1000 && ra < 0x0100_0000 && ra & 0x3 == 0
    }

    /// RM's channel id: RAMFC + 0xe8 (ga100_chan_ramfc_write puts chan->id there).
    fn ramfc_chid(bar0: u64) -> u32 {
        let mut pr = Pramin::open(bar0);
        let v = pr.rd32(V_CHAN + 0xE8);
        pr.close();
        v & 0xFFF
    }

    /// Read-only state of our channel: RAMFC + instance block (PRAMIN), USERD, the GR runlist's
    /// registers and its PBDMAs (offsets from nouveau engine/fifo/ga100.c), channel RAM, and any
    /// GSP-RM messages waiting.
    fn diag(bar0: u64, gr: &nvrm::DevInfo, chid: u32) -> String {
        let mut s = String::from("  diagnostics (read-only):\n");
        let mut pr = Pramin::open(bar0);
        let mut line = String::new();
        for o in (0..0x100u64).step_by(4).chain((0x200..0x210).step_by(4)).chain((0x290..0x2b0).step_by(4)) {
            let v = pr.rd32(V_CHAN + o);
            if v != 0 {
                line.push_str(&format!(" +{o:03x}={v:08x}"));
            }
        }
        s.push_str(&format!("    RAMFC/instance {V_CHAN:#x} (non-zero words):{line}\n"));
        let (u_lo, u_hi, g_lo, g_hi, c, p_lo, p_hi) = (pr.rd32(V_CHAN + 0x8), pr.rd32(V_CHAN + 0xc), pr.rd32(V_CHAN + 0x48), pr.rd32(V_CHAN + 0x4c), pr.rd32(V_CHAN + 0xe8), pr.rd32(V_CHAN + 0x200), pr.rd32(V_CHAN + 0x204));
        s.push_str(&format!(
            "    RAMFC (ga100_chan_ramfc_write layout): USERD {u_hi:#x}:{u_lo:#010x}, GP_BASE {:#x}:{g_lo:#010x} limit2 {} (want {VA_GPFIFO:#x}, 9), chid word {c:#x}; PDB {p_hi:#x}:{p_lo:#010x} (want {V_PD3:#x} | 0xc00)\n",
            g_hi & 0xFFFF,
            g_hi >> 16
        ));
        let u = V_CHAN + 0x1000;
        let mut line = String::new();
        for o in (0x40..0x94u64).step_by(4) {
            line.push_str(&format!(" +{o:02x}={:x}", pr.rd32(u + o)));
        }
        s.push_str(&format!("    USERD {u:#x}:{line}  (GP_GET +88, GP_PUT +8c)\n"));
        pr.close();
        let ra = gr.runlist_pri_base;
        if runlist_regs_ok(ra) {
            let r = |o: u32| unsafe { rd(bar0, ra + o) };
            let chcfg = r(0x004);
            s.push_str(&format!(
                "    runlist {} at {ra:#x}: chcfg +4 {chcfg:#010x}, dbcfg +8 {:#010x}, pbdma cfg +10 {:#010x} +14 {:#010x}, submit base +80/+84 {:#010x}:{:#010x}, submit +88 {:#010x}, status +8c {:#010x}, +94 {:#010x}, preempt +98 {:#010x}, intr +100 {:#010x}, engine 0 status +200 {:#010x}, doorbell cfg +300 {:#010x}\n",
                gr.runlist,
                r(0x008),
                r(0x010),
                r(0x014),
                r(0x084),
                r(0x080),
                r(0x088),
                r(0x08c),
                r(0x094),
                r(0x098),
                r(0x100),
                r(0x200),
                r(0x300)
            ));
            let chaddr = chcfg & 0xFFFF_FFF0;
            if runlist_regs_ok(chaddr) {
                let mut line = String::new();
                for c in 0..4u32 {
                    line.push_str(&format!(" chid {c}: {:#010x}", unsafe { rd(bar0, chaddr + c * 4) }));
                }
                if (4..2048).contains(&chid) {
                    line.push_str(&format!(" chid {chid}: {:#010x}", unsafe { rd(bar0, chaddr + chid * 4) }));
                }
                s.push_str(&format!("    channel RAM {chaddr:#x}:{line}\n"));
            }
            for i in 0..2u32 {
                let pb = r(0x010 + i * 4);
                if pb & 0x8000_0000 != 0 && (pb & 0x03FF_FC00) >= 0x4_0000 {
                    let id = ((pb & 0x03FF_FC00) - 0x4_0000) / 0x800;
                    let b = 0x4_0000 + id * 0x800;
                    let q = |o: u32| unsafe { rd(bar0, b + o) };
                    s.push_str(&format!("    PBDMA {id} at {b:#x}: chid +120 {:#010x}, intr0 +108 {:#010x}, intr1 +148 {:#010x}, status +15c {:#010x}\n", q(0x120), q(0x108), q(0x148), q(0x15c)));
                }
            }
        } else {
            s.push_str(&format!("    runlist PRI base {ra:#x} from RM does not look like a BAR0 offset; registers not read\n"));
        }
        let mut ev = String::new();
        if nvgsp::drain(&mut ev) > 0 {
            s.push_str("    GSP-RM messages:\n");
            s.push_str(&ev);
        }
        s
    }

    /// The submission (also used for repeat runs on the same channel).
    fn submit(bar0: u64, st: &mut State, p: &Prepared, rep: &mut String) -> bool {
        let d = st.data;
        // fresh buffers for this launch
        d.put(0, &p.push.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
        d.put(0x2000, &p.qmd);
        d.put(0x4000, &p.cbuf0);
        for i in 0..64 {
            d.wr32(0x5000 + i * 4, 0xDEAD_0000 | i as u32);
        }
        d.wr32(0x6000, 0);
        d.wr32(0x6010, 0);
        let slot = st.put % GPFIFO_ENTRIES;
        d.wr32(0x1000 + slot as u64 * 8, p.gp[0]);
        d.wr32(0x1000 + slot as u64 * 8 + 4, p.gp[1]);
        fence(Ordering::SeqCst);
        st.put += 1;
        let mut pr = Pramin::open(bar0);
        let userd = V_CHAN + 0x1000;
        rep.push_str(&format!("  USERD before: GP_GET {} GP_PUT {}\n", pr.rd32(userd + USERD_GP_GET), pr.rd32(userd + USERD_GP_PUT)));
        pr.wr32(userd + USERD_GP_PUT, st.put % GPFIFO_ENTRIES, "USERD GP_PUT");
        let _ = pr.rd32(userd + USERD_GP_PUT);
        pr.close();
        rep.push_str(&pr.log);
        fence(Ordering::SeqCst);
        let t0 = timer::now_us();
        let want_sem = SEM_PAYLOAD.wrapping_add(st.runs);
        let want_rel = QMD_RELEASE_PAYLOAD.wrapping_add(st.runs);
        let mut done = false;
        let mut ev = String::new();
        // doorbells, most likely first: RM's work submit token, then the two token layouts the
        // sources use (r535: runlist id << 16 | chid; ga100: runlist doorbell id << 16 | chid),
        // then the runlist's INTERNAL_DOORBELL (ga100_chan_start) as the last resort
        let mut bells: Vec<(u32, u32, String)> = Vec::new();
        let add = |reg: u32, v: u32, what: String, bells: &mut Vec<(u32, u32, String)>| {
            if !bells.iter().any(|b| b.0 == reg && b.1 == v) {
                bells.push((reg, v, what));
            }
        };
        // the chid we asked for (nouveau r535 assumes RM honours it) and the one RAMFC shows
        let mut chids = vec![CHID];
        if st.chid != CHID {
            chids.push(st.chid);
        }
        for &c in &chids {
            add(nvrm::REG_DOORBELL, st.gr.runlist << 16 | c, format!("usermode doorbell = runlist {} << 16 | chid {c} (nouveau r535_chan_doorbell_handle)", st.gr.runlist), &mut bells);
        }
        add(nvrm::REG_DOORBELL, st.token, String::from("usermode doorbell = RM's work submit token"), &mut bells);
        let ra = st.gr.runlist_pri_base;
        if runlist_regs_ok(ra) {
            let dbid = unsafe { rd(bar0, ra + 0x008) } >> 16;
            for &c in &chids {
                add(nvrm::REG_DOORBELL, dbid << 16 | c, format!("usermode doorbell = runlist doorbell id {dbid} (runlist {ra:#x} + 8) << 16 | chid {c} (nouveau ga100_chan_doorbell_handle)"), &mut bells);
            }
            for &c in &chids {
                add(ra + 0x090, c, format!("runlist {ra:#x} INTERNAL_DOORBELL = gfid 0 << 16 | chid {c} (nouveau ga100_chan_start)"), &mut bells);
            }
        }
        let userd_gpget0 = {
            let mut pr = Pramin::open(bar0);
            let v = pr.rd32(userd + USERD_GP_GET);
            pr.close();
            v
        };
        for (i, (reg, v, what)) in bells.iter().enumerate() {
            let mut log = String::new();
            wr(bar0, *reg, *v, what, &mut log);
            rep.push_str(&log);
            let tw = timer::now_us();
            let budget = if i + 1 == bells.len() { 2_000_000 } else { 400_000 };
            let mut last_drain = tw;
            let mut pr = Pramin::open(bar0);
            let mut moved = false;
            while timer::now_us() - tw < budget {
                if d.rd32(0x6000) == want_sem {
                    done = true;
                    break;
                }
                if !moved && (pr.rd32(userd + USERD_GP_GET) != userd_gpget0 || d.rd32(0x5000) != 0xDEAD_0000 || d.rd32(0x6010) != 0) {
                    moved = true; // the channel is running: keep waiting on this doorbell
                }
                if timer::now_us() - last_drain > 10_000 {
                    nvgsp::drain(&mut ev);
                    last_drain = timer::now_us();
                }
                unsafe { crate::arch::cpu::pause() };
            }
            pr.close();
            rep.push_str(&format!("    after {} us: {}\n", timer::now_us() - tw, if done { "semaphore released" } else if moved { "the channel moved but did not finish" } else { "no progress" }));
            if done || moved {
                if done {
                    st.token = *v;
                }
                break;
            }
        }
        let us = timer::now_us() - t0;
        nvgsp::drain(&mut ev);
        let mut pr = Pramin::open(bar0);
        let gpget = pr.rd32(userd + USERD_GP_GET);
        pr.close();
        rep.push_str(&format!("  semaphore {:#x} (want {want_sem:#x}) {} after {us} us; QMD release {:#x} (want {want_rel:#x}); USERD GP_GET {gpget}\n", d.rd32(0x6000), if done { "released" } else { "NOT released" }, d.rd32(0x6010)));
        if !ev.is_empty() {
            rep.push_str("  GSP-RM messages while waiting:\n");
            rep.push_str(&ev);
        }
        let want = probe_expected();
        let got: Vec<u32> = (0..want.len() as u64).map(|i| d.rd32(0x5000 + i * 4)).collect();
        rep.push_str("  result:");
        for (i, w) in got.iter().enumerate() {
            if i % 11 == 0 {
                rep.push_str("\n   ");
            }
            rep.push_str(&format!(" {w:#x}"));
        }
        rep.push('\n');
        let pass = got == want;
        st.runs += 1;
        st.last = format!("{} ({} us)", if pass { "PASS" } else { "FAIL" }, us);
        pass
    }

    fn run() -> String {
        let (bar0, info, f, p, golden, own, plan) = match plan_all() {
            Ok(x) => x,
            Err(e) => return format!("gpu compute run: {e}\n"),
        };
        let mut rep = plan;
        // a second run reuses the channel
        if let Some(st) = state() {
            rep.push_str("\nRUN again on the existing channel\n");
            let p = match prepare(st.runs) {
                Ok(p) => p,
                Err(e) => return format!("{rep}gpu compute run: {e}\n"),
            };
            let pass = submit(bar0, st, &p, &mut rep);
            rep.push_str(&format!("outcome: {}\n", if pass { "PASS: the kernel ran again and wrote the expected 33 words" } else { "FAIL (see above)" }));
            let _ = nvgsp::save_report("compute-report.txt", rep.as_bytes());
            return rep;
        }
        if unsafe { TRIED } {
            return format!("{rep}gpu compute run: REFUSED. A failed setup already ran in this boot; power the PC off and on before trying again (RM objects were freed, VRAM tables stay).\n");
        }
        rep.push_str("\nRUN (gpu compute run yes)\n");
        let Some(path) = nvgsp::save_report("compute-report.txt", rep.as_bytes()) else {
            return format!("{rep}gpu compute run: REFUSED. Could not write the report to media/data or media/lingdata first.\n");
        };
        rep.push_str(&format!("  plan saved to {path} before any GPU write\n"));
        crate::console_write(b"gpu compute: plan saved; creating RM objects...\n");
        unsafe { TRIED = true };
        let t0 = timer::now_us();

        // 1. sysmem (no GPU access yet)
        let (Some(data), Some(mthdbuf)) = (Dma::new((DATA_PAGES * 4096) as usize), Dma::new(f.mthdbuf_size.max(4096) as usize)) else {
            return format!("{rep}outcome: NOT STARTED: could not allocate DMA memory below 4 GiB\n");
        };
        data.put(0x3000, &p.kernel.text);
        rep.push_str(&format!("  sysmem: data pages {:#x}..{:#x}, method buffer {:#x}+{:#x}\n", data.phys, data.phys + DATA_PAGES * 4096, mthdbuf.phys, f.mthdbuf_size));

        let mut log = String::new();
        let mut created = false;
        let r = (|| -> Result<u32, String> {
            // 1b. the PRAMIN window must read VRAM before anything is written through it
            log.push_str(&nvbar1::pramin_selftest(bar0, info.bar1_pde)?);
            // 2. client / device / subdevice / VA space
            alloc(&mut log, H_CLIENT, H_CLIENT, nvrm::NV01_ROOT, &nvrm::nv0000_params(H_CLIENT))?;
            created = true;
            alloc(&mut log, H_CLIENT, H_DEVICE, nvrm::NV01_DEVICE_0, &nvrm::nv0080_params(H_CLIENT))?;
            alloc(&mut log, H_DEVICE, H_SUBDEVICE, nvrm::NV20_SUBDEVICE_0, &nvrm::nv2080_params())?;
            alloc(&mut log, H_DEVICE, H_VASPACE, nvrm::FERMI_VASPACE_A, &nvrm::vaspace_params())?;

            // 3. our page tables in VRAM
            let mut maps = vec![Map { va: VA_BASE, pa: data.phys, len: DATA_PAGES * 4096, mem: Mem::Sys, privileged: false, ro: false, what: String::from("data pages") }];
            for g in golden.iter().chain(own.iter().filter(|x| !x.buf.global)) {
                // (PRIV_ACCESS_MAP is promoted unmapped for the golden channel, mapped read-only for ours)
                maps.push(Map { va: g.va, pa: g.pa, len: align_up(g.buf.size, 4096), mem: Mem::Vram, privileged: true, ro: g.buf.ro, what: String::from(g.buf.name) });
            }
            let (tw, pts) = table_writes(&maps)?;
            let mut pr = Pramin::open(bar0);
            for (a, n) in [(V_PD3, "PD3"), (V_PD2, "PD2"), (V_PD1, "PD1"), (V_PD0, "PD0")] {
                pr.zero(a, 4096, n);
            }
            for &pt in &pts {
                pr.zero(pt, 4096, "page table");
            }
            for x in golden.iter().chain(own.iter().filter(|x| !x.buf.global)) {
                if x.buf.init {
                    pr.zero(x.pa, align_up(x.buf.size, 4096), x.buf.name);
                }
            }
            let nptes = tw.iter().filter(|w| w.2.starts_with("PTE")).count();
            for (a, v, why) in &tw {
                if why.starts_with("PTE") {
                    pr.put32(*a, *v as u32);
                    pr.put32(*a + 4, (*v >> 32) as u32);
                } else {
                    pr.wr64(*a, *v, why);
                }
            }
            for (a, v, why) in root_writes() {
                pr.wr64(a, v, &why);
            }
            let bad = tw.iter().filter(|(a, v, _)| pr.rd64(*a) != *v).count();
            pr.close();
            log.push_str(&pr.log);
            log.push_str(&format!("    {nptes} PTEs written ({} mappings), {bad} read-back mismatches\n", maps.len()));
            if bad != 0 {
                return Err(format!("{bad} page-table words did not read back"));
            }
            let lv = rsvd_levels();
            control(&mut log, H_CLIENT, H_VASPACE, nvrm::NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES, &nvrm::copy_server_reserved_pdes(nvrm::RM_RSVD_SIZE, nvrm::RM_RSVD_VA, nvrm::RM_RSVD_VA + nvrm::RM_RSVD_SIZE - 1, &lv))?;

            // 4. golden context (r535_gr_oneinit)
            let mut pr = Pramin::open(bar0);
            pr.zero(V_GOLDEN, 0x7000, "golden channel inst + USERD + method buffer");
            pr.close();
            log.push_str(&pr.log);
            let ga = nvrm::ChannelArgs {
                gpfifo_va: 0,
                gpfifo_entries: 0x1000 / 8,
                flags: nvrm::channel_flags(true, 0),
                h_vaspace: H_VASPACE,
                engine: nvrm::ENGINE_GR0,
                inst: nvrm::MemDesc { base: V_GOLDEN, size: 0x1000, space: nvrm::ADDR_FBMEM, cache: 1 },
                ramfc: nvrm::MemDesc { base: V_GOLDEN, size: 0x200, space: nvrm::ADDR_FBMEM, cache: 1 },
                userd: nvrm::MemDesc { base: V_GOLDEN + 0x1000, size: 0x200, space: nvrm::ADDR_FBMEM, cache: 1 },
                mthdbuf: nvrm::MemDesc { base: V_GOLDEN + 0x2000, size: 0x5000, space: nvrm::ADDR_FBMEM, cache: 1 },
                internal_flags: nvrm::INTERNAL_FLAGS_ADMIN,
            };
            alloc(&mut log, H_DEVICE, H_GOLDEN_CHAN, nvrm::AMPERE_CHANNEL_GPFIFO_A, &nvrm::channel_params(&ga))?;
            let ge = promote_entries(true, &golden, &own);
            control(&mut log, H_CLIENT, H_SUBDEVICE, nvrm::NV2080_CTRL_CMD_GPU_PROMOTE_CTX, &nvrm::promote_params(nvrm::ENGINE_GR0, H_CLIENT, H_GOLDEN_CHAN, &ge)?)?;
            alloc(&mut log, H_GOLDEN_CHAN, H_3D, nvrm::AMPERE_B, &[])?;
            free(&mut log, H_3D);
            free(&mut log, H_GOLDEN_CHAN);

            // 5. our channel (nvkm_chan_new_ + r535_chan_ramfc_write)
            let mut pr = Pramin::open(bar0);
            pr.zero(V_CHAN, 0x2000, "channel inst + USERD");
            for (o, v) in nvrm::inst_join_words(V_PD3, Mem::Vram, VA_LIMIT) {
                pr.put32(V_CHAN + o as u64, v);
            }
            let pdb = pr.rd64(V_CHAN + 0x200);
            pr.close();
            log.push_str(&pr.log);
            log.push_str(&format!("    instance block joined (gv100_vmm_join): PDB {pdb:#018x}, limit {:#x}, subcontext 0 valid\n", VA_LIMIT - 1));
            let ca = nvrm::ChannelArgs {
                gpfifo_va: VA_GPFIFO,
                gpfifo_entries: GPFIFO_ENTRIES,
                flags: nvrm::channel_flags(true, CHID),
                h_vaspace: H_VASPACE,
                engine: nvrm::ENGINE_GR0,
                inst: nvrm::MemDesc { base: V_CHAN, size: 0x1000, space: nvrm::ADDR_FBMEM, cache: 1 },
                ramfc: nvrm::MemDesc { base: V_CHAN, size: 0x200, space: nvrm::ADDR_FBMEM, cache: 1 },
                userd: nvrm::MemDesc { base: V_CHAN + 0x1000, size: USERD_SIZE, space: nvrm::ADDR_FBMEM, cache: 1 },
                mthdbuf: nvrm::MemDesc { base: mthdbuf.phys, size: f.mthdbuf_size as u64, space: nvrm::ADDR_SYSMEM, cache: 0 },
                internal_flags: nvrm::INTERNAL_FLAGS_ADMIN,
            };
            alloc(&mut log, H_DEVICE, H_CHAN, nvrm::AMPERE_CHANNEL_GPFIFO_A, &nvrm::channel_params(&ca))?;
            control(&mut log, H_CLIENT, H_CHAN, nvrm::NVA06F_CTRL_CMD_BIND, &nvrm::bind_params(nvrm::ENGINE_GR0))?;
            control(&mut log, H_CLIENT, H_CHAN, nvrm::NVA06F_CTRL_CMD_GPFIFO_SCHEDULE, &nvrm::schedule_params(true))?;
            let ue = promote_entries(false, &golden, &own);
            control(&mut log, H_CLIENT, H_SUBDEVICE, nvrm::NV2080_CTRL_CMD_GPU_PROMOTE_CTX, &nvrm::promote_params(nvrm::ENGINE_GR0, H_CLIENT, H_CHAN, &ue)?)?;
            alloc(&mut log, H_CHAN, H_COMPUTE, nvrm::AMPERE_COMPUTE_B, &[])?;
            let computed = f.gr.runlist << 16 | CHID;
            let token = match control(&mut log, H_CLIENT, H_CHAN, nvrm::NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN, &[0u8; 4]) {
                Ok(p) => {
                    let t = nvrm::rd32(&p, 0);
                    log.push_str(&format!("    work submit token {t:#x} (computed {computed:#x}{})\n", if t == computed { ", same" } else { ", different: both are tried at launch" }));
                    t
                },
                Err(e) => {
                    log.push_str(&format!("    {e}; using the computed token {computed:#x}\n"));
                    computed
                },
            };
            // 6. hub TLB flush for the new VA space (tu102_vmm_flush, PAGE_ALL)
            wr(bar0, nvrm::REG_MMU_INVALIDATE_PDB, (V_PD3 >> 8) as u32, "MMU invalidate: PDB >> 8 (our PD3)", &mut log);
            wr(bar0, nvrm::REG_MMU_INVALIDATE_PDB_HI, 0, "MMU invalidate: PDB hi", &mut log);
            wr(bar0, nvrm::REG_MMU_INVALIDATE, nvrm::MMU_INVALIDATE_ALL, "MMU invalidate: PAGE_ALL, trigger", &mut log);
            let tf = timer::now_us();
            while unsafe { rd(bar0, nvrm::REG_MMU_INVALIDATE) } & 0x8000_0000 != 0 && timer::now_us() - tf < 2_000_000 {
                unsafe { crate::arch::cpu::pause() };
            }
            log.push_str(&format!("    invalidate register {:#010x} after {} us\n", unsafe { rd(bar0, nvrm::REG_MMU_INVALIDATE) }, timer::now_us() - tf));
            Ok(token)
        })();
        rep.push_str(&log);
        let token = match r {
            Ok(t) => t,
            Err(e) => {
                rep.push_str(&format!("  setup failed: {e}\n"));
                let mut l = String::new();
                if created {
                    l.push_str("  unwind: freeing our client (RM frees everything under it)\n");
                    free(&mut l, H_CLIENT);
                }
                nvgsp::drain(&mut l);
                rep.push_str(&l);
                rep.push_str(&format!("outcome: FAILED during setup after {} ms: {e}\n  (the screen and GSP-RM are unaffected; the DMA pages stay allocated; power off before another try)\n", (timer::now_us() - t0) / 1000));
                let _ = nvgsp::save_report("compute-report.txt", rep.as_bytes());
                return rep;
            },
        };
        let chid = ramfc_chid(bar0);
        rep.push_str(&format!("  RM's channel id (RAMFC + 0xe8): {chid}{}\n", if chid == CHID { "" } else { " (not the chid 1 we asked for; both are tried)" }));
        unsafe { *(&raw mut STATE) = Some(State { bar0, data, mthdbuf, token, chid, gr: f.gr, put: 0, runs: 0, last: String::new() }) };
        let st = state().unwrap();
        rep.push_str(&format!("  setup done after {} ms; launching\n", (timer::now_us() - t0) / 1000));
        let pass = submit(bar0, st, &p, &mut rep);
        if !pass {
            rep.push_str(&diag(bar0, &st.gr, st.chid));
        }
        rep.push_str(&format!(
            "outcome: {}\n",
            if pass {
                format!("PASS: AMPERE_COMPUTE_B ran {} on the RTX 3060 Ti and wrote the expected 33 words ({} ms in all)", PROBE_NAME, (timer::now_us() - t0) / 1000)
            } else {
                String::from("FAIL: the kernel did not produce the expected words (see the semaphore line and GSP-RM messages). The channel stays allocated; power off to reset.")
            }
        ));
        let _ = st.mthdbuf;
        match nvgsp::save_report("compute-report.txt", rep.as_bytes()) {
            Some(p) => rep.push_str(&format!("report saved to {p}\n")),
            None => rep.push_str("could not save the final report\n"),
        }
        rep
    }

    // ---- for the runtime (drivers/nvcu.rs): the same channel, more work ----

    /// The channel exists and the probe kernel passed on it (the doorbell token is then the one that worked).
    pub fn channel_ready() -> bool {
        state().map(|st| st.last.starts_with("PASS")).unwrap_or(false)
    }

    /// "PASS (422 us)", "" before any run.
    pub fn last_result() -> String {
        state().map(|st| st.last.clone()).unwrap_or_default()
    }

    /// The channel's GP_GET (USERD, through PRAMIN): how far the GPU has fetched.
    pub fn gp_get() -> Option<u32> {
        let st = state()?;
        let mut pr = Pramin::open(st.bar0);
        let v = pr.rd32(V_CHAN + 0x1000 + USERD_GP_GET);
        pr.close();
        Some(v)
    }

    /// Submit one GPFIFO entry (a pushbuffer segment: `gp` from gp_entry) on the channel: GPFIFO ring slot, USERD GP_PUT,
    /// doorbell with the token that worked for the probe. Refuses when the ring is full (the caller waits for its fences).
    pub fn kick(gp: [u32; 2]) -> Result<(), String> {
        let st = state().ok_or("no compute channel (gpu compute run yes)")?;
        if !st.last.starts_with("PASS") {
            return Err(String::from("the compute channel never ran its probe kernel successfully"));
        }
        let d = st.data;
        let mut pr = Pramin::open(st.bar0);
        let userd = V_CHAN + 0x1000;
        let get = pr.rd32(userd + USERD_GP_GET) % GPFIFO_ENTRIES;
        if (st.put + 1) % GPFIFO_ENTRIES == get {
            pr.close();
            return Err(String::from("the GPFIFO ring is full"));
        }
        let slot = st.put % GPFIFO_ENTRIES;
        d.wr32(0x1000 + slot as u64 * 8, gp[0]);
        d.wr32(0x1000 + slot as u64 * 8 + 4, gp[1]);
        fence(Ordering::SeqCst);
        st.put += 1;
        pr.put32(userd + USERD_GP_PUT, st.put % GPFIFO_ENTRIES);
        let _ = pr.rd32(userd + USERD_GP_PUT);
        pr.close();
        fence(Ordering::SeqCst);
        unsafe { core::ptr::write_volatile((st.bar0 + nvrm::REG_DOORBELL as u64) as *mut u32, st.token) };
        Ok(())
    }

    fn status() -> String {
        let mut s = String::from("GPU compute status (read-only)\n");
        match header() {
            Ok((g, bar0, info)) => {
                s.push_str(&format!("  {} ({} SMs), GSP-RM up; BAR1 screen fix {}\n", info.name, info.tpcs * 2, if nvbar1::applied() { "applied" } else { "not applied" }));
                let _ = (g, bar0);
            },
            Err(e) => s.push_str(&format!("  {e}\n")),
        }
        match state() {
            Some(st) => {
                s.push_str(&format!("  channel {H_CHAN:#x} (RM chid {}) with AMPERE_COMPUTE_B, doorbell token {:#x}, {} launches, GP_PUT {}, last {}\n", st.chid, st.token, st.runs, st.put, st.last));
                if let Ok((_, bar0, _)) = header() {
                    s.push_str(&diag(bar0, &st.gr, st.chid));
                }
            },
            None => {
                s.push_str(if unsafe { TRIED } { "  a setup was tried in this boot and failed (see compute-report.txt)\n" } else { "  no compute channel yet (`gpu compute plan`, `gpu compute run yes`)\n" });
                if unsafe { TRIED } {
                    if let Ok((_, bar0, info)) = header() {
                        match facts(&info) {
                            Ok(f) => s.push_str(&diag(bar0, &f.gr, ramfc_chid(bar0))),
                            Err(e) => s.push_str(&format!("  {e}\n")),
                        }
                    }
                }
            },
        }
        s
    }

    /// `gpu compute ...`
    pub fn command(arg: &str) -> String {
        let mut it = arg.split_whitespace();
        match (it.next(), it.next()) {
            (Some("status") | None, _) => status(),
            (Some("plan"), _) => match plan_all() {
                Ok((.., s)) => s + "(plan only: RM was asked three read-only controls; nothing was written to the GPU)\n",
                Err(e) => format!("gpu compute plan: {e}\n"),
            },
            (Some("run"), Some("yes")) => run(),
            (Some("run"), _) => String::from("gpu compute run: see `gpu compute plan`; to do it: gpu compute run yes\n"),
            _ => String::from("usage: gpu compute [status | plan | run yes]\n"),
        }
    }
}
