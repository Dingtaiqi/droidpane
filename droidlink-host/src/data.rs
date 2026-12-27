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
    let mut socket = crate::session::SocketIo(io);
    let result = file::download(&mut socket, &mut file, remote, resume, progress);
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
