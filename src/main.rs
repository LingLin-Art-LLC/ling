// src/main.rs — ling CLI entry point
use std::path::{Path, PathBuf};
use std::process::Command;

mod build_mobile;

/// True for any recognized Ling source-file extension — `.ling` plus the
/// localized single-glyph aliases lingfu scaffolds (`灵符.toml`'s entry is
/// `启.灵`, not `启.ling`). Keep in sync with `ling-fu/src/normalize.rs`'s
/// own list.
fn is_ling_source(name: &str) -> bool {
    name.ends_with(".ling")
        || name.ends_with(".灵")
        || name.ends_with(".霊")
        || name.ends_with(".령")
        || name.ends_with(".ลิง")
}

/// Release the GPU renderer in an orderly way, then exit with `code`. `process::exit` runs
/// thread-local destructors inside `ExitProcess`, where destroying a Vulkan device crashes.
fn exit_after_gpu_shutdown(code: i32) -> ! {
    ling::gfx::gpu_shutdown();
    std::process::exit(code);
}

fn main() {
    real_main();
    ling::gfx::gpu_shutdown();
}

fn real_main() {
    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(|s| s.as_str()) {
        Some("visualize") => {
            let file = args.get(2).map(|s| s.as_str()).unwrap_or_else(|| {
                eprintln!("Usage: ling visualize <file.ling>");
                std::process::exit(1);
            });
            let source = std::fs::read_to_string(file).unwrap_or_else(|e| {
                eprintln!("error reading '{}': {}", file, e);
                std::process::exit(1);
            });
            let program = ling::parser::parse(&source).unwrap_or_else(|e| {
                eprintln!("parse error: {}", e);
                std::process::exit(1);
            });
            print!("{}", ling::visualize::render(file, &program));
        },
        Some("run") => {
            // `--wasm` builds the file to a WebAssembly bundle, serves it
            // locally, and opens it in the browser to play.
            // The Cranelift JIT is the default backend; `--interp` opts into the
            // tree-walker (kept as the semantic reference / fallback).
            let wasm = args.iter().any(|a| a == "--wasm" || a == "--web");
            let use_interp = args.iter().any(|a| a == "--interp");
            // Escape hatch for pathological O2/O3 compile-time blowups (e.g. the
            // inliner splicing a many-call-site UI function back into a giant
            // caller, then LICM/vectorizer/unroll chewing on the result) — lets a
            // single file opt into a cheaper opt level without changing `ling
            // run`'s O3 default for everything else. --O0/--O1/--O2/--O3.
            let opt_override = args.iter().find_map(|a| match a.as_str() {
                "--O0" => Some(ling::core::OptimizationLevel::None),
                "--O1" => Some(ling::core::OptimizationLevel::O1),
                "--O2" => Some(ling::core::OptimizationLevel::O2),
                "--O3" => Some(ling::core::OptimizationLevel::O3),
                _ => None,
            });
            let file = args[2..]
                .iter()
                .map(|s| s.as_str())
                .find(|a| is_ling_source(a))
                .unwrap_or_else(|| {
                    eprintln!("Usage: ling run [--wasm|--interp|--O0|--O1|--O2|--O3] <file.ling>");
                    std::process::exit(1);
                });
            if wasm {
                run_wasm(file);
            } else if use_interp {
                run_file(file);
            } else {
                // Server programs (http_serve/lingtp_serve) run on the tree-walker:
                // their handlers are closures passed as call arguments, which the
                // Cranelift JIT currently lowers to Unit (known bug — JIT
                // closure-argument support). The interpreter is the semantic
                // reference and handles them correctly, and a web service is
                // I/O-bound anyway, so JIT throughput isn't the bottleneck.
                const SERVER_MARKERS: &[&str] = &[
                    "http_serve",
                    "เว็บเสิร์ฟ",
                    "سرویس_HTTP",
                    "قدّم_HTTP",
                    "הגש_HTTP",
                    "HTTP_سرو",
                    "lingtp_serve",
                ];
                let is_server = std::fs::read_to_string(file)
                    .map(|s| SERVER_MARKERS.iter().any(|m| s.contains(m)))
                    .unwrap_or(false);
                if is_server {
                    run_file(file);
                } else {
                    run_file_jit(file, opt_override);
                }
            }
        },

        Some("convert") => {
            // ling convert <asset> [-o out.ling] [--no-compression]
            std::process::exit(ling::convert::run(&args[1..]));
        },

        Some("ast") => {
            // ling ast [path] [--technical] [--artwork] [--ling] [--all] [--out <dir>]
            std::process::exit(run_ast(&args[2..]));
        },

        Some("build") => {
            let target = args.get(2).map(|s| s.as_str()).unwrap_or(".");
            let out = flag_value(&args, "--out").unwrap_or_else(|| "dist".into());
            let platforms = collect_platforms(&args);
            let icon = flag_value(&args, "--icon").map(PathBuf::from);
            let pack = args.iter().any(|a| a == "--pack");
            let aot = args.iter().any(|a| a == "--aot");
            run_build(target, &out, &platforms, icon, pack, aot);
        },
        Some(file) if is_ling_source(file) => run_file_jit(file, None),
        _ => {
            println!("ling {} — The Omniglot Systems Language", ling::VERSION);
            println!("Usage:");
            println!("  ling run <file.ling>                run using the Cranelift JIT backend (default)");
            println!(
                "  ling run --interp <file.ling>       run using the tree-walking interpreter"
            );
            println!("  ling run --wasm <file.ling>         build to WebAssembly, serve, open in browser");
            println!("  ling visualize <file.ling>          emit SVG AST to stdout");
            println!("  ling build <file.ling|dir> [opts]   compile to distributable");
            println!("    --out <dir>                       output folder (default: dist)");
            println!("    --platform <targets>              web win lin mac android ios all (comma-sep; android needs the Android SDK + NDK, ios a Mac with Xcode)");
            println!("    --icon <file.svg|png|ico>         app icon (overrides manifest icon)");
            println!(
                "    --pack                            embed [includes] resources into the exe"
            );
            println!("    --aot                             compile to native code via AOT");
            println!("  ling ast [path] [--technical|--artwork|--ling|--all]");
            println!(
                "                                      project-wide AST → SVG in ./AST/ (300 dpi)"
            );
            println!("  ling convert <asset> [opts]         transcode an asset → importable .ling");
            println!("    -o <out.ling>                     output path (default: <asset>.ling)");
            println!("    --no-compression                  emit plain arrays instead of blobs");
            println!("    (.gltf .glb .wav .ogg .flac .mid .svg .blend)");
        },
    }
}

fn run_file(path: &str) {
    let resolved = std::path::Path::new(path);
    if !resolved.exists() {
        eprintln!("[ling] error: file does not exist: {}", resolved.display());
        exit_after_gpu_shutdown(1);
    }

    let source = std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("error reading '{}': {}", path, e);
        exit_after_gpu_shutdown(1);
    });

    let lang = ling::detect_language(&source);
    if lang != "English" {
        eprintln!("[detected language: {}]", lang);
    }
    let src_dir = resolved.parent().map(|p| p.to_path_buf());
    if let Err(e) = ling::run_named(&source, src_dir, Some(path)) {
        eprintln!("{e}");
        exit_after_gpu_shutdown(1);
    }
}

fn run_file_jit(path: &str, opt_override: Option<ling::core::OptimizationLevel>) {
    let resolved = std::path::Path::new(path);
    if !resolved.exists() {
        eprintln!("[ling] error: file does not exist: {}", resolved.display());
        exit_after_gpu_shutdown(1);
    }

    let source = std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("error reading '{}': {}", path, e);
        exit_after_gpu_shutdown(1);
    });

    let lang = ling::detect_language(&source);
    if lang != "English" {
        eprintln!("[detected language: {}]", lang);
    }

    // A program with no entry point is a library; let the interpreter run it so
    // it emits the same "no entry point" diagnostic the user expects.
    let has_entry = ling::parser::parse(&source)
        .map(|p| ling::entry::entry_name(&p.items).is_some())
        .unwrap_or(true);
    if !has_entry {
        let src_dir = resolved.parent().map(|p| p.to_path_buf());
        if let Err(e) = ling::run_named(&source, src_dir, Some(path)) {
            eprintln!("{e}");
            exit_after_gpu_shutdown(1);
        }
        return;
    }

    use ling::CompilerConfig;
    // O3 turns on the already-implemented inliner/LICM/tail-call-opt/loop
    // passes (crates/ling-mir/src/optimizations/) that `ling build --aot`
    // already uses — `ling run`'s default used to leave them off entirely
    // (OptimizationLevel::None), so every JIT run paid full call overhead on
    // every helper-function call and skipped loop-invariant hoisting.
    let config = CompilerConfig {
        optimization: opt_override.unwrap_or(ling::core::OptimizationLevel::O3),
    };
    let compiler = ling::LingCompiler::new(config);
    if let Err(e) = compiler.compile_and_run_jit(path) {
        use ling::core::LingError;
        match e {
            // Invalid program — render the same diagnostic the interpreter does.
            LingError::Parse(m) => {
                let out_lang = ling::diag::OutputLang::from_env();
                eprintln!(
                    "{}",
                    ling::diag::render_parse(&m, &source, Some(path), out_lang)
                );
                exit_after_gpu_shutdown(1);
            },
            // The JIT executed and failed mid-run; output may already be on screen.
            LingError::Mir(m) => {
                eprintln!("{m}");
                exit_after_gpu_shutdown(1);
            },
            // The JIT could not compile this program (an unsupported construct).
            // Nothing ran yet, so fall back to the full-language tree-walker.
            _ => {
                let src_dir = resolved.parent().map(|p| p.to_path_buf());
                if let Err(e) = ling::run_named(&source, src_dir, Some(path)) {
                    eprintln!("{e}");
                    exit_after_gpu_shutdown(1);
                }
            },
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// AST visualisation — `ling ast`
// ═══════════════════════════════════════════════════════════════════════════════

/// `ling ast [path] [--technical|--artwork|--ling|--all] [--out <dir>]`
///
/// Treats the whole project (a directory of `.ling` files, or a single file) as
/// one program while preserving file scope, then writes the requested SVG
/// style(s) to `<out>/` (default `./AST/`). Returns a process exit code.
fn run_ast(args: &[String]) -> i32 {
    use ling::astviz::AstStyle;

    let out_dir = flag_value(&Vec::from(args), "--out").unwrap_or_else(|| "AST".into());
    let mut styles: Vec<AstStyle> = Vec::new();
    let all = args.iter().any(|a| a == "--all");
    if all || args.iter().any(|a| a == "--technical") {
        styles.push(AstStyle::Technical);
    }
    if all || args.iter().any(|a| a == "--artwork") {
        styles.push(AstStyle::Artwork);
    }
    if all || args.iter().any(|a| a == "--ling") {
        styles.push(AstStyle::Ling);
    }
    if styles.is_empty() {
        // No style flag → produce all three.
        styles = vec![AstStyle::Technical, AstStyle::Artwork, AstStyle::Ling];
    }

    // First non-flag argument is the path (skipping the --out value); default ".".
    let path = pick_ast_path(args).unwrap_or_else(|| ".".into());

    let (proj_name, files) = gather_project(&path);
    if files.is_empty() {
        eprintln!("ling ast: no parseable .ling files found in '{path}'");
        return 1;
    }

    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("ling ast: cannot create '{out_dir}': {e}");
        return 1;
    }

    let n_fns: usize = files
        .iter()
        .map(|(_, p)| {
            p.items
                .iter()
                .filter(|i| matches!(i, ling::parser::ast::Item::Fn(_)))
                .count()
        })
        .sum();
    println!(
        "ling ast: '{proj_name}' — {} file(s), {n_fns} fn(s)",
        files.len()
    );

    for style in &styles {
        let svg = ling::astviz::render(*style, &proj_name, &files);
        let dst = std::path::Path::new(&out_dir).join(format!("{proj_name}.{}.svg", style.slug()));
        match std::fs::write(&dst, svg.as_bytes()) {
            Ok(()) => println!("  ✓ {}", dst.display()),
            Err(e) => {
                eprintln!("  ✗ {}: {e}", dst.display());
                return 1;
            },
        }
    }
    0
}

/// First non-flag argument that is not the value of `--out`.
fn pick_ast_path(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--out" {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a.clone());
    }
    None
}

/// Gather the project as `(project_name, [(file_label, Program)])`. A directory is
/// walked recursively (skipping build/output trees); a single file yields one entry.
/// Files that fail to parse are skipped with a warning.
fn gather_project(path: &str) -> (String, Vec<(String, ling::parser::ast::Program)>) {
    let p = Path::new(path);
    let mut files = Vec::new();

    if p.is_file() {
        let name = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "program".into());
        if let Some(prog) = parse_one(p) {
            files.push((
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                prog,
            ));
        }
        return (sanitise_name(&name), files);
    }

    // Directory: recurse for .ling files.
    let mut paths = Vec::new();
    collect_ling_files(p, &mut paths);
    paths.sort();
    let base = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    for fp in &paths {
        if let Some(prog) = parse_one(fp) {
            let label = fp
                .strip_prefix(&base)
                .unwrap_or(fp)
                .to_string_lossy()
                .into_owned();
            files.push((label, prog));
        }
    }
    let proj = p
        .canonicalize()
        .ok()
        .and_then(|c| c.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "project".into());
    (sanitise_name(&proj), files)
}

fn parse_one(path: &Path) -> Option<ling::parser::ast::Program> {
    let src = std::fs::read_to_string(path).ok()?;
    match ling::parser::parse(&src) {
        Ok(prog) => Some(prog),
        Err(e) => {
            eprintln!("  [skip] {}: parse error: {e}", path.display());
            None
        },
    }
}

fn collect_ling_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else { continue };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_dir() {
            if name.starts_with('.')
                || matches!(
                    name.as_ref(),
                    "灵碑" | "target" | "dist" | "node_modules" | "AST"
                )
            {
                continue;
            }
            collect_ling_files(&path, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("ling" | "灵" | "霊" | "령" | "ลิง")
        ) {
            out.push(path);
        }
    }
}

// ── arg helpers ───────────────────────────────────────────────────────────────

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn collect_platforms(args: &[String]) -> Vec<String> {
    let mut platforms: Vec<String> = args
        .windows(2)
        .filter(|w| w[0] == "--platform")
        .flat_map(|w| {
            w[1].split(',')
                .map(|s| s.trim().to_lowercase())
                .collect::<Vec<_>>()
        })
        .collect();
    // Expand "all"
    if platforms.iter().any(|p| p == "all") {
        return vec!["win".into(), "lin".into(), "mac".into(), "web".into()];
    }
    // Empty is returned as-is: run_build fills in the manifest's `targets`, or the host
    // platform plus web when the manifest names none.
    platforms
}

fn native_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "macos") {
        "mac"
    } else {
        "lin"
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Project discovery
// ═══════════════════════════════════════════════════════════════════════════════

/// Whether this is a graphical/windowed program (not headless).
#[derive(Debug, Clone, PartialEq)]
enum ProjKind {
    Bin,
    Web,
    Game,
    Ui,
    Ai,
    Crypto,
    Lib,
    Polyglot,
    Kernel,
}

impl ProjKind {
    #[allow(dead_code)]
    fn default_platforms(&self) -> Vec<&'static str> {
        match self {
            ProjKind::Web => vec!["web"],
            _ => vec![native_platform(), "web"],
        }
    }
}

/// One `[app.<name>]` section of a kernel manifest.
#[derive(Clone)]
struct BundleApp {
    name: String,
    entry: PathBuf,
    root: PathBuf,
    includes: Vec<String>,
}

#[derive(Clone)]
struct LingProject {
    name: String,
    version: String,
    kind: ProjKind,
    entry: PathBuf,        // absolute path to the entry .ling file
    source_dir: PathBuf,   // directory that contains the .ling sources
    build_dir: PathBuf,    // where the temp Rust build project lives
    icon: Option<PathBuf>, // app icon source from the manifest (svg/png/ico)
    includes: Vec<String>, // resource globs from the manifest [includes] block
    /// `embed_root = "<dir>"` (kernel targets): the directory `includes` globs
    /// resolve against, and that embedded file names are relative to — e.g. the
    /// app folder for a kernel that runs an app living elsewhere, so the app's
    /// own relative paths (`assets/font.ttf`) find its embedded files.
    embed_root: Option<PathBuf>,
    /// `kernel_app = "<name>"` (Raspberry Pi kernel targets): instead of running
    /// the entry program as the whole kernel, boot LingOS (console, USB, setup)
    /// and offer the program as a built-in app of that name, started from the console.
    kernel_app: Option<String>,
    /// `packs = true` (the x86 desktop): every app's files in a pack of its own, next to the kernel
    packs: bool,
    /// `bundle_app = "<name>:<path/to/main.ling>"` (kernel targets): compile a
    /// second program into the image as a built-in app (its own object, local
    /// symbols, entry `__ling_app_<name>`) next to the entry program — e.g.
    /// LingStationX inside the x86 desktop, launched from the Applications menu.
    bundle_app: Option<(String, PathBuf)>,
    /// `[app.<name>]` sections (kernel targets): more programs compiled into
    /// the image as built-in apps, each with its own object, embed root and
    /// `includes` (embedded as `apps/<name>/<rel>`) -- the studio image that
    /// bundles LingStationX, LingDev, LingModeler and Horizon together.
    bundle_apps: Vec<BundleApp>,
    /// `[project] graphics = true` (kernel targets only): request a
    /// Multiboot2 linear framebuffer instead of leaving VGA in text mode
    /// (see `ling-kernel`'s `request_framebuffer` Cargo feature). Off by
    /// default — enabling it for a target with no framebuffer-based
    /// renderer would blank the screen (confirmed the hard way once).
    graphics: bool,
    /// `entry_os = "<path>"`: the entry used for the LingOS targets (kernel, rpi,
    /// lingos) instead of `entry` — an app whose desktop entry `use`s the desktop
    /// platform layer can name its LingOS twin (e.g. `ling/main_os.ling`).
    entry_os: Option<PathBuf>,
    /// `portable = "<dir>"`: desktop builds (win / lin / mac) get the portable
    /// launcher — the exe runs `<dir>/<entry>` on the interpreter from the folder
    /// next to it (copied there by `includes`), so multi-folder apps whose modules
    /// `use "sub/..."` keep their layout. Same as setting LING_APP_INTERP=<dir>.
    portable: Option<String>,
    /// `includes_os = [...]`: the resources embedded by the LingOS targets instead of
    /// `includes` (a kernel image should not carry a desktop build's music folder).
    includes_os: Option<Vec<String>>,
    /// `pack = true`: embed the entry and every `includes` resource inside the exe, so the
    /// build is one self-contained file with no loose, editable `.ling` beside it (they are
    /// unpacked to a temp cache at launch). Same as passing `--pack` on the build command.
    pack: bool,
    /// `targets = ["win", "lingos", ...]`: the platforms a bare `ling build` (no `--platform`)
    /// produces. Empty falls back to the host platform plus web.
    targets: Vec<String>,
    /// `ling-features = ["web", ...]`: Cargo features of the `ling` crate to turn on in the
    /// built native exe (win / lin / mac). Needed when the program uses builtins a feature
    /// gates — e.g. `web` compiles in the sqlite builtins (`db_open`/`db_exec`/`db_query`),
    /// without which those calls fail at runtime with "unknown function 'db_open'". Merged
    /// with the LING_APP_FEATURES env var. Ignored by LingOS/kernel targets.
    ling_features: Vec<String>,
    /// `ling-features-<platform> = [...]` (win / lin / mac / macarm / pios): replaces
    /// `ling-features` for that one platform. `[]` means none. A feature such as `web` drags in
    /// dozens of extra crates (HTTP, video decode, audio out), which an offline or minimal
    /// machine may never have downloaded, so a platform that does not use it can opt out.
    /// Keyed by `NativePlatform::dir_name`.
    ling_features_per: Vec<(String, Vec<String>)>,
    /// The manifest's text (empty for a bare `.ling` file): read again by the platform
    /// builders that have keys of their own (`android-*`, see build_mobile.rs).
    manifest_text: String,
}

impl LingProject {
    /// The `ling` crate features to build `p` with: its own override if the manifest has one,
    /// else the manifest-wide `ling-features`.
    fn ling_features_for(&self, p: NativePlatform) -> &[String] {
        self.ling_features_per
            .iter()
            .find(|(d, _)| d == p.dir_name())
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&self.ling_features)
    }
}

fn discover_project(target: &str) -> LingProject {
    let raw = Path::new(target);
    let path = raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf());

    if path.is_file() {
        // Single .ling file
        let name = sanitise_name(&path.file_stem().unwrap_or_default().to_string_lossy());
        let source_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let build_dir = source_dir.join(".ling-build").join(&name);
        LingProject {
            name,
            version: "0.1.0".into(),
            kind: ProjKind::Bin,
            entry: path,
            source_dir,
            build_dir,
            icon: None,
            includes: Vec::new(),
            embed_root: None,
            kernel_app: None,
            packs: false,
            bundle_app: None,
            bundle_apps: Vec::new(),
            graphics: false,
            entry_os: None,
            portable: None,
            includes_os: None,
            pack: false,
            targets: Vec::new(),
            ling_features: Vec::new(),
            ling_features_per: Vec::new(),
            manifest_text: String::new(),
        }
    } else if path.is_dir() {
        // ling-fu project: 灵符.toml or ลิงฟู.toml
        let lf = path.join("灵符.toml");
        let lf_th = path.join("ลิงฟู.toml");
        if lf.exists() {
            return parse_lingfu_toml(&lf, &path);
        }
        if lf_th.exists() {
            return parse_lingfu_toml(&lf_th, &path);
        }

        // Simple project: Ling.toml
        let lt = path.join("Ling.toml");
        if lt.exists() {
            return parse_ling_toml(&lt, &path);
        }

        // Bare directory: auto-detect entry
        let entry = auto_entry(&path).unwrap_or_else(|| {
            eprintln!("error: no .ling file found in '{}'", path.display());
            std::process::exit(1);
        });
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app".into());
        let build_dir = path.join(".ling-build").join(&name);
        LingProject {
            name,
            version: "0.1.0".into(),
            kind: ProjKind::Bin,
            entry,
            source_dir: path,
            build_dir,
            icon: None,
            includes: Vec::new(),
            embed_root: None,
            kernel_app: None,
            packs: false,
            bundle_app: None,
            bundle_apps: Vec::new(),
            graphics: false,
            entry_os: None,
            portable: None,
            includes_os: None,
            pack: false,
            targets: Vec::new(),
            ling_features: Vec::new(),
            ling_features_per: Vec::new(),
            manifest_text: String::new(),
        }
    } else {
        eprintln!("error: '{}' is not a .ling file or directory", target);
        std::process::exit(1);
    }
}

/// Parse a ling-fu `灵符.toml` manifest.
/// Expected shape:
///   [灵符]
///   名 = "my-app"
///   型 = "bin"
///   版 = "0.1.0"
fn parse_lingfu_toml(toml: &Path, base: &Path) -> LingProject {
    let text = std::fs::read_to_string(toml).unwrap_or_else(|e| {
        eprintln!("read 灵符.toml: {e}");
        std::process::exit(1);
    });

    let mut name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());
    let mut version = "0.1.0".into();
    let mut kind = ProjKind::Bin;
    let mut icon: Option<PathBuf> = None;

    for line in text.lines() {
        let line = line.trim();
        // 名 = "value"  or  名 = value
        if let Some(v) = toml_kv(line, "名") {
            name = sanitise_name(&v);
        }
        if let Some(v) = toml_kv(line, "版") {
            version = v;
        }
        if let Some(v) = toml_kv(line, "型") {
            kind = parse_kind(&v);
        }
        // 图标 = "logo.svg"  (also accept the English `icon`), relative to project root.
        if let Some(v) = toml_kv(line, "图标").or_else(|| toml_kv(line, "icon")) {
            icon = Some(base.join(v));
        }
    }

    // Entry point: 灵源/启.灵 or ต้นกำเนิด/เริ่ม.ลิง (ling-fu convention)
    let entry = [
        "ต้นกำเนิด/เริ่ม.ลิง",
        "เริ่ม.ลิง",
        "灵源/启.灵",
        "灵源/main.ling",
        "main.ling",
    ]
    .iter()
    .map(|p| base.join(p))
    .find(|p| p.exists())
    .unwrap_or_else(|| {
        auto_entry(base).unwrap_or_else(|| {
            eprintln!("error: cannot find entry point for project '{}'", name);
            std::process::exit(1);
        })
    });

    let source_dir = base.to_path_buf();
    // ling-fu uses 灵碑/ for build artifacts
    let build_dir = base.join("灵碑").join(&name);
    let includes = parse_includes(&text);
    LingProject {
        name,
        version,
        kind,
        entry,
        source_dir,
        build_dir,
        icon,
        includes,
        embed_root: None,
        kernel_app: None,
        packs: false,
        bundle_app: None,
        bundle_apps: Vec::new(),
        graphics: false,
        entry_os: None,
        portable: None,
        includes_os: None,
        pack: false,
        targets: parse_targets(&text),
        ling_features: parse_ling_features(&text),
        ling_features_per: parse_ling_features_per(&text),
        manifest_text: text.clone(),
    }
}

/// Parse a simple English-key `Ling.toml`.
/// [project]
/// name = "my-app"
/// version = "0.1.0"
/// entry = "main.ling"
/// kind = "bin"
fn parse_ling_toml(toml: &Path, base: &Path) -> LingProject {
    let text = std::fs::read_to_string(toml).unwrap_or_else(|e| {
        eprintln!("read Ling.toml: {e}");
        std::process::exit(1);
    });

    let mut name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());
    let mut version = "0.1.0".to_string();
    let mut entry_name = "main.ling".to_string();
    let mut kind = ProjKind::Bin;
    let mut icon: Option<PathBuf> = None;
    let mut graphics = false;
    let mut embed_root: Option<PathBuf> = None;
    let mut kernel_app: Option<String> = None;
    let mut packs = false;
    let mut bundle_app: Option<(String, PathBuf)> = None;
    let mut entry_os: Option<PathBuf> = None;
    let mut portable: Option<String> = None;
    let mut pack = false;
    let mut in_app = false;

    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_app = line.starts_with("[app.");
            continue;
        }
        if in_app {
            continue;
        }
        if let Some(v) = toml_kv(line, "name") {
            name = sanitise_name(&v);
        }
        if let Some(v) = toml_kv(line, "version") {
            version = v;
        }
        if let Some(v) = toml_kv(line, "entry") {
            entry_name = v;
        }
        if let Some(v) = toml_kv(line, "kind") {
            kind = parse_kind(&v);
        }
        // icon = "images/logo.svg"  (svg/png/ico), relative to the project root.
        if let Some(v) = toml_kv(line, "icon") {
            icon = Some(base.join(v));
        }
        // graphics = true (kernel targets only) -- request a Multiboot2
        // linear framebuffer instead of VGA text mode.
        if let Some(v) = toml_kv(line, "graphics") {
            graphics = v == "true";
        }
        // embed_root = "../app" (kernel targets): where `includes` resolve and
        // what embedded file names are relative to.
        if let Some(v) = toml_kv(line, "embed_root") {
            embed_root = Some(base.join(v));
        }
        if let Some(v) = toml_kv(line, "packs") {
            packs = v == "true";
        }
        if let Some(v) = toml_kv(line, "kernel_app") {
            kernel_app = Some(v.to_string());
        }
        if let Some(v) = toml_kv(line, "bundle_app") {
            if let Some((name, path)) = v.split_once(':') {
                bundle_app = Some((name.trim().to_string(), base.join(path.trim())));
            }
        }
        if let Some(v) = toml_kv(line, "entry_os") {
            entry_os = Some(base.join(v));
        }
        if let Some(v) = toml_kv(line, "portable") {
            portable = Some(v.trim_matches('/').to_string());
        }
        if let Some(v) = toml_kv(line, "pack") {
            pack = v == "true";
        }
    }

    let entry = base.join(&entry_name);
    if !entry.exists() {
        eprintln!("error: entry '{}' not found", entry.display());
        std::process::exit(1);
    }
    let build_dir = base.join(".ling-build").join(&name);
    let includes = parse_includes(&text);
    let bundle_apps = parse_bundle_apps(&text, base);
    LingProject {
        name,
        version,
        kind,
        entry,
        source_dir: base.to_path_buf(),
        build_dir,
        icon,
        includes,
        embed_root,
        kernel_app,
        packs,
        bundle_app,
        bundle_apps,
        graphics,
        entry_os,
        portable,
        includes_os: parse_includes_os(&text),
        pack,
        targets: parse_targets(&text),
        ling_features: parse_ling_features(&text),
        ling_features_per: parse_ling_features_per(&text),
        manifest_text: text.clone(),
    }
}

fn auto_entry(dir: &Path) -> Option<PathBuf> {
    for name in &["main.ling", "start.ling", "启.灵", "เริ่ม.ลิง"] {
        let p = dir.join(name);
        if p.exists() {
            return Some(p);
        }
    }
    // Try source sub-directory (ling-fu: 灵源/ or ต้นกำเนิด/)
    for subdir in &["ต้นกำเนิด", "灵源", "src"] {
        let sub = dir.join(subdir);
        if sub.is_dir() {
            if let Some(e) = auto_entry(&sub) {
                return Some(e);
            }
        }
    }
    // Fall back to any .ling file
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "ling"))
        .map(|e| e.path())
}

fn parse_kind(s: &str) -> ProjKind {
    match s.to_lowercase().as_str() {
        "web" | "网灵" => ProjKind::Web,
        "game" | "游灵" => ProjKind::Game,
        "ui" | "显灵" => ProjKind::Ui,
        "ai" | "智灵" => ProjKind::Ai,
        "crypto" | "密灵" => ProjKind::Crypto,
        "lib" | "共修" => ProjKind::Lib,
        "polyglot" | "万言" => ProjKind::Polyglot,
        "kernel" | "内核" => ProjKind::Kernel,
        _ => ProjKind::Bin,
    }
}

fn toml_kv(line: &str, key: &str) -> Option<String> {
    // key = "value"  or  key = value  (key may be unicode)
    let pat = format!("{key} =");
    if !line.starts_with(&pat) {
        return None;
    }
    let v = line[pat.len()..].trim().trim_matches('"').to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

fn sanitise_name(s: &str) -> String {
    // Cargo package names: alphanumeric + hyphen/underscore, must not start with a digit
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let out = out.trim_matches('-').to_string();
    let out = if out.is_empty() { "app".into() } else { out };
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("r{}", out)
    } else {
        out
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Build orchestration
// ═══════════════════════════════════════════════════════════════════════════════

fn run_build(
    target: &str,
    out: &str,
    platforms: &[String],
    icon_override: Option<PathBuf>,
    pack: bool,
    aot: bool,
) {
    let project = discover_project(target);
    println!(
        "Building '{}' v{} ({:?})",
        project.name, project.version, project.kind
    );

    std::fs::create_dir_all(out).unwrap_or_else(|e| {
        eprintln!("create dist dir '{}': {e}", out);
        std::process::exit(1);
    });

    // An explicit --platform wins. Otherwise build the manifest's `targets`, falling back to
    // the host platform plus web when it declares none.
    let resolved: Vec<String> = if !platforms.is_empty() {
        platforms.to_vec()
    } else if !project.targets.is_empty() {
        project.targets.clone()
    } else {
        vec![native_platform().into(), "web".into()]
    };
    if platforms.is_empty() && !project.targets.is_empty() {
        println!("  targets (from manifest): {}", resolved.join(", "));
    }

    let icon = icon_override.as_deref();
    // Manifest-driven `targets` may declare the project's FULL release set
    // (win + lin + mac + ...), more than one host can build: OS-native targets
    // the current host can't produce (and `cross` isn't installed) are skipped
    // with a note instead of aborting the whole list, so a bare `ling build .`
    // yields what it can locally and CI builds the rest on its own runners.
    // An explicit --platform stays strict and still fails loudly.
    let from_manifest = platforms.is_empty();
    let skip_foreign = |p: NativePlatform| -> bool {
        if from_manifest && !p.is_current_host() && !has_cross() {
            println!(
                "  [{}] skipped: needs a {} host or `cross` (your CI release workflow builds it)",
                p.dir_name(),
                p.dir_name()
            );
            true
        } else {
            false
        }
    };
    for platform in &resolved {
        match platform.as_str() {
            "web" => build_web(&project, out),
            "android" | "apk" => build_mobile::build_android(&project, out, icon),
            "ios" | "iphone" | "ipad" | "ipa" => build_mobile::build_ios(&project, out, icon),
            "win" | "windows" => {
                if !skip_foreign(NativePlatform::Windows) {
                    build_native(&project, out, NativePlatform::Windows, icon, pack, aot)
                }
            },
            "lin" | "linux" => {
                if !skip_foreign(NativePlatform::Linux) {
                    build_native(&project, out, NativePlatform::Linux, icon, pack, aot)
                }
            },
            "mac" | "macos" | "darwin" => {
                if !skip_foreign(NativePlatform::Mac) {
                    build_native(&project, out, NativePlatform::Mac, icon, pack, aot)
                }
            },
            "macarm" | "mac-arm" | "mac-arm64" | "macos-arm64" | "apple-silicon" => {
                if !skip_foreign(NativePlatform::MacArm) {
                    build_native(&project, out, NativePlatform::MacArm, icon, pack, aot)
                }
            },
            // LingOS targets (kernel images and userland apps) are the `os` profile.
            #[cfg(not(feature = "os"))]
            "kernel" | "bare" | "rpi" | "raspberrypi" | "lingos" | "app" | "apps" | "lingos-rpi"
            | "apps-rpi" | "app-rpi" => {
                eprintln!(
                    "platform '{platform}' needs the `os` profile, which this build of ling leaves out (reinstall with: cargo install ling-lang --features os, or the default full install)"
                );
                std::process::exit(1);
            },
            #[cfg(feature = "os")]
            "kernel" | "bare" => {
                build_native(&project, out, NativePlatform::BareMetal, icon, pack, aot)
            },
            #[cfg(feature = "os")]
            "rpi" | "raspberrypi" => {
                build_native(&project, out, NativePlatform::Rpi, icon, pack, aot)
            },
            "pios" | "pi" | "raspios" | "linux-arm64" | "linarm" | "arm64" => {
                if !skip_foreign(NativePlatform::PiOs) {
                    build_native(&project, out, NativePlatform::PiOs, icon, pack, aot)
                }
            },
            #[cfg(feature = "os")]
            "lingos" | "app" | "apps" => {
                build_native(&project, out, NativePlatform::Lingos, icon, pack, aot)
            },
            #[cfg(feature = "os")]
            "lingos-rpi" | "apps-rpi" | "app-rpi" => {
                build_native(&project, out, NativePlatform::LingosRpi, icon, pack, aot)
            },
            other => {
                eprintln!(
                    "unknown platform '{}' — use web|win|lin|mac|macarm|pios|android|ios|kernel|rpi|lingos|all",
                    other
                );
                std::process::exit(1);
            },
        }
    }

    println!("\nOutputs written to: {out}/");
}

// ── Web build ─────────────────────────────────────────────────────────────────

fn build_web(project: &LingProject, out: &str) {
    println!("  [web] building WebGL bundle…");

    // Delegate to `lingc webgl` — it lives next to this binary.
    let lingc = sibling_binary("lingc");
    let web_out = Path::new(out).join("web");

    // lingc webgl <entry.ling> --out <dist/web>
    let status = Command::new(&lingc)
        .arg("webgl")
        .arg(&project.entry)
        .arg("--out")
        .arg(&web_out)
        .status()
        .unwrap_or_else(|e| {
            eprintln!("  lingc not found ({e}). Build lingc first: cargo build --bin lingc");
            std::process::exit(1);
        });

    if !status.success() {
        eprintln!("  [web] build failed");
        std::process::exit(1);
    }
    println!("  [web] → {}/web/", out);
}

// ── `ling run --wasm` — build to WebAssembly, serve, and open in the browser ──

fn run_wasm(file: &str) {
    if !Path::new(file).exists() {
        eprintln!("[ling] error: file does not exist: {file}");
        std::process::exit(1);
    }

    // 1. Build the WebGL/WASM bundle next to the source (reuses `lingc webgl`).
    let out = std::env::temp_dir().join(format!("ling-wasm-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&out);
    let lingc = sibling_binary("lingc");
    println!("[ling] building WebAssembly bundle (first run compiles the runtime, ~1 min)…");
    let status = Command::new(&lingc)
        .arg("webgl")
        .arg(file)
        .arg("--out")
        .arg(&out)
        .status()
        .unwrap_or_else(|e| {
            eprintln!("[ling] lingc not found ({e}); build it first: cargo build --bin lingc");
            std::process::exit(1);
        });
    if !status.success() {
        eprintln!("[ling] wasm build failed");
        std::process::exit(1);
    }

    // 2. Serve the folder locally and open the browser.
    serve_and_open(&out);
}

/// Minimal static file server (no deps) — serves `root` and opens the browser.
/// Blocks until Ctrl+C. WASM is served as `application/wasm` so the browser can
/// stream-compile it.
fn serve_and_open(root: &Path) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:8080")
        .or_else(|_| TcpListener::bind("127.0.0.1:0"))
        .unwrap_or_else(|e| {
            eprintln!("[ling] could not bind a local port: {e}");
            std::process::exit(1);
        });
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(8080);
    let url = format!("http://localhost:{port}/index.html");

    println!("[ling] serving {} ", root.display());
    println!("[ling] ▶ {url}");
    println!("[ling] press Ctrl+C to stop.");
    open_browser(&url);

    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let root = root.to_path_buf();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let raw = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let path = raw.split('?').next().unwrap_or("/");
            let rel = if path == "/" {
                "index.html"
            } else {
                path.trim_start_matches('/')
            };

            // Resolve under root and reject path traversal.
            let target = root.join(rel);
            let safe = target.canonicalize().ok().filter(|p| {
                root.canonicalize()
                    .map(|r| p.starts_with(r))
                    .unwrap_or(false)
            });

            let (status_line, body, ctype) = match safe.and_then(|p| std::fs::read(p).ok()) {
                Some(bytes) => ("200 OK", bytes, mime_for(rel)),
                None => ("404 Not Found", b"404 not found".to_vec(), "text/plain"),
            };
            let header = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\nCross-Origin-Resource-Policy: cross-origin\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        });
    }
}

/// Content-Type for a served path (WASM must be `application/wasm`).
fn mime_for(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json",
        "css" => "text/css; charset=utf-8",
        "ling" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

/// Open `url` in the default browser (best-effort, per platform).
fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(url).spawn();
}

// ── Native build ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "os"), allow(dead_code))] // LingOS variants: `os` profile
enum NativePlatform {
    Windows,
    Linux,
    Mac,
    /// macOS on Apple Silicon (aarch64-apple-darwin), always — unlike `Mac`, which is
    /// x86_64 unless ling itself runs on an Apple Silicon Mac.
    MacArm,
    BareMetal,
    /// Raspberry Pi (aarch64), bare-metal — see `RPI_LINKER_SCRIPT`.
    Rpi,
    /// LingOS ring-3 userspace ELF process linked against ling-user.
    Lingos,
    /// The same LingOS userland ELF for the Raspberry Pi kernel (aarch64, EL0).
    LingosRpi,
    /// 64-bit Linux on ARM: Raspberry Pi OS (Pi 3 / 4 / 5) and other aarch64 boards.
    PiOs,
}

impl NativePlatform {
    fn dir_name(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Mac => "macos",
            Self::MacArm => "macos-arm64",
            Self::BareMetal => "kernel",
            Self::Rpi => "rpi",
            Self::Lingos => "apps",
            Self::LingosRpi => "apps-rpi",
            Self::PiOs => "linux-arm64",
        }
    }

    /// Best triple for the platform, given where we're compiling FROM.
    fn triple(self) -> &'static str {
        match self {
            Self::Windows => {
                if cfg!(target_os = "windows") {
                    "x86_64-pc-windows-msvc"
                } else {
                    "x86_64-pc-windows-gnu"
                }
            },
            Self::Linux => {
                // on an aarch64 Linux host (a Raspberry Pi) `lin` builds for that host
                if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
                    "aarch64-unknown-linux-gnu"
                } else if cfg!(target_os = "linux") {
                    "x86_64-unknown-linux-gnu"
                } else {
                    "x86_64-unknown-linux-musl"
                }
            },
            Self::Mac => {
                // On Apple Silicon build arm64; everywhere else (including cross) use x86_64
                if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                    "aarch64-apple-darwin"
                } else {
                    "x86_64-apple-darwin"
                }
            },
            Self::MacArm => "aarch64-apple-darwin",
            Self::PiOs => "aarch64-unknown-linux-gnu",
            // Custom hardware-SSE target spec (see LINGOS_X86_64_TARGET_JSON);
            // emitted + resolved via RUST_TARGET_PATH in the kernel build below.
            Self::BareMetal | Self::Lingos => LINGOS_X86_64_TARGET,
            Self::Rpi | Self::LingosRpi => "aarch64-unknown-none",
        }
    }

    fn exe_suffix(self) -> &'static str {
        match self {
            Self::Windows => ".exe",
            Self::Lingos | Self::LingosRpi => ".elf",
            Self::BareMetal | Self::Rpi => "",
            _ => "",
        }
    }

    fn is_current_host(self) -> bool {
        match self {
            Self::Windows => cfg!(target_os = "windows"),
            Self::Linux => cfg!(target_os = "linux"),
            Self::Mac => cfg!(target_os = "macos"),
            Self::MacArm => cfg!(all(target_os = "macos", target_arch = "aarch64")),
            Self::PiOs => cfg!(all(target_os = "linux", target_arch = "aarch64")),
            Self::BareMetal | Self::Rpi | Self::Lingos | Self::LingosRpi => false,
        }
    }

    /// Bare architecture name (no OS/vendor) for `CraneliftBackend::new_for_arch`.
    /// Using the bare arch — not the host's full triple — is what makes the
    /// AOT object come out as ELF even when `ling` itself runs on Windows or
    /// macOS (whose *native* triple would otherwise emit COFF/Mach-O, which
    /// the bare-metal linker step can't read).
    fn cranelift_arch(self) -> &'static str {
        match self {
            Self::BareMetal | Self::Lingos => "x86_64",
            Self::Rpi | Self::LingosRpi => "aarch64",
            _ => unreachable!("cranelift_arch only used for kernel and lingos targets"),
        }
    }
}

fn build_native(
    project: &LingProject,
    out: &str,
    platform: NativePlatform,
    icon: Option<&Path>,
    pack: bool,
    aot: bool,
) {
    let triple = platform.triple();
    let is_kernel = matches!(platform, NativePlatform::BareMetal | NativePlatform::Rpi);
    let is_lingos = matches!(platform, NativePlatform::Lingos | NativePlatform::LingosRpi);
    let is_rpi = matches!(platform, NativePlatform::Rpi);
    // LingOS targets build the manifest's `entry_os` when it names one
    let os_project;
    let project = match (&project.entry_os, is_kernel || is_lingos) {
        (Some(e), true) => {
            let mut p = project.clone();
            println!("  [{}] using entry_os {}", platform.dir_name(), e.display());
            p.entry = e.clone();
            if let Some(inc) = &project.includes_os {
                p.includes = inc.clone();
            }
            os_project = p;
            &os_project
        },
        // `includes_os` alone (same entry on every platform) still picks the
        // resources a LingOS image embeds -- without this a kernel image
        // swallowed the desktop build's whole `includes` tree (e.g. 70 MB of
        // SNES/N64 ROMs the image can't use).
        (None, true) if project.includes_os.is_some() => {
            let mut p = project.clone();
            p.includes = project.includes_os.clone().unwrap_or_default();
            os_project = p;
            &os_project
        },
        _ => project,
    };
    println!(
        "  [{}] building {} ({triple}){}…",
        platform.dir_name(),
        platform.dir_name(),
        if aot { " [AOT]" } else { "" }
    );

    let ling_root = find_ling_root().unwrap_or_else(|| {
        eprintln!(
            "  cannot find ling-lang source.\n  \
             Run from the repository or set LING_HOME=<path-to-ling-repo>."
        );
        std::process::exit(1);
    });

    // ── 1. Set up build directory ────────────────────────────────────────────
    let build_dir = &project.build_dir;
    std::fs::create_dir_all(build_dir.join("src")).unwrap_or_else(|e| {
        eprintln!("  create build dir: {e}");
        std::process::exit(1);
    });

    // Kernel & LingOS app builds always use AOT (compiling the .ling to a .o and linking it).
    // A `portable` desktop app reads its .ling at runtime and runs on the JIT, which is the
    // opposite of AOT, so an explicit `portable` in the manifest wins over a --aot flag (lingfu
    // passes --aot by default): we honour the manifest's intent rather than build a broken mix.
    let use_aot = (aot || is_kernel || is_lingos) && project.portable.is_none();

    // Copy sibling .ling modules the entry might `use` — relative to the
    // ENTRY's own directory (matching `use` resolution in runtime/mod.rs's
    // `load_module`, which resolves against the importing file's directory,
    // not the project root), not the whole project source_dir. Walking from
    // source_dir swept in unrelated sibling scripts and anything under a
    // `cache/` directory that happens to use a `.ling`-suffixed filename.
    let module_root = project.entry.parent().unwrap_or(&project.source_dir);
    if !use_aot {
        copy_ling_sources(module_root, build_dir);
    }

    // ── 2. Write generated Cargo.toml + src/main.rs ──────────────────────────
    let entry_filename = project
        .entry
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();

    // Resources declared in the manifest [includes] block (glob-expanded).
    let mut resources = expand_includes(project);
    for app in &project.bundle_apps {
        for (rel, abs) in expand_includes_in(&app.root, &app.includes) {
            resources.push((format!("apps/{}/{rel}", app.name), abs));
        }
    }
    // Pack when the build command passed --pack, or the manifest declared `pack = true`.
    let do_pack = (pack || project.pack) && !resources.is_empty();

    if is_lingos {
        // ── LingOS userland path: AOT compile + ling-user runtime ───────────
        println!("    AOT-compiling {} for LingOS userspace…", entry_filename);

        let mir = ling::mir::compile_path_standalone(&project.entry, ling::core::OptimizationLevel::O3)
            .unwrap_or_else(|e| {
                eprintln!("    MIR compilation failed: {e}");
                std::process::exit(1);
            });

        let mir_prog = ling_codegen::MirProgram::new(mir, entry_filename.clone());
        println!(
            "    compiling {} functions to native code…",
            mir_prog.mir.functions.len()
        );
        let mut backend =
            ling_codegen::CraneliftBackend::new_for_arch(platform.cranelift_arch())
                .with_progress(true);
        let obj_path = build_dir.join("entry.o");
        use ling_codegen::CodegenBackend;
        backend.emit(&mir_prog, &obj_path).unwrap_or_else(|e| {
            eprintln!("    AOT codegen failed: {e}");
            std::process::exit(1);
        });

        println!("    AOT object written to {}", obj_path.display());

        std::fs::write(
            build_dir.join("Cargo.toml"),
            gen_user_cargo_toml(&project.name, &project.version, &ling_root),
        )
        .expect("write Cargo.toml");

        std::fs::write(build_dir.join("src/main.rs"), gen_user_main_rs())
            .expect("write src/main.rs");

        std::fs::write(build_dir.join("build.rs"), gen_user_build_rs())
            .expect("write build.rs");

        // Read from the live workspace rather than embedding a copy via
        // include_str!: that macro resolves at ling-lang's own compile time,
        // and crates/ling-user/ is a sibling package outside ling-lang's
        // package root — cargo publish's isolated verification build (which
        // only sees ling-lang's own tarball) can't find it, so an embedded
        // fallback would break every `cargo publish -p ling-lang`. A LingOS
        // userland build already needs the full workspace checkout (same as
        // the kernel build path below), so failing clearly here is honest
        // rather than silently vendoring a copy that could drift.
        let user_ld_path = ling_root.join("crates/ling-user/linker.ld");
        let linker_script = std::fs::read_to_string(&user_ld_path).unwrap_or_else(|e| {
            eprintln!(
                "    error: could not read {} ({e}); LingOS userland builds need a full \
                 workspace checkout with crates/ling-user present",
                user_ld_path.display()
            );
            std::process::exit(1);
        });
        std::fs::write(build_dir.join("linker.ld"), linker_script).expect("write linker.ld");

        println!("    LingOS userland build files written to {}", build_dir.display());
    } else if is_kernel {
        // ── Kernel path: AOT compile + no_std runtime ──────────────────────
        println!("    AOT-compiling {} for kernel…", entry_filename);

        // Debug knobs for kernel AOT bring-up: LING_KERNEL_OPT=0..3 overrides the
        // MIR optimisation level (isolates optimiser bugs); LING_DUMP_MIR=<fn>
        // (or `*`) writes that function's MIR to <build_dir>/mir-<fn>.txt.
        let kernel_opt = match std::env::var("LING_KERNEL_OPT").as_deref() {
            Ok("0") => ling::core::OptimizationLevel::None,
            Ok("1") => ling::core::OptimizationLevel::O1,
            Ok("2") => ling::core::OptimizationLevel::O2,
            _ => ling::core::OptimizationLevel::O3,
        };
        let mir = ling::mir::compile_path_standalone(&project.entry, kernel_opt)
            .unwrap_or_else(|e| {
                eprintln!("    MIR compilation failed: {e}");
                std::process::exit(1);
            });
        if let Ok(want) = std::env::var("LING_DUMP_MIR") {
            for f in &mir.functions {
                if want == "*" || f.name == want {
                    let path = build_dir.join(format!("mir-{}.txt", f.name.replace(['/', '\\'], "_")));
                    let _ = std::fs::write(&path, format!("{f:#?}"));
                    println!("    MIR of {} written to {}", f.name, path.display());
                }
            }
        }

        let mir_prog = ling_codegen::MirProgram::new(mir, entry_filename.clone());
        println!(
            "    compiling {} functions to native code…",
            mir_prog.mir.functions.len()
        );
        // Cross-target explicitly by bare arch name (not `::new()`'s
        // host-native triple): on Windows/macOS hosts, the "native" triple
        // carries the host OS and makes cranelift-object emit COFF/Mach-O,
        // which the bare-metal ELF linker step below can't read. The bare
        // arch name resolves to an "unknown" OS/vendor, which cranelift-object
        // maps to ELF — correct for every `*-unknown-none` kernel target
        // regardless of which OS `ling` itself is running on.
        let mut backend = ling_codegen::CraneliftBackend::new_for_arch(platform.cranelift_arch())
            .with_progress(true);
        let obj_path = build_dir.join("entry.o");
        use ling_codegen::CodegenBackend;
        backend.emit(&mir_prog, &obj_path).unwrap_or_else(|e| {
            eprintln!("    AOT codegen failed: {e}");
            std::process::exit(1);
        });

        println!("    AOT object written to {}", obj_path.display());

        // bundle_app / [app.<name>]: more programs, each its own object with
        // local symbols (app_<name>.o), registered as built-in apps.
        let mut bundled: Vec<(String, PathBuf)> = project.bundle_app.iter().cloned().collect();
        for app in &project.bundle_apps {
            bundled.push((app.name.clone(), app.entry.clone()));
        }
        for (app_name, app_entry) in &bundled {
            let app_obj = build_dir.join(format!("app_{app_name}.o"));
            let _ = std::fs::remove_file(&app_obj);
            let app_mir = ling::mir::compile_path_standalone(app_entry, kernel_opt).unwrap_or_else(|e| {
                eprintln!("    bundled app '{app_name}': MIR compilation failed: {e}");
                std::process::exit(1);
            });
            let app_prog = ling_codegen::MirProgram::new(app_mir, app_entry.to_string_lossy().into_owned());
            println!(
                "    bundling app '{app_name}': compiling {} functions…",
                app_prog.mir.functions.len()
            );
            let mut app_backend = ling_codegen::CraneliftBackend::new_for_arch(platform.cranelift_arch())
                .with_progress(true)
                .as_app(&format!("__ling_app_{app_name}"));
            app_backend.emit(&app_prog, &app_obj).unwrap_or_else(|e| {
                eprintln!("    bundled app '{app_name}': AOT codegen failed: {e}");
                std::process::exit(1);
            });
        }

        // Generate kernel-specific Cargo.toml with ling-kernel dependency
        std::fs::write(
            build_dir.join("Cargo.toml"),
            gen_kernel_cargo_toml(
                &project.name,
                &project.version,
                &ling_root,
                project.graphics,
            ),
        )
        .expect("write Cargo.toml");

        // Idle-timeout VGA font (x86_64 only — a plain UART, aarch64's
        // console, has no font/color concept for the connecting terminal to
        // take direction from). Convention: walk up from the project dir
        // looking for a `font/` folder with an .otf/.ttf in it (matches
        // LingOS's own layout: kernel/x86_64/ finds ../../font/square.otf).
        let idle_font_mod = if !is_rpi {
            find_font_asset(&project.source_dir).and_then(|font_path| {
                let bytes = std::fs::read(&font_path).ok()?;
                let cjk_fallback =
                    std::fs::read(ling_root.join("assets/fonts/NotoSansSC.ttf")).ok();
                let atlas = rasterize_vga_font(&bytes, cjk_fallback.as_deref());
                std::fs::write(build_dir.join("src/idle_font.rs"), gen_idle_font_rs(&atlas))
                    .ok()?;
                println!("    idle font: {} → src/idle_font.rs", font_path.display());
                Some("idle_font")
            })
        } else {
            None
        };

        // Curated multi-script Unicode atlas + the Daemon (constructed-
        // script) reskin of ASCII, for `ling_kernel_fb_draw_utf8_str` — see
        // `ling-kernel`'s `drivers::font_unicode` module doc for why this is
        // a curated character set (language names/greetings), not full
        // script coverage. Real fonts: `assets/fonts/` (this repo's own,
        // already used above for the CJK special-glyph fallback) for
        // Chinese/Korean/Thai; the target project's own `font/i18n/Daemon.*`
        // (LingOS-specific, not a general `ling` asset) for Daemon.
        let unicode_font_mod = if !is_rpi {
            // Language names + greetings, plus the app-UI vocabulary the
            // desktop localizes (window titles, file-browser labels/hints,
            // Apply/OK) so `locale::tr` has real glyphs to render. Product
            // names (LingOS, bring, horizon) stay Latin on purpose.
            const ZH_CHARS: &str = "简体中文你好欢迎语言灵源月宫龙嫦娥\
件设置空无法读取回车打开退格上级返应用确定终端编辑器信使图库媒播放软包关于\
键盘区域磁管理员户网络完成选择布局系统和时安装下一步清除并正在移动\
确认清除选择安装磁盘管理员账户正在完成设置密码输入清除此磁盘并安装此系统的主机名\
创建用户留空跳过此账户的密码设置管理员密码开机启动服务软件包组软件包名选择要安装的\
检测到的磁盘目前仅支持一个安装将清除此磁盘的一切正在清除引导扇区和文件系统正在挂载\
正在设置网络正在安装引导程序完成请移除安装介质并重启软件包已安装";
            const KO_CHARS: &str = "한국어안녕하세요환영합니다언어\
파일설정비었음읽기실패엔터열백스페이위로뒤적용확인미널편집메신저갤러리디플레패키지정보\
키보드배열선택시스템지역및간대아래이동치다음디를우고중에오신것을루트네워완료사자\
지우기확인설치디스크선택루트계정사용자마무리설정비밀번호입력하여지우고호스트이름\
만들기비우면건너뜀부팅시시작패키지세트이름할감지된현재하나만지원는이모두웁니다\
부트섹터와파일시스템마운트네트워크로더완료미디어를빼고재부팅설치됨웹";
            const TH_CHARS: &str = "ภาษาไทยสวัสดียินดีต้อนรับ\
ฟล์งค่เมแกขชพ็จปึใ\
ปนพมะบภูผชครือขยเสจลกแตวดถไำ\
ยืนยันการล้างเลือกดิสก์ติดตั้งบัญชีรูทผู้ใช้กำลังเสร็จ\
รหัสผ่านโฮสต์เซกเตอร์โหลดเดอร์ทั้งหมดหนึ่ง";
            let mut unicode_glyphs = Vec::new();
            for (chars, rel_path) in [
                (ZH_CHARS, "assets/fonts/NotoSansSC.ttf"),
                (KO_CHARS, "assets/fonts/NotoSansKR.ttf"),
                (TH_CHARS, "assets/fonts/NotoSansThai.ttf"),
            ] {
                if let Ok(bytes) = std::fs::read(ling_root.join(rel_path)) {
                    unicode_glyphs.extend(rasterize_unicode_atlas(chars, &bytes));
                }
            }
            let daemon_glyphs = find_font_dir(&project.source_dir)
                .and_then(|font_dir| std::fs::read(font_dir.join("i18n/Daemon.otf")).ok())
                .map(|bytes| {
                    let ascii: String = (0x20u8..=0x7E).map(|b| b as char).collect();
                    rasterize_unicode_atlas(&ascii, &bytes)
                })
                .unwrap_or_default();

            if unicode_glyphs.is_empty() && daemon_glyphs.is_empty() {
                None
            } else {
                std::fs::write(
                    build_dir.join("src/unicode_font.rs"),
                    gen_unicode_font_rs(&unicode_glyphs, &daemon_glyphs),
                )
                .ok();
                println!(
                    "    unicode font: {} script + {} daemon glyphs → src/unicode_font.rs",
                    unicode_glyphs.len(),
                    daemon_glyphs.len()
                );
                Some("unicode_font")
            }
        } else {
            None
        };

        let mut main_rs = if is_rpi {
            gen_rpi_kernel_main_rs()
        } else {
            gen_kernel_main_rs(idle_font_mod, unicode_font_mod)
        };
        // [includes] → files baked into the kernel image, registered with
        // `ling_kernel::appfs` (after zero_bss, before the program runs) so the
        // program's file/font builtins find them by their relative names.
        // `packs = true` (the x86 desktop): each app's files go into a pack of their own,
        // loaded by the boot loader next to the kernel, so an install can leave an app out.
        // Fonts stay in the kernel: apps read each other's.
        if project.packs {
            let dir = Path::new(out).join("packs");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create packs/");
            let font = |r: &str| [".ttf", ".otf", ".ttc"].iter().any(|e| r.to_ascii_lowercase().ends_with(e));
            let mut used: Vec<String> = Vec::new();
            for app in project.bundle_apps.iter().filter(|a| !a.name.starts_with("iso_")) {
                let prefix = format!("apps/{}/", app.name);
                let mine: Vec<(String, PathBuf)> = resources.iter().filter(|(r, _)| r.starts_with(&prefix) && !font(r)).cloned().collect();
                resources.retain(|(r, _)| !r.starts_with(&prefix) || font(r));
                // 8.3: the EFI partition's FAT is written without long names
                let short: String = app.name.chars().take(8).collect::<String>().to_ascii_uppercase();
                if used.contains(&short) {
                    eprintln!("    two apps would share the pack name {short}.PAK");
                    std::process::exit(1);
                }
                let pak = make_pack(&app.name, &mine);
                println!("    pack {short}.PAK: {} file(s), {:.1} MB", mine.len(), pak.len() as f64 / 1_048_576.0);
                std::fs::write(dir.join(format!("{short}.PAK")), pak).expect("write a pack");
                used.push(short);
            }
        }
        if !resources.is_empty() {
            // One static per distinct file content: several bundled apps ship
            // the same font under their own names, which must not cost the
            // image four copies.
            let mut emb = String::from(
                "// Generated by `ling build`: the project's [includes], baked into the kernel image.\n",
            );
            let mut total = 0u64;
            let mut statics: Vec<(u64, PathBuf)> = Vec::new();
            let mut names: Vec<(String, usize)> = Vec::new();
            for (rel, abs) in &resources {
                let bytes = std::fs::read(abs).unwrap_or_default();
                let digest = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    bytes.len().hash(&mut h);
                    bytes.hash(&mut h);
                    h.finish()
                };
                let idx = match statics.iter().position(|(d, p)| *d == digest && std::fs::read(p).unwrap_or_default() == bytes) {
                    Some(i) => i,
                    None => {
                        total += bytes.len() as u64;
                        statics.push((digest, abs.clone()));
                        statics.len() - 1
                    },
                };
                names.push((rel.clone(), idx));
            }
            for (i, (_, abs)) in statics.iter().enumerate() {
                emb.push_str(&format!(
                    "static F{i}: &[u8] = include_bytes!({:?});\n",
                    abs.to_string_lossy().replace('\\', "/")
                ));
            }
            emb.push_str("pub fn register() {\n");
            for (rel, idx) in &names {
                emb.push_str(&format!("    ling_kernel::appfs::register({rel:?}, F{idx});\n"));
            }
            emb.push_str("}\n");
            std::fs::write(build_dir.join("src/embedded.rs"), emb).expect("write src/embedded.rs");
            main_rs = main_rs
                .replacen("extern crate ling_kernel;", "extern crate ling_kernel;\nmod embedded;", 1)
                .replacen("__main__();", if project.packs { "embedded::register();\n        ling_kernel::appfs::load_packs();\n        __main__();" } else { "embedded::register();\n        __main__();" }, 1);
            println!(
                "    embedded {} file(s), {:.1} MB → src/embedded.rs",
                resources.len(),
                total as f64 / 1_048_576.0
            );
        }
        // kernel_app = "<name>": LingOS boots as usual and the program becomes
        // one of its built-in apps (launched from the console / autostarted).
        if let (true, Some(app)) = (is_rpi, &project.kernel_app) {
            main_rs = main_rs.replacen(
                "__main__();",
                &format!(
                    "ling_kernel::init();\n        ling_kernel::register_app({app:?}, __main__);\n        ling_kernel::ling_kernel_rpi_idle();"
                ),
                1,
            );
            println!("    kernel app: LingOS boots, '{app}' is a built-in app");
        }
        let mut build_rs = gen_kernel_build_rs();
        for (app_name, _) in &bundled {
            let sym = format!("__ling_app_{app_name}");
            main_rs = main_rs
                .replacen("fn __main__() -> u64;", &format!("fn __main__() -> u64;\n    fn {sym}() -> u64;"), 1)
                .replacen("__main__();", &format!("ling_kernel::register_app({app_name:?}, {sym});\n        __main__();"), 1);
            build_rs = build_rs.replacen(
                "    println!(\"cargo:rerun-if-changed=entry.o\");",
                &format!(
                    "    println!(\"cargo:rerun-if-changed=entry.o\");\n    println!(\"cargo:rustc-link-arg-bins={{}}/app_{app_name}.o\", manifest_dir);\n    println!(\"cargo:rerun-if-changed=app_{app_name}.o\");"
                ),
                1,
            );
        }
        std::fs::write(build_dir.join("src/main.rs"), main_rs).expect("write src/main.rs");

        std::fs::write(build_dir.join("build.rs"), build_rs).expect("write build.rs");

        // Write linker script
        let linker_script = if is_rpi {
            RPI_LINKER_SCRIPT
        } else {
            KERNEL_LINKER_SCRIPT
        };
        std::fs::write(build_dir.join("linker.ld"), linker_script).expect("write linker.ld");

        println!("    kernel build files written to {}", build_dir.display());
    } else if use_aot {
        // ── AOT path: compile to native .o, link via Rust stub ──────────────
        println!("    AOT-compiling {}…", entry_filename);

        let mir = ling::mir::compile_path(&project.entry, ling::core::OptimizationLevel::O3)
            .unwrap_or_else(|e| {
                eprintln!("    MIR compilation failed: {e}");
                std::process::exit(1);
            });

        let mir_prog = ling_codegen::MirProgram::new(mir, entry_filename.clone());
        println!(
            "    compiling {} functions to native code…",
            mir_prog.mir.functions.len()
        );
        let mut backend = ling_codegen::CraneliftBackend::new()
            .with_progress(true)
            .without_kernel_symbols();
        let obj_path = build_dir.join("entry.o");
        use ling_codegen::CodegenBackend;
        backend.emit(&mir_prog, &obj_path).unwrap_or_else(|e| {
            eprintln!("    AOT codegen failed: {e}");
            std::process::exit(1);
        });

        println!("    AOT object written to {}", obj_path.display());

        std::fs::write(
            build_dir.join("Cargo.toml"),
            gen_app_cargo_toml(&project.name, &project.version, &ling_root),
        )
        .expect("write Cargo.toml");
        std::fs::write(build_dir.join("src/main.rs"), gen_aot_main_rs(do_pack))
            .expect("write src/main.rs");
        std::fs::write(build_dir.join("build.rs"), gen_aot_build_rs()).expect("write build.rs");
        std::fs::write(
            build_dir.join("Cargo.toml"),
            gen_native_cargo_toml(&project.name, &project.version, &ling_root, project.ling_features_for(platform)),
        )
        .expect("write Cargo.toml");
    } else {
        // ── Standard path: embed interpreter ────────────────────────────────
        std::fs::write(
            build_dir.join("Cargo.toml"),
            gen_app_cargo_toml(&project.name, &project.version, &ling_root),
        )
        .expect("write Cargo.toml");
        std::fs::write(
            build_dir.join("src/main.rs"),
            gen_main_rs(&entry_filename, do_pack, project.portable.as_deref()),
        )
        .expect("write src/main.rs");
        std::fs::write(build_dir.join("build.rs"), gen_build_rs()).expect("write build.rs");
        std::fs::write(
            build_dir.join("Cargo.toml"),
            gen_native_cargo_toml(&project.name, &project.version, &ling_root, project.ling_features_for(platform)),
        )
        .expect("write Cargo.toml");
    }

    // Pack resources into the executable (both backends self-extract them).
    if do_pack {
        write_packed_resources(build_dir, &resources);
        println!(
            "  packing {} resource(s) into the executable",
            resources.len()
        );
    } else if pack {
        println!("  --pack: no [includes] resources to pack");
    }

    // App icon (Windows): rendered to app.ico, embedded by the generated build.rs.
    if matches!(platform, NativePlatform::Windows) {
        match resolve_icon(icon, project, &ling_root) {
            Some(src) => {
                let out_ico = build_dir.join("app.ico");
                // ling-icon (SVG/PNG -> .ico) ships with the `web` and `game` profiles.
                #[cfg(any(feature = "web", feature = "game"))]
                match ling_icon::write_ico(&src, &out_ico, ling_icon::DEFAULT_SIZES) {
                    Ok(()) => println!("  [windows] icon: {}", src.display()),
                    Err(e) => eprintln!("  [windows] icon skipped: {e}"),
                }
                #[cfg(not(any(feature = "web", feature = "game")))]
                {
                    let _ = out_ico;
                    eprintln!(
                        "  [windows] icon skipped: {} needs the `web` or `game` profile to convert",
                        src.display()
                    );
                }
            },
            None => println!("  [windows] no icon found; building without one"),
        }
    }

    // ── 3. Ensure rustup target is installed ─────────────────────────────────
    ensure_rustup_target(triple);

    // ── 4. Build ─────────────────────────────────────────────────────────────
    let build_cmd = choose_build_tool(platform);

    let mut cargo_args: Vec<&str> = vec!["build", "--release", "--target", triple];

    // A kernel / LingOS build of the same project shares this build dir and leaves a
    // build-std .cargo/config.toml behind; a later host build would then link a second
    // `core` ("duplicate lang item"). Host builds drop that generated config first.
    if !is_kernel && !is_lingos {
        let stale = build_dir.join(".cargo").join("config.toml");
        if std::fs::read_to_string(&stale).map(|t| t.contains("build-std")).unwrap_or(false) {
            let _ = std::fs::remove_file(&stale);
        }
    }

    // For no_std targets, we need nightly features
    if is_kernel || is_lingos {
        // Write .cargo/config.toml to enable build-std. The linker script and
        // entry.o are wired in separately via build.rs's
        // `cargo:rustc-link-arg-bins` (see `gen_kernel_build_rs`), so this
        // only needs the build-std bit — it used to also duplicate the
        // linker-script arg here under a hardcoded `[target.x86_64-unknown-none]`
        // section (which silently never applied to any other kernel triple,
        // e.g. `aarch64-unknown-none`) plus an invalid `-nostartfiles` raw
        // linker arg (that flag is for a cc-frontend link line, not a direct
        // ld/lld invocation, which is how rustc links `*-unknown-none`).
        // `-C relocation-model=static`: without it, rustc's default PIC/PIE
        // codegen for this target leaves runtime relocations in the ELF and
        // adds `-pie` at link time. Nothing applies those relocations at
        // boot (no dynamic linker), and GRUB's multiboot2 ELF64 loader
        // refuses to load a PIE outright ("ELF files with relocs are not
        // supported yet") — confirmed by an actual QEMU boot attempt.
        // `--cfg curve25519_dalek_backend="serial"`: forces ed25519-dalek's
        // portable (non-SIMD) backend. Its default x86_64 backend emits AVX2
        // codegen that a freestanding target can't lower ("rustc-LLVM ERROR:
        // Do not know how to split the result of this operator!", confirmed
        // by an actual build attempt without this flag) — the same
        // portable-over-fast tradeoff already made for blake3's `pure`
        // feature above, and harmless on aarch64 too since "serial" is
        // arch-generic, not x86-specific.
        let cargo_dir = build_dir.join(".cargo");
        std::fs::create_dir_all(&cargo_dir).expect("create .cargo dir");
        // For the x86_64 kernel/app target, emit our custom hardware-SSE target
        // spec next to the build so cargo (and build-std) resolve it via
        // RUST_TARGET_PATH. aarch64 (rpi) keeps its stock rustup triple.
        if triple == LINGOS_X86_64_TARGET {
            std::fs::write(
                build_dir.join(format!("{triple}.json")),
                LINGOS_X86_64_TARGET_JSON,
            )
            .expect("write custom target spec");
        }
        // `--cfg curve25519_dalek_backend="serial"` is needed on BOTH kernel and
        // .ling app builds now that either may link ling-crypto: dalek's default
        // x86_64 backend emits AVX2 the freestanding target can't lower (AVX is
        // off in our spec). `-C code-model=large` stays app-only.
        let extra_flags = if is_lingos {
            r#""-C", "code-model=large", "--cfg", "curve25519_dalek_backend=\"serial\"","#
        } else {
            r#""--cfg", "curve25519_dalek_backend=\"serial\"","#
        };
        std::fs::write(
            cargo_dir.join("config.toml"),
            format!(
                r#"[unstable]
build-std = ["core", "alloc", "compiler_builtins"]
build-std-features = ["compiler-builtins-mem"]

[target.{triple}]
rustflags = ["-C", "relocation-model=static", "-Z", "unstable-options", {extra_flags}]
"#
            ),
        )
        .ok();
        // Use nightly for build-std support
        let nightly = "cargo";
        cargo_args = vec![
            "+nightly",
            "build",
            "--release",
            "--target",
            triple,
            "-Z",
            "build-std=core,alloc,compiler_builtins",
            "-Z",
            "build-std-features=compiler-builtins-mem",
        ];
        let status = Command::new(nightly)
            .args(&cargo_args)
            .current_dir(build_dir)
            // Lets cargo/rustc find `x86_64-lingos.json` written above (custom
            // target specs aren't rustup components).
            .env("RUST_TARGET_PATH", build_dir)
            .status()
            .unwrap_or_else(|e| {
                eprintln!("  {nightly}: {e}");
                std::process::exit(1);
            });
        if !status.success() {
            eprintln!("  [{}] build failed.", platform.dir_name());
            offline_tip(build_dir);
            eprintln!("  Tip: ensure nightly Rust is installed: rustup toolchain install nightly");
            eprintln!("  Then install: rustup target add x86_64-unknown-none --toolchain nightly");
            eprintln!("  And: rustup component add rust-src --toolchain nightly");
            std::process::exit(1);
        }
    } else {
        let status = Command::new(build_cmd)
            .args(&cargo_args)
            .current_dir(build_dir)
            .status()
            .unwrap_or_else(|e| {
                eprintln!("  {build_cmd}: {e}");
                if build_cmd == "cross" {
                    eprintln!("  install cross: cargo install cross  (requires Docker)");
                }
                std::process::exit(1);
            });
        if !status.success() {
            eprintln!("  [{}] build failed.", platform.dir_name());
            offline_tip(build_dir);
            if !platform.is_current_host() && build_cmd == "cargo" && !has_cross() {
                eprintln!("  Tip: install `cross` for cross-compilation (needs Docker):");
                eprintln!("       cargo install cross");
            }
            std::process::exit(1);
        }
    }

    // ── 5. Copy binary to dist/<platform>/ ──────────────────────────────────
    // cargo writes build output under $CARGO_TARGET_DIR when set (resolved
    // relative to the cwd it was invoked from, i.e. build_dir — see the
    // `cargo build`/`cross build` invocation above, which runs with
    // `.current_dir(build_dir)`), falling back to build_dir/target otherwise.
    // A caller pinning CARGO_TARGET_DIR to a shared location (e.g. so a build
    // farm's per-package wrapper projects all reuse one already-compiled copy
    // of this same `ling` dependency tree instead of recompiling it from
    // scratch every time) needs this to still find the right binary.
    let target_base = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|t| if t.is_relative() { build_dir.join(t) } else { t })
        .unwrap_or_else(|| build_dir.join("target"));
    // cargo's own output filename always follows the TARGET platform's
    // convention (".exe" only for Windows targets), which can differ from
    // `platform.exe_suffix()` when cross-compiling — so the source lookup
    // and the copied destination name are computed separately.
    let cargo_bin_name = if matches!(platform, NativePlatform::Windows) {
        format!("{}.exe", project.name)
    } else {
        project.name.clone()
    };
    let exe = format!("{}{}", project.name, platform.exe_suffix());
    let src_bin = target_base.join(triple).join("release").join(&cargo_bin_name);
    let platform_dir = Path::new(out).join(platform.dir_name());
    std::fs::create_dir_all(&platform_dir).expect("create platform dir");
    let dst = platform_dir.join(&exe);
    std::fs::copy(&src_bin, &dst).unwrap_or_else(|e| {
        eprintln!("  copy binary {}: {e}", src_bin.display());
        std::process::exit(1);
    });
    println!("  [{}] → {}", platform.dir_name(), dst.display());

    // Raspberry Pi firmware boots a raw binary (`kernel8.img`), not an ELF —
    // extract one from the ELF we just built and copied.
    if is_rpi {
        let img_path = platform_dir.join("kernel8.img");
        objcopy_to_raw_binary(&dst, &img_path);
        println!("  [{}] → {}", platform.dir_name(), img_path.display());
    }

    // ── 5b. Copy sibling .ling modules next to the exe (non-kernel only) ──────
    // The standard/AOT `src/main.rs` only `include_str!`s the ENTRY file
    // (see gen_main_rs) — every other `.ling` file the project `use`s (e.g.
    // `use "./geo"`) is resolved at RUNTIME via `source_dir`, which
    // `ling::run`'s embedded-source callers never set (`run_named(source,
    // None, None)`), falling back to the process's OWN current directory
    // (see runtime/mod.rs's `load_module`). copy_ling_sources() already
    // copies these into build_dir so the *build* step 1 above can compile
    // fine standalone, but nothing previously copied them onward into the
    // actual dist folder — a multi-file project's built exe would run, then
    // silently fail to find any sibling module the moment it hit a `use`,
    // since the compiled binary ends up in `target/<triple>/release/`, not
    // next to the sources copy_ling_sources placed in build_dir itself.
    // Harmless for single-file projects (nothing to copy beyond the exe).
    // Portable builds skip this: their launcher runs the entry from the include tree (copied next
    // to the exe below, or packed inside it), which keeps the modules' folder layout.
    let portable_build = project.portable.is_some() || std::env::var("LING_APP_INTERP").is_ok();
    if !is_kernel && !is_lingos && !portable_build {
        copy_ling_sources(module_root, &platform_dir);
    }

    // ── 6. Copy included resources next to the exe (unless packed inside it) ──
    if !do_pack && !resources.is_empty() {
        for (rel, abs) in &resources {
            let dst = platform_dir.join(rel);
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::copy(abs, &dst) {
                eprintln!("  resource copy {}: {e}", rel);
            }
        }
        println!(
            "  [{}] bundled {} resource(s)",
            platform.dir_name(),
            resources.len()
        );
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Extract a raw binary image from an ELF via `objcopy -O binary` — what
/// Raspberry Pi firmware wants for `kernel8.img` (it has no ELF loader; it
/// just copies file bytes to a fixed address). Tries `llvm-objcopy` first
/// (ships with any LLVM install, handles cross-arch ELF happily), then a
/// plain `objcopy` on PATH, then arch-specific cross-binutils objcopy names
/// — a distro's default `binutils` package is commonly single-target
/// (confirmed: Arch's `objcopy` handles x86_64 ELF but rejects an aarch64
/// one with "Unable to recognise the architecture of the input file", which
/// needs the separate `aarch64-linux-gnu-binutils` package instead). Each
/// candidate that's actually found on PATH but fails (wrong target, not
/// just "command not found") is still worth reporting, but must not abort
/// the search — the next candidate might be the one that handles this ELF's
/// architecture.
fn objcopy_to_raw_binary(elf: &Path, out_img: &Path) {
    const CANDIDATES: &[&str] = &[
        "llvm-objcopy",
        "objcopy",
        "aarch64-linux-gnu-objcopy",
        "aarch64-none-elf-objcopy",
        "aarch64-elf-objcopy",
    ];
    let mut tried = Vec::new();
    for tool in CANDIDATES {
        let status = Command::new(tool)
            .args(["-O", "binary"])
            .arg(elf)
            .arg(out_img)
            .status();
        match status {
            Ok(s) if s.success() => return,
            Ok(s) => tried.push(format!("{tool} (exited {s})")),
            Err(_) => continue, // tool not found on PATH — try the next one
        }
    }
    if tried.is_empty() {
        eprintln!(
            "  error: none of {} found on PATH; can't produce {}",
            CANDIDATES.join(", "),
            out_img.display()
        );
        eprintln!("  install LLVM (provides llvm-objcopy) or a matching-arch GNU binutils");
    } else {
        eprintln!(
            "  error: every objcopy on PATH failed to produce {}:",
            out_img.display()
        );
        for t in &tried {
            eprintln!("    {t}");
        }
        eprintln!("  install LLVM (provides llvm-objcopy) or a matching-arch GNU binutils");
    }
    std::process::exit(1);
}

/// Walk up from `dir` looking for a `font/` subdirectory containing an
/// `.otf`/`.ttf` file — the convention a kernel project's idle-timeout font
/// is found by (e.g. `LingOS/font/square.otf`, found from
/// `LingOS/kernel/x86_64/`). Returns the first match (sorted, for
/// determinism) in the nearest ancestor that has one; `None` if nothing is
/// found within 6 levels up.
fn find_font_asset(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    for _ in 0..6 {
        let d = cur?;
        let font_dir = d.join("font");
        if font_dir.is_dir() {
            let mut candidates: Vec<PathBuf> = std::fs::read_dir(&font_dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    matches!(
                        p.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()),
                        Some(ref e) if e == "otf" || e == "ttf"
                    )
                })
                .collect();
            candidates.sort();
            // Prefer a file literally named "square.*" — this project's
            // chosen console font — over whatever else sorts first
            // alphabetically (e.g. other font assets living alongside it).
            if let Some(square) = candidates
                .iter()
                .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some("square"))
            {
                return Some(square.clone());
            }
            if let Some(first) = candidates.into_iter().next() {
                return Some(first);
            }
        }
        cur = d.parent();
    }
    None
}

/// Same walk-up as `find_font_asset`, but returns the `font/` directory
/// itself rather than a specific file inside it — for assets that live at a
/// known sub-path within it (e.g. `font/i18n/Daemon.otf`) rather than being
/// discovered by extension.
fn find_font_dir(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    for _ in 0..6 {
        let d = cur?;
        let font_dir = d.join("font");
        if font_dir.is_dir() {
            return Some(font_dir);
        }
        cur = d.parent();
    }
    None
}

/// Byte slots reserved for glyphs beyond the primary font's own coverage —
/// currently a couple of Chinese characters for the boot banner, sourced
/// from a CJK-capable fallback font (most small/display fonts, like a
/// project's chosen pixel/ASCII font, don't include CJK glyphs). 0x01/0x02/
/// 0x03 are otherwise-unused control-character slots in a 256-glyph table.
const SPECIAL_GLYPHS: &[(u8, char)] = &[
    (0x01, '灵'), // líng — "spirit/soul", the project's namesake character
    (0x02, '内'), // nèi  — "inner"
    (0x03, '核'), // hé   — "core" (as in "kernel")
];

/// Rasterize `primary` (and, for `SPECIAL_GLYPHS`, `cjk_fallback` if given)
/// into a 256-glyph, 8x16, 1bpp VGA font atlas (`ling_kernel::drivers::vga::load_font`'s
/// expected layout). Printable ASCII (0x20..=0x7E) maps directly to the same
/// Unicode codepoint; anything else is blank unless it's one of the special
/// slots above. Missing glyphs (empty rasterized bitmap) are left blank
/// rather than erroring — fonts commonly don't cover every codepoint.
fn rasterize_vga_font(primary: &[u8], cjk_fallback: Option<&[u8]>) -> [u8; 4096] {
    let mut out = [0u8; 4096];
    let Ok(primary_font) = fontdue::Font::from_bytes(primary, fontdue::FontSettings::default())
    else {
        return out;
    };
    let cjk_font = cjk_fallback
        .and_then(|b| fontdue::Font::from_bytes(b, fontdue::FontSettings::default()).ok());

    for code in 0u32..256 {
        if let Some(&(_, ch)) = SPECIAL_GLYPHS.iter().find(|(b, _)| *b as u32 == code) {
            let font = cjk_font.as_ref().unwrap_or(&primary_font);
            blit_glyph(&mut out, code as usize, font, ch);
        } else if (0x20..=0x7E).contains(&code) {
            let ch = char::from_u32(code).unwrap();
            blit_glyph(&mut out, code as usize, &primary_font, ch);
        }
    }
    out
}

/// Rasterize one glyph at a size tuned to mostly fill an 8x16 cell, centering
/// it (both axes) within the cell before thresholding coverage to 1bpp.
fn blit_glyph(out: &mut [u8; 4096], slot: usize, font: &fontdue::Font, ch: char) {
    let (metrics, bitmap) = font.rasterize(ch, 15.0);
    if metrics.width == 0 || metrics.height == 0 {
        return; // glyph not covered by this font — leave the slot blank
    }
    let y_off = ((16i32 - metrics.height as i32) / 2).max(0) as usize;
    let x_off = ((8i32 - metrics.width as i32) / 2).max(0) as usize;
    for row in 0..metrics.height.min(16) {
        let mut byte = 0u8;
        for col in 0..metrics.width.min(8) {
            if bitmap[row * metrics.width + col] > 128 {
                byte |= 1 << (7usize.saturating_sub(x_off + col));
            }
        }
        let out_row = y_off + row;
        if out_row < 16 {
            out[slot * 16 + out_row] |= byte;
        }
    }
}

/// Generate `src/idle_font.rs`: the rasterized VGA font atlas as a plain byte
/// array, `include!`d (via `mod idle_font;`) by the generated kernel
/// `main.rs` when a font asset was found.
fn gen_idle_font_rs(atlas: &[u8; 4096]) -> String {
    let mut out = String::with_capacity(4096 * 4 + 64);
    out.push_str("pub static IDLE_FONT: [u8; 4096] = [\n");
    for chunk in atlas.chunks(16) {
        out.push_str("    ");
        for b in chunk {
            out.push_str(&format!("{b},"));
        }
        out.push('\n');
    }
    out.push_str("];\n");
    out
}

/// Rasterize one glyph into a 16x16, 1bpp, 32-byte cell (2 bytes/row, MSB =
/// leftmost pixel) — the WM/framebuffer Unicode font's cell size, bigger
/// than `blit_glyph`'s 8x16 VGA-text cell since CJK/Hangul/Thai glyphs need
/// the extra resolution to stay legible. Returns `None` if the font doesn't
/// cover this character (left out of the atlas entirely, rather than a
/// blank entry, so the kernel-side lookup's "not found" fallback applies).
fn blit_glyph16(font: &fontdue::Font, ch: char) -> Option<[u8; 32]> {
    // Bigger than `blit_glyph`'s 15.0 (proportionate to its 8px-wide cell)
    // and a lower coverage threshold: CJK glyphs pack many thin strokes into
    // one cell, and at 15px/threshold-128 most of them anti-aliased down to
    // "mostly background" and vanished almost entirely — confirmed via an
    // actual screendump, not just theory (Thai and the single-stroke Daemon
    // glyphs were fine at the old settings; dense Han/Hangul characters
    // specifically were not).
    let (metrics, bitmap) = font.rasterize(ch, 19.0);
    if metrics.width == 0 || metrics.height == 0 {
        return None;
    }
    let mut out = [0u8; 32];
    // Thai has no real shaping engine here, but its combining vowel/tone marks
    // must sit ABOVE (or BELOW) the consonant, not float in the centre of their
    // own cell. Bake above-marks at the top of the cell and below-marks at the
    // bottom; the renderer then overlays them on the preceding consonant with
    // zero advance (see `font_unicode::draw_utf8_str`). Readable, not perfect.
    let cp = ch as u32;
    let thai_above = cp == 0x0E31 || (0x0E34..=0x0E37).contains(&cp) || (0x0E47..=0x0E4E).contains(&cp);
    let thai_below = (0x0E38..=0x0E3A).contains(&cp);
    let gh = (metrics.height.min(16)) as i32;
    let y_off = if thai_above {
        0usize
    } else if thai_below {
        (16 - gh).max(0) as usize
    } else {
        ((16i32 - metrics.height as i32) / 2).max(0) as usize
    };
    let x_off = ((16i32 - metrics.width as i32) / 2).max(0) as usize;
    for row in 0..metrics.height.min(16) {
        let mut word = 0u16;
        for col in 0..metrics.width.min(16) {
            if bitmap[row * metrics.width + col] > 70 {
                word |= 1 << (15usize.saturating_sub(x_off + col));
            }
        }
        let out_row = y_off + row;
        if out_row < 16 {
            out[out_row * 2] |= (word >> 8) as u8;
            out[out_row * 2 + 1] |= (word & 0xFF) as u8;
        }
    }
    Some(out)
}

/// Rasterize every char in `chars` (deduplicated) from `font_bytes` into
/// `(codepoint, glyph)` pairs, skipping any the font doesn't cover.
fn rasterize_unicode_atlas(chars: &str, font_bytes: &[u8]) -> Vec<(u32, [u8; 32])> {
    let Ok(font) = fontdue::Font::from_bytes(font_bytes, fontdue::FontSettings::default()) else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for ch in chars.chars() {
        if !seen.insert(ch) {
            continue;
        }
        if let Some(glyph) = blit_glyph16(&font, ch) {
            out.push((ch as u32, glyph));
        }
    }
    out
}

/// Generate `src/unicode_font.rs`: two build-time-rasterized glyph tables
/// (curated multi-script text, and the Daemon constructed-script reskin of
/// ASCII — see `ling-kernel`'s `drivers::font_unicode` module doc for what
/// these back), `include!`d by the generated kernel `main.rs` alongside the
/// idle font when either atlas is non-empty.
fn gen_unicode_font_rs(unicode: &[(u32, [u8; 32])], daemon: &[(u32, [u8; 32])]) -> String {
    fn emit(name: &str, entries: &[(u32, [u8; 32])], out: &mut String) {
        out.push_str(&format!(
            "pub static {name}: [(u32, [u8; 32]); {}] = [\n",
            entries.len()
        ));
        for (cp, glyph) in entries {
            out.push_str(&format!("    ({cp}, ["));
            for b in glyph {
                out.push_str(&format!("{b},"));
            }
            out.push_str("]),\n");
        }
        out.push_str("];\n");
    }
    let mut out = String::with_capacity((unicode.len() + daemon.len()) * 96 + 128);
    emit("UNICODE_GLYPHS", unicode, &mut out);
    emit("DAEMON_GLYPHS", daemon, &mut out);
    out
}

/// Recursively collect all .ling files from `src` and copy them flat into `dst`.
/// Also descends into 灵源/ and src/ sub-directories (ling-fu convention).
fn copy_ling_sources(src: &Path, dst: &Path) {
    let Ok(entries) = std::fs::read_dir(src) else { return };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else { continue };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            let dname = path.file_name().unwrap_or_default().to_string_lossy();
            if !dname.starts_with('.')
                && !matches!(
                    dname.as_ref(),
                    "灵碑" | "target" | "dist" | "node_modules" | "AST" | "cache"
                )
            {
                copy_ling_sources(&path, dst);
            }
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("ling" | "灵" | "霊" | "령" | "ลิง")
        ) {
            if let Some(name) = path.file_name() {
                let _ = std::fs::copy(&path, dst.join(name));
            }
        }
    }
}

/// The build script written into each generated app crate. It embeds `app.ico`
/// (produced by `ling build`) into the Windows executable; on other targets, or
/// if no icon was generated, it does nothing.
fn gen_build_rs() -> String {
    r#"// Generated by `ling build` — embeds the app icon on Windows.
use std::path::Path;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if !Path::new("app.ico").exists() {
        return;
    }
    println!("cargo:rerun-if-changed=app.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("app.ico");
    if let Err(e) = res.compile() {
        println!("cargo:warning=icon embed skipped ({e})");
    }
}
"#
    .to_string()
}

/// Generate Cargo.toml for standard app builds. Both call sites (build_native's
/// AOT and standard paths) immediately overwrite this with gen_native_cargo_toml
/// right after — this first write only matters for the (currently unused, kept
/// for parity) build-dependency name it declares, which must match gen_build_rs's
/// `winresource::WindowsResource` reference above regardless of which of the two
/// Cargo.toml writes ends up being final on disk.
fn gen_app_cargo_toml(name: &str, version: &str, ling_root: &Path) -> String {
    let root_str = ling_root.display().to_string().replace('\\', "/");
    // LING_APP_FEATURES="llm,web" turns on features of the ling crate inside the built app (default: none)
    let feats = std::env::var("LING_APP_FEATURES")
        .ok()
        .map(|f| f.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).map(|x| format!("\"{x}\"")).collect::<Vec<_>>().join(", "))
        .filter(|f| !f.is_empty())
        .map(|f| format!(", features = [{f}]"))
        .unwrap_or_default();
    format!(
        r#"[workspace]
[package]
name = "{name}"
version = "{version}"
edition = "2021"
build = "build.rs"

[[bin]]
name = "{name}"
path = "src/main.rs"

[dependencies]
ling = {{ path = "{root_str}", package = "ling-lang"{feats} }}

[build-dependencies]
winresource = "0.1"

[profile.release]
lto = "fat"
codegen-units = 1
opt-level = 3
panic = "abort"
strip = true
"#
    )
}

/// Generate Cargo.toml for LingOS userspace (no_std, links to ling-user).
fn gen_user_cargo_toml(name: &str, version: &str, ling_root: &Path) -> String {
    let root_str = ling_root.display().to_string().replace('\\', "/");
    // LING_APP_FEATURES="llm,web" turns on features of the ling crate inside the built app (default: none)
    let feats = std::env::var("LING_APP_FEATURES")
        .ok()
        .map(|f| f.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).map(|x| format!("\"{x}\"")).collect::<Vec<_>>().join(", "))
        .filter(|f| !f.is_empty())
        .map(|f| format!(", features = [{f}]"))
        .unwrap_or_default();
    format!(
        r#"[workspace]
[package]
name = "{name}"
version = "{version}"
edition = "2021"
build = "build.rs"

[[bin]]
name = "{name}"
path = "src/main.rs"

[dependencies]
ling-user = {{ path = "{root_str}/crates/ling-user" }}

[build-dependencies]
cc = "1.0"

[profile.release]
lto = "fat"
codegen-units = 1
opt-level = 3
panic = "abort"
strip = true
"#
    )
}

fn gen_user_main_rs() -> String {
    r#"#![no_std]
#![no_main]

extern crate ling_user;
"#
    .to_string()
}

fn gen_user_build_rs() -> String {
    r#"fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bins=-static");
    println!("cargo:rustc-link-arg-bins=-n");
    println!("cargo:rustc-link-arg-bins=-T{}/linker.ld", manifest_dir);
    println!("cargo:rustc-link-arg-bins={}/entry.o", manifest_dir);
    println!("cargo:rerun-if-changed=entry.o");
    println!("cargo:rerun-if-changed=linker.ld");
}
"#
    .to_string()
}

/// Generate Cargo.toml for kernel (no_std, no default features, links to ling-kernel).
fn gen_kernel_cargo_toml(name: &str, version: &str, ling_root: &Path, graphics: bool) -> String {
    let root_str = ling_root.display().to_string().replace('\\', "/");
    let ling_kernel_dep = if graphics {
        format!(
            r#"{{ path = "{root_str}/crates/ling-kernel", features = ["request_framebuffer"] }}"#
        )
    } else {
        format!(r#"{{ path = "{root_str}/crates/ling-kernel" }}"#)
    };
    format!(
        r#"[workspace]
[package]
name = "{name}"
version = "{version}"
edition = "2021"
build = "build.rs"

[[bin]]
name = "{name}"
path = "src/main.rs"

[dependencies]
ling-kernel = {ling_kernel_dep}

[build-dependencies]
cc = "1.0"

[profile.release]
lto = "fat"
codegen-units = 1
opt-level = 3
panic = "abort"
strip = true
"#
    )
}

/// Build the `, features = [...]` clause for the `ling` dependency of a native
/// build. Features come from the manifest's `ling-features` and the
/// LING_APP_FEATURES env var ("web,llm"), unioned (manifest first, de-duplicated,
/// order preserved). Returns an empty string when there are none.
fn cargo_feature_clause(manifest_features: &[String]) -> String {
    let mut feats: Vec<String> = Vec::new();
    let mut add = |f: &str| {
        let f = f.trim();
        if !f.is_empty() && !feats.iter().any(|e| e == f) {
            feats.push(f.to_string());
        }
    };
    for f in manifest_features {
        add(f);
    }
    if let Ok(env) = std::env::var("LING_APP_FEATURES") {
        for f in env.split(',') {
            add(f);
        }
    }
    if feats.is_empty() {
        return String::new();
    }
    let list = feats.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ");
    format!(", features = [{list}]")
}

/// Generate Cargo.toml for the standard (embedded-interpreter) and `--aot`
/// native build paths — win/lin/mac, as opposed to `gen_kernel_cargo_toml`'s
/// no_std kernel targets. Both generated `src/main.rs` variants (`gen_main_rs`,
/// `gen_aot_main_rs`) call into the `ling` library crate (`ling::run`,
/// `ling::runtime::init_aot_runtime`, `ling::unpack_resources`) and both
/// generated `build.rs` variants (`gen_build_rs`, `gen_aot_build_rs`) embed
/// the Windows icon via `winresource` — this is the one Cargo.toml both
/// share. `package = "ling-lang"` remaps the path-dependency's crate name to
/// match: the workspace's `[lib] name = "ling"` already makes it *available*
/// as `ling`, but the dependency's own TOML key doesn't have to agree with
/// that without this, so this makes it explicit rather than relying on the
/// default matching by coincidence.
fn gen_native_cargo_toml(name: &str, version: &str, ling_root: &Path, manifest_features: &[String]) -> String {
    let root_str = ling_root.display().to_string().replace('\\', "/");
    let feats = cargo_feature_clause(manifest_features);
    format!(
        r#"[workspace]
[package]
name = "{name}"
version = "{version}"
edition = "2021"
build = "build.rs"

[[bin]]
name = "{name}"
path = "src/main.rs"

[dependencies]
ling = {{ path = "{root_str}", package = "ling-lang"{feats} }}

[build-dependencies]
winresource = "0.1"

[profile.release]
# Keep these in sync with ling's own [profile.release] (see this crate's Cargo.toml):
# fat LTO -- or codegen-units = 1, which forces effectively the same single-unit
# shape -- miscompiles the Cranelift JIT this exe embeds (JIT-compiling functions
# with 14-16 parameters segfaults during codegen). Dropping LTO removes the
# miscompilation trigger; it is the safe fix, not a workaround. opt-level = 3 and
# strip keep the packed exe fast and small.
lto = false
codegen-units = 16
opt-level = 3
strip = true
"#
    )
}

/// Generate `src/main.rs` for kernel builds: no_std, no_main. The multiboot2
/// header and the real ELF entry point (`_start`) both live in
/// `ling_kernel::arch::boot` now, not here — GRUB's Multiboot2 handoff lands in
/// 32-bit protected mode with paging off even for a 64-bit ELF (confirmed by
/// an actual QEMU boot: jumping straight into 64-bit-compiled code from
/// there triple-faults immediately), so getting into a state where this
/// file's 64-bit-compiled `kernel_entry` is safe to run at all takes a real
/// assembly trampoline (page tables, PAE, EFER.LME, a 64-bit GDT) — see
/// `boot32.rs`'s doc comment. `_start` there calls `kernel_entry` once that's
/// done, mirroring the aarch64/Raspberry Pi boot path's own `kernel_entry`
/// convention (see `gen_rpi_kernel_main_rs`) so both platforms' generated
/// main.rs stay structurally identical.
///
/// `idle_font` is `Some` when a build-time-rasterized VGA font was found (see
/// `find_font_asset`/`rasterize_vga_font`) — it names the generated module
/// (`idle_font.rs`, written alongside this file) holding the byte array, and
/// gets registered with `ling_kernel::drivers::vga::set_idle_font` before the kernel's
/// own code runs, so `keyboard::read_char`'s idle timer can swap to it later.
fn gen_kernel_main_rs(idle_font: Option<&str>, unicode_font: Option<&str>) -> String {
    // Plain string substitution (not `format!`) — the template below is full
    // of literal Rust-code braces that `format!` would otherwise try to
    // parse as placeholders.
    let idle_font_mod = idle_font.map(|m| format!("mod {m};\n")).unwrap_or_default();
    let idle_font_reg = idle_font
        .map(|m| format!("        ling_kernel::drivers::vga::set_idle_font(&{m}::IDLE_FONT);\n"))
        .unwrap_or_default();
    let unicode_font_mod = unicode_font.map(|m| format!("mod {m};\n")).unwrap_or_default();
    let unicode_font_reg = unicode_font
        .map(|m| {
            format!(
                "        ling_kernel::drivers::font_unicode::set_unicode_atlas(&{m}::UNICODE_GLYPHS);\n        ling_kernel::drivers::font_unicode::set_daemon_atlas(&{m}::DAEMON_GLYPHS);\n"
            )
        })
        .unwrap_or_default();
    let template = r#"#![no_std]
#![no_main]

// Nothing below references `ling_kernel` by path — only `entry.o`'s compiled
// code calls its `#[no_mangle] extern "C"` functions, which is invisible to
// rustc's own "is this dependency used" tracking. Without this, rustc never
// links ling-kernel's rlib in at all, and the link fails with "undefined
// symbol: ling_kernel_vga_clear" (or whichever intrinsic is first referenced).
extern crate ling_kernel;

/*IDLE_FONT_MOD*/
/*UNICODE_FONT_MOD*/

extern "C" {
    fn __main__() -> u64;
}

// A silent `loop {}` here makes every kernel panic indistinguishable from a
// hardware deadlock -- confirmed the hard way debugging the WM target, where
// the actual cause (a font8x8 glyph-table index panic) looked identical to a
// PS/2 handshake hang until this was added. Prints "PANIC" plus the
// panicking file:line (no message formatting -- no_std/no_alloc here, and
// location alone is enough to find it) to serial before halting.
fn panic_write_u32(n: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    let mut v = n;
    if v == 0 {
        ling_kernel::drivers::serial::write(b"0");
        return;
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    ling_kernel::drivers::serial::write(&buf[i..]);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    ling_kernel::drivers::serial::write(b"\nPANIC");
    if let Some(loc) = info.location() {
        ling_kernel::drivers::serial::write(b" at ");
        ling_kernel::drivers::serial::write(loc.file().as_bytes());
        ling_kernel::drivers::serial::write(b":");
        panic_write_u32(loc.line());
    }
    ling_kernel::drivers::serial::write(b"\n");
    loop {
        unsafe { core::arch::asm!("hlt") };
    }
}

#[no_mangle]
pub extern "C" fn kernel_entry() -> ! {
    unsafe {
/*IDLE_FONT_REG*/
/*UNICODE_FONT_REG*/
        __main__();
    }
    loop {
        unsafe { core::arch::asm!("hlt"); }
    }
}
"#;
    template
        .replace("/*IDLE_FONT_MOD*/", &idle_font_mod)
        .replace("/*IDLE_FONT_REG*/", &idle_font_reg)
        .replace("/*UNICODE_FONT_MOD*/", &unicode_font_mod)
        .replace("/*UNICODE_FONT_REG*/", &unicode_font_reg)
}

/// Generate `build.rs` for kernel builds: links entry.o, multiboot.o, and linker script.
fn gen_kernel_build_rs() -> String {
    r#"fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // NOTE: no `-nostartfiles` here — that's a cc-frontend flag, not a raw
    // ld/lld one, and rustc links `*-unknown-none` targets by invoking the
    // linker directly (no cc frontend in between).
    println!("cargo:rustc-link-arg-bins=-static");
    println!("cargo:rustc-link-arg-bins=-n");
    println!("cargo:rustc-link-arg-bins=-T{}/linker.ld", manifest_dir);
    println!("cargo:rustc-link-arg-bins={}/entry.o", manifest_dir);
    println!("cargo:rerun-if-changed=entry.o");
    println!("cargo:rerun-if-changed=linker.ld");
}
"#
    .to_string()
}

/// Generate `src/main.rs` for Raspberry Pi (aarch64) kernel builds: no_std,
/// no_main, no multiboot header (RPi firmware loads `kernel8.img` as a raw
/// binary at a fixed address — there's no header/magic to look for). The
/// actual `_start` — parking secondary cores, setting up the stack, zeroing
/// .bss — lives in `ling_kernel::arch::boot` since it needs real assembly before
/// any Rust code (including this generated file) can safely run; this just
/// supplies the `kernel_entry` that boot stub calls into.
fn gen_rpi_kernel_main_rs() -> String {
    r#"#![no_std]
#![no_main]

// See the equivalent comment in `gen_kernel_main_rs` — forces ling-kernel's
// rlib to actually be linked (the `zero_bss` call below would do this too,
// but keep both: it's the correct idiom and doesn't depend on this function
// body never changing).
extern crate ling_kernel;

extern "C" {
    fn __main__() -> u64;
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    ling_kernel::panic_report(info)
}

#[no_mangle]
pub extern "C" fn kernel_entry() -> ! {
    unsafe {
        ling_kernel::arch::boot::zero_bss();
        __main__();
    }
    loop {
        unsafe { core::arch::asm!("wfi"); }
    }
}
"#
    .to_string()
}

/// Linker script for x86_64 kernel with multiboot2 header.
const KERNEL_LINKER_SCRIPT: &str = r#"OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

SECTIONS {
    /* 16 MiB, not 1 MiB: UEFI firmware keeps memory of its own in the low
       16 MiB (OVMF's ACPI NVS sits at 8 MiB, inside a kernel linked at 1 MiB),
       and the kernel must load where nothing lives. GRUB / lingboot.efi load
       by the ELF's addresses; the BIOS disk boot reads it from its header. */
    . = 16M;

    .multiboot : ALIGN(8) {
        KEEP(*(.ling_multiboot))
    }

    _text_start = .;
    .text : ALIGN(4096) {
        *(.text .text.*)
    }
    _text_end = .;

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
    }
    _rodata_end = .;

    .data : ALIGN(4096) {
        *(.data .data.*)
    }

    .bss : ALIGN(4096) {
        *(.bss .bss.*)
        *(COMMON)
    }

    . = ALIGN(4096);
    _kernel_end = .;

    /DISCARD/ : {
        *(.eh_frame)
        *(.comment)
        *(.note.*)
    }
}
"#;

/// Linker script for the Raspberry Pi (aarch64) kernel. Entry at `0x80000` —
/// the standard AArch64 no-devicetree load address RPi firmware jumps to.
/// Defines `__bss_start`/`__bss_end` (zeroed by `ling_kernel::arch::boot::zero_bss`
/// before any Rust code runs — unlike the GRUB/Multiboot2 path, raw
/// `kernel8.img` loading has no ELF program headers to zero .bss for us) and
/// a `_stack_top` a few pages past the end of .bss for the boot stub's `sp`.
const RPI_LINKER_SCRIPT: &str = r#"OUTPUT_FORMAT(elf64-littleaarch64)
ENTRY(_start)

SECTIONS {
    . = 0x80000;

    _text_start = .;
    .text : ALIGN(4096) {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }
    _text_end = .;

    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
    }
    _rodata_end = .;

    .data : ALIGN(4096) {
        *(.data .data.*)
    }

    .bss (NOLOAD) : ALIGN(16) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }

    . = ALIGN(16);
    . += 0x100000; /* 1MB boot stack: it sits right above .bss (heap/frame
                      free lists), so an overflow silently corrupts the
                      allocator -- fontdue's font parse needed far more than 16KB */
    _stack_top = .;

    . = ALIGN(4096);
    _kernel_end = .;

    /DISCARD/ : {
        *(.eh_frame)
        *(.comment)
        *(.note.*)
    }
}
"#;

/// Pick the icon source: explicit `--icon` flag, else the manifest field, else
/// the bundled default logo from the ling-lang repo. `None` if nothing is found.
fn resolve_icon(cli: Option<&Path>, project: &LingProject, ling_root: &Path) -> Option<PathBuf> {
    // Explicit --icon / manifest icon wins, but if the file is missing we warn
    // and fall through to the bundled default rather than shipping no icon.
    for candidate in [cli.map(Path::to_path_buf), project.icon.clone()]
        .into_iter()
        .flatten()
    {
        if candidate.exists() {
            return Some(candidate);
        }
        eprintln!(
            "  [icon] '{}' not found; using default",
            candidate.display()
        );
    }
    // Repo-bundled logo first; the website checkout (now a sibling of the repo,
    // formerly nested inside it) is a fallback for older trees.
    [
        ling_root.join("assets/ling-logo.svg"),
        ling_root.join("../ling-lang.org/images/logo.svg"),
        ling_root.join("ling-lang.org/images/logo.svg"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

fn gen_main_rs(entry_file: &str, packed: bool, portable: Option<&str>) -> String {
    // LING_APP_INTERP=<dir>: a portable launcher. The app runs on the Cranelift JIT (run_jit, which falls back to the tree-walker for
    // programs it cannot compile) from `<dir>/<entry>` next to the exe (the folder is
    // assembled by the caller), with the exe's folder as the working directory so assets, settings and projects live beside it.
    // Startup errors go to lingstation.log because the windows build has no console.
    // The manifest's `portable = "<dir>"` does the same as the environment variable.
    // With --pack as well, the exe carries every include and the entry inside it: it unpacks them
    // (ling::unpack_resources, which also makes that folder the working directory) and runs the
    // interpreter there, so one self-contained file behaves exactly like `ling run --interp`.
    let portable_dir = std::env::var("LING_APP_INTERP").ok().or_else(|| portable.map(str::to_string));
    if let Some(dir) = portable_dir {
        let (res_mod, unpack) = if packed {
            ("mod resources;
", "    ling::unpack_resources(env!(\"CARGO_PKG_NAME\"), resources::RESOURCES);
")
        } else {
            ("", "")
        };
        return format!(
            r#"// Built by ling build (portable launcher) — no console window on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
{res_mod}
fn main() {{
    if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {{
        let _ = std::env::set_current_dir(d);
    }}
{unpack}    let entry = "{dir}/{entry_file}";
    let fail = |msg: String| -> ! {{
        let _ = std::fs::write("lingstation.log", &msg);
        eprintln!("{{msg}}");
        std::process::exit(1);
    }};
    let source = match std::fs::read_to_string(entry) {{
        Ok(s) => s,
        Err(e) => fail(format!("cannot read {{entry}}: {{e}} (keep the exe next to its ling, assets and instruments folders)")),
    }};
    std::env::set_var("RUST_BACKTRACE", "1");
    if let Err(e) = ling::run_jit(&source, Some(std::path::PathBuf::from("{dir}")), Some(entry)) {{
        fail(e);
    }}
}}
"#
        );
    }
    // When packing, pull in the generated resource table and self-extract it
    // before running so every path-based asset loader finds its files on disk.
    let res_mod = if packed { "mod resources;\n" } else { "" };
    let unpack = if packed {
        "    ling::unpack_resources(env!(\"CARGO_PKG_NAME\"), resources::RESOURCES);\n"
    } else {
        ""
    };
    format!(
        r#"// Built by ling build — no console window on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
{res_mod}
fn main() {{
    const SOURCE: &str = include_str!("../{entry_file}");
{unpack}    let lang = ling::detect_language(SOURCE);
    if lang != "English" {{
        eprintln!("[language: {{}}]", lang);
    }}
    if let Err(e) = ling::run_jit(SOURCE, None, None) {{
        eprintln!("{{e}}");
        std::process::exit(1);
    }}
}}
"#
    )
}

/// Generate `src/main.rs` for AOT builds: initializes runtime, calls compiled code.
fn gen_aot_main_rs(packed: bool) -> String {
    let res_mod = if packed { "mod resources;\n" } else { "" };
    let unpack = if packed {
        "    ling::unpack_resources(env!(\"CARGO_PKG_NAME\"), resources::RESOURCES);\n"
    } else {
        ""
    };
    format!(
        r#"// Built by ling build --aot — no console window on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
{res_mod}
fn main() {{
    ling::runtime::init_aot_runtime();
{unpack}
    extern "C" {{
        fn __main__() -> u64;
    }}

    unsafe {{
        __main__();
    }}
}}
"#
    )
}

/// Generate `build.rs` for AOT builds: links the compiled object directly into
/// the binary (no archiver needed) and embeds the app icon on Windows.
fn gen_aot_build_rs() -> String {
    r#"// Generated by `ling build --aot`. Links the AOT-compiled object file.
use std::path::Path;

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let obj = Path::new(&manifest_dir).join("entry.o");
    println!("cargo:rustc-link-arg={}", obj.display());
    println!("cargo:rerun-if-changed=entry.o");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && Path::new("app.ico").exists()
    {
        println!("cargo:rerun-if-changed=app.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("app.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon embed skipped ({e})");
        }
    }
}
"#
    .to_string()
}

// ── [includes] resource handling ───────────────────────────────────────────────

/// An app pack (ling-kernel appfs.rs reads it): "LINGPAK1", u32 files, u32 length of the app's
/// name, the name; then per file u32 name length, u64 offset, u64 size, the name; then the data,
/// each file on a 16-byte boundary. Little endian.
fn make_pack(app: &str, files: &[(String, PathBuf)]) -> Vec<u8> {
    let data: Vec<Vec<u8>> = files.iter().map(|(_, p)| std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))).collect();
    let mut at = (16 + app.len() + files.iter().map(|f| 20 + f.0.len()).sum::<usize>()).next_multiple_of(16);
    let mut out = b"LINGPAK1".to_vec();
    out.extend((files.len() as u32).to_le_bytes());
    out.extend((app.len() as u32).to_le_bytes());
    out.extend(app.as_bytes());
    for ((name, _), d) in files.iter().zip(&data) {
        out.extend((name.len() as u32).to_le_bytes());
        out.extend((at as u64).to_le_bytes());
        out.extend((d.len() as u64).to_le_bytes());
        out.extend(name.as_bytes());
        at = (at + d.len()).next_multiple_of(16);
    }
    for d in &data {
        out.resize(out.len().next_multiple_of(16), 0);
        out.extend(d);
    }
    out
}

/// Parse the manifest `[includes]` block (or an inline `includes = [...]`).
/// Accepts the section form the user writes:
///   [includes]
///   "/music/*.wav",
///   "/font/*.otf",
/// Patterns are returned verbatim (leading `/`/`./` stripped later).
/// `includes_os = ["a", "b"]` (one line) — None when the manifest has no such key.
fn parse_includes_os(text: &str) -> Option<Vec<String>> {
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("includes_os").and_then(|r| r.trim_start().strip_prefix('=')) {
            let mut out = Vec::new();
            collect_quoted(rest, &mut out);
            return Some(out);
        }
    }
    None
}

/// `[app.<name>]` sections: entry (required), root (default: the entry's
/// folder's parent, i.e. `<app>/ling/main.ling` -> `<app>`), includes.
fn parse_bundle_apps(text: &str, base: &Path) -> Vec<BundleApp> {
    let mut apps: Vec<BundleApp> = Vec::new();
    let mut cur: Option<(String, Option<PathBuf>, Option<PathBuf>, Vec<String>)> = None;
    let flush = |cur: &mut Option<(String, Option<PathBuf>, Option<PathBuf>, Vec<String>)>, apps: &mut Vec<BundleApp>| {
        if let Some((name, entry, root, includes)) = cur.take() {
            let Some(entry) = entry else {
                eprintln!("error: [app.{name}] needs an entry = \"<path/to/main.ling>\"");
                std::process::exit(1);
            };
            let root = root.unwrap_or_else(|| {
                let dir = entry.parent().unwrap_or(Path::new("."));
                dir.parent().unwrap_or(dir).to_path_buf()
            });
            apps.push(BundleApp { name, entry, root, includes });
        }
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            flush(&mut cur, &mut apps);
            if let Some(name) = line.strip_prefix("[app.").and_then(|r| r.strip_suffix(']')) {
                cur = Some((sanitise_name(name.trim()), None, None, Vec::new()));
            }
            continue;
        }
        let Some(app) = cur.as_mut() else { continue };
        if let Some(v) = toml_kv(line, "entry") {
            app.1 = Some(base.join(v));
        } else if let Some(v) = toml_kv(line, "root") {
            app.2 = Some(base.join(v));
        } else if let Some(rest) = line.strip_prefix("includes").and_then(|r| r.trim_start().strip_prefix('=')) {
            collect_quoted(rest, &mut app.3);
        }
    }
    flush(&mut cur, &mut apps);
    apps
}

fn parse_includes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_section = false;
    let mut in_app = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            // [includes] (English) or [包含] (Chinese)
            in_section = line == "[includes]" || line == "[包含]";
            in_app = line.starts_with("[app.");
            continue;
        }
        if in_app {
            continue;
        }
        // Inline array form: includes = ["a", "b"]  /  包含 = [...]
        if let Some(rest) = line
            .strip_prefix("includes")
            .or_else(|| line.strip_prefix("包含"))
            .and_then(|r| r.trim_start().strip_prefix('='))
        {
            collect_quoted(rest, &mut out);
            continue;
        }
        if in_section {
            collect_quoted(line, &mut out);
        }
    }
    out
}

/// Parse `targets = ["win", "lingos", "lingos-rpi", ...]`: the platforms `ling build` builds
/// when the command line gives no `--platform`. Empty when the manifest names none, and the
/// caller then falls back to the host platform plus web.
fn parse_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_app = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_app = line.starts_with("[app.");
            continue;
        }
        if in_app || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("targets")
            .and_then(|r| r.trim_start().strip_prefix('='))
        {
            collect_quoted(rest, &mut out);
        }
    }
    out.iter().map(|s| s.to_lowercase()).collect()
}

/// Parse `ling-features = ["web", ...]` from a manifest's top level: the `ling`
/// crate features to enable in the built native exe. Feature names are
/// case-sensitive, so (unlike `parse_targets`) they are kept verbatim.
fn parse_ling_features(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_app = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_app = line.starts_with("[app.");
            continue;
        }
        if in_app || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("ling-features")
            .and_then(|r| r.trim_start().strip_prefix('='))
        {
            collect_quoted(rest, &mut out);
        }
    }
    out
}

/// The `NativePlatform::dir_name` a platform name or alias stands for (the same aliases
/// `--platform` and `targets` take), for the OS-native desktop platforms.
fn native_dir_for_alias(a: &str) -> Option<&'static str> {
    match a {
        "win" | "windows" => Some("windows"),
        "lin" | "linux" => Some("linux"),
        "mac" | "macos" | "darwin" => Some("macos"),
        "macarm" | "mac-arm" | "mac-arm64" | "macos-arm64" | "apple-silicon" => Some("macos-arm64"),
        "pios" | "pi" | "raspios" | "linux-arm64" | "linarm" | "arm64" => Some("linux-arm64"),
        _ => None,
    }
}

/// Parse every top-level `ling-features-<platform> = [...]` line: the per-platform overrides of
/// `ling-features`. Each is `(dir_name, features)`; an empty list is a real answer (no features
/// for that platform). Unknown platform names are ignored, as is the whole line for an older
/// `ling`, which only knows the global key.
fn parse_ling_features_per(text: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut in_app = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_app = line.starts_with("[app.");
            continue;
        }
        if in_app || line.starts_with('#') {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else { continue };
        let Some(plat) = key.trim().strip_prefix("ling-features-") else { continue };
        let Some(dir) = native_dir_for_alias(plat.trim()) else { continue };
        let mut v = Vec::new();
        collect_quoted(rest, &mut v);
        out.retain(|(d, _)| d != dir);
        out.push((dir.to_string(), v));
    }
    out
}

/// Push every `"..."`-quoted substring of `s` into `out`.
fn collect_quoted(s: &str, out: &mut Vec<String>) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some(end) = s[i + 1..].find('"') {
                let val = &s[i + 1..i + 1 + end];
                if !val.is_empty() {
                    out.push(val.to_string());
                }
                i += end + 2;
                continue;
            }
        }
        i += 1;
    }
}

/// Load ignore patterns from `ling.ignore` (or `.lingignore`) at the project
/// root. One pattern per line, `#` comments. Same glob syntax as `[includes]`;
/// a plain path (with or without a trailing `/`) excludes that file or the
/// whole subtree under a directory. Applied to `[includes]` expansion so junk
/// (recordings, saves, editor litter) never gets packed into a build — the
/// same file `lingfu publish` uses to filter the uploaded tarball.
fn load_ignore_patterns(root: &Path) -> Vec<String> {
    let mut pats = Vec::new();
    for name in ["ling.ignore", ".lingignore"] {
        if let Ok(text) = std::fs::read_to_string(root.join(name)) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let line = line
                    .trim_start_matches("./")
                    .trim_start_matches('/')
                    .trim_end_matches('/');
                if !line.is_empty() {
                    pats.push(line.replace('\\', "/"));
                }
            }
        }
    }
    pats
}

/// True when `rel` (forward-slash relative path) matches an ignore pattern.
fn is_ignored(pats: &[String], rel: &str) -> bool {
    pats.iter().any(|p| {
        if p.contains('*') || p.contains('?') {
            glob_match(p, rel)
        } else {
            rel == p || rel.starts_with(&format!("{p}/"))
        }
    })
}

/// Expand the manifest's include patterns against the project root into a list of
/// `(relative-path-with-forward-slashes, absolute-path)` files. Files matching
/// `ling.ignore` are excluded.
fn expand_includes(project: &LingProject) -> Vec<(String, PathBuf)> {
    let root = project.embed_root.as_ref().unwrap_or(&project.source_dir);
    expand_includes_in(root, &project.includes)
}

/// `includes` globs resolved under `root`: `(relative name, absolute path)`.
fn expand_includes_in(root: &Path, includes: &[String]) -> Vec<(String, PathBuf)> {
    let mut all: Vec<(String, PathBuf)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let files = walk_files(root); // (rel, abs) for the whole tree, once
    let ignore = load_ignore_patterns(root);
    let mut skipped = 0usize;

    for pat in includes {
        // A leading `!` makes a glob / directory an explicit request too: its
        // matches are embedded even where the app's ling.ignore excludes them
        // (LingDev keeps projects/ out of publishing, but a LingOS image wants
        // the sample projects' scenes on board).
        let (pat, force) = match pat.trim().strip_prefix('!') {
            Some(rest) => (rest, true),
            None => (pat.trim(), false),
        };
        let pat = pat.trim_start_matches("./").trim_start_matches('/');
        if pat.is_empty() {
            continue;
        }
        let has_glob = pat.contains('*') || pat.contains('?');
        if !has_glob {
            let abs = root.join(pat);
            if abs.is_dir() {
                // A bare directory means "everything under it".
                let prefix = format!("{}/", pat.replace('\\', "/"));
                for (rel, abs) in &files {
                    if rel.starts_with(&prefix) {
                        if !force && is_ignored(&ignore, rel) {
                            skipped += 1;
                            continue;
                        }
                        if seen.insert(rel.clone()) {
                            all.push((rel.clone(), abs.clone()));
                        }
                    }
                }
            } else if abs.is_file() {
                // An exact file path is an explicit request: it's embedded even
                // when an ignore file excludes it (e.g. a project folder kept
                // out of git), unlike glob and directory matches.
                let rel = pat.replace('\\', "/");
                if seen.insert(rel.clone()) {
                    all.push((rel, abs));
                }
            } else {
                eprintln!("  [includes] no match for '{pat}'");
            }
            continue;
        }
        let mut matched = false;
        for (rel, abs) in &files {
            if glob_match(pat, rel) {
                if !force && is_ignored(&ignore, rel) {
                    skipped += 1;
                    matched = true; // pattern did match; the file is just excluded
                    continue;
                }
                if seen.insert(rel.clone()) {
                    all.push((rel.clone(), abs.clone()));
                    matched = true;
                }
            }
        }
        if !matched {
            eprintln!("  [includes] no match for '{pat}'");
        }
    }
    if skipped > 0 {
        println!("  ling.ignore: excluded {skipped} file(s)");
    }
    all
}

/// Recursively list every file under `root` as `(relative-forward-slash, absolute)`,
/// skipping build/output directories.
fn walk_files(root: &Path) -> Vec<(String, PathBuf)> {
    fn rec(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                // Don't descend into generated/output trees.
                if matches!(
                    name.as_ref(),
                    ".ling-build" | "灵碑" | "target" | "dist" | ".git"
                ) {
                    continue;
                }
                rec(base, &path, out);
            } else if let Ok(rel) = path.strip_prefix(base) {
                out.push((rel.to_string_lossy().replace('\\', "/"), path.clone()));
            }
        }
    }
    let mut out = Vec::new();
    rec(root, root, &mut out);
    out
}

/// Glob match with `/`-aware segments: `*`/`?` stay within a path segment,
/// while a `**` segment matches across any number of segments.
fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let seg: Vec<&str> = path.split('/').collect();
    seg_match(&pat, &seg)
}

fn seg_match(pat: &[&str], seg: &[&str]) -> bool {
    match pat.first() {
        None => seg.is_empty(),
        Some(&"**") => {
            // Match zero or more path segments.
            (0..=seg.len()).any(|i| seg_match(&pat[1..], &seg[i..]))
        },
        Some(p) => match seg.first() {
            Some(s) if wildcard(p.as_bytes(), s.as_bytes()) => seg_match(&pat[1..], &seg[1..]),
            _ => false,
        },
    }
}

/// `*` (any run) and `?` (one char) matching within a single segment.
fn wildcard(pat: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let (mut star, mut mark) = (usize::MAX, 0);
    while si < s.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star = pi;
            mark = si;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Copy each resource into `<build_dir>/res/<rel>` and generate
/// `src/resources.rs` mapping every relative path to its `include_bytes!`.
fn write_packed_resources(build_dir: &Path, resources: &[(String, PathBuf)]) {
    let res_root = build_dir.join("res");
    let mut entries = String::new();
    for (rel, abs) in resources {
        let dst = res_root.join(rel);
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::copy(abs, &dst) {
            eprintln!("  pack copy {rel}: {e}");
            continue;
        }
        // include_bytes! path is relative to src/resources.rs → ../res/<rel>.
        entries.push_str(&format!(
            "    ({rel:?}, include_bytes!(\"../res/{rel}\")),\n"
        ));
    }
    let module = format!(
        "// Generated by `ling build --pack`. Embedded resource table.\n\
         pub static RESOURCES: &[(&str, &[u8])] = &[\n{entries}];\n"
    );
    let _ = std::fs::write(build_dir.join("src/resources.rs"), module);
}

/// Custom target-spec name for the hardware-SSE LingOS x86_64 kernel/app target.
const LINGOS_X86_64_TARGET: &str = "x86_64-lingos";

/// The `x86_64-lingos.json` target spec: `x86_64-unknown-none` with hardware
/// SSE/SSE2 float instead of softfloat. The kernel enables SSE at boot
/// (CR4.OSFXSR | OSXMMEXCPT, see `arch/x86_64/boot.rs`), so hardware float is
/// safe here AND is required for the RustCrypto AEAD-MAC crates (poly1305 for
/// XChaCha20-Poly1305, polyval for AES-GCM) that LLVM cannot legalize on a
/// no-SSE softfloat target ("Do not know how to split the result of this
/// operator!"). Derived verbatim from
/// `rustc --print target-spec-json --target x86_64-unknown-none`, then dropping
/// `"rustc-abi": "softfloat"` and setting `features` to `+sse,+sse2` (AVX stays
/// off — the boot code does not enable XSAVE/AVX state).
const LINGOS_X86_64_TARGET_JSON: &str = r#"{
  "arch": "x86_64",
  "code-model": "kernel",
  "cpu": "x86-64",
  "crt-objects-fallback": "false",
  "data-layout": "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
  "disable-redzone": true,
  "features": "+sse,+sse2",
  "linker": "rust-lld",
  "linker-flavor": "gnu-lld",
  "llvm-target": "x86_64-unknown-none-elf",
  "max-atomic-width": 64,
  "metadata": {
    "description": "LingOS freestanding x86_64, hardware SSE/SSE2 (boot sets CR4.OSFXSR)",
    "host_tools": false,
    "std": false,
    "tier": 2
  },
  "panic-strategy": "abort",
  "plt-by-default": false,
  "position-independent-executables": true,
  "relro-level": "full",
  "stack-probes": {
    "kind": "inline"
  },
  "static-position-independent-executables": true,
  "supported-sanitizers": [
    "kcfi",
    "kernel-address"
  ],
  "target-pointer-width": 64
}
"#;

fn ensure_rustup_target(triple: &str) {
    // Custom target-spec JSONs (e.g. our hardware-SSE `x86_64-lingos`) are not
    // rustup components — `rustup target add x86_64-lingos` would just fail.
    // build-std compiles core/alloc/compiler_builtins from source for them.
    if triple == LINGOS_X86_64_TARGET {
        return;
    }
    let Ok(out) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
    else {
        return;
    };
    let installed = String::from_utf8_lossy(&out.stdout);
    if !installed.contains(triple) {
        println!("    installing target {triple}…");
        let _ = Command::new("rustup")
            .args(["target", "add", triple])
            .status();
    }
}

/// Use `cross` for cross-compilation when available; otherwise fall back to `cargo`.
fn choose_build_tool(platform: NativePlatform) -> &'static str {
    if !platform.is_current_host() && has_cross() {
        "cross"
    } else {
        "cargo"
    }
}

fn has_cross() -> bool {
    Command::new("cross").arg("--version").output().is_ok()
}

/// Is Cargo in offline mode for a build in `dir`? Either `CARGO_NET_OFFLINE` is set, or a
/// cargo config that applies (`$CARGO_HOME`, or a `.cargo/` in `dir` or any parent) has
/// `offline = true` under `[net]`. Offline Cargo can still resolve a dependency graph from its
/// cached index, so a build prints "Locking N packages" and then dies on the first crate it never
/// downloaded ("attempting to make an HTTP request, but --offline was specified"): the message
/// names a flag nobody passed, so say where it comes from.
fn cargo_offline_configured(dir: &Path) -> bool {
    if let Ok(v) = std::env::var("CARGO_NET_OFFLINE") {
        if matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes") {
            return true;
        }
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(|h| PathBuf::from(h).join(".cargo")));
    if let Some(h) = home {
        files.push(h.join("config.toml"));
        files.push(h.join("config"));
    }
    let mut d = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    loop {
        files.push(d.join(".cargo").join("config.toml"));
        files.push(d.join(".cargo").join("config"));
        if !d.pop() {
            break;
        }
    }
    files.iter().any(|f| {
        let Ok(text) = std::fs::read_to_string(f) else { return false };
        let mut in_net = false;
        for raw in text.lines() {
            let line = raw.trim();
            if line.starts_with('[') {
                in_net = line == "[net]";
                continue;
            }
            if in_net {
                if let Some(v) = line.strip_prefix("offline").and_then(|r| r.trim_start().strip_prefix('=')) {
                    return v.trim().starts_with("true");
                }
            }
        }
        false
    })
}

/// After a failed cargo build: if offline mode is the likely cause, say so and how to fix it.
fn offline_tip(dir: &Path) {
    if cargo_offline_configured(dir) {
        eprintln!("  Tip: Cargo is in OFFLINE mode here (CARGO_NET_OFFLINE, or `net.offline = true` in a cargo config),");
        eprintln!("       so it cannot download crates it has not cached before; the \"--offline was specified\" in its");
        eprintln!("       message is that setting, not a flag `ling build` passed. Turn offline mode off for this build");
        eprintln!("       (unset CARGO_NET_OFFLINE / set net.offline = false), or run it once while online: Cargo caches");
        eprintln!("       what it downloads, and later offline builds then work.");
    }
}

/// Return the path to a sibling binary in the same directory as this executable.
fn sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let candidate =
            exe.parent()
                .unwrap_or(Path::new("."))
                .join(if cfg!(target_os = "windows") {
                    format!("{name}.exe")
                } else {
                    name.to_string()
                });
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

/// Locate the ling-lang repository root (the directory containing the root Cargo.toml).
fn find_ling_root() -> Option<PathBuf> {
    // 1. Explicit env var
    if let Ok(home) = std::env::var("LING_HOME") {
        let p = PathBuf::from(home);
        if p.join("Cargo.toml").exists() {
            return Some(p);
        }
    }
    // 2. Relative to this binary: target/{debug,release}/ling → 3 levels up
    if let Ok(exe) = std::env::current_exe() {
        if let Some(repo) = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            if repo.join("Cargo.toml").exists() {
                return Some(repo.to_path_buf());
            }
        }
    }
    // 3. Current working directory
    let cwd = std::env::current_dir().ok()?;
    if cwd.join("Cargo.toml").exists() {
        return Some(cwd);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_includes_section_form() {
        let toml = "\
[project]
name = \"game\"

[includes]
\"/music/*.wav\",
\"/font/*.otf\",
\"data.bin\"
";
        let inc = parse_includes(toml);
        assert_eq!(inc, vec!["/music/*.wav", "/font/*.otf", "data.bin"]);
    }

    #[test]
    fn parses_includes_inline_array() {
        let inc = parse_includes("includes = [\"a/*.png\", \"b.txt\"]\n");
        assert_eq!(inc, vec!["a/*.png", "b.txt"]);
    }

    #[test]
    fn includes_section_stops_at_next_header() {
        let toml = "[includes]\n\"a.txt\"\n[other]\n\"b.txt\"\n";
        assert_eq!(parse_includes(toml), vec!["a.txt"]);
    }

    #[test]
    fn glob_matches_within_and_across_segments() {
        assert!(glob_match("music/*.wav", "music/song.wav"));
        assert!(!glob_match("music/*.wav", "music/sub/song.wav")); // * doesn't cross '/'
        assert!(glob_match("music/**/*.wav", "music/a/b/song.wav")); // ** crosses
        assert!(glob_match("**/*.otf", "font/deep/x.otf"));
        assert!(glob_match("data?.bin", "data7.bin"));
        assert!(!glob_match("*.wav", "song.mp3"));
        assert!(glob_match("font/x.otf", "font/x.otf")); // exact
    }
}
