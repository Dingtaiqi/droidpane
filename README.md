<div align="center">

# DroidPane

**Zero-root, zero-APK Android screen mirroring & control engine built in Rust — featuring D3D11/DXGI zero-copy decoding, seamless hot rotation, multi-display isolation, and resumable SHA-256 file transfer.**

<p>
  <a href="https://github.com/Dingtaiqi/droidpane/releases/latest"><img alt="Latest Release" src="https://img.shields.io/github/v/release/Dingtaiqi/droidpane?style=flat-square&color=1f6feb" /></a>
  <a href="https://github.com/Dingtaiqi/droidpane/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/Dingtaiqi/droidpane/ci.yml?branch=main&style=flat-square&label=CI" /></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-Windows%20x64%20%7C%20Linux%20x64-2f81f7?style=flat-square" />
  <img alt="Android" src="https://img.shields.io/badge/Android-API%2029%2B%20(UID%202000)-3fb950?style=flat-square" />
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024%20edition-dea584?style=flat-square&logo=rust&logoColor=white" />
  <img alt="License" src="https://img.shields.io/badge/license-MIT%20%7C%20Apache--2.0-8b949e?style=flat-square" />
</p>

<p><strong>English</strong> | <a href="README.zh-CN.md">简体中文</a></p>

</div>

<p align="center">
  <img src="docs/assets/architecture.svg" alt="DroidPane end-to-end architecture" width="940" />
</p>

---

## Highlights

- **True D3D11 / DXGI Zero-Copy Pipeline (Windows)** — Decodes H.264 / HEVC via Media Foundation directly onto a shared D3D11 NV12 texture (`IMFDXGIDeviceManager` + `IMFDXGIBuffer::GetResource`) and runs single-pass BT.709 NV12→BGRA crop, scale, and color conversion on `ID3D11VideoProcessor`. Reaches **398.05 FPS on 1080p HEVC** (~2.56% CPU, **2.25 ms** decode+present P50) — **2.98× faster** than CPU NV12 upload, with automatic fallback (`--no-dxgi-zero-copy`) for older drivers.
- **Zero-Root, Zero-APK Ephemeral Agent** — Streams a single embedded DEX (`droidlink-agent.jar`) straight from binary memory via ADB `sync:` and runs it under standard shell **UID 2000** (`app_process`). Nothing is permanently installed on the phone, and RAII cleanup removes temporary files and forwards on exit.
- **Seamless Hot Rotation & Multi-Display** — Polls display metadata continuously and reconfigures `VirtualDisplay` + `MediaCodec` in place on rotation or resize with `VIDEO_CONFIG` generation tracking, keeping the last valid frame visible until the new IDR arrives. Mirror multiple displays concurrently via independent processes and isolated sockets.
- **Full Desktop Interaction** — Low-latency `LIVE_TOUCH` (up to 10-finger snapshots), `Ctrl+Drag` symmetric pinch-to-zoom, horizontal/vertical scroll wheel, full keyboard + IME UTF-16 surrogate pair → Unicode delivery, on-demand `Ctrl+C` / `Ctrl+V` plain-text clipboard sync (no background polling), Per-Monitor-V2 DPI, borderless fullscreen, and native WIC PNG screenshots.
- **Resumable SHA-256 File Transfer (`FilesV2`)** — Drag and drop 1–32 files directly onto the window (or use the CLI/Python SDK) to upload into `/sdcard/Download/` with 256 KiB chunking, prefix SHA-256 verification for mid-stream resume, full-file SHA-256 verification before atomic publish, and no-overwrite protection.
- **Win32 Named Shared Memory Feed (`DLFB`)** — Exposes a continuous Annex-B GOP snapshot (`Local\DroidLink-*`, 64 B header + up to 32 MiB buffer) guarded by a mutex and `-Retired` event so external consumers (capture pipelines, computer vision, recorders) can attach read-only without touching disk.
- **Zero-Dependency Python SDK** — `python/droidlink.py` uses only the Python standard library over loopback IPC with progress/cancellation callbacks.

## Benchmarks

An opaque NV12 frame that fills the entire backbuffer at native size can
skip the black clear before the video processor runs. Scaling, borders,
crop offsets and the CPU upload path still clear the target. See the
[GPU verification guide](GPU.md) and the [offline reconnect test](conformance/offline-reconnect/README.md).

<p align="center">
  <img src="docs/assets/benchmarks.svg" alt="Windows 11 DXGI zero-copy vs CPU upload benchmark chart" width="900" />
</p>

Measured on **2026-12-27** on Windows 11 x64 (hidden window matching source dimensions, VSync off, median of 3 runs × 300 frames after 8-frame warmup). All 24 runs passed the BT.709 color probe with max RGB channel delta ≤ 2.

| Codec | Resolution | DXGI Zero-Copy (FPS) | CPU Upload (FPS) | Speedup |
| --- | --- | ---: | ---: | ---: |
| H.264 | 1280×720 | **711.97** | 351.56 | 2.03× |
| H.264 | 1920×1080 | **398.15** | 170.97 | 2.33× |
| HEVC | 1280×720 | **664.85** | 222.62 | 2.99× |
| HEVC | 1920×1080 | **398.05** | 133.66 | 2.98× |

> These numbers measure **host decode + present throughput**, not Android capture or display refresh rate. Detailed timing definitions, path verification, and BT.709 fallback notes are in [GPU.md](GPU.md).

Reproduce locally (requires `ffmpeg` on `PATH` only to synthesize the in-memory test bitstream; normal phone mirroring does not require FFmpeg):

```powershell
.\droidpane-gui.exe --hidden --bench --codec hevc --width 1920 --height 1080 --decoder mf
.\droidpane-gui.exe --hidden --bench --codec hevc --width 1920 --height 1080 --decoder mf --no-dxgi-zero-copy
```

## Comparison with scrcpy

DroidPane targets a different sweet spot: a native Rust host with Windows D3D11/DXGI zero-copy presentation, a shared-memory consumer ABI, resumable SHA-256 transfers, and Python automation. [scrcpy](https://github.com/Genymobile/scrcpy) remains the better choice if you need audio forwarding, macOS/Linux GUI windows, or older Android versions.

| Feature | DroidPane | scrcpy |
| --- | --- | --- |
| Host language | Rust (`windows-rs`, zero external GUI framework) | C (SDL2 / FFmpeg) |
| Windows decode → present | **D3D11 / DXGI zero-copy** (`IMFDXGIDeviceManager` + `VideoProcessor`), auto CPU fallback | FFmpeg decode → SDL2 texture upload |
| Android agent | Embedded DEX, **no APK**, UID 2000, in-memory ADB `sync:` | Pushed JAR (`app_process`), UID 2000 |
| Multi-display | Concurrent isolated sessions per `--display ID` | Single session per `--display-id` |
| Hot rotation / resize | Generation-tracked `VIDEO_CONFIG`, preserves last frame until new IDR | Reconfigures stream / resizes window |
| Shared-memory video feed | **Built-in Win32 `DLFB` Annex-B GOP** (`--shm`) | Not built-in (use external tools / V4L2 on Linux) |
| Resumable file transfer | **Built-in `FilesV2`** (256 KiB chunks, SHA-256 prefix & final verify) | Drag-and-drop push (no prefix resume/hash verify) |
| Automation SDK | **Zero-dependency `python/droidlink.py`** (loopback IPC) | CLI flags (third-party wrappers) |
| Audio forwarding | Supported (--audio, adaptive jitter PLL + WASAPI) | Supported (Android 11+) |
| Native GUI OS support | Windows x64 (Linux x64 CLI / IPC) | Windows, Linux, macOS |
| Minimum Android API | API 29 (Android 10+) | API 21 (Android 5.0+) |

## Quick Start (Windows)

1. Download `droidpane-v0.4.0-x86_64-pc-windows-gnu.zip` from [Releases](https://github.com/Dingtaiqi/droidpane/releases/latest) and extract it (single folder, no installer needed).
2. Enable USB debugging on your Android device (API 29+) and authorize the host via `adb`. Ensure `adb` is on `PATH` (or set the `ADB` environment variable to its full path).
3. Run:

```powershell
.\droidlink.exe doctor
.\droidlink.exe displays
.\droidpane-gui.exe --display 0 --codec h264 --width 720 --height 1280 --fps 60
```

`doctor` and `displays` are strictly read-only and deploy nothing. Use `--serial SERIAL` when multiple devices are connected, or `--codec hevc` if your Windows system has an HEVC decoder installed. Run `.\droidpane-gui.exe --help` for all options.

### Hotkeys & Controls

| Input | Action |
| --- | --- |
| Left click / drag | Single-finger tap or drag |
| `Ctrl` + Left drag | Symmetric two-finger pinch-to-zoom centered at cursor |
| Mouse wheel / horizontal wheel | Android vertical / horizontal scroll (preserves sub-notch deltas) |
| Right click / `Alt+B` | Back |
| Middle click / `Alt+H` | Home |
| Keyboard / IME text | Sends Android `KeyEvent` or Unicode text (synthesizes UTF-16 surrogate pairs) |
| `Ctrl+C` / `Ctrl+V` | On-demand plain-text clipboard sync (max 256 KiB, no polling) |
| Drag & drop (1–32 files) | Sequential `FilesV2` upload to `/sdcard/Download/` with progress in title bar |
| `Alt+F` or `F11` | Toggle borderless fullscreen (`Esc` exits fullscreen; otherwise forwarded to Android) |
| `Alt+S` | Save source-resolution PNG screenshot to current directory (no borders/title bar) |
| `Alt+I` | Toggle FPS, bitrate, decode/present path, latency, and drop stats in title bar |
| `Alt+M` / `Alt++` / `Alt+-` | Local audio mute toggle / volume ±5% |
| `Alt+O` | Request screen-off / restore on default display 0 |
| `Alt+R` | Start/stop recording for the active display window |
| `Alt+1` / `Alt+2` / `Alt+3` | Live profile switch (Saver / Balanced / Original) |
| `Alt+T` / `Alt+N` / `Alt+Shift+T` | Re-tile auto panes / rotate monitor / return pane to tiling |


### Multi-Display, Audio & Recording (v0.4.0)

```powershell
.\droidpane-gui.exe --displays 0,2 --audio --volume 65 --codec h264
.\droidpane-gui.exe --displays 0,2 --audio-mode adaptive --record-dir takes --record-format fmp4 --telemetry session.jsonl --layout panes.layout
```

- **Multi-display sessions**: `--displays A,B` mirrors up to 16 displays in a single Windows process sharing one D3D11 device, with DPI-aware tiling (`Alt+T` / `Alt+N` / `Alt+Shift+T`) and persistent window placement (`--layout FILE`).
- **Audio forwarding & A/V sync**: `--audio` captures device playback via WASAPI shared mode. `--audio-mode adaptive` (default for the embedded agent) dynamically adjusts jitter buffering from P95 arrival jitter; `--audio-mode legacy` prioritizes lowest visual delay.
- **Independent & crash-resilient recording**: `--record-dir DIR` records each display to its own file, `Alt+R` toggles the active window's recording, and `--record-format fmp4` commits ~0.5 s fragments so interrupted recordings remain decodable up to the last committed fragment.
- **Live quality profiles & ABR**: `Alt+1` / `Alt+2` / `Alt+3` switch between Power-Saver, Balanced, and Original caps (resolution, FPS, bitrate) at runtime without dropping input or audio; `--no-abr` locks a fixed bitrate ceiling.
- **Structured telemetry**: `--telemetry FILE` (or `-` for stdout) emits JSON Lines (~500 ms interval plus recording/profile/close events).
## CLI & Python Automation

```powershell
# Offline self-test (no device required)
.\droidlink.exe self-test 1024
.\droidlink.exe self-test --stress 16384

# Read-only diagnostics & ADB throughput probe
.\droidlink.exe doctor --stress
.\droidlink.exe adb-bench 8

# Stream raw H.264/HEVC to Win32 shared memory & inspect live frames
.\droidlink.exe --display 0 stream --codec h264 --retries 4
.\droidlink.exe frame-info Local\DroidLink-EXAMPLE
.\droidpane-gui.exe --shm Local\DroidLink-EXAMPLE

# Touch gestures (logical display coordinates)
.\droidlink.exe --display 0 touch 300 400
.\droidlink.exe swipe 500 900 500 200 350
.\droidlink.exe pinch 500 600 70 230 300

# Resumable SHA-256 verified file transfer
.\droidlink.exe push local.bin /sdcard/Download/new.bin --resume --progress
.\droidlink.exe pull /sdcard/Download/new.bin fresh-copy.bin --resume --progress

# Clipboard (UTF-8, max 256 KiB)
.\droidlink.exe clip-set "Hello"
.\droidlink.exe clip-get
```

Using the stdlib-only Python SDK:

```python
from python.droidlink import DroidLink

with DroidLink("./target/release/droidlink", display=0) as host:
    print(host.doctor())
    print(host.displays())

    def on_progress(phase, done, total, resumed):
        print(f"{phase}: {done}/{total} (resumed={resumed})")
        return True  # return False to cancel

    host.pull("/sdcard/Download/demo.bin", "demo.bin", resume=True, progress=on_progress)
```

## Troubleshooting & Scope

- **`DroidPane requires the ADB shell UID` / `app_process closed before READY: Killed`** — The device agent enforces standard shell **UID 2000** and refuses to run as root (`UID 0`). If your device is rooted and has **ADB Root** enabled (for example in KernelSU/Magisk settings or via `adb root`), disable ADB Root or run `adb unroot` so `adbd` spawns `app_process` as UID 2000.
- **Older GPU drivers / decode errors** — Pass `--no-dxgi-zero-copy` to force system-memory NV12 upload through D3D11, or `--decoder auto` to allow fallback to FFmpeg if available on `PATH`.
- **Protected windows (`FLAG_SECURE`)** — Android blocks hardware capture of DRM or secure surfaces; they appear blank or black by OS policy.
- **OEM restrictions** — Non-public display, input, and clipboard APIs depend on Android version (API 29+) and vendor policy. Clipboard reads/writes are never polled and fail cleanly with `REJECTED` when disallowed.
- **Binary protocol & full reference** — See [ARCHITECTURE.md](ARCHITECTURE.md) for the `DLNK` 28-byte frame format, security/ownership model, and session lifecycle; [GPU.md](GPU.md) for rendering and color probe verification; [droidlink-android/DISPLAY-LAB.md](droidlink-android/DISPLAY-LAB.md) for the private display test harness; and [README.zh-CN.md](README.zh-CN.md) for the full opcode and `DLFB` shared-memory layout tables.

## Building from Source

Prerequisites: **JDK 21**, **Android SDK** (`platforms;android-36`, `build-tools;36.0.0`), **Rust** (stable, edition 2024), **Python 3**, and `x86_64-w64-mingw32-gcc` when cross-compiling Windows binaries from Linux.

`.cargo/config.toml` defaults to `net.offline = true` and `build.jobs = 2` for reproducible offline builds. When building online for the first time, fetch crates once:

```bash
export ANDROID_SDK_ROOT=/path/to/android-sdk
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc

cargo fetch --locked --config net.offline=false
cargo fetch --locked --target x86_64-pc-windows-gnu --config net.offline=false

# Build & verify Android DEX + JVM unit tests (must run before cargo build)
./droidlink-android/build.sh

# Full verification suite
cargo fmt --all -- --check
cargo test --offline --locked --workspace
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo clippy --offline --locked --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
cargo build --release --offline --locked --workspace
cargo build --release --offline --locked --target x86_64-pc-windows-gnu
bash conformance/run.sh
target/release/droidlink self-test 1024
```

Windows outputs are written to `target/x86_64-pc-windows-gnu/release/{droidlink.exe,droidpane-gui.exe}`, each embedding the freshly built `droidlink-agent.jar`.

## Contributing

Contributions, bug reports, and device compatibility reports are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md).

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
