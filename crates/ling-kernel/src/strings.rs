//! Ling's generic string runtime (`ling_str_*`), backed by `mm::heap`'s
//! slab allocator. Layout: a length-prefixed buffer — 4-byte LE length,
//! then that many content bytes — addressed by a NaN-boxed heap value.
//! Encoding matches `ling_codegen::cranelift::runtime` exactly (there's no
//! way to share that module directly across the no_std boundary, so the
//! tag constants are duplicated here — keep in sync with
//! `crates/ling-codegen/src/cranelift/runtime.rs` if that ever changes).
//!
//! Nothing here ever calls `mm::heap::free`: the Ling compiler doesn't emit
//! drop/refcount calls for kernel-target code. Instead every string is a
//! `lingrt` collector object -- a 16-byte `GcHdr` sits right before the
//! length word the value points at -- and `lingrt::gc_collect` frees the
//! ones nothing refers to any more.
use core::ptr;

const TAG_PATTERN: u64 = 0x7F00_0000_0000_0000;
pub(crate) const TAG_KIND_STRING: u64 = 0x0003_0000_0000_0000;
const PTR_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

pub(crate) fn tag_kind(v: u64) -> u64 {
    v & 0x00FF_0000_0000_0000
}

fn encode(ptr: *const u8) -> u64 {
    TAG_PATTERN | TAG_KIND_STRING | (ptr as u64 & PTR_MASK)
}

pub(crate) fn decode_ptr(val: u64) -> *mut u8 {
    (val & PTR_MASK) as *mut u8
}

pub(crate) unsafe fn header_len(ptr: *const u8) -> usize {
    u32::from_le_bytes([*ptr, *ptr.add(1), *ptr.add(2), *ptr.add(3)]) as usize
}

unsafe fn data_ptr(ptr: *mut u8) -> *mut u8 {
    ptr.add(4)
}

/// Read the bytes out of a *tagged* boxed string value (masks off the tag
/// bits itself).
pub(crate) unsafe fn bytes_of(val: u64) -> &'static [u8] {
    bytes_of_ptr(decode_ptr(val))
}

/// Read the bytes out of an already-untagged buffer pointer — what a
/// `ling_kernel_*` intrinsic's argument is by the time it arrives (the
/// compiler's `dynamic_to_raw` strips the tag bits at the call site, since
/// kernel intrinsics always want a raw pointer, never the NaN-boxed bit
/// pattern). Nothing here ever frees a string (see the module doc), so
/// this is safe to hand back as `'static`.
pub(crate) unsafe fn bytes_of_ptr(p: *mut u8) -> &'static [u8] {
    let len = header_len(p);
    core::slice::from_raw_parts(data_ptr(p), len)
}

fn alloc_string(len: usize) -> *mut u8 {
    // A compiled program's very first act can be building a string literal,
    // before anything has called ling_kernel_init (LingStationX never does).
    crate::lingrt::ensure_init();
    let base = crate::lingrt::gc_alloc(crate::lingrt::GC_HDR + 4 + len, crate::lingrt::GK_STR);
    let buf = unsafe { base.add(crate::lingrt::GC_HDR) };
    let len_bytes = (len as u32).to_le_bytes();
    unsafe { ptr::copy_nonoverlapping(len_bytes.as_ptr(), buf, 4) };
    buf
}

// ── String literals, made once ───────────────────────────────────────────────
// Compiled Ling code calls `ling_str_new` each time it evaluates a literal: every `st_lget("d_y", k)`
// allocated a fresh "d_y" (Horizon: some 650 000 objects every other frame, and the heap's free lists
// so scattered by it that every allocation got slower by the minute). Text in the image's read-only
// data never changes, so its string object is made once and handed out from then on. These objects
// are not on the collector's list: they are never swept, and marking one does no harm.

const LIT_SLOTS: usize = 1 << 17;
const LIT_PROBE: usize = 8;
#[derive(Clone, Copy)]
struct Lit {
    at: usize,
    len: usize,
    val: u64,
}
static mut LITS: alloc::vec::Vec<Lit> = alloc::vec::Vec::new();

extern "C" {
    static _text_end: u8;
    static _rodata_end: u8;
}

unsafe fn literal(bytes: *const u8, len: usize) -> Option<u64> {
    let at = bytes as usize;
    if at < (&raw const _text_end) as usize || at >= (&raw const _rodata_end) as usize || len > 4096 {
        return None;
    }
    crate::lingrt::ensure_init();
    let t = &mut *(&raw mut LITS);
    if t.is_empty() {
        let mut v = alloc::vec::Vec::new();
        v.try_reserve_exact(LIT_SLOTS).ok()?;
        v.resize(LIT_SLOTS, Lit { at: 0, len: 0, val: 0 });
        *t = v;
    }
    let h = (at ^ (len << 20)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - 17);
    for k in 0..LIT_PROBE {
        let e = &mut t[(h + k) & (LIT_SLOTS - 1)];
        if e.at == at && e.len == len {
            return Some(e.val);
        }
        if e.at == 0 {
            let _g = crate::mm::IrqLock::acquire();
            if e.at != 0 {
                return None;
            }
            let base = crate::lingrt::gc_immortal(crate::lingrt::GC_HDR + 4 + len, crate::lingrt::GK_STR)?;
            let buf = base.add(crate::lingrt::GC_HDR);
            ptr::copy_nonoverlapping((len as u32).to_le_bytes().as_ptr(), buf, 4);
            ptr::copy_nonoverlapping(bytes, data_ptr(buf), len);
            e.val = encode(buf);
            e.len = len;
            e.at = at;
            return Some(e.val);
        }
    }
    None
}

/// Build a new Ling string object from raw bytes (e.g. a string literal's
/// data, or a byte buffer assembled by a kernel intrinsic like
/// `ling_kernel_read_line`).
#[no_mangle]
pub unsafe extern "C" fn ling_str_new(bytes: *const u8, len: usize) -> u64 {
    if let Some(v) = literal(bytes, len) {
        return v;
    }
    let buf = alloc_string(len);
    ptr::copy_nonoverlapping(bytes, data_ptr(buf), len);
    encode(buf)
}

/// `len(x)` — the compiler routes every `len` here, so it must handle lists as
/// well as strings. Strings count *characters* (UTF-8), like the interpreter.
#[no_mangle]
pub unsafe extern "C" fn ling_str_len(val: u64) -> u64 {
    use crate::lingrt;
    let n = if lingrt::is_str(val) {
        lingrt::str_of(val).chars().count()
    } else if lingrt::is_list(val) {
        lingrt::list_items(val).len()
    } else {
        0
    };
    (n as f64).to_bits()
}

/// Concatenate; a non-string operand is formatted the interpreter's way.
#[no_mangle]
pub unsafe extern "C" fn ling_str_concat(a: u64, b: u64) -> u64 {
    use crate::lingrt;
    if !(lingrt::is_str(a) && lingrt::is_str(b)) {
        let mut s = alloc::string::String::new();
        lingrt::fmt_into(&mut s, a);
        lingrt::fmt_into(&mut s, b);
        return lingrt::mk_str(&s);
    }
    let (pa, pb) = (decode_ptr(a), decode_ptr(b));
    let (la, lb) = (header_len(pa), header_len(pb));
    let buf = alloc_string(la + lb);
    ptr::copy_nonoverlapping(data_ptr(pa), data_ptr(buf), la);
    ptr::copy_nonoverlapping(data_ptr(pb), data_ptr(buf).add(la), lb);
    encode(buf)
}

#[no_mangle]
pub unsafe extern "C" fn ling_str_eq(a: u64, b: u64) -> u64 {
    let eq = bytes_of(a) == bytes_of(b);
    if eq {
        0x7F02_0000_0000_0000
    } else {
        0x7F01_0000_0000_0000
    }
}
