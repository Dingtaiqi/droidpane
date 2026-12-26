mod adb;
mod bridge;
mod control;
mod data;
mod interrupt;
mod ipc;
#[cfg(windows)]
mod mapping;
mod offline;
mod session;
mod telemetry;
mod video;
use anyhow::{Context, Result, bail, ensure};
use droidlink_proto::touch;
use session::Session;

const USAGE: &str = "droidlink [--serial SERIAL] [--display ID] [--jar FILE] COMMAND

Offline
  self-test [--stress] [frames]                 TCP + touch + transfer (+ Windows mapping)
  frame-info NAME                    Windows read-only frame inspector
Read-only ADB (never deploys)
  displays | doctor | adb-bench [MiB]
Agent (temporary shell JAR, no root)
  touch X Y
  swipe X Y END_X END_Y MS
  pinch CENTER_X CENTER_Y R0 R1 MS
  multi_touch MS X Y END_X END_Y [X Y END_X END_Y ...]
  push LOCAL REMOTE | pull REMOTE LOCAL    new files only
  clip-set TEXT | clip-get
  stream-bench [--seconds N] [--width PX] [--height PX]
               [--fps N] [--bitrate BPS] [--codec h264|hevc] [--retries N]
  ipc                               local Python client endpoint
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
    fn stream(&self, params: &[&str]) -> Result<String> {
        let mut c = video::Config {
            display: self.display,
            ..video::Config::default()
        };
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
                "--seconds" => c.seconds = v.parse()?,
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
        let pinned = self.adb.pinned()?;
        for attempt in 0..=retries {
            control::active()?;
            let result = Session::open(&pinned, self.jar.as_deref())
                .and_then(|mut s| video::real(&mut s.io, c, s.rtt_us));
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
    fn execute(&self, args: &[&str]) -> Result<String> {
        match args {
            [] | ["--help"] | ["help"] => Ok(USAGE.to_string()),
            ["self-test"] => offline::run(512, false),
            ["self-test", "--stress"] => offline::run(4096, true),
            ["self-test", "--stress", n] => offline::run(n.parse()?, true),
            #[cfg(windows)]
            ["hold-test-map", name] => mapping::hold(name),
            ["self-test", n] => offline::run(n.parse()?, false),
            #[cfg(windows)]
            ["frame-info", name] => mapping::inspect(name),
            ["ipc"] => ipc::run(self),
            ["displays"] => self.adb.displays(),
            ["doctor"] => self.adb.pinned()?.doctor(),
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
            ["push", local, remote] => data::push(&mut self.session()?.io, local, remote),
            ["pull", remote, local] => data::pull(&mut self.session()?.io, remote, local),
            ["clip-set", text] => data::set_clip(&mut self.session()?.io, text),
            ["clip-get"] => data::get_clip(&mut self.session()?.io),
            ["stream-bench", params @ ..] => self.stream(params),
            _ => bail!("{USAGE}"),
        }
    }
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
