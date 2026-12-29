//! High-performance native Windows user-space GUI for droidpane.
//!
//! Decodes H.264/HEVC access units via Windows Media Foundation MFT (or
//! low-latency FFmpeg pipe fallback) and presents NV12 frames directly through
//! a Direct3D 11 flip-model swapchain (`ID3D11VideoProcessor`).
#[cfg(any(windows, test))]
mod color;
#[cfg(any(windows, test))]
mod hud;
#[cfg(any(windows, test))]
mod input;
pub mod layout;
#[cfg(any(windows, test))]
mod metrics;
#[cfg(any(windows, test))]
mod pacing;
#[cfg(any(windows, test))]
mod panes;
#[cfg(any(windows, test))]
mod tiling;

#[cfg(windows)]
mod bench;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod native;
#[cfg(windows)]
mod overlay;
#[cfg(windows)]
mod renderer;
#[cfg(windows)]
mod window;

#[cfg(not(windows))]
use anyhow::Result;

#[cfg(not(windows))]
pub fn run_gui(_args: &[String]) -> Result<()> {
    anyhow::bail!(
        "droidpane-gui targets Windows x64 (Direct3D 11 / Media Foundation). On Linux use the droidlink CLI."
    )
}

#[cfg(windows)]
pub use win::run_gui;

#[cfg(windows)]
mod win {
    use super::decoder::{
        Codec, ColorSpace, DecodedFrame, DecoderChoice, PixelFormat, create_decoder,
        generate_demo_nv12,
    };
    use super::decoder::{DecoderDevice, VideoDecoder};
    use super::layout::{FrameMailbox, PerfHud, percentile};
    use super::{
        decoder::ComMfGuard,
        panes::{self, Group},
        renderer::{D3D11Renderer, Screenshots, SharedDevice},
    };
    use super::{
        input::{self, Feedback, InputQueue},
        native,
        window::{self, Window, pump_messages},
    };
    use super::{
        metrics::{self, Event},
        pacing::Schedule,
    };
    use crate::session::DisplayLink;
    use crate::{
        adb::Adb,
        audio_link, control, data,
        mapping::ShmReader,
        mp4::Format,
        profile::Profile,
        recording::{self, Feed, Recorder, State as RecordState},
        session::Session,
        video,
        wasapi::Output,
    };
    use anyhow::{Context, Result, bail, ensure};
    use droidlink_proto::Kind;
    use droidlink_proto::audio::Mode as AudioMode;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HWND;

    #[derive(Clone)]
    enum Mode {
        Live,
        Shm(String),
        Demo { seconds: Option<f64> },
        Bench { frames: u32 },
    }

    #[derive(Clone)]
    struct GuiOpts {
        adb: Adb,
        display: u32,
        displays: Vec<u32>,
        lab_fixed: bool,
        close_first: Option<u32>,
        lab_abr: bool,
        adaptive: Option<bool>,
        clipboard_auto: Option<bool>,
        hud: bool,
        turn_screen_off: bool,
        screenshot: Option<PathBuf>,
        one_shot: bool,
        record: Option<PathBuf>,
        record_dir: Option<PathBuf>,
        record_format: Format,
        audio_mode: Option<AudioMode>,
        telemetry: Option<PathBuf>,
        metrics: metrics::Sink,
        lab_switch: bool,
        layout: Option<PathBuf>,
        tiles: Option<super::tiling::Group>,
        audio: bool,
        volume: u32,
        muted: bool,
        media: Media,
        jar: Option<String>,
        width: u32,
        height: u32,
        fps: u32,
        bps: u32,
        codec: Codec,
        decoder: DecoderChoice,
        vsync: bool,
        zero_copy: bool,
        hidden: bool,
        live_seconds: Option<u32>,
        ui_test: bool,
        lab_bars: bool,
        lab_controls: bool,
        lab_drop: Option<PathBuf>,
        mode: Mode,
    }

    impl Default for GuiOpts {
        fn default() -> Self {
            Self {
                adb: Adb::default(),
                display: 0,
                displays: vec![],
                lab_fixed: false,
                close_first: None,
                lab_abr: false,
                adaptive: None,
                clipboard_auto: None,
                hud: false,
                turn_screen_off: false,
                screenshot: None,
                one_shot: false,
                record: None,
                record_dir: None,
                record_format: Format::Mp4,
                audio_mode: None,
                telemetry: None,
                metrics: metrics::Sink::default(),
                lab_switch: false,
                layout: None,
                tiles: None,
                audio: false,
                volume: 100,
                muted: false,
                media: Media::default(),
                jar: None,
                width: 720,
                height: 1280,
                fps: 60,
                bps: 8_000_000,
                codec: Codec::H264,
                decoder: DecoderChoice::Auto,
                vsync: false,
                zero_copy: true,
                hidden: false,
                live_seconds: None,
                ui_test: false,
                lab_bars: false,
                lab_controls: false,
                lab_drop: None,
                mode: Mode::Live,
            }
        }
    }

    const GUI_USAGE: &str = "droidpane-gui [options]
  --serial SERIAL        Target ADB device
  --display ID           Android display ID (default 0)
  --displays 0,2         Independent live windows or a concurrent --bench
  --lab-fixed            Require a fixed-size 720p/1080p private color fixture
  --lab-close-first N    Send WM_CLOSE to the first hidden lab HWND after N s
  --jar FILE             Use an external droidlink-agent.jar
  --width PX             Video width (default 720)
  --height PX            Video height (default 1280)
  --fps N                Target FPS (default 60)
  --bitrate BPS          Video bitrate ceiling (default 8000000)
  --adaptive-bitrate     Use queue delay, jitter and RTT feedback (--abr)
  --no-abr               Keep the fixed video bitrate
  --hud                  Show per-window metrics in a separate click-through overlay
  --clipboard auto|off   Sync new text in the focused live window (default off)
  --clipboard-self-test  Use a fresh, noninteractive Windows clipboard only
  --turn-screen-off      Turn off display 0 once after its first live frame
  --screenshot FILE.png  Asynchronously save a native-resolution PNG (new file)
                         With --hidden alone, exit after capture (30 s deadline)
  --audio                Duplicate allowed playback to one WASAPI output
  --audio-mode legacy|adaptive   Enable audio, choose timing and buffering
  --record-dir DIR       New independent MP4 file for every display
  --record-format mp4|fmp4   Classic (default) or checkpointed fragments
  --layout PATH          Save and restore manually positioned visible windows
  --telemetry PATH|-     JSON Lines to a new file or stdout, live mode
  --lab-switch           Exercise profile and recording keys on one hidden fixture
  --volume 0..200        Local gain in percent (enables audio, default 100)
  --mute                 Start locally muted (enables audio)
  --record FILE.mp4      Record first display and optional original PCM
  --lab-abr              Slow down a hidden color fixture for 2 seconds
  --codec h264|hevc      Codec (default h264)
  --decoder auto|mf|ffmpeg  Decoder backend (default auto)
  --vsync                Enable DXGI VSync
  --shm NAME             Attach read-only to Local\\DroidLink-* mapping
  --demo [--seconds N]   Animated GPU test window
  --record-probe FILE h264|hevc mp4|fmp4    Offline synthetic video + silent PCM
  --bench                Decode and present 300 test frames
  --bench-frames N       Set benchmark size (1..10000)
  --no-dxgi-zero-copy    Use system memory NV12 decoder output
  --lab-bars             Check the named private display-lab fixture only
  --lab-controls         Exercise directional keys and wheel on the codec lab
  --lab-drop PATH        Send one explicit test file to Download via WM_DROPFILES
  --hidden               Do not show or activate the window\n  --ui-self-test         Hidden D3D/Win32 rotation, hotkey and memory PNG check
  --live-seconds N       Stop a live session after 1..600 seconds

Hotkeys: Alt+F or F11 fullscreen | Alt+H home | Alt+B back | Alt+S PNG
         Alt+O HUD | Alt+I title statistics | Alt+P panel on/off (display 0) | Ctrl+Drag pinch
         Ctrl+C/V copy selection or paste | Ctrl+Shift+C/V pull/push clipboard
         Alt+M local mute | Alt+Plus / Alt+Minus volume
         Alt+R toggle recording | Alt+1/2/3 economy/balanced/original
         Alt+T retile | Alt+N next monitor | Alt+Shift+T release this placement
         Right back | Middle home | Wheel scroll | Drop files into Download";

    impl GuiOpts {
        fn parse(args: &[String]) -> Result<Option<Self>> {
            let mut o = Self::default();
            let mut i = 0usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--help" | "-h" | "help" => {
                        crate::report!("{GUI_USAGE}");
                        return Ok(None);
                    }
                    "--serial" => {
                        i += 1;
                        o.adb.serial = Some(args.get(i).context("missing --serial value")?.clone());
                    }
                    "--displays" => {
                        ensure!(o.displays.is_empty(), "choose --display or --displays once");
                        i += 1;
                        o.displays = panes::displays(args.get(i).context("missing display list")?)?;
                        o.display = o.displays[0];
                    }
                    "--lab-fixed" => o.lab_fixed = true,
                    "--lab-abr" => o.lab_abr = true,
                    "--no-abr" => o.adaptive = Some(false),
                    "--abr" | "--adaptive-bitrate" => o.adaptive = Some(true),
                    "--hud" => o.hud = true,
                    "--clipboard" => {
                        ensure!(o.clipboard_auto.is_none(), "choose --clipboard once");
                        i += 1;
                        o.clipboard_auto = Some(match args.get(i).map(String::as_str) {
                            Some("auto") => true,
                            Some("off") => false,
                            _ => bail!("expected --clipboard auto|off"),
                        });
                    }
                    "--turn-screen-off" => o.turn_screen_off = true,
                    "--screenshot" => {
                        i += 1;
                        let path = PathBuf::from(args.get(i).context("missing screenshot path")?);
                        ensure!(
                            o.screenshot.is_none()
                                && path
                                    .extension()
                                    .is_some_and(|x| x.eq_ignore_ascii_case("png")),
                            "choose one PNG file"
                        );
                        o.screenshot = Some(path);
                    }
                    "--audio" => o.audio = true,
                    "--no-audio" => {
                        o.audio = false;
                        o.audio_mode = None;
                    }
                    "--audio-mode" => {
                        ensure!(o.audio_mode.is_none(), "choose one audio mode");
                        i += 1;
                        o.audio_mode = Some(args.get(i).context("missing audio mode")?.parse()?);
                        o.audio = true;
                    }
                    "--record-format" => {
                        i += 1;
                        o.record_format =
                            args.get(i).context("missing recording format")?.parse()?;
                    }
                    "--record-dir" => {
                        i += 1;
                        let dir = args.get(i).context("missing directory")?;
                        ensure!(
                            !dir.is_empty() && o.record.is_none() && o.record_dir.is_none(),
                            "choose one recording output"
                        );
                        o.record_dir = Some(PathBuf::from(dir));
                    }
                    "--layout" => {
                        i += 1;
                        let path = args.get(i).context("missing layout path")?;
                        ensure!(
                            !path.is_empty() && o.layout.is_none(),
                            "choose one layout path"
                        );
                        o.layout = Some(PathBuf::from(path));
                    }
                    "--telemetry" => {
                        i += 1;
                        let path = args.get(i).context("missing telemetry destination")?;
                        ensure!(
                            !path.is_empty() && o.telemetry.is_none(),
                            "choose one telemetry destination"
                        );
                        o.telemetry = Some(PathBuf::from(path));
                    }
                    "--lab-switch" => o.lab_switch = true,
                    "--mute" => {
                        o.audio = true;
                        o.muted = true;
                    }
                    "--volume" => {
                        i += 1;
                        o.volume = args.get(i).context("missing volume percentage")?.parse()?;
                        ensure!(o.volume <= 200, "volume is a percentage (0..200)");
                        o.audio = true;
                    }
                    "--record" => {
                        i += 1;
                        let path = args.get(i).context("missing MP4 file name")?;
                        ensure!(
                            !path.is_empty() && o.record.is_none() && o.record_dir.is_none(),
                            "choose one MP4 file name"
                        );
                        o.record = Some(PathBuf::from(path));
                    }
                    "--lab-close-first" => {
                        i += 1;
                        o.close_first = Some(args.get(i).context("missing close time")?.parse()?);
                    }
                    "--display" => {
                        ensure!(o.displays.is_empty(), "choose --display or --displays once");
                        i += 1;
                        o.display = args.get(i).context("missing --display value")?.parse()?;
                        ensure!(o.display <= i32::MAX as u32, "invalid display");
                        o.displays.push(o.display);
                    }
                    "--jar" => {
                        i += 1;
                        o.jar = Some(args.get(i).context("missing --jar value")?.clone());
                    }
                    "--width" => {
                        i += 1;
                        o.width = args.get(i).context("missing --width value")?.parse()?;
                    }
                    "--height" => {
                        i += 1;
                        o.height = args.get(i).context("missing --height value")?.parse()?;
                    }
                    "--fps" => {
                        i += 1;
                        o.fps = args.get(i).context("missing --fps value")?.parse()?;
                    }
                    "--bitrate" => {
                        i += 1;
                        o.bps = args.get(i).context("missing --bitrate value")?.parse()?;
                    }
                    "--codec" => {
                        i += 1;
                        o.codec = match args.get(i).context("missing --codec value")?.as_str() {
                            "h264" => Codec::H264,
                            "hevc" => Codec::Hevc,
                            v => bail!("invalid codec {v}"),
                        };
                    }
                    "--decoder" => {
                        i += 1;
                        o.decoder =
                            DecoderChoice::parse(args.get(i).context("missing --decoder value")?)?;
                    }
                    "--vsync" => o.vsync = true,
                    "--no-dxgi-zero-copy" => o.zero_copy = false,
                    "--hidden" => o.hidden = true,
                    "--lab-controls" => o.lab_controls = true,
                    "--lab-drop" => {
                        i += 1;
                        o.lab_drop = Some(PathBuf::from(
                            args.get(i).context("missing drop test file")?,
                        ));
                    }
                    "--lab-bars" => o.lab_bars = true,
                    "--ui-self-test" => {
                        o.ui_test = true;
                        o.hidden = true;
                        o.mode = Mode::Demo { seconds: Some(1.0) };
                    }
                    "--live-seconds" => {
                        i += 1;
                        let n = args.get(i).context("missing live duration")?.parse()?;
                        ensure!((1..=600).contains(&n), "invalid live duration");
                        o.live_seconds = Some(n);
                    }
                    "--bench" => {
                        if !matches!(o.mode, Mode::Bench { .. }) {
                            o.mode = Mode::Bench { frames: 300 };
                        }
                    }
                    "--shm" => {
                        i += 1;
                        o.mode = Mode::Shm(args.get(i).context("missing --shm value")?.clone());
                    }
                    "--demo" => {
                        o.mode = Mode::Demo { seconds: None };
                    }
                    "--seconds" => {
                        i += 1;
                        let s: f64 = args.get(i).context("missing --seconds value")?.parse()?;
                        ensure!(s > 0.0 && s <= 600.0, "invalid --seconds");
                        o.mode = Mode::Demo { seconds: Some(s) };
                    }
                    "--bench-frames" => {
                        i += 1;
                        let n: u32 = args
                            .get(i)
                            .context("missing --bench-frames value")?
                            .parse()?;
                        ensure!((1..=10_000).contains(&n), "invalid --bench-frames");
                        o.mode = Mode::Bench { frames: n };
                    }
                    other => bail!("unknown GUI option {other}\n\n{GUI_USAGE}"),
                }
                i += 1;
            }
            if o.displays.is_empty() {
                o.displays.push(o.display);
            }
            ensure!(
                o.displays.len() == 1 || matches!(o.mode, Mode::Live | Mode::Bench { .. }),
                "multiple displays require live or bench mode"
            );
            ensure!(
                !o.lab_fixed || o.lab_bars,
                "--lab-fixed requires --lab-bars"
            );
            if let Some(path) = &o.screenshot {
                ensure!(
                    o.displays.len() == 1 && !o.ui_test,
                    "--screenshot requires one display without --ui-self-test"
                );
                ensure!(
                    o.record.as_ref() != Some(path)
                        && o.telemetry.as_ref() != Some(path)
                        && o.layout.as_ref() != Some(path),
                    "use separate output paths"
                );
                ensure!(!path.try_exists()?, "screenshot destination already exists");
                if o.hidden
                    && o.live_seconds.is_none()
                    && matches!(
                        o.mode,
                        Mode::Live | Mode::Shm(_) | Mode::Demo { seconds: None }
                    )
                {
                    ensure!(!o.lab_bars, "use --live-seconds for the private color lab");
                    o.one_shot = true;
                    if matches!(o.mode, Mode::Live) {
                        o.live_seconds = Some(30);
                    }
                }
            }
            if let Some(t) = o.close_first {
                ensure!(
                    o.lab_bars
                        && o.displays.len() >= 2
                        && t >= 2
                        && o.live_seconds.is_some_and(|n| t < n.saturating_sub(1)),
                    "invalid close time or missing timed multi-display lab"
                );
            }
            ensure!(
                (64..=8192).contains(&o.width)
                    && (64..=8192).contains(&o.height)
                    && (o.width | o.height).is_multiple_of(2)
                    && (1..=240).contains(&o.fps)
                    && (64000..=200000000).contains(&o.bps),
                "invalid dimensions, rate or bitrate"
            );
            ensure!(
                o.live_seconds.is_none() || matches!(o.mode, Mode::Live),
                "--live-seconds requires live mode"
            );
            ensure!(
                !o.hidden || !matches!(o.mode, Mode::Live) || o.live_seconds.is_some(),
                "hidden live sessions require a time limit"
            );
            ensure!(
                !o.ui_test || matches!(o.mode, Mode::Demo { .. }),
                "UI self-test cannot connect to a device"
            );
            ensure!(
                !o.lab_bars
                    || (!o.displays.contains(&0)
                        && o.live_seconds.is_some()
                        && o.hidden
                        && matches!(o.mode, Mode::Live)),
                "color lab requires a timed hidden non-default display"
            );
            ensure!(
                o.lab_bars || (!o.lab_controls && o.lab_drop.is_none()),
                "lab actions require --lab-bars"
            );
            ensure!(
                o.lab_drop.is_none() || o.displays.len() == 1,
                "one target for the lab file"
            );
            ensure!(
                matches!(o.mode, Mode::Live)
                    || (!o.audio
                        && o.record.is_none()
                        && o.record_dir.is_none()
                        && o.telemetry.is_none()
                        && o.adaptive.is_none()
                        && o.record_format == Format::Mp4),
                "audio, recording and ABR require live mode"
            );
            ensure!(
                !o.lab_abr
                    || (o.lab_fixed
                        && o.live_seconds.is_some_and(|n| n >= 10)
                        && o.adaptive != Some(false)),
                "lab ABR requires a fixed, timed lab of at least 10 s"
            );
            ensure!(
                !o.lab_switch
                    || (o.lab_fixed
                        && o.jar.is_none()
                        && o.record_dir.is_some()
                        && o.live_seconds.is_some_and(|n| n >= 11)),
                "lab switch requires a timed fixed lab and --record-dir"
            );
            ensure!(
                !o.lab_bars || !o.audio || o.jar.is_none(),
                "isolated audio requires the embedded agent"
            );
            ensure!(
                o.layout.is_none() || !o.hidden,
                "saved placement requires visible windows"
            );
            ensure!(
                o.clipboard_auto != Some(true)
                    || (matches!(o.mode, Mode::Live)
                        && o.jar.is_none()
                        && !o.hidden
                        && !o.lab_bars),
                "automatic clipboard requires a visible live window and the embedded agent"
            );
            ensure!(
                !o.turn_screen_off
                    || (matches!(o.mode, Mode::Live)
                        && o.displays.contains(&0)
                        && o.jar.is_none()
                        && !o.lab_bars),
                "--turn-screen-off requires live display 0 and the embedded agent"
            );
            Ok(Some(o))
        }
    }

    #[cfg(test)]
    mod options {
        use super::GuiOpts;
        fn parse(line: &str) -> Option<GuiOpts> {
            GuiOpts::parse(&line.split(' ').map(str::to_owned).collect::<Vec<_>>())
                .ok()
                .flatten()
        }
        #[test]
        fn capture_is_bounded_and_uses_an_independent_destination() {
            let path = format!("--screenshot {}.png", crate::session::unique().unwrap());
            let live = parse(&format!("--hidden {path}")).unwrap();
            assert!(live.one_shot && live.live_seconds == Some(30));
            assert!(
                !parse(&format!("--hidden --live-seconds 5 {path}"))
                    .unwrap()
                    .one_shot
            );
            assert!(!parse(&format!("--hidden --bench {path}")).unwrap().one_shot);
            for invalid in [
                "--screenshot bad.bmp",
                "--screenshot file.png --telemetry file.png",
                "--ui-self-test --screenshot dummy.png",
                "--displays 0,2 --screenshot dummy.png",
            ] {
                assert!(parse(invalid).is_none());
            }
        }
        #[test]
        fn hud_is_opt_in_and_independent_of_recording() {
            assert!(!parse("--demo").unwrap().hud);
            assert!(parse("--hud --hidden --bench-frames 32").unwrap().hud);
            let selected = parse("--hud --displays 0,2").unwrap();
            assert!(selected.hud && selected.record.is_none() && !selected.audio);
        }
        #[test]
        fn adaptive_bitrate_alias_selects_the_live_controller() {
            for arg in ["--abr", "--adaptive-bitrate"] {
                assert_eq!(parse(arg).unwrap().adaptive, Some(true));
            }
            assert_eq!(parse("--no-abr").unwrap().adaptive, Some(false));
            assert!(parse("--adaptive-bitrate --demo").is_none());
        }
        #[test]
        fn clipboard_and_power_require_the_correct_session() {
            assert!(parse("--clipboard auto --turn-screen-off").is_some());
            assert!(parse("--displays 2,0 --turn-screen-off").is_some());
            assert!(parse("--clipboard off --demo").is_some());
            for invalid in [
                "--clipboard always",
                "--clipboard auto --jar older.jar",
                "--clipboard auto --hidden --live-seconds 3",
                "--clipboard auto --demo",
                "--turn-screen-off --display 2",
                "--turn-screen-off --demo",
                "--turn-screen-off --jar older.jar",
            ] {
                assert!(parse(invalid).is_none());
            }
        }
    }

    #[derive(Clone, Default)]
    struct Media {
        feeds: Vec<Feed>,
        targets: Vec<DisplayLink>,
        status: audio_link::Status,
        speaker: Option<Arc<Output>>,
    }
    impl Media {
        fn audio_keys(&self) {
            let (mute, delta) = window::audio_keys();
            if !mute && delta == 0 {
                return;
            }
            let Some(player) = &self.speaker else {
                window::status("No audio output · use --audio");
                return;
            };
            if mute {
                window::status(if player.toggle_mute() {
                    "Audio muted"
                } else {
                    "Audio on"
                });
            }
            if delta != 0 {
                let value = player.adjust_volume(delta);
                window::status(format!("Volume {value}%"));
            }
        }
    }

    fn audio(opts: &mut GuiOpts) -> Result<audio_link::Receiver> {
        let mode = opts.audio_mode.unwrap_or(if opts.jar.is_some() {
            AudioMode::Legacy
        } else {
            AudioMode::Adaptive
        });
        opts.audio_mode = Some(mode);
        match Output::new(
            opts.volume,
            opts.muted || opts.lab_bars,
            mode == AudioMode::Adaptive,
        ) {
            Ok(player) => opts.media.speaker = Some(Arc::new(player)),
            Err(e) => eprintln!("WASAPI unavailable: {e:#}; video and recording continue"),
        }
        let player = opts.media.speaker.clone();
        let end = player.clone();
        let feeds = opts.media.feeds.clone();
        audio_link::Receiver::spawn(
            opts.media
                .targets
                .first()
                .context("missing audio display")?
                .clone(),
            mode,
            opts.media.status.clone(),
            move |pts, origin, pcm| {
                if let Some(speaker) = &player {
                    speaker.push(pts, origin, pcm);
                }
                for feed in &feeds {
                    feed.audio(pts, pcm);
                }
            },
            move || {
                if let Some(player) = end {
                    player.stop();
                }
            },
        )
    }

    pub fn run_gui(args: &[String]) -> Result<()> {
        if matches!(args,[flag] if flag=="--clipboard-self-test") {
            return super::clipboard::self_test();
        }
        if let [flag, path, codec, format] = args
            && flag == "--record-probe"
        {
            let codec = match codec.as_str() {
                "h264" => Codec::H264,
                "hevc" => Codec::Hevc,
                _ => bail!("invalid probe codec"),
            };
            return super::bench::record_probe(std::path::Path::new(path), codec, format.parse()?);
        }
        let Some(mut opts) = GuiOpts::parse(args)? else {
            return Ok(());
        };
        if !opts.hidden {
            opts.tiles = Some(super::tiling::Group::new(
                &opts.displays,
                window::monitors()?,
                opts.layout.clone(),
            )?);
        }
        let tiles = opts.tiles.clone();
        let writer = if let Some(path) = opts.telemetry.as_deref() {
            let (sink, writer) = metrics::Writer::open(path)?;
            opts.metrics = sink;
            Some(writer)
        } else {
            None
        };
        let result = run_windows(opts);
        if result.is_ok()
            && let Some(tiles) = tiles
        {
            tiles.save()?;
        }
        if let Some(writer) = writer {
            writer.finish()?;
        }
        result
    }
    fn run_windows(mut opts: GuiOpts) -> Result<()> {
        let _mf = ComMfGuard::new()?;
        let count = opts.displays.len();
        let gpu = SharedDevice::new(count)?;
        let group = Group::new(count);
        let fixture = if let Mode::Bench { frames } = opts.mode {
            Some(super::bench::Fixture::new(
                opts.codec,
                opts.width,
                opts.height,
                frames,
                count,
            )?)
        } else {
            None
        };
        if matches!(opts.mode, Mode::Live) {
            opts.adb = opts.adb.pinned()?;
            // Validate all private identities before starting any channel.
            // The audio worker inherits the first pinned fixture name.
            opts.media.targets = opts
                .displays
                .iter()
                .map(|&display| {
                    DisplayLink::new(opts.adb.clone(), opts.jar.clone(), display, opts.lab_bars)
                })
                .collect::<Result<_>>()?;
        }
        opts.media.feeds = (0..count).map(|_| Feed::default()).collect();
        let _receiver = if opts.audio {
            match audio(&mut opts) {
                Ok(worker) => Some(worker),
                Err(e) => {
                    eprintln!("audio unavailable: {e:#}; video continues");
                    None
                }
            }
        } else {
            None
        };
        let run = |index: usize| -> Result<()> {
            let mut local = opts.clone();
            local.display = opts.displays[index];
            let result = run_window(&local, &gpu, &group, index, fixture.as_ref());
            group.close(index);
            eprintln!(
                "window_closed display={} ok={}",
                local.display,
                result.is_ok()
            );
            result.with_context(|| format!("display {}", local.display))
        };
        if count == 1 {
            run(0)?;
        } else {
            thread::scope(|scope| -> Result<()> {
                let handles = (0..count)
                    .map(|i| scope.spawn(move || run(i)))
                    .collect::<Vec<_>>();
                let mut errors = Vec::new();
                for job in handles {
                    match job.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => errors.push(format!("{e:#}")),
                        Err(_) => errors.push("window thread stopped unexpectedly".into()),
                    }
                }
                ensure!(errors.is_empty(), "{}", errors.join(", "));
                Ok(())
            })?;
        }
        gpu.verify()?;
        if matches!(opts.mode, Mode::Demo { .. }) {
            return Ok(());
        }
        group.report(
            &opts.displays,
            opts.close_first.is_some(),
            fixture.is_some(),
        )
    }

    fn run_window(
        opts: &GuiOpts,
        gpu: &SharedDevice,
        group: &Group,
        index: usize,
        fixture: Option<&super::bench::Fixture>,
    ) -> Result<()> {
        match &opts.mode {
            Mode::Demo { seconds } => demo(opts, gpu, *seconds),
            Mode::Bench { frames } => {
                let (w, h) = if opts.hidden {
                    (opts.width, opts.height)
                } else {
                    (opts.width.min(1280), opts.height.min(900))
                };
                let win = Window::create(
                    "DroidPane • Video benchmark",
                    w,
                    h,
                    opts.hidden,
                    false,
                    opts.tiles.as_ref().map(|t| t.pane(index)),
                )?;
                if opts.hud {
                    super::overlay::open(win.0)?;
                }
                super::bench::run(
                    gpu,
                    fixture.context("missing fixture")?,
                    group,
                    index,
                    opts.display,
                    win.0,
                    opts.decoder,
                    opts.codec,
                    opts.width,
                    opts.height,
                    *frames,
                    opts.vsync,
                    opts.zero_copy,
                    opts.screenshot.as_deref(),
                    pump_messages,
                )
            }
            Mode::Live | Mode::Shm(_) => viewer(opts, gpu, group, index),
        }
    }

    fn demo(opts: &GuiOpts, gpu: &SharedDevice, seconds: Option<f64>) -> Result<()> {
        let win = Window::create(
            "DroidPane • D3D11",
            opts.width,
            opts.height,
            opts.hidden,
            false,
            opts.tiles.as_ref().map(|t| t.pane(0)),
        )?;
        let hwnd = win.0;
        if opts.hud {
            super::overlay::open(hwnd)?;
        }
        let (w, h) = window::client(hwnd)?;
        let mut renderer = D3D11Renderer::new(gpu, hwnd, w, h, opts.vsync)?;
        let mut hud = PerfHud::new(240);
        let start = Instant::now();
        let mut last_title = start;
        let mut idx = 0u64;
        let mut captures = Screenshots::new(opts.screenshot.clone());
        let mut buf = Vec::new();
        let mut samples = VecDeque::with_capacity(240);
        loop {
            let (quit, resize) = pump_messages();
            if quit || control::cancelled() {
                break;
            }
            if let Some((w, h)) = resize {
                renderer.resize(w, h)?;
            }
            let (fw, fh) = if opts.ui_test && idx % 2 == 1 {
                (opts.height, opts.width)
            } else {
                (opts.width, opts.height)
            };
            if opts.ui_test {
                let (w, h) = window::fit(hwnd, fw, fh, idx == 0)?;
                renderer.resize(w, h)?;
            }
            let t = Instant::now();
            generate_demo_nv12(fw, fh, idx, &mut buf);
            let frame = DecodedFrame {
                width: fw,
                height: fh,
                stride: fw,
                gpu: None,
                format: PixelFormat::Nv12,
                data: std::mem::take(&mut buf),
                pts_us: idx * 16667,
                decode_us: t.elapsed().as_micros() as u64,
                color_space: ColorSpace::default(),
            };
            let gpu = renderer.present_frame(&frame)?;
            window::viewport(renderer.last_viewport(), fw, fh);
            hud.record(frame.decode_us, gpu);
            buf = frame.data;
            if samples.len() == 240 {
                samples.pop_front();
            }
            samples.push_back(gpu);
            if opts.ui_test {
                window::check_hotkeys(hwnd)?;
                let bytes = renderer.png()?;
                ensure!(
                    bytes[16..20] == fw.to_be_bytes() && bytes[20..24] == fh.to_be_bytes(),
                    "wrong source PNG dimensions"
                );
                crate::report!(
                    "PASS hidden-ui source={fw}x{fh} png_bytes={} render={} hotkeys=Alt+F,Alt+I,Alt+S,Alt+M,Volume,Alt+R,Alt+1/2/3,Alt+T,Alt+N,Alt+P,Alt+O",
                    bytes.len(),
                    renderer.path()
                );
                if idx == 2 {
                    window::check_placement(hwnd)?;
                    break;
                }
            } else if captures.tick(&renderer, true)? && opts.one_shot {
                break;
            }
            if opts.one_shot && start.elapsed() >= Duration::from_secs(30) {
                break;
            }
            idx += 1;
            if last_title.elapsed() >= Duration::from_millis(250) {
                super::overlay::update(|| {
                    super::hud::Reading::sample(
                        &hud,
                        None,
                        None,
                        RecordState::Idle,
                        super::hud::Clip::Off,
                    )
                });
                window::set_title(
                    hwnd,
                    "DroidPane",
                    &hud.title_suffix("demo", renderer.label(), 0),
                );
                last_title = Instant::now();
            }
            if seconds.is_some_and(|n| !opts.ui_test && start.elapsed().as_secs_f64() >= n) {
                break;
            }
        }
        captures.finish(&renderer)?;
        crate::report!(
            "demo renderer={} frames={} p50_us={} p99_us={} fps={:.2}",
            renderer.label(),
            hud.total_frames(),
            percentile(&samples, 0.50),
            percentile(&samples, 0.99),
            hud.total_frames() as f64 / start.elapsed().as_secs_f64().max(1e-6)
        );
        Ok(())
    }

    struct Picture {
        frame: DecodedFrame,
        source: video::Geometry,
        generation: u64,
        timing: video::FrameTime,
        bytes: u64,
        decoder: &'static str,
    }

    enum Update {
        Frame(Picture),
        Reset,
        Error(String),
    }
    type Mailbox = FrameMailbox<Update>;
    fn submit_frame(mailbox: &Mailbox, next: Update) {
        mailbox.replace(next, |previous| matches!(previous, Update::Frame(_)));
    }

    struct Decoder {
        decoder: Option<Box<dyn VideoDecoder>>,
        choice: DecoderChoice,
        device: Option<DecoderDevice>,
        last: Option<(u32, usize)>,
        source: Option<(Codec, video::Geometry)>,
        generation: u64,
        times: video::FrameTimes,
        frames: Mailbox,
        input: InputQueue,
    }
    impl Decoder {
        fn reset(&mut self) {
            self.last = None;
            self.source = None;
            self.decoder = None;
            self.times.clear();
            submit_frame(&self.frames, Update::Reset);
        }
        fn feed(
            &mut self,
            mode: (Codec, video::Geometry),
            first: u32,
            bytes: &[u8],
            pts: u64,
            timing: video::FrameTime,
            total: u64,
        ) -> Result<()> {
            let (codec, source) = mode;
            if self.source != Some(mode) {
                self.reset();
                self.decoder = Some(create_decoder(
                    self.choice,
                    codec,
                    source.width,
                    source.height,
                    self.device.clone(),
                )?);
                self.generation = self.generation.wrapping_add(1);
                self.source = Some(mode);
                eprintln!(
                    "decoder_generation={} decoder={} codec={} coded={}x{} native={}x{} rotation={}",
                    self.generation,
                    self.decoder.as_ref().context("decoder")?.name(),
                    codec.as_str(),
                    source.width,
                    source.height,
                    source.native_width,
                    source.native_height,
                    source.rotation * 90
                );
            }
            let off = match self.last {
                Some((old, n)) if old == first && bytes.len() >= n => n,
                _ => 0,
            };
            if bytes.len() == off {
                return Ok(());
            }
            self.last = Some((first, bytes.len()));
            self.times.push(pts, timing);
            let decoder = self.decoder.as_mut().context("missing decoder")?;
            for frame in decoder.push_access_unit(&bytes[off..], pts)? {
                let timing = self
                    .times
                    .take(frame.pts_us, decoder.name().starts_with("ffmpeg-"));
                submit_frame(
                    &self.frames,
                    Update::Frame(Picture {
                        frame,
                        source,
                        generation: self.generation,
                        timing,
                        bytes: total,
                        decoder: decoder.name(),
                    }),
                );
            }
            Ok(())
        }
    }

    struct Workers {
        stop: Arc<AtomicBool>,
        jobs: Vec<thread::JoinHandle<()>>,
    }
    impl Workers {
        fn new() -> Self {
            Self {
                stop: Arc::new(AtomicBool::new(false)),
                jobs: vec![],
            }
        }
        fn spawn(&mut self, job: impl FnOnce(Arc<AtomicBool>) + Send + 'static) {
            let stop = self.stop.clone();
            self.jobs.push(thread::spawn(move || {
                control::scoped(stop.clone(), || job(stop))
            }));
        }
    }
    impl Drop for Workers {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // Session watchers and READY loops observe this viewer's cancellation scope.
            for job in self.jobs.drain(..) {
                while !job.is_finished() {
                    window::drain_sent();
                    thread::sleep(Duration::from_millis(2));
                }
                if job.join().is_err() {
                    eprintln!("GUI worker stopped unexpectedly");
                }
            }
        }
    }
    type Transfer = Arc<Mutex<Option<String>>>;

    fn interaction(
        hwnd: HWND,
        workers: &mut Workers,
        target: DisplayLink,
        opts: &GuiOpts,
        transfer: Transfer,
        queue: InputQueue,
    ) -> mpsc::Receiver<Feedback> {
        let (files_tx, files_rx) = mpsc::sync_channel::<Vec<PathBuf>>(4);
        let (notice, feedback) = mpsc::sync_channel(16);
        let clip = if !opts.hidden && !target.is_lab() {
            let (client, worker) = super::clipboard::Client::new(
                hwnd,
                opts.clipboard_auto == Some(true),
                queue.clone(),
                notice.clone(),
                target.clone(),
            );
            workers.spawn(move |_| worker.run());
            Some(client)
        } else {
            None
        };
        window::connect(queue.clone(), files_tx, clip);
        let display = opts.display;
        let pinned = target.adb.clone();
        let events = notice.clone();
        let verify = opts.lab_controls;
        workers.spawn(move |stop| {
            let mut attempt = 0u8;
            while !stop.load(Ordering::Acquire) && !control::cancelled() {
                let res = target.open().and_then(|mut s| {
                    attempt = 0;
                    input::drive(&mut s.io, display, &queue, &stop, |f| {
                        if verify || !matches!(f, Feedback::Delivered(_)) {
                            let _ = events.try_send(f);
                        }
                    })
                });
                if stop.load(Ordering::Acquire) || control::cancelled() {
                    break;
                }
                if let Err(e) = res {
                    eprintln!("control disconnected: {e:#}");
                }
                let _ = control::wait(control::backoff(attempt));
                attempt = attempt.saturating_add(1);
            }
        });
        let jar = opts.jar.clone();
        workers.spawn(move |stop| {
            while !stop.load(Ordering::Acquire) && !control::cancelled() {
                let paths = match files_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(p) => p,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => return,
                };
                for path in paths {
                    if stop.load(Ordering::Acquire) || control::cancelled() {
                        return;
                    }
                    let put = |msg: Option<String>| {
                        *transfer.lock().unwrap_or_else(|p| p.into_inner()) = msg
                    };
                    put(Some("Preparing file…".into()));
                    let result = (|| -> Result<String> {
                        let remote = native::upload_name(&path)?;
                        let meta = path.symlink_metadata()?;
                        ensure!(meta.is_file() && !meta.is_symlink(), "drop a regular file");
                        let mut session = Session::open(&pinned, jar.as_deref())?;
                        session.io.set_read_timeout(None)?;
                        session.io.set_write_timeout(None)?;
                        let begin = Instant::now();
                        let mut watermark = None;
                        data::push(
                            &mut session.io,
                            path.to_str().context("non-Unicode file name")?,
                            &remote,
                            false,
                            |p| {
                                control::active()?;
                                let pct = 100.0 * (p.done as f64) / (p.total.max(1) as f64);
                                let rate =
                                    p.done as f64 / 1e6 / begin.elapsed().as_secs_f64().max(1e-3);
                                if watermark != Some((pct / 25.0) as u32) {
                                    eprintln!("drop_progress done={} total={} pct={pct:.1} MBps={rate:.3}",p.done,p.total);
                                    watermark = Some((pct / 25.0) as u32);
                                }
                                put(Some(format!(
                                    "{}  {:.1}%  {:.2} MB/s",
                                    path.file_name().unwrap_or_default().to_string_lossy(),
                                    pct,
                                    rate
                                )));
                                Ok(())
                            },
                        )
                    })();
                    put(None);
                    let note = match result {
                        Ok(summary) => {
                            eprintln!("drop_upload {summary}");
                            let _=notice.try_send(Feedback::Uploaded);
                            "Saved to Android Download"
                        }
                        Err(e) => {
                            eprintln!("drop_upload failed: {e:#}");
                            "Upload failed, check access or duplicate name"
                        }
                    };
                    let _ = notice.try_send(Feedback::Status(note));
                }
            }
        });
        feedback
    }
    fn shm(decoder: &mut Decoder, reader: ShmReader, stop: &AtomicBool) -> Result<()> {
        let mut last_seq = None;
        let mut count = 0;
        while !stop.load(Ordering::Acquire) && !control::cancelled() {
            let Some(snap) = reader.poll_latest(last_seq)? else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            last_seq = Some(snap.seq);
            let g = video::Geometry {
                native_width: snap.native_width,
                native_height: snap.native_height,
                rotation: snap.rotation,
                width: snap.width,
                height: snap.height,
            };
            let n = match decoder.last {
                Some((first, n)) if first == snap.first_seq => snap.data.len().saturating_sub(n),
                _ => snap.data.len(),
            };
            count += n as u64;
            decoder.feed(
                (Codec::from_u32(snap.codec), g),
                snap.first_seq,
                &snap.data,
                snap.pts_us,
                video::FrameTime::default(),
                count,
            )?;
        }
        Ok(())
    }

    fn stream(
        dec: &mut Decoder,
        target: &DisplayLink,
        cfg: video::Config,
        stop: &AtomicBool,
        record: Feed,
        adaptive: bool,
        profile: Option<&Profile>,
    ) {
        let mut tries = 0u8;
        let mut retry_delay = 0u8;
        while !stop.load(Ordering::Acquire) && !control::cancelled() {
            let res = target.open().and_then(|mut session| {
                let frames = dec.frames.clone();
                let result = video::stream_timed(
                    &mut session.io,
                    cfg,
                    session.rtt_us,
                    tries,
                    video::StreamExtras {
                        record: Some(&record),
                        profile,
                        adaptive,
                        request_idr: profile.is_some(),
                        overwrites: Some(&|| frames.dropped()),
                    },
                    |h, mode, gop, timing, total| {
                        ensure!(!stop.load(Ordering::Acquire), "session stopped");
                        let Some(g) = gop else {
                            if h.kind == Kind::Display && mode.width == 0 {
                                dec.input.video_lost(dec.generation);
                            }
                            if matches!(h.kind, Kind::Display | Kind::VideoConfig) {
                                dec.reset();
                            } else {
                                dec.last = None;
                            }
                            return Ok(true);
                        };
                        dec.feed(
                            (Codec::from_u32(cfg.codec), mode),
                            g.first_seq(),
                            g.bytes(),
                            h.pts_us,
                            timing,
                            total,
                        )?;
                        retry_delay = 0;
                        Ok(true)
                    },
                );
                dec.input.video_lost(dec.generation);
                result
            });
            if stop.load(Ordering::Acquire) || control::cancelled() {
                break;
            }
            dec.reset();
            if let Err(e) = res {
                eprintln!("video disconnected: {e:#}");
            }
            let delay = control::backoff(retry_delay);
            tries = tries.saturating_add(1);
            eprintln!("video retry={tries} delay_ms={}", delay.as_millis());
            retry_delay = retry_delay.saturating_add(1);
            if control::wait(delay).is_err() {
                break;
            }
        }
    }

    #[derive(Default)]
    struct Receipts {
        keys: u32,
        scrolls: u32,
        drops: u32,
    }
    fn feedback(hwnd: HWND, rx: &mpsc::Receiver<Feedback>, proof: &mut Receipts) {
        for item in rx.try_iter() {
            match item {
                Feedback::Status(msg) => window::status(msg),
                Feedback::Uploaded => proof.drops += 1,
                Feedback::Delivered(kind) => {
                    if kind == Kind::Key {
                        proof.keys += 1;
                    }
                    if kind == Kind::Scroll {
                        proof.scrolls += 1;
                    }
                }
                Feedback::Copied(epoch, version, text) => {
                    window::copied(hwnd, epoch, version, text)
                }
            }
        }
    }
    fn viewer(opts: &GuiOpts, gpu: &SharedDevice, group: &Group, index: usize) -> Result<()> {
        let live = matches!(opts.mode, Mode::Live);
        let pinned = opts.media.targets.get(index).cloned();
        let win = Window::create(
            "DroidPane",
            opts.width,
            opts.height,
            opts.hidden,
            live,
            opts.tiles.as_ref().map(|t| t.pane(index)),
        )?;
        let hwnd = win.0;
        if opts.hud {
            super::overlay::open(hwnd)?;
        }
        let (w, h) = window::client(hwnd)?;
        let mut renderer = D3D11Renderer::new(gpu, hwnd, w, h, opts.vsync)?;
        let frames = Mailbox::new();
        let device = renderer.decoder_device(opts.zero_copy);
        let choice = opts.decoder;
        let output = frames.clone();
        // Construct and destroy the MF/COM state on a single worker.
        let queue = InputQueue::default();
        let input = queue.clone();
        let make_decoder = move || Decoder {
            input,
            decoder: None,
            choice,
            device,
            source: None,
            generation: 0,
            last: None,
            times: video::FrameTimes::default(),
            frames: output,
        };
        let profile = Arc::new(Profile::default());
        let mut recorder = Recorder::new(opts.media.feeds[index].clone());
        let codec = u32::from(opts.codec == Codec::Hevc);
        let start_record = |rec: &mut Recorder, first: bool| {
            let path = if let Some(path) = &opts.record
                && index == 0
                && first
            {
                Ok(path.clone())
            } else {
                let dir = opts
                    .record_dir
                    .as_deref()
                    .or_else(|| opts.record.as_deref().and_then(std::path::Path::parent))
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."));
                recording::new_path(dir, opts.display)
            };
            rec.start(path, codec, opts.fps, opts.record_format, opts.audio);
        };
        if live && (opts.record_dir.is_some() || index == 0 && opts.record.is_some()) {
            start_record(&mut recorder, true);
        }
        let mut captures = Screenshots::new(opts.screenshot.clone());
        let mut workers = Workers::new();
        let transfer = Transfer::default();
        let events = if let Some(target) = pinned {
            let cfg = video::Config {
                display: opts.display,
                width: opts.width,
                height: opts.height,
                fps: opts.fps,
                bps: opts.bps,
                seconds: 0,
                codec: u32::from(opts.codec == Codec::Hevc),
            };
            let events = interaction(
                hwnd,
                &mut workers,
                target.clone(),
                opts,
                transfer.clone(),
                queue.clone(),
            );
            let record = opts.media.feeds[index].clone();
            let controls = opts.jar.is_none().then(|| profile.clone());
            let adaptive = opts.adaptive.unwrap_or(opts.jar.is_none());
            workers.spawn(move |stop| {
                stream(
                    &mut make_decoder(),
                    &target,
                    cfg,
                    &stop,
                    record,
                    adaptive,
                    controls.as_deref(),
                )
            });
            Some(events)
        } else if let Mode::Shm(name) = &opts.mode {
            let reader = ShmReader::open(name)?;
            workers.spawn(move |stop| {
                let mut decoder = make_decoder();
                if let Err(e) = shm(&mut decoder, reader, &stop) {
                    submit_frame(&decoder.frames, Update::Error(e.to_string()));
                }
            });
            None
        } else {
            unreachable!()
        };
        let base = if live {
            format!("DroidPane  ·  Display {}", opts.display)
        } else {
            "DroidPane  ·  SHM".to_owned()
        };
        let mut hud = PerfHud::new(240);
        let start = Instant::now();
        let mut last_title = start;
        let mut previous_state = None;
        let mut previous_profile = (3, 0);
        let mut last_metric = start;
        let mut schedule = Schedule::default();
        let mut switch_step = 0;
        let mut saw_economy = false;
        let mut saw_balanced = false;
        let mut switch_at = None;
        let mut saw_restart = false;
        let mut saw_stop = false;
        let mut recent = VecDeque::with_capacity(240);
        let mut bytes = 0u64;
        let mut sample = (start, 0u64);
        let mut mbps = 0.0;
        let mut label = "connecting";
        let mut active = None;
        let mut generations = 0u32;
        let mut proof = Receipts::default();
        let mut controls_sent = false;
        let mut drop_sent = false;
        let mut probes = 0u32;
        let mut bad_colors = 0u32;
        let mut sample_at = None;
        let mut first = true;
        let mut direct = 0u64;
        let mut uploaded = 0u64;
        let mut bgra = 0u64;
        let mut last_present = None;
        let mut max_gap = 0;
        // The launch override is one-shot. Reconnecting a stopped input
        // channel must never darken a panel that the agent has restored.
        let mut initial_off = opts.turn_screen_off && opts.display == 0;
        let mut progress = Instant::now();
        loop {
            if index == 0
                && opts
                    .close_first
                    .is_some_and(|n| start.elapsed() >= Duration::from_secs(u64::from(n)))
            {
                window::close_lab(hwnd)?;
                crate::report!(
                    "lab_close display={} frames={} action=WM_CLOSE",
                    opts.display,
                    hud.total_frames()
                );
            }
            let (quit, resize) = pump_messages();
            if quit
                || control::cancelled()
                || opts
                    .live_seconds
                    .is_some_and(|limit| start.elapsed() >= Duration::from_secs(u64::from(limit)))
            {
                break;
            }
            opts.media.audio_keys();
            if opts.lab_switch
                && index == 0
                && switch_step < 5
                && probes > 0
                && active.is_some()
                && switch_at.is_none_or(|at| Instant::now() >= at)
            {
                let key = [0x31, 0x52, 0x32, 0x33, 0x52][switch_step];
                switch_at = Some(Instant::now() + Duration::from_millis(1500));
                window::lab_key(hwnd, key)?;
                switch_step += 1;
            }
            if window::take_record() && live {
                match recorder.poll() {
                    RecordState::Idle | RecordState::Failed => start_record(&mut recorder, false),
                    RecordState::Active | RecordState::Waiting => recorder.stop(),
                    RecordState::Stopping => window::status("Finalizing previous recording"),
                }
            }
            if let Some(level) = window::take_profile() {
                if live && opts.jar.is_none() {
                    profile.request(level);
                    window::status(format!("Requested profile {level}"));
                } else {
                    window::status("Profiles require live video and the embedded agent");
                }
            }
            if opts.lab_abr && index == 0 && (2..4).contains(&start.elapsed().as_secs()) {
                // Real pressure on this window's single-slot mailbox only.
                thread::sleep(Duration::from_millis(85));
            }
            if let Some(rx) = &events {
                feedback(hwnd, rx, &mut proof);
            }
            if let Some((w, h)) = resize {
                renderer.resize(w, h)?;
            }
            let incoming = frames.wait_take(schedule.wait(Instant::now()));
            let update = match incoming {
                Some(Update::Error(e)) => Some(Update::Error(e)),
                Some(Update::Reset) => {
                    schedule.reset();
                    Some(Update::Reset)
                }
                frame => {
                    if let Some(Update::Frame(p)) = frame {
                        let now = Instant::now();
                        let due = opts
                            .media
                            .speaker
                            .as_ref()
                            .map_or(now, |s| s.deadline(p.timing.media_us, now));
                        schedule.push(p.generation, due, p);
                    }
                    schedule.take(Instant::now()).map(Update::Frame)
                }
            };
            match update {
                Some(Update::Error(msg)) => bail!("frame reader: {msg}"),
                Some(Update::Reset) => {
                    window::invalidate();
                    active = None;
                }
                Some(Update::Frame(p)) => {
                    let new = active != Some(p.generation);
                    if new {
                        window::invalidate();
                        let (w, h) = window::fit(hwnd, p.frame.width, p.frame.height, first)?;
                        renderer.resize(w, h)?;
                        active = Some(p.generation);
                        first = false;
                        generations += 1;
                        if opts.lab_fixed && !(opts.lab_switch && index == 0) {
                            ensure!(
                                (p.frame.width, p.frame.height) == (opts.width, opts.height),
                                "unexpected fixed display size"
                            );
                        }
                        if opts.lab_bars {
                            sample_at = Some(Instant::now() + Duration::from_millis(450));
                        }
                    }
                    if sample_at.is_some_and(|t| Instant::now() >= t) {
                        let err = super::bench::probe(&mut renderer, &p.frame)?;
                        bad_colors +=
                            u32::from(err > 12 || p.frame.color_space != ColorSpace::default());
                        probes += 1;
                        crate::report!(
                            "lab_color generation={generations} max_error={err} rotation={} size={}x{}",
                            p.source.rotation * 90,
                            p.frame.width,
                            p.frame.height
                        );
                        let png = renderer.png()?;
                        ensure!(
                            png[16..20] == p.frame.width.to_be_bytes()
                                && png[20..24] == p.frame.height.to_be_bytes(),
                            "unexpected captured frame size"
                        );
                        crate::report!(
                            "lab_png generation={generations} bytes={} in_memory=true",
                            png.len()
                        );
                        sample_at = None;
                    }
                    let t = renderer.present_frame(&p.frame)?;
                    group.presented(index);
                    if let Some(player) = &opts.media.speaker
                        && group.reference(index)
                        && p.timing.media_us != 0
                    {
                        player.present(p.timing.media_us);
                    }
                    let now = Instant::now();
                    if let Some(last) = last_present {
                        max_gap = max_gap.max(now.duration_since(last).as_micros());
                    }
                    last_present = Some(now);
                    if live && new {
                        queue.presented(p.generation);
                    }
                    if opts.displays.len() > 1 && progress.elapsed() >= Duration::from_secs(1) {
                        crate::report!(
                            "present display={} seconds={:.3} frames={} path={} max_gap_us={max_gap}",
                            opts.display,
                            start.elapsed().as_secs_f64(),
                            hud.total_frames() + 1,
                            renderer.path()
                        );
                        progress = now;
                    }
                    window::viewport(
                        renderer.last_viewport(),
                        p.source.native_width,
                        p.source.native_height,
                    );
                    if new {
                        eprintln!(
                            "present_generation={generations} path={} coded={}x{} touch={}x{} rotation={} viewport={}x{}",
                            renderer.path(),
                            p.frame.width,
                            p.frame.height,
                            p.source.native_width,
                            p.source.native_height,
                            p.source.rotation * 90,
                            renderer.last_viewport().width,
                            renderer.last_viewport().height
                        );
                    }
                    match renderer.path() {
                        "dxgi-zero-copy" => direct += 1,
                        "cpu-upload" => uploaded += 1,
                        _ => bgra += 1,
                    }
                    hud.record(p.frame.decode_us, t);
                    label = p.decoder;
                    if let Some(origin) = p.timing.origin {
                        if recent.len() == 240 {
                            recent.pop_front();
                        }
                        recent.push_back(origin.elapsed().as_micros() as u64);
                    }
                    bytes = p.bytes;
                }
                None => {}
            }
            if active.is_some() {
                if initial_off && window::power_off() {
                    initial_off = false;
                }
                if opts.lab_bars && probes > 0 {
                    if opts.lab_controls && !controls_sent {
                        controls_sent = window::exercise_input(hwnd)?;
                    }
                    if !drop_sent && let Some(path) = &opts.lab_drop {
                        native::lab_drop(hwnd, path)?;
                        crate::report!("lab_win32 WM_DROPFILES=1 unicode=true");
                        drop_sent = true;
                    }
                }
            }
            let saved = captures.tick(&renderer, active.is_some())?;
            if opts.one_shot && (saved || start.elapsed() >= Duration::from_secs(30)) {
                break;
            }
            let state = recorder.poll();
            let current = (profile.current(), profile.rejected());
            let state_changed = previous_state != Some(state);
            let profile_changed = previous_profile != current;
            if opts.lab_switch && index == 0 {
                saw_economy |= current.0 == 1;
                saw_balanced |= current.0 == 2;
                saw_stop |= switch_step >= 2 && state == RecordState::Idle;
                saw_restart |= switch_step == 5 && state == RecordState::Active;
            }
            if profile_changed {
                if current.1 != 0 {
                    window::status(format!("Profile {} rejected", current.1));
                } else {
                    window::status(format!("Profile {} active", current.0));
                }
            }
            if state_changed {
                eprintln!("recording display={} state={}", opts.display, state.label());
            }
            if state_changed
                || profile_changed
                || last_title.elapsed() >= Duration::from_millis(200)
            {
                previous_state = Some(state);
                previous_profile = current;
                if sample.0.elapsed() >= Duration::from_millis(500) {
                    mbps = 8e-6 * (bytes.saturating_sub(sample.1)) as f64
                        / sample.0.elapsed().as_secs_f64();
                    sample = (Instant::now(), bytes);
                }
                let latency = if recent.is_empty() {
                    "n/a".into()
                } else {
                    format!("{:.1} ms", percentile(&recent, 0.50) as f64 / 1000.0)
                };
                let mut detail = if active.is_none() {
                    "Waiting for display".into()
                } else {
                    format!(
                        "{:.1} FPS · {:.2} Mbit/s · {label}/{} · E2E {latency} · {} dropped",
                        hud.fps(),
                        mbps,
                        renderer.path(),
                        frames.dropped()
                    )
                };
                if opts.audio {
                    let note = match (&opts.media.speaker, opts.media.status.current()) {
                        (_, audio_link::State::Unavailable(reason)) => {
                            format!("Audio unavailable · {reason}")
                        }
                        (_, audio_link::State::Connecting) => "Audio connecting".to_owned(),
                        (None, _) => "WASAPI unavailable".to_owned(),
                        (Some(player), audio_link::State::Ready) => player.summary(),
                    };
                    detail.push_str(" · ");
                    detail.push_str(&note);
                }
                // The recording indicator belongs in the base title so
                // Alt+I, upload progress and transient notices cannot hide it.
                let title = match state {
                    RecordState::Idle => base.clone(),
                    RecordState::Waiting => format!("Waiting for IDR · {base}"),
                    RecordState::Stopping => format!("Finalizing · {base}"),
                    state => super::layout::viewer_title(&base, Some(state == RecordState::Failed)),
                };
                detail.push_str(&format!(" · profile {}", current.0));
                if opts.clipboard_auto == Some(true) {
                    detail.push_str(" · clipboard ");
                    detail.push_str(window::clipboard_status().label());
                }
                super::overlay::update(|| {
                    let skew = opts.media.speaker.as_ref().and_then(|speaker| {
                        matches!(opts.media.status.current(), audio_link::State::Ready)
                            .then(|| speaker.metrics()[4])
                    });
                    super::hud::Reading::sample(
                        &hud,
                        Some(mbps),
                        skew,
                        state,
                        window::clipboard_status(),
                    )
                });
                let progress = transfer.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if let Some(text) = progress {
                    window::set_title(hwnd, &format!("{title} · {text}"), "");
                } else {
                    window::set_title(hwnd, &title, &detail);
                }
                last_title = Instant::now();
            }
            if state_changed
                || profile_changed
                || last_metric.elapsed() >= Duration::from_millis(500)
            {
                let event = if state_changed {
                    Event::Recording
                } else if profile_changed {
                    Event::Profile
                } else {
                    Event::Sample
                };
                opts.metrics.send(metrics::Sample {
                    event,
                    display: opts.display,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    frames: hud.total_frames(),
                    dropped: frames.dropped(),
                    sync_skipped: schedule.skipped,
                    rate_milli: (hud.fps() * 1000.0) as u64,
                    video_kbps: (mbps * 1000.0) as u64,
                    generation: generations,
                    profile: current.0,
                    rejected: current.1,
                    recording: state,
                    mode: opts.audio_mode,
                    audio: opts.media.speaker.as_ref().map(|s| s.metrics()),
                })?;
                last_metric = Instant::now();
            }
        }
        frames.close();
        schedule.reset();
        let elapsed = start.elapsed().as_secs_f64();
        drop(workers);
        let finished = recorder.finish();
        opts.metrics.send(metrics::Sample {
            event: Event::Closed,
            display: opts.display,
            elapsed_ms: start.elapsed().as_millis() as u64,
            frames: hud.total_frames(),
            dropped: frames.dropped(),
            sync_skipped: schedule.skipped,
            rate_milli: (hud.fps() * 1000.0) as u64,
            video_kbps: (mbps * 1000.0) as u64,
            generation: generations,
            profile: profile.current(),
            rejected: profile.rejected(),
            recording: if finished.is_ok() {
                RecordState::Idle
            } else {
                RecordState::Failed
            },
            mode: opts.audio_mode,
            audio: opts.media.speaker.as_ref().map(|s| s.metrics()),
        })?;
        finished?;
        captures.finish(&renderer)?;
        if opts.lab_switch && index == 0 {
            ensure!(
                saw_economy
                    && saw_balanced
                    && profile.current() == 3
                    && generations >= 4
                    && saw_stop
                    && saw_restart,
                "profile or recording transition missing"
            );
            crate::report!(
                "lab_switch profile=1,2,3 stopped=true restarted=true generations={generations}"
            );
        }
        crate::report!(
            "viewer frames={} generations={generations} seconds={elapsed:.3} fps={:.3} direct={direct} upload={uploaded} bgra={bgra} dropped={} decoder={label} path={} e2e_samples={} e2e_p50_us={} e2e_p95_us={} e2e_p99_us={} display={} max_gap_us={max_gap}",
            hud.total_frames(),
            hud.total_frames() as f64 / elapsed.max(1e-6),
            frames.dropped(),
            renderer.path(),
            recent.len(),
            percentile(&recent, 0.50),
            percentile(&recent, 0.95),
            percentile(&recent, 0.99),
            opts.display
        );
        if opts.lab_bars {
            if let Some(rx) = &events {
                feedback(hwnd, rx, &mut proof);
            }
            crate::report!(
                "lab_ack keys={} scrolls={} drops={}",
                proof.keys,
                proof.scrolls,
                proof.drops
            );
            ensure!(
                !opts.lab_controls || (controls_sent && proof.keys == 2 && proof.scrolls == 2),
                "missing input acknowledgements"
            );
            ensure!(
                opts.lab_drop.is_none() || (drop_sent && proof.drops == 1),
                "no completed test file"
            );
            crate::report!(
                "lab_result generations={generations} probes={probes} bad_colors={bad_colors}"
            );
            ensure!(
                (if opts.lab_switch && index == 0 {
                    probes >= 4
                } else if opts.lab_fixed {
                    probes == 1
                } else {
                    probes >= 4
                }) && probes == generations
                    && bad_colors == 0,
                "missing lab generation or color mismatch"
            );
        }
        ensure!(
            opts.live_seconds.is_none() || hud.total_frames() > 0,
            "no presented video frame"
        );
        Ok(())
    }
}
