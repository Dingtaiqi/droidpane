//! Simulated peer uses real TCP. Synthetic payloads exercise transport only.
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
    Header::receive(&mut io, &mut buf)?.expect(Kind::Stream, cfg.display, 0)?;
    ensure!(buf == cfg.encode()?, "stream config mismatch");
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
        h.pts_us = u64::from(i) * 16667;
        payload[..4].copy_from_slice(&i.to_be_bytes());
        h.send(&mut io, &payload)?;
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
    let mut expected = vec![0xa5; 65536];
    expected[..4].copy_from_slice(&seq.to_be_bytes());
    let wanted = format!(
        "display={} seq={seq} flags={} bytes=65536 width={} height={} codec={} pts_us={} sha256={:x}",
        cfg.display,
        if seq % 60 == 1 { KEY } else { 0 },
        cfg.width,
        cfg.height,
        cfg.codec,
        u64::from(seq) * 16667,
        Sha256::digest(&expected)
    );
    ensure!(info.trim() == wanted, "shared-memory mismatch: {info}");
    Ok(())
}
pub fn run(frames: u32) -> Result<String> {
    ensure!((1..=16384).contains(&frames), "expected 1..16384 frames");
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
    let mut publisher = crate::mapping::Publisher::new(cfg.display)?;
    let stats = video::stream(&mut io, cfg, |h, payload| {
        ensure!(
            payload.len() == 65536 && payload[..4] == h.seq.to_be_bytes() && payload[65535] == 0xa5,
            "bad video bytes"
        );
        #[cfg(windows)]
        return publisher.publish(h, [cfg.width, cfg.height, cfg.codec], payload);
        #[cfg(not(windows))]
        Ok(true)
    })?;
    peer.join().map_err(|_| anyhow::anyhow!("peer failed"))??;
    ensure!(
        stats.frames == frames
            && stats.dropped == 0
            && stats.bytes == 65536 * u64::from(frames + 1),
        "frame mismatch"
    );
    #[cfg(windows)]
    external_check(&publisher.name, cfg, frames)?;
    let shm = if cfg!(windows) {
        "\nWin32 external-process mapping + mutex + payload SHA-256 PASS"
    } else {
        ""
    };
    Ok(format!(
        "protocol=v1 {ack}\n{transfer}\n{}{shm}\nOFFLINE PASS",
        stats.summary("TCP-synthetic", cfg.display, rtt)
    ))
}

#[cfg(all(test, not(windows)))]
mod tests {
    #[test]
    fn tcp_e2e() {
        assert!(super::run(32).unwrap().contains("OFFLINE PASS"));
    }
}
