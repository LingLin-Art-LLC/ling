//! Slab heap allocator with a real, working `free` — what `alloc.rs`'s bump
//! arena never had. Small requests (up to 2040 bytes of usable space) are
//! served from one of eight fixed size-class slabs, each backed by 4KiB
//! frames from [`super::frame`], each page with a free list threaded the same
//! intrusive way `frame`'s buddy free lists are (a freed slot's own first 8
//! bytes hold the next-free pointer — no separate bookkeeping structure,
//! no extra memory). Larger requests go straight to the frame allocator.
//!
//! Every allocation carries an 8-byte header immediately before the
//! pointer handed back, recording which size class (or, for a large
//! allocation, which frame order) it belongs to — the only way `free(ptr)`
//! can know how to reclaim it without every caller having to remember and
//! pass the size back, which would mean touching every call site (there is
//! exactly one today, `strings.rs::alloc_string`, but this is meant to
//! outlive that being true).
use core::ptr;

/// Slot sizes *including* the 8-byte header — an object requesting `n`
/// usable bytes needs `n + 8` to fit a class, and gets back a pointer 8
/// bytes into whichever class slot it landed in.
const CLASS_SIZES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];
const FRAME_SIZE: usize = 4096;

/// Header encoding: the high bit marks a large (frame-backed) allocation,
/// whose remaining bits are its buddy-allocator order; otherwise the low
/// bits are a small allocation's class index (0..8, fits in 3 bits, stored
/// generously in a full `u64` for simplicity — this is one word of
/// overhead per object either way, shaving bits off it buys nothing).
const LARGE_FLAG: u64 = 1 << 63;

// Every slab page keeps its own free list, and a class hands out one page's slots before it goes to
// the next page. With one list per class (as it was), each collection put some 600 000 slots back in
// whatever order they died; after a minute of that the list jumped all over memory, every allocation
// and every step of the next collection was a cache and TLB miss, and a page Horizon drew in 0.2 s
// took 1.5 s and rising.

/// A slab page: its first free slot (index + 1, 0 = none), its size class, whether it is on its
/// class's list of pages with room, and the next page there (number, 0 = the end).
#[derive(Clone, Copy)]
#[repr(C)]
struct PageMeta {
    next: u32,
    free: u16,
    class: u8,
    listed: u8,
}

/// Pages with a free slot, by class (a page number, 0 = none).
static mut ROOM: [u32; CLASS_SIZES.len()] = [0; CLASS_SIZES.len()];
/// `PageMeta` for 512 pages (2 MiB) in a frame of its own, made when one of them is first used.
const META_PER_FRAME: usize = FRAME_SIZE / core::mem::size_of::<PageMeta>();
static mut META: [u64; HEAP_PAGE_LIMIT / META_PER_FRAME] = [0; HEAP_PAGE_LIMIT / META_PER_FRAME];

/// The entry of a page that is (or becomes) a slab page.
#[inline]
unsafe fn meta(page: usize) -> *mut PageMeta {
    (META[page / META_PER_FRAME] as *mut PageMeta).add(page % META_PER_FRAME)
}

/// A freed slot's first word holds its page's next free slot (index + 1).
unsafe fn slot_free(addr: u64, class: usize) {
    let page = (addr >> 12) as usize;
    let m = meta(page);
    write_header(addr, (*m).free as u64);
    (*m).free = ((addr & 0xFFF) as usize / CLASS_SIZES[class]) as u16 + 1;
    if (*m).listed == 0 {
        (*m).listed = 1;
        (*m).next = ROOM[class];
        ROOM[class] = page as u32;
    }
}

/// One bit per 4 KiB page of everything the frame allocator can hand out
/// (8 GiB): set while the page is heap memory (a slab frame, or part of a
/// large allocation). `lingrt`'s garbage collector scans stacks
/// conservatively and only dereferences a candidate pointer that lands in
/// such a page -- anything else is a stale or forged word that must not be
/// touched. It must cover every heap page: an object in a page it misses is
/// never marked, so the collector frees it while it is still in use (an
/// 8 GB Pi 5 crashed that way once the heap grew past 4 GiB).
pub const HEAP_PAGE_LIMIT: usize = 1 << 21;
static mut HEAP_PAGES: [u64; HEAP_PAGE_LIMIT / 64] = [0; HEAP_PAGE_LIMIT / 64];

unsafe fn note_pages(addr: u64, order: usize, on: bool) {
    let first = (addr >> 12) as usize;
    for i in 0..(1usize << order) {
        let page = first + i;
        if page >= HEAP_PAGE_LIMIT {
            break;
        }
        let (w, b) = (page / 64, page % 64);
        if on {
            HEAP_PAGES[w] |= 1 << b;
        } else {
            HEAP_PAGES[w] &= !(1 << b);
        }
    }
}

/// Whether `addr` lies in a page the heap owns right now (see `HEAP_PAGES`).
pub fn is_heap_page(addr: u64) -> bool {
    let page = (addr >> 12) as usize;
    page < HEAP_PAGE_LIMIT && unsafe { (HEAP_PAGES[page / 64] >> (page % 64)) & 1 == 1 }
}

fn class_for(needed: usize) -> Option<usize> {
    CLASS_SIZES.iter().position(|&sz| sz >= needed)
}

unsafe fn write_header(addr: u64, header: u64) {
    ptr::write_volatile(addr as *mut u64, header);
}

unsafe fn read_header(user_ptr: *mut u8) -> u64 {
    ptr::read_volatile((user_ptr as u64 - 8) as *const u64)
}

/// One more slab page for `class`, all of its slots free, in address order -- called only when no
/// page of the class has room, so this is the sole place slab memory growth happens.
unsafe fn refill(class: usize) -> bool {
    let Some(frame_addr) = super::frame::alloc_frames(0) else {
        return false;
    };
    let page = (frame_addr >> 12) as usize;
    // (page 0 would read as "none"; the limit is past what the frame allocator hands out)
    if page == 0 || page >= HEAP_PAGE_LIMIT {
        return false;
    }
    if META[page / META_PER_FRAME] == 0 {
        let Some(f) = super::frame::alloc_frames(0) else {
            super::frame::free_frames(frame_addr, 0);
            return false;
        };
        ptr::write_bytes(f as *mut u8, 0, FRAME_SIZE);
        META[page / META_PER_FRAME] = f;
    }
    note_pages(frame_addr, 0, true);
    let size = CLASS_SIZES[class];
    let count = FRAME_SIZE / size;
    for i in 0..count {
        write_header(frame_addr + (i * size) as u64, if i + 1 < count { i as u64 + 2 } else { 0 });
    }
    *meta(page) = PageMeta { next: ROOM[class], free: 1, class: class as u8, listed: 1 };
    ROOM[class] = page as u32;
    true
}

/// Allocate `size` bytes, 8-byte aligned (every class size and every frame
/// order is a multiple of 8). Returns null on genuine exhaustion — unlike
/// `alloc.rs`'s bump arena, callers get a chance to check rather than an
/// automatic panic, though nothing currently calls this except through
/// `alloc::alloc`, which preserves the panic-on-null behavior that
/// existing callers (`strings.rs`) were already written to assume.
pub fn alloc(size: usize) -> *mut u8 {
    let needed = size + 8;
    unsafe {
        if let Some(class) = class_for(needed) {
            if ROOM[class] == 0 && !refill(class) {
                return ptr::null_mut();
            }
            let page = ROOM[class] as usize;
            let m = meta(page);
            let addr = ((page as u64) << 12) + ((*m).free as u64 - 1) * CLASS_SIZES[class] as u64;
            (*m).free = ptr::read_volatile(addr as *const u64) as u16;
            if (*m).free == 0 {
                // full: off the list until one of its slots is freed
                ROOM[class] = (*m).next;
                (*m).listed = 0;
            }
            write_header(addr, class as u64);
            return (addr + 8) as *mut u8;
        }
        let order = order_for(needed);
        match super::frame::alloc_frames(order) {
            Some(addr) => {
                note_pages(addr, order, true);
                write_header(addr, LARGE_FLAG | order as u64);
                (addr + 8) as *mut u8
            },
            None => ptr::null_mut(),
        }
    }
}

fn order_for(bytes: usize) -> usize {
    let mut order = 0;
    while (FRAME_SIZE << order) < bytes {
        order += 1;
    }
    order
}

// ── Rust `#[global_allocator]` adapter ─────────────────────────────────────
// Wiring this over the slab makes `alloc` (Vec/String/Box/BTreeMap) available
// crate-wide -- the prerequisite for the in-kernel `ling` tree-walking
// interpreter. The slab hands back 8-byte-aligned pointers with a header in
// the 8 bytes *before* the pointer, so:
//   * align <= 8 (the common case; everything the interpreter needs): use the
//     slab pointer directly.
//   * align > 8 (rare): over-allocate `size + align`, return an aligned
//     pointer inside the block, and stash the real slab base in the 8 bytes
//     just before it so `dealloc` can recover and free the true base.
use core::alloc::{GlobalAlloc, Layout};

unsafe fn galloc(layout: Layout) -> *mut u8 {
    let align = layout.align();
    if align <= 8 {
        return alloc(layout.size());
    }
    let raw = alloc(layout.size() + align);
    if raw.is_null() {
        return raw;
    }
    let base = raw as usize;
    // (base + align) & !(align-1) is strictly > base with a gap of at least 8
    // bytes (base is 8-aligned, align >= 16), so stashing a usize at
    // aligned-8 never touches the slab header at base-8.
    let aligned = (base + align) & !(align - 1);
    ptr::write((aligned - 8) as *mut usize, base);
    aligned as *mut u8
}

unsafe fn gdealloc(user_ptr: *mut u8, layout: Layout) {
    if user_ptr.is_null() {
        return;
    }
    if layout.align() <= 8 {
        free(user_ptr);
    } else {
        let base = ptr::read((user_ptr as usize - 8) as *const usize);
        free(base as *mut u8);
    }
}

/// The kernel's global allocator: every `alloc`/`dealloc` runs inside an
/// [`super::IrqLock`] critical section so the unlocked slab free lists are
/// safe against preemption on this single-core kernel.
pub struct KernelHeap;

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // a worker core's background job (video decoding) has its own arena
        if super::aparena::routes_here() {
            return super::aparena::alloc(layout.size(), layout.align());
        }
        let _guard = super::IrqLock::acquire();
        galloc(layout)
    }
    unsafe fn dealloc(&self, user_ptr: *mut u8, layout: Layout) {
        if super::aparena::contains(user_ptr) {
            let _guard = super::IrqLock::acquire();
            return super::aparena::free(user_ptr);
        }
        let _guard = super::IrqLock::acquire();
        gdealloc(user_ptr, layout)
    }
}

/// Return an allocation from [`alloc`] to the heap. Safe to call on any
/// pointer this module handed out; undefined behavior (like any manual
/// allocator) on anything else, a double free, or a null pointer.
pub fn free(user_ptr: *mut u8) {
    if user_ptr.is_null() {
        return;
    }
    unsafe {
        let header = read_header(user_ptr);
        let addr = user_ptr as u64 - 8;
        if header & LARGE_FLAG != 0 {
            note_pages(addr, (header & !LARGE_FLAG) as usize, false);
            super::frame::free_frames(addr, (header & !LARGE_FLAG) as usize);
        } else {
            slot_free(addr, header as usize);
        }
    }
}
