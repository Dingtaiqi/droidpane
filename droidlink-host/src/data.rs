use anyhow::{Context, Result, ensure};
use droidlink_proto::{
    Header, Kind, MAX_CLIP,
    file::{self, Progress},
    touch::Event,
    transfer::{self, Receipt},
};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    net::TcpStream,
    path::Path,
    time::Instant,
};

pub fn touch(io: &mut TcpStream, display: u32, events: &[Event]) -> Result<String> {
    let duration = u64::from(events.last().context("empty gesture")?.ms) + 35000;
    io.set_read_timeout(Some(std::time::Duration::from_millis(duration)))?;
    io.set_write_timeout(Some(std::time::Duration::from_millis(duration)))?;
    let mut w = BufWriter::new(&mut *io);
    for (seq, e) in events.iter().enumerate() {
        e.send(&mut w, display, seq as u32)?;
    }
    w.flush()?;
    drop(w);
    Header::receive(io, &mut vec![])?.expect(Kind::Ack, display, 0)?;
    Ok(format!(
        "touch display={display} events={} ACK",
        events.len()
    ))
}

pub fn report(op: &str, r: Receipt, start: Instant) -> String {
    let sec = start.elapsed().as_secs_f64();
    let digest = r
        .sha256
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!(
        "{op} bytes={} seconds={sec:.6} MBps={:.3} sha256={digest}",
        r.bytes,
        r.bytes as f64 / sec / 1e6
    )
}

fn file_report(op: &str, r: Receipt, offset: u64, start: Instant) -> String {
    let elapsed = start.elapsed().as_secs_f64();
    let bytes = r.bytes - offset;
    let digest = r
        .sha256
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!(
        "{op} bytes={} resumed={offset} suffix_bytes={bytes} seconds={elapsed:.6} payload_MBps={:.3} sha256={digest}",
        r.bytes,
        bytes as f64 / elapsed / 1e6
    )
}
pub fn push(
    io: &mut TcpStream,
    local: &str,
    remote: &str,
    resume: bool,
    progress: impl FnMut(Progress) -> Result<()>,
) -> Result<String> {
    let mut src = File::open(local)?;
    let meta = src.metadata()?;
    ensure!(meta.is_file(), "expected regular file");
    let start = Instant::now();
    let (r, offset) = file::upload(io, &mut src, remote, meta.len(), resume, progress)?;
    Ok(file_report("push", r, offset, start))
}

fn open_stage(path: &Path, resume: bool) -> Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true);
    if resume {
        opts.create(true);
    } else {
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let stage = opts.open(path)?;
    ensure!(
        stage.metadata()?.is_file() && !path.is_symlink(),
        "invalid partial file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            stage.metadata()?.nlink() == 1,
            "partial file already linked"
        );
    }
    stage.try_lock().context("transfer already active")?;
    Ok(stage)
}

pub fn pull(
    io: &mut TcpStream,
    remote: &str,
    local: &str,
    resume: bool,
    progress: impl FnMut(Progress) -> Result<()>,
) -> Result<String> {
    let dst = Path::new(local);
    ensure!(!dst.try_exists()?, "destination exists");
    let name = dst
        .file_name()
        .context("missing local file name")?
        .to_string_lossy();
    let stage = if resume {
        format!(".{name}.droidlink.part")
    } else {
        format!(".{}.part", crate::session::unique()?)
    };
    let tmp = dst.with_file_name(stage);
    let mut file = open_stage(&tmp, resume)?;
    let start = Instant::now();
    let initial = file.metadata()?.len();
    let result = file::download(io, &mut file, remote, resume, progress);
    if matches!(&result,Err(e) if e.is::<file::Integrity>()) {
        file.set_len(initial)?;
    }
    let committed = result.and_then(|(r, offset)| {
        file.sync_all()?;
        ensure!(file.metadata()?.len() == r.bytes, "unexpected staging size");
        crate::control::active()?;
        fs::hard_link(&tmp, dst)?;
        Ok(file_report("pull", r, offset, start))
    });
    drop(file);
    if committed.is_ok() || !resume {
        fs::remove_file(&tmp)?;
    }
    committed
}
pub fn set_clip(io: &mut TcpStream, text: &str) -> Result<String> {
    ensure!(text.len() <= MAX_CLIP as usize, "clipboard text too long");
    Header::new(Kind::SetClip, 0, 0).send(io, &[])?;
    let r = transfer::send(&mut text.as_bytes(), io, MAX_CLIP)?;
    Header::receive(io, &mut vec![])?.expect(Kind::Ack, 0, 0)?;
    Ok(format!("clipboard {} bytes ACK", r.bytes))
}
pub fn get_clip(io: &mut TcpStream) -> Result<String> {
    Header::new(Kind::GetClip, 0, 0).send(io, &[])?;
    let mut dst = vec![];
    transfer::receive(io, &mut dst, MAX_CLIP)?;
    Ok(String::from_utf8(dst)?)
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum LiveTouchCmd {
    Down {
        x: u32,
        y: u32,
    },
    Move {
        x: u32,
        y: u32,
    },
    Up {
        x: u32,
        y: u32,
    },
    PinchDown {
        p0: (u32, u32),
        p1: (u32, u32),
    },
    PinchMove {
        p0: (u32, u32),
        p1: (u32, u32),
    },
    PinchUp {
        p0: (u32, u32),
        p1: (u32, u32),
    },
    Swipe {
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        ms: u32,
    },
}

/// Drive a persistent `Kind::LiveTouch` channel with zero sleep pacing for GUI use.
#[allow(dead_code)]
pub fn run_live_touch(
    io: &mut TcpStream,
    display: u32,
    rx: &std::sync::mpsc::Receiver<LiveTouchCmd>,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    use droidlink_proto::touch::{DOWN, MOVE, POINTER_DOWN, POINTER_UP, Point, UP};
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    io.set_read_timeout(Some(Duration::from_secs(5)))?;
    io.set_write_timeout(Some(Duration::from_secs(5)))?;
    Header::new(Kind::LiveTouch, display, 0).send(io, &[])?;
    Header::receive(io, &mut vec![])?.expect(Kind::Ack, display, 0)?;

    let mut seq = 0u32;
    let mut active = false;
    let mut last_ping = Instant::now();
    let mut scratch = Vec::new();
    let send_ev =
        |io: &mut TcpStream, seq: &mut u32, action: u8, index: u8, pts: Vec<Point>| -> Result<()> {
            let ev = Event {
                action,
                index,
                ms: 0,
                points: pts,
            };
            ev.send(io, display, *seq)?;
            *seq = seq.wrapping_add(1);
            Ok(())
        };

    while !stop.load(Ordering::Relaxed) && !crate::control::cancelled() {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(cmd) => {
                match cmd {
                    LiveTouchCmd::Down { x, y } => {
                        if !active {
                            seq = 0;
                            send_ev(io, &mut seq, DOWN, 0, vec![Point { id: 0, x, y }])?;
                            active = true;
                        }
                    }
                    LiveTouchCmd::Move { x, y } => {
                        if active {
                            send_ev(io, &mut seq, MOVE, 0, vec![Point { id: 0, x, y }])?;
                        }
                    }
                    LiveTouchCmd::Up { x, y } => {
                        if active {
                            send_ev(io, &mut seq, UP, 0, vec![Point { id: 0, x, y }])?;
                            Header::receive(io, &mut scratch)?.expect(Kind::Ack, display, 0)?;
                            active = false;
                            seq = 0;
                        }
                    }
                    LiveTouchCmd::PinchDown { p0, p1 } => {
                        if !active {
                            seq = 0;
                            let pt0 = Point {
                                id: 0,
                                x: p0.0,
                                y: p0.1,
                            };
                            let pt1 = Point {
                                id: 1,
                                x: p1.0,
                                y: p1.1,
                            };
                            send_ev(io, &mut seq, DOWN, 0, vec![pt0])?;
                            send_ev(io, &mut seq, POINTER_DOWN, 1, vec![pt0, pt1])?;
                            active = true;
                        }
                    }
                    LiveTouchCmd::PinchMove { p0, p1 } => {
                        if active {
                            let pt0 = Point {
                                id: 0,
                                x: p0.0,
                                y: p0.1,
                            };
                            let pt1 = Point {
                                id: 1,
                                x: p1.0,
                                y: p1.1,
                            };
                            send_ev(io, &mut seq, MOVE, 0, vec![pt0, pt1])?;
                        }
                    }
                    LiveTouchCmd::PinchUp { p0, p1 } => {
                        if active {
                            let pt0 = Point {
                                id: 0,
                                x: p0.0,
                                y: p0.1,
                            };
                            let pt1 = Point {
                                id: 1,
                                x: p1.0,
                                y: p1.1,
                            };
                            send_ev(io, &mut seq, POINTER_UP, 1, vec![pt0, pt1])?;
                            send_ev(io, &mut seq, UP, 0, vec![pt0])?;
                            Header::receive(io, &mut scratch)?.expect(Kind::Ack, display, 0)?;
                            active = false;
                            seq = 0;
                        }
                    }
                    LiveTouchCmd::Swipe { x0, y0, x1, y1, ms } => {
                        if !active {
                            let events = droidlink_proto::touch::swipe([x0, y0, x1, y1], ms)?;
                            seq = 0;
                            for e in events {
                                e.send(io, display, seq)?;
                                seq = seq.wrapping_add(1);
                            }
                            Header::receive(io, &mut scratch)?.expect(Kind::Ack, display, 0)?;
                            seq = 0;
                        }
                    }
                }
                io.flush()?;
            }
            Err(RecvTimeoutError::Timeout) => {
                if !active && last_ping.elapsed() >= Duration::from_secs(2) {
                    Header::new(Kind::Ping, 0, 0).send(io, &[])?;
                    io.flush()?;
                    Header::receive(io, &mut scratch)?.expect(Kind::Pong, 0, 0)?;
                    last_ping = Instant::now();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = Header::new(Kind::End, display, 0).send(io, &[]);
    let _ = io.flush();
    Ok(())
}
