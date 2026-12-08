//! NVIDIA GSP driver, shared stage-4 pieces: GSP-RM resource-manager RPCs (GSP_RM_ALLOC /
//! GSP_RM_CONTROL / FREE), the RM status codes, the parameter structs stage 4 sends, the
//! Pascal+ "version 2" GMMU page-table formats, and (kernel only) the BAR0 PRAMIN window that
//! lets the CPU read and write VRAM without BAR1 or BAR2.
//!
//! Sources (all MIT):
//!  - nouveau, Linux v6.8: nvkm/subdev/gsp/r535.c (r535_gsp_rpc_rm_alloc_get/_push,
//!    r535_gsp_rpc_rm_ctrl_get/_push, r535_gsp_rpc_rm_free, r535_gsp_client_ctor,
//!    r535_gsp_device_ctor), nvkm/subdev/mmu/vmmgp100.c (gp100_vmm_pde, gp100_vmm_pgt_pte,
//!    gp100_vmm_pd0_pte, gp100_vmm_valid, the gp100_vmm_desc_12/16 level tables),
//!    nvkm/subdev/mmu/vmmgf100.c + vmmgv100.c (gf100_vmm_join_, gv100_vmm_join),
//!    nvkm/subdev/mmu/vmmtu102.c (tu102_vmm_flush), nvkm/subdev/instmem/nv50.c
//!    (nv50_instobj_wr32_slow: the 0x1700 window + 0x700000 PRAMIN aperture);
//!  - the NVIDIA open-gpu-kernel-modules 535.113.01 headers nouveau carries
//!    (include/nvrm/535.113.01) plus nvstatuscodes.h and ctrlc36f.h from the same tag.
//!
//! Struct offsets were taken from gcc offsetof on those headers (scratchpad
//! gsp-layout/probe4.c, output probe4.out), never counted by hand.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
pub fn rd32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).unwrap_or(0)
}
pub fn rd64(b: &[u8], o: usize) -> u64 {
    rd32(b, o) as u64 | (rd32(b, o + 4) as u64) << 32
}

// ---- RM status codes (nvstatuscodes.h, 535.113.01) -------------------------------------------

pub const NV_OK: u32 = 0;

/// The NV_ERR_* / NV_WARN_* name of an RM status word.
pub fn nv_status_name(code: u32) -> &'static str {
    NV_STATUS.iter().find(|(c, _)| *c == code).map(|(_, n)| *n).unwrap_or("NV_ERR_? (not in nvstatuscodes.h 535.113.01)")
}

/// "0x1f NV_ERR_INVALID_ARGUMENT"
pub fn nv_status(code: u32) -> String {
    format!("{code:#x} {}", nv_status_name(code))
}

pub const NV_STATUS: [(u32, &str); 133] = [
    (0x00000000, "NV_OK"),
    (0x0000FFFF, "NV_ERR_GENERIC"),
    (0x00000001, "NV_ERR_BROKEN_FB"),
    (0x00000002, "NV_ERR_BUFFER_TOO_SMALL"),
    (0x00000003, "NV_ERR_BUSY_RETRY"),
    (0x00000004, "NV_ERR_CALLBACK_NOT_SCHEDULED"),
    (0x00000005, "NV_ERR_CARD_NOT_PRESENT"),
    (0x00000006, "NV_ERR_CYCLE_DETECTED"),
    (0x00000007, "NV_ERR_DMA_IN_USE"),
    (0x00000008, "NV_ERR_DMA_MEM_NOT_LOCKED"),
    (0x00000009, "NV_ERR_DMA_MEM_NOT_UNLOCKED"),
    (0x0000000A, "NV_ERR_DUAL_LINK_INUSE"),
    (0x0000000B, "NV_ERR_ECC_ERROR"),
    (0x0000000C, "NV_ERR_FIFO_BAD_ACCESS"),
    (0x0000000D, "NV_ERR_FREQ_NOT_SUPPORTED"),
    (0x0000000E, "NV_ERR_GPU_DMA_NOT_INITIALIZED"),
    (0x0000000F, "NV_ERR_GPU_IS_LOST"),
    (0x00000010, "NV_ERR_GPU_IN_FULLCHIP_RESET"),
    (0x00000011, "NV_ERR_GPU_NOT_FULL_POWER"),
    (0x00000012, "NV_ERR_GPU_UUID_NOT_FOUND"),
    (0x00000013, "NV_ERR_HOT_SWITCH"),
    (0x00000014, "NV_ERR_I2C_ERROR"),
    (0x00000015, "NV_ERR_I2C_SPEED_TOO_HIGH"),
    (0x00000016, "NV_ERR_ILLEGAL_ACTION"),
    (0x00000017, "NV_ERR_IN_USE"),
    (0x00000018, "NV_ERR_INFLATE_COMPRESSED_DATA_FAILED"),
    (0x00000019, "NV_ERR_INSERT_DUPLICATE_NAME"),
    (0x0000001A, "NV_ERR_INSUFFICIENT_RESOURCES"),
    (0x0000001B, "NV_ERR_INSUFFICIENT_PERMISSIONS"),
    (0x0000001C, "NV_ERR_INSUFFICIENT_POWER"),
    (0x0000001D, "NV_ERR_INVALID_ACCESS_TYPE"),
    (0x0000001E, "NV_ERR_INVALID_ADDRESS"),
    (0x0000001F, "NV_ERR_INVALID_ARGUMENT"),
    (0x00000020, "NV_ERR_INVALID_BASE"),
    (0x00000021, "NV_ERR_INVALID_CHANNEL"),
    (0x00000022, "NV_ERR_INVALID_CLASS"),
    (0x00000023, "NV_ERR_INVALID_CLIENT"),
    (0x00000024, "NV_ERR_INVALID_COMMAND"),
    (0x00000025, "NV_ERR_INVALID_DATA"),
    (0x00000026, "NV_ERR_INVALID_DEVICE"),
    (0x00000027, "NV_ERR_INVALID_DMA_SPECIFIER"),
    (0x00000028, "NV_ERR_INVALID_EVENT"),
    (0x00000029, "NV_ERR_INVALID_FLAGS"),
    (0x0000002A, "NV_ERR_INVALID_FUNCTION"),
    (0x0000002B, "NV_ERR_INVALID_HEAP"),
    (0x0000002C, "NV_ERR_INVALID_INDEX"),
    (0x0000002D, "NV_ERR_INVALID_IRQ_LEVEL"),
    (0x0000002E, "NV_ERR_INVALID_LIMIT"),
    (0x0000002F, "NV_ERR_INVALID_LOCK_STATE"),
    (0x00000030, "NV_ERR_INVALID_METHOD"),
    (0x00000031, "NV_ERR_INVALID_OBJECT"),
    (0x00000032, "NV_ERR_INVALID_OBJECT_BUFFER"),
    (0x00000033, "NV_ERR_INVALID_OBJECT_HANDLE"),
    (0x00000034, "NV_ERR_INVALID_OBJECT_NEW"),
    (0x00000035, "NV_ERR_INVALID_OBJECT_OLD"),
    (0x00000036, "NV_ERR_INVALID_OBJECT_PARENT"),
    (0x00000037, "NV_ERR_INVALID_OFFSET"),
    (0x00000038, "NV_ERR_INVALID_OPERATION"),
    (0x00000039, "NV_ERR_INVALID_OWNER"),
    (0x0000003A, "NV_ERR_INVALID_PARAM_STRUCT"),
    (0x0000003B, "NV_ERR_INVALID_PARAMETER"),
    (0x0000003C, "NV_ERR_INVALID_PATH"),
    (0x0000003D, "NV_ERR_INVALID_POINTER"),
    (0x0000003E, "NV_ERR_INVALID_REGISTRY_KEY"),
    (0x0000003F, "NV_ERR_INVALID_REQUEST"),
    (0x00000040, "NV_ERR_INVALID_STATE"),
    (0x00000041, "NV_ERR_INVALID_STRING_LENGTH"),
    (0x00000042, "NV_ERR_INVALID_READ"),
    (0x00000043, "NV_ERR_INVALID_WRITE"),
    (0x00000044, "NV_ERR_INVALID_XLATE"),
    (0x00000045, "NV_ERR_IRQ_NOT_FIRING"),
    (0x00000046, "NV_ERR_IRQ_EDGE_TRIGGERED"),
    (0x00000047, "NV_ERR_MEMORY_TRAINING_FAILED"),
    (0x00000048, "NV_ERR_MISMATCHED_SLAVE"),
    (0x00000049, "NV_ERR_MISMATCHED_TARGET"),
    (0x0000004A, "NV_ERR_MISSING_TABLE_ENTRY"),
    (0x0000004B, "NV_ERR_MODULE_LOAD_FAILED"),
    (0x0000004C, "NV_ERR_MORE_DATA_AVAILABLE"),
    (0x0000004D, "NV_ERR_MORE_PROCESSING_REQUIRED"),
    (0x0000004E, "NV_ERR_MULTIPLE_MEMORY_TYPES"),
    (0x0000004F, "NV_ERR_NO_FREE_FIFOS"),
    (0x00000050, "NV_ERR_NO_INTR_PENDING"),
    (0x00000051, "NV_ERR_NO_MEMORY"),
    (0x00000052, "NV_ERR_NO_SUCH_DOMAIN"),
    (0x00000053, "NV_ERR_NO_VALID_PATH"),
    (0x00000054, "NV_ERR_NOT_COMPATIBLE"),
    (0x00000055, "NV_ERR_NOT_READY"),
    (0x00000056, "NV_ERR_NOT_SUPPORTED"),
    (0x00000057, "NV_ERR_OBJECT_NOT_FOUND"),
    (0x00000058, "NV_ERR_OBJECT_TYPE_MISMATCH"),
    (0x00000059, "NV_ERR_OPERATING_SYSTEM"),
    (0x0000005A, "NV_ERR_OTHER_DEVICE_FOUND"),
    (0x0000005B, "NV_ERR_OUT_OF_RANGE"),
    (0x0000005C, "NV_ERR_OVERLAPPING_UVM_COMMIT"),
    (0x0000005D, "NV_ERR_PAGE_TABLE_NOT_AVAIL"),
    (0x0000005E, "NV_ERR_PID_NOT_FOUND"),
    (0x0000005F, "NV_ERR_PROTECTION_FAULT"),
    (0x00000060, "NV_ERR_RC_ERROR"),
    (0x00000061, "NV_ERR_REJECTED_VBIOS"),
    (0x00000062, "NV_ERR_RESET_REQUIRED"),
    (0x00000063, "NV_ERR_STATE_IN_USE"),
    (0x00000064, "NV_ERR_SIGNAL_PENDING"),
    (0x00000065, "NV_ERR_TIMEOUT"),
    (0x00000066, "NV_ERR_TIMEOUT_RETRY"),
    (0x00000067, "NV_ERR_TOO_MANY_PRIMARIES"),
    (0x00000068, "NV_ERR_UVM_ADDRESS_IN_USE"),
    (0x00000069, "NV_ERR_MAX_SESSION_LIMIT_REACHED"),
    (0x0000006A, "NV_ERR_LIB_RM_VERSION_MISMATCH"),
    (0x0000006B, "NV_ERR_PRIV_SEC_VIOLATION"),
    (0x0000006C, "NV_ERR_GPU_IN_DEBUG_MODE"),
    (0x0000006D, "NV_ERR_FEATURE_NOT_ENABLED"),
    (0x0000006E, "NV_ERR_RESOURCE_LOST"),
    (0x0000006F, "NV_ERR_PMU_NOT_READY"),
    (0x00000070, "NV_ERR_FLCN_ERROR"),
    (0x00000071, "NV_ERR_FATAL_ERROR"),
    (0x00000072, "NV_ERR_MEMORY_ERROR"),
    (0x00000073, "NV_ERR_INVALID_LICENSE"),
    (0x00000074, "NV_ERR_NVLINK_INIT_ERROR"),
    (0x00000075, "NV_ERR_NVLINK_MINION_ERROR"),
    (0x00000076, "NV_ERR_NVLINK_CLOCK_ERROR"),
    (0x00000077, "NV_ERR_NVLINK_TRAINING_ERROR"),
    (0x00000078, "NV_ERR_NVLINK_CONFIGURATION_ERROR"),
    (0x00000079, "NV_ERR_RISCV_ERROR"),
    (0x0000007A, "NV_ERR_FABRIC_MANAGER_NOT_PRESENT"),
    (0x0000007B, "NV_ERR_ALREADY_SIGNALLED"),
    (0x00010001, "NV_WARN_HOT_SWITCH"),
    (0x00010002, "NV_WARN_INCORRECT_PERFMON_DATA"),
    (0x00010003, "NV_WARN_MISMATCHED_SLAVE"),
    (0x00010004, "NV_WARN_MISMATCHED_TARGET"),
    (0x00010005, "NV_WARN_MORE_PROCESSING_REQUIRED"),
    (0x00010006, "NV_WARN_NOTHING_TO_DO"),
    (0x00010007, "NV_WARN_NULL_OBJECT"),
    (0x00010008, "NV_WARN_OUT_OF_RANGE"),
];

// ---- classes (g_allclasses.h / nouveau nvif/class.h) -----------------------------------------

pub const NV01_ROOT: u32 = 0x0000;
pub const NV01_DEVICE_0: u32 = 0x0080;
pub const NV20_SUBDEVICE_0: u32 = 0x2080;
pub const FERMI_VASPACE_A: u32 = 0x90F1;
pub const AMPERE_CHANNEL_GPFIFO_A: u32 = 0xC56F;
pub const AMPERE_USERMODE_A: u32 = 0xC561;
/// GA10x 3D class (nouveau ga102_gr): allocated once on the golden channel, as r535_gr_oneinit.
pub const AMPERE_B: u32 = 0xC797;
pub const AMPERE_COMPUTE_B: u32 = 0xC7C0;

/// NV2080_ENGINE_TYPE_GR0 == RM_ENGINE_TYPE_GR0.
pub const ENGINE_GR0: u32 = 1;

// ---- control commands ------------------------------------------------------------------------

pub const NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES: u32 = 0x90F1_0106;
pub const NVA06F_CTRL_CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
pub const NVA06F_CTRL_CMD_BIND: u32 = 0xA06F_0104;
pub const NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;
pub const NV2080_CTRL_CMD_GPU_PROMOTE_CTX: u32 = 0x2080_012B;
pub const NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE: u32 = 0x2080_1112;
pub const NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE: u32 = 0x2080_2A08;
pub const NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO: u32 = 0x2080_0A32;

pub fn ctrl_name(cmd: u32) -> &'static str {
    match cmd {
        NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES => "NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES",
        NVA06F_CTRL_CMD_GPFIFO_SCHEDULE => "NVA06F_CTRL_CMD_GPFIFO_SCHEDULE",
        NVA06F_CTRL_CMD_BIND => "NVA06F_CTRL_CMD_BIND",
        NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN => "NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN",
        NV2080_CTRL_CMD_GPU_PROMOTE_CTX => "NV2080_CTRL_CMD_GPU_PROMOTE_CTX",
        NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE => "NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE",
        NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE => "NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE",
        NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO => "NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO",
        _ => "?",
    }
}

pub fn class_name(c: u32) -> &'static str {
    match c {
        NV01_ROOT => "NV01_ROOT",
        NV01_DEVICE_0 => "NV01_DEVICE_0",
        NV20_SUBDEVICE_0 => "NV20_SUBDEVICE_0",
        FERMI_VASPACE_A => "FERMI_VASPACE_A",
        AMPERE_CHANNEL_GPFIFO_A => "AMPERE_CHANNEL_GPFIFO_A",
        AMPERE_USERMODE_A => "AMPERE_USERMODE_A",
        AMPERE_B => "AMPERE_B",
        AMPERE_COMPUTE_B => "AMPERE_COMPUTE_B",
        _ => "?",
    }
}

// ---- RPC payloads (g_rpc-structures.h) -------------------------------------------------------

/// rpc_gsp_rm_alloc_v03_00: hClient, hParent, hObject, hClass, status, paramsSize, flags,
/// reserved[4], params[] at 32.
pub const ALLOC_HDR: usize = 32;
/// rpc_gsp_rm_control_v03_00: hClient, hObject, cmd, status, paramsSize, flags, params[] at 24.
pub const CTRL_HDR: usize = 24;
/// rpc_free_v03_00 = NVOS00_PARAMETERS_v03_00 { hRoot, hObjectParent, hObjectOld, status }.
pub const FREE_SIZE: usize = 16;

pub fn alloc_rpc(h_client: u32, h_parent: u32, h_object: u32, class: u32, params: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; ALLOC_HDR + params.len()];
    put32(&mut b, 0, h_client);
    put32(&mut b, 4, h_parent);
    put32(&mut b, 8, h_object);
    put32(&mut b, 12, class);
    put32(&mut b, 20, params.len() as u32);
    b[ALLOC_HDR..].copy_from_slice(params);
    b
}

pub fn control_rpc(h_client: u32, h_object: u32, cmd: u32, params: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; CTRL_HDR + params.len()];
    put32(&mut b, 0, h_client);
    put32(&mut b, 4, h_object);
    put32(&mut b, 8, cmd);
    put32(&mut b, 16, params.len() as u32);
    b[CTRL_HDR..].copy_from_slice(params);
    b
}

/// r535_gsp_rpc_rm_free: hRoot = the client, hObjectParent 0, hObjectOld = the object.
pub fn free_rpc(h_client: u32, h_object: u32) -> Vec<u8> {
    let mut b = vec![0u8; FREE_SIZE];
    put32(&mut b, 0, h_client);
    put32(&mut b, 8, h_object);
    b
}

/// RM's status word in an alloc reply (offset 16).
pub fn alloc_status(reply: &[u8]) -> u32 {
    rd32(reply, 16)
}
/// RM's status word in a control reply (offset 12) and the params RM wrote back.
pub fn control_reply(reply: &[u8]) -> (u32, &[u8]) {
    (rd32(reply, 12), reply.get(CTRL_HDR..).unwrap_or(&[]))
}
/// The status of a free reply (NVOS00 status, offset 12).
pub fn free_status(reply: &[u8]) -> u32 {
    rd32(reply, 12)
}

// ---- object parameters -----------------------------------------------------------------------

/// NV0000_ALLOC_PARAMETERS (108 bytes): hClient, processID = ~0 (r535_gsp_client_ctor),
/// processName[100].
pub fn nv0000_params(h_client: u32) -> Vec<u8> {
    let mut b = vec![0u8; 108];
    put32(&mut b, 0, h_client);
    put32(&mut b, 4, 0xFFFF_FFFF);
    b[8..8 + 6].copy_from_slice(b"LingOS");
    b
}

/// NV0080_ALLOC_PARAMETERS (56 bytes): deviceId 0, hClientShare = the client.
pub fn nv0080_params(h_client: u32) -> Vec<u8> {
    let mut b = vec![0u8; 56];
    put32(&mut b, 4, h_client);
    b
}

/// NV2080_ALLOC_PARAMETERS (4 bytes): subDeviceId 0.
pub fn nv2080_params() -> Vec<u8> {
    vec![0u8; 4]
}

/// NV_VASPACE_ALLOCATION_PARAMETERS (48 bytes): index = NV_VASPACE_ALLOCATION_INDEX_GPU_NEW (0),
/// everything else 0 (r535_mmu_promote_vmm).
pub fn vaspace_params() -> Vec<u8> {
    vec![0u8; 48]
}

/// RM's fixed server-reserved VA window in a client-managed VA space: 512 MiB at 4 GiB. nouveau
/// gets the same range by asking its allocator for 512 MiB with 4 GiB alignment as the first
/// allocation of a VA space starting at 0x1000 (r535_mmu_promote_vmm).
pub const RM_RSVD_VA: u64 = 0x1_0000_0000;
pub const RM_RSVD_SIZE: u64 = 0x2000_0000;

/// One level for NV90F1_CTRL_VASPACE_COPY_SERVER_RESERVED_PDES: physAddress, size, aperture
/// (1 = video memory), pageShift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdeLevel {
    pub phys: u64,
    pub size: u64,
    pub aperture: u32,
    pub page_shift: u8,
}

/// NV90F1_CTRL_VASPACE_COPY_SERVER_RESERVED_PDES_PARAMS (184 bytes): hSubDevice 0,
/// subDeviceId 0, pageSize, virtAddrLo/Hi, numLevelsToCopy, levels[6] of 24 bytes at 40.
pub fn copy_server_reserved_pdes(page_size: u64, lo: u64, hi: u64, levels: &[PdeLevel]) -> Vec<u8> {
    let mut b = vec![0u8; 184];
    put64(&mut b, 8, page_size);
    put64(&mut b, 16, lo);
    put64(&mut b, 24, hi);
    put32(&mut b, 32, levels.len() as u32);
    for (i, l) in levels.iter().enumerate().take(6) {
        let o = 40 + i * 24;
        put64(&mut b, o, l.phys);
        put64(&mut b, o + 8, l.size);
        put32(&mut b, o + 16, l.aperture);
        b[o + 20] = l.page_shift;
    }
    b
}

/// NV_MEMORY_DESC_PARAMS address spaces (ADDR_SYSMEM = 1, ADDR_FBMEM = 2).
pub const ADDR_SYSMEM: u32 = 1;
pub const ADDR_FBMEM: u32 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MemDesc {
    pub base: u64,
    pub size: u64,
    pub space: u32,
    pub cache: u32,
}

/// What NV_CHANNEL_ALLOC_PARAMS (NV_CHANNELGPFIFO_ALLOCATION_PARAMETERS) needs.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChannelArgs {
    pub gpfifo_va: u64,
    pub gpfifo_entries: u32,
    pub flags: u32,
    pub h_vaspace: u32,
    pub engine: u32,
    pub inst: MemDesc,
    pub userd: MemDesc,
    pub ramfc: MemDesc,
    pub mthdbuf: MemDesc,
    pub internal_flags: u32,
}

pub const CHANNEL_PARAMS_SIZE: usize = 360;

pub fn channel_params(a: &ChannelArgs) -> Vec<u8> {
    let mut b = vec![0u8; CHANNEL_PARAMS_SIZE];
    put64(&mut b, 8, a.gpfifo_va); // gpFifoOffset
    put32(&mut b, 16, a.gpfifo_entries);
    put32(&mut b, 20, a.flags);
    put32(&mut b, 28, a.h_vaspace);
    put32(&mut b, 128, a.engine); // engineType
    for (o, m) in [(144, a.inst), (168, a.userd), (192, a.ramfc), (216, a.mthdbuf)] {
        put64(&mut b, o, m.base);
        put64(&mut b, o + 8, m.size);
        put32(&mut b, o + 16, m.space);
        put32(&mut b, o + 20, m.cache);
    }
    put32(&mut b, 244, a.internal_flags);
    b
}

/// NVOS04 flags exactly as r535_chan_ramfc_write / r535_gr_oneinit build them (PHYSICAL, runqueue
/// 0, USERD index value `chid % 8`, index page value `chid / 8`, page fixed). gcc on the nvrm
/// headers gives 0x00200020 for (priv, chid 0) and 0x00201120 for (priv, chid 9).
pub fn channel_flags(privileged: bool, chid: u32) -> u32 {
    let mut f = 1 << 21; // CHANNEL_USERD_INDEX_PAGE_FIXED_TRUE (21:21)
    if privileged {
        f |= 1 << 5; // PRIVILEGED_CHANNEL (5:5)
    }
    f |= (chid % 8) << 8; // CHANNEL_USERD_INDEX_VALUE (10:8)
    f |= (chid / 8) << 12; // CHANNEL_USERD_INDEX_PAGE_VALUE (20:12)
    f
}

/// NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS: PRIVILEGE ADMIN + no error notifiers (0x15; USER 0x14).
pub const INTERNAL_FLAGS_ADMIN: u32 = 0x15;
pub const INTERNAL_FLAGS_USER: u32 = 0x14;

/// NVA06F_CTRL_BIND_PARAMS { engineType }.
pub fn bind_params(engine: u32) -> Vec<u8> {
    engine.to_le_bytes().to_vec()
}
/// NVA06F_CTRL_GPFIFO_SCHEDULE_PARAMS { bEnable, bSkipSubmit }.
pub fn schedule_params(enable: bool) -> Vec<u8> {
    vec![enable as u8, 0]
}

/// NV2080_CTRL_GPU_PROMOTE_CTX_BUFFER_ENTRY (32 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PromoteEntry {
    pub phys: u64,
    pub va: u64,
    pub size: u64,
    pub phys_attr: u32,
    pub buffer_id: u16,
    pub initialize: bool,
    pub nonmapped: bool,
}

pub const PROMOTE_MAX: usize = 16;
pub const PROMOTE_PARAMS_SIZE: usize = 560;

/// NV2080_CTRL_GPU_PROMOTE_CTX_PARAMS (560 bytes): engineType, hClient, ChID, hChanClient,
/// hObject, hVirtMemory, virtAddress, size, entryCount, promoteEntry[16] at 48.
pub fn promote_params(engine: u32, h_chan_client: u32, h_chan: u32, entries: &[PromoteEntry]) -> Result<Vec<u8>, String> {
    if entries.len() > PROMOTE_MAX {
        return Err(format!("{} promote entries, RM takes at most {PROMOTE_MAX}", entries.len()));
    }
    let mut b = vec![0u8; PROMOTE_PARAMS_SIZE];
    put32(&mut b, 0, engine);
    put32(&mut b, 12, h_chan_client);
    put32(&mut b, 16, h_chan);
    put32(&mut b, 40, entries.len() as u32);
    for (i, e) in entries.iter().enumerate() {
        let o = 48 + i * 32;
        put64(&mut b, o, e.phys);
        put64(&mut b, o + 8, e.va);
        put64(&mut b, o + 16, e.size);
        put32(&mut b, o + 24, e.phys_attr);
        put16(&mut b, o + 28, e.buffer_id);
        b[o + 30] = e.initialize as u8;
        b[o + 31] = e.nonmapped as u8;
    }
    Ok(b)
}

// GR context buffers (r535_gr_oneinit's table): the NV0080 engine-context-property index RM
// reports a size for, the NV2080 promote buffer id, and global / init / read-only.
pub const BUF_MAIN: u16 = 0;
pub const BUF_PATCH: u16 = 2;
pub const BUF_BUNDLE_CB: u16 = 3;
pub const BUF_PAGEPOOL: u16 = 4;
pub const BUF_ATTRIBUTE_CB: u16 = 5;
pub const BUF_RTV_CB_GLOBAL: u16 = 6;
pub const BUF_FECS_EVENT: u16 = 9;
pub const BUF_PRIV_ACCESS_MAP: u16 = 10;
pub const BUF_UNRESTRICTED_PRIV_ACCESS_MAP: u16 = 11;

/// (engine-context index, promote id, global, init, ro, name).
pub const GR_CTXBUF_MAP: [(usize, u16, bool, bool, bool, &str); 8] = [
    (0x00, BUF_MAIN, false, true, false, "MAIN"),
    (0x10, BUF_PATCH, false, true, false, "PATCH"),
    (0x11, BUF_BUNDLE_CB, true, false, false, "BUNDLE_CB"),
    (0x0D, BUF_PAGEPOOL, true, false, false, "PAGEPOOL"),
    (0x13, BUF_ATTRIBUTE_CB, true, false, false, "ATTRIBUTE_CB"),
    (0x14, BUF_RTV_CB_GLOBAL, true, false, false, "RTV_CB_GLOBAL"),
    (0x17, BUF_FECS_EVENT, true, true, false, "FECS_EVENT"),
    (0x18, BUF_PRIV_ACCESS_MAP, true, true, true, "PRIV_ACCESS_MAP"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CtxBuf {
    pub id: u16,
    pub name: &'static str,
    pub size: u64,
    /// log2 of the page size (12 / 16 / 21) and of the VA alignment.
    pub page: u8,
    pub align: u8,
    pub global: bool,
    pub init: bool,
    pub ro: bool,
}

fn order_base_2(x: u64) -> u8 {
    if x <= 1 {
        0
    } else {
        (64 - (x - 1).leading_zeros()) as u8
    }
}

/// NV2080_CTRL_INTERNAL_STATIC_GR_GET_CONTEXT_BUFFERS_INFO_PARAMS (1600 bytes:
/// engineContextBuffersInfo[8] x engine[0x19] x {size, alignment}) -> the buffer list
/// r535_gr_oneinit builds from engine 0 (MAIN grows by 64 per-subcontext header pages;
/// PRIV_ACCESS_MAP is followed by a copy as UNRESTRICTED_PRIV_ACCESS_MAP).
pub fn gr_ctxbufs(info: &[u8]) -> Result<Vec<CtxBuf>, String> {
    if info.len() < 0x19 * 8 {
        return Err(format!("context buffer info is {} bytes", info.len()));
    }
    let mut v = Vec::new();
    for i in 0..0x19usize {
        let Some(m) = GR_CTXBUF_MAP.iter().find(|m| m.0 == i) else { continue };
        let mut size = rd32(info, i * 8) as u64;
        if m.1 == BUF_MAIN {
            size = ((size + 0xFFF) & !0xFFF) + 64 * 0x1000;
        }
        let page = if size >= 1 << 21 {
            21
        } else if size >= 1 << 16 {
            16
        } else {
            12
        };
        let align = if m.1 == BUF_ATTRIBUTE_CB { order_base_2(size) } else { page };
        v.push(CtxBuf { id: m.1, name: m.5, size, page, align, global: m.2, init: m.3, ro: m.4 });
        if m.1 == BUF_PRIV_ACCESS_MAP {
            let mut u = *v.last().unwrap();
            u.id = BUF_UNRESTRICTED_PRIV_ACCESS_MAP;
            u.name = "UNRESTRICTED_PRIV_ACCESS_MAP";
            v.push(u);
        }
    }
    Ok(v)
}

/// NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS: baseIndex, numEntries, bMore, entries[32] of
/// 100 bytes at 12 (engineData[16] u32 first). ENGINE_INFO_TYPE: ENG_DESC 0, FIFO_TAG 1,
/// RM_ENGINE_TYPE 2, RUNLIST 3, RUNLIST_PRI_BASE 11.
pub const DEVICE_INFO_PARAMS_SIZE: usize = 3212;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DevInfo {
    pub rm_engine: u32,
    pub runlist: u32,
    pub runlist_pri_base: u32,
    pub eng_desc: u32,
}

pub fn device_info_params(base_index: u32) -> Vec<u8> {
    let mut b = vec![0u8; DEVICE_INFO_PARAMS_SIZE];
    put32(&mut b, 0, base_index);
    b
}

/// (entries, bMore).
pub fn parse_device_info(p: &[u8]) -> Result<(Vec<DevInfo>, bool), String> {
    if p.len() < DEVICE_INFO_PARAMS_SIZE {
        return Err(format!("device info table reply is {} bytes", p.len()));
    }
    let n = (rd32(p, 4) as usize).min(32);
    let more = p[8] != 0;
    let v = (0..n)
        .map(|i| {
            let e = 12 + i * 100;
            DevInfo { rm_engine: rd32(p, e + 2 * 4), runlist: rd32(p, e + 3 * 4), runlist_pri_base: rd32(p, e + 11 * 4), eng_desc: rd32(p, e) }
        })
        .collect();
    Ok((v, more))
}

// ---- GMMU (Pascal+ page table version 2, gp100_vmm_*) ----------------------------------------
//
// Five levels on a 49-bit VA: PD3 (bits 48:47, 4 entries of 8 bytes), PD2 (46:38, 512 x 8),
// PD1 (37:29, 512 x 8), PD0 (28:21, 256 x 16 "dual" entries: big-page table | small-page table,
// or a 2 MiB PTE in the low half), PT (20:12, 512 x 8 for 4 KiB pages).

pub const APER_VID: u64 = 0; // PTE aperture: video memory
pub const APER_SYS_COH: u64 = 2;
pub const APER_SYS_NCOH: u64 = 3;

/// The memory a page table level lives in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mem {
    Vram,
    Sys,
}

/// gp100_vmm_pde: (addr >> 4) | aperture << 1 (VRAM 1, coherent sysmem 2 + VOL bit 3).
pub fn pde(addr: u64, m: Mem) -> u64 {
    (addr >> 4)
        | match m {
            Mem::Vram => 1 << 1,
            Mem::Sys => (2 << 1) | (1 << 3),
        }
}

/// gp100_vmm_valid + gp100_vmm_pgt_pte: VALID | aperture << 1 | VOL << 3 | PRIV << 5 | RO << 6 |
/// kind << 56, with (addr >> 4). Kind 0 = pitch/generic (no compression).
pub fn pte(addr: u64, m: Mem, privileged: bool, ro: bool) -> u64 {
    let (aper, vol) = match m {
        Mem::Vram => (APER_VID, 0),
        Mem::Sys => (APER_SYS_COH, 1),
    };
    (addr >> 4) | 1 | aper << 1 | vol << 3 | (privileged as u64) << 5 | (ro as u64) << 6
}

/// Decode a PDE's target: None when the entry is invalid (aperture 0). The address field is
/// `addr >> 4` above the 4 flag bits, so a table may be 256-byte aligned: the 32-entry big-page
/// tables are (gp100_vmm_desc_lpt; RM's BAR1 PD0[0] on the user's card is 0x1f44a5f2 -> a big
/// page table at 0x1f44a5f00).
pub fn pde_target(e: u64) -> Option<(u64, Mem)> {
    let aper = (e >> 1) & 3;
    let addr = ((e >> 4) & ((1u64 << 46) - 1)) << 8;
    match aper {
        0 => None,
        1 => Some((addr, Mem::Vram)),
        _ => Some((addr, Mem::Sys)),
    }
}

/// Decode a PTE: (address, aperture, valid).
pub fn pte_decode(e: u64) -> (u64, u64, bool) {
    (((e >> 8) & ((1u64 << 46) - 1)) << 12, (e >> 1) & 3, e & 1 != 0)
}

pub fn idx_pd3(va: u64) -> usize {
    ((va >> 47) & 3) as usize
}
pub fn idx_pd2(va: u64) -> usize {
    ((va >> 38) & 511) as usize
}
pub fn idx_pd1(va: u64) -> usize {
    ((va >> 29) & 511) as usize
}
pub fn idx_pd0(va: u64) -> usize {
    ((va >> 21) & 255) as usize
}
pub fn idx_pt(va: u64) -> usize {
    ((va >> 12) & 511) as usize
}

/// gv100_vmm_join: the instance block's PAGE_DIR_BASE (0x200: target VID 0 / SYS 2+VOL, VER2
/// bit 10, 64 KiB big pages bit 11, the PD3 address), the VA limit (0x208), 0x21c = 0, then
/// subcontext 0's PDB copy at 0x2a0 (others 0x1 = invalid) and the valid mask at 0x298.
pub fn inst_join_words(pd3: u64, pd3_mem: Mem, va_limit: u64) -> Vec<(u32, u32)> {
    let mut base = (1u64 << 10) | (1 << 11);
    base |= match pd3_mem {
        Mem::Vram => 0,
        Mem::Sys => 2 | (1 << 2),
    };
    base |= pd3;
    let lim = va_limit - 1;
    let mut w = vec![(0x200, base as u32), (0x204, (base >> 32) as u32), (0x208, lim as u32), (0x20C, (lim >> 32) as u32), (0x21C, 0)];
    for i in 0..64u32 {
        if i == 0 {
            w.push((0x2A4, (base >> 32) as u32));
            w.push((0x2A0, base as u32));
        } else {
            w.push((0x2A4 + i * 0x10, 1));
            w.push((0x2A0 + i * 0x10, 1));
        }
        w.push((0x2A8 + i * 0x10, 0));
    }
    w.push((0x298, 1));
    w.push((0x29C, 0));
    w
}

// ---- registers outside the falcons ------------------------------------------------------------

/// The BAR0 window onto VRAM (nv50_instobj_wr32_slow): 0x1700 = VRAM base >> 16 (1 MiB
/// granular), the window itself at BAR0 + 0x700000.
pub const REG_PRAMIN_WINDOW: u32 = 0x0000_1700;
pub const PRAMIN: u32 = 0x0070_0000;
pub const PRAMIN_SIZE: u64 = 1 << 20;
/// tu102_vmm_flush: PDB >> 8, PDB hi, then INVALIDATE with bit 31 = trigger.
pub const REG_MMU_INVALIDATE_PDB: u32 = 0x00B8_30A0;
pub const REG_MMU_INVALIDATE_PDB_HI: u32 = 0x00B8_30A4;
pub const REG_MMU_INVALIDATE: u32 = 0x00B8_30B0;
/// PAGE_ALL | HUB_ONLY | ALL_PDB (tu102_vmm_flush with a BAR engine reference).
pub const MMU_INVALIDATE_BAR: u32 = 0x8000_0007;
/// PAGE_ALL only (a channel VA space).
pub const MMU_INVALIDATE_ALL: u32 = 0x8000_0001;
/// The usermode doorbell: nouveau ga100_vfn (VF priv base 0xb80000 + user 0x030000) + 0x90.
pub const REG_DOORBELL: u32 = 0x00BB_0090;

/// (window register value, offset inside the 1 MiB PRAMIN window) for a VRAM address.
pub fn pramin_split(pa: u64) -> (u32, u32) {
    (((pa & !0xF_FFFF) >> 16) as u32, (pa & 0xF_FFFF) as u32)
}

// ---- PRAMIN (kernel only) --------------------------------------------------------------------

#[cfg(target_os = "none")]
pub use hw::Pramin;

#[cfg(target_os = "none")]
mod hw {
    use super::*;

    /// VRAM access through the BAR0 window. Saves 0x1700 on open and puts it back on `close`
    /// (also on drop). Every window move and every single-word write is logged with the old
    /// value; bulk fills are summarised.
    pub struct Pramin {
        bar0: u64,
        saved: u32,
        cur: u32,
        pub log: String,
        pub writes: u32,
        closed: bool,
    }

    unsafe fn r(b: u64, reg: u32) -> u32 {
        core::ptr::read_volatile((b + reg as u64) as *const u32)
    }
    unsafe fn w(b: u64, reg: u32, v: u32) {
        core::ptr::write_volatile((b + reg as u64) as *mut u32, v)
    }

    impl Pramin {
        pub fn open(bar0: u64) -> Pramin {
            let saved = unsafe { r(bar0, REG_PRAMIN_WINDOW) };
            let log = format!("    PRAMIN window {REG_PRAMIN_WINDOW:#06x} was {saved:#010x} (VRAM {:#x}); saved, put back when done\n", (saved as u64) << 16);
            Pramin { bar0, saved, cur: saved, log, writes: 0, closed: false }
        }
        fn at(&mut self, pa: u64) -> u32 {
            let (win, off) = pramin_split(pa);
            if win != self.cur {
                let old = unsafe { r(self.bar0, REG_PRAMIN_WINDOW) };
                unsafe { w(self.bar0, REG_PRAMIN_WINDOW, win) };
                self.log.push_str(&format!("    wr {REG_PRAMIN_WINDOW:#08x} = {win:#010x} (was {old:#010x})  PRAMIN window -> VRAM {:#x}\n", (win as u64) << 16));
                self.cur = win;
            }
            PRAMIN + off
        }
        pub fn rd32(&mut self, pa: u64) -> u32 {
            let o = self.at(pa);
            unsafe { r(self.bar0, o) }
        }
        pub fn rd64(&mut self, pa: u64) -> u64 {
            self.rd32(pa) as u64 | (self.rd32(pa + 4) as u64) << 32
        }
        /// One logged VRAM word write (old value read first).
        pub fn wr32(&mut self, pa: u64, v: u32, why: &str) {
            let o = self.at(pa);
            let old = unsafe { r(self.bar0, o) };
            unsafe { w(self.bar0, o, v) };
            self.writes += 1;
            self.log.push_str(&format!("    vram {pa:#011x} = {v:#010x} (was {old:#010x})  {why}\n"));
        }
        pub fn wr64(&mut self, pa: u64, v: u64, why: &str) {
            self.wr32(pa, v as u32, why);
            self.wr32(pa + 4, (v >> 32) as u32, why);
        }
        /// Quiet write (for buffer contents that are summarised by the caller).
        pub fn put32(&mut self, pa: u64, v: u32) {
            let o = self.at(pa);
            unsafe { w(self.bar0, o, v) };
            self.writes += 1;
        }
        /// Zero `len` bytes (4-byte aligned), summarised in one log line.
        pub fn zero(&mut self, pa: u64, len: u64, what: &str) {
            let t0 = crate::arch::timer::now_us();
            let mut a = pa;
            while a < pa + len {
                self.put32(a, 0);
                a += 4;
            }
            let _ = self.rd32(pa + len - 4); // flush the posted writes
            self.log.push_str(&format!("    vram {pa:#011x}..{:#011x} zeroed ({} KiB, {} us)  {what}\n", pa + len, len >> 10, crate::arch::timer::now_us() - t0));
        }
        pub fn close(&mut self) {
            if !self.closed {
                let now = unsafe { r(self.bar0, REG_PRAMIN_WINDOW) };
                if now != self.saved {
                    unsafe { w(self.bar0, REG_PRAMIN_WINDOW, self.saved) };
                    self.log.push_str(&format!("    wr {REG_PRAMIN_WINDOW:#08x} = {:#010x} (was {now:#010x})  PRAMIN window put back\n", self.saved));
                }
                self.cur = self.saved;
                self.closed = true;
            }
        }
    }

    impl Drop for Pramin {
        fn drop(&mut self) {
            self.close();
        }
    }
}
