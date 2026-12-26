use anyhow::{Context, Result, ensure};
use droidlink_proto::{
    Header, Kind, MAX_CLIP,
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

pub fn push(io: &mut TcpStream, local: &str, remote: &str) -> Result<String> {
    let mut file = File::open(local)?;
    ensure!(file.metadata()?.is_file(), "expected regular file");
    let start = Instant::now();
    Header::new(Kind::Push, 0, 0).send(io, remote.as_bytes())?;
    let r = transfer::send(&mut file, io, u64::MAX)?;
    Header::receive(io, &mut vec![])?.expect(Kind::Ack, 0, 0)?;
    Ok(report("push", r, start))
}

pub fn pull(io: &mut TcpStream, remote: &str, local: &str) -> Result<String> {
    let dst = Path::new(local);
    ensure!(!dst.try_exists()?, "destination exists");
    let tmp = dst.with_file_name(format!(".{}.part", crate::session::unique()?));
    let file = File::create_new(&tmp)?;
    let start = Instant::now();
    let result = (move || -> Result<_> {
        let mut staged = file;
        Header::new(Kind::Pull, 0, 0).send(io, remote.as_bytes())?;
        let r = transfer::receive(io, &mut staged, u64::MAX)?;
        staged.sync_all()?;
        Ok(r)
    })();
    // Atomic no-clobber publication in the same directory. Never truncate dst.
    let committed = result.and_then(|r| {
        fs::hard_link(&tmp, dst)?;
        Ok(report("pull", r, start))
    });
    fs::remove_file(&tmp)?;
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
