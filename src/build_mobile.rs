//! Phone builds. `ling build --platform android`: a signed APK, no Gradle, no
//! Java code. `ling build --platform ios` (on macOS): an .app for the Simulator
//! and an .ipa for devices; see the iOS section further down.
//!
//! The app is one NativeActivity whose native library (`libmain.so`) is the Ling
//! runtime plus a generated `android_main` that runs the program. The window is
//! ling-mobile, which the `ling` crate links as `minifb` on phones. Steps:
//!
//! 1. find the Android SDK (build-tools, a platform jar) and NDK (clang);
//! 2. generate a cdylib crate in `<build_dir>/android` and build it once per ABI;
//! 3. stage the program (its `.ling` sources and `[includes]`) as APK assets with
//!    a list ling-mobile unpacks at first launch (AAssetManager can't list folders);
//! 4. write AndroidManifest.xml and the launcher icon, `aapt2 link` them with the
//!    assets, add `lib/<abi>/libmain.so`, then `zipalign` and `apksigner`.
//!
//! Manifest keys (top level of Ling.toml, all optional):
//!   android-package     = "org.example.game"      (default org.linglang.<name>)
//!   android-label       = "My Game"               (default the project name)
//!   android-orientation = "landscape" | "portrait" | "sensor" | ...   (default: follows the device)
//!   android-abis        = ["arm64-v8a", "x86_64"] (default both: phones + the emulator)
//!   ling-features-android = ["core", "ui", ...]   (default ["core", "ui"])
//!
//! Signing: the debug keystore (~/.android/debug.keystore, created when missing),
//! or a release key from LING_ANDROID_KEYSTORE (+ LING_ANDROID_KEYSTORE_PASS,
//! LING_ANDROID_KEY_ALIAS, LING_ANDROID_KEY_PASS).

use std::path::{Path, PathBuf};
use std::process::Command;

/// The list of the program's files inside the app package (see ling-mobile's ASSET_LIST).
const ASSET_LIST: &str = "ling-assets.txt";

use super::{copy_ling_sources, expand_includes, find_ling_root, resolve_icon, LingProject};

/// minSdk: API 26 (Android 8.0) — AAudio, and the NDK's oldest supported level for clang triples we name.
const MIN_SDK: u32 = 26;

#[derive(Clone, Copy)]
struct Abi {
    name: &'static str,   // lib/<name>/ in the APK
    triple: &'static str, // Rust target
    clang: &'static str,  // NDK clang prefix (before the API level)
}

const ABIS: &[Abi] = &[
    Abi { name: "arm64-v8a", triple: "aarch64-linux-android", clang: "aarch64-linux-android" },
    Abi { name: "x86_64", triple: "x86_64-linux-android", clang: "x86_64-linux-android" },
    Abi { name: "armeabi-v7a", triple: "armv7-linux-androideabi", clang: "armv7a-linux-androideabi" },
    Abi { name: "x86", triple: "i686-linux-android", clang: "i686-linux-android" },
];

/// Android options read from the project's manifest.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct AndroidOpts {
    pub package: Option<String>,
    pub label: Option<String>,
    pub orientation: Option<String>,
    pub abis: Vec<String>,
    pub features: Option<Vec<String>>,
}

/// Read the `android-*` keys and `ling-features-android` from manifest text.
pub(crate) fn parse_android_opts(text: &str) -> AndroidOpts {
    let mut o = AndroidOpts::default();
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
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        let mut list = Vec::new();
        super::collect_quoted(v, &mut list);
        let scalar = || list.first().cloned();
        match k {
            "android-package" => o.package = scalar(),
            "android-label" => o.label = scalar(),
            "android-orientation" => o.orientation = scalar(),
            "android-abis" => o.abis = list.clone(),
            "ling-features-android" => o.features = Some(list.clone()),
            _ => {},
        }
    }
    o
}

/// `org.linglang.<name>` with the name cut down to what a Java package segment allows.
fn default_package(name: &str) -> String {
    let mut seg: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    if seg.is_empty() || seg.starts_with(|c: char| c.is_ascii_digit() || c == '_') {
        seg.insert(0, 'a');
    }
    format!("org.linglang.{seg}")
}

fn fail(msg: impl AsRef<str>) -> ! {
    eprintln!("  [android] {}", msg.as_ref());
    std::process::exit(1);
}

// ── SDK / NDK discovery ───────────────────────────────────────────────────────

fn sdk_root() -> Option<PathBuf> {
    let env = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().filter_map(|k| std::env::var_os(k)).map(PathBuf::from);
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    let guesses = [
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Android").join("Sdk")),
        home.as_ref().map(|h| h.join("Library/Android/sdk")),
        home.as_ref().map(|h| h.join("Android/Sdk")),
    ];
    env.chain(guesses.into_iter().flatten()).find(|p| p.join("platforms").is_dir() || p.join("build-tools").is_dir())
}

/// The sub-folder of `dir` with the highest version-like name (e.g. build-tools/36.1.0).
fn newest(dir: &Path, filter: impl Fn(&str) -> bool) -> Option<PathBuf> {
    let key = |s: &str| -> Vec<u64> { s.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect() };
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| filter(n))
        .max_by_key(|n| key(n))
        .map(|n| dir.join(n))
}

fn ndk_root(sdk: &Path) -> Option<PathBuf> {
    for k in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "NDK_HOME"] {
        if let Some(p) = std::env::var_os(k).map(PathBuf::from) {
            if p.join("toolchains").is_dir() {
                return Some(p);
            }
        }
    }
    newest(&sdk.join("ndk"), |_| true).or_else(|| Some(sdk.join("ndk-bundle")).filter(|p| p.is_dir()))
}

fn ndk_bin(ndk: &Path) -> Option<PathBuf> {
    let host = if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "darwin-x86_64" // the NDK ships universal binaries under this name
    } else {
        "linux-x86_64"
    };
    Some(ndk.join("toolchains/llvm/prebuilt").join(host).join("bin")).filter(|p| p.is_dir())
}

/// Does this ELF library name libc++_shared.so as a dependency (DT_NEEDED)? The name sits in
/// its dynamic string table, so finding the bytes is enough for a library we just built.
fn needs_cxx_shared(so: &Path) -> bool {
    let needle = b"libc++_shared.so";
    std::fs::read(so).map(|b| b.windows(needle.len()).any(|w| w == needle)).unwrap_or(false)
}

/// The NDK's libc++_shared.so for an ABI: <prebuilt>/sysroot/usr/lib/<triple>/ (32-bit ARM's
/// sysroot folder is arm-linux-androideabi, not the Rust triple).
fn ndk_cxx_shared(ndk_bin: &Path, abi: &Abi) -> Option<PathBuf> {
    let lib_triple = if abi.triple.starts_with("armv7") { "arm-linux-androideabi" } else { abi.triple };
    let p = ndk_bin.parent()?.join("sysroot/usr/lib").join(lib_triple).join("libc++_shared.so");
    p.is_file().then_some(p)
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn script(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.bat")
    } else {
        name.to_string()
    }
}

// ── the generated crate ───────────────────────────────────────────────────────

fn gen_cargo_toml(name: &str, version: &str, ling_root: &Path, features: &[String]) -> String {
    let root = ling_root.display().to_string().replace('\\', "/");
    let feats = features.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ");
    format!(
        r#"# Generated by `ling build --platform android`.
[workspace]
[package]
name = "{name}"
version = "{version}"
edition = "2021"

[lib]
name = "main"
crate-type = ["cdylib"]
path = "src/lib.rs"

[dependencies]
ling = {{ path = "{root}", package = "ling-lang", default-features = false, features = [{feats}] }}
ling-mobile = {{ path = "{root}/crates/ling-mobile" }}

[profile.release]
# Same as ling's own [profile.release]: LTO miscompiles the Cranelift JIT the runtime embeds.
lto = false
codegen-units = 16
opt-level = 3
strip = true
"#
    )
}

fn gen_lib_rs(entry: &str) -> String {
    format!(
        r#"// Generated by `ling build --platform android`: the app's native entry point.
use ling_mobile::phone::android::{{start, AndroidApp}};

#[no_mangle]
fn android_main(app: AndroidApp) {{
    // stdout/stderr go to logcat (adb logcat -s ling); the program's files are
    // unpacked into the app's private folder, which becomes the working directory
    let dir = start(app);
    let entry = "{entry}";
    std::env::set_var("RUST_BACKTRACE", "1");
    // modules resolve from the entry's own folder (a `portable` app's entry is ling/main.ling,
    // with its modules beside it), as the desktop launcher does; the working directory stays
    // the unpack root, where the app's relative resource paths start
    let src_dir = dir.join(entry).parent().map(|p| p.to_path_buf()).unwrap_or_else(|| dir.clone());
    match std::fs::read_to_string(dir.join(entry)) {{
        Ok(src) => {{
            if let Err(e) = ling::run_jit(&src, Some(src_dir), Some(entry)) {{
                eprintln!("{{e}}");
            }}
        }},
        Err(e) => eprintln!("ling: cannot read {{entry}}: {{e}}"),
    }}
    // The program has ended: end the process too, so the next launch starts clean
    // (the runtime keeps global state that a second run in the same process would inherit).
    std::process::exit(0);
}}
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn gen_manifest(package: &str, version: &str, label: &str, orientation: Option<&str>, target_sdk: u32, icon: bool) -> String {
    // versionCode: 1.2.3 → 10203 (monotonic for ordinary semver)
    let nums: Vec<u32> = version.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect();
    let code = nums.first().unwrap_or(&0) * 10000 + nums.get(1).unwrap_or(&0) * 100 + nums.get(2).unwrap_or(&0);
    let orientation = orientation.map(|o| format!("\n        android:screenOrientation=\"{}\"", xml_escape(o))).unwrap_or_default();
    let icon = if icon { " android:icon=\"@mipmap/ic_launcher\"" } else { "" };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<!-- Generated by ling build (platform android). -->
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    package="{package}" android:versionCode="{code}" android:versionName="{version}">
  <uses-sdk android:minSdkVersion="{MIN_SDK}" android:targetSdkVersion="{target_sdk}"/>
  <uses-permission android:name="android.permission.INTERNET"/>
  <uses-permission android:name="android.permission.VIBRATE"/>
  <application android:label="{label}"{icon} android:hasCode="false" android:extractNativeLibs="true">
    <activity android:name="android.app.NativeActivity" android:exported="true"
        android:launchMode="singleTask"
        android:configChanges="orientation|screenSize|smallestScreenSize|screenLayout|keyboardHidden|keyboard|navigation|uiMode|density"
        android:theme="@android:style/Theme.NoTitleBar.Fullscreen"{orientation}>
      <meta-data android:name="android.app.lib_name" android:value="main"/>
      <intent-filter>
        <action android:name="android.intent.action.MAIN"/>
        <category android:name="android.intent.category.LAUNCHER"/>
      </intent-filter>
    </activity>
  </application>
</manifest>
"#,
        package = xml_escape(package),
        version = xml_escape(version),
        label = xml_escape(label),
    )
}

/// FNV-1a over every staged file (path + bytes): the asset list's first line, so
/// a phone re-unpacks the program exactly when a new build changed it.
fn stamp(files: &[(String, PathBuf)]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: &[u8]| {
        for &x in b {
            h ^= x as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for (rel, abs) in files {
        eat(rel.as_bytes());
        eat(&std::fs::read(abs).unwrap_or_default());
    }
    h
}

fn run(cmd: &mut Command, what: &str) {
    let status = cmd.status().unwrap_or_else(|e| fail(format!("{what}: {e}")));
    if !status.success() {
        fail(format!("{what} failed ({status})"));
    }
}

// ── the build ─────────────────────────────────────────────────────────────────

pub(crate) fn build_android(project: &LingProject, out: &str, icon: Option<&Path>) {
    let opts = parse_android_opts(&project.manifest_text);
    let ling_root = find_ling_root().unwrap_or_else(|| fail("cannot find the ling source tree (set LING_HOME)"));

    // 1. tools
    let sdk = sdk_root().unwrap_or_else(|| {
        fail("no Android SDK found: install Android Studio (or the command-line tools) and set ANDROID_HOME")
    });
    let ndk = ndk_root(&sdk).unwrap_or_else(|| fail(format!("no NDK in {}: install one with the SDK Manager (sdkmanager \"ndk;29.0.14206865\") or set ANDROID_NDK_HOME", sdk.display())));
    let ndk_bin = ndk_bin(&ndk).unwrap_or_else(|| fail(format!("{} has no LLVM toolchain for this host", ndk.display())));
    let build_tools = newest(&sdk.join("build-tools"), |_| true)
        .unwrap_or_else(|| fail("no build-tools in the SDK: sdkmanager \"build-tools;36.1.0\""));
    let platform = newest(&sdk.join("platforms"), |n| {
        n.strip_prefix("android-").and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v >= MIN_SDK)
    })
    .unwrap_or_else(|| fail(format!("no SDK platform at API {MIN_SDK} or newer: sdkmanager \"platforms;android-35\"")));
    let target_sdk: u32 = platform
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("android-"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(34);
    println!(
        "  [android] SDK {} · NDK {} · build-tools {} · API {target_sdk}",
        sdk.display(),
        ndk.file_name().unwrap_or_default().to_string_lossy(),
        build_tools.file_name().unwrap_or_default().to_string_lossy()
    );

    let abis: Vec<Abi> = if opts.abis.is_empty() {
        ABIS[..2].to_vec()
    } else {
        opts.abis
            .iter()
            .map(|n| *ABIS.iter().find(|a| a.name == n).unwrap_or_else(|| fail(format!("unknown ABI '{n}' (arm64-v8a, x86_64, armeabi-v7a, x86)"))))
            .collect()
    };
    let features = opts.features.clone().unwrap_or_else(|| vec!["core".into(), "ui".into()]);

    // 2. the crate
    let dir = plain(&project.build_dir.join("android"));
    std::fs::create_dir_all(dir.join("src")).unwrap_or_else(|e| fail(format!("create {}: {e}", dir.display())));
    let entry_rel = entry_rel(project);
    std::fs::write(dir.join("Cargo.toml"), gen_cargo_toml(&project.name, &project.version, &ling_root, &features))
        .unwrap_or_else(|e| fail(format!("write Cargo.toml: {e}")));
    std::fs::write(dir.join("src/lib.rs"), gen_lib_rs(&entry_rel)).unwrap_or_else(|e| fail(format!("write lib.rs: {e}")));
    // share ling's lock file so the app builds with the dependency versions ling is tested with
    if !dir.join("Cargo.lock").exists() {
        let _ = std::fs::copy(ling_root.join("Cargo.lock"), dir.join("Cargo.lock"));
    }

    let target_base = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|t| if t.is_relative() { dir.join(t) } else { t })
        .unwrap_or_else(|| dir.join("target"));
    let mut libs = Vec::new();
    let mut cxx_libs: Vec<(&str, PathBuf)> = Vec::new();
    for abi in &abis {
        ensure_target(&dir, abi.triple);
        println!("  [android] building {} ({})…", abi.name, abi.triple);
        let clang = ndk_bin.join(format!("{}{MIN_SDK}-clang{}", abi.clang, if cfg!(windows) { ".cmd" } else { "" }));
        let clangxx = ndk_bin.join(format!("{}{MIN_SDK}-clang++{}", abi.clang, if cfg!(windows) { ".cmd" } else { "" }));
        if !clang.exists() {
            fail(format!("{} is missing from the NDK", clang.display()));
        }
        let t = abi.triple.replace('-', "_");
        let mut cmd = Command::new("cargo");
        cmd.args(["build", "--release", "--lib", "--target", abi.triple])
            .current_dir(&dir)
            .env(format!("CARGO_TARGET_{}_LINKER", t.to_uppercase()), &clang)
            .env(format!("CC_{t}"), &clang)
            .env(format!("CXX_{t}"), &clangxx)
            .env(format!("AR_{t}"), ndk_bin.join(exe("llvm-ar")));
        run(&mut cmd, &format!("cargo build for {}", abi.triple));
        let so = target_base.join(abi.triple).join("release").join("libmain.so");
        if !so.exists() {
            fail(format!("the build did not produce {}", so.display()));
        }
        // A C++ dependency built against the NDK's shared C++ runtime leaves libmain.so
        // needing libc++_shared.so, which Android does not provide: the app must ship it
        // next to libmain.so, or it dies at launch with "library libc++_shared.so not found".
        if needs_cxx_shared(&so) {
            let cxx = ndk_cxx_shared(&ndk_bin, abi)
                .unwrap_or_else(|| fail(format!("libmain.so for {} needs libc++_shared.so, which the NDK does not have for that ABI", abi.name)));
            cxx_libs.push((abi.name, cxx));
        }
        libs.push((abi.name, so));
    }

    // 3. assets: assets/ling/<files> + assets/ling-assets.txt
    let stage = dir.join("apk");
    let _ = std::fs::remove_dir_all(&stage);
    let assets = stage.join("assets");
    let files = stage_program(project, &assets.join("ling"), &assets.join(ASSET_LIST), &entry_rel, "android");

    // 4. manifest, icon, package, align, sign
    let package = opts.package.clone().unwrap_or_else(|| default_package(&project.name));
    let label = opts.label.clone().unwrap_or_else(|| project.name.clone());
    let aapt2 = build_tools.join(exe("aapt2"));
    let mut flats = Vec::new();
    if let Some(src) = resolve_icon(icon, project, &ling_root) {
        match icon_png(&src) {
            Ok(png) => {
                let res = stage.join("res").join("mipmap-xxxhdpi");
                let _ = std::fs::create_dir_all(&res);
                let png_path = res.join("ic_launcher.png");
                if std::fs::write(&png_path, png).is_ok() {
                    let flat_dir = stage.join("flat");
                    let _ = std::fs::create_dir_all(&flat_dir);
                    run(Command::new(&aapt2).arg("compile").arg(&png_path).arg("-o").arg(&flat_dir), "aapt2 compile (icon)");
                    collect_flats(&flat_dir, &mut flats);
                    println!("  [android] icon: {}", src.display());
                }
            },
            Err(e) => eprintln!("  [android] icon skipped: {e}"),
        }
    }
    let manifest = stage.join("AndroidManifest.xml");
    std::fs::write(&manifest, gen_manifest(&package, &project.version, &label, opts.orientation.as_deref(), target_sdk, !flats.is_empty()))
        .unwrap_or_else(|e| fail(format!("write manifest: {e}")));

    // aapt2 compiles the manifest and resources only: its `-A` writes asset names
    // with backslashes on Windows, so the assets and libraries are added here.
    let linked = stage.join("app-linked.apk");
    let mut link = Command::new(&aapt2);
    link.arg("link").arg("-o").arg(&linked).arg("--manifest").arg(&manifest).arg("-I").arg(platform.join("android.jar"));
    for f in &flats {
        link.arg(f);
    }
    run(&mut link, "aapt2 link");
    let unsigned = stage.join("app-unsigned.apk");
    let mut extra: Vec<(String, PathBuf)> = Vec::new();
    extra.push((format!("assets/{ASSET_LIST}"), assets.join(ASSET_LIST)));
    for (rel, abs) in &files {
        extra.push((format!("assets/ling/{rel}"), abs.clone()));
    }
    for (abi, so) in &libs {
        extra.push((format!("lib/{abi}/libmain.so"), so.clone()));
    }
    for (abi, so) in &cxx_libs {
        extra.push((format!("lib/{abi}/libc++_shared.so"), so.clone()));
    }
    write_apk(&linked, &unsigned, &extra);

    let aligned = stage.join("app-aligned.apk");
    run(
        Command::new(build_tools.join(exe("zipalign"))).args(["-f", "-P", "16", "4"]).arg(&unsigned).arg(&aligned),
        "zipalign",
    );

    let platform_dir = plain(&Path::new(out).join("android"));
    std::fs::create_dir_all(&platform_dir).unwrap_or_else(|e| fail(format!("create {}: {e}", platform_dir.display())));
    let apk = platform_dir.join(format!("{}.apk", project.name));
    sign(&build_tools, &aligned, &apk);
    println!("  [android] → {}", apk.display());
    println!("  [android] install: adb install -r \"{}\"   (logs: adb logcat -s ling)", apk.display());
}

/// Where the unpacked app finds its entry: the entry file's name, under the
/// manifest's `portable` folder when it names one (the folder layout is kept).
fn entry_rel(project: &LingProject) -> String {
    let entry_file = project.entry.file_name().unwrap_or_default().to_string_lossy().into_owned();
    match project.portable.as_deref() {
        Some(p) => format!("{}/{entry_file}", p.trim_end_matches('/')),
        None => entry_file,
    }
}

/// Copy the program into `ling_dir` (its `.ling` modules, flattened as the
/// desktop builds do, unless the project is `portable`; then every `[includes]`
/// resource at its path) and write the list of files to `list_path`. Returns the
/// files as (path in `ling_dir`, staged file).
fn stage_program(project: &LingProject, ling_dir: &Path, list_path: &Path, entry_rel: &str, tag: &str) -> Vec<(String, PathBuf)> {
    std::fs::create_dir_all(ling_dir).unwrap_or_else(|e| fail(format!("create {}: {e}", ling_dir.display())));
    if project.portable.is_none() {
        let module_root = project.entry.parent().unwrap_or(&project.source_dir);
        copy_ling_sources(module_root, ling_dir);
    }
    for (rel, abs) in expand_includes(project) {
        let dst = ling_dir.join(&rel);
        if let Some(p) = dst.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        if let Err(e) = std::fs::copy(&abs, &dst) {
            eprintln!("  [{tag}] resource {rel}: {e}");
        }
    }
    let mut files = Vec::new();
    collect_files(ling_dir, ling_dir, &mut files);
    files.sort();
    if !files.iter().any(|(rel, _)| rel == entry_rel) {
        fail(format!("the entry {entry_rel} is not among the app's files"));
    }
    let mut list = format!("# {:016x}\n", stamp(&files));
    for (rel, _) in &files {
        list.push_str(rel);
        list.push('\n');
    }
    std::fs::write(list_path, list).unwrap_or_else(|e| fail(format!("write {}: {e}", list_path.display())));
    println!("  [{tag}] {} file(s) in the app", files.len());
    files
}

/// `p` without Windows' `\\?\` extended-length prefix, which the SDK's Java
/// tools (apksigner) cannot open.
fn plain(p: &Path) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => p.to_path_buf(),
    }
}

fn ensure_target(dir: &Path, triple: &str) {
    let Ok(out) = Command::new("rustup").args(["target", "list", "--installed"]).current_dir(dir).output() else { return };
    if !String::from_utf8_lossy(&out.stdout).lines().any(|l| l.trim() == triple) {
        println!("  [android] installing Rust target {triple}…");
        let _ = Command::new("rustup").args(["target", "add", triple]).current_dir(dir).status();
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(root, &p, out);
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push((rel.to_string_lossy().replace('\\', "/"), p));
        }
    }
}

fn collect_flats(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        out.extend(rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "flat")));
    }
}

/// The launcher icon: a 192 px PNG (xxxhdpi) from the project's icon.
fn icon_png(src: &Path) -> Result<Vec<u8>, String> {
    icon_png_sized(src, 192)
}

fn icon_png_sized(src: &Path, size: u32) -> Result<Vec<u8>, String> {
    #[cfg(any(feature = "web", feature = "game"))]
    {
        ling_icon::png_bytes(src, size)
    }
    #[cfg(not(any(feature = "web", feature = "game")))]
    {
        let _ = size;
        Err(format!("{} needs the `web` or `game` profile to convert", src.display()))
    }
}

/// Write `out`: every entry of aapt2's `linked` APK copied unchanged, then
/// `extra` (`(name in the APK, file)`), deflated.
fn write_apk(linked: &Path, out: &Path, extra: &[(String, PathBuf)]) {
    #[cfg(feature = "web")]
    {
        use std::io::Write;
        let src = std::fs::File::open(linked).unwrap_or_else(|e| fail(format!("open {}: {e}", linked.display())));
        let mut src = zip::ZipArchive::new(src).unwrap_or_else(|e| fail(format!("read {}: {e}", linked.display())));
        let dst = std::fs::File::create(out).unwrap_or_else(|e| fail(format!("create {}: {e}", out.display())));
        let mut zip = zip::ZipWriter::new(dst);
        for i in 0..src.len() {
            let entry = src.by_index_raw(i).unwrap_or_else(|e| fail(format!("read {}: {e}", linked.display())));
            zip.raw_copy_file(entry).unwrap_or_else(|e| fail(format!("write {}: {e}", out.display())));
        }
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default());
        for (name, file) in extra {
            let bytes = std::fs::read(file).unwrap_or_else(|e| fail(format!("read {}: {e}", file.display())));
            let opts = if bytes.len() >= 0xFFFF_FFFF { opts.large_file(true) } else { opts };
            zip.start_file(name.as_str(), opts).unwrap_or_else(|e| fail(format!("add {name}: {e}")));
            zip.write_all(&bytes).unwrap_or_else(|e| fail(format!("add {name}: {e}")));
        }
        zip.finish().unwrap_or_else(|e| fail(format!("write {}: {e}", out.display())));
    }
    #[cfg(not(feature = "web"))]
    {
        let _ = (linked, out, extra);
        fail("packing an APK needs the `web` profile (zip); reinstall ling with the default full install");
    }
}

fn sign(build_tools: &Path, input: &Path, output: &Path) {
    let apksigner = build_tools.join(script("apksigner"));
    let mut cmd = Command::new(&apksigner);
    cmd.arg("sign");
    if let Some(ks) = std::env::var_os("LING_ANDROID_KEYSTORE") {
        let pass = std::env::var("LING_ANDROID_KEYSTORE_PASS").unwrap_or_else(|_| fail("LING_ANDROID_KEYSTORE is set: set LING_ANDROID_KEYSTORE_PASS too"));
        cmd.arg("--ks").arg(ks).arg("--ks-pass").arg(format!("env:LING_ANDROID_KEYSTORE_PASS"));
        if let Ok(alias) = std::env::var("LING_ANDROID_KEY_ALIAS") {
            cmd.args(["--ks-key-alias", &alias]);
        }
        if std::env::var_os("LING_ANDROID_KEY_PASS").is_some() {
            cmd.args(["--key-pass", "env:LING_ANDROID_KEY_PASS"]);
        }
        let _ = pass;
        println!("  [android] signing with the release key");
    } else {
        let ks = debug_keystore();
        cmd.arg("--ks").arg(&ks).args(["--ks-key-alias", "androiddebugkey", "--ks-pass", "pass:android", "--key-pass", "pass:android"]);
        println!("  [android] signing with the debug key (set LING_ANDROID_KEYSTORE for a release key)");
    }
    // v1-v3 signatures inside the APK; no v4 `.idsig` file beside it (that is for incremental installs)
    cmd.args(["--v4-signing-enabled", "false"]).arg("--out").arg(output).arg(input);
    run(&mut cmd, "apksigner");
}

/// ~/.android/debug.keystore, created with keytool the way Android Studio does when missing.
fn debug_keystore() -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let ks = home.join(".android").join("debug.keystore");
    if !ks.exists() {
        let _ = std::fs::create_dir_all(ks.parent().unwrap());
        println!("  [android] creating the debug keystore {}", ks.display());
        run(
            Command::new("keytool")
                .args(["-genkeypair", "-keystore"])
                .arg(&ks)
                .args([
                    "-storepass", "android", "-alias", "androiddebugkey", "-keypass", "android", "-keyalg", "RSA",
                    "-keysize", "2048", "-validity", "10000", "-dname", "CN=Android Debug,O=Android,C=US",
                ]),
            "keytool (needs a JDK on PATH)",
        );
    }
    ks
}

// ── iOS ───────────────────────────────────────────────────────────────────────
//
// `ling build --platform ios` (macOS with Xcode only: the iOS SDK, its linker and
// codesign exist nowhere else). Produces, in dist/ios/:
//   <name>-simulator.app   for the iOS Simulator (ad-hoc signed):
//                          xcrun simctl install booted dist/ios/<name>-simulator.app
//   <name>.ipa             for devices: signed when LING_IOS_SIGN_IDENTITY (a codesign
//                          identity, e.g. "Apple Development: …") and LING_IOS_PROFILE
//                          (a .mobileprovision for the bundle id) are set, else unsigned.
//
// The app is a UIKit app with no storyboard (ling-mobile's ios backend). Programs
// run on Ling's interpreter there: iOS does not let apps make memory executable,
// so the Cranelift JIT cannot run.
//
// Manifest keys (top level of Ling.toml, all optional):
//   ios-bundle-id   = "org.example.game"        (default org.linglang.<name>)
//   ios-label       = "My Game"                 (default android-label, else the name)
//   ios-orientation = "landscape" | "portrait"  (default: any)
//   ios-targets     = ["device", "simulator"]   (default both)
//   ling-features-ios = ["core", "ui"]          (default ["core", "ui"])

/// The oldest iOS the app runs on: 14 is the first with `UILaunchScreen` in
/// Info.plist, which gives a full-screen app without a launch storyboard.
const IOS_MIN: &str = "14.0";

#[derive(Default, Debug, PartialEq)]
pub(crate) struct IosOpts {
    pub bundle_id: Option<String>,
    pub label: Option<String>,
    pub orientation: Option<String>,
    pub targets: Vec<String>,
    pub features: Option<Vec<String>>,
}

pub(crate) fn parse_ios_opts(text: &str) -> IosOpts {
    let mut o = IosOpts::default();
    let mut android_label = None;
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
        let Some((k, v)) = line.split_once('=') else { continue };
        let mut list = Vec::new();
        super::collect_quoted(v.trim(), &mut list);
        let scalar = || list.first().cloned();
        match k.trim() {
            "ios-bundle-id" => o.bundle_id = scalar(),
            "ios-label" => o.label = scalar(),
            "android-label" => android_label = scalar(),
            "ios-orientation" => o.orientation = scalar(),
            "ios-targets" => o.targets = list.clone(),
            "ling-features-ios" => o.features = Some(list.clone()),
            _ => {},
        }
    }
    if o.label.is_none() {
        o.label = android_label;
    }
    o
}

/// `org.linglang.<name>`: a bundle id allows letters, digits, '-' and '.'.
fn default_bundle_id(name: &str) -> String {
    let seg: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let seg = seg.trim_matches('-');
    format!("org.linglang.{}", if seg.is_empty() { "app" } else { seg })
}

/// The executable's name inside the bundle: the project name, file-name safe.
fn ios_exe_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if s.is_empty() { "app".into() } else { s }
}

fn gen_ios_cargo_toml(name: &str, exe: &str, version: &str, ling_root: &Path, features: &[String]) -> String {
    let root = ling_root.display().to_string().replace('\\', "/");
    let feats = features.iter().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ");
    format!(
        r#"# Generated by `ling build --platform ios`.
[workspace]
[package]
name = "{name}"
version = "{version}"
edition = "2021"

[[bin]]
name = "{exe}"
path = "src/main.rs"

[dependencies]
ling = {{ path = "{root}", package = "ling-lang", default-features = false, features = [{feats}] }}
ling-mobile = {{ path = "{root}/crates/ling-mobile" }}

[profile.release]
lto = false
codegen-units = 16
opt-level = 3
strip = true
"#
    )
}

fn gen_ios_main_rs(entry: &str) -> String {
    format!(
        r#"// Generated by `ling build --platform ios`: UIKit on the main thread, the program on its own.
use ling_mobile::phone::ios;

fn main() {{
    ios::run(program)
}}

fn program() {{
    // the program's files are copied out of the (read-only) bundle into
    // Library/Application Support/ling, which becomes the working directory
    let dir = ios::unpack_bundle();
    let entry = "{entry}";
    // modules resolve from the entry's own folder (see the Android entry point)
    let src_dir = dir.join(entry).parent().map(|p| p.to_path_buf()).unwrap_or_else(|| dir.clone());
    match std::fs::read_to_string(dir.join(entry)) {{
        // the interpreter: iOS forbids the executable memory a JIT needs
        Ok(src) => {{
            if let Err(e) = ling::run_file(&src, Some(src_dir)) {{
                eprintln!("{{e}}");
            }}
        }},
        Err(e) => eprintln!("ling: cannot read {{entry}}: {{e}}"),
    }}
    std::process::exit(0);
}}
"#
    )
}

fn plist_escape(s: &str) -> String {
    xml_escape(s).replace('\'', "&apos;")
}

/// Info.plist for the app bundle.
fn gen_info_plist(exe: &str, bundle_id: &str, label: &str, version: &str, orientation: Option<&str>, icon: bool, simulator: bool) -> String {
    let orients: &[&str] = match orientation.map(str::to_ascii_lowercase).as_deref() {
        Some("landscape") | Some("sensorlandscape") => &["UIInterfaceOrientationLandscapeLeft", "UIInterfaceOrientationLandscapeRight"],
        Some("portrait") | Some("sensorportrait") => &["UIInterfaceOrientationPortrait"],
        _ => &[
            "UIInterfaceOrientationPortrait",
            "UIInterfaceOrientationPortraitUpsideDown",
            "UIInterfaceOrientationLandscapeLeft",
            "UIInterfaceOrientationLandscapeRight",
        ],
    };
    let orients: String = orients.iter().map(|o| format!("\t\t<string>{o}</string>\n")).collect();
    let icons = if icon {
        "\t<key>CFBundleIcons</key>\n\t<dict>\n\t\t<key>CFBundlePrimaryIcon</key>\n\t\t<dict>\n\t\t\t<key>CFBundleIconFiles</key>\n\t\t\t<array>\n\t\t\t\t<string>AppIcon60x60</string>\n\t\t\t</array>\n\t\t</dict>\n\t</dict>\n"
    } else {
        ""
    };
    let platform = if simulator { "iPhoneSimulator" } else { "iPhoneOS" };
    // build number: the version's digits (CFBundleVersion must be numbers and dots)
    let build: String = version.split('.').map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(".");
    let build = if build.is_empty() { "1".to_string() } else { build };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleExecutable</key>
	<string>{exe}</string>
	<key>CFBundleIdentifier</key>
	<string>{bundle_id}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>{label}</string>
	<key>CFBundleDisplayName</key>
	<string>{label}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{build}</string>
	<key>CFBundleSupportedPlatforms</key>
	<array>
		<string>{platform}</string>
	</array>
	<key>LSRequiresIPhoneOS</key>
	<true/>
	<key>MinimumOSVersion</key>
	<string>{IOS_MIN}</string>
	<key>UIDeviceFamily</key>
	<array>
		<integer>1</integer>
		<integer>2</integer>
	</array>
	<key>UILaunchScreen</key>
	<dict/>
	<key>UIRequiresFullScreen</key>
	<true/>
	<key>UIStatusBarHidden</key>
	<true/>
	<key>UISupportedInterfaceOrientations</key>
	<array>
{orients}	</array>
	<key>UISupportedInterfaceOrientations~ipad</key>
	<array>
{orients}	</array>
{icons}</dict>
</plist>
"#,
        exe = plist_escape(exe),
        bundle_id = plist_escape(bundle_id),
        label = plist_escape(label),
        version = plist_escape(version),
    )
}

pub(crate) fn build_ios(project: &LingProject, out: &str, icon: Option<&Path>) {
    let tag = "ios";
    if !cfg!(target_os = "macos") {
        eprintln!("  [ios] iOS apps can only be built on macOS: the iOS SDK, its linker and codesign come with Xcode,");
        eprintln!("  [ios] which runs nowhere else. Run `ling build --platform ios` on a Mac (or a macOS CI runner).");
        std::process::exit(1);
    }
    let opts = parse_ios_opts(&project.manifest_text);
    let ling_root = find_ling_root().unwrap_or_else(|| fail("cannot find the ling source tree (set LING_HOME)"));
    let xcrun_ok = Command::new("xcrun").args(["--sdk", "iphoneos", "--show-sdk-path"]).output().map(|o| o.status.success()).unwrap_or(false);
    if !xcrun_ok {
        fail("no iOS SDK: install Xcode, then `sudo xcode-select -s /Applications/Xcode.app` (the Command Line Tools alone have no iOS SDK)");
    }

    let want = |t: &str| opts.targets.is_empty() || opts.targets.iter().any(|x| x == t);
    let sim_triple = if cfg!(target_arch = "aarch64") { "aarch64-apple-ios-sim" } else { "x86_64-apple-ios" };
    let mut builds: Vec<(&str, bool)> = Vec::new(); // (triple, simulator)
    if want("device") {
        builds.push(("aarch64-apple-ios", false));
    }
    if want("simulator") {
        builds.push((sim_triple, true));
    }
    if builds.is_empty() {
        fail("ios-targets names neither \"device\" nor \"simulator\"");
    }
    let features = opts.features.clone().unwrap_or_else(|| vec!["core".into(), "ui".into()]);
    let exe_name = ios_exe_name(&project.name);
    let bundle_id = opts.bundle_id.clone().unwrap_or_else(|| default_bundle_id(&project.name));
    let label = opts.label.clone().unwrap_or_else(|| project.name.clone());

    // the crate
    let dir = plain(&project.build_dir.join("ios"));
    std::fs::create_dir_all(dir.join("src")).unwrap_or_else(|e| fail(format!("create {}: {e}", dir.display())));
    let entry_rel = entry_rel(project);
    std::fs::write(dir.join("Cargo.toml"), gen_ios_cargo_toml(&project.name, &exe_name, &project.version, &ling_root, &features))
        .unwrap_or_else(|e| fail(format!("write Cargo.toml: {e}")));
    std::fs::write(dir.join("src/main.rs"), gen_ios_main_rs(&entry_rel)).unwrap_or_else(|e| fail(format!("write main.rs: {e}")));
    if !dir.join("Cargo.lock").exists() {
        let _ = std::fs::copy(ling_root.join("Cargo.lock"), dir.join("Cargo.lock"));
    }
    let target_base = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|t| if t.is_relative() { dir.join(t) } else { t })
        .unwrap_or_else(|| dir.join("target"));

    // the program's files and the icon, shared by both bundles
    let stage = dir.join("stage");
    let _ = std::fs::remove_dir_all(&stage);
    let files = stage_program(project, &stage.join("ling"), &stage.join(ASSET_LIST), &entry_rel, tag);
    let icons: Vec<(String, Vec<u8>)> = match resolve_icon(icon, project, &ling_root) {
        Some(src) => {
            let mut v = Vec::new();
            for (name, size) in [("AppIcon60x60@2x.png", 120u32), ("AppIcon60x60@3x.png", 180)] {
                match icon_png_sized(&src, size) {
                    Ok(png) => v.push((name.to_string(), png)),
                    Err(e) => {
                        eprintln!("  [ios] icon skipped: {e}");
                        break;
                    },
                }
            }
            if !v.is_empty() {
                println!("  [ios] icon: {}", src.display());
            }
            v
        },
        None => Vec::new(),
    };

    let platform_dir = plain(&Path::new(out).join("ios"));
    std::fs::create_dir_all(&platform_dir).unwrap_or_else(|e| fail(format!("create {}: {e}", platform_dir.display())));

    for (triple, simulator) in builds {
        ensure_target(&dir, triple);
        println!("  [ios] building {} ({triple})…", if simulator { "simulator" } else { "device" });
        let mut cmd = Command::new("cargo");
        cmd.args(["build", "--release", "--target", triple]).current_dir(&dir).env("IPHONEOS_DEPLOYMENT_TARGET", IOS_MIN);
        run(&mut cmd, &format!("cargo build for {triple}"));
        let bin = target_base.join(triple).join("release").join(&exe_name);
        if !bin.exists() {
            fail(format!("the build did not produce {}", bin.display()));
        }

        // the .app bundle
        let app_name = if simulator { format!("{}-simulator.app", project.name) } else { format!("{}.app", project.name) };
        let app = if simulator { platform_dir.join(&app_name) } else { stage.join("Payload").join(&app_name) };
        let _ = std::fs::remove_dir_all(&app);
        std::fs::create_dir_all(app.join("ling")).unwrap_or_else(|e| fail(format!("create {}: {e}", app.display())));
        std::fs::copy(&bin, app.join(&exe_name)).unwrap_or_else(|e| fail(format!("copy the executable: {e}")));
        std::fs::copy(stage.join(ASSET_LIST), app.join(ASSET_LIST)).unwrap_or_else(|e| fail(format!("copy the file list: {e}")));
        for (rel, abs) in &files {
            let dst = app.join("ling").join(rel);
            if let Some(p) = dst.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            std::fs::copy(abs, &dst).unwrap_or_else(|e| fail(format!("copy {rel}: {e}")));
        }
        for (name, png) in &icons {
            let _ = std::fs::write(app.join(name), png);
        }
        let plist = gen_info_plist(&exe_name, &bundle_id, &label, &project.version, opts.orientation.as_deref(), !icons.is_empty(), simulator);
        std::fs::write(app.join("Info.plist"), plist).unwrap_or_else(|e| fail(format!("write Info.plist: {e}")));
        let _ = std::fs::write(app.join("PkgInfo"), "APPL????");

        if simulator {
            run(Command::new("codesign").args(["--force", "--sign", "-", "--timestamp=none"]).arg(&app), "codesign (ad-hoc)");
            println!("  [ios] → {}", app.display());
            println!("  [ios] run it: xcrun simctl install booted \"{}\" && xcrun simctl launch booted {bundle_id}", app.display());
        } else {
            let signed = sign_ios_app(&app, &stage);
            let ipa = platform_dir.join(format!("{}.ipa", project.name));
            let _ = std::fs::remove_file(&ipa);
            run(
                Command::new("ditto").args(["-c", "-k", "--sequesterRsrc", "--keepParent"]).arg(stage.join("Payload")).arg(&ipa),
                "ditto (zip the .ipa)",
            );
            println!("  [ios] → {}{}", ipa.display(), if signed { "" } else { "  (unsigned)" });
        }
    }
}

/// Sign the device bundle when LING_IOS_SIGN_IDENTITY and LING_IOS_PROFILE are
/// set: embed the profile and sign with the entitlements it grants. Returns
/// whether it signed.
fn sign_ios_app(app: &Path, stage: &Path) -> bool {
    let (Ok(identity), Some(profile)) = (std::env::var("LING_IOS_SIGN_IDENTITY"), std::env::var_os("LING_IOS_PROFILE")) else {
        println!("  [ios] device build left unsigned: set LING_IOS_SIGN_IDENTITY (see `security find-identity -v -p codesigning`)");
        println!("  [ios] and LING_IOS_PROFILE (a .mobileprovision for this bundle id) to sign it for your devices");
        return false;
    };
    std::fs::copy(&profile, app.join("embedded.mobileprovision")).unwrap_or_else(|e| fail(format!("copy the provisioning profile: {e}")));
    let decoded = stage.join("profile.plist");
    let out = Command::new("security").args(["cms", "-D", "-i"]).arg(&profile).output().unwrap_or_else(|e| fail(format!("security cms: {e}")));
    if !out.status.success() {
        fail("could not read the provisioning profile (security cms -D)");
    }
    std::fs::write(&decoded, &out.stdout).unwrap_or_else(|e| fail(format!("write {}: {e}", decoded.display())));
    let entitlements = stage.join("entitlements.plist");
    run(
        Command::new("plutil").args(["-extract", "Entitlements", "xml1", "-o"]).arg(&entitlements).arg(&decoded),
        "plutil (entitlements from the profile)",
    );
    run(
        Command::new("codesign").args(["--force", "--sign", &identity, "--entitlements"]).arg(&entitlements).arg(app),
        "codesign",
    );
    println!("  [ios] signed as {identity}");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opts_parse() {
        let t = r#"
name = "Sky Ship"
android-package = "com.example.sky"
android-orientation = "landscape"
android-abis = ["arm64-v8a"]
ling-features-android = ["core", "ui", "game"]
[app.other]
android-package = "nope"
"#;
        let o = parse_android_opts(t);
        assert_eq!(o.package.as_deref(), Some("com.example.sky"));
        assert_eq!(o.orientation.as_deref(), Some("landscape"));
        assert_eq!(o.abis, vec!["arm64-v8a"]);
        assert_eq!(o.features, Some(vec!["core".into(), "ui".into(), "game".into()]));
    }

    #[test]
    fn ios_opts_and_ids() {
        let o = parse_ios_opts("name = \"x\"\nandroid-label = \"Sky\"\nios-orientation = \"landscape\"\nios-targets = [\"simulator\"]\n");
        assert_eq!(o.label.as_deref(), Some("Sky"), "falls back to android-label");
        assert_eq!(o.targets, vec!["simulator"]);
        assert_eq!(default_bundle_id("holo_demo 2"), "org.linglang.holo-demo-2");
        assert_eq!(ios_exe_name("holo demo"), "holo_demo");
    }

    #[test]
    fn info_plist() {
        let p = gen_info_plist("holo", "org.x.holo", "Holo & Co", "1.2.0-beta", Some("landscape"), true, false);
        assert!(p.contains("<string>holo</string>"));
        assert!(p.contains("Holo &amp; Co"));
        assert!(p.contains("<key>CFBundleVersion</key>\n\t<string>1.2.0</string>"));
        assert!(p.contains("UIInterfaceOrientationLandscapeLeft"));
        assert!(!p.contains("UIInterfaceOrientationPortrait<"));
        assert!(p.contains("AppIcon60x60"));
        assert!(p.contains("<string>iPhoneOS</string>"));
    }

    #[test]
    fn plain_paths() {
        assert_eq!(plain(Path::new(r"\\?\C:\a\b")), PathBuf::from(r"C:\a\b"));
        assert_eq!(plain(Path::new("/tmp/x")), PathBuf::from("/tmp/x"));
    }

    #[test]
    fn package_names() {
        assert_eq!(default_package("holo-demo"), "org.linglang.holo_demo");
        assert_eq!(default_package("3d"), "org.linglang.a3d");
    }

    #[test]
    fn manifest_version_code_and_escape() {
        let m = gen_manifest("a.b", "1.2.3", "Tom & Jerry", Some("landscape"), 35, true);
        assert!(m.contains("android:versionCode=\"10203\""));
        assert!(m.contains("Tom &amp; Jerry"));
        assert!(m.contains("screenOrientation=\"landscape\""));
        assert!(m.contains("@mipmap/ic_launcher"));
        // XML comments may not contain "--"
        for c in m.split("<!--").skip(1) {
            assert!(!c.split("-->").next().unwrap().contains("--"));
        }
    }
}
