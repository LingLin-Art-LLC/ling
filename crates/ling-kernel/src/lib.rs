#![no_std]
#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]

// The kernel now has a real global allocator (a `GlobalAlloc` adapter over the
// slab in `mm::heap`), so `alloc` collections are available crate-wide -- the
// foundation for the in-kernel `ling` tree-walking interpreter.
extern crate alloc;

/// Route every `alloc`/`dealloc` through the slab heap. Safe because
/// `mm::init_physical_memory()` seeds the frame allocator early in `init()`,
/// before anything allocates.
#[global_allocator]
static KERNEL_HEAP: crate::mm::heap::KernelHeap = crate::mm::heap::KernelHeap;

// ─── Per-architecture backend (CPU intrinsics, boot stub, port/MMIO I/O) ────
pub mod arch;

// ─── Device drivers (console, input, storage, framebuffer) ─────────────────
pub mod drivers;

// ─── lingfs and everything built on it (block device, users, packages) ─────
pub mod fs;

// ─── Task scheduling ─────────────────────────────────────────────────────
pub mod proc;

// ─── Syscall ABI ring-3 processes use ────────────────────────────────────
pub mod abi;

// ─── Physical memory management (frame allocator; paging/heap follow) ──────
pub mod mm;

// ─── Arch-neutral Ling runtime support: hashing, allocation, strings, sigs ──
// TLS 1.3 crypto suite (SHA-256/HMAC/HKDF/ChaCha20-Poly1305/X25519) + hardware
// entropy (RDRAND / the Pi's RNG) -- the foundation HTTPS/lingtp/fu.ling-lang.org
// build on.
pub mod crypto;
pub mod codec;
// TLS 1.3 client (HTTPS) built on crypto + netstack.
pub mod tls;
// X.509 chain / host name / CertificateVerify checks for tls.rs's verified handshakes.
pub mod x509;
// `claude`: Claude in the LingOS shell (SSH + Terminal), over verified TLS.
pub mod claude;
pub mod ed25519;
pub mod hash;
// Horizon's first-party cookie jar and the shared credential store (both sealed through the keyring).
pub mod cookies;
pub mod creds;
pub mod modes;
pub mod motd;
pub mod prof;
// Parallel pixel work over the other CPU cores (x86-64 SMP; serial on the Pi).
pub mod par;
pub mod remote;
// Boot-time service configuration (SSH-at-boot prompt + persistence).
#[cfg(target_arch = "x86_64")]
pub mod services;
// `ling run` inside LingOS: the Ling front end (lexer, parser, `use`
// resolution, MIR lowering -- generated no_std copies of the compiler's own
// sources) and a MIR interpreter over the same runtime bundled apps use.
pub mod lingc;
// The Terminal's `ling run` / `ling eval` facade over it (captured output).
pub mod ling;
pub mod runtime;
pub mod strings;

#[cfg(target_arch = "x86_64")]
pub mod history;
#[cfg(target_arch = "x86_64")]
pub mod life;

// First-boot setup wizard: a framebuffer form (language, time zone, hostname,
// passwords, SSH) driven by the serial console today and by USB keyboard/mouse
// once that lands. aarch64/Raspberry Pi only (no WM there to host it).
#[cfg(target_arch = "aarch64")]
pub mod setup;

// The Ling value runtime for compiled `.ling` programs: lists, string/number
// semantics, module globals, the `st_*` store, maths, and the `ling_builtin`
// by-name dispatcher — what lets a full app like LingStationX link in-kernel.
pub mod lingrt;
/// Horizon's CSS selector matching (`css_sel_*`, ling-cssmatch), reached through lingrt's store builtins.
pub mod cssmatch;
/// Records (`form`) and `ok`/`bad` results for compiled Ling.
pub mod lingrec;
/// Green threads (coroutines) for Ling isolates and Rust workers.
pub mod coro;
/// Wall-clock time: network (SNTP), board clock, build-date floor.
pub mod clock;
/// LWP-1, Ling Wallet's peer-to-peer transport (handshake, frames, peers).
pub mod lwp;
/// The `p2p_*` builtins over `lwp`.
pub mod p2prt;
/// Ling Wallet builtins (hex/bytes/U256, the lw_* LW-1 crypto, HyperTorus PoW).
pub mod walletrt;
/// Boot services, sign-in apps started in the background, the idle lock.
pub mod startup;
/// LingCal + LingScheduler: calendar reminders, `.lcron` automations, keyring secrets, SSH client.
pub mod lingsched;
/// Isolates and channels (`thread_spawn`, `chan_*`) on coroutines.
pub mod iso;
/// The SQL engine behind `db_*` (SQLite's semantics for the statements apps use).
pub mod sqlmini;
/// `db_open` / `db_exec` / `db_query` over sqlmini, durable through journals + snapshots.
pub mod dbrt;
// App builtins for compiled programs (window, px_* drawing, fonts, input, files)
// and the read-only files `ling build` bakes into the image ([includes]).
pub mod lingapp;
/// The per-app resource ledger: what an app made goes when it ends.
pub mod appres;
#[cfg(target_arch = "x86_64")]
pub mod a11y;
// Report a problem: os_report_* for apps/lingreport
pub mod errreport;
// Live counters (net/disk bytes, task switches, RAM total) for the system monitor.
pub mod kstats;
// Host-runtime builtins lingapp lacked (grad_rect, font_text_px, read_file_bytes,
// list_dir, named pad buttons, audio_tone, emu_* = none) -- Ling Arcade on LingOS.
pub mod hostcompat;
/// Microphone, MIDI bars, knots and line-drawn widgets for games (Crypto Donuts, Karaoke Hero).
pub mod gamedsp;
#[cfg(target_arch = "x86_64")]
pub mod emuhost;
pub mod gamekit;
pub mod appfs;
// Files for programs: lingfs in front of appfs, per-program data roots.
pub mod vfs;
/// Files pastes as a background job (lingapp::present drives it).
pub mod copyjob;
/// Files' Properties, the per-drive Trash, the disk tools; the "Burn all trash" animation + sounds.
pub mod fsx;
pub mod fsx_burn;
pub mod hitch;
pub mod keyring;
// Drive encryption: the system drive and data drives, unlocked by sign-in.
#[cfg(target_arch = "x86_64")]
pub mod diskcrypt;
pub mod vault;
// Networking builtins for programs (net_*, http_*) over the netstack.
pub mod netapi;
/// LingSockets: TLS WebSockets, requests with headers, JSON documents for apps (Horizon).
pub mod lingsock;
/// Horizon's chat media: inline sound players, file uploads, colour emoji (hx_*).
pub mod hxmedia;
/// Spotify for Horizon in the kernel (the PC's ling-spotify helper): access point, zeroconf, Web API, player.
pub mod lingspot;
// Host builtins larger programs need (animation drivers, string helpers, localized names).
pub mod compat;
pub mod wifi;
// LingStationX's daw_* builtins: the project model (project.json), transport.
pub mod lingdaw;

use core::ptr;

// Bring the moved-under-`arch`/`drivers`/`fs`/`proc` modules back into scope
// under their original bare names — this file is the crate root, so before
// the Phase 1 restructure every one of these was a direct child module,
// nameable without qualification; now that they're nested, that only still
// holds with an explicit `use`.
use crate::arch::cpu;
#[cfg(target_arch = "x86_64")]
use crate::arch::{bootmodule, io, timer};
#[cfg(target_arch = "aarch64")]
use crate::drivers::uart;
#[cfg(target_arch = "x86_64")]
use crate::drivers::{
    browser, display, flags, font8x8, font_unicode, framebuffer, kbdlayout, keyboard, lingfu,
    locale, mixer, mouse, net_e1000, netstack, serial, term, theme, ui_scale, vga, wm, wm_liquid,
};
#[cfg(target_arch = "x86_64")]
use crate::fs::{blockdev, lingfs, packages, users};
use crate::proc::sched;

static mut KERNEL_INIT_DONE: bool = false;

/// Has [`init`] run? The Ling value runtime (`lingrt`) initialises the kernel
/// lazily on its first allocation, for programs (like LingStationX) whose entry
/// never calls `ling_kernel_init` itself.
pub fn is_initialized() -> bool {
    unsafe { KERNEL_INIT_DONE }
}

/// Initialize the kernel: bring up the console (VGA+serial on x86_64, PL011
/// UART on aarch64/Raspberry Pi) and print a ready banner. Idempotent: a
/// `.ling` kernel may call `ling_kernel_init()` and the value runtime may also
/// trigger it on first allocation.
pub fn init() {
    unsafe {
        if KERNEL_INIT_DONE {
            return;
        }
        KERNEL_INIT_DONE = true;
    }
    #[cfg(target_arch = "x86_64")]
    {
        serial::init();
        framebuffer::init();
        // Reprograms the VGA DAC palette entries (not just which of the 16
        // slots a cell picks) — swap `THEME_LINGOS` for another `vga::Theme`
        // to retheme the whole console; see its doc comment.
        vga::apply_theme(&vga::THEME_LINGOS);
        unsafe { vga::disable_hardware_cursor() };
        term::clear_active();
        term::set_color_active(vga::color_byte(
            vga::Color::LightGreen as u8,
            vga::Color::Black as u8,
        ));
        serial::write(b"ling-kernel initialized\n");
        timer::calibrate();

        // Real interrupts from here on: GDT+TSS (IST1 double-fault stack)
        // before the IDT (whose gates reference the GDT's kernel code
        // selector), the IDT before the PIC remap (a stray IRQ landing on an
        // unmapped vector before this would triple-fault instead of hitting
        // `isr_spurious`), and the mouse's synchronous 8042 handshake before
        // IRQ12 is unmasked (see `mouse::init`'s doc comment for why the
        // order matters there specifically).
        arch::boot::stack_guard_arm();
        arch::gdt::init(arch::boot::boot_stack_top());
        arch::idt::init();
        arch::pic::init();
        mouse::init();
        arch::pic::unmask(0); // PIT heartbeat
        arch::pic::unmask(1); // keyboard
        arch::pic::unmask(12); // mouse
        timer::start_periodic(100);
        unsafe { cpu::sti() };
        serial::write(b"interrupts enabled (IDT+PIC, 100Hz heartbeat)\n");

        mm::init_physical_memory();
        console_write(b"mm: ");
        print_decimal((mm::frame::free_frame_count() * 4) as u64);
        console_write(b" KiB free (frame allocator)\n");

        // Real page tables (NX + W^X on the kernel image) replacing
        // boot.rs's temporary flat RWX map — must come after the frame
        // allocator (page tables are themselves frame-allocated) and before
        // anything that depends on the kernel's .text/.rodata actually
        // being protected.
        arch::paging::init();
        serial::write(b"paging enabled (NX, W^X kernel image)\n");

        // Ring-3 processes: must come after paging (per-process address
        // spaces clone the kernel PML4) and after the GDT (STAR encodes
        // its kernel code selector) — before anything ever executes
        // `syscall`, which is only true once a process exists at all.
        arch::trap::init();
        serial::write(b"syscall/sysret enabled (ring-3 processes ready)\n");

        // Establish the shell as slot 0 of the cooperative scheduler before
        // anything (a shell command, `ling_kernel_spawn`) can depend on it.
        sched::init_main_task();

        // The other cores, as a worker pool for pixel work (3-D bands, frame
        // scaling / copies). Needs paging, the GDT/IDT and the heap.
        arch::smp::init();

        // USB keyboards, mice and flash drives: take each xHCI controller from
        // the firmware (legacy-USB handoff) and enumerate what is plugged in.
        arch::xhci::init();
    }
    #[cfg(target_arch = "aarch64")]
    {
        // Detect Pi 3/4/5 from the CPU core (MIDR_EL1) before touching any MMIO:
        // the peripheral base, VideoCore mailbox, UART and interrupt controller
        // all moved between generations, and everything below reads this.
        arch::mmio::init_board();
        arch::fdt::preserve(); // before anything allocates: the tree sits in free RAM
        uart::init(); // UART0+GPIO on Pi 3/4; the firmware-init debug UART10 on Pi 5

        // HDMI first: bring up the framebuffer via the VideoCore mailbox, paint
        // the boot banner, and open the scrolling text console — so every
        // console_write below is visible on screen. On Pi 5 this is the only
        // output path (no serial without the debug-UART cable), and it comes up
        // before the Pi 3-only interrupt wiring (skipped on Pi 5) as first life.
        crate::drivers::framebuffer::init();
        // the boot screen's dark ground at once (it paints itself once the
        // heap is up); the purple banner is only the console's backdrop now
        crate::drivers::framebuffer::clear_physical(0x040407);
        crate::drivers::fbcon::init();

        console_write(b"ling-kernel initialized\n");

        arch::vectors::init();
        arch::timer::calibrate();

        // Same ordering discipline as the x86_64 side: vector table before
        // anything routes to it, every one-time setup before the first
        // `cpu::sti` (`daifclr`) lets an IRQ land. The Pi 3 routes through its
        // legacy VC / QA7 controllers, the Pi 4 and 5 through the GIC-400.
        arch::intc::init();
        arch::timer::start_periodic(100);
        unsafe { cpu::sti() };
        console_write(if arch::gic::active() {
            b"interrupts enabled (VBAR_EL1+GIC-400, 100Hz heartbeat)\n"
        } else {
            b"interrupts enabled (VBAR_EL1+intc, 100Hz heartbeat)\n"
        });
        if arch::gic::active() {
            let (en, dctl, cctl, el) = arch::gic::status();
            console_write(b"gic: ISENABLER0=0x");
            print_hex64(en as u64);
            console_write(b" GICD_CTLR=0x");
            print_hex64(dctl as u64);
            console_write(b" GICC_CTLR=0x");
            print_hex64(cctl as u64);
            console_write(b" IGROUPR0=0x");
            print_hex64(arch::gic::group0() as u64);
            console_write(b" EL");
            print_decimal(el);
            if !arch::gic::timer_enabled() {
                console_write(b" -- timer PPI refused (group 0 interrupts: this firmware ran no ARM stub), no timer IRQs");
            }
            console_write(b"\n");
        }

        mm::init_physical_memory();
        // what the firmware handed over in x0: the device tree (model + RAM
        // ranges) or, on QEMU without -dtb, nothing (the mailbox answers then)
        {
            let (_, n) = arch::fdt::memory_regions();
            console_write(b"dtb: ");
            match arch::fdt::model() {
                Some(m) => console_write(m.as_bytes()),
                None if n == 0 => {
                    console_write(b"none (x0=0x");
                    print_hex64(arch::boot::dtb_ptr());
                    let p = arch::boot::dtb_ptr();
                    if p >= 0x1000 && p < mm::ram_end().max(1 << 30) && p & 3 == 0 {
                        console_write(b" -> 0x");
                        print_hex64(unsafe { core::ptr::read_volatile(p as *const u32) }.swap_bytes() as u64);
                    }
                    console_write(b", kernel end 0x");
                    print_hex64(arch::boot::kernel_end());
                    console_write(b"; RAM banks from the firmware mailbox + board revision)");
                },
                None => console_write(b"(no model string)"),
            }
            if n > 0 {
                console_write(b", ");
                print_decimal(n as u64);
                console_write(b" RAM region(s)");
            }
            console_write(b"\n");
        }
        console_write(b"mm: ");
        print_decimal((mm::frame::free_frame_count() * 4) as u64);
        console_write(b" KiB free (frame allocator), ");
        print_decimal(mm::ram_region_count() as u64);
        console_write(b" RAM bank(s), top 0x");
        print_hex64(mm::ram_end());
        console_write(b", board revision 0x");
        print_hex64(arch::mailbox::board_revision().unwrap_or(0) as u64);
        console_write(b"\n");

        // MMU + caches: RAM cacheable, framebuffer/DMA pool uncached, MMIO Device.
        let ram_end = mm::ram_end().max(128 << 20);
        arch::paging::init_rpi(ram_end);
        console_write(b"mmu: identity map on (caches enabled)\n");
        // The cooperative task table: slot 0 is this boot stack; the SSH
        // server and the Messenger listener get their own 2 MiB stacks.
        sched::init_main_task();
        // the animated boot screen (needs the heap): over the banner + console
        // until the desktop, a console image's prompt or the setup wizard
        crate::drivers::bootscreen::begin();
    }
}

/// Paint a one-time boot banner to the Raspberry Pi HDMI framebuffer so there's
/// a visible sign of life even on boards (Pi 5) whose serial console this
/// kernel can't yet drive. Harmless no-op if the mailbox didn't hand back a
/// framebuffer.
#[cfg(target_arch = "aarch64")]
fn append_bytes(buf: &mut [u8], n: &mut usize, s: &[u8]) {
    for &b in s {
        if *n < buf.len() {
            buf[*n] = b;
            *n += 1;
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn rpi_boot_screen() {
    use crate::drivers::{font8x8, framebuffer};
    let Some(fb) = framebuffer::get() else { return };
    let w = fb.width;
    let board = match arch::mmio::board() {
        arch::mmio::RpiBoard::Pi3 => &b"Raspberry Pi 3 (BCM2837, Cortex-A53)"[..],
        arch::mmio::RpiBoard::Pi4 => &b"Raspberry Pi 4 (BCM2711, Cortex-A72)"[..],
        arch::mmio::RpiBoard::Pi5 => &b"Raspberry Pi 5 (BCM2712, Cortex-A76)"[..],
        arch::mmio::RpiBoard::Unknown => &b"Raspberry Pi (unrecognized SoC)"[..],
    };
    const BG: u32 = 0x14_14_20;
    const BAR: u32 = 0x6C_3A_FF;
    framebuffer::clear(BG);
    framebuffer::fill_rect(0, 0, w, 64, BAR);
    font8x8::set_scale(3);
    font8x8::draw_str(28, 20, b"LingOS", 0xFF_FF_FF, BAR);
    font8x8::set_scale(2);
    font8x8::draw_str(28, 104, b"Welcome -- first boot", 0xFF_FF_FF, BG);
    font8x8::set_scale(1);
    font8x8::draw_str(28, 152, b"a from-scratch OS written in Ling", 0xC8_C8_D8, BG);
    font8x8::draw_str(28, 176, board, 0x66_CC_FF, BG);

    // Auto-detected display resolution (EDID, with firmware/size fallbacks).
    let mut line = [0u8; 56];
    let mut n = 0usize;
    append_bytes(&mut line, &mut n, b"display: ");
    n += write_decimal(&mut line[n..], fb.width as u64);
    append_bytes(&mut line, &mut n, b" x ");
    n += write_decimal(&mut line[n..], fb.height as u64);
    append_bytes(&mut line, &mut n, b"  (auto-detected)");
    font8x8::draw_str(28, 200, &line[..n], 0xC8_C8_D8, BG);
    font8x8::set_scale(1);
}

/// Write a byte string to the kernel's primary console (the active terminal
/// + serial on x86_64, UART on aarch64). Shared by the panic path and the
/// `ling_kernel_*` intrinsics below, so both architectures stay behind one
/// set of names.
pub(crate) fn console_write(bytes: &[u8]) {
    // Optional capture: when a graphics app (e.g. the Terminal) runs a spawned
    // native process, that process's SYS_WRITE output comes through here. The
    // caller enables capture so it can show the output in its own window
    // rather than only on the (invisible-in-graphics-mode) text console.
    unsafe {
        if CONSOLE_CAPTURING {
            let cap = &mut *&raw mut CONSOLE_CAP;
            for &b in bytes {
                if CONSOLE_CAP_LEN < cap.len() {
                    cap[CONSOLE_CAP_LEN] = b;
                    CONSOLE_CAP_LEN += 1;
                }
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        for &b in bytes {
            term::write_char_active(b);
        }
        serial::write(bytes);
    }
    #[cfg(target_arch = "aarch64")]
    {
        crate::drivers::uart::write(bytes); // serial (UART0 on Pi 3/4, debug UART10 on Pi 5)
        if !crate::drivers::bootscreen::active() {
            crate::drivers::fbcon::write(bytes); // HDMI framebuffer console
        }
    }
    // while the boot screen is up, console lines are its live data
    if crate::drivers::bootscreen::active() {
        #[cfg(target_arch = "aarch64")]
        crate::drivers::bootscreen::feed(bytes);
        crate::drivers::bootscreen::tick();
    }
}

// Console capture, for showing a spawned native app's output in a graphics
// window (see `console_write`). Single-threaded use only (begin -> run -> end).
static mut CONSOLE_CAP: [u8; 8192] = [0; 8192];
static mut CONSOLE_CAP_LEN: usize = 0;
static mut CONSOLE_CAPTURING: bool = false;

pub fn console_capture_begin() {
    unsafe {
        CONSOLE_CAPTURING = true;
        CONSOLE_CAP_LEN = 0;
    }
}

pub fn console_capture_end() -> &'static [u8] {
    unsafe {
        CONSOLE_CAPTURING = false;
        &(&*&raw const CONSOLE_CAP)[..CONSOLE_CAP_LEN]
    }
}

/// The embedded demo app: `testbins/hello_app.ling` AOT-compiled with
/// `--platform lingos` to a native ring-3 ELF. Proves the whole pipeline
/// (Cranelift AOT -> ling-user runtime -> ELF loader -> ring 3 -> syscalls)
/// with a *real compiler-produced* program, not a hand-assembled one.
#[cfg(target_arch = "x86_64")]
pub static HELLO_APP_ELF: &[u8] = include_bytes!("../testbins/hello_app.elf");
/// The Pi's hello: an EL0 process (testbins/hello_aarch64.S) that writes a
/// line through SYS_WRITE and exits 42 -- the `run hello` / `proctest` proof
/// that the loader, the user address space, `svc` and the exit path work.
#[cfg(target_arch = "aarch64")]
pub static HELLO_APP_ELF: &[u8] = include_bytes!("../testbins/hello_aarch64.elf");
/// testbins/hello_app.ling built with `ling build --platform lingos-rpi`: the
/// compiler-produced counterpart (Cranelift AOT -> ling-user -> ELF -> EL0),
/// what `run demo` launches on the Pi.
#[cfg(target_arch = "aarch64")]
pub static HELLO_LING_ELF: &[u8] = include_bytes!("../testbins/hello_app_aarch64.elf");

/// A spinning donut (testbins/donut.ling), AOT-compiled to native code and
/// rendered straight to the framebuffer via SYS_FB_MAP -- the graphics
/// counterpart to the text hello app, proving native apps can draw pixels.
#[cfg(target_arch = "x86_64")]
pub static DONUT_APP_ELF: &[u8] = include_bytes!("../testbins/donut.elf");

/// Load an ELF image into a new ring-3 process and run it to completion,
/// returning its exit code. The kernel-side launcher behind the Terminal's
/// `run` command.
pub fn run_app_bytes(elf: &[u8]) -> Result<i32, &'static str> {
    let pid = proc::uproc::spawn(elf)?;
    Ok(proc::uproc::run_to_completion(pid))
}

/// Read an app ELF from lingfs (multi-block, so real ling-user apps that
/// exceed one 4KiB block work) and run it. Returns the exit code.
pub fn run_app_file(path: &str) -> Result<i32, &'static str> {
    static mut APPBUF: [u8; 2 * 1024 * 1024] = [0; 2 * 1024 * 1024];
    let buf = unsafe { &mut *&raw mut APPBUF };
    match fs::lingfs::read_file_all(path, buf) {
        Ok(Some(len)) => run_app_bytes(&buf[..len]),
        Ok(None) | Err(_) => Err("app not found in lingfs"),
    }
}

/// Print `n` as decimal ASCII to the console — same shape as the
/// x86_64-only `timer.rs`'s private `print_decimal`, kept separate since
/// this one needs to work on both architectures.
pub(crate) fn print_decimal(n: u64) {
    if n == 0 {
        console_write(b"0");
        return;
    }
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut v = n;
    while v > 0 {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    console_write(&digits[i..]);
}

/// Print `n` as two lowercase hex digits (zero-padded) -- for MAC address
/// bytes, where the conventional hex notation reads far more recognizably
/// than `print_decimal`'s output (confirmed the hard way: misreading a
/// decimal-formatted MAC as hex cost real debugging time chasing a bug that
/// turned out not to exist).
/// Print `n` as lowercase hex without leading zeros (addresses, register values).
pub(crate) fn print_hex64(n: u64) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    let mut v = n;
    loop {
        i -= 1;
        buf[i] = DIGITS[(v & 0xF) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    console_write(&buf[i..]);
}

fn print_hex_byte(n: u8) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    console_write(&[DIGITS[(n >> 4) as usize], DIGITS[(n & 0xF) as usize]]);
}

fn console_clear() {
    // aarch64: no general "clear screen" concept over a plain UART, so this
    // is a no-op there.
    #[cfg(target_arch = "x86_64")]
    term::clear_active();
}

/// Panic on unreachable kernel path.
pub fn kernel_panic(msg: &str) -> ! {
    crash(b"KERNEL PANIC: ", msg, None)
}

/// The kernel's `#[panic_handler]` body: say what and where on the serial
/// line AND on the screen (a program that owns the screen would otherwise
/// just freeze), stop any audio still looping through its DMA ring, halt.
pub fn panic_report(info: &core::panic::PanicInfo) -> ! {
    let mut msg = alloc::string::String::new();
    let _ = core::fmt::write(&mut msg, format_args!("{}", info.message()));
    let loc = info.location().map(|l| (l.file(), l.line()));
    crash(b"PANIC: ", &msg, loc)
}

fn crash(label: &[u8], msg: &str, loc: Option<(&str, u32)>) -> ! {
    crate::drivers::bootscreen::end();
    #[cfg(target_arch = "aarch64")]
    {
        arch::hdmi_audio::stop();
        // Take the screen back from whatever program had it.
        crate::drivers::fbcon::init();
    }
    console_write(b"\n");
    console_write(label);
    console_write(msg.as_bytes());
    if let Some((file, line)) = loc {
        console_write(b"\n  at ");
        console_write(file.as_bytes());
        console_write(b":");
        let mut b = [0u8; 12];
        let mut n = 0;
        let mut x = line;
        if x == 0 {
            b[0] = b'0';
            n = 1;
        }
        while x > 0 {
            b[n] = b'0' + (x % 10) as u8;
            x /= 10;
            n += 1;
        }
        b[..n].reverse();
        console_write(&b[..n]);
    }
    console_write(b"\nLingOS stopped. Power-cycle to restart.\n");
    loop {
        unsafe {
            cpu::halt();
        }
    }
}

// ─── Extern "C" ABI for the AOT compiler's kernel intrinsics ────────────
// Same symbol names on every architecture, so `.ling` kernel source is
// portable between the x86_64 and aarch64 (Raspberry Pi) targets — only the
// HAL underneath differs.

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_vga_write_str(s: u64) -> u64 {
    // s is a NaN-boxed string, but in kernel mode we pass raw ptr+len
    // For now, treat s as a pointer to a null-terminated string
    if s != 0 {
        let ptr = s as *const u8;
        let mut i = 0;
        loop {
            let c = ptr::read_volatile(ptr.add(i));
            if c == 0 {
                break;
            }
            i += 1;
        }
        console_write(core::slice::from_raw_parts(ptr, i));
    }
    0
}

/// Next input byte from any source — the serial console or the USB keyboard —
/// non-blocking. USB keys arrive already encoded the way a serial terminal sends
/// them (arrows as `ESC [ A..D`), so callers needn't care which one typed it.
#[cfg(target_arch = "aarch64")]
pub(crate) fn poll_input() -> Option<u8> {
    uart::poll_byte().or_else(arch::xhci::kbd_poll_byte)
}

/// Run the first-boot setup wizard, then restore the boot banner and a clean
/// console underneath it (the wizard owns the whole framebuffer while it runs).
#[cfg(target_arch = "aarch64")]
fn run_setup_wizard() {
    crate::drivers::bootscreen::end();
    crate::setup::run();
    rpi_boot_screen();
    crate::drivers::fbcon::init();
}

/// Built-in apps: compiled `.ling` programs linked into this kernel image
/// (`kernel_app` in the project's Ling.toml), launched from the console by name.
pub(crate) type AppEntry = unsafe extern "C" fn() -> u64;
static mut APPS: [Option<(&'static str, AppEntry)>; 48] = [None; 48];

/// Register a built-in app (listed by `apps`, started by typing its name).
pub fn register_app(name: &'static str, entry: AppEntry) {
    unsafe {
        let apps = &mut *(&raw mut APPS);
        if let Some(slot) = apps.iter_mut().find(|s| s.is_none()) {
            *slot = Some((name, entry));
        }
    }
}

/// The first registered built-in app, if this image bundles one.
pub fn first_app() -> Option<(&'static str, AppEntry)> {
    unsafe { (*(&raw const APPS))[0] }
}

/// Desktop (x86 WM) launch: run the app full-screen in isolation; on return the
/// desktop loop simply redraws over it.
#[cfg(target_arch = "x86_64")]
pub fn run_first_app() {
    if let Some((_, entry)) = first_app() {
        lingrt::run_isolated(entry);
    }
}

/// Names of the built-in apps, in registration order.
pub(crate) fn app_names() -> alloc::vec::Vec<&'static str> {
    let apps = unsafe { &*(&raw const APPS) };
    apps.iter().flatten().map(|(n, _)| *n).filter(|n| appfs::has_app(n)).collect()
}

/// Desktop → Console: the text console full-screen until `exit`.
#[cfg(target_arch = "aarch64")]
pub(crate) fn desktop_console(first: &[u8]) {
    crate::drivers::bootscreen::end();
    rpi_boot_screen();
    crate::drivers::fbcon::init();
    console_write(b"LingOS console -- type 'exit' to return to the desktop, 'help' for commands.\n");
    if !first.is_empty() {
        rpi_prompt();
        console_write(first);
        console_write(b"\n");
        rpi_shell_exec(first);
    }
    rpi_console(true);
    crate::drivers::fbcon::suspend();
}

/// Desktop → Settings: the setup screen (users, root password, SSH, language,
/// time), then back to the desktop.
#[cfg(target_arch = "aarch64")]
pub(crate) fn desktop_setup() {
    crate::drivers::bootscreen::end();
    crate::setup::run();
    crate::drivers::fbcon::suspend();
}

/// Boot-time hardware bring-up for the desktop: the Pi 5 USB probe (keyboard +
/// mouse), once. Its log shows on the console before the desktop opens.
#[cfg(target_arch = "aarch64")]
pub(crate) fn desktop_boot() {
    static mut DONE: bool = false;
    unsafe {
        if DONE {
            return;
        }
        DONE = true;
    }
    use crate::drivers::bootscreen;
    console_write(b"LingOS aarch64 (Raspberry Pi) -- starting the desktop\n");
    crate::lingapp::register_builtin_home("ling");
    bootscreen::stage(bootscreen::DRIVERS);
    arch::rp1::usb_probe();
    bootscreen::stage(bootscreen::FILESYSTEM);
    storage_boot();
    crate::setup::mount_data_partition();
    crate::setup::check_password_reset();
    bootscreen::stage(bootscreen::NETWORK);
    net_boot();
    crate::wifi::boot_autojoin();
    // HDMI audio: brought up at boot so LingStationX plays straight away;
    // the console's `hdmiaudio` repeats it verbosely with a test tone.
    bootscreen::stage(bootscreen::AUDIO);
    arch::hdmi_audio::init(false);
    bootscreen::stage(bootscreen::SERVICES);
    // Background services, as the x86 desktop starts them: the chat listener
    // (so messages arrive with the window closed) and, when the setup wizard
    // enabled it, the SSH server.
    crate::drivers::messenger::start();
    // the SSH + SFTP server is on unless switched off in Settings / setup
    // (one source of truth with the Startup tab: startup::ssh_at_boot)
    if crate::startup::ssh_at_boot() {
        crate::drivers::sshd::start();
    }
    bootscreen::finish();
}

/// The wired network: bring the RP1 Ethernet up and ask DHCP for an address
/// when a cable is in; otherwise say so and move on (the console's `dhcp`
/// retries later).
#[cfg(target_arch = "aarch64")]
pub(crate) fn net_boot() {
    if !arch::rp1_eth::ensure_init() {
        return;
    }
    if !arch::rp1_eth::link_up() {
        console_write(b"net: no link -- plug in a cable and run `dhcp`\n");
        return;
    }
    if !crate::drivers::netstack::dhcp_configure() {
        console_write(b"net: DHCP got no lease (run `dhcp` to retry)\n");
    }
}

/// The SD card as storage: bring the card up, find the free space after its
/// partitions, mount lingfs there (formatting only blank space) and give the
/// user a home on it. The image's built-in home stays underneath (vfs merges).
#[cfg(target_arch = "aarch64")]
pub(crate) fn storage_boot() {
    if !arch::sdcard::init() {
        console_write(b"storage: no SD card -- files are read-only from the image\n");
        return;
    }
    if fs::lingfs::is_mounted() {
        console_write(b"storage: lingfs is mounted on the SD card\n");
        return;
    }
    // 64 MiB of room is the least worth formatting.
    let Some(base) = arch::sdcard::free_region_after_partitions(131_072) else { return };
    // a new `lingos_format_storage` token in config.txt is a fresh install:
    // LingOS storage (accounts, keyring, settings) starts empty; the data
    // partition with the home folders is not touched
    if crate::setup::format_requested() && fs::lingfs::format_region(base).is_ok() {
        console_write(b"storage: fresh LingOS storage (requested in config.txt)\n");
        fs::lingfs::set_current_user("ling", "ling");
        fs::users::ensure_home("ling");
        return;
    }
    match fs::lingfs::mount_region(base) {
        Ok(fresh) => {
            console_write(if fresh { b"storage: formatted lingfs after the partitions (sector " } else { b"storage: lingfs mounted (sector " });
            let mut b = [0u8; 24];
            let n = write_decimal(&mut b, base as u64);
            console_write(&b[..n]);
            console_write(b")\n");
            fs::lingfs::set_current_user("ling", "ling");
            fs::users::ensure_home("ling");
        },
        Err(()) => console_write(b"storage: the space after the partitions holds other data -- lingfs not mounted (a new lingos_format_storage token in config.txt formats it)\n"),
    }
}

pub(crate) fn app_named(name: &[u8]) -> Option<AppEntry> {
    let apps = unsafe { &*(&raw const APPS) };
    apps.iter().flatten().find(|(n, _)| n.as_bytes() == name).map(|&(_, e)| e)
}

/// Run a built-in app full-screen until it closes (Ctrl+Q), then give the
/// screen back to the LingOS console.
#[cfg(target_arch = "aarch64")]
fn run_app(name: &[u8], entry: AppEntry) {
    crate::drivers::bootscreen::end_to_console();
    console_write(b"starting ");
    console_write(name);
    console_write(b" (Ctrl+Q returns to LingOS)...\n");
    // Give it its image + home folders so a console-launched app finds its
    // bundled assets (fonts) just like a desktop launch does.
    let name_str = core::str::from_utf8(name).unwrap_or("");
    crate::lingapp::console_app_enter(name_str);
    lingrt::run_isolated(entry);
    crate::lingapp::console_app_leave();
    rpi_boot_screen();
    crate::drivers::fbcon::init();
    console_write(b"back in LingOS -- type 'apps' to list built-in apps.\n");
}

/// Tell the user which built-in apps this image has and how to start one. LingOS
/// boots to its console; apps run only when asked for (`lingstation`, ...).
#[cfg(target_arch = "aarch64")]
fn announce_apps() {
    let apps = unsafe { &*(&raw const APPS) };
    for (name, _) in apps.iter().flatten() {
        console_write(b"
");
        console_write(name.as_bytes());
        console_write(b" is installed -- type '");
        console_write(name.as_bytes());
        console_write(b"' and press Enter to start it (Ctrl+Q returns here).
");
    }
}

/// aarch64/Raspberry Pi idle loop with a live uptime clock painted on the boot
/// banner. The minimal Pi kernel calls this instead of a bare `wfi`, so there's
/// visible proof the system is actually running — important on Pi 5, which has
/// no serial console and, until the GIC-400 is wired, no timer interrupts. It
/// polls the ARM generic timer (`CNTPCT_EL0`, a CPU register that works on every
/// Pi) rather than relying on an IRQ tick. Never returns.
#[cfg(target_arch = "aarch64")]
#[no_mangle]
pub extern "C" fn ling_kernel_rpi_idle() -> u64 {
    crate::drivers::bootscreen::end_to_console();
    console_write(b"LingOS aarch64 (Raspberry Pi)\nbasic kernel booted.\n\n");
    // Auto-run the USB probe once at boot. Without a serial adapter the only
    // way to see its output (and the only way to drive it at all, since typing
    // needs USB) is on the HDMI console, so print it here rather than only
    // behind the `usb` command. On a Pi 5 this reports the xHCI/DWC3 controller
    // identity; on other boards it's a one-line note.
    arch::rp1::usb_probe();
    // A USB keyboard means a person is at the machine: go straight to the
    // first-boot setup screen, then drop to the console when it's done.
    if arch::xhci::keyboard_ready() {
        run_setup_wizard();
    }
    announce_apps();
    console_write(b"\nconsole ready (USB keyboard or serial) -- type 'help'.\n");
    rpi_console(false);
    0
}

/// Color the characters that follow on the Pi's HDMI console (an
/// `fbcon::PALETTE` index: 0 plain, 1..=7 ROYGBIV, 8 dim, 9 ok, 10 err,
/// 11 white). Serial stays plain text -- the QEMU harness greps it.
#[cfg(target_arch = "aarch64")]
pub(crate) fn console_color(idx: u8) {
    crate::drivers::fbcon::set_color(idx);
}

/// The Pi console's zsh-style prompt: `user@host /cwd (miao:soul +) $ ` --
/// color-coded on the HDMI console (green user, blue host, red path; when
/// the cwd holds a .miao shrine, its living soul the way zsh's git prompt
/// shows the branch, with a yellow + while offerings sit on the altar).
#[cfg(target_arch = "aarch64")]
fn rpi_prompt() {
    let seg = |idx: u8, s: &[u8]| {
        console_color(idx);
        console_write(s);
    };
    seg(9, fs::lingfs::current_user().as_bytes());
    seg(8, b"@");
    seg(5, crate::setup::hostname().as_bytes());
    let cwd = fs::lingfs::cwd();
    seg(1, b" /");
    seg(1, cwd.as_bytes());
    // Read the shrine through vfs, not raw lingfs: with the SD data partition
    // mounted, home folders live on media/card, so a raw lingfs read would
    // miss the shrine and drop the segment.
    let soul_path = if cwd.is_empty() { alloc::string::String::from(".miao/SOUL") } else { alloc::format!("{cwd}/.miao/SOUL") };
    if let Some(bytes) = crate::vfs::read(&soul_path) {
        let soul = alloc::string::String::from(core::str::from_utf8(&bytes).unwrap_or("").split_whitespace().nth(1).unwrap_or("main"));
        seg(8, b" (");
        seg(7, b"miao:");
        seg(5, soul.as_bytes());
        let altar_path = if cwd.is_empty() { alloc::string::String::from(".miao/altar") } else { alloc::format!("{cwd}/.miao/altar") };
        if crate::vfs::read(&altar_path).is_some_and(|a| !a.is_empty()) {
            seg(3, b" +");
        }
        seg(8, b")");
    }
    seg(8, b" $ ");
    console_color(0);
}

/// The Pi's interactive line console (serial + USB keyboard, echoed to HDMI).
/// `nested`: opened from the desktop — `exit` returns to it.
#[cfg(target_arch = "aarch64")]
fn rpi_console(nested: bool) {
    use crate::drivers::{font8x8, framebuffer};
    rpi_prompt();
    const BAR: u32 = 0x6C_3A_FF;
    let mut last = u64::MAX;
    let mut line = [0u8; 128];
    let mut len = 0usize;
    loop {
        // Interactive input: drain the UART, echo + line-edit, run on Enter.
        // console_write fans out to both serial and the HDMI console, so typing
        // shows up on both.
        while let Some(c) = poll_input() {
            match c {
                b'\r' | b'\n' => {
                    console_write(b"\n");
                    if nested && matches!(&line[..len], b"exit" | b"desktop") {
                        return;
                    }
                    rpi_shell_exec(&line[..len]);
                    len = 0;
                    rpi_prompt();
                },
                0x08 | 0x7F => {
                    if len > 0 {
                        len -= 1;
                        console_write(b"\x08 \x08"); // erase last char (serial + fbcon)
                    }
                },
                0x20..=0x7E => {
                    if len < line.len() {
                        line[len] = c;
                        len += 1;
                        console_write(&[c]); // echo
                    }
                },
                _ => {},
            }
        }

        // Live uptime clock on the banner (once a second).
        let secs = arch::timer::now_ms() / 1000;
        if secs != last {
            last = secs;
            if framebuffer::available() {
                let mut buf = [0u8; 28];
                let mut n = 0;
                append_bytes(&mut buf, &mut n, b"uptime: ");
                n += write_decimal(&mut buf[n..], secs);
                buf[n] = b's';
                n += 1;
                let tw = n as u32 * 8;
                let x = framebuffer::width().saturating_sub(tw + 20);
                framebuffer::fill_rect(x.saturating_sub(4), 8, tw + 12, 24, BAR);
                font8x8::draw_str(x, 12, &buf[..n], 0xFF_FF_FF, BAR);
            }
        }
        arch::timer::delay_us(3_000); // ~3ms: responsive to typing
    }
}

/// Minimal line-oriented shell for the Raspberry Pi serial console. Output goes
/// through `console_write` (serial + HDMI). Grows as the Pi gains features.
#[cfg(target_arch = "aarch64")]
pub(crate) fn rpi_shell_exec(line: &[u8]) {
    // Trim ASCII whitespace (incl. a trailing CR).
    let mut s = line;
    while let [b' ' | b'\t' | b'\r', rest @ ..] = s {
        s = rest;
    }
    while let [rest @ .., b' ' | b'\t' | b'\r'] = s {
        s = rest;
    }
    if s.is_empty() {
        return;
    }
    if s == b"help" {
        console_write(b"commands: help, apps, <app name>, setup, uptime, date, hostname, board, usb, ssh-serve [on|off|port <n>], keyring [path], run [hello|<file.elf>], ps, wifi [scan|join <ssid> <psk>|leave|status], net, dhcp, curl <url>, lingfu install <name>, sd [format], cd <dir>, pwd, ls [path], cat <file>, cp/mv <src> <dst>, rm <path>, miao <rite...>, motd [show|set <file>|clear], 2fa [setup|confirm <code>|off <code>|status], mkdir <path>, media, hdmiaudio [0|1], ling run <file> [args] | eval <src> | demo | list, echo <text>, reboot, poweroff\n");
    } else if s == b"cd" || s.starts_with(b"cd ") {
        // the working directory colors the prompt (and roots ls/cat/miao)
        let arg = core::str::from_utf8(&s[2.min(s.len())..]).unwrap_or("").trim();
        if !fs::lingfs::set_cwd(arg) {
            console_write(b"cd: no such directory\n");
        }
    } else if s == b"pwd" {
        console_write(b"/");
        console_write(fs::lingfs::cwd().as_bytes());
        console_write(b"\n");
    } else if s == b"ssh-serve" || s.starts_with(b"ssh-serve ") {
        // the SSH + SFTP server: on/off now AND at boot (startup.rs persists
        // it; works with a static IP or DHCP, whichever the system uses)
        let arg = core::str::from_utf8(&s[9.min(s.len())..]).unwrap_or("").trim();
        let sshp = crate::drivers::sshd::port();
        match arg {
            "on" | "start" | "enable" => {
                crate::startup::set("ssh", true);
                let ip = crate::drivers::netstack::self_ip();
                console_write(alloc::format!("ssh-serve: ON -- SSH + SFTP at {}.{}.{}.{}:{} (persisted: starts at boot)\n", ip[0], ip[1], ip[2], ip[3], sshp).as_bytes());
            },
            "off" | "stop" | "disable" => {
                crate::startup::set("ssh", false);
                console_write(b"ssh-serve: OFF -- the listener is closed and it stays off at boot\n");
            },
            a if a.starts_with("port") => {
                match a[4..].trim().parse::<u16>() {
                    Ok(p) if p != 0 => {
                        let saved = crate::drivers::sshd::set_port(p);
                        console_write(alloc::format!("ssh-serve: port {}{}\n", p, if saved { "" } else { " (could not be saved: the setting is lost at reboot)" }).as_bytes());
                    },
                    _ => console_write(alloc::format!("ssh-serve: port {} (change it with: ssh-serve port <1-65535>)\n", sshp).as_bytes()),
                }
            },
            _ => {
                if crate::drivers::sshd::enabled() {
                    let ip = crate::drivers::netstack::self_ip();
                    console_write(alloc::format!("ssh-serve: running at {}.{}.{}.{}:{} (SSH + SFTP)\n", ip[0], ip[1], ip[2], ip[3], sshp).as_bytes());
                } else {
                    console_write(b"ssh-serve: off\n");
                }
                console_write(if crate::startup::ssh_at_boot() { b"  starts at boot (ssh-serve off to stop)\n".as_slice() } else { b"  not started at boot (ssh-serve on to start)\n".as_slice() });
            },
        }
    } else if s == b"wifi-intel" || s.starts_with(b"wifi-intel ") {
        #[cfg(target_arch = "x86_64")]
        console_write(crate::drivers::iwlwifi::command(core::str::from_utf8(&s[10..]).unwrap_or("")).as_bytes());
        #[cfg(not(target_arch = "x86_64"))]
        console_write(b"wifi-intel: x86-64 only (the Pi's radio is `wifi`)\n");
    } else if s == b"nvme" {
        #[cfg(target_arch = "x86_64")]
        console_write(crate::drivers::nvme::command("").as_bytes());
        #[cfg(not(target_arch = "x86_64"))]
        console_write(b"nvme: x86-64 only\n");
    } else if s == b"gpu" || s.starts_with(b"gpu ") {
        #[cfg(target_arch = "x86_64")]
        console_write(crate::drivers::nvgpu::command(core::str::from_utf8(&s[3..]).unwrap_or("")).as_bytes());
        #[cfg(not(target_arch = "x86_64"))]
        console_write(b"gpu: the Pi's VideoCore is driven through the firmware mailbox
");
    } else if s == b"cpu" || s.starts_with(b"cpu ") {
        #[cfg(target_arch = "x86_64")]
        console_write(crate::arch::cpudrv::command(core::str::from_utf8(&s[3.min(s.len())..]).unwrap_or("")).as_bytes());
    } else if s == b"bench3d" || s.starts_with(b"bench3d ") {
        // the multi-core 3-D rasterizer benchmark
        console_write(crate::drivers::g3d::bench(core::str::from_utf8(&s[7.min(s.len())..]).unwrap_or("")).as_bytes());
    } else if s == b"cores" || s.starts_with(b"cores ") {
        // the worker cores: cores [N]
        let out = crate::par::command(core::str::from_utf8(&s[5.min(s.len())..]).unwrap_or(""));
        console_write(out.as_bytes());
    } else if s == b"prof" || s.starts_with(b"prof ") {
        // the opt-in frame profiler: prof [frames] | show | stop
        let out = crate::prof::command(core::str::from_utf8(&s[4.min(s.len())..]).unwrap_or(""));
        console_write(out.as_bytes());
    } else if s == b"motd" || s.starts_with(b"motd ") {
        // the SSH login message: motd [show | set <file> | clear]
        let arg = core::str::from_utf8(&s[4.min(s.len())..]).unwrap_or("").trim();
        let out = motd::run(arg, &|f| match f.strip_prefix('/') {
            Some(abs) => vfs::norm(abs),
            None => vfs::join(fs::lingfs::cwd(), f),
        });
        console_write(out.as_bytes());
    } else if s == b"miao" || s.starts_with(b"miao ") {
        // the temple of versions: route to the installed ling-miao package.
        // --cwd hands it the shell's working directory (lingfs-root absolute)
        // so the rites run where the user stands.
        if crate::lingc::locate("pkg-ling-miao").is_none() {
            console_write(b"miao: the temple is not installed -- lingfu install ling-miao\n");
        } else {
            let arg = core::str::from_utf8(&s[4.min(s.len())..]).unwrap_or("").trim();
            let mut cmd = alloc::format!("ling run pkg-ling-miao --cwd /{}", fs::lingfs::cwd());
            if !arg.is_empty() {
                cmd.push(' ');
                cmd.push_str(arg);
            }
            rpi_shell_exec(cmd.as_bytes());
        }
    } else if s == b"date" {
        let t = crate::lingapp::wall_time();
        if t == 0 {
            console_write(b"date: this board has no real-time clock (uptime only)\n");
        } else {
            console_write(crate::lingapp::format_utc(t).as_bytes());
            console_write(b" UTC\n");
        }
    } else if s == b"hostname" {
        console_write(crate::setup::hostname().as_bytes());
        console_write(b"\n");
    } else if s == b"keyring" || s.starts_with(b"keyring ") {
        // the session's keyring, and whether a stored file is sealed under it
        console_write(b"keyring: ");
        console_write(crate::keyring::status().as_bytes());
        console_write(b"
");
        let arg = core::str::from_utf8(&s[7.min(s.len())..]).unwrap_or("").trim();
        if !arg.is_empty() {
            let r = crate::vfs::resolve(arg);
            let mut raw = alloc::vec![0u8; 64 * 1024];
            match fs::lingfs::read_file_all(&r, &mut raw) {
                Ok(Some(n)) => {
                    console_write(arg.as_bytes());
                    console_write(if crate::keyring::is_sealed(&raw[..n]) { b": sealed (LPRV1, " } else { b": plain (" });
                    print_decimal(n as u64);
                    console_write(b" bytes on disk)
");
                },
                _ => console_write(b"no such file
"),
            }
        }
    } else if s == b"sshd" {
        crate::drivers::sshd::start();
    } else if s == b"run" || s.starts_with(b"run ") || s == b"proctest" {
        // a native EL0 process: the built-in hello, or an ELF file on the SD card
        let arg = if s == b"proctest" { "" } else { core::str::from_utf8(&s[3.min(s.len())..]).unwrap_or("").trim() };
        console_write(b"launching native app (EL0)...\n");
        let result = if arg.is_empty() || arg == "hello" {
            run_app_bytes(HELLO_APP_ELF)
        } else if arg == "demo" {
            run_app_bytes(HELLO_LING_ELF)
        } else {
            run_app_file(arg)
        };
        match result {
            Ok(code) => {
                console_write(b"exit code ");
                print_decimal(code as i64 as u64 & 0xFFFF_FFFF);
                console_write(b"\n");
            },
            Err(e) => {
                console_write(b"run: ");
                console_write(e.as_bytes());
                console_write(b"\n");
            },
        }
    } else if s == b"ps" {
        // kernel tasks (the cooperative scheduler) and EL0 processes
        for i in 0..sched::MAX_TASKS {
            let st = match sched::task_state(i) {
                Some(sched::TaskStateInfo::Running) => "running",
                Some(sched::TaskStateInfo::Ready) => "ready",
                Some(sched::TaskStateInfo::Exited) => "exited",
                _ => continue,
            };
            console_write(b"task ");
            print_decimal(i as u64);
            console_write(b": ");
            console_write(st.as_bytes());
            console_write(if i == 0 { b" (desktop)\n" } else { b"\n" });
        }
        let mut procs = [(0usize, 0u8, 0i32); proc::uproc::MAX_PROCESSES];
        let n = proc::uproc::snapshot(&mut procs);
        for &(pid, tag, code) in procs.iter().take(n) {
            console_write(b"pid ");
            print_decimal(pid as u64);
            console_write(b": ");
            console_write(&[tag]);
            if tag == b'Z' {
                console_write(b" exit ");
                print_decimal(code as i64 as u64 & 0xFFFF_FFFF);
            }
            console_write(b"\n");
        }
    } else if s == b"reboot" {
        arch::power::reboot();
    } else if s == b"poweroff" || s == b"halt" || s == b"shutdown" {
        arch::power::poweroff();
    } else if s == b"apps" {
        let apps = unsafe { &*(&raw const APPS) };
        console_write(b"built-in apps:");
        for (n, _) in apps.iter().flatten() {
            console_write(b" ");
            console_write(n.as_bytes());
        }
        console_write(b"\n");
    } else if let Some(entry) = app_named(s) {
        run_app(s, entry);
    } else if s == b"setup" {
        run_setup_wizard();
    } else if s == b"usb" {
        arch::rp1::usb_probe();
    } else if s == b"p2ptest" {
        console_write(crate::lwp::selftest::run().as_bytes());
    } else if s == b"fsstat" || s == b"compact" || s.starts_with(b"fsstress ") {
        // lingfs on the card: room left, a forced compaction, or a rewrite loop
        if s == b"compact" {
            let _g = fs::lingfs::FsGuard::new();
            let r = fs::lingfs::compact(fs::lingfs::root(), true);
            console_write(if r == Ok(true) { b"compact: done
" } else { b"compact: nothing done
" });
        }
        if let Some(n) = s.strip_prefix(b"fsstress ").and_then(|r| core::str::from_utf8(r).ok()).and_then(|r| r.trim().parse::<usize>().ok()) {
            let mut failed = 0usize;
            for i in 0..n {
                let text = alloc::format!("stress write {i}");
                if fs::lingfs::write_file_any("fsstress", text.as_bytes()).is_err() {
                    failed += 1;
                }
            }
            console_write(alloc::format!("fsstress: {n} writes, {failed} failed
").as_bytes());
        }
        console_write(
            alloc::format!(
                "lingfs: slot at sector {}, {} commits left, {} object slots free
",
                fs::lingfs::objects::base_lba(),
                fs::lingfs::commits_left(),
                fs::lingfs::free_objects()
            )
            .as_bytes(),
        );
    } else if s == b"gc" || s.starts_with(b"gc ") {
        if let Some(mib) = s.strip_prefix(b"gc ").and_then(|r| core::str::from_utf8(r).ok()).and_then(|r| r.trim().parse::<usize>().ok()) {
            crate::lingrt::gc_set_trigger(mib << 20);
        }
        crate::lingrt::gc_collect();
        console_write(crate::lingrt::gc_stats().as_bytes());
        console_write(b"\n");
    } else if s == b"trace" {
        unsafe { crate::lingrt::TRACE = !crate::lingrt::TRACE };
        console_write(if unsafe { crate::lingrt::TRACE } { b"trace: on (first call of every builtin is printed)
" } else { b"trace: off
" });
    } else if s == b"wifi" || s.starts_with(b"wifi ") {
        crate::wifi::console(&s[4.min(s.len())..]);
    } else if s == b"net" {
        arch::rp1_eth::debug_dump();
        let ip = crate::drivers::netstack::self_ip();
        let gw = crate::drivers::netstack::gateway_ip();
        let mut b = [0u8; 64];
        let mut n = 0;
        for (label, a) in [(&b"net: ip "[..], ip), (&b"  gateway "[..], gw)] {
            append_bytes(&mut b, &mut n, label);
            for (k, o) in a.iter().enumerate() {
                n += write_decimal(&mut b[n..], *o as u64);
                if k < 3 {
                    append_bytes(&mut b, &mut n, b".");
                }
            }
        }
        append_bytes(&mut b, &mut n, b"\n");
        console_write(&b[..n]);
    } else if s == b"dhcp" {
        // the joined Wi-Fi network or the wire, whichever is up
        if !arch::netdev::ensure_init() {
            console_write(b"net: no network -- join Wi-Fi or plug in a cable\n");
        } else if crate::drivers::netstack::static_config().is_some() {
            crate::drivers::netstack::configure();
            console_write(b"net: a static address is set (Settings > Network) -- DHCP stays off\n");
        } else if !crate::drivers::netstack::dhcp_configure() {
            console_write(b"net: DHCP got no lease\n");
        }
    } else if let Some(rest) = s.strip_prefix(b"curl ") {
        let url = core::str::from_utf8(rest).unwrap_or("").trim();
        let (status, body) = crate::netapi::http_get(url);
        let mut b = [0u8; 24];
        let n = write_decimal(&mut b, status as u64);
        console_write(b"HTTP ");
        console_write(&b[..n]);
        console_write(b"\n");
        console_write(&body.as_bytes()[..body.len().min(2000)]);
        console_write(b"\n");
    } else if s == b"2fa" || s.starts_with(b"2fa ") {
        console_2fa(core::str::from_utf8(&s[3..]).unwrap_or("").trim());
    } else if s == b"lingfu" || s.starts_with(b"lingfu ") {
        let arg = core::str::from_utf8(&s[6.min(s.len())..]).unwrap_or("").trim();
        let (sub, name) = match arg.find(' ') {
            Some(i) => (&arg[..i], arg[i + 1..].trim()),
            None => (arg, ""),
        };
        match sub {
            "install" | "sync" if name == "--all" => {
                if !fs::lingfs::is_mounted() {
                    console_write(b"lingfu: storage first -- `sd format` puts lingfs on the card\n");
                } else {
                    if sub == "sync" {
                        crate::drivers::lingfu::sync_and_upgrade();
                    }
                    crate::drivers::lingfu::install_all();
                }
            },
            "upgrade" | "update" => {
                if !fs::lingfs::is_mounted() {
                    console_write(b"lingfu: storage first -- `sd format` puts lingfs on the card\n");
                } else {
                    crate::drivers::lingfu::upgrade_all();
                }
            },
            "verify" if !name.is_empty() => {
                crate::drivers::lingfu::verify(name);
            },
            "install" if !name.is_empty() => {
                if !fs::lingfs::is_mounted() {
                    console_write(b"lingfu: storage first -- `sd format` puts lingfs on the card\n");
                } else if crate::drivers::lingfu::install(name) {
                    console_write(b"lingfu: installed; run it with `ling run pkg-");
                    console_write(name.as_bytes());
                    console_write(b"`\n");
                }
            },
            "sync" => {
                crate::drivers::lingfu::sync_and_upgrade();
            },
            "list" | "search" => {
                crate::drivers::lingfu::list(name);
            },
            _ => console_write(b"lingfu install <name>|--all | lingfu list [query] | lingfu sync [--all] (catalog + upgrade installed) | lingfu upgrade\n"),
        }
    } else if let Some(rest) = s.strip_prefix(b"cp ").or_else(|| s.strip_prefix(b"mv ")) {
        let is_cp = s.starts_with(b"cp ");
        let args = core::str::from_utf8(rest).unwrap_or("");
        let mut it = args.split_whitespace();
        match (it.next(), it.next()) {
            (Some(a), Some(b)) => {
                let dst = crate::vfs::target_for(a, b);
                let ok = if is_cp { crate::vfs::copy(a, &dst) } else { crate::vfs::rename(a, &dst) };
                console_write(if ok { b"-> " } else { b"failed: " });
                console_write(dst.as_bytes());
                console_write(b"\n");
            },
            _ => console_write(if is_cp { b"usage: cp <src> <dst>\n" } else { b"usage: mv <src> <dst>\n" }),
        }
    } else if let Some(rest) = s.strip_prefix(b"rm ") {
        let p = core::str::from_utf8(rest).unwrap_or("").trim();
        console_write(if crate::vfs::delete(p) { b"deleted\n" } else { b"rm: not deleted (missing, a non-empty folder, or read-only storage)\n" });
    } else if let Some(rest) = s.strip_prefix(b"mkdir ") {
        let p = core::str::from_utf8(rest).unwrap_or("").trim();
        console_write(if crate::vfs::mkdir(p) { b"created\n" } else { b"mkdir: failed\n" });
    } else if s == b"media" {
        // the card's data partition (media/card) is listed with the other volumes
        crate::setup::mount_data_partition();
        crate::drivers::usbmsd::status();
    } else if s == b"sd" {
        storage_boot();
    } else if s == b"sd format" {
        // The space after the partitions held something: format it anyway.
        if arch::sdcard::init() {
            match arch::sdcard::free_region_after_partitions(131_072).map(fs::lingfs::format_region) {
                Some(Ok(())) => {
                    console_write(b"storage: lingfs formatted after the partitions\n");
                    fs::lingfs::set_current_user("ling", "ling");
                    fs::users::ensure_home("ling");
                },
                _ => console_write(b"storage: format failed\n"),
            }
        }
    } else if s == b"ls" || s.starts_with(b"ls ") {
        let p = core::str::from_utf8(&s[2.min(s.len())..]).unwrap_or("").trim();
        let p = if p.is_empty() { crate::vfs::home() } else { alloc::string::String::from(p) };
        let items = crate::vfs::list(&p);
        if items.is_empty() {
            console_write(b"(empty or no such folder)\n");
        }
        for (name, is_dir, size) in items {
            console_write(name.as_bytes());
            if is_dir {
                console_write(b"/");
            } else {
                console_write(b"  ");
                let mut b = [0u8; 24];
                let n = write_decimal(&mut b, size as u64);
                console_write(&b[..n]);
            }
            console_write(b"\n");
        }
    } else if let Some(rest) = s.strip_prefix(b"cat ") {
        match crate::vfs::read(core::str::from_utf8(rest).unwrap_or("").trim()) {
            Some(bytes) => {
                console_write(&bytes[..bytes.len().min(4096)]);
                console_write(b"\n");
            },
            None => console_write(b"cat: no such file\n"),
        }
    } else if s == b"hdmiaudio" {
        arch::hdmi_audio::test();
    } else if s == b"hdmiaudio 0" || s == b"hdmiaudio 1" {
        arch::hdmi_audio::test_port((s[s.len() - 1] - b'0') as usize);
    } else if s == b"llm" || s.starts_with(b"llm ") || s == b"ask" || s.starts_with(b"ask ") {
        // the language model (drivers::llm): a .gguf on the SD card / a USB stick
        crate::drivers::llm::console_command(core::str::from_utf8(s).unwrap_or(""));
    } else if s == b"ling" || s.starts_with(b"ling ") {
        ling_command(core::str::from_utf8(&s[4.min(s.len())..]).unwrap_or("").trim());
    } else if s == b"uptime" {
        let secs = arch::timer::now_ms() / 1000;
        let mut b = [0u8; 80];
        let mut n = 0;
        append_bytes(&mut b, &mut n, b"uptime: ");
        n += write_decimal(&mut b[n..], secs);
        append_bytes(&mut b, &mut n, b"s, ");
        n += write_decimal(&mut b[n..], arch::vectors::ticks());
        append_bytes(&mut b, &mut n, b" timer ticks, ");
        n += write_decimal(&mut b[n..], arch::vectors::irq_entries());
        append_bytes(&mut b, &mut n, b" IRQs\n");
        console_write(&b[..n]);
    } else if s == b"board" {
        let name = match arch::mmio::board() {
            arch::mmio::RpiBoard::Pi3 => &b"Raspberry Pi 3 (BCM2837, Cortex-A53)\n"[..],
            arch::mmio::RpiBoard::Pi4 => &b"Raspberry Pi 4 (BCM2711, Cortex-A72)\n"[..],
            arch::mmio::RpiBoard::Pi5 => &b"Raspberry Pi 5 (BCM2712, Cortex-A76)\n"[..],
            arch::mmio::RpiBoard::Unknown => &b"Raspberry Pi (unrecognized SoC)\n"[..],
        };
        console_write(name);
    } else if let Some(rest) = s.strip_prefix(b"echo ") {
        console_write(rest);
        console_write(b"\n");
    } else {
        console_write(b"unknown command: ");
        console_write(s);
        console_write(b"\n");
    }
}

/// Console `ling ...`: the in-kernel Ling compiler + interpreter (`lingc`).
#[cfg(target_arch = "aarch64")]
fn ling_command(arg: &str) {
    let (sub, rest) = match arg.find(' ') {
        Some(i) => (&arg[..i], arg[i + 1..].trim()),
        None => (arg, ""),
    };
    let report = |r: Result<(), alloc::string::String>| {
        if let Err(e) = r {
            console_write(e.as_bytes());
            console_write(b"\n");
        }
    };
    match sub {
        "" | "help" => console_write(
            b"ling run <file.ling> [args]   run a program (`ling list` shows the built-in ones)\n\
              ling eval <source>            run one line of Ling\n\
              ling demo                     a built-in test program\n\
              ling list                     the .ling files in this image\n",
        ),
        "eval" => report(lingc::run_source(rest)),
        "demo" => report(lingc::run_source(lingc::DEMO)),
        "list" => appfs::each_file(|p| {
            if p.ends_with(".ling") {
                console_write(p.as_bytes());
                console_write(b"\n");
            }
        }),
        "run" => {
            let mut words = rest.split(' ').filter(|w| !w.is_empty());
            let Some(path) = words.next() else {
                console_write(b"usage: ling run <file.ling> [args]\n");
                return;
            };
            let args: alloc::vec::Vec<&str> = words.collect();
            report(lingc::run_file(path, &args));
        },
        _ => console_write(b"ling: unknown subcommand (ling help)\n"),
    }
}

/// Write `v` as decimal digits into `buf`, returning how many bytes were used.
#[cfg(target_arch = "aarch64")]
fn write_decimal(buf: &mut [u8], mut v: u64) -> usize {
    if buf.is_empty() {
        return 0;
    }
    if v == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 20];
    let mut i = 0;
    while v > 0 {
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        i += 1;
    }
    let n = i.min(buf.len());
    for j in 0..n {
        buf[j] = tmp[i - 1 - j];
    }
    n
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_vga_write_char(c: u64) -> u64 {
    console_write(&[c as u8]);
    0
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_vga_clear() -> u64 {
    console_clear();
    0
}

/// Set the console's current foreground/background color (0..15, standard
/// VGA palette order — see `vga::Color`). No-op on aarch64: a plain UART has
/// no color concept (that's the connecting terminal emulator's job).
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_vga_set_color(fg: u64, bg: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    term::set_color_active(vga::color_byte(fg as u8, bg as u8));
    #[cfg(target_arch = "aarch64")]
    let _ = (fg, bg);
    0
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_halt() -> u64 {
    loop {
        cpu::halt();
    }
}

/// Reboot the machine (8042 pulse -> triple-fault fallback). Never
/// returns. See `arch::power`'s doc for the VM-vs-real-hardware scope.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_reboot() -> u64 {
    arch::power::reboot();
}

/// Power off (VM ACPI-shutdown ports). Never returns on a VM; halts if no
/// port took.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_poweroff() -> u64 {
    arch::power::poweroff();
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_cli() -> u64 {
    cpu::cli();
    0
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sti() -> u64 {
    cpu::sti();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_inb(port: u64) -> u64 {
    io::inb(port as u16) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_outb(port: u64, val: u64) -> u64 {
    io::outb(port as u16, val as u8);
    0
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_serial_write(ptr: u64, len: u64) -> u64 {
    let slice = core::slice::from_raw_parts(ptr as *const u8, len as usize);
    console_write(slice);
    0
}

/// Spawn `entry` (a function pointer already linked into this same kernel
/// image — see `sched`'s module doc) as a new cooperative task. Returns its
/// slot index, or `u64::MAX` if every slot is taken.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_spawn(entry: u64) -> u64 {
    sched::spawn(entry)
}

/// Voluntarily give up the CPU to the next `Ready` task, if any. The 100Hz
/// timer heartbeat isn't wired to preemption, so nothing else ever runs
/// unless something calls this (or `ling_kernel_exit`) — see `sched`'s
/// module doc.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_yield() -> u64 {
    sched::yield_now();
    0
}

/// End the calling task and hand off to whatever's `Ready` next. Never
/// returns.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_exit() -> u64 {
    sched::exit()
}

/// The calling task's own slot index.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_getpid() -> u64 {
    sched::getpid()
}

/// Milliseconds since boot (calibrated TSC, see `arch::timer`) -- for `.ling`
/// code that needs to time something (an animation, a timeout) without any
/// mutable-state workaround, since it can read a fresh value each call.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_uptime_ms() -> u64 {
    timer::now_ms()
}

/// Seconds since the Unix epoch, per the CMOS RTC (see `arch::rtc`'s doc for
/// what "UTC" means here in practice). The one source of real wall-clock
/// time anywhere in this kernel -- everything else is boot-relative only.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_unix_ts() -> u64 {
    arch::rtc::unix_timestamp().max(0) as u64
}

/// Individual UTC calendar fields from the CMOS RTC, for callers that want
/// to render a date/time rather than just diff two timestamps.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_year() -> u64 {
    arch::rtc::read().year as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_month() -> u64 {
    arch::rtc::read().month as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_day() -> u64 {
    arch::rtc::read().day as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_hour() -> u64 {
    arch::rtc::read().hour as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_minute() -> u64 {
    arch::rtc::read().minute as u64
}

/// Locale/timezone table — see `drivers::locale`'s module doc for what's
/// real (Earth UTC offsets, the Moon's actual synodic-month day cycle) and
/// what's disclosed as symbolic (the invented celestial locales' offsets).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_count() -> u64 {
    locale::count() as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_id(i: u64) -> u64 {
    let s = locale::get(i as usize).map(|l| l.id).unwrap_or("");
    strings::ling_str_new(s.as_ptr(), s.len())
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_native_name(i: u64) -> u64 {
    let s = locale::get(i as usize).map(|l| l.native_name).unwrap_or("");
    strings::ling_str_new(s.as_ptr(), s.len())
}

/// Translate a UI string to the current locale (echoes the input if there's no
/// translation). Lets `.ling` screens -- the installer, greeter -- follow the
/// chosen language. Draw the result with `ling_kernel_fb_draw_utf8_str` (+
/// `ling_kernel_render_daemon`) since translations may be CJK/Thai/daemon.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_tr(key: u64) -> u64 {
    let s = arg_str(key);
    match locale::tr_lookup(s) {
        Some(t) => strings::ling_str_new(t.as_ptr(), t.len()),
        None => strings::ling_str_new(s.as_ptr(), s.len()),
    }
}

/// Whether the current locale's UI text should be painted through the Daemon
/// reskin (Ling Country) -- pass as the `daemon` arg to fb_draw_utf8_str.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_render_daemon() -> u64 {
    locale::render_daemon() as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_latin_name(i: u64) -> u64 {
    let s = locale::get(i as usize).map(|l| l.latin_name).unwrap_or("");
    strings::ling_str_new(s.as_ptr(), s.len())
}
/// Signed minutes offset from UTC, bit-cast into a `u64` ((`as i64 as u64`) --
/// `.ling` has no signed-integer FFI type, so callers that need the sign
/// back must reinterpret the low 32 bits as `i32` themselves (offsets here
/// never exceed +-2048 minutes, well within range).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_utc_offset_min(i: u64) -> u64 {
    locale::get(i as usize).map(|l| l.utc_offset_min).unwrap_or(0) as i64 as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_is_celestial(i: u64) -> u64 {
    match locale::get(i as usize).map(|l| l.kind) {
        Some(locale::Kind::Celestial) => 1,
        _ => 0,
    }
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_uses_daemon(i: u64) -> u64 {
    locale::get(i as usize).map(|l| l.uses_daemon_script).unwrap_or(false) as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_flag_id(i: u64) -> u64 {
    locale::get(i as usize).map(|l| l.flag_id as u64).unwrap_or(u64::MAX)
}
/// Permille (0..1000) through the Moon's real day/night cycle right now --
/// see `drivers::locale::moon_day_progress_permille`'s doc for the actual
/// astronomy behind this number.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_moon_day_progress() -> u64 {
    locale::moon_day_progress_permille() as u64
}

/// The user's picked locale index, or `locale::count()` (one past the last
/// valid index — small and exact, unlike `u64::MAX`, which `.ling`'s
/// number type can't represent losslessly) if none yet. See
/// `drivers::locale::select`'s doc for why this is kernel-side state.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_selected() -> u64 {
    locale::selected().unwrap_or(locale::count()) as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_index_of_id(id: u64) -> u64 {
    locale::index_of_id(arg_str(id)) as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_select(i: u64) -> u64 {
    locale::select(i as usize);
    0
}
/// See `drivers::locale::reset`'s doc -- lets a multi-step wizard reuse the
/// same picker screen for two independent choices (language, then locale/
/// timezone) over the same table.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_reset() -> u64 {
    locale::reset();
    0
}

/// Restore the installer-persisted locale (`/locale`) so the greeter + desktop
/// use the language chosen at install. Returns 1 if a saved locale was found
/// and applied, 0 otherwise (caller then falls back to the default).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_restore() -> u64 {
    crate::drivers::bootscreen::stage(crate::drivers::bootscreen::FILESYSTEM);
    locale::restore() as u64
}

/// See `drivers::kbdlayout`'s module doc for what's actually covered
/// (5 real ASCII-position remaps) and, just as importantly, what isn't
/// (any layout needing non-Latin character output or a real IME).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_count() -> u64 {
    kbdlayout::count() as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_name(i: u64) -> u64 {
    let s = kbdlayout::name(i as usize);
    strings::ling_str_new(s.as_ptr(), s.len())
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_current() -> u64 {
    kbdlayout::current() as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_set(i: u64) -> u64 {
    kbdlayout::set_current(i as usize);
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_cursor() -> u64 {
    kbdlayout::cursor() as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_cursor_up() -> u64 {
    kbdlayout::cursor_up();
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_cursor_down() -> u64 {
    kbdlayout::cursor_down();
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_confirm_cursor() -> u64 {
    kbdlayout::confirm_cursor();
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_reset() -> u64 {
    kbdlayout::reset();
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_layout_selected() -> u64 {
    kbdlayout::selected() as u64
}

/// The picker's currently-highlighted row -- see `drivers::locale::cursor`'s
/// doc for how this differs from `ling_kernel_locale_selected`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_cursor() -> u64 {
    locale::cursor() as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_cursor_up() -> u64 {
    locale::cursor_up();
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_cursor_down() -> u64 {
    locale::cursor_down();
    0
}
/// Select whatever row the cursor currently highlights -- the Enter-key
/// action.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_locale_confirm_cursor() -> u64 {
    locale::confirm_cursor();
    0
}

/// Draw the flag matching `locale::Locale::flag_id` into the box
/// `(x, y, w, h)` — see `drivers::flags`'s module doc for what "flag" means
/// here (hand-encoded proportional layouts, not a decoded image file).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_draw_flag(
    id: u64,
    x: u64,
    y: u64,
    w: u64,
    h: u64,
) -> u64 {
    flags::draw(id as u32, x as u32, y as u32, w as u32, h as u32);
    0
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_rtc_second() -> u64 {
    arch::rtc::read().second as u64
}

/// Run `lingfs::self_test()` against the real disk (mount/format, put,
/// get, dedup, tree, commit, root round-trip). Returns 1 on success, 0 on
/// failure. This *mutates* the filesystem (adds a throwaway commit each
/// run) — fine as an opt-in diagnostic (a shell `selftest` command), but
/// not something to run automatically at every boot once the filesystem
/// holds anything real, since it'd bury the actual root under a fresh
/// test commit every time. x86_64 only (needs the ATA driver).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fs_selftest() -> u64 {
    lingfs::self_test() as u64
}

/// Load and run `testbins/ring3_selftest.elf` — a hand-assembled ring-3
/// program (source alongside it, `testbins/ring3_selftest.asm`) that writes
/// a string via `SYS_WRITE` and exits via `SYS_EXIT(42)` — end to end
/// through real paging, the real GDT/TSS ring-3 descriptors, real
/// `syscall`/`iretq` transitions, and `abi::syscalls::dispatch`'s pointer
/// validation. Returns 1 if the process ran and exited with code 42
/// (proving the whole mechanism actually works, not just that it compiled),
/// 0 otherwise.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_proc_selftest() -> u64 {
    static TEST_ELF: &[u8] = include_bytes!("../testbins/ring3_selftest.elf");
    let pid = match proc::uproc::spawn(TEST_ELF) {
        Ok(p) => p,
        Err(e) => {
            console_write(b"proctest: spawn failed: ");
            console_write(e.as_bytes());
            console_write(b"\n");
            return 0;
        }
    };
    let code = proc::uproc::run_to_completion(pid);
    console_write(b"proctest: exit code = ");
    print_decimal(code as u64);
    console_write(b"\n");
    (code == 42) as u64
}

/// Spawn two independent copies of `testbins/loop_selftest.elf` — each
/// prints its own pid-derived letter six times with a busy-spin between
/// prints, *never* calling `yield` or `sleep_ms` — and run both to
/// completion. Both are `Ready` before either runs, so the timer's
/// preemptive scheduler (`uproc::on_timer_preempt`) is the only thing that
/// interleaves them; genuine concurrent progress shows up as an interleaved
/// mix of both processes' letters in the serial log rather than one
/// process's six lines followed by the other's. Returns 1 if both exited
/// with the expected code 7, 0 otherwise.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_proc_pairtest() -> u64 {
    static TEST_ELF: &[u8] = include_bytes!("../testbins/loop_selftest.elf");
    let pid_a = match proc::uproc::spawn(TEST_ELF) {
        Ok(p) => p,
        Err(e) => {
            console_write(b"pairtest: spawn a failed: ");
            console_write(e.as_bytes());
            console_write(b"\n");
            return 0;
        }
    };
    let pid_b = match proc::uproc::spawn(TEST_ELF) {
        Ok(p) => p,
        Err(e) => {
            console_write(b"pairtest: spawn b failed: ");
            console_write(e.as_bytes());
            console_write(b"\n");
            return 0;
        }
    };
    console_write(b"pairtest: running two processes under the preemptive timer\n");
    // A single `run_to_completion` call blocks until every `Ready` process
    // in the table is done, which by construction includes `pid_b` too
    // (spawned before this call) — calling it a second time here would
    // re-launch `pid_b`'s already-exited frame straight into a fault.
    let code_a = proc::uproc::run_to_completion(pid_a);
    let code_b = proc::uproc::exit_code(pid_b).unwrap_or(-1);
    console_write(b"pairtest: exit codes = ");
    print_decimal(code_a as u64);
    console_write(b", ");
    print_decimal(code_b as u64);
    console_write(b"\n");
    (code_a == 7 && code_b == 7) as u64
}

/// Print pid/state/exit-code for every live process slot — the `ps` shell
/// command's backing intrinsic.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_proc_ps() -> u64 {
    let mut rows = [(0usize, 0u8, 0i32); proc::uproc::MAX_PROCESSES];
    let n = proc::uproc::snapshot(&mut rows);
    console_write(b"PID STATE EXIT\n");
    for &(pid, tag, code) in &rows[..n] {
        print_decimal(pid as u64);
        console_write(b"   ");
        console_write(&[tag]);
        console_write(b"     ");
        if tag == b'Z' {
            print_decimal(code as u64);
        }
        console_write(b"\n");
    }
    n as u64
}

/// Mount (or format, if blank) the filesystem without running the
/// mutating self-test — what actually runs at every boot. Returns 1 on
/// success, 0 on failure.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fs_mount() -> u64 {
    let Ok(()) = lingfs::mount() else { return 0 };
    // Best-effort: an empty/full-root failure here shouldn't fail the mount
    // itself — `dev`/`bin` just won't show up in `ls` this boot.
    let _ = lingfs::seed_defaults();
    // an encrypted, still locked system drive: the sign-in files onto the RAM volume
    crate::diskcrypt::after_boot_mount();
    // A FAT-formatted second disk becomes media/disk1.
    fs::media::probe_x86();
    1
}

/// Print a directory's entries — backs the shell's `ls`. `arg` is
/// everything typed after `ls`: any whitespace-separated token starting
/// with `-` is parsed as flags (`a` = show hidden/dot-prefixed entries,
/// `l` = long/`-l`-style listing; combinable, e.g. `-la`), in any order
/// relative to the one non-flag token, which names a one-level directory
/// (`""`/root if omitted — the synthetic `dev`/`bin` directories included).
/// Parsed here (not in `.ling` shell source) since Ling's string handling
/// doesn't have a general tokenizer to build this on.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fs_ls(arg: u64) -> u64 {
    let arg = if arg == 0 {
        ""
    } else {
        core::str::from_utf8(strings::bytes_of_ptr(arg as *mut u8)).unwrap_or("")
    };

    let mut show_all = false;
    let mut long = false;
    let mut path = "";
    for token in arg.split_whitespace() {
        if let Some(flags) = token.strip_prefix('-') {
            for c in flags.chars() {
                match c {
                    'a' => show_all = true,
                    'l' => long = true,
                    _ => {},
                }
            }
        } else {
            path = token;
        }
    }
    lingfs::print_ls(path, show_all, long);
    0
}

/// Create or overwrite a top-level file named `name` with `content` (both
/// real Ling strings — see `strings.rs`). Returns 1 on success, 0 on
/// failure (e.g. content too large for lingfs's one-block-per-file v1
/// format, or the root tree is full).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fs_write(name: u64, content: u64) -> u64 {
    let name = core::str::from_utf8(strings::bytes_of_ptr(name as *mut u8)).unwrap_or("");
    let content = strings::bytes_of_ptr(content as *mut u8);
    lingfs::write_file(name, content).is_ok() as u64
}

/// Read a top-level file's content as a new Ling string. Returns an empty
/// string if the file doesn't exist — there's no `Option` return across
/// this ABI, so "empty" and "missing" look the same to the caller for now.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fs_read(name: u64) -> u64 {
    let name = core::str::from_utf8(strings::bytes_of_ptr(name as *mut u8)).unwrap_or("");
    let mut buf = [0u8; lingfs::BLOCK_SIZE];
    let len = lingfs::read_file(name, &mut buf)
        .ok()
        .flatten()
        .unwrap_or(0);
    strings::ling_str_new(buf.as_ptr(), len)
}

/// The part of a line before its first space (or the whole line, if none)
/// — the shell's command-name extractor.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_str_cmd(line: u64) -> u64 {
    let bytes = strings::bytes_of_ptr(line as *mut u8);
    let end = bytes.iter().position(|&b| b == b' ').unwrap_or(bytes.len());
    strings::ling_str_new(bytes.as_ptr(), end)
}

/// The part of a line after its first space, with that space stripped
/// (empty string if there's no space) — the shell's argument extractor.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_str_arg(line: u64) -> u64 {
    let bytes = strings::bytes_of_ptr(line as *mut u8);
    match bytes.iter().position(|&b| b == b' ') {
        Some(sp) => strings::ling_str_new(bytes[sp + 1..].as_ptr(), bytes.len() - sp - 1),
        None => strings::ling_str_new(bytes.as_ptr(), 0),
    }
}

/// Switch to `vga::THEME_LINGOS` (the default dark theme).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_dark() -> u64 {
    vga::apply_theme(&vga::THEME_LINGOS);
    0
}

/// Switch to `vga::THEME_LIGHT`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_light() -> u64 {
    vga::apply_theme(&vga::THEME_LIGHT);
    0
}

/// Whether GRUB actually handed back a linear framebuffer (Multiboot2 tag
/// type 8) rather than leaving us in VGA text mode. Check this before
/// calling any other `ling_kernel_fb_*` function — they're all silent
/// no-ops without one.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_available() -> u64 {
    framebuffer::available() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_width() -> u64 {
    framebuffer::width() as u64
}

/// Try to switch the live framebuffer to (w, h) over DISPI (QEMU std VGA /
/// VirtualBox VBoxVGA). Returns 1 if it took effect, 0 otherwise (not a DISPI
/// adapter, or the mode is too big for the card / back buffer). The installer
/// uses this to come up at 1920x1080 when the hardware allows.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_try_mode(w: u64, h: u64) -> u64 {
    framebuffer::set_mode(w as u32, h as u32) as u64
}

/// Map a virtual-canvas coordinate/length (see `drivers::ui_scale`'s module
/// doc -- a fixed 960x600 design canvas, uniformly scaled and letterboxed
/// to whatever real resolution GRUB actually negotiated) to real
/// framebuffer pixels. `ui_x`/`ui_y` include the letterbox offset (use for
/// a rect's position); `ui_len` doesn't (use for a rect's width/height).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_ui_x(vx: u64) -> u64 {
    ui_scale::x(vx) as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_ui_y(vy: u64) -> u64 {
    ui_scale::y(vy) as u64
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_ui_len(v: u64) -> u64 {
    ui_scale::len(v) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_height() -> u64 {
    framebuffer::height() as u64
}

/// `color` is packed `0x00RRGGBB`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_set_pixel(x: u64, y: u64, color: u64) -> u64 {
    framebuffer::set_pixel(x as u32, y as u32, color as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_fill_rect(
    x: u64,
    y: u64,
    w: u64,
    h: u64,
    color: u64,
) -> u64 {
    framebuffer::fill_rect(x as u32, y as u32, w as u32, h as u32, color as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_clear(color: u64) -> u64 {
    framebuffer::clear(color as u32);
    0
}

/// Back-buffer drawing (see `framebuffer.rs`'s doc comment): build a whole
/// frame with these, then call `ling_kernel_fb_present` once to blit it to
/// the real framebuffer in one shot — avoids the visible tearing that
/// drawing shapes straight into the live framebuffer causes once anything
/// moves frame to frame.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_back_clear(color: u64) -> u64 {
    framebuffer::back_clear(color as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_back_fill_rect(
    x: u64,
    y: u64,
    w: u64,
    h: u64,
    color: u64,
) -> u64 {
    framebuffer::back_fill_rect(x as u32, y as u32, w as u32, h as u32, color as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_present() -> u64 {
    framebuffer::present();
    0
}

/// Draw an 8x8-per-character bitmap string into the framebuffer's back
/// buffer at `(x, y)` -- see `drivers::font8x8`'s module doc for why this
/// exists (nothing rendered text into pixel-graphics mode before it; the
/// VGA hardware font is a different, text-mode-only consumer). `fg`/`bg`
/// are 0x00RRGGBB, same as every other `ling_kernel_fb_*` color argument.
/// Call `ling_kernel_fb_present` once after a batch of draws, same as the
/// fill/clear primitives it's built on.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_draw_str(x: u64, y: u64, s: u64, fg: u64, bg: u64) -> u64 {
    font8x8::draw_str(
        x as u32,
        y as u32,
        arg_str(s).as_bytes(),
        fg as u32,
        bg as u32,
    );
    0
}

/// Draw a UTF-8 string that may contain non-ASCII text -- see
/// `drivers::font_unicode`'s module doc for what's actually covered (a
/// curated character set, not full Unicode) and its real limitations (no
/// text shaping). `daemon` non-zero renders ASCII bytes through the
/// constructed-script glyph reskin instead of plain Latin. Returns the
/// pixel width drawn.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_draw_utf8_str(
    x: u64,
    y: u64,
    s: u64,
    fg: u64,
    bg: u64,
    daemon: u64,
) -> u64 {
    font_unicode::draw_utf8_str(
        x as u32,
        y as u32,
        arg_str(s).as_bytes(),
        fg as u32,
        bg as u32,
        daemon != 0,
    ) as u64
}

/// Advance the "liquid window" spring simulation one frame toward
/// `(target_x, target_y)` -- see `drivers::wm_liquid`'s module doc for why
/// this state lives here and not in `.ling`: the kernel-build path has no
/// mutable-reassignment construct (`bind` only ever introduces a *new*
/// name) and the compiler does no tail-call optimization, so neither real
/// mutation nor safe unbounded recursion exists on the `.ling` side to hold
/// frame-persistent physics state in a loop that runs indefinitely. Call
/// once per frame, before the position/scale getters below. All the actual
/// window/event-loop orchestration stays in `.ling` (`kernel/x86_64-wm`) --
/// this is only the numeric integration step, same division of labor as
/// every other piece of kernel state (`ling_kernel_mouse_x`, `_getpid`, …).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_liquid_step(target_x: u64, target_y: u64) -> u64 {
    wm_liquid::step(target_x as f64, target_y as f64);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_liquid_x() -> u64 {
    wm_liquid::x().max(0.0) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_liquid_y() -> u64 {
    wm_liquid::y().max(0.0) as u64
}

/// Width/height scale, as a percentage (100 = unscaled) -- an integer
/// rather than a raw float since `.ling` only has integer arithmetic over
/// this flat-u64 FFI boundary; multiply/divide by 100 on the caller side.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_liquid_scale_w_pct() -> u64 {
    wm_liquid::scale_w_pct()
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_liquid_scale_h_pct() -> u64 {
    wm_liquid::scale_h_pct()
}

// -- UI themes (drivers::theme) -- one palette table for every graphics
// surface; see the module doc for the slot contract. ---------------------

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_count() -> u64 {
    theme::count() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_current() -> u64 {
    theme::current() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_select(idx: u64) -> u64 {
    theme::set(idx as usize);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_name(idx: u64) -> u64 {
    let n = theme::name(idx as usize);
    strings::ling_str_new(n.as_ptr(), n.len())
}

/// Palette lookup by slot index (`theme::SLOT_*`) -- the one call every
/// themed `.ling` screen routes its colors through.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_theme_color(slot: u64) -> u64 {
    theme::color(slot as usize) as u64
}

// -- Rounded/blended framebuffer primitives (drivers::framebuffer) -- what
// makes windows/cards/dots genuinely rounded and shadowed instead of the
// rect-only approximations gui-common used to disclose. ------------------

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_back_fill_rrect(
    x: u64,
    y: u64,
    w: u64,
    h: u64,
    r: u64,
    color: u64,
) -> u64 {
    framebuffer::back_fill_rounded_rect(x as u32, y as u32, w as u32, h as u32, r as u32, color as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_back_fill_circle(cx: u64, cy: u64, r: u64, color: u64) -> u64 {
    framebuffer::back_fill_circle(cx as u32, cy as u32, r as u32, color as u32);
    0
}

/// The LingOS pointer (drivers::cursor) at (mx, my) in the back buffer.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_cursor(mx: u64, my: u64) -> u64 {
    use crate::drivers::cursor;
    // the frame a screenshot is taken from goes out without the pointer
    if crate::drivers::screenshot::pending() {
        return 0;
    }
    // the input method's pre-edit, candidates and switch hint (the native Terminal's frames)
    crate::lingapp::ime_draw_fb();
    let fill = cursor::fill_color(timer::now_ms());
    for dy in 0..cursor::H {
        for dx in 0..cursor::W {
            match cursor::classify(dx, dy) {
                0 => {},
                1 => framebuffer::back_set_pixel(mx as u32 + dx as u32, my as u32 + dy as u32, cursor::OUTLINE),
                _ => framebuffer::back_set_pixel(mx as u32 + dx as u32, my as u32 + dy as u32, fill),
            }
        }
    }
    0
}

/// `alpha` 0..=255. Per-pixel read-modify-write -- use for shadows and
/// glass, not for large opaque fills.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_back_blend_rect(
    x: u64,
    y: u64,
    w: u64,
    h: u64,
    color: u64,
    alpha: u64,
) -> u64 {
    framebuffer::back_blend_rect(x as u32, y as u32, w as u32, h as u32, color as u32, alpha as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_fb_back_blend_rrect(
    x: u64,
    y: u64,
    w: u64,
    h: u64,
    r: u64,
    color: u64,
    alpha: u64,
) -> u64 {
    framebuffer::back_blend_rounded_rect(
        x as u32,
        y as u32,
        w as u32,
        h as u32,
        r as u32,
        color as u32,
        alpha as u32,
    );
    0
}

// -- Multi-window manager (drivers::wm) -- state/hit-testing kernel-side,
// chrome drawing in .ling; see the module doc for the honest scope
// (kernel-side windows, not an X-style client/server protocol). ----------

/// One frame of window-system logic (click routing, drag, springs). Call
/// once per frame before any `ling_kernel_wm_slot_*` getter.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_step(mx: u64, my: u64, buttons: u64) -> u64 {
    // boot services, and the isolates of apps in the background (a wallet's
    // node), get a turn every desktop frame
    crate::startup::boot_once();
    crate::coro::yield_now();
    // pointer movement or a button counts as activity for the idle lock
    static mut LAST_PTR: (u64, u64, u64) = (0, 0, 0);
    if LAST_PTR != (mx, my, buttons) {
        LAST_PTR = (mx, my, buttons);
        crate::startup::touch();
    }
    // the input method's candidate box takes its own clicks (its grip moves it, a row is picked)
    let mut took = alloc::string::String::new();
    let held = crate::lingapp::ime_pointer(mx as f64, my as f64, buttons as u8, &mut took);
    if !took.is_empty() {
        wm::ime_text(&took);
    }
    wm::step(mx as i64, my as i64, if held { 0 } else { buttons as u8 });
    0
}

/// Route one key (the keyboard driver's byte encoding, same as the
/// pickers) to the focused window.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_key(k: u64) -> u64 {
    crate::startup::touch();
    wm::key(k as u8);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_open(kind: u64) -> u64 {
    wm::open(kind as u8);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_count() -> u64 {
    wm::slot_count() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_titlebar_h() -> u64 {
    wm::TITLEBAR_H as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_x(slot: u64) -> u64 {
    wm::slot_x(slot as usize).max(0) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_y(slot: u64) -> u64 {
    wm::slot_y(slot as usize).max(0) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_w(slot: u64) -> u64 {
    wm::slot_w(slot as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_h(slot: u64) -> u64 {
    wm::slot_h(slot as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_kind(slot: u64) -> u64 {
    wm::slot_kind(slot as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_focused(slot: u64) -> u64 {
    wm::slot_focused(slot as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_slot_title(slot: u64) -> u64 {
    let t = wm::slot_title(slot as usize);
    strings::ling_str_new(t.as_ptr(), t.len())
}

/// Render the focused-content interior of the window at z `slot` (settings
/// rows, file listings -- runtime-sized loops `.ling` kernel code cannot
/// express). The `.ling` caller draws the chrome first, then calls this.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_content(slot: u64) -> u64 {
    wm::draw_content(slot as usize);
    0
}

/// Render a whole window at z `slot` kernel-side -- soft shadow, the
/// soap-film-bending rounded body, titlebar + buttons, and its content.
/// Handles the dissolve-on-close animation too. Replaces the per-slot
/// rect drawing the `.ling` desktop used to do (rects can't shear or
/// sublimate); `main.ling` now just calls this once per z slot.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_window(slot: u64) -> u64 {
    wm::draw_window(slot as usize);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_count() -> u64 {
    wm::dock_count() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_x(i: u64) -> u64 {
    wm::dock_x(i as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_y() -> u64 {
    wm::dock_y() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_size() -> u64 {
    wm::dock_icon_size() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_letter(i: u64) -> u64 {
    let s = wm::dock_letter(i as usize);
    strings::ling_str_new(s.as_ptr(), s.len())
}

/// Draw the dock abbreviation centered in its icon (kernel-side so CJK and
/// Latin glyphs both center correctly). Replaces the `.ling` draw_str call.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_dock_glyph(i: u64, dx: u64, dy: u64, sz: u64) -> u64 {
    wm::draw_dock_glyph(i as usize, dx as u32, dy as u32, sz as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_running(i: u64) -> u64 {
    wm::dock_running(i as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_dock_hover(i: u64) -> u64 {
    wm::dock_hover(i as usize) as u64
}

/// "HH:MM" (or 12-hour, per Settings) in the selected locale's UTC offset
/// -- real CMOS clock through the real locale table.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_clock_str() -> u64 {
    let s = wm::clock_str();
    strings::ling_str_new(s.as_ptr(), s.len())
}

/// Wallpaper from the active theme + Settings' wallpaper mode (gradient /
/// ROYGBIV / solid / loaded image) -- the desktop's flat-clear
/// replacement.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_wallpaper() -> u64 {
    wm::draw_wallpaper();
    0
}

/// Load a BMP from lingfs as the desktop wallpaper (the Files app's "open
/// a .bmp"); 1 if it decoded and is now showing.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_set_wallpaper_image(name: u64) -> u64 {
    wm::set_wallpaper_image(arg_str(name)) as u64
}

/// Draw the MATE-style applications menu (top-left dropdown). Called last
/// in the frame so it overlays windows and the dock; a no-op when closed.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_menu() -> u64 {
    wm::draw_menu();
    0
}

/// 1 when the user picked Log Out from the Power menu -- the desktop loop
/// tears down the session and returns to the greeter. `clear` resets it.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_logout_requested() -> u64 {
    wm::logout_requested() as u64
}

/// Idle lock: 1 when the desktop should show the sign-in screen now.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_lock_due() -> u64 {
    wm::lock_due() as u64
}

/// The lock screen: is this the signed-in user's password? (1 = yes)
/// After a right password on x86 (the greeter and the lock screen are Ling
/// code that only collects user + password): a two-factor account is asked
/// for its authenticator code here, on a card the kernel draws itself. True
/// when the account has no 2FA or a good code (or recovery code) came in.
#[cfg(target_arch = "x86_64")]
unsafe fn twofa_prompt(user: &str) -> bool {
    if !crate::fs::twofa::enabled(user) {
        return seckey_prompt(user);
    }
    let (fw, fh) = (framebuffer::width() as u32, framebuffer::height() as u32);
    let cw = (ui_scale::len(460) as u32).min(fw);
    let ch = (ui_scale::len(170) as u32).min(fh);
    let (cx, cy) = ((fw - cw) / 2, (fh - ch) / 2);
    let (bg, fg, dim, err) = (theme::color(1), theme::color(3), theme::color(4), theme::color(5));
    for attempt in 0..3 {
        framebuffer::back_fill_rounded_rect(cx, cy, cw, ch, 12, theme::color(2));
        framebuffer::back_fill_rounded_rect(cx + 1, cy + 1, cw - 2, ch - 2, 11, bg);
        font8x8::draw_str(cx + 24, cy + 20, b"Two-factor sign-in", theme::color(10), bg);
        font8x8::draw_str(cx + 24, cy + 44, b"code from your authenticator app", dim, bg);
        font8x8::draw_str(cx + 24, cy + 60, b"(or a recovery code)", dim, bg);
        if attempt > 0 {
            font8x8::draw_str(cx + 24, cy + 132, b"That code did not match. Try the newest one.", err, bg);
        } else if !crate::clock::from_network() {
            font8x8::draw_str(cx + 24, cy + 132, b"Clock not set from the network: codes may be off.", err, bg);
        }
        font8x8::draw_str(cx + 24, cy + 96, b"code:", fg, bg);
        framebuffer::present();
        let mut buf = [0u8; 24];
        let mut len = 0usize;
        loop {
            let c = keyboard::read_char();
            if c == b'\n' || c == b'\r' {
                break;
            } else if c == 0x03 || c == 0x1B {
                return false;
            } else if c == 0x08 {
                len = len.saturating_sub(1);
            } else if len < buf.len() && c >= 0x20 && c < 0x7F {
                buf[len] = c;
                len += 1;
            } else {
                continue;
            }
            framebuffer::back_fill_rect(cx + 80, cy + 96, 24 * 8, 16, bg);
            font8x8::draw_str(cx + 80, cy + 96, &buf[..len], fg, bg);
            framebuffer::present();
        }
        if crate::fs::twofa::check(user, core::str::from_utf8(&buf[..len]).unwrap_or("")) {
            return seckey_prompt(user);
        }
    }
    false
}

/// After the password (and code): an account with a security key touches it
/// here, on a card the kernel draws, or types one of its recovery codes.
/// Esc gives up. True when the account has no key or the key / code was good.
#[cfg(target_arch = "x86_64")]
unsafe fn seckey_prompt(user: &str) -> bool {
    use crate::fs::seckey::{self, Step};
    if !seckey::enabled(user) || !seckey::auth_begin(user) {
        return !seckey::enabled(user);
    }
    let (fw, fh) = (framebuffer::width() as u32, framebuffer::height() as u32);
    let cw = (ui_scale::len(480) as u32).min(fw);
    let ch = (ui_scale::len(180) as u32).min(fh);
    let (cx, cy) = ((fw - cw) / 2, (fh - ch) / 2);
    let (bg, fg, dim, err) = (theme::color(1), theme::color(3), theme::color(4), theme::color(5));
    let mut buf = [0u8; 24];
    let mut len = 0usize;
    let mut status: &[u8] = b"";
    let mut is_err = false;
    loop {
        framebuffer::back_fill_rounded_rect(cx, cy, cw, ch, 12, theme::color(2));
        framebuffer::back_fill_rounded_rect(cx + 1, cy + 1, cw - 2, ch - 2, 11, bg);
        font8x8::draw_str(cx + 24, cy + 20, b"Security key", theme::color(10), bg);
        font8x8::draw_str(cx + 24, cy + 44, status, if is_err { err } else { fg }, bg);
        font8x8::draw_str(cx + 24, cy + 76, b"Lost the key? Type a recovery code, then Enter.", dim, bg);
        font8x8::draw_str(cx + 24, cy + 100, b"code:", fg, bg);
        font8x8::draw_str(cx + 80, cy + 100, &buf[..len], fg, bg);
        font8x8::draw_str(cx + 24, cy + 140, b"Esc: cancel   Enter: try the key again", dim, bg);
        framebuffer::present();
        match seckey::poll() {
            Step::Done => return true,
            Step::PlugIn => (status, is_err) = (b"Plug in your security key.", false),
            Step::Touch => (status, is_err) = (b"Touch your security key now.", false),
            Step::Failed(why) => (status, is_err) = (why.as_bytes(), true),
        }
        let c = keyboard::poll_char();
        if c == 0 {
            continue;
        }
        if c == 0x03 || c == 0x1B {
            seckey::cancel();
            return false;
        } else if c == 0x0A || c == 0x0D {
            if len > 0 {
                if seckey::use_recovery(user, core::str::from_utf8(&buf[..len]).unwrap_or("")) {
                    seckey::cancel();
                    return true;
                }
                (status, is_err) = (b"That recovery code did not match.", true);
                len = 0;
            }
            seckey::auth_begin(user);
        } else if c == 0x08 {
            len = len.saturating_sub(1);
        } else if len < buf.len() && (0x20..0x7F).contains(&c) {
            buf[len] = c;
            len += 1;
        }
        framebuffer::back_fill_rect(cx + 80, cy + 100, 24 * 8, 16, bg);
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_unlock(password: u64) -> u64 {
    let user = lingfs::current_user();
    let ok = users::verify(user, arg_str(password)) && twofa_prompt(user);
    if ok {
        crate::startup::touch();
    }
    ok as u64
}

/// The signed-in user's name.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_current() -> u64 {
    let u = lingfs::current_user();
    strings::ling_str_new(u.as_ptr(), u.len())
}

/// After a sign-in (or unlock): sign-in apps / the app the lock parked.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_after_sign_in() -> u64 {
    crate::startup::touch();
    wm::after_sign_in();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_clear_logout() -> u64 {
    wm::clear_logout();
    0
}

// -- The browser (drivers::browser + the bring-browser engine) -----------

/// Fetch + render `url` at `cols` columns; 1 on success, 0 with the reason
/// via `ling_kernel_browser_status`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_browser_go(url: u64, cols: u64) -> u64 {
    browser::go(arg_str(url), cols as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_browser_status() -> u64 {
    let s = browser::status();
    strings::ling_str_new(s.as_ptr(), s.len())
}

/// Dump the loaded page to the console, lynx-style -- `bring --browse`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_browser_dump() -> u64 {
    browser::dump_to_console();
    0
}

// -- Display modes (drivers::display) -------------------------------------

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_display_count() -> u64 {
    display::mode_count() as u64
}

/// Apply the persisted live resolution (or max-native if none) NOW, over DISPI.
/// Called before the greeter so the login screen matches the last resolution
/// the desktop used, instead of GRUB's boot mode. Requires lingfs mounted (to
/// read the saved mode); the max-native fallback works regardless. Returns the
/// current framebuffer width so the caller can rebind its cached dimensions.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_display_boot_apply() -> u64 {
    display::restore();
    // the display is at its final mode now: the boot screen takes over
    // until the greeter / desktop presents its first frame
    crate::drivers::bootscreen::begin();
    framebuffer::width() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_display_preferred() -> u64 {
    display::preferred() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_display_set(idx: u64) -> u64 {
    display::set_preferred(idx as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_display_name(idx: u64) -> u64 {
    let n = display::mode_label(idx as usize);
    strings::ling_str_new(n.as_ptr(), n.len())
}

/// Read a lingfs file of any size (manifest-aware) and save `data` HTTP
/// body to it -- the `curl`/`bring --out` sink for large downloads.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_http_download(url: u64, out_name: u64) -> u64 {
    let Some((host, port, path, tls)) = netstack::parse_url(arg_str(url)) else {
        return 0;
    };
    if tls {
        return 2; // https refused -- caller prints the reason
    }
    let Some(ip) = netstack::dns_resolve(host) else {
        return 3; // DNS failure
    };
    static mut DLBUF: [u8; 2 * 1024 * 1024] = [0; 2 * 1024 * 1024];
    let buf = &mut *&raw mut DLBUF;
    let Some(len) = netstack::http_get(ip, port, path, host, buf) else {
        return 0;
    };
    if fs::lingfs::write_file_any(arg_str(out_name), &buf[..len]).is_err() {
        return 4; // stored fetch but couldn't write (too big / fs error)
    }
    1
}

/// Fetch `url` and print its body straight to the console -- `curl` with
/// no `--out`. Returns 1 on success.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_http_print(url: u64) -> u64 {
    let Some((host, port, path, tls)) = netstack::parse_url(arg_str(url)) else {
        return 0;
    };
    if tls {
        return 2;
    }
    let Some(ip) = netstack::dns_resolve(host) else {
        return 3;
    };
    static mut PRBUF: [u8; 256 * 1024] = [0; 256 * 1024];
    let buf = &mut *&raw mut PRBUF;
    let Some(len) = netstack::http_get(ip, port, path, host, buf) else {
        return 0;
    };
    console_write(&buf[..len]);
    console_write(b"\n");
    1
}

// -- Audio: AC'97 + the OS mixer (drivers::{ac97, mixer}) ----------------
// Windows-audio-shaped: per-app shared-mode streams with their own
// volumes, one optional exclusive-mode takeover, a pentatonic synth for
// jingles/sound themes, and the tape player's transport. See mixer.rs's
// module doc for the full design rationale.

/// Find and bring up the AC'97 device. 1 if present, 0 if not (audio
/// calls all no-op safely in that case).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_init() -> u64 {
    crate::drivers::bootscreen::stage(crate::drivers::bootscreen::DRIVERS);
    let ok = mixer::init() as u64;
    crate::drivers::bootscreen::stage(crate::drivers::bootscreen::AUDIO);
    ok
}

/// Keep the DMA ring fed -- call once per frame / shell-loop pass.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_pump() -> u64 {
    mixer::pump();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_master() -> u64 {
    mixer::master_volume() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_set_master(v: u64) -> u64 {
    mixer::set_master_volume(v as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_stream_count() -> u64 {
    mixer::stream_count() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_stream_name(i: u64) -> u64 {
    let n = mixer::stream_name(i as usize);
    strings::ling_str_new(n.as_ptr(), n.len())
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_stream_volume(i: u64) -> u64 {
    mixer::stream_volume(i as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_set_stream_volume(i: u64, v: u64) -> u64 {
    mixer::set_stream_volume(i as usize, v as u32);
    0
}

/// ASIO-style exclusive takeover for stream `i`; 1 on success, 0 if
/// another stream already holds it.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_exclusive_claim(i: u64) -> u64 {
    mixer::exclusive_claim(i as usize) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_exclusive_release(i: u64) -> u64 {
    mixer::exclusive_release(i as usize);
    0
}

/// Stream index currently holding exclusive mode, or a large sentinel
/// (u64::MAX) when shared -- flat-u64 ABI has no -1.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_exclusive_holder() -> u64 {
    let h = mixer::exclusive_holder();
    if h < 0 {
        u64::MAX
    } else {
        h as u64
    }
}

/// Fire a UI sound event (mixer::EVENT_*) through the active sound theme.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_jingle(event: u64) -> u64 {
    mixer::jingle(event as usize);
    0
}

/// Play one raw synth note on a stream: frequency in centihertz
/// (Hz * 100), duration shaping the decay envelope.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_audio_note(stream: u64, centihz: u64, dur_ms: u64) -> u64 {
    mixer::note(stream as usize, centihz as u32, dur_ms as u32, 0, false);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sound_theme_count() -> u64 {
    mixer::sound_theme_count() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sound_theme_current() -> u64 {
    mixer::sound_theme() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sound_theme_select(i: u64) -> u64 {
    mixer::set_sound_theme(i as usize);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sound_theme_name(i: u64) -> u64 {
    let n = mixer::sound_theme_name(i as usize);
    strings::ling_str_new(n.as_ptr(), n.len())
}

// Tape player transport (the `play` command's engine).

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_load(seed: u64, len_ms: u64) -> u64 {
    mixer::player_load(seed, len_ms as u32);
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_play() -> u64 {
    mixer::player_play();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_pause() -> u64 {
    mixer::player_pause();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_stop() -> u64 {
    mixer::player_stop();
    0
}

/// 0 stopped, 1 playing, 2 paused.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_state() -> u64 {
    mixer::player_state() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_pos_ms() -> u64 {
    mixer::player_pos_ms()
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_len_ms() -> u64 {
    mixer::player_len_ms()
}

/// One-line ASCII tape transport (`[>] |####----| 00:12 / 01:00`) --
/// built kernel-side because a variable-length bar is a loop `.ling`
/// can't hold. Redraw with a leading `\r` for the in-place effect.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_player_line() -> u64 {
    let s = mixer::player_line();
    strings::ling_str_new(s.as_ptr(), s.len())
}

/// Top-bar tray (volume + network icons, volume popover when open).
/// `net_up` is the real `ling_kernel_net_init` result.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_wm_draw_tray(net_up: u64) -> u64 {
    wm::draw_tray(net_up != 0);
    0
}

// -- lingfu network client (drivers::{netstack, lingfu}) -- catalog sync,
// search, download, install over real HTTP. --------------------------------

/// Fetch the package catalog from the configured repo (lingfs `/repo`,
/// default 10.0.2.2:8000 -- QEMU SLIRP's host alias). Returns the number
/// of catalog entries; 0 = failure (reasons printed).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_lingfu_sync() -> u64 {
    // `lingfu sync` in lsh: refresh the catalog, then upgrade what's installed.
    lingfu::sync_and_upgrade() as u64
}

/// Print catalog entries containing `query` (empty string = all).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_lingfu_query(query: u64) -> u64 {
    lingfu::list(arg_str(query)) as u64
}

/// Download + install one catalog package by name; 1 on success.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_lingfu_fetch_install(name: u64) -> u64 {
    lingfu::install(arg_str(name)) as u64
}

/// Persist whether the SSH server starts at boot (writes `/services`, which
/// also marks services as configured so first boot won't re-prompt). Used by
/// the installer's SSH step. Non-zero = enable.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_services_set_ssh(on: u64) -> u64 {
    services::set_ssh(on != 0);
    0
}

/// 1 when this kernel was loaded by the installed-disk boot path
/// (stage1/stage2, no GRUB/Multiboot2 info) -- the desktop's cue to show
/// the login greeter instead of the Live auto-login flow.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_boot_is_disk() -> u64 {
    // also a disk `install-disk` made, started by lingboot from its own ESP
    (framebuffer::booted_from_disk() || fs::blockdev::installed_boot()) as u64
}

/// Name of the detected boot-target block device ("ahci0" / "ata0") --
/// the installer's disk-selection list. One device today, honestly: the
/// block layer drives AHCI port 0 or the ATA primary master, so the list
/// has one real entry, not an invented menu.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_disk_name() -> u64 {
    // the physical disk, even when this session's files are on the RAM disk
    let n = fs::blockdev::physical_name();
    strings::ling_str_new(n.as_ptr(), n.len())
}

#[cfg(target_arch = "x86_64")]
fn part_type_name(t: u8) -> &'static str {
    match t {
        0x07 => "NTFS/exFAT",
        0x0B | 0x0C => "FAT32",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x01 => "FAT12",
        0x83 => "Linux",
        0x82 => "Linux swap",
        0x05 | 0x0F => "Extended",
        0xEE => "GPT",
        0xAF => "HFS",
        _ => "partition",
    }
}

#[cfg(target_arch = "x86_64")]
fn u32_dec(buf: &mut [u8], mut v: u32) -> usize {
    if v == 0 {
        if !buf.is_empty() {
            buf[0] = b'0';
        }
        return 1;
    }
    let mut tmp = [0u8; 10];
    let mut n = 0;
    while v > 0 && n < 10 {
        tmp[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    let m = n.min(buf.len());
    for i in 0..m {
        buf[i] = tmp[n - 1 - i];
    }
    m
}

/// Number of non-empty primary partitions in the target disk's MBR table --
/// the installer's "what's already on this disk" list. 0 on a blank/raw disk
/// (no boot signature, or an all-zero table like a fresh LingOS install).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_part_count() -> u64 {
    let mut sec = [0u8; 512];
    if fs::blockdev::raw_read(0, &mut sec).is_err() {
        return 0;
    }
    if sec[510] != 0x55 || sec[511] != 0xAA {
        return 0;
    }
    let mut n = 0u64;
    for i in 0..4 {
        if sec[0x1BE + i * 16 + 4] != 0 {
            n += 1;
        }
    }
    n
}

/// Label for the `idx`-th non-empty partition: "[*] NTFS/exFAT  40960 MB"
/// ([*] marks the active/bootable one). For the installer's disk-contents list.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_part_label(idx: u64) -> u64 {
    let mut sec = [0u8; 512];
    if fs::blockdev::raw_read(0, &mut sec).is_err() {
        return strings::ling_str_new(b"".as_ptr(), 0);
    }
    let mut n = 0u64;
    for i in 0..4 {
        let e = 0x1BE + i * 16;
        let t = sec[e + 4];
        if t == 0 {
            continue;
        }
        if n == idx {
            let active = sec[e] == 0x80;
            let size_sectors =
                u32::from_le_bytes([sec[e + 12], sec[e + 13], sec[e + 14], sec[e + 15]]);
            let size_mb = size_sectors / 2048;
            let mut buf = [0u8; 48];
            let mut p = 0;
            for &c in if active { b"[*] " } else { b"    " } {
                buf[p] = c;
                p += 1;
            }
            for &c in part_type_name(t).as_bytes() {
                if p < buf.len() {
                    buf[p] = c;
                    p += 1;
                }
            }
            for &c in b"  " {
                if p < buf.len() {
                    buf[p] = c;
                    p += 1;
                }
            }
            p += u32_dec(&mut buf[p..], size_mb);
            for &c in b" MB" {
                if p < buf.len() {
                    buf[p] = c;
                    p += 1;
                }
            }
            return strings::ling_str_new(buf.as_ptr(), p);
        }
        n += 1;
    }
    strings::ling_str_new(b"".as_ptr(), 0)
}

/// Erase the target disk's boot-critical regions for a clean install:
/// zeros the MBR/stage1, stage2 area, kernel header sector, and the
/// lingfs superblock sectors. NOT a full-surface wipe (that claim would
/// need minutes of I/O this returns too fast to have done) -- it makes
/// the disk genuinely non-booting and unformatted, which is what "erase
/// before install" needs. Returns 1 on success.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_disk_erase_quick() -> u64 {
    let zero = [0u8; fs::blockdev::SECTOR_SIZE];
    fs::blockdev::init();
    // LBA 0 (stage1/MBR), 1..16 (stage2), 17 (kernel header).
    for lba in 0..=17u32 {
        if fs::blockdev::raw_write(lba, &zero).is_err() {
            return 0;
        }
    }
    // lingfs superblocks: double-buffered at the base LBA (see
    // lingfs.rs's LINGFS_BASE_LBA reservation comment in packages/README).
    let base = fs::lingfs::LINGFS_BASE_LBA;
    for lba in base..base + 8 {
        if fs::blockdev::raw_write(lba, &zero).is_err() {
            return 0;
        }
    }
    // and the second slot's (compaction alternates between the two)
    let alt = base + fs::lingfs::objects::SLOT_SECTORS;
    for lba in alt..alt + 8 {
        let _ = fs::blockdev::raw_write(lba, &zero);
    }
    1
}

/// Install a `.lpkg` blob already stored at `blob_name` in lingfs (see
/// `packages.rs` for the format and its honest limits — no network fetch,
/// no signing, no way to execute the result). Returns 1 on success, 0 on a
/// malformed package or missing source blob.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_pkg_install(blob_name: u64) -> u64 {
    packages::install(arg_str(blob_name)) as u64
}

/// Install a `.lpkg` directly from the first Multiboot2 module (see
/// `bootmodule.rs` — the same mechanism `live/grub.cfg`'s `module2` uses to
/// hand the installer the disk-boot payload) — the realistic way package
/// bytes get onto a system with no network stack. Returns 1 on success, 0
/// if there's no module or it's malformed. Only usable once per boot in
/// practice today: there's only ever one module loaded (the disk-boot
/// payload on the Install entry), so this is here to prove the mechanism
/// works, not for everyday use yet.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_pkg_install_module() -> u64 {
    let Some((start, end)) = bootmodule::first_module() else { return 0 };
    packages::install_from_ptr(start as *const u8, (end - start) as usize) as u64
}

/// Run the `ling-life` screensaver (see `life.rs`) until a key is pressed
/// or the mouse moves/clicks, then return.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_life_run() -> u64 {
    life::run();
    0
}

/// No-op: `ling_kernel_init()` already runs the PS/2 mouse's synchronous
/// 8042 handshake itself, before IRQ12 is unmasked (see `mouse::init`'s doc
/// comment for why that ordering matters). Calling this afterward — as
/// existing `.ling` WM code does — used to repeat that same handshake with
/// IRQ12 already live, racing the real IRQ12 handler for the controller's
/// ACK/status bytes and hanging forever in `wait_output_full()` (confirmed:
/// boot got through `ling_kernel_init()` fine, then never rendered a single
/// frame). Kept as a real ABI entry point, not removed, for the same reason
/// as `ling_kernel_mouse_poll` just above.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_mouse_init() -> u64 {
    0
}

/// Clamp future tracked positions to `0..w` / `0..h` — set this to the
/// framebuffer's actual width/height (see `ling_kernel_fb_width/height`).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_mouse_set_bounds(w: u64, h: u64) -> u64 {
    mouse::set_bounds(w as i32, h as i32);
    0
}

/// No-op: mouse position/buttons are now updated directly by the IRQ12
/// handler (`arch::x86_64::idt`), so there is nothing left to drain. Kept as
/// a real ABI entry point (not removed) because it's part of the frozen
/// `ling_kernel_*` intrinsic surface `.ling` kernel source calls by name —
/// existing/compiled callers that still call it between reading
/// `ling_kernel_mouse_x/y/buttons` keep working, just reading already-fresh
/// state instead of triggering a drain.
/// Drain any bytes the 8042 is holding (routed keyboard/mouse by the
/// status register's origin bit) with interrupts briefly masked. No longer
/// a pure no-op: QEMU's 8042 was observed parking aux data with OBF high
/// and never raising IRQ12 (see `arch::x86_64::idt::poll_drain_8042`'s
/// doc), so the WM's once-per-frame call to this is what guarantees input
/// progress everywhere; the IRQ path remains for low-latency delivery on
/// hardware that does assert the line.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_mouse_poll() -> u64 {
    arch::idt::poll_drain_8042();
    arch::xhci::service(); // a USB mouse's reports

    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_mouse_x() -> u64 {
    mouse::x() as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_mouse_y() -> u64 {
    mouse::y() as u64
}

/// Bit 0 = left button, bit 1 = right, bit 2 = middle.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_mouse_buttons() -> u64 {
    mouse::buttons() as u64
}

/// Physical address of the first Multiboot2 module GRUB loaded (see
/// `live/grub.cfg`'s `module2` line), or 0 if there isn't one — the
/// installer's way of getting the disk-boot payload (`diskboot.img`) into
/// memory without an ISO9660 driver.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_bootmodule_addr() -> u64 {
    bootmodule::first_module()
        .map(|(s, _)| s as u64)
        .unwrap_or(0)
}

/// Size in bytes of the first Multiboot2 module, or 0 if there isn't one.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_bootmodule_size() -> u64 {
    bootmodule::first_module()
        .map(|(s, e)| (e - s) as u64)
        .unwrap_or(0)
}

#[cfg(target_arch = "x86_64")]
unsafe fn arg_str(v: u64) -> &'static str {
    if v == 0 {
        ""
    } else {
        core::str::from_utf8(strings::bytes_of_ptr(v as *mut u8)).unwrap_or("")
    }
}

/// Create or update a user account. Each field is its own argument (not
/// one delimited string) so the shell can gather them via separate
/// prompts — password entry through `ling_kernel_read_line_masked`, which
/// doesn't echo or record history. Returns 1 on success, 0 on an empty
/// username or a lingfs write failure.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_create(
    username: u64,
    password: u64,
    first: u64,
    last: u64,
    phone: u64,
    email: u64,
    group: u64,
) -> u64 {
    users::create(
        arg_str(username),
        arg_str(password),
        arg_str(first),
        arg_str(last),
        arg_str(phone),
        arg_str(email),
        arg_str(group),
    ) as u64
}

/// On a match, this user becomes who new lingfs writes are attributed to
/// (`lingfs::set_current_user`) — there's no privilege/session model yet,
/// so this doesn't gate access to anything, it only changes ownership
/// attribution going forward. Returns 1 on a match, 0 otherwise (wrong
/// password or no such user).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_login(username: u64, password: u64) -> u64 {
    let (username, password) = (arg_str(username), arg_str(password));
    if !users::verify(username, password) || !twofa_prompt(username) {
        return 0;
    }
    let mut group_buf = [0u8; 32];
    let group_len = users::group_of(username, &mut group_buf).unwrap_or(0);
    let group = core::str::from_utf8(&group_buf[..group_len]).unwrap_or("users");
    lingfs::set_current_user(username, group);
    users::ensure_home(username);
    // The keyring opens with this password; the chat history and private
    // files decrypt only after a real sign-in and lock again on log out.
    crate::keyring::unlock(username, password);
    crate::drivers::messenger::unlock_for_session(password.as_bytes());
    1
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_set_password(username: u64, new_password: u64) -> u64 {
    users::set_password(arg_str(username), arg_str(new_password)) as u64
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_set_group(username: u64, new_group: u64) -> u64 {
    users::set_group(arg_str(username), arg_str(new_group)) as u64
}

/// The user new lingfs writes are currently attributed to (`"root"` until
/// a successful `ling_kernel_user_login`).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_whoami() -> u64 {
    let name = lingfs::current_user();
    strings::ling_str_new(name.as_ptr(), name.len())
}

/// The currently logged-in user's group, as an LSTR (empty if unset).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_group() -> u64 {
    let name = lingfs::current_user();
    let mut buf = [0u8; 32];
    let len = users::group_of(name, &mut buf).unwrap_or(0);
    strings::ling_str_new(buf.as_ptr(), len)
}

/// Whether the currently logged-in user is in the `wheel` group — the
/// `sudo` gate's check. See `fs/users.rs`'s module doc for exactly what
/// this can and can't mean (a shell-level gate, not a kernel security
/// boundary — this kernel has no ring-3/per-process isolation at all).
///
/// `"root"` (the implicit identity before any real `login`/`useradd` has
/// ever happened — `lingfs::current_user()`'s own default) is always
/// treated as wheel, same as real Unix root bypassing group checks —
/// otherwise a fresh install has no way to ever create its first user:
/// `useradd` itself requires wheel, and no lingfs user record (let alone a
/// wheel one) exists until something has already run `useradd` once.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_user_is_wheel() -> u64 {
    let name = lingfs::current_user();
    if name == "root" {
        return 1;
    }
    let mut buf = [0u8; 32];
    let len = users::group_of(name, &mut buf).unwrap_or(0);
    (len == 5 && &buf[..5] == b"wheel") as u64
}

/// `ed25519_verify(pubkey, msg, sig) -> 1|0`. All three arguments are raw
/// Ling byte-strings (binary-safe, not `arg_str`'s UTF-8-only reading) —
/// `pubkey` must be exactly 32 bytes and `sig` exactly 64, anything else
/// returns 0 rather than trapping. No signing/keygen counterpart yet; see
/// `ed25519.rs`'s module doc for why.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_ed25519_verify(pubkey: u64, msg: u64, sig: u64) -> u64 {
    let raw = |v: u64| -> &'static [u8] {
        if v == 0 {
            &[]
        } else {
            strings::bytes_of_ptr(v as *mut u8)
        }
    };
    ed25519::verify(raw(pubkey), raw(msg), raw(sig)) as u64
}

/// Change the shell's current directory — `""`/`"/"`/`".."` go back to
/// root, anything else must name an existing one-level lingfs directory
/// (lingfs is one level deep today). Returns 1 on success, 0 if `dir`
/// doesn't exist.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_cd(dir: u64) -> u64 {
    lingfs::set_cwd(arg_str(dir)) as u64
}

/// The current directory (`""` for root), for the shell prompt.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_cwd() -> u64 {
    let dir = lingfs::cwd();
    strings::ling_str_new(dir.as_ptr(), dir.len())
}

/// Write `count` 512-byte sectors from `src_ptr` (a raw physical pointer —
/// e.g. a Multiboot2 module's address, already de-tagged the same way any
/// kernel-call argument is) to disk starting at `lba`. Bypasses lingfs
/// entirely: for writing the bootloader payload into LBA 0..8191, the one
/// region `lingfs::LINGFS_BASE_LBA` reserves and lingfs itself never
/// touches. Returns 1 on success, 0 on the first failed sector write.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_disk_write_raw(lba: u64, src_ptr: u64, count: u64) -> u64 {
    let src = src_ptr as *const u8;
    for i in 0..count {
        let mut sector = [0u8; blockdev::SECTOR_SIZE];
        let chunk = core::slice::from_raw_parts(
            src.add(i as usize * blockdev::SECTOR_SIZE),
            blockdev::SECTOR_SIZE,
        );
        sector.copy_from_slice(chunk);
        // the physical disk even when this session's lingfs is in RAM: the
        // installer chose it (blockdev::init's RAM-disk decision)
        if blockdev::raw_write((lba + i) as u32, &sector).is_err() {
            return 0;
        }
    }
    1
}

#[cfg(target_arch = "x86_64")]
const MAX_LINE: usize = 256;

/// Erase `n` already-echoed characters from the current input line —
/// backspace `write_char_active` already knows how to blank a cell, this
/// just repeats it, used when arrow-key history recall replaces the whole
/// line being typed.
#[cfg(target_arch = "x86_64")]
fn erase_chars(n: usize) {
    for _ in 0..n {
        console_write(&[0x08]);
    }
}

/// Blocking line read with echo, backspace, and Up/Down arrow-key history
/// recall (bash/ssh-style — see `history.rs`), returned as a real
/// (heap-allocated, via the bump allocator) Ling string — the shell's
/// input primitive. Enter/Return ends the line without including it in
/// the returned string, matching a normal line-editor's behavior, and
/// pushes it into history (unless empty).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_read_line() -> u64 {
    let mut buf = [0u8; MAX_LINE];
    let mut len = 0usize;
    let mut hist_back = 0usize; // 0 = not currently browsing history
    loop {
        let c = keyboard::read_char();
        if c == b'\n' || c == b'\r' {
            console_write(b"\n");
            break;
        } else if c == 0x03 {
            // Ctrl+C: abort the line being typed, same as pressing Enter on
            // an empty prompt. There's no preemptible command execution in
            // this kernel yet (every shell command runs to completion before
            // the next `read_line`), so this only ever has something to
            // cancel while a line is still being typed.
            console_write(b"^C\n");
            len = 0;
            break;
        } else if c == keyboard::UP_ARROW {
            if let Some(entry) = history::get(hist_back + 1) {
                erase_chars(len);
                len = entry.len().min(MAX_LINE);
                buf[..len].copy_from_slice(&entry[..len]);
                console_write(&buf[..len]);
                hist_back += 1;
            }
        } else if c == keyboard::DOWN_ARROW {
            if hist_back > 0 {
                erase_chars(len);
                hist_back -= 1;
                if hist_back == 0 {
                    len = 0;
                } else if let Some(entry) = history::get(hist_back) {
                    len = entry.len().min(MAX_LINE);
                    buf[..len].copy_from_slice(&entry[..len]);
                    console_write(&buf[..len]);
                }
            }
        } else if c == 0x08 {
            if len > 0 {
                len -= 1;
                console_write(&[0x08]);
            }
        } else if len < MAX_LINE {
            buf[len] = c;
            len += 1;
            console_write(&[c]);
        }
    }
    if len > 0 {
        history::push(&buf[..len]);
    }
    strings::ling_str_new(buf.as_ptr(), len)
}

/// Blocking line read for graphics-mode UI (the WM, the graphics installer
/// front-end): same shape as `ling_kernel_read_line`, but echoes into the
/// framebuffer's back buffer at `(x, y)` via `font_unicode::draw_utf8_str`
/// instead of the VGA text console (which isn't the visible surface once a
/// linear framebuffer is in use — see `ling_kernel_init`'s doc for why
/// those are mutually exclusive on this kernel). Simplified relative to
/// `read_line`: no history recall (Up/Down arrows), since a one-off
/// hostname/setting field doesn't need it. Redraws the whole typed string
/// on every keystroke rather than tracking per-character pixel widths
/// incrementally -- simpler and correct for the short strings this is for,
/// at the cost of a full-line repaint per key.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_gui_read_line(x: u64, y: u64, fg: u64, bg: u64) -> u64 {
    let mut buf = [0u8; MAX_LINE];
    let mut len = 0usize;
    loop {
        let c = keyboard::read_char();
        if c == b'\n' || c == b'\r' {
            break;
        } else if c == 0x03 {
            len = 0;
            break;
        } else if c == 0x08 {
            if len > 0 {
                len -= 1;
            }
        } else if len < MAX_LINE && c >= 0x20 && c < 0x7F {
            buf[len] = c;
            len += 1;
        } else {
            continue;
        }
        // Blank a fixed-width field before redrawing -- MAX_LINE chars at
        // font8x8's 8px advance would overflow any reasonable screen, but
        // this field is for short strings (hostnames, package names); clear
        // enough width for ~40 characters, comfortably more than needed.
        framebuffer::back_fill_rect(x as u32, y as u32, 40 * 8, 16, bg as u32);
        font_unicode::draw_utf8_str(x as u32, y as u32, &buf[..len], fg as u32, bg as u32, false);
        framebuffer::present();
    }
    strings::ling_str_new(buf.as_ptr(), len)
}

/// Shared by `ling_kernel_gui_read_line_masked` and the confirmed-password
/// variant below -- reads one masked line at `(x, y)`, returning the raw
/// bytes and length rather than a boxed Ling string, so the confirmed
/// variant can compare two reads without round-tripping through the string
/// runtime.
#[cfg(target_arch = "x86_64")]
unsafe fn gui_read_masked_line_at(x: u32, y: u32, fg: u32, bg: u32) -> ([u8; MAX_LINE], usize) {
    let mut buf = [0u8; MAX_LINE];
    let mut len = 0usize;
    let stars = [b'*'; MAX_LINE];
    // Drop any scancodes buffered before this field got focus (a typematic
    // burst from a key held during logout) so they don't replay as password
    // characters.
    keyboard::drain();
    loop {
        let c = keyboard::read_char();
        if c == b'\n' || c == b'\r' {
            break;
        } else if c == 0x03 {
            len = 0;
            break;
        } else if c == 0x08 {
            if len > 0 {
                len -= 1;
            }
        } else if len < MAX_LINE && c >= 0x20 && c < 0x7F {
            buf[len] = c;
            len += 1;
        } else {
            continue;
        }
        framebuffer::back_fill_rect(x, y, 40 * 8, 16, bg);
        font_unicode::draw_utf8_str(x, y, &stars[..len], fg, bg, false);
        framebuffer::present();
    }
    (buf, len)
}

/// Like `ling_kernel_gui_read_line`, for password entry: echoes `*` instead
/// of the typed character. No masking-strength claims beyond "not shown on
/// screen" -- same real limitation as the text-mode version.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_gui_read_line_masked(x: u64, y: u64, fg: u64, bg: u64) -> u64 {
    let (buf, len) = gui_read_masked_line_at(x as u32, y as u32, fg as u32, bg as u32);
    strings::ling_str_new(buf.as_ptr(), len)
}

/// Read a password twice (input fields at `y1`/`y2`, an error line at
/// `err_y`) and retry -- internally, in a real loop -- until the two
/// entries match, rather than making the caller re-implement "type it
/// twice, check they're equal" with `.ling`'s own inability to hold a
/// retry loop's state across a rejected attempt. Labels ("Password:",
/// "Confirm password:") are the caller's job to draw once, since they
/// don't change between retries; this only owns the two input fields and
/// the error line.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_gui_read_password_confirmed(
    x: u64,
    y1: u64,
    y2: u64,
    err_y: u64,
    fg: u64,
    bg: u64,
    err_fg: u64,
) -> u64 {
    let (x, y1, y2, err_y) = (x as u32, y1 as u32, y2 as u32, err_y as u32);
    let (fg, bg, err_fg) = (fg as u32, bg as u32, err_fg as u32);
    loop {
        framebuffer::back_fill_rect(x, err_y, 600, 16, bg);
        framebuffer::present();
        let (pw1, len1) = gui_read_masked_line_at(x, y1, fg, bg);
        let (pw2, len2) = gui_read_masked_line_at(x, y2, fg, bg);
        if len1 == len2 && pw1[..len1] == pw2[..len2] {
            return strings::ling_str_new(pw1.as_ptr(), len1);
        }
        framebuffer::back_fill_rect(x, y1, 40 * 8, 16, bg);
        framebuffer::back_fill_rect(x, y2, 40 * 8, 16, bg);
        font_unicode::draw_utf8_str(
            x,
            err_y,
            b"Passwords didn't match -- try again.",
            err_fg,
            bg,
            false,
        );
        framebuffer::present();
    }
}

/// Shared by `ling_kernel_read_line_masked` and the confirmed-password
/// variant below -- see `gui_read_masked_line_at`'s doc for why this
/// returns raw bytes rather than a boxed Ling string.
#[cfg(target_arch = "x86_64")]
unsafe fn read_masked_line() -> ([u8; MAX_LINE], usize) {
    let mut buf = [0u8; MAX_LINE];
    let mut len = 0usize;
    keyboard::drain(); // see gui_read_masked_line_at: no pre-focus burst
    loop {
        let c = keyboard::read_char();
        if c == b'\n' || c == b'\r' {
            console_write(b"\n");
            break;
        } else if c == 0x03 {
            console_write(b"^C\n");
            len = 0;
            break;
        } else if c == 0x08 {
            if len > 0 {
                len -= 1;
                console_write(&[0x08]);
            }
        } else if c == keyboard::UP_ARROW || c == keyboard::DOWN_ARROW {
            // no history recall for password entry
        } else if len < MAX_LINE {
            buf[len] = c;
            len += 1;
            console_write(b"*");
        }
    }
    (buf, len)
}

/// Like `ling_kernel_read_line`, for password entry: echoes `*` instead of
/// the typed character, ignores Up/Down (no history recall — a typed
/// password should never be recoverable that way), and never pushes the
/// result into `history`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_read_line_masked() -> u64 {
    let (buf, len) = read_masked_line();
    strings::ling_str_new(buf.as_ptr(), len)
}

/// Text-mode counterpart to `ling_kernel_gui_read_password_confirmed`:
/// prompts "Password: "/"Confirm password: " itself (unlike the graphics
/// version, VGA text has no fixed-position field to redraw in place, so
/// this reprints the whole exchange on a retry rather than taking caller-
/// supplied coordinates), reads twice, retries until they match.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_read_line_masked_confirmed() -> u64 {
    loop {
        console_write(b"Password: ");
        let (pw1, len1) = read_masked_line();
        console_write(b"Confirm password: ");
        let (pw2, len2) = read_masked_line();
        if len1 == len2 && pw1[..len1] == pw2[..len2] {
            return strings::ling_str_new(pw1.as_ptr(), len1);
        }
        console_write(b"Passwords didn't match -- try again.\n");
    }
}

/// Print a heap-allocated Ling string (from a literal, concatenation,
/// `ling_kernel_read_line`, ...). NOT the same calling convention as
/// `ling_kernel_vga_write_str`, which expects a raw NUL-terminated
/// pointer — what a bare string-literal argument compiles to, not what a
/// real (length-prefixed, no NUL guarantee) `ling_str_*` value is. Mixing
/// the two up is a real footgun the names are meant to head off.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_print_lstr(s: u64) -> u64 {
    // `s` arrives already de-tagged (see `dynamic_to_raw` in ling-codegen)
    // — a raw pointer to the string's length-prefixed buffer, not the
    // NaN-boxed value `strings::bytes_of` expects.
    let bytes = strings::bytes_of_ptr(s as *mut u8);
    console_write(bytes);
    0
}

/// Blocking read of a single ASCII character from the console input (PS/2
/// keyboard on x86_64, PL011 UART RX on aarch64).
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_read_char() -> u64 {
    #[cfg(target_arch = "x86_64")]
    return keyboard::read_char() as u64;
    #[cfg(target_arch = "aarch64")]
    {
        loop {
            if let Some(c) = poll_input() {
                return c as u64;
            }
            arch::timer::delay_us(500);
        }
    }
}

/// Non-blocking poll of console input; returns 0 if nothing is waiting.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_kbd_poll_char() -> u64 {
    #[cfg(target_arch = "x86_64")]
    return keyboard::poll_char() as u64;
    #[cfg(target_arch = "aarch64")]
    return poll_input().unwrap_or(0) as u64;
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_panic(msg: u64) -> u64 {
    if msg != 0 {
        let ptr = msg as *const u8;
        let mut i = 0;
        loop {
            let c = ptr::read_volatile(ptr.add(i));
            if c == 0 {
                break;
            }
            i += 1;
        }
        let msg_str = core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr, i));
        kernel_panic(msg_str);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_init() -> u64 {
    init();
    0
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_cpuid(eax: u64, ecx: u64, out_ptr: u64, _unused: u64) -> u64 {
    let (a, b, c, d) = cpu::cpuid(eax as u32, ecx as u32);
    if out_ptr != 0 {
        let out = out_ptr as *mut u32;
        ptr::write_volatile(out, a);
        ptr::write_volatile(out.add(1), b);
        ptr::write_volatile(out.add(2), c);
        ptr::write_volatile(out.add(3), d);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn ling_kernel_asm_exec(ptr: u64, len: u64) -> u64 {
    let template =
        core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr as *const u8, len as usize));
    match template {
        #[cfg(target_arch = "x86_64")]
        "hlt" | "halt" => loop {
            cpu::halt();
        },
        #[cfg(target_arch = "aarch64")]
        "wfi" | "halt" => loop {
            cpu::halt();
        },
        #[cfg(target_arch = "aarch64")]
        "wfe" => {
            cpu::wfe();
            0
        },
        "cli" => {
            cpu::cli();
            0
        },
        "sti" => {
            cpu::sti();
            0
        },
        "nop" => {
            core::hint::spin_loop();
            0
        },
        "pause" => {
            core::hint::spin_loop();
            0
        },
        #[cfg(target_arch = "x86_64")]
        "int3" => {
            core::arch::asm!("int3");
            0
        },
        #[cfg(target_arch = "aarch64")]
        "brk" => {
            cpu::brk();
            0
        },
        _ => {
            console_write(b"ling_kernel_asm_exec: unknown template: ");
            console_write(template.as_bytes());
            console_write(b"\n");
            loop {
                cpu::halt();
            }
        },
    }
}

/// Bring up the e1000 NIC (see `drivers::net_e1000`'s module doc). Returns
/// 1 if a NIC was found and initialized, 0 if none is present (a normal
/// outcome, not an error -- not every machine has one this driver covers).
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_init() -> u64 {
    crate::drivers::bootscreen::stage(crate::drivers::bootscreen::NETWORK);
    // Intel AX201 Wi-Fi (staged bring-up; prints each stage, bounded waits).
    crate::drivers::iwlwifi::boot();
    // e1000 (VMs) if present, else the Intel I225/I226 (drivers::netdev).
    let up = crate::drivers::netdev::ensure_init();
    serial::write(crate::drivers::netdev::status_line().as_bytes());
    serial::write(b"\n");
    if !up {
        return 0;
    }
    let m = crate::drivers::netdev::mac();
    serial::write(b"net: MAC=");
    for (i, b) in m.iter().enumerate() {
        if i > 0 {
            serial::write(b":");
        }
        print_hex_byte(*b);
    }
    serial::write(b" link_up=");
    print_decimal(crate::drivers::netdev::link_up() as u64);
    serial::write(b"\n");
    // Learn our IP/mask/gateway/DNS from the network we're actually on. This
    // is what makes DNS resolve on a VirtualBox bridged/host-only adapter,
    // where the SLIRP-convention static fallbacks are wrong. Bounded and
    // best-effort: on failure the static fallback stays and plain QEMU still
    // works. No link (real NIC, no cable): skip DHCP's ~4s of timeouts.
    let dhcp_ok = if !crate::drivers::netdev::link_up() && netstack::static_config().is_none() {
        serial::write(b"net: no link -- DHCP skipped\n");
        false
    } else {
        netstack::dhcp_configure()
    };
    if dhcp_ok {
        let ip = crate::drivers::netdev::self_ip();
        let gw = crate::drivers::netdev::gateway_ip();
        let (d1, _) = netstack::dns_servers();
        serial::write(b"net: DHCP lease ip=");
        for (i, b) in ip.iter().enumerate() {
            if i > 0 {
                serial::write(b".");
            }
            print_decimal(*b as u64);
        }
        serial::write(b" gw=");
        for (i, b) in gw.iter().enumerate() {
            if i > 0 {
                serial::write(b".");
            }
            print_decimal(*b as u64);
        }
        serial::write(b" dns=");
        for (i, b) in d1.iter().enumerate() {
            if i > 0 {
                serial::write(b".");
            }
            print_decimal(*b as u64);
        }
        serial::write(b"\n");
    } else {
        // No DHCP (e.g. a QEMU socket/mcast peer-to-peer segment): fall back to
        // a MAC-derived static IP so two LingOS instances on the same segment
        // get distinct addresses instead of both defaulting to 10.0.2.15.
        netstack::apply_static_ip_from_mac();
        let ip = net_e1000::self_ip();
        serial::write(b"net: no DHCP -- static ip=");
        for (i, b) in ip.iter().enumerate() {
            if i > 0 {
                serial::write(b".");
            }
            print_decimal(*b as u64);
        }
        serial::write(b"\n");
    }
    // Note: bringing up the NIC deliberately does NOT ask about SSH-at-boot.
    // That first-boot question belongs to the installed/live system's boot
    // (call `ling_kernel_services_boot_configure` there), not to every
    // `net_init` -- the installer configures SSH explicitly via its own
    // prompt, and a second phantom prompt here would eat the first keystroke
    // of the installer's answer (it fires whenever `/services` is absent,
    // which is exactly a freshly-erased install target).
    1
}
/// First-boot service configuration: on a system with no `/services` yet, ask
/// (graphically) whether to start SSH at boot and persist the answer, then
/// report the SSH service state. Call this once from the live/installed boot
/// path (the desktop), NOT from `net_init` -- see that function for why.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_services_boot_configure() -> u64 {
    crate::drivers::bootscreen::stage(crate::drivers::bootscreen::SERVICES);
    services::boot_configure();
    0
}
/// Rescue/text-shell `sshd` command: listen once (30s) for an inbound SSH
/// connection, do the SSH-2.0 version exchange, and report the client's banner.
/// Proves TCP accept + identification works against a real `ssh` client; the
/// encrypted transport (KEX/cipher/auth) and a shell are the remaining stages
/// (see `drivers::sshd`). Returns 1 if a client connected, else 0.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sshd_serve() -> u64 {
    console_write(alloc::format!("sshd: listening on port {} for one connection (30s)...\n", crate::drivers::sshd::port()).as_bytes());
    match crate::drivers::sshd::serve(30_000_000) {
        Ok(()) => 1,
        Err(e) => {
            console_write(b"sshd: ");
            console_write(e.as_bytes());
            console_write(b"\n");
            0
        },
    }
}
/// Start the SSH server as a background task (idempotent). The desktop calls
/// this at boot when SSH is enabled, so an external `ssh` client can reach the
/// running system without anyone typing a command first.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sshd_start() -> u64 {
    crate::drivers::sshd::start();
    1
}
/// Switch the SSH + SFTP server on/off -- live AND persisted for every boot
/// (`startup::set`, one source of truth with Settings > Startup). The
/// console's `ssh-serve on|off`. Non-zero = on.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sshd_set(on: u64) -> u64 {
    crate::startup::set("ssh", on != 0);
    1
}
/// Is the SSH server running right now (listener up)?
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_sshd_running() -> u64 {
    crate::drivers::sshd::enabled() as u64
}
/// Whether the SSH server is marked to start at boot (lingfs `/services`,
/// written by the installer or the first-boot prompt). Lets the desktop decide
/// whether to `ling_kernel_sshd_start`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_services_ssh_enabled() -> u64 {
    if services::ssh_enabled() {
        1
    } else {
        0
    }
}
/// Start the Messenger background listener (idempotent). The desktop calls this
/// at boot so chats can be received even when the Messenger window is closed.
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_messenger_start() -> u64 {
    crate::drivers::messenger::start();
    // the last boot step on x86: 100%, then the greeter / desktop
    crate::drivers::bootscreen::finish();
    1
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_link_up() -> u64 {
    crate::drivers::netdev::link_up() as u64
}
/// One byte (0..5) of the NIC's real MAC address.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_mac_byte(i: u64) -> u64 {
    crate::drivers::netdev::mac().get(i as usize).copied().unwrap_or(0) as u64
}
/// One byte (0..3) of our current IPv4 address -- the DHCP lease if one was
/// obtained, else the static SLIRP fallback.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_self_ip_byte(i: u64) -> u64 {
    net_e1000::self_ip().get(i as usize).copied().unwrap_or(0) as u64
}
/// One byte (0..3) of our current default gateway -- the DHCP router option
/// if leased, else the static SLIRP fallback.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_gateway_ip_byte(i: u64) -> u64 {
    net_e1000::gateway_ip().get(i as usize).copied().unwrap_or(0) as u64
}
/// Hand-built ARP request/reply round trip, bypassing any IP stack --
/// see `net_e1000::arp_selftest`'s doc. Returns 1 and fills `out_mac_byte`-
/// queryable state on a real reply, 0 on timeout/no NIC.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_arp_selftest() -> u64 {
    if !crate::drivers::netdev::ensure_init() {
        return 0;
    }
    match crate::drivers::netdev::arp_selftest() {
        Some(mac) => {
            ARP_REPLY_MAC = mac;
            serial::write(b"net: ARP reply from ");
            for (i, b) in mac.iter().enumerate() {
                if i > 0 {
                    serial::write(b":");
                }
                print_hex_byte(*b);
            }
            serial::write(b"\n");
            1
        }
        None => {
            serial::write(b"net: ARP selftest: no reply\n");
            0
        }
    }
}
static mut ARP_REPLY_MAC: [u8; 6] = [0; 6];
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub unsafe extern "C" fn ling_kernel_net_arp_reply_mac_byte(i: u64) -> u64 {
    ARP_REPLY_MAC.get(i as usize).copied().unwrap_or(0) as u64
}

/// `2fa [status | setup | confirm <code> | off <code> | cancel]` on the Pi
/// console / Terminal window (the x86 terminal has its own in terminal.rs).
#[cfg(target_arch = "aarch64")]
fn console_2fa(arg: &str) {
    use crate::fs::twofa;
    let u = crate::fs::lingfs::current_user();
    let user = if u.is_empty() { "ling" } else { u };
    let (cmd, rest) = match arg.split_once(' ') {
        Some((c, r)) => (c, r.trim()),
        None => (arg, ""),
    };
    let say = |t: &str| {
        console_write(t.as_bytes());
        console_write(b"\n");
    };
    match cmd {
        "" | "status" => {
            if twofa::enabled(user) {
                say(&alloc::format!("2fa: on for {user} ({} recovery codes left)", twofa::recovery_left(user)));
            } else {
                say(&alloc::format!("2fa: off for {user} -- '2fa setup' turns it on (or Settings > Sign-in)"));
            }
        },
        "setup" => match twofa::begin(user) {
            Some((secret, _uri)) => {
                let mut spaced = alloc::string::String::new();
                for (i, ch) in secret.chars().enumerate() {
                    if i > 0 && i % 4 == 0 {
                        spaced.push(' ');
                    }
                    spaced.push(ch);
                }
                say("In your authenticator app choose 'enter a setup key' (Settings > Sign-in shows a QR code):");
                say(&alloc::format!("  account: LingOS {user}   key: {spaced}   (time-based, 6 digits)"));
                say("Then: 2fa confirm <the 6-digit code the app shows>");
                if !crate::clock::from_network() {
                    say("The clock is not set from the network: connect first, codes are time-based.");
                }
            },
            None => say("2fa: already on (2fa off <code> first), or storage is not writable"),
        },
        "confirm" => match twofa::confirm(user, rest) {
            Some(codes) => {
                say("2fa: on. Signing in now asks for a code after the password.");
                say("Recovery codes (each works once -- write them down, they are not shown again):");
                for c in codes {
                    say(&alloc::format!("  {c}"));
                }
            },
            None => say("2fa: that code did not match (or no setup pending) -- check the clock"),
        },
        "off" => say(if twofa::disable(user, rest) { "2fa: off" } else { "2fa: that code did not match" }),
        "cancel" => {
            twofa::cancel(user);
            say("2fa: setup cancelled");
        },
        _ => say("usage: 2fa [status | setup | confirm <code> | off <code> | cancel]"),
    }
}
