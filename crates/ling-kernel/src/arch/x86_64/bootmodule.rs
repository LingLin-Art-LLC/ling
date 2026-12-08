//! Multiboot2 module (tag type 3) lookup — how the installer gets the
//! disk-boot payload (`diskboot.img`: stage1 + stage2 + the flattened
//! kernel, see `LingOS/live/build-diskboot-x86_64.sh`) into its hands
//! without needing an ISO9660 driver. `live/grub.cfg`'s Install entry loads
//! it via a `module2` directive; GRUB reads the file off the ISO itself
//! (that's its job already) and hands back a plain (start, end) physical
//! address range already sitting in RAM, described by this tag in the same
//! Multiboot2 info structure `framebuffer.rs` reads for its own tag.
use core::ptr;

extern "C" {
    static mb2_info_ptr: u32;
}

/// The Multiboot2 boot command line (tag type 1): GRUB's kernel arguments, or
/// lingboot's `lingboot bootdev=<kind> bootpart=gpt:<guid hex>` naming the
/// partition it was started from (`fs::disks::boot_disk`).
pub fn cmdline() -> Option<alloc::string::String> {
    unsafe {
        let info_ptr = ptr::read_volatile(&raw const mb2_info_ptr);
        if info_ptr == 0 {
            return None;
        }
        let total_size = ptr::read_unaligned(info_ptr as *const u32);
        let mut offset: u32 = 8;
        while offset + 8 <= total_size {
            let tag_ptr = (info_ptr + offset) as *const u32;
            let tag_type = ptr::read_unaligned(tag_ptr);
            let tag_size = ptr::read_unaligned(tag_ptr.add(1));
            if tag_type == 0 || tag_size < 8 {
                break;
            }
            if tag_type == 1 {
                let s = core::slice::from_raw_parts((info_ptr + offset + 8) as *const u8, (tag_size - 8) as usize);
                let n = s.iter().position(|&b| b == 0).unwrap_or(s.len());
                return Some(alloc::string::String::from_utf8_lossy(&s[..n]).into_owned());
            }
            offset += (tag_size + 7) & !7;
        }
        None
    }
}

/// The first Multiboot2 module's (start, end) physical address range, if
/// `grub.cfg` loaded one via `module2`. `None` if there's no Multiboot2
/// info at all (e.g. the disk-boot path, which never sets `mb2_info_ptr`),
/// or no module tag in it (e.g. the Live entry, which doesn't load one).
pub fn first_module() -> Option<(u32, u32)> {
    unsafe {
        let info_ptr = ptr::read_volatile(&raw const mb2_info_ptr);
        if info_ptr == 0 {
            return None;
        }
        let total_size = ptr::read_unaligned(info_ptr as *const u32);
        let mut offset: u32 = 8;
        while offset + 8 <= total_size {
            let tag_ptr = (info_ptr + offset) as *const u32;
            let tag_type = ptr::read_unaligned(tag_ptr);
            let tag_size = ptr::read_unaligned(tag_ptr.add(1));
            if tag_type == 0 {
                break;
            }
            if tag_type == 3 && tag_size >= 16 {
                let base = info_ptr + offset;
                let mod_start = ptr::read_unaligned((base + 8) as *const u32);
                let mod_end = ptr::read_unaligned((base + 12) as *const u32);
                return Some((mod_start, mod_end));
            }
            offset += (tag_size + 7) & !7;
        }
        None
    }
}

/// Every boot module: its name (the module's command line) and its bytes. `KERNEL.ELF` and
/// `LOADER.EFI` are what an install copies; `<NAME>.PAK` are the apps' files. Allocates nothing
/// (it runs before the heap exists).
pub fn each_module(mut f: impl FnMut(&'static str, &'static [u8])) {
    unsafe {
        let info_ptr = ptr::read_volatile(&raw const mb2_info_ptr);
        if info_ptr == 0 {
            return;
        }
        let total_size = ptr::read_unaligned(info_ptr as *const u32);
        let mut offset: u32 = 8;
        while offset + 8 <= total_size {
            let tag_type = ptr::read_unaligned((info_ptr + offset) as *const u32);
            let tag_size = ptr::read_unaligned((info_ptr + offset + 4) as *const u32);
            if tag_type == 0 || tag_size < 8 {
                break;
            }
            if tag_type == 3 && tag_size > 16 {
                let base = info_ptr + offset;
                let (start, end) = (ptr::read_unaligned((base + 8) as *const u32), ptr::read_unaligned((base + 12) as *const u32));
                let s = core::slice::from_raw_parts((base + 16) as *const u8, (tag_size - 16) as usize);
                let n = s.iter().position(|&b| b == 0).unwrap_or(s.len());
                if end > start {
                    if let Ok(name) = core::str::from_utf8(&s[..n]) {
                        f(name, core::slice::from_raw_parts(start as *const u8, (end - start) as usize));
                    }
                }
            }
            offset += (tag_size + 7) & !7;
        }
    }
}
