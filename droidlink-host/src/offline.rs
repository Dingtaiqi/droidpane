//! Simulated peer, real TCP. Synthetic bytes exercise transport and reference
//! continuity. They are not a substitute for a decoder or phone benchmark.
use crate::{
    session,
    video::{self, Config},
};
use anyhow::{Result, ensure};
use droidlink_proto::{
    CONFIG, Header, KEY, Kind,
    touch::{self, Event, State, UP},
    transfer,
};
use std::{
    net::{TcpListener, TcpStream},
    thread,
    time::Instant,
};

const CSD: &[u8] = &[0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 9];
fn delta(i: u32) -> [u8; 13] {
    let mut start = [0; 13];
    start[3] = 1;
    start[4] = if i % 60 == 1 { 0x65 } else { 0x61 };
    start[5..].copy_from_slice(format!("{i:08x}").as_bytes());
    start
}
fn reply(mut io: TcpStream, cfg: Config, frames: u32) -> Result<()> {
    session::tune(&io)?;
    let mut buf = vec![];
    Header::receive(&mut io, &mut buf)?.expect(Kind::Ping, 0, 0)?;
    Header::new(Kind::Pong, 0, 0).send(&mut io, &[])?;
    let mut s = State::default();
    for seq in 0..1000 {
        let h = Header::receive(&mut io, &mut buf)?;
        h.expect(Kind::Touch, cfg.display, seq)?;
        let e = Event::decode(h, &buf)?;
        s.apply(&e)?;
        if e.action == UP {
            break;
        }
    }
    ensure!(s.idle(), "unreleased pointers");
    Header::new(Kind::Ack, cfg.display, 0).send(&mut io, &[])?;
    let mut echo = vec![];
    transfer::receive(&mut io, &mut echo, 2 << 20)?;
    transfer::send(&mut echo.as_slice(), &mut io, 2 << 20)?;
    let start = Instant::now();
    let now = || 10_000_000 + start.elapsed().as_micros() as u64;
    for i in 1..=5 {
        Header::receive(&mut io, &mut buf)?.expect(Kind::Ping, 0, i)?;
        let mut h = Header::new(Kind::Pong, 0, i);
        h.pts_us = now();
        h.send(&mut io, &[])?;
    }
    Header::receive(&mut io, &mut buf)?.expect(Kind::Stream, cfg.display, 0)?;
    ensure!(buf == cfg.encode()?, "stream config mismatch");
    let screen = [1, cfg.width, cfg.height, 0, cfg.width, cfg.height]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    Header::new(Kind::Display, cfg.display, 0).send(&mut io, &screen)?;
    let mut payload = vec![0xa5; 65536];
    for i in 0..=frames {
        let mut h = Header::new(Kind::Video, cfg.display, i);
        h.flags = if i == 0 {
            CONFIG
        } else if i % 60 == 1 {
            KEY
        } else {
            0
        };
        h.pts_us = now();
        payload[..13].copy_from_slice(&delta(i));
        let encoded = now();
        let mut stamp = Header::new(Kind::Stamp, cfg.display, i);
        stamp.pts_us = now();
        stamp.send(&mut io, &encoded.to_be_bytes())?;
        h.send(&mut io, if i == 0 { CSD } else { &payload })?;
    }
    Header::new(Kind::End, cfg.display, frames + 1).send(&mut io, &[])?;
    Ok(())
}
#[cfg(windows)]
fn external_check(name: &str, cfg: Config, seq: u32) -> Result<()> {
    use sha2::{Digest, Sha256};
    let out = std::process::Command::new(std::env::current_exe()?)
        .args(["frame-info", name])
        .output()?;
    ensure!(
        out.status.success(),
        "shared memory reader: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let info = String::from_utf8(out.stdout)?;
    let first = (seq - 1) / 60 * 60 + 1;
    let mut sha = Sha256::new();
    sha.update(CSD);
    let mut payload = vec![0xa5; 65536];
    for i in first..=seq {
        payload[..13].copy_from_slice(&delta(i));
        sha.update(&payload);
    }
    let wanted = format!(
        "display={} first={first} seq={seq} bytes={} config=12 width={} height={} codec={} rotation=0 sha256={:x}",
        cfg.display,
        12 + (seq - first + 1) * 65536,
        cfg.width,
        cfg.height,
        cfg.codec,
        sha.finalize()
    );
    ensure!(info.trim() == wanted, "shared-memory mismatch: {info}");
    Ok(())
}
#[cfg(windows)]
struct Slow(std::process::Child);
#[cfg(windows)]
impl Slow {
    fn start(name: &str) -> Result<Self> {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
        };
        let mut child = Self(
            Command::new(std::env::current_exe()?)
                .args(["hold-test-map", name])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let mut line = String::new();
        BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line)?;
        ensure!(line.trim() == "LOCKED", "reader failed to lock");
        Ok(child)
    }
}
#[cfg(windows)]
impl Drop for Slow {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}
pub fn run(frames: u32, stress: bool) -> Result<String> {
    ensure!(
        (1..=16384).contains(&frames) && (!stress || frames >= 128),
        "expected 1..16384 frames (stress >=128)"
    );
    let cfg = Config {
        display: 17,
        ..Config::default()
    };
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let mut io = TcpStream::connect(listener.local_addr()?)?;
    session::tune(&io)?;
    let peer = thread::spawn(move || reply(listener.accept()?.0, cfg, frames));
    let rtt = session::ping(&mut io)?;
    let events = touch::pinch(500, 400, 50, 200, 160)?;
    let ack = crate::data::touch(&mut io, cfg.display, &events)?;
    let body = (0..1_048_607_u32)
        .map(|i| i.wrapping_mul(123) as u8)
        .collect::<Vec<_>>();
    let mut echo = vec![];
    let start = Instant::now();
    let a = transfer::send(&mut body.as_slice(), &mut io, 2 << 20)?;
    let b = transfer::receive(&mut io, &mut echo, 2 << 20)?;
    ensure!(a == b && echo == body, "loopback transfer mismatch");
    let transfer = crate::data::report("TCP-echo", a, start);
    #[cfg(windows)]
    let mut publisher = crate::mapping::Publisher::new(cfg.display, cfg.codec)?;
    #[cfg(windows)]
    let mut slow = None;
    let stats = video::stream(&mut io, cfg, rtt, 0, |h, _mode, gop| {
        if let Some(g) = gop {
            let first = (h.seq - 1) / 60 * 60 + 1;
            ensure!(
                g.first_seq() == first
                    && g.bytes().starts_with(CSD)
                    && g.bytes().len() == 12 + (h.seq - first + 1) as usize * 65536,
                "GOP length or anchor mismatch"
            );
            let pos = g.bytes().len() - 65536;
            ensure!(g.bytes()[pos..pos + 13] == delta(h.seq), "frame bytes");
            if stress && matches!(h.seq, 2 | 56) {
                #[cfg(windows)]
                {
                    slow = Some(Slow::start(&publisher.name)?);
                }
            }
            if stress && matches!(h.seq, 10 | 68) {
                #[cfg(windows)]
                {
                    drop(slow.take());
                }
                for (idx, unit) in g.bytes()[12..].as_chunks::<65536>().0.iter().enumerate() {
                    ensure!(
                        unit[..13] == delta(first + idx as u32),
                        "lost dependent frame"
                    );
                }
            }
        }
        #[cfg(windows)]
        {
            let ok = publisher.publish(h, _mode, gop)?;
            if stress && matches!(h.seq, 10 | 68) && gop.is_some() {
                external_check(&publisher.name, cfg, h.seq)?;
            }
            Ok(ok)
        }
        #[cfg(not(windows))]
        Ok(!(stress && matches!(h.seq,2..=9|56..=67)))
    })?;
    peer.join().map_err(|_| anyhow::anyhow!("peer failed"))??;
    ensure!(
        stats.frames == frames
            && stats.dropped == if stress { 20 } else { 0 }
            && stats.bytes == 65536 * u64::from(frames) + 12,
        "frame mismatch"
    );
    #[cfg(windows)]
    external_check(&publisher.name, cfg, frames)?;
    let shm = if cfg!(windows) {
        "\nWin32 external-process full GOP + mutex + SHA-256 PASS"
    } else {
        ""
    };
    Ok(format!(
        "protocol=DLNK-v1+v2 stress={stress} {ack}\n{transfer}\n{} reconnects=0{shm}\nOFFLINE PASS",
        stats.summary("TCP-synthetic", cfg.display, rtt)
    ))
}

#[cfg(all(test, not(windows)))]
mod tests {
    #[test]
    fn tcp_e2e() {
        assert!(super::run(32, false).unwrap().contains("OFFLINE PASS"));
    }
    #[test]
    fn slow_reader() {
        assert!(super::run(128, true).unwrap().contains("shm_skipped=20"));
    }
}
