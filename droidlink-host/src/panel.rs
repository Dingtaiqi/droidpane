// SPDX-License-Identifier: MIT OR Apache-2.0
//! The viewer uses its existing live control session. A CLI stream can own a
//! short-lived control connection after its first complete frame is published.
use crate::{adb::Adb, control, session::Session};
use anyhow::{Result, ensure};
use droidlink_proto::{
    Header, Kind,
    controls::{Command, Reply},
};
use std::{
    io::{Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const HEARTBEAT: Duration = Duration::from_millis(1500);

fn toggle(io: &mut TcpStream, on: bool) -> Result<()> {
    let cmd = Command::ScreenPower { on };
    let seq = if on { 2 } else { 1 };
    cmd.send(io, 0, seq)?;
    ensure!(
        cmd.reply(io, 0, seq)? == Reply::Done,
        "display power override unavailable or denied"
    );
    Ok(())
}

fn start(device: &Adb) -> Result<Session> {
    let mut s = Session::open(device, None)?;
    let io = &mut s.io;
    io.set_read_timeout(Some(Duration::from_secs(3)))?;
    io.set_write_timeout(Some(Duration::from_secs(3)))?;
    Header::new(Kind::LiveTouch, 0, 0).send(io, &[])?;
    Header::receive(io, &mut Vec::new())?.expect(Kind::Ack, 0, 0)?;
    control::active()?;
    toggle(io, false)?;
    Ok(s)
}
fn end(session: &mut Session) -> Result<()> {
    let r = toggle(&mut session.io, true);
    let _ = Header::new(Kind::End, 0, 0).send(&mut session.io, &[]);
    r
}
fn hold(device: &Adb, signal: mpsc::Receiver<()>) -> Result<()> {
    let mut session = start(device)?;
    eprintln!("panel display=0 on=false accepted=true");
    loop {
        match signal.recv_timeout(HEARTBEAT) {
            Err(mpsc::RecvTimeoutError::Timeout) if !control::cancelled() => {
                Header::new(Kind::Ping, 0, 0).send(&mut session.io, &[])?;
                Header::receive(&mut session.io, &mut Vec::new())?.expect(Kind::Pong, 0, 0)?;
            }
            _ => {
                end(&mut session)?;
                eprintln!("panel display=0 policy=restored");
                return Ok(());
            }
        }
    }
}

pub(crate) struct Lease {
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}
impl Lease {
    pub(crate) fn begin(device: Adb) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let local = stop.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("display-power".into())
            .spawn(move || {
                control::scoped(local, || {
                    if let Err(e) = hold(&device, rx)
                        && !control::cancelled()
                    {
                        eprintln!("panel override ended: {e:#}; video continues");
                    }
                });
            })?;
        Ok(Self {
            stop,
            tx,
            worker: Some(worker),
        })
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.tx.send(());
        self.stop.store(true, Ordering::Release);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// This explicit check never captures video or synthesizes an input event.
pub(crate) fn check(device: &Adb, how: &str) -> Result<String> {
    ensure!(
        matches!(how, "manual" | "disconnect" | "silent" | "interrupt"),
        "panel-check expects manual, disconnect, silent or interrupt"
    );
    let device = device.pinned()?;
    ensure!(
        device.text(&["shell", "id", "-u"])? == "2000",
        "a standard ADB shell is required"
    );
    let mut session = start(&device)?;
    let t = Instant::now();
    println!("panel-check mode={how} off_ack=true uid=2000");
    std::io::stdout().flush()?;
    match how {
        "manual" => {
            control::wait(Duration::from_millis(950))?;
            end(&mut session)?;
        }
        "disconnect" => {
            control::wait(Duration::from_millis(950))?;
            session.io.shutdown(Shutdown::Both)?;
        }
        "silent" => {
            session.io.set_read_timeout(Some(Duration::from_secs(10)))?;
            let closed = match session.io.read(&mut [0u8]) {
                Ok(n) => n == 0,
                Err(e) => matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::NotConnected
                ),
            };
            ensure!(
                closed
                    && t.elapsed() >= Duration::from_secs(5)
                    && t.elapsed() < Duration::from_secs(10),
                "expected device-side expiry of a silent power lease"
            );
        }
        _ => {
            for _ in 0..5 {
                if control::wait(HEARTBEAT).is_err() {
                    break;
                }
                Header::new(Kind::Ping, 0, 0).send(&mut session.io, &[])?;
                Header::receive(&mut session.io, &mut Vec::new())?.expect(Kind::Pong, 0, 0)?;
            }
            ensure!(control::cancelled(), "no interrupt received");
        }
    }
    Ok(format!(
        "panel-check mode={how} closure_ms={}",
        t.elapsed().as_millis()
    ))
}
