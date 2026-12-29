// SPDX-License-Identifier: MIT OR Apache-2.0
//! A single authenticated connection owns a clipboard generation space.
//! No existing clipboard bytes are returned by the initial handshake.
//! Media timestamps are not needed here, so pts_us carries the revision.
use crate::{Header, Kind, MAX_CLIP};
use anyhow::{Result, bail, ensure};
use std::io::{Read, Write};

pub fn validate(text: &str) -> Result<()> {
    ensure!(
        !text.is_empty() && text.len() <= MAX_CLIP as usize && !text.contains('\0'),
        "invalid clipboard text"
    );
    Ok(())
}

pub struct Client {
    generation: u64,
    seq: u32,
}

impl Client {
    pub fn start(io: &mut (impl Read + Write), trial: Option<&[u8; 16]>) -> Result<Self> {
        if let Some(marker) = trial {
            Header::new(Kind::ClipTrial, 0, 0).send(io, marker)?;
        } else {
            Header::new(Kind::ClipOpen, 0, 0).send(io, &[])?;
        }
        let reply = Header::receive(io, &mut Vec::new())?;
        reply.expect(Kind::Ack, 0, 0)?;
        ensure!(reply.pts_us == 1, "invalid initial clipboard generation");
        Ok(Self {
            generation: 1,
            seq: 1,
        })
    }

    pub fn poll(&mut self, io: &mut (impl Read + Write)) -> Result<Option<String>> {
        self.request(io, Kind::ClipPoll, &[])
    }

    pub fn read(&mut self, io: &mut (impl Read + Write)) -> Result<Option<String>> {
        self.request(io, Kind::ClipRead, &[])
    }

    pub fn write(&mut self, io: &mut (impl Read + Write), text: &str) -> Result<()> {
        validate(text)?;
        self.request(io, Kind::ClipWrite, text.as_bytes())?;
        Ok(())
    }

    pub fn finish(self, io: &mut (impl Read + Write)) -> Result<()> {
        Header::new(Kind::End, 0, 0).send(io, &[])?;
        let reply = Header::receive(io, &mut Vec::new())?;
        reply.expect(Kind::Ack, 0, 0)?;
        ensure!(reply.pts_us == 0, "unexpected clipboard close");
        Ok(())
    }

    fn request(
        &mut self,
        io: &mut (impl Read + Write),
        kind: Kind,
        data: &[u8],
    ) -> Result<Option<String>> {
        let mut h = Header::new(kind, 0, self.seq);
        h.pts_us = self.generation;
        h.send(io, data)?;
        let mut buf = Vec::new();
        let reply = Header::receive(io, &mut buf)?;
        reply.expect(reply.kind, 0, self.seq)?;
        ensure!(
            reply.pts_us >= self.generation && reply.pts_us <= i64::MAX as u64,
            "stale clipboard generation"
        );
        let out = match reply.kind {
            Kind::Ack => None,
            Kind::ClipUpdate if kind != Kind::ClipWrite => {
                ensure!(
                    kind == Kind::ClipRead || reply.pts_us > self.generation,
                    "replayed clipboard update"
                );
                let text = String::from_utf8(buf)
                    .map_err(|_| anyhow::anyhow!("invalid clipboard UTF-8"))?;
                validate(&text)?;
                Some(text)
            }
            Kind::Rejected => bail!("clipboard unavailable, changed or denied"),
            _ => bail!("unexpected clipboard response"),
        };
        self.generation = reply.pts_us;
        self.seq = self.seq.wrapping_add(1).max(1);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[derive(Default)]
    struct Duplex {
        tx: Vec<u8>,
        rx: Cursor<Vec<u8>>,
    }
    impl Read for Duplex {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.rx.read(b)
        }
    }
    impl Write for Duplex {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.tx.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Duplex {
        fn reply(&mut self, kind: Kind, seq: u32, revision: u64, b: &[u8]) {
            let mut h = Header::new(kind, 0, seq);
            h.pts_us = revision;
            h.send(self.rx.get_mut(), b).unwrap();
        }
    }

    #[test]
    fn bounds_use_utf8_bytes_and_preserve_whitespace() {
        let at_limit = "😀".repeat(MAX_CLIP as usize / 4);
        assert!(validate(&at_limit).is_ok());
        assert!(validate(&(at_limit + " ")).is_err());
        assert!(validate(" \t\n").is_ok());
        assert!(validate("a\0b").is_err());
        assert!(validate("").is_err());
        for (id, kind, n) in [
            (41, Kind::ClipOpen, 0),
            (42, Kind::ClipPoll, 0),
            (43, Kind::ClipRead, 0),
            (44, Kind::ClipWrite, MAX_CLIP as usize),
            (45, Kind::ClipUpdate, MAX_CLIP as usize),
            (46, Kind::ClipTrial, 16),
        ] {
            assert_eq!(Kind::try_from(id).unwrap(), kind);
            let h = Header::new(kind, 0, 0);
            assert!(h.encode(n).is_ok() && h.encode(n + 1).is_err());
            if n != 0 {
                assert!(h.encode(0).is_err());
            }
        }
    }

    #[test]
    fn writes_advance_poll_cursor_without_echoing() -> Result<()> {
        let mut io = Duplex::default();
        io.reply(Kind::Ack, 0, 1, b"");
        io.reply(Kind::Ack, 1, 2, b"");
        io.reply(Kind::Ack, 2, 2, b"");
        io.reply(Kind::ClipUpdate, 3, 3, " \r\n中😀 ".as_bytes());
        io.reply(Kind::ClipUpdate, 4, 3, " \r\n中😀 ".as_bytes());
        io.reply(Kind::Ack, 0, 0, b"");
        let mut c = Client::start(&mut io, None)?;
        c.write(&mut io, "first")?;
        assert_eq!(c.poll(&mut io)?, None);
        assert_eq!(c.poll(&mut io)?.as_deref(), Some(" \r\n中😀 "));
        assert_eq!(c.read(&mut io)?.as_deref(), Some(" \r\n中😀 "));
        c.finish(&mut io)?;
        let mut reader = io.tx.as_slice();
        for (kind, seq, revision) in [
            (Kind::ClipOpen, 0, 0),
            (Kind::ClipWrite, 1, 1),
            (Kind::ClipPoll, 2, 2),
            (Kind::ClipPoll, 3, 2),
            (Kind::ClipRead, 4, 3),
            (Kind::End, 0, 0),
        ] {
            let mut data = Vec::new();
            let h = Header::receive(&mut reader, &mut data)?;
            h.expect(kind, 0, seq)?;
            assert_eq!(h.pts_us, revision);
            if kind == Kind::ClipWrite {
                assert_eq!(data, b"first");
            }
        }
        assert!(reader.is_empty());
        Ok(())
    }

    #[test]
    fn poll_rejects_stale_sequences_replays_and_bad_text() -> Result<()> {
        for (seq, revision, text) in [
            (1, 1, &b"abc"[..]),
            (2, 2, b"a"),
            (1, 0, b"b"),
            (1, 2, b"\xc3\x28"),
            (1, 2, b"ab\0"),
            (1, u64::MAX, b"x"),
        ] {
            let mut io = Duplex::default();
            io.reply(Kind::Ack, 0, 1, b"");
            io.reply(Kind::ClipUpdate, seq, revision, text);
            let mut c = Client::start(&mut io, None)?;
            assert!(c.poll(&mut io).is_err());
        }
        Ok(())
    }
}
