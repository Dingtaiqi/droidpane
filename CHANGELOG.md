# Changelog

All notable changes to this project are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and [Semantic Versioning](https://semver.org/).

## [0.6.0] - 2026-12-29

### Added
- Native per-window HUD with `Alt+O` and `--hud`. The overlay is off by default and never enters PNG or recording output.
- Arrival-jitter feedback and rate-limited sync frame recovery. Use `--adaptive-bitrate` or `--no-abr` for comparisons.
- Offline `abr-check` queue and loss simulations and Windows `--feedback` reconnect exercises.

### Fixed
- Expire unacknowledged probes and bitrate changes so profile switching remains available. A late matching acknowledgement is retired once.
- Keep the last valid picture until a complete random-access picture arrives. A sync request reply never qualifies as a key picture.

## [0.5.0] - 2026-12-29

### Added
- Optional foreground clipboard synchronization and explicit pull and push shortcuts. An isolated Windows station tests native messages. A separate device test checks temporary text markers and restoration.
- Source-resolution PNG output from a retained frame, with asynchronous readback, encoding and no-overwrite publication.
- Default-display power override after the first live picture, a device-side expiry and explicit release on video loss.

### Changed
- Use `Alt+P` for panel power. Private display sessions require the standard ADB shell identity and the embedded agent.

## [0.4.1] - 2026-12-27

### Changed
- Skip the redundant black clear when an opaque direct NV12 frame replaces the entire swap-chain backbuffer at native size. A crop, offset, border, scale change or upload fallback still clears the target.
- Compare the visible aperture with the requested picture size for each decoder generation. This preserves the fast path for padded surfaces and rechecks window geometry during rotations, profile changes and DPI-aware tiling.
- Refresh the Chinese reference with multi-display recording, adaptive audio, live profiles, layout persistence and JSON Lines telemetry.

### Added
- [Offline Windows GPU reconnect test](conformance/offline-reconnect/README.md) for H.264 and HEVC. It exercises video, launch and control channel recovery with synthetic frames and checks the final telemetry event against the viewer totals.

### Fixed
- Cancel pending Windows socket I/O when a session stops or the agent exits and its forward remains half-open. A resumed download can retry after a disconnect during the initial ping or a data block. Explicit cancellation still stops the transfer.

## [0.4.0] - 2026-12-27

### Added
- **Adaptive audio jitter buffer & A/V clock PLL** (`--audio-mode adaptive|legacy`) reducing dual-1080p HEVC dual-record mean A/V skew from `30.686 ms` to `3.492 ms` (at ~33–35 ms extra video wait; `legacy` retained for lowest latency).
- **Crash-resilient fragmented MP4 (`fMP4`)** and concurrent per-display recording (`--record-format mp4|fmp4`, `--record-dir DIR`, `Alt+R`). Verified decoding 90 committed video frames and 72,000 audio frames after simulated process termination.
- **Runtime profile switching** (`Alt+1` / `Alt+2` / `Alt+3`) updating resolution, FPS, and bitrate caps without interrupting input or audio sessions.
- **Per-monitor DPI-aware tiling & layout persistence** (`--layout FILE`, `Alt+T`, `Alt+N`, `Alt+Shift+T`).
- **Structured JSON Lines telemetry** (`--telemetry FILE|-`).

## [0.3.0] - 2026-12-27

### Added
- Shared D3D11 multi-display GUI windows (`--displays`), WASAPI shared-mode audio playback (`--audio`, `--volume`, `--mute`), basic MP4 (`ipcm`) recording (`--record`), ABR bitrate feedback (`--no-abr`), and default-display screen-off request (`Alt+O`).

## [0.2.0] - 2026-12-27

### Added
- **D3D11/DXGI zero-copy hardware decoding** (`IMFDXGIDeviceManager` + `IMFDXGIBuffer::GetResource` -> `ID3D11VideoProcessor` single-pass BT.709 NV12->BGRA) with automatic system-memory NV12 fallback (`--no-dxgi-zero-copy`).
- **Windows native viewer (`droidpane-gui.exe`)** with Per-Monitor-V2 DPI, borderless fullscreen (`Alt+F` / `F11`), source-resolution WIC PNG screenshots (`Alt+S`), and title-bar telemetry (`Alt+I`).
- **Desktop input & clipboard**: full keyboard + IME UTF-16 surrogate pair Unicode delivery, scroll wheel (vertical & horizontal), symmetric pinch-to-zoom (`Ctrl+Drag`), `Alt+H` / `Alt+B`, and verified on-demand `Ctrl+C` / `Ctrl+V` clipboard sync (no background polling).
- **Drag-and-drop `FilesV2` uploads** (`WM_DROPFILES`, 1–32 regular files, 256 KiB chunks, SHA-256 verification, no overwrite).
- **Hot rotation & resolution switching** via `VIDEO_CONFIG` generation tracking on Android (UID 2000), discarding stale input and pending clipboard copies across display changes.
- **Private display lab** (`droidlink display-lab --codec-bars`) for bounded end-to-end hardware encoder, color probe, and detached View input verification.
- **Win32 BT.709 fallback** when Media Foundation omits YUV matrix/range metadata (verified max RGB channel delta 1–2 on 960×540 landscape HEVC).
- Windows 11 benchmark suite (`--bench`, `--bench-frames`, `--hidden`): 1080p HEVC `398.05 FPS @ 2.56% CPU` (2.98× faster than CPU upload, decode+render P50 `2.25 ms`); 720p H.264 `711.97 FPS @ 2.89% CPU`.

### Changed
- Generalized build and verification documentation paths.
- Extended `DLNK` opcodes 22–30 (`KEY`, `TEXT`, `COPY`, `CLIP_TEXT`, `REJECTED`, `SCROLL`, `PASTE`, `VIDEO_CONFIG`, `CANCEL_TOUCH`).

## [0.1.0] - 2026-12-26

### Added
- Zero-root, zero-APK ephemeral DEX agent (`UID 2000`) deployed from memory over ADB `sync:` with random abstract sockets and RAII cleanup.
- Framed `DLNK` v1 protocol (28-byte big-endian header, max 8 MiB payload) with Rust/JVM cross-language conformance tests.
- Hardware H.264/HEVC multi-display capture via `DisplayManager` and `MediaCodec`, Annex-B GOP ring buffer, and Win32 named shared memory (`DLFB` v2) with mutex and `-Retired` event.
- Multi-touch snapshot engine (up to 10 fingers) with interpolation and `LIVE_TOUCH` persistent session support.
- `FilesV2` resumable file transfer (256 KiB blocks, SHA-256 prefix + full-file verification) and CLI `push`/`pull`/`clip-get`/`clip-set`.
- Loopback IPC server and stdlib-only Python SDK (`python/droidlink.py`).
- Dual-licensed under MIT OR Apache-2.0.
