mod abr;
#[path = "abr/simulation.rs"]
mod abr_sim;
mod adaptation;
mod adb;
mod audio_link;
mod bridge;
#[cfg_attr(not(windows), allow(dead_code))]
mod clipboard;
mod control;
mod data;
mod gui;
mod interrupt;
mod ipc;
#[cfg(windows)]
mod mapping;
mod mp4;
mod offline;
mod panel;
#[cfg_attr(not(windows), allow(dead_code))]
mod profile;
mod recording;
mod session;
mod telemetry;
mod video;
#[cfg(any(windows, test))]
mod wasapi;
use anyhow::{Context, Result, bail, ensure};
use droidlink_proto::{
    file::{Phase, Progress},
    touch,
};
use session::Session;

const USAGE: &str = "droidlink [--serial SERIAL] [--display ID] [--jar FILE] COMMAND

Offline
  abr-check [cycles]                offline jitter/queue/IDR simulation as CSV
  self-test [--stress] [frames]                 TCP + touch + transfer (+ Windows mapping)
  frame-info NAME                    Windows read-only frame inspector
Read-only ADB (never deploys)
  displays | doctor [--stress] | adb-bench [MiB]
Agent (temporary shell JAR, no root)
  display-lab SECONDS [--codec-bars [WxH]]    4..52 s private display (fixed 720p/1080p or rolling)
  touch X Y
  swipe X Y END_X END_Y MS
  pinch CENTER_X CENTER_Y R0 R1 MS
  multi_touch MS X Y END_X END_Y [X Y END_X END_Y ...]
  push LOCAL REMOTE | pull REMOTE LOCAL    new files only
     [--resume] [--progress] [--cancel-after BYTES]   Ctrl+C cancels
  clip-set TEXT | clip-get
  clipboard-check                   temporary marker pair with guarded restoration
  panel-check manual|disconnect|silent|interrupt    explicit display 0 test
  screenshot NAME.png [GUI options]  one native Windows screenshot
  stream [options]                   continuous until Ctrl+C
  stream-bench [--seconds N] [options]   1..600 seconds, default 5
     options: [--width PX] [--height PX] [--fps N] [--bitrate BPS]
              [--codec h264|hevc] [--retries N] [--adaptive-bitrate | --no-abr] [--turn-screen-off]
              [--record FILE.mp4 | --record-dir DIR] [--record-format mp4|fmp4] [--audio]
              [--audio-mode legacy|adaptive]
  ipc                               local Python client endpoint
  gui [options]                     native Windows D3D11 viewer/controller
Privileged opt-in
  doctor --debug-root                additional fixed read-only diagnostics via su";

#[derive(Default)]
struct Options {
    adb: adb::Adb,
    display: u32,
    jar: Option<String>,
}
impl Options {
    fn parse(mut args: &[String]) -> Result<(Self, Vec<&str>)> {
        let mut opts = Self::default();
        while let [k, v, tail @ ..] = args {
            match k.as_str() {
                "--serial" => opts.adb.serial = Some(v.clone()),
                "--display" => {
                    opts.display = v.parse()?;
                    ensure!(opts.display <= i32::MAX as u32, "invalid display");
                }
                "--jar" => opts.jar = Some(v.clone()),
                _ => break,
            }
            args = tail;
        }
        Ok((opts, args.iter().map(String::as_str).collect()))
    }
    fn session(&self) -> Result<Session> {
        Session::open(&self.adb, self.jar.as_deref())
    }
    fn gesture(&self, events: Vec<touch::Event>) -> Result<String> {
        data::touch(&mut self.session()?.io, self.display, &events)
    }
    fn stream_options(&self, params: &[&str], continuous: bool) -> Result<(video::Config, u8)> {
        let mut c = video::Config {
            display: self.display,
            ..video::Config::default()
        };
        if continuous {
            c.seconds = 0;
        }
        let mut retries = 4u8;
        ensure!(
            params.len().is_multiple_of(2),
            "missing stream option value"
        );
        for pair in params.as_chunks::<2>().0 {
            let v = pair[1];
            match pair[0] {
                "--width" => c.width = v.parse()?,
                "--height" => c.height = v.parse()?,
                "--fps" => c.fps = v.parse()?,
                "--seconds" => {
                    ensure!(!continuous, "use stream-bench for a timed capture");
                    c.seconds = v.parse()?;
                    ensure!(c.seconds > 0, "stream-bench requires 1..600 seconds");
                }
                "--bitrate" => c.bps = v.parse()?,
                "--codec" => {
                    c.codec = match v {
                        "h264" => 0,
                        "hevc" => 1,
                        _ => bail!("invalid codec"),
                    }
                }
                "--retries" => {
                    retries = v.parse()?;
                    ensure!(retries <= 10, "maximum retries is 10");
                }
                k => bail!("unknown option {k}"),
            }
        }
        c.encode()?;
        Ok((c, retries))
    }
    fn stream(&self, params: &[&str], continuous: bool) -> Result<String> {
        let mut record = None;
        let mut dir = None;
        let mut format = None;
        let mut audio = false;
        let mut audio_mode = None;
        let mut adaptive = self.jar.is_none();
        let mut blank = false;
        let mut pairs = Vec::new();
        let mut options = params;
        while !options.is_empty() {
            match options {
                ["--audio-mode", value, rest @ ..] => {
                    ensure!(audio_mode.is_none(), "choose one audio mode");
                    audio_mode = Some(value.parse::<droidlink_proto::audio::Mode>()?);
                    audio = true;
                    options = rest;
                }
                ["--audio", rest @ ..] => {
                    audio = true;
                    options = rest;
                }
                ["--turn-screen-off", rest @ ..] => {
                    ensure!(
                        self.display == 0 && self.jar.is_none(),
                        "screen-off requires display 0 and the embedded agent"
                    );
                    blank = true;
                    options = rest;
                }
                ["--no-abr", rest @ ..] => {
                    adaptive = false;
                    options = rest;
                }
                ["--abr" | "--adaptive-bitrate", rest @ ..] => {
                    adaptive = true;
                    options = rest;
                }
                ["--record-format", value, rest @ ..] => {
                    ensure!(format.is_none(), "choose one recording format");
                    format = Some(value.parse::<mp4::Format>()?);
                    options = rest;
                }
                ["--record-dir", value, rest @ ..] => {
                    ensure!(
                        record.is_none() && dir.is_none() && !value.is_empty(),
                        "choose one recording path"
                    );
                    dir = Some(std::path::Path::new(value));
                    options = rest;
                }
                ["--record", file, rest @ ..] => {
                    ensure!(
                        record.is_none() && dir.is_none() && !file.is_empty(),
                        "choose one recording path"
                    );
                    record = Some(std::path::Path::new(file));
                    options = rest;
                }
                [k, v, rest @ ..] => {
                    pairs.extend([*k, *v]);
                    options = rest;
                }
                _ => bail!("missing stream option value"),
            }
        }
        ensure!(
            !audio || record.is_some() || dir.is_some(),
            "stream --audio requires --record, use gui --audio for playback"
        );
        ensure!(
            format.is_none() || record.is_some() || dir.is_some(),
            "--record-format requires --record or --record-dir"
        );
        let (c, retries) = self.stream_options(&pairs, continuous)?;
        let pinned = self.adb.pinned()?;
        let generated = dir
            .map(|p| recording::new_path(p, self.display))
            .transpose()?;
        let recording = record
            .or(generated.as_deref())
            .map(|p| {
                recording::Recording::open(p, c.codec, c.fps, format.unwrap_or_default(), audio)
            })
            .transpose()?;
        let audio_worker = if audio {
            let feed = recording.as_ref().context("no recording")?.feed.clone();
            match audio_link::Receiver::spawn(
                session::DisplayLink::generic(pinned.clone(), self.jar.clone()),
                audio_mode.unwrap_or(if self.jar.is_some() {
                    droidlink_proto::audio::Mode::Legacy
                } else {
                    droidlink_proto::audio::Mode::Adaptive
                }),
                audio_link::Status::default(),
                move |pts, _, data| feed.audio(pts, data),
                || {},
            ) {
                Ok(worker) => Some(worker),
                Err(e) => {
                    eprintln!("audio unavailable: {e:#}; continuing with video");
                    None
                }
            }
        } else {
            None
        };
        let extras = video::StreamExtras {
            record: recording.as_ref().map(|r| &r.feed),
            adaptive,
            request_idr: self.jar.is_none(),
            overwrites: None,
            profile: None,
        };
        let result = self.run_stream(&pinned, c, retries, extras, blank);
        drop(audio_worker);
        if let Some(output) = recording {
            output.finish()?;
        }
        if continuous && control::cancelled() {
            Ok("stream stopped".to_owned())
        } else {
            result
        }
    }
    fn run_stream(
        &self,
        pinned: &adb::Adb,
        c: video::Config,
        retries: u8,
        extras: video::StreamExtras<'_>,
        blank: bool,
    ) -> Result<String> {
        for attempt in 0..=retries {
            control::active()?;
            let result = Session::open(pinned, self.jar.as_deref()).and_then(|mut s| {
                let mut lease = None;
                let outcome = video::real(&mut s.io, c, s.rtt_us, attempt, extras, || {
                    if blank && attempt == 0 {
                        match panel::Lease::begin(pinned.clone()) {
                            Ok(active) => lease = Some(active),
                            Err(e) => eprintln!("panel worker unavailable: {e:#}; video continues"),
                        }
                    }
                });
                // Stop the panel heartbeat before this video session cleans
                // up its forward. A stalled ADB command must not extend it.
                drop(lease);
                outcome
            });
            match result {
                Err(e) if attempt < retries && !control::cancelled() => {
                    let delay = control::backoff(attempt);
                    eprintln!(
                        "stream disconnected: {e:#}, reconnect={} delay_ms={}",
                        attempt + 1,
                        delay.as_millis()
                    );
                    control::wait(delay)?;
                }
                result => return result.map(|s| format!("{s} reconnects={attempt}")),
            }
        }
        unreachable!()
    }
    fn transfer(
        &self,
        args: &[&str],
        mut observer: impl FnMut(Progress) -> Result<()>,
    ) -> Result<String> {
        let [op, src, dst, options @ ..] = args else {
            bail!("expected push/pull SOURCE DESTINATION [options]");
        };
        ensure!(matches!(*op, "push" | "pull"), "not a file transfer");
        let (mut resume, mut show, mut cancel) = (false, false, None);
        let mut options = options;
        while !options.is_empty() {
            match options {
                ["--resume", rest @ ..] => {
                    resume = true;
                    options = rest;
                }
                ["--progress", rest @ ..] => {
                    show = true;
                    options = rest;
                }
                ["--cancel-after", n, rest @ ..] => {
                    cancel = Some(n.parse::<u64>()?);
                    options = rest;
                }
                _ => bail!("unsupported transfer option"),
            }
        }
        let selected = self.adb.pinned()?;
        let retries = if *op == "pull" && resume { 3 } else { 0 };
        // Retrying the same command must not reset the cancellation budget.
        // A prefix retained by an earlier command is deliberately excluded.
        let mut origin = None;
        for attempt in 0..=retries {
            let mut last = std::time::Instant::now();
            let mut progress = |p: Progress| -> Result<()> {
                control::active()?;
                if show
                    && (last.elapsed().as_millis() >= 250
                        || p.done == p.total
                        || p.done == p.resumed)
                {
                    eprintln!(
                        "progress phase={:?} bytes={} total={} resumed={}",
                        p.phase, p.done, p.total, p.resumed
                    );
                    last = std::time::Instant::now();
                }
                // Callback and IPC failures are local cancellation, never
                // evidence that the remote Android transport disconnected.
                observer(p).map_err(|e| anyhow::anyhow!("progress cancelled: {e:#}"))?;
                if p.phase == Phase::Transfer {
                    let base = *origin.get_or_insert(p.resumed);
                    if cancel.is_some_and(|n| p.done.saturating_sub(base) >= n) {
                        bail!("cancelled at {} bytes", p.done);
                    }
                }
                Ok(())
            };
            let result = Session::open(&selected, self.jar.as_deref()).and_then(|mut s| {
                // A slow file, or a long prefix verification, has no total
                // deadline. The session watcher can still interrupt the socket.
                s.io.set_read_timeout(None)?;
                s.io.set_write_timeout(None)?;
                if *op == "push" {
                    data::push(&mut s.io, src, dst, resume, &mut progress)
                } else {
                    data::pull(&mut s.io, src, dst, resume, &mut progress)
                }
            });
            match result {
                Err(e) if attempt < retries && !control::cancelled() && is_transport(&e) => {
                    let delay = control::backoff(attempt);
                    eprintln!(
                        "pull disconnected: {e:#}, reconnect={} delay_ms={}",
                        attempt + 1,
                        delay.as_millis()
                    );
                    control::wait(delay)?;
                }
                v => return v.map(|s| format!("{s} reconnects={attempt}")),
            }
        }
        unreachable!()
    }
    fn viewer(&self, params: &[&str], screenshot: Option<&str>) -> Result<String> {
        let mut owned = Vec::new();
        if let Some(serial) = &self.adb.serial {
            ensure!(!params.contains(&"--serial"), "duplicate device selection");
            owned.extend(["--serial".into(), serial.clone()]);
        }
        if self.display != 0 {
            ensure!(
                !params
                    .iter()
                    .any(|&p| matches!(p, "--display" | "--displays")),
                "duplicate display selection"
            );
            owned.extend(["--display".into(), self.display.to_string()]);
        }
        if let Some(jar) = &self.jar {
            ensure!(!params.contains(&"--jar"), "duplicate agent path");
            owned.extend(["--jar".into(), jar.clone()]);
        }
        if let Some(path) = screenshot {
            ensure!(
                !path.is_empty() && !params.contains(&"--screenshot"),
                "choose one PNG"
            );
            owned.extend(["--hidden".into(), "--screenshot".into(), path.to_owned()]);
        }
        owned.extend(params.iter().map(|s| (*s).to_owned()));
        gui::run_gui(&owned)?;
        Ok(String::new())
    }
    fn execute(&self, args: &[&str]) -> Result<String> {
        match args {
            [] | ["--help"] | ["help"] => Ok(USAGE.to_string()),
            ["abr-check"] => abr_sim::run(16),
            ["abr-check", cycles] => abr_sim::run(cycles.parse()?),
            ["self-test"] => offline::run(512, false),
            ["self-test", "--stress"] => offline::run(4096, true),
            ["self-test", "--stress", n] => offline::run(n.parse()?, true),
            #[cfg(windows)]
            ["hold-test-map", name] => mapping::hold(name),
            ["self-test", n] => offline::run(n.parse()?, false),
            #[cfg(windows)]
            ["frame-info", name] => mapping::inspect(name),
            ["ipc"] => ipc::run(self),
            ["display-lab", n] => session::display_lab(&self.adb, n.parse()?, false, None),
            ["display-lab", n, "--codec-bars"] => {
                session::display_lab(&self.adb, n.parse()?, true, None)
            }
            ["display-lab", n, "--codec-bars", size] => {
                session::display_lab(&self.adb, n.parse()?, true, Some(size))
            }
            ["gui", params @ ..] => self.viewer(params, None),
            ["screenshot", path, params @ ..] => self.viewer(params, Some(path)),
            ["panel-check", how] => {
                ensure!(
                    self.display == 0 && self.jar.is_none(),
                    "panel check requires the embedded agent and display 0"
                );
                panel::check(&self.adb, how)
            }
            ["displays"] => self.adb.displays(),
            ["doctor"] => self.adb.pinned()?.doctor(),
            ["doctor", "--stress"] => {
                let selected = self.adb.pinned()?;
                let mut lines = vec![selected.doctor()?, selected.displays()?];
                for i in 1..=3 {
                    control::active()?;
                    lines.push(format!("sample={i} {}", selected.bench(8)?));
                }
                Ok(lines.join("\n"))
            }
            ["doctor", "--debug-root"] => session::debug_root(&self.adb, self.jar.as_deref()),
            ["adb-bench"] => self.adb.bench(8),
            ["adb-bench", mib] => self.adb.bench(mib.parse()?),
            ["touch", x, y] => {
                let (x, y) = (x.parse()?, y.parse()?);
                self.gesture(touch::swipe([x, y, x, y], 48)?)
            }
            ["swipe", x, y, ex, ey, ms] => self.gesture(touch::swipe(
                [x.parse()?, y.parse()?, ex.parse()?, ey.parse()?],
                ms.parse()?,
            )?),
            ["pinch", x, y, r0, r1, ms] => self.gesture(touch::pinch(
                x.parse()?,
                y.parse()?,
                r0.parse()?,
                r1.parse()?,
                ms.parse()?,
            )?),
            ["multi_touch", ms, paths @ ..] => {
                ensure!(
                    paths.len().is_multiple_of(4) && paths.len() <= 40,
                    "expected groups of four coordinates"
                );
                let mut tracks = vec![];
                for p in paths.as_chunks::<4>().0 {
                    tracks.push([p[0].parse()?, p[1].parse()?, p[2].parse()?, p[3].parse()?]);
                }
                self.gesture(touch::multi_touch(&tracks, ms.parse()?)?)
            }
            ["push" | "pull", ..] => self.transfer(args, |_| Ok(())),
            ["clipboard-check"] => {
                ensure!(
                    self.jar.is_none() && self.display == 0,
                    "clipboard check requires the built-in agent and default display"
                );
                clipboard::trial(&self.adb)
            }
            ["clip-set", text] => data::set_clip(&mut self.session()?.io, text),
            ["clip-get"] => data::get_clip(&mut self.session()?.io),
            ["stream-bench", params @ ..] => self.stream(params, false),
            ["stream", params @ ..] => self.stream(params, true),
            _ => bail!("{USAGE}"),
        }
    }
}
fn is_transport(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        // Windows also maps ERROR_OPERATION_ABORTED from a local file to
        // ConnectionAborted. SocketIo wraps a cancelled socket operation
        // with the original error as its source. A bare 995 is ambiguous.
        if cfg!(windows) && e.raw_os_error() == Some(995) {
            return false;
        }
        matches!(
            e.kind(),
            ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
                | ErrorKind::TimedOut
                | ErrorKind::ConnectionRefused
                | ErrorKind::NotConnected
        )
    })
}
fn main() -> Result<()> {
    if let Err(e) = interrupt::install() {
        #[cfg(windows)]
        if e.raw_os_error() != Some(6) {
            return Err(e.into());
        }
        #[cfg(not(windows))]
        return Err(e.into());
    }
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (opts, cmd) = Options::parse(&args).context("global options")?;
    let result = opts.execute(&cmd)?;
    if !result.is_empty() {
        println!("{result}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_socket_cancellation_is_retryable_during_a_resumable_pull() {
        use std::io::{Error, ErrorKind};
        for code in [10004, 10058, 995] {
            let normalized = session::winsock_error(Error::from_raw_os_error(code));
            assert_eq!(normalized.kind(), ErrorKind::ConnectionAborted);
            assert_eq!(
                normalized
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(code)
            );
            assert!(is_transport(&normalized.into()));
        }
        let local = Error::from_raw_os_error(995);
        assert!(!is_transport(&local.into()));
        let refused = session::winsock_error(Error::new(ErrorKind::PermissionDenied, "denied"));
        assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
        assert!(!is_transport(&refused.into()));
        assert!(!is_transport(&anyhow::anyhow!("progress cancelled")));
        assert!(!is_transport(&anyhow::anyhow!("cancelled at 10004 bytes")));
    }

    #[test]
    fn continuous_is_explicit_and_timed_capture_stays_bounded() -> Result<()> {
        let options = Options {
            display: 17,
            ..Options::default()
        };
        let (endless, retries) =
            options.stream_options(&["--codec", "hevc", "--retries", "9"], true)?;
        assert_eq!((endless.display, endless.codec, retries), (17, 1, 9));
        assert_eq!(&endless.encode()?[16..20], &[0; 4]);
        let (timed, retries) = options.stream_options(&[], false)?;
        assert_eq!((timed.seconds, retries), (5, 4));
        assert_eq!(
            options
                .stream_options(&["--seconds", "600"], false)?
                .0
                .seconds,
            600
        );
        for bad in ["0", "601", "-1"] {
            assert!(options.stream_options(&["--seconds", bad], false).is_err());
        }
        assert!(options.stream_options(&["--seconds", "30"], true).is_err());
        assert!(options.stream_options(&["--retries", "11"], true).is_err());
        Ok(())
    }
}
