//! Resumable file streams. A fresh connection re-hashes the retained prefix
//! on both sides. A callback error aborts the operation before commit.
use crate::{BLOCK, Header, Kind, transfer::Receipt};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};

#[derive(Debug)]
pub struct Integrity;
impl std::fmt::Display for Integrity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "file SHA-256 mismatch")
    }
}
impl std::error::Error for Integrity {}
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Phase {
    Verify,
    Transfer,
}
#[derive(Debug, Copy, Clone)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub resumed: u64,
}

fn request(io: &mut impl Write, kind: Kind, path: &str, value: u64, resume: bool) -> Result<()> {
    ensure!(
        value <= i64::MAX as u64 && path.starts_with('/') && !path.contains('\0'),
        "invalid file request"
    );
    let mut buf = vec![u8::from(resume)];
    buf.extend(value.to_be_bytes());
    buf.extend(path.as_bytes());
    Header::new(kind, 0, 0).send(io, &buf)?;
    io.flush()?;
    Ok(())
}
fn reply(io: &mut impl Read) -> Result<(u64, [u8; 32])> {
    let mut payload = vec![];
    Header::receive(io, &mut payload)?.expect(Kind::Prefix, 0, 0)?;
    let length = u64::from_be_bytes(payload[..8].try_into()?);
    ensure!(length <= i64::MAX as u64, "invalid file size");
    Ok((length, payload[8..].try_into()?))
}
fn prefix(
    src: &mut impl Read,
    offset: u64,
    progress: &mut impl FnMut(Progress) -> Result<()>,
) -> Result<Sha256> {
    let mut hash = Sha256::new();
    let mut block = vec![0; BLOCK];
    let mut done = 0;
    while done < offset {
        let n = (offset - done).min(BLOCK as u64) as usize;
        src.read_exact(&mut block[..n])
            .context("short resume prefix")?;
        hash.update(&block[..n]);
        done += n as u64;
        progress(Progress {
            phase: Phase::Verify,
            done,
            total: offset,
            resumed: offset,
        })?;
    }
    Ok(hash)
}
fn verified(io: &mut impl Write, hash: &Sha256, remote: [u8; 32]) -> Result<()> {
    let local: [u8; 32] = hash.clone().finalize().into();
    ensure!(local == remote, "resume prefix SHA-256 mismatch");
    Header::new(Kind::Proceed, 0, 0).send(io, &[])?;
    io.flush()?;
    Ok(())
}
pub fn upload(
    io: &mut (impl Read + Write),
    src: &mut impl Read,
    path: &str,
    total: u64,
    resume: bool,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<(Receipt, u64)> {
    request(io, Kind::FilePut, path, total, resume)?;
    let (offset, remote) = reply(io)?;
    ensure!(
        offset <= total && (resume || offset == 0),
        "invalid resume offset"
    );
    let mut hash = prefix(src, offset, &mut progress)?;
    let mut current = Progress {
        phase: Phase::Transfer,
        done: offset,
        total,
        resumed: offset,
    };
    progress(current)?;
    verified(io, &hash, remote)?;
    let mut block = vec![0; BLOCK];
    let mut seq = 0u32;
    while current.done < total {
        let n = (total - current.done).min(BLOCK as u64) as usize;
        src.read_exact(&mut block[..n]).context("source shrank")?;
        hash.update(&block[..n]);
        Header::new(Kind::Block, 0, seq).send(io, &block[..n])?;
        seq = seq.checked_add(1).context("file sequence exhausted")?;
        current.done += n as u64;
        progress(current)?;
    }
    ensure!(src.read(&mut [0])? == 0, "source grew");
    let sha256: [u8; 32] = hash.finalize().into();
    Header::new(Kind::Digest, 0, seq).send(io, &sha256)?;
    io.flush()?;
    Header::receive(io, &mut block)?.expect(Kind::Ack, 0, 0)?;
    Ok((
        Receipt {
            bytes: total,
            sha256,
        },
        offset,
    ))
}

/// Only pass a private staging file. Publish it after this returns success.
pub fn download(
    io: &mut (impl Read + Write),
    dst: &mut (impl Read + Write + Seek),
    path: &str,
    resume: bool,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<(Receipt, u64)> {
    let offset = dst.seek(std::io::SeekFrom::End(0))?;
    ensure!(resume || offset == 0, "unexpected partial file");
    dst.rewind()?;
    request(io, Kind::FileGet, path, offset, resume)?;
    let mut hash = prefix(dst, offset, &mut progress)?;
    let (total, remote) = reply(io)?;
    ensure!(offset <= total, "partial file exceeds source length");
    let mut current = Progress {
        phase: Phase::Transfer,
        done: offset,
        total,
        resumed: offset,
    };
    progress(current)?;
    verified(io, &hash, remote)?;
    let mut data = Vec::new();
    for seq in 0..=u32::MAX {
        let h = Header::receive(io, &mut data)?;
        if h.kind == Kind::Digest {
            h.expect(Kind::Digest, 0, seq)?;
            ensure!(current.done == total, "file ended before declared size");
            let sha256: [u8; 32] = hash.finalize().into();
            ensure!(sha256.as_slice() == data, Integrity);
            dst.flush()?;
            return Ok((
                Receipt {
                    bytes: total,
                    sha256,
                },
                offset,
            ));
        }
        h.expect(Kind::Block, 0, seq)?;
        ensure!(
            data.len() as u64 <= total - current.done,
            "declared file size exceeded"
        );
        dst.write_all(&data)?;
        hash.update(&data);
        current.done += data.len() as u64;
        progress(current)?;
    }
    bail!("file sequence exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[derive(Default)]
    struct Script {
        input: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }
    impl Read for Script {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(b)
        }
    }
    impl Write for Script {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.sent.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn script(total: u64, prefix: &[u8]) -> Result<Script> {
        let mut b = total.to_be_bytes().to_vec();
        b.extend(Sha256::digest(prefix));
        let mut s = Script::default();
        Header::new(Kind::Prefix, 0, 0).send(s.input.get_mut(), &b)?;
        Ok(s)
    }
    #[test]
    fn resume_mismatch_no_suffix_written() -> Result<()> {
        let mut io = script(8, b"bad")?;
        let mut dst = Cursor::new(b"old".to_vec());
        let err = download(&mut io, &mut dst, "/file", true, |_| Ok(())).unwrap_err();
        assert!(err.to_string().contains("prefix SHA-256"));
        assert_eq!(dst.get_ref(), b"old");
        assert_eq!(io.sent.len(), 28 + 9 + 5);
        Ok(())
    }
    #[test]
    fn cancel_and_resume_validates_entire_file() -> Result<()> {
        let data = vec![77; BLOCK * 2 + 5];
        let n = data.len() as u64;
        let mut io = script(n, &[])?;
        crate::transfer::send(&mut &data[..], io.input.get_mut(), n)?;
        let mut dst = Cursor::new(vec![]);
        let err = download(&mut io, &mut dst, "/file", true, |p| {
            ensure!(p.done < BLOCK as u64, "cancelled");
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert_eq!(dst.get_ref().len(), BLOCK);
        let mut io = script(n, &data[..BLOCK])?;
        let wire = io.input.get_mut();
        Header::new(Kind::Block, 0, 0).send(wire, &data[BLOCK..2 * BLOCK])?;
        Header::new(Kind::Block, 0, 1).send(wire, &data[2 * BLOCK..])?;
        Header::new(Kind::Digest, 0, 2).send(wire, &Sha256::digest(&data))?;
        let (r, resumed) = download(&mut io, &mut dst, "/file", true, |_| Ok(()))?;
        assert_eq!(resumed, BLOCK as u64);
        assert_eq!(r.bytes, n);
        assert_eq!(dst.into_inner(), data);
        Ok(())
    }
    #[test]
    fn short_source_and_bad_offsets_are_rejected() -> Result<()> {
        for (offset, resume) in [(1, false), (6, true), (0, false)] {
            let mut io = script(offset, &[])?;
            let err = upload(&mut io, &mut &b"tiny"[..], "/u", 5, resume, |_| Ok(())).unwrap_err();
            assert!(
                err.to_string()
                    .contains(if offset == 0 { "shrank" } else { "offset" })
            );
        }
        Ok(())
    }
}
