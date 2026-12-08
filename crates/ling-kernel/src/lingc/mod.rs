//! `ling run` inside LingOS: the Ling front end (lexer → parser → `use`
//! flattening → MIR lowering, generated no_std copies of the compiler's own
//! sources) plus a MIR interpreter over the kernel's app runtime. The same
//! language, builtins, graphics (`open_window`/`px_*`), input, files and DAW
//! calls that AOT-bundled apps get — on the Pi and on x86.

pub mod ast;
pub mod entry;
pub mod interp;
pub mod ir;
pub mod lexer;
pub mod lower;
pub mod modules;
pub mod parser;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Example programs (copies of the compiler's `examples/`, kept in `demos/`
/// inside this crate so the published crates.io package builds), baked into every
/// image so `ling run` has something to run before the SD card / network can
/// supply programs; each user's home gets a copy (`Scripts`, `Graphics`).
pub const EXAMPLES: &[(&str, &str)] = &[
    ("Scripts/fib.ling", include_str!("../../demos/fib.ling")),
    ("Graphics/spiral.ling", include_str!("../../demos/spiral.ling")),
    ("Graphics/gfx.ling", include_str!("../../demos/gfx.ling")),
];

/// `ling demo`: a built-in program exercising the whole pipeline (functions,
/// recursion, if/else, for/while, lists, indexing, strings, globals). Like
/// every Ling program it has top-level `fn`/`bind` items and a `main` block.
pub const DEMO: &str = "fn sq(n) { n * n }\n\
fn fib(n) { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }\n\
bind x = 9\n\
bind main = do {\n\
    print(\"ling running in LingOS\")\n\
    print(\"sq(\", x, \") = \", sq(x), \"   6 * 7 = \", 6 * 7)\n\
    bind xs = [3, 1, 4, 1, 5, 9]\n\
    print(\"list \", xs, \"  len \", len(xs), \"  xs[2] = \", xs[2])\n\
    bind s = \"Ling\" + \" \" + \"OS\"\n\
    print(s, \" has \", str_len(s), \" chars, upper \", str_upper(s))\n\
    for i in 0..6 { print(\"fib(\", i * 3, \") = \", fib(i * 3)) }\n\
    bind total = 0\n\
    bind i = 0\n\
    while i < 10 { bind total = total + i  bind i = i + 1 }\n\
    print(\"sum 0..9 = \", total)\n\
    if x > 4 { print(\"x is big\") } else { print(\"x is small\") }\n\
}\n";

/// Compile `source` (whose `use`s resolve against `dir`) to MIR.
pub fn compile(source: &str, dir: &str) -> Result<ir::MirProgram, String> {
    let ast = parser::parse(source)?;
    let flat = modules::flatten(&ast, dir)?;
    let flat = lower::dedup_items(flat);
    Ok(lower::lower_program_with(&flat, true))
}

/// The program `path` names: the file itself; a project folder's entry (its
/// `Ling.toml` `entry_os = "..."` when present -- the LingOS edition a
/// published package carries for exactly this runtime -- else `entry = "..."`,
/// else `main.ling` / `src/main.ling`, the layout lingfu packages install
/// with); or `<path>.ling`.
pub fn locate(path: &str) -> Option<String> {
    let p = path.trim_start_matches("./").trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    if modules::source_exists(p) {
        return Some(String::from(p));
    }
    if let Some(toml) = modules::read_source(&format!("{p}/Ling.toml")) {
        // Two passes: `entry_os` (the LingOS-shaped program) wins over the
        // desktop `entry` when a manifest carries both.
        for key in ["entry_os", "entry"] {
            for line in toml.lines() {
                if let Some(v) = line.trim().strip_prefix(key).and_then(|r| r.trim_start().strip_prefix('=')) {
                    let c = modules::join(p, v.trim().trim_matches('"'));
                    if modules::source_exists(&c) {
                        return Some(c);
                    }
                }
            }
        }
    }
    for c in [format!("{p}/main.ling"), format!("{p}/src/main.ling"), format!("{p}.ling")] {
        if modules::source_exists(&c) {
            return Some(c);
        }
    }
    None
}

/// Run a program's MIR to completion with its own globals, state store and
/// window (the caller's are put aside and restored), with `args` as its
/// command line. Returns the runtime error, if one stopped it.
pub fn run_program(prog: &ir::MirProgram, args: &[&str], root: &str) -> Option<String> {
    let owned: Vec<String> = args.iter().map(|a| String::from(*a)).collect();
    // The folder as a real path, resolved in the caller's scope: a program
    // found as `Programs/App/src/start.ling` from the home folder must keep its
    // files under `home/<user>/Programs/...`, not at the top of lingfs.
    let root = if root.is_empty() { String::new() } else { crate::vfs::resolve(root) };
    run_resolved(prog, &owned, &root)
}

/// [`run_program`] with its folder already a real path.
fn run_resolved(prog: &ir::MirProgram, owned: &[String], root: &str) -> Option<String> {
    let mut err = None;
    crate::lingapp::with_own_window(|| {
        // The program's relative file paths live beside it (`vfs`).
        if !root.is_empty() {
            crate::vfs::set_root(root);
        }
        crate::lingrt::run_isolated_with(|| {
            crate::lingrt::set_args(owned);
            // The interpreter reports its frames and constants as collector
            // roots (interp.rs), so the program collects at each present().
            let mut it = interp::Interp::new(prog);
            it.run();
            err = it.error.take();
            drop(it);
            0
        });
    });
    err
}

/// `ling run <path> [args]`: read, compile and run a program (see [`locate`]).
/// It runs on a stack of its own like a bundled app, so Alt+Tab and the title
/// bar's Minimize park it; running it again while it is parked goes back to it.
/// `Ok` when it ended well or was parked.
pub fn run_file(path: &str, args: &[&str]) -> Result<(), String> {
    let Some(found) = locate(path) else {
        return Err(format!("ling run: cannot find '{path}'"));
    };
    let app = format!("ling:{}", crate::vfs::resolve(&found));
    if crate::lingapp::resume_script(&app) {
        return Ok(());
    }
    let Some(src) = modules::read_source(&found) else {
        return Err(format!("ling run: cannot read '{found}'"));
    };
    let prog = compile(&src, modules::parent(&found)).map_err(|e| format!("{found}: {e}"))?;
    let mut argv: Vec<&str> = Vec::with_capacity(args.len() + 1);
    argv.push(&found);
    argv.extend_from_slice(args);
    if !crate::lingapp::can_run_script() {
        return match run_program(&prog, &argv, modules::parent(&found)) {
            None => Ok(()),
            Some(e) => Err(format!("ling run: {e}")),
        };
    }
    let owned: Vec<String> = argv.iter().map(|a| String::from(*a)).collect();
    let parent = modules::parent(&found);
    let root = if parent.is_empty() { String::new() } else { crate::vfs::resolve(parent) };
    match crate::lingapp::run_script(&app, alloc::boxed::Box::new(move || run_resolved(&prog, &owned, &root))) {
        None => Ok(()),
        Some(e) => Err(format!("ling run: {e}")),
    }
}

/// `ling eval <source>`: run a snippet (imports resolve against the root).
pub fn run_source(src: &str) -> Result<(), String> {
    let prog = compile(src, "")?;
    match run_program(&prog, &["eval"], "") {
        None => Ok(()),
        Some(e) => Err(format!("ling: {e}")),
    }
}
