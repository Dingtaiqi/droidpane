//! A session owns exactly one temporary deployment and forward.
//! Input and file writes are never replayed after a connection failure.
use crate::{adb::Adb, control};
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

const JAR: &[u8] = include_bytes!("../../target/android/droidlink-agent.jar");

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0; N];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("system RNG unavailable: {e}"))?;
    Ok(b)
}
pub fn unique() -> Result<String> {
    Ok(format!("dl-{:032x}", u128::from_be_bytes(random()?)))
}

// Some developer devices expose a UID 0 adbd. Private fixtures must still
// create their files and start their processes as the ordinary shell user.
// This is a one-process privilege drop, never an adbd or system mode change.
fn lab_drop(adb: &Adb) -> Result<bool> {
    let uid = adb.text(&["shell", "/system/bin/id", "-u"])?;
    let drop = match uid.as_str() {
        "2000" => false,
        "0" => true,
        _ => anyhow::bail!("unexpected lab transport UID"),
    };
    if drop {
        for field in ["-u", "-g", "-G"] {
            ensure!(
                adb.text(&["shell", "/system/bin/su", "2000", "/system/bin/id", field])? == "2000",
                "cannot isolate the shell identity"
            );
        }
    }
    eprintln!("lab_identity uid=2000 drop={drop}");
    Ok(drop)
}

struct Deployment {
    drop_uid: bool,
    adb: Adb,
    jar: String,
    socket: String,
    agent: Option<TcpStream>,
    forward: Option<String>,
}
impl Drop for Deployment {
    fn drop(&mut self) {
        if let Some(agent) = self.agent.take() {
            let _ = agent.shutdown(std::net::Shutdown::Both);
        }
        if let Some(ref p) = self.forward {
            let name = format!("localabstract:{}", self.socket);
            let mut removed = false;
            for _ in 0..2 {
                // Only remove this session's binding, never a recycled port.
                let entries = match self.adb.run(&["forward", "--list"], vec![], 3) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let owned = String::from_utf8_lossy(&entries).lines().any(|row| {
                    let mut fields = row.split_whitespace();
                    fields.next() == self.adb.serial.as_deref()
                        && fields.next() == Some(p.as_str())
                        && fields.next() == Some(name.as_str())
                });
                if !owned || self.adb.run(&["forward", "--remove", p], vec![], 3).is_ok() {
                    removed = true;
                    break;
                }
            }
            if !removed {
                eprintln!("cleanup pending: verify {p} {name}");
            }
        }
        for _ in 0..2 {
            let command: &[&str] = if self.drop_uid {
                &[
                    "shell",
                    "/system/bin/su",
                    "2000",
                    "/system/bin/rm",
                    "-f",
                    &self.jar,
                ]
            } else {
                &["shell", "rm", "-f", &self.jar]
            };
            if self.adb.run(command, vec![], 3).is_ok() {
                return;
            }
        }
        eprintln!("cleanup pending: verify {}", self.jar);
    }
}
impl Deployment {
    fn create(adb: Adb, external_jar: Option<&str>) -> Result<Self> {
        Self::create_as(adb, external_jar, false)
    }
    fn create_as(adb: Adb, external_jar: Option<&str>, drop_uid: bool) -> Result<Self> {
        ensure!(
            !drop_uid || external_jar.is_none(),
            "isolated lab requires the embedded agent"
        );
        control::active()?;
        let socket = unique()?;
        ensure!(adb.serial.is_some(), "deployment requires a pinned device");
        let d = Self {
            drop_uid,
            adb,
            jar: format!("/data/local/tmp/{socket}.jar"),
            socket,
            agent: None,
            forward: None,
        };
        if drop_uid {
            // Only a generated lowercase hex token and a compile-time byte
            // count are interpolated. No caller-supplied path crosses a shell.
            let path = &d.jar;
            let mut io = d.adb.service(&format!(
                "exec:/system/bin/su 2000 /system/bin/sh -c 'test $(id -u) = 2000 && \
                 umask 077 && set -C && head -c {} > {path} && chmod 400 {path} && wc -c < {path}'",
                JAR.len()
            ))?;
            io.write_all(JAR)?;
            let mut reply = String::new();
            io.take(512).read_to_string(&mut reply)?;
            ensure!(
                reply.trim() == JAR.len().to_string(),
                "private shell deployment failed"
            );
            return Ok(d);
        }
        if let Some(local) = external_jar {
            d.adb.run(&["push", local, &d.jar], vec![], 60)?;
        } else {
            d.adb.deploy(&d.jar, JAR)?;
        }
        d.adb.text(&["shell", "chmod", "400", &d.jar])?;
        Ok(d)
    }
    fn app_process(&self) -> String {
        let prefix = if self.drop_uid {
            "/system/bin/su 2000 /system/bin/env "
        } else {
            ""
        };
        format!("exec:{prefix}CLASSPATH={} app_process /", self.jar)
    }
    fn launch(mut self, lab: Option<&str>) -> Result<Session> {
        control::active()?;
        let token = random::<32>()?;
        let suffix = lab.map_or_else(String::new, |name| format!(" --lab {name}"));
        let mut agent = self.adb.service(&format!(
            "{} link.Agent {}{suffix}",
            self.app_process(),
            self.socket
        ))?;
        agent.write_all(&token)?;
        wait_ready(&mut agent, Duration::from_secs(12))?;
        self.agent = Some(agent);
        control::active()?;
        let port = self
            .adb
            .text(&[
                "forward",
                "tcp:0",
                &format!("localabstract:{}", self.socket),
            ])?
            .parse::<u16>()?;
        self.forward = Some(format!("tcp:{port}"));
        control::active()?;
        let mut io =
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))?;
        tune(&io)?;
        io.write_all(&token)?;
        let watcher = control::Watcher::new(&io, self.agent.as_ref().unwrap())?;
        control::active()?;
        let rtt_us = ping(&mut io)?;
        Ok(Session {
            _watcher: watcher,
            io,
            rtt_us,
            _deployment: self,
        })
    }
}
// Keep launch diagnostics and elapsed startup time bounded even if the
// peer sends a trickle without a newline. The watcher also uses nonblocking I/O.
fn wait_ready(agent: &mut TcpStream, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    agent.set_nonblocking(true)?;
    let mut buf = [0_u8; 8192];
    let (mut used, mut line) = (0, 0);
    loop {
        control::active()?;
        if start.elapsed() >= timeout {
            return Err(
                std::io::Error::new(ErrorKind::TimedOut, "app_process startup timeout").into(),
            );
        }
        ensure!(
            used < buf.len(),
            "app_process startup output exceeds 8192 bytes"
        );
        match agent.read(&mut buf[used..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    format!(
                        "app_process closed before READY: {}",
                        String::from_utf8_lossy(&buf[..used])
                    ),
                )
                .into());
            }
            Ok(n) => {
                for i in used..used + n {
                    if buf[i] == b'\n' {
                        if matches!(&buf[line..i], b"READY" | b"READY\r") {
                            return control::active();
                        }
                        line = i + 1;
                    }
                }
                used += n;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                control::wait(Duration::from_millis(10))?
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

pub fn tune(io: &TcpStream) -> Result<()> {
    io.set_nodelay(true)?;
    io.set_read_timeout(Some(Duration::from_secs(35)))?;
    io.set_write_timeout(Some(Duration::from_secs(35)))?;
    Ok(())
}
// A canceled Winsock operation may return WSAEINTR, WSAESHUTDOWN or
// ERROR_OPERATION_ABORTED. Only errors from the TCP side of a resumable
// transfer can be normalized here. Local files and callbacks bypass this.
#[cfg(any(windows, test))]
pub(crate) fn winsock_error(cause: std::io::Error) -> std::io::Error {
    match cause.raw_os_error() {
        Some(10004 | 10058 | 995) => std::io::Error::new(ErrorKind::ConnectionAborted, cause),
        _ => cause,
    }
}

fn socket_result<T>(result: std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(windows)]
    let result = result.map_err(winsock_error);
    result
}

pub(crate) struct SocketIo<'a>(pub &'a mut TcpStream);

impl Read for SocketIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        socket_result(self.0.read(buf))
    }
}
impl Write for SocketIo<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        socket_result(self.0.write(buf))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        socket_result(self.0.flush())
    }
}

pub fn ping(io: &mut TcpStream) -> Result<u128> {
    let t = Instant::now();
    let mut socket = SocketIo(io);
    Header::new(Kind::Ping, 0, 0).send(&mut socket, &[])?;
    Header::receive(&mut socket, &mut vec![])?.expect(Kind::Pong, 0, 0)?;
    Ok(t.elapsed().as_micros())
}

pub struct Session {
    // Close TCP before dropping the agent/forward owner.
    _watcher: control::Watcher,
    pub io: TcpStream,
    pub rtt_us: u128,
    _deployment: Deployment,
}
impl Session {
    pub fn open(adb: &Adb, jar: Option<&str>) -> Result<Session> {
        Deployment::create(adb.pinned()?, jar)?.launch(None)
    }
}
/// Pin the unique fixture name once, before opening the first transport.
/// Every subsequent app_process independently checks its own DisplayInfo
/// before constructing either an input target or a capture surface.
#[cfg(any(windows, test))]
fn lab_socket(displays: &str, id: u32) -> Result<String> {
    ensure!(id != 0, "lab display cannot be the primary screen");
    let marker = format!("displayId {id},");
    let mut found = None;
    for line in displays.lines().filter(|l| l.contains(&marker)) {
        let Some((_, tail)) = line.split_once("DroidPaneLab-dl-") else {
            continue;
        };
        let Some((token, rest)) = tail.split_once("-codec") else {
            continue;
        };
        if token.len() != 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            || (!rest.is_empty() && !rest.starts_with(['"', ',', ' ']))
        {
            continue;
        }
        ensure!(
            found.is_none_or(|prior| prior == token),
            "ambiguous private display"
        );
        found = Some(token);
    }
    let token = found.ok_or_else(|| anyhow::anyhow!("expected a private DroidPane lab display"))?;
    Ok(format!("dl-{token}"))
}

#[derive(Clone)]
pub struct DisplayLink {
    drop_uid: bool,
    pub adb: Adb,
    jar: Option<String>,
    lab: Option<String>,
}
impl DisplayLink {
    pub fn generic(adb: Adb, jar: Option<String>) -> Self {
        Self {
            drop_uid: false,
            adb,
            jar,
            lab: None,
        }
    }
    pub fn is_lab(&self) -> bool {
        self.lab.is_some()
    }
    #[cfg(windows)]
    pub fn new(adb: Adb, jar: Option<String>, display: u32, is_lab: bool) -> Result<Self> {
        let drop_uid = is_lab && lab_drop(&adb)?;
        let lab = if is_lab {
            let metadata = if drop_uid {
                adb.text(&[
                    "shell",
                    "/system/bin/su",
                    "2000",
                    "/system/bin/dumpsys",
                    "display",
                ])?
            } else {
                adb.displays()?
            };
            let rows = metadata
                .lines()
                .map(str::trim)
                .filter(|s| {
                    s.starts_with("mDisplayInfo=DisplayInfo{")
                        || s.starts_with("mBaseDisplayInfo=DisplayInfo{")
                })
                .collect::<Vec<_>>();
            let rows = if rows.is_empty() {
                metadata
            } else {
                rows.join("\n")
            };
            Some(lab_socket(&rows, display)?)
        } else {
            None
        };
        Ok(Self {
            adb,
            jar,
            lab,
            drop_uid,
        })
    }
    pub fn open(&self) -> Result<Session> {
        Deployment::create_as(self.adb.pinned()?, self.jar.as_deref(), self.drop_uid)?
            .launch(self.lab.as_deref())
    }
}

/// Explicit one-shot probe. No ordinary session can request this over the wire.
pub fn debug_root(adb: &Adb, jar: Option<&str>) -> Result<String> {
    // Resolve once before even the first baseline query. If the selected
    // device disappears, all subsequent steps fail on that same serial.
    let selected = adb.pinned()?;
    let base = selected.doctor()?;
    let d = Deployment::create(selected, jar)?;
    let class = format!("CLASSPATH={}", d.jar);
    let out = d.adb.run(
        &[
            "shell",
            "-T",
            &class,
            "app_process",
            "/",
            "link.Agent",
            "--debug-root",
        ],
        vec![],
        30,
    )?;
    let report = String::from_utf8(out)?.replace("\r\n", "\n");
    let sections = report
        .strip_prefix("uid=0\n[display]\n")
        .and_then(|s| s.split_once("\n[input]\n"));
    ensure!(
        sections.is_some_and(|(d, i)| !d.trim().is_empty() && !i.trim().is_empty()),
        "root probe did not confirm UID 0 with both display and input diagnostics"
    );
    Ok(format!(
        "[base]\n{base}\n[debug-root]\n{}",
        report.trim_end()
    ))
}

/// Run the bounded private display fixture with the bundled agent only. It
/// never opens a forwarding rule or operates on the user's default display.
pub fn display_lab(
    adb: &Adb,
    seconds: u32,
    codec_bars: bool,
    size: Option<&str>,
) -> Result<String> {
    ensure!(
        (4..=52).contains(&seconds),
        "lab duration must be 4..52 seconds"
    );
    // Whitelist the full token before interpolation in the app_process request.
    let arg = match (codec_bars, size) {
        (true, Some(s @ ("1280x720" | "720x1280" | "1920x1080" | "1080x1920"))) => {
            format!(" --codec-bars {s}")
        }
        (true, None) => " --codec-bars".into(),
        (false, None) => String::new(),
        _ => anyhow::bail!("expected a fixed 720p or 1080p private display"),
    };
    let selected = adb.pinned()?;
    let drop_uid = lab_drop(&selected)?;
    let d = Deployment::create_as(selected, None, drop_uid)?;
    let suffix = if codec_bars { "-codec" } else { "" };
    let mut proc = d.adb.service(&format!(
        "{} link.DisplayLab {} {}{arg}",
        d.app_process(),
        d.socket,
        seconds
    ))?;
    proc.set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut pending = Vec::new();
    let mut buf = [0u8; 2048];
    let mut ready = false;
    let mut ok = false;
    let deadline = Instant::now() + Duration::from_secs(65);
    loop {
        control::active()?;
        ensure!(Instant::now() < deadline, "display lab timeout");
        match proc.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                ensure!(pending.len() < 16384, "oversized fixture output");
                while let Some(i) = pending.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&pending[..i]).trim().to_owned();
                    pending.drain(..=i);
                    if line.starts_with("LAB_READY ") {
                        ensure!(
                            line.contains(&format!("name=DroidPaneLab-{}{suffix} ", d.socket)),
                            "lab ownership missing"
                        );
                        ready = true;
                    }
                    if line.starts_with("LAB_RESULT ") {
                        ok = line.contains("status=ok ");
                    }
                    if line.starts_with("LAB_") {
                        println!("{line}");
                        std::io::stdout().flush()?;
                    } else if !line.is_empty() {
                        eprintln!("lab runtime: {line}");
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(
        ready && ok,
        "private display unavailable or no verified image"
    );
    Ok("private display released".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> Result<(TcpStream, TcpStream)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let agent = TcpStream::connect(listener.local_addr()?)?;
        Ok((agent, listener.accept()?.0))
    }

    #[test]
    fn private_display_requires_one_current_full_name() -> Result<()> {
        let a = "0123456789abcdef0123456789abcdef";
        let b = "0123456789abcdef0123456789abcdee";
        let line = |id, nonce| {
            format!("DisplayInfo{{\"DroidPaneLab-dl-{nonce}-codec\", displayId {id}, ...}}")
        };
        let devices = format!("{}\n{}\n{}", line(0, b), line(9, a), line(19, b));
        assert_eq!(lab_socket(&devices, 9)?, format!("dl-{a}"));
        assert!(lab_socket(&devices, 0).is_err());
        assert!(lab_socket(&devices, 99).is_err());
        assert!(lab_socket(&line(9, "abcd"), 9).is_err());
        assert!(lab_socket(&line(9, "0123456789abcdef0123456789abcde;"), 9).is_err());
        assert!(lab_socket(&devices.replace("-codec", "-codec-extra"), 9).is_err());
        assert!(lab_socket(&format!("{devices}\n{}", line(9, b)), 9).is_err());
        Ok(())
    }

    #[test]
    fn startup_accepts_complete_marker_and_bounds_unterminated_diagnostics() -> Result<()> {
        let (mut agent, mut peer) = pair()?;
        peer.write_all(b"not READY\nRE")?;
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            peer.write_all(b"ADY\r\n")
        });
        wait_ready(&mut agent, Duration::from_secs(2))?;
        writer.join().unwrap()?;

        let (mut agent, mut peer) = pair()?;
        peer.write_all(&[b'x'; 8192])?;
        assert!(
            wait_ready(&mut agent, Duration::from_secs(2))
                .unwrap_err()
                .to_string()
                .contains("8192")
        );
        Ok(())
    }

    #[test]
    fn startup_rejects_partial_ready_and_times_out_on_silence() -> Result<()> {
        let (mut agent, mut peer) = pair()?;
        peer.write_all(b"NOT READY\nREA")?;
        peer.shutdown(std::net::Shutdown::Write)?;
        let err = wait_ready(&mut agent, Duration::from_secs(1)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::UnexpectedEof
        );

        let (mut agent, _peer) = pair()?;
        let err = wait_ready(&mut agent, Duration::from_millis(25)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::TimedOut
        );
        Ok(())
    }
}
