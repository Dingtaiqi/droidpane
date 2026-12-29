//! JVM integration over streaming pipes. Run via conformance/run.sh on Linux.
//! Both endpoints use production protocol implementations. No real device.
use anyhow::{Context, Result, ensure};
use droidlink_proto::{
    BLOCK, Header, Kind,
    file::{self, Phase},
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, ChildStdout, Command, Stdio},
};

struct Peer {
    tx: ChildStdin,
    rx: ChildStdout,
    damage: bool,
}
impl Write for Peer {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.damage && b.len() == 32 {
            let mut damaged = b.to_vec();
            damaged[0] ^= 1;
            self.tx.write_all(&damaged)?;
            Ok(b.len())
        } else {
            self.tx.write(b)
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tx.flush()
    }
}
impl Read for Peer {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.rx.read(b)
    }
}
fn jvm<T>(mode: &str, handle: impl FnOnce(&mut Peer) -> Result<T>) -> Result<T> {
    let mut child = Command::new("java")
        .env("LC_ALL", "C.UTF-8")
        .args([
            "-Xmx32m",
            "-cp",
            "target/android/classes.jar:target/android/test",
            "link.Check",
            mode,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut peer = Peer {
        tx: child.stdin.take().unwrap(),
        rx: child.stdout.take().unwrap(),
        damage: false,
    };
    let result = handle(&mut peer);
    drop(peer);
    let out = child.wait_with_output()?;
    if result.is_ok() {
        ensure!(
            out.status.success(),
            "JVM failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    result
}
struct Work(PathBuf);
impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn source(n: u64) -> impl Read {
    io::repeat(0x51).take(n)
}

fn files(dir: &Path) -> Result<()> {
    // Larger than either Java heap, and never retained in a Rust Vec.
    let n = 128 * 1024 * 1024 + 173;
    let remote = dir.join("接收 file");
    let path = remote.to_str().context("UTF-8")?;
    let stage = dir.join(".接收 file.droidlink.part");
    let err = jvm("files", |io| {
        file::upload(io, &mut source(n), path, n, true, |p| {
            ensure!(p.done < 2 * BLOCK as u64, "cancel");
            Ok(())
        })
    })
    .unwrap_err();
    ensure!(
        err.to_string() == "cancel"
            && !remote.exists()
            && stage.metadata()?.len() == 2 * BLOCK as u64
    );
    let err = jvm("files", |io| {
        file::upload(io, &mut io::repeat(0x53).take(n), path, n, true, |_| Ok(()))
    })
    .unwrap_err();
    ensure!(err.to_string().contains("prefix SHA-256") && !remote.exists());
    let (receipt, offset) = jvm("files", |io| {
        file::upload(io, &mut source(n), path, n, true, |_| Ok(()))
    })?;
    ensure!(offset == 2 * BLOCK as u64 && receipt.bytes == n && !stage.exists());
    println!("PASS Rust -> JVM bytes={n} resume={offset} cancelled + bad prefix + resumed");
    let mut dst = File::create_new(dir.join("local"))?;
    let err = jvm("files", |io| {
        file::download(io, &mut dst, path, true, |p| {
            ensure!(
                p.phase != Phase::Transfer || p.done < 3 * BLOCK as u64,
                "cancel"
            );
            Ok(())
        })
    })
    .unwrap_err();
    ensure!(err.to_string() == "cancel" && dst.metadata()?.len() == 3 * BLOCK as u64);
    dst.set_len(12345)?;
    let (back, offset) = jvm("files", |io| {
        file::download(io, &mut dst, path, true, |_| Ok(()))
    })?;
    ensure!(offset == 12345 && receipt == back && dst.metadata()?.len() == n);
    println!("PASS JVM -> Rust bytes={n} unaligned_resume={offset} digest matched");
    let bad = dir.join("bad");
    let err = jvm("files", |io| {
        io.damage = true;
        file::upload(
            io,
            &mut source(17),
            bad.to_str().unwrap(),
            17,
            false,
            |_| Ok(()),
        )
    })
    .unwrap_err();
    ensure!(
        err.to_string().contains("SHA-256") && !bad.exists(),
        "bad digest accepted: {err}"
    );
    let empty = dir.join("zero");
    let (r, _) = jvm("files", |io| {
        file::upload(
            io,
            &mut source(0),
            empty.to_str().unwrap(),
            0,
            false,
            |_| Ok(()),
        )
    })?;
    ensure!(r.bytes == 0 && empty.metadata()?.len() == 0);
    println!("PASS JVM no publication on corrupt digest + empty upload");
    Ok(())
}
fn controls() -> Result<()> {
    use droidlink_proto::controls::{CTRL, Command::*, Reply, SHIFT};
    jvm("controls", |io| {
        Header::new(Kind::LiveTouch, 17, 0).send(io, &[])?;
        let mut buf = vec![];
        Header::receive(io, &mut buf)?.expect(Kind::Ack, 17, 0)?;
        for (i, (cmd, want)) in [
            (
                Key {
                    code: 66,
                    meta: CTRL | SHIFT,
                },
                Reply::Done,
            ),
            (
                Scroll {
                    x: 144,
                    y: 450,
                    vertical: -240,
                    horizontal: 60,
                },
                Reply::Done,
            ),
            (Text("中文 😀".into()), Reply::Done),
            (Copy, Reply::Clipboard("选区 🐧".into())),
            (Copy, Reply::Unavailable),
            (Paste("粘贴\n中😀".into()), Reply::Done),
            (Key { code: 67, meta: 0 }, Reply::InputRejected),
            (CancelTouch, Reply::Done),
        ]
        .into_iter()
        .enumerate()
        {
            let seq = i as u32 + 1;
            cmd.send(io, 17, seq)?;
            ensure!(cmd.reply(io, 17, seq)? == want, "wrong reply at {seq}");
        }
        Header::receive(io, &mut buf)?.expect(Kind::VideoConfig, 17, 0)?;
        ensure!(
            buf == [1u32, 3200, 1440, 1, 1280, 576]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>()
        );
        Ok(())
    })?;
    println!(
        "PASS opcodes 21..30 control results, Unicode, denial, scroll, gesture cancel and VIDEO_CONFIG"
    );
    Ok(())
}
fn media() -> Result<()> {
    use droidlink_proto::{
        audio,
        controls::{Command, Reply},
    };
    jvm("media", |io| {
        let mut stream = audio::Stream::start(io)?;
        let mut data = vec![];
        let expected = (0..960)
            .flat_map(|i| ((-32768 + i * 61) as i16).to_le_bytes())
            .collect::<Vec<_>>();
        for pts in [1_000_000, 1_010_000, 1_020_000, 1_130_000] {
            let h = stream.read(io, &mut data)?;
            ensure!(
                h.pts_us == pts && data == expected,
                "PCM or timestamp mismatch"
            );
        }
        Header::new(Kind::Bitrate, 17, 1).send(io, &2_000_000u32.to_be_bytes())?;
        Header::receive(io, &mut data)?.expect(Kind::BitrateStatus, 17, 1)?;
        ensure!(data == 2_000_000u32.to_be_bytes());
        let off = Command::ScreenPower { on: false };
        off.send(io, 17, 1)?;
        ensure!(off.reply(io, 17, 1)? == Reply::InputRejected);
        Ok(())
    })?;
    println!(
        "PASS opcodes 31..36 stereo PCM, source PTS fallback, bitrate and lab power rejection"
    );
    Ok(())
}
fn clipboard() -> Result<()> {
    jvm("clipboard", |io| {
        let mut c = droidlink_proto::clipboard::Client::start(io, None)?;
        ensure!(c.poll(io)?.is_none());
        let text = "😀".repeat(droidlink_proto::MAX_CLIP as usize / 4);
        c.write(io, &text)?;
        c.write(io, &text)?;
        ensure!(c.poll(io)?.is_none());
        let remote = "local\n设备 😀 ";
        ensure!(c.poll(io)?.as_deref() == Some(remote));
        ensure!(c.poll(io)?.is_none());
        ensure!(c.read(io)?.as_deref() == Some(remote));
        c.finish(io)
    })?;
    println!(
        "PASS Rust/JVM clipboard: maximum UTF-8, two-way generations, no initial export or echoes"
    );
    Ok(())
}
fn protocol() -> Result<()> {
    jvm("wire", |io| {
        for (kind, n) in [
            (Kind::Ping, 0),
            (Kind::Ack, 0),
            (Kind::End, 0),
            (Kind::GetClip, 0),
            (Kind::SetClip, 0),
            (Kind::Stream, 24),
            (Kind::Touch, 13),
            (Kind::Push, 1),
            (Kind::Pull, 4096),
            (Kind::FileGet, 10),
            (Kind::FilePut, 4105),
            (Kind::Proceed, 0),
            (Kind::Block, BLOCK),
            (Kind::Digest, 32),
            (Kind::Profile, 16),
            (Kind::AdaptiveAudio, 0),
            (Kind::LabAudio, 4),
        ] {
            let h = Header::new(kind, 7, 99);
            h.send(io, &vec![0x33; n])?;
            Header::receive(io, &mut vec![])?.expect(Kind::Ack, 7, 99)?;
        }
        let mut b = vec![];
        for (kind, n) in [
            (Kind::Pong, 0),
            (Kind::Display, 24),
            (Kind::Stamp, 8),
            (Kind::Video, 17),
            (Kind::Prefix, 40),
            (Kind::ProfileStatus, 16),
        ] {
            Header::receive(io, &mut b)?.expect(kind, 7, 99)?;
            ensure!(b.len() == n);
        }
        let err = Header::receive(io, &mut b).unwrap_err();
        ensure!(err.to_string().contains("diagnostic"));
        Ok(())
    })?;
    for mutator in 0..4 {
        let mut bytes = Header::new(Kind::Stream, 0, 0).encode(24)?.to_vec();
        match mutator {
            0 => bytes[0] = 0,
            1 => bytes[5] = 255,
            2 => bytes[24] = 255,
            _ => bytes.truncate(27),
        }
        jvm("reject", |peer| {
            peer.write_all(&bytes)?;
            Ok(())
        })?;
    }
    for (kind, n) in [
        (Kind::RequestIdr, 0),
        (Kind::Profile, 16),
        (Kind::AdaptiveAudio, 0),
        (Kind::LabAudio, 4),
    ] {
        let mut raw = Header::new(kind, 7, 1).encode(n)?;
        raw[27] = (n + 1) as u8;
        jvm("reject", |peer| {
            peer.write_all(&raw)?;
            peer.write_all(&vec![0; n + 1])?;
            Ok(())
        })?;
    }
    println!(
        "PASS 24 opcodes including profiles and isolated audio + wrong magic/type/length + truncated JVM frame"
    );
    Ok(())
}
fn main() -> Result<()> {
    let path = fs::canonicalize("target")?.join(format!("interop-{}", std::process::id()));
    fs::create_dir(&path)?;
    let dir = Work(path);
    protocol()?;
    clipboard()?;
    jvm("sync", |io| {
        for (seq, want) in [(1, 1u32), (2, 0u32)] {
            Header::new(Kind::RequestIdr, 17, seq).send(io, &[])?;
            let mut data = Vec::new();
            let ack = Header::receive(io, &mut data)?;
            ack.expect(Kind::IdrStatus, 17, seq)?;
            ensure!(ack.pts_us != 0 && data == want.to_be_bytes());
        }
        Ok(())
    })?;
    println!("PASS Rust/JVM REQUEST_IDR/IDR_STATUS submission and refusal");
    controls()?;
    media()?;
    files(&dir.0)
}
