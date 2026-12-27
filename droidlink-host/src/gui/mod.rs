//! High-performance native Windows user-space GUI for droidpane.
//!
//! Decodes H.264/HEVC access units via Windows Media Foundation MFT (or
//! low-latency FFmpeg pipe fallback) and presents NV12 frames directly through
//! a Direct3D 11 flip-model swapchain (`ID3D11VideoProcessor`).
#[cfg(any(windows, test))]
mod color;
#[cfg(any(windows, test))]
mod input;
pub mod layout;
#[cfg(any(windows, test))]
mod panes;

#[cfg(windows)]
mod bench;
#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod native;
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
        renderer::{D3D11Renderer, SharedDevice},
    };
    use super::{
        input::{self, Feedback, InputQueue},
        native,
        window::{self, Window, pump_messages},
    };
    use crate::{
        adb::Adb,
        audio_link, control, data,
        mapping::ShmReader,
        recording::{Feed, Recording},
        session::Session,
        video,
        wasapi::Output,
    };
    use anyhow::{Context, Result, bail, ensure};
    use droidlink_proto::Kind;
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
        record: Option<PathBuf>,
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
                record: None,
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
  --no-abr               Keep the fixed video bitrate
  --audio                Duplicate allowed playback to one WASAPI output
  --volume 0..200        Local gain in percent (enables audio, default 100)
  --mute                 Start locally muted (enables audio)
  --record FILE.mp4      Record first display and optional original PCM
  --lab-abr              Slow down a hidden color fixture for 2 seconds
  --codec h264|hevc      Codec (default h264)
  --decoder auto|mf|ffmpeg  Decoder backend (default auto)
  --vsync                Enable DXGI VSync
  --shm NAME             Attach read-only to Local\\DroidLink-* mapping
  --demo [--seconds N]   Animated GPU test window
  --bench                Decode and present 300 test frames
  --bench-frames N       Set benchmark size (1..10000)
  --no-dxgi-zero-copy    Use system memory NV12 decoder output
  --lab-bars             Check the named private display-lab fixture only
  --lab-controls         Exercise directional keys and wheel on the codec lab
  --lab-drop PATH        Send one explicit test file to Download via WM_DROPFILES
  --hidden               Do not show or activate the window\n  --ui-self-test         Hidden D3D/Win32 rotation, hotkey and memory PNG check
  --live-seconds N       Stop a live session after 1..600 seconds

Hotkeys: Alt+F or F11 fullscreen | Alt+H home | Alt+B back | Alt+S PNG
         Alt+I statistics | Alt+O panel on/off (display 0) | Ctrl+C / Ctrl+V sync | Ctrl+Drag pinch
         Alt+M local mute | Alt+Plus / Alt+Minus volume
         Right back | Middle home | Wheel scroll | Drop files into Download";

    impl GuiOpts {
        fn parse(args: &[String]) -> Result<Option<Self>> {
            let mut o = Self::default();
            let mut i = 0usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--help" | "-h" | "help" => {
                        println!("{GUI_USAGE}");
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
                    "--abr" => o.adaptive = Some(true),
                    "--audio" => o.audio = true,
                    "--no-audio" => o.audio = false,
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
                            !path.is_empty() && o.record.is_none(),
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
                    || (!o.audio && o.record.is_none() && o.adaptive.is_none()),
                "audio, recording and ABR require live mode"
            );
            ensure!(
                !o.lab_abr
                    || (o.lab_fixed
                        && o.live_seconds.is_some_and(|n| n >= 10)
                        && o.adaptive != Some(false)),
                "lab ABR requires a fixed, timed lab of at least 10 s"
            );
            Ok(Some(o))
        }
    }

    #[derive(Clone, Default)]
    struct Media {
        feed: Option<Feed>,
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
        match Output::new(opts.volume, opts.muted) {
            Ok(player) => opts.media.speaker = Some(Arc::new(player)),
            Err(e) => eprintln!("WASAPI unavailable: {e:#}; video and recording continue"),
        }
        let player = opts.media.speaker.clone();
        let end = player.clone();
        let feed = opts.media.feed.clone();
        audio_link::Receiver::spawn(
            opts.adb.clone(),
            opts.jar.clone(),
            opts.media.status.clone(),
            move |pts, origin, pcm| {
                if let Some(speaker) = &player {
                    speaker.push(pts, origin, pcm);
                }
                if let Some(feed) = &feed {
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
        let Some(mut opts) = GuiOpts::parse(args)? else {
            return Ok(());
        };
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
        }
        let recording = opts
            .record
            .as_deref()
            .map(|path| Recording::create(path, u32::from(opts.codec == Codec::Hevc), opts.fps))
            .transpose()?;
        opts.media.feed = recording.as_ref().map(|r| r.feed.clone());
        let recording = Mutex::new(recording);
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
            let writer = if index == 0 {
                recording.lock().unwrap_or_else(|e| e.into_inner()).take()
            } else {
                local.media.feed = None;
                None
            };
            let result = run_window(&local, &gpu, &group, index, fixture.as_ref());
            group.close(index);
            if let Some(output) = writer {
                output.finish()?;
            }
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
                    (index, opts.displays.len()),
                )?;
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
                    pump_messages,
                )
            }
            Mode::Live | Mode::Shm(_) => viewer(opts, gpu, group, index),
        }
    }

    fn screenshot(renderer: &D3D11Renderer) -> Result<PathBuf> {
        use std::io::Write;
        let pixels = renderer.png()?;
        let path =
            std::env::current_dir()?.join(format!("DroidPane-{}.png", crate::session::unique()?));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        if let Err(err) = file.write_all(&pixels).and_then(|()| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(err.into());
        }
        Ok(path)
    }
    fn save_request(renderer: &D3D11Renderer) {
        if window::take_capture() {
            match screenshot(renderer) {
                Ok(path) => window::status(format!("Saved {}", path.display())),
                Err(e) => {
                    eprintln!("screenshot failed: {e:#}");
                    window::status("Screenshot failed");
                }
            }
        }
    }

    fn demo(opts: &GuiOpts, gpu: &SharedDevice, seconds: Option<f64>) -> Result<()> {
        let win = Window::create(
            "DroidPane • D3D11",
            opts.width,
            opts.height,
            opts.hidden,
            false,
            (0, 1),
        )?;
        let hwnd = win.0;
        let (w, h) = window::client(hwnd)?;
        let mut renderer = D3D11Renderer::new(gpu, hwnd, w, h, opts.vsync)?;
        let mut hud = PerfHud::new(240);
        let start = Instant::now();
        let mut last_title = start;
        let mut idx = 0u64;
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
                println!(
                    "PASS hidden-ui source={fw}x{fh} png_bytes={} render={} hotkeys=Alt+F,Alt+I,Alt+S,Alt+M,Volume",
                    bytes.len(),
                    renderer.path()
                );
                if idx == 2 {
                    break;
                }
            } else {
                save_request(&renderer);
            }
            idx += 1;
            if last_title.elapsed() >= Duration::from_millis(250) {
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
        println!(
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
        origin: Option<Instant>,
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
        times: VecDeque<(u64, Instant)>,
        frames: Mailbox,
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
            origin: Option<Instant>,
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
            if let Some(t) = origin {
                if self.times.len() == 64 {
                    self.times.pop_front();
                }
                self.times.push_back((pts, t));
            }
            let decoder = self.decoder.as_mut().context("missing decoder")?;
            for frame in decoder.push_access_unit(&bytes[off..], pts)? {
                let origin = self
                    .times
                    .iter()
                    .position(|(time, _)| *time == frame.pts_us)
                    .and_then(|i| self.times.remove(i))
                    .map(|(_, t)| t);
                submit_frame(
                    &self.frames,
                    Update::Frame(Picture {
                        frame,
                        source,
                        generation: self.generation,
                        origin,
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
                if job.join().is_err() {
                    eprintln!("GUI worker stopped unexpectedly");
                }
            }
        }
    }
    type Transfer = Arc<Mutex<Option<String>>>;

    fn interaction(
        workers: &mut Workers,
        pinned: Adb,
        opts: &GuiOpts,
        transfer: Transfer,
    ) -> mpsc::Receiver<Feedback> {
        let queue = InputQueue::default();
        let (files_tx, files_rx) = mpsc::sync_channel::<Vec<PathBuf>>(4);
        let (notice, feedback) = mpsc::sync_channel(16);
        window::connect(queue.clone(), files_tx);
        let jar = opts.jar.clone();
        let display = opts.display;
        let adb = pinned.clone();
        let events = notice.clone();
        let verify = opts.lab_controls;
        workers.spawn(move |stop| {
            let mut attempt = 0u8;
            while !stop.load(Ordering::Acquire) && !control::cancelled() {
                let res = Session::open(&adb, jar.as_deref()).and_then(|mut s| {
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
                None,
                count,
            )?;
        }
        Ok(())
    }

    fn stream(
        dec: &mut Decoder,
        adb: &Adb,
        jar: Option<&str>,
        cfg: video::Config,
        stop: &AtomicBool,
        record: Option<Feed>,
        adaptive: bool,
    ) {
        let mut tries = 0u8;
        let mut retry_delay = 0u8;
        while !stop.load(Ordering::Acquire) && !control::cancelled() {
            let res = Session::open(adb, jar).and_then(|mut session| {
                let frames = dec.frames.clone();
                video::stream_timed(
                    &mut session.io,
                    cfg,
                    session.rtt_us,
                    tries,
                    video::StreamExtras {
                        record: record.as_ref(),
                        adaptive,
                        overwrites: Some(&|| frames.dropped()),
                    },
                    |h, mode, gop, origin, total| {
                        ensure!(!stop.load(Ordering::Acquire), "session stopped");
                        let Some(g) = gop else {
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
                            origin,
                            total,
                        )?;
                        retry_delay = 0;
                        Ok(true)
                    },
                )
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
                    if !window::current_copy(hwnd, epoch) {
                        continue;
                    }
                    match native::write_clipboard(hwnd, version, &text) {
                        Ok(()) => window::status("Copied from Android"),
                        Err(_) => window::status("Clipboard busy or changed, copy skipped"),
                    }
                }
            }
        }
    }
    fn viewer(opts: &GuiOpts, gpu: &SharedDevice, group: &Group, index: usize) -> Result<()> {
        let live = matches!(opts.mode, Mode::Live);
        let pinned = live.then(|| opts.adb.pinned()).transpose()?;
        if opts.lab_bars {
            let devices = pinned.as_ref().context("lab device")?.displays()?;
            ensure!(
                devices.lines().any(|line| line.contains("DroidPaneLab-dl-")
                    && line.contains("-codec")
                    && line.contains(&format!("displayId {},", opts.display))),
                "expected a private DroidPane lab display"
            );
        }
        let win = Window::create(
            "DroidPane",
            opts.width,
            opts.height,
            opts.hidden,
            live,
            (index, opts.displays.len()),
        )?;
        let hwnd = win.0;
        let (w, h) = window::client(hwnd)?;
        let mut renderer = D3D11Renderer::new(gpu, hwnd, w, h, opts.vsync)?;
        let frames = Mailbox::new();
        let device = renderer.decoder_device(opts.zero_copy);
        let choice = opts.decoder;
        let output = frames.clone();
        // Construct and destroy the MF/COM state on a single worker.
        let make_decoder = move || Decoder {
            decoder: None,
            choice,
            device,
            source: None,
            generation: 0,
            last: None,
            times: VecDeque::new(),
            frames: output,
        };
        let mut workers = Workers::new();
        let transfer = Transfer::default();
        let events = if let Some(adb) = pinned {
            let cfg = video::Config {
                display: opts.display,
                width: opts.width,
                height: opts.height,
                fps: opts.fps,
                bps: opts.bps,
                seconds: 0,
                codec: u32::from(opts.codec == Codec::Hevc),
            };
            let events = interaction(&mut workers, adb.clone(), opts, transfer.clone());
            let jar = opts.jar.clone();
            let record = opts.media.feed.clone();
            let adaptive = opts.adaptive.unwrap_or(jar.is_none());
            workers.spawn(move |stop| {
                stream(
                    &mut make_decoder(),
                    &adb,
                    jar.as_deref(),
                    cfg,
                    &stop,
                    record,
                    adaptive,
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
        let mut recording_failed = false;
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
        let mut progress = Instant::now();
        loop {
            if index == 0
                && opts
                    .close_first
                    .is_some_and(|n| start.elapsed() >= Duration::from_secs(u64::from(n)))
            {
                window::close_lab(hwnd)?;
                println!(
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
            match frames.wait_take(Duration::from_millis(5)) {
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
                        if opts.lab_fixed {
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
                        println!(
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
                        println!(
                            "lab_png generation={generations} bytes={} in_memory=true",
                            png.len()
                        );
                        sample_at = None;
                    }
                    let t = renderer.present_frame(&p.frame)?;
                    group.presented(index);
                    if let Some(player) = &opts.media.speaker
                        && group.reference(index)
                    {
                        player.present(p.frame.pts_us);
                    }
                    let now = Instant::now();
                    if let Some(last) = last_present {
                        max_gap = max_gap.max(now.duration_since(last).as_micros());
                    }
                    last_present = Some(now);
                    if opts.displays.len() > 1 && progress.elapsed() >= Duration::from_secs(1) {
                        println!(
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
                    if let Some(origin) = p.origin {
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
                if opts.lab_bars && probes > 0 {
                    if opts.lab_controls && !controls_sent {
                        controls_sent = window::exercise_input(hwnd)?;
                    }
                    if !drop_sent && let Some(path) = &opts.lab_drop {
                        native::lab_drop(hwnd, path)?;
                        println!("lab_win32 WM_DROPFILES=1 unicode=true");
                        drop_sent = true;
                    }
                }
                save_request(&renderer);
            } else if window::take_capture() {
                window::status("Waiting for the next frame");
            }
            let failed = opts.media.feed.as_ref().is_some_and(Feed::failed);
            if failed != recording_failed || last_title.elapsed() >= Duration::from_millis(200) {
                recording_failed = failed;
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
                let title =
                    super::layout::viewer_title(&base, opts.media.feed.as_ref().map(|_| failed));
                let progress = transfer.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if let Some(text) = progress {
                    window::set_title(hwnd, &format!("{title} · {text}"), "");
                } else {
                    window::set_title(hwnd, &title, &detail);
                }
                last_title = Instant::now();
            }
        }
        frames.close();
        let elapsed = start.elapsed().as_secs_f64();
        drop(workers);
        println!(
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
            println!(
                "lab_ack keys={} scrolls={} drops={}",
                proof.keys, proof.scrolls, proof.drops
            );
            ensure!(
                !opts.lab_controls || (controls_sent && proof.keys == 2 && proof.scrolls == 2),
                "missing input acknowledgements"
            );
            ensure!(
                opts.lab_drop.is_none() || (drop_sent && proof.drops == 1),
                "no completed test file"
            );
            println!(
                "lab_result generations={generations} probes={probes} bad_colors={bad_colors}"
            );
            ensure!(
                (if opts.lab_fixed {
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
