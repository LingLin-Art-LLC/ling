# Build & Packaging — icons and bundled resources

`ling build <file.ling|dir> [--platform win|lin|mac|web] [--out dir]` compiles a
Ling project into a native executable. Two packaging features control what ships
with it: an **app icon** and **included resources**.

## App icon

Built Windows executables get an embedded icon. Resolution order:

1. `--icon <file>` on the command line (highest priority)
2. the manifest `icon` field
3. the bundled Ling logo (default)

A missing explicit icon warns and falls back to the default. Sources may be
`.svg` (rendered faithfully — gradients, filters, blur — via resvg), `.png` /
`.jpg` / `.bmp` (resized), or a ready-made `.ico` (used as-is). All are packed
into a multi-resolution `.ico` (16–256 px).

```toml
# Ling.toml
[project]
name = "my-game"
entry = "main.ling"
icon = "images/logo.svg"     # relative to the project root
```

```toml
# 灵符.toml  (ling-fu projects)
[灵符]
名 = "我的游戏"
图标 = "images/logo.svg"     # 图标 = icon
```

```sh
ling build my-game --icon branding/app.png   # overrides the manifest
```

The Ling toolchain binaries (`ling.exe`, `lingc.exe`, `lingfu.exe`, …) embed the
default logo from `assets/ling.ico` at build time.

> Convert any SVG/PNG to a multi-size `.ico` directly:
> `cargo run -p ling-icon --example svg2ico -- logo.svg out.ico`

## Bundled resources — `[includes]`

Declare base folders and files (relative to the project root) to ship with the
build. Glob patterns are supported: `*` (within a path segment), `**` (across
segments), `?` (one char). A bare folder name includes everything under it.

```toml
# Ling.toml
[includes]
"/music/*.wav",
"/font/*.otf",
"/levels/**/*.json",
"somefile.bin"
```

The leading `/` (meaning "from the project root") is optional. An inline array
(`includes = ["music/*.wav", ...]`) and the Chinese header `[包含]` also work.

### Default: copied next to the exe

By default the matched files are copied into `dist/<platform>/`, preserving their
folder structure:

```
dist/windows/
├── my-game.exe
├── music/song.wav
├── font/title.otf
└── somefile.bin
```

The app loads them by their normal relative paths.

### `--pack`: embed everything into the exe

```sh
ling build my-game --platform win --pack
```

With `--pack`, the included files are embedded **inside** the executable
(`include_bytes!`) producing a single self-contained `.exe`. At startup the app
transparently extracts them to a per-app temp directory and switches its working
directory there, so every existing asset loader (`read_file`, `font_load`,
`music_load`, `audio_sample_load`, …) finds its files unchanged — no code changes
required. Ship just the one file.

| Mode | Output | Use when |
|------|--------|----------|
| default | exe + resource folders in `dist/<platform>/` | assets may be patched/modded separately |
| `--pack` | one self-contained exe | simplest distribution; single file |

## Phones — Android and iOS

```sh
ling build my-game --platform android   # dist/android/<name>.apk  (any host)
ling build my-game --platform ios       # dist/ios/<name>.ipa + <name>-simulator.app  (macOS + Xcode)
```

The program runs full screen with the same runtime as the desktop. The window
is `crates/ling-mobile`, which the `ling` crate links under the name `minifb`:
on the desktop it is minifb itself; on phones it provides the same API over one
full-screen framebuffer. So existing programs run unchanged:

- the framebuffer keeps its aspect ratio and is letterboxed in any orientation
  (the program's `open_window(w, h)` size is the drawing size, not the screen's);
- touches arrive as the mouse, in framebuffer pixels: the first finger moves it
  and holds the left button, two fingers hold the right button. A tap shorter
  than a frame still shows as one frame of button-down;
- hardware keyboards are keys; Android's Back button is `Escape`;
- in the background the program pauses (its frame call blocks) and resumes
  where it was.

The program's `.ling` files and every `[includes]` resource go into the
package and are unpacked at first launch (and after each update) into the app's
private folder, which becomes the working directory, so relative paths work as
on the desktop.

### Android

Needs the Android SDK (Android Studio, or the command-line tools) with an NDK,
build-tools and a platform (API 26 or newer), plus a JDK for `apksigner`. The
SDK is found through `ANDROID_HOME` / `ANDROID_SDK_ROOT` or its default
location; the newest NDK, build-tools and platform in it are used. No Gradle and
no Java code: the app is a NativeActivity whose `libmain.so` is the runtime. It
runs on the Cranelift JIT, as on the desktop.

```toml
# Ling.toml (all optional)
android-package       = "org.example.game"        # default org.linglang.<name>
android-label         = "My Game"                 # default the project name
android-orientation   = "landscape"               # default: follows the device
android-abis          = ["arm64-v8a", "x86_64"]   # default: phones + the emulator
ling-features-android = ["core", "ui"]            # default ["core", "ui"]
```

The APK is signed with the debug key (`~/.android/debug.keystore`, created if
missing). For a release key set `LING_ANDROID_KEYSTORE` and
`LING_ANDROID_KEYSTORE_PASS` (and `LING_ANDROID_KEY_ALIAS`,
`LING_ANDROID_KEY_PASS` when needed). Install and watch the program's output:

```sh
adb install -r dist/android/my-game.apk
adb logcat -s ling        # the program's print/stdout/stderr
```

### iOS

Only on macOS, with Xcode (the iOS SDK, linker and `codesign` exist nowhere
else). Builds a Simulator app (ad-hoc signed) and a device `.ipa`. The device
build is signed when `LING_IOS_SIGN_IDENTITY` (see
`security find-identity -v -p codesigning`) and `LING_IOS_PROFILE` (a
`.mobileprovision` for the bundle id) are set, and left unsigned otherwise. iOS
does not let apps make memory executable, so programs run on Ling's interpreter
there rather than the JIT.

```toml
# Ling.toml (all optional)
ios-bundle-id     = "org.example.game"         # default org.linglang.<name>
ios-label         = "My Game"                  # default android-label, else the name
ios-orientation   = "landscape"                # "landscape" | "portrait"; default any
ios-targets       = ["device", "simulator"]    # default both
ling-features-ios = ["core", "ui"]             # default ["core", "ui"]
```

```sh
xcrun simctl install booted dist/ios/my-game-simulator.app
xcrun simctl launch booted org.linglang.my-game
```

### Profiles on phones

Phone builds default to the `core` and `ui` profiles: drawing, fonts, images,
the `ui_*` widgets, and the language itself. Others can be listed in
`ling-features-android` / `ling-features-ios`, but most pull in desktop-only
libraries (gamepads, the HTTP and video stacks, audio devices) that have not been
ported to phones yet.
