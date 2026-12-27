//! Requests on a persistent input stream. Independent sequence numbers start
//! at one, leaving zero for the handshake and gesture acknowledgements.
use crate::{Header, Kind, MAX_CLIP};
use anyhow::{Result, ensure};
use std::io::{Read, Write};

pub const SHIFT: u32 = 1;
pub const ALT: u32 = 2;
pub const CTRL: u32 = 0x1000;
pub const META: u32 = 0x10000;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Key {
        code: u32,
        meta: u32,
    },
    Text(String),
    Copy,
    Paste(String),
    Scroll {
        x: u32,
        y: u32,
        vertical: i32,
        horizontal: i32,
    },
    CancelTouch,
    /// Release (on) or request (off) the default display power override.
    ScreenPower {
        on: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Done,
    Clipboard(String),
    Unavailable,
    InputRejected,
}

fn text(s: &str) -> Result<&[u8]> {
    ensure!(
        !s.is_empty() && !s.contains('\0') && s.len() <= MAX_CLIP as usize,
        "invalid input text"
    );
    Ok(s.as_bytes())
}
impl Command {
    pub fn send(&self, w: &mut impl Write, display: u32, seq: u32) -> Result<()> {
        ensure!(seq != 0, "reserved input sequence");
        let write = |kind| Header::new(kind, display, seq);
        match self {
            Self::Key { code, meta } => {
                ensure!(
                    (1..=337).contains(code) && meta & !(SHIFT | ALT | CTRL | META) == 0,
                    "invalid key"
                );
                write(Kind::Key).send(w, &[code.to_be_bytes(), meta.to_be_bytes()].concat())
            }
            Self::Copy => write(Kind::Copy).send(w, &[]),
            Self::Paste(s) => write(Kind::Paste).send(w, text(s)?),
            Self::Text(s) => write(Kind::Text).send(w, text(s)?),
            Self::ScreenPower { on } => write(Kind::ScreenPower).send(w, &[u8::from(*on)]),
            Self::CancelTouch => write(Kind::CancelTouch).send(w, &[]),
            Self::Scroll {
                x,
                y,
                vertical,
                horizontal,
            } => {
                ensure!(
                    *x < 65536
                        && *y < 65536
                        && (*vertical != 0 || *horizontal != 0)
                        && vertical.unsigned_abs() <= 32768
                        && horizontal.unsigned_abs() <= 32768,
                    "invalid wheel"
                );
                write(Kind::Scroll).send(
                    w,
                    &[
                        x.to_be_bytes(),
                        y.to_be_bytes(),
                        vertical.to_be_bytes(),
                        horizontal.to_be_bytes(),
                    ]
                    .concat(),
                )
            }
        }
    }

    pub fn reply(&self, r: &mut impl Read, display: u32, seq: u32) -> Result<Reply> {
        let mut data = Vec::new();
        let h = Header::receive(r, &mut data)?;
        ensure!(seq != 0 && h.pts_us == 0, "invalid input reply");
        h.expect(h.kind, display, seq)?;
        match (self, h.kind) {
            (_, Kind::Rejected) => match u32::from_be_bytes(data.as_slice().try_into()?) {
                1 => Ok(Reply::Unavailable),
                2 => Ok(Reply::InputRejected),
                _ => anyhow::bail!("bad input rejection"),
            },
            (Self::Copy, Kind::ClipText) => {
                let s = String::from_utf8(data)?;
                text(&s)?;
                Ok(Reply::Clipboard(s))
            }
            (Self::Copy, _) => anyhow::bail!("missing clipboard reply"),
            (_, Kind::Ack) => Ok(Reply::Done),
            _ => anyhow::bail!("unexpected input reply"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headers_are_bounded_and_exhaustive() -> Result<()> {
        for (i, k, n) in [
            (22, Kind::Key, 8),
            (23, Kind::Text, 1),
            (24, Kind::Copy, 0),
            (25, Kind::ClipText, 1),
            (26, Kind::Rejected, 4),
            (27, Kind::Scroll, 16),
            (28, Kind::Paste, 1),
            (29, Kind::VideoConfig, 24),
            (30, Kind::CancelTouch, 0),
            (31, Kind::Audio, 0),
            (32, Kind::AudioConfig, 16),
            (33, Kind::Pcm, crate::audio::PACKET_BYTES),
            (34, Kind::Bitrate, 4),
            (35, Kind::BitrateStatus, 4),
            (36, Kind::ScreenPower, 1),
        ] {
            let h = Header::new(k, 17, 1);
            assert_eq!(Kind::try_from(i)?, k);
            assert_eq!(Header::decode(&h.encode(n)?)?, (h, n));
            if matches!(k, Kind::Text | Kind::ClipText | Kind::Paste) {
                assert!(h.encode(0).is_err());
                assert!(h.encode(MAX_CLIP as usize).is_ok());
                assert!(h.encode(MAX_CLIP as usize + 1).is_err());
            } else {
                assert!(h.encode(n + 1).is_err());
            }
        }
        Ok(())
    }
    #[test]
    fn command_bounds_and_reply_routing() -> Result<()> {
        for invalid in [
            Command::Key { code: 0, meta: 0 },
            Command::Key { code: 338, meta: 0 },
            Command::Key { code: 66, meta: 4 },
            Command::Text("\0".into()),
            Command::Paste(String::new()),
            Command::Scroll {
                x: 7,
                y: 8,
                vertical: 0,
                horizontal: 0,
            },
            Command::Scroll {
                x: 65536,
                y: 8,
                vertical: 1,
                horizontal: 0,
            },
            Command::Scroll {
                x: 1,
                y: 1,
                vertical: i32::MIN,
                horizontal: 0,
            },
        ] {
            assert!(invalid.send(&mut vec![], 0, 1).is_err());
        }
        let mut b = Vec::new();
        Header::new(Kind::ClipText, 17, 4).send(&mut b, "中文 🐧".as_bytes())?;
        assert_eq!(
            Command::Copy.reply(&mut b.as_slice(), 17, 4)?,
            Reply::Clipboard("中文 🐧".into())
        );
        assert!(Command::Copy.reply(&mut b.as_slice(), 17, 3).is_err());
        assert!(Command::Copy.reply(&mut b.as_slice(), 0, 4).is_err());
        assert!(
            Command::CancelTouch
                .reply(&mut b.as_slice(), 17, 4)
                .is_err()
        );
        Ok(())
    }
}
