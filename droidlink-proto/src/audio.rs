// SPDX-License-Identifier: MIT OR Apache-2.0
//! A single device-wide playback mix on its own authenticated connection.
//! The descriptor is network order. Each sample is signed LE PCM16, L then R.
//! PTS is the Android monotonic time of the first stereo frame in microseconds.
use crate::{Header, Kind};
use anyhow::{Result, ensure};
use std::io::{Read, Write};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const BITS: u32 = 16;
pub const PACKET_FRAMES: u32 = 480;
pub const PACKET_BYTES: usize = (PACKET_FRAMES * CHANNELS * BITS / 8) as usize;
pub const PACKET_US: u64 = PACKET_FRAMES as u64 * 1_000_000 / RATE as u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Legacy,
    #[default]
    Adaptive,
}
impl std::str::FromStr for Mode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "legacy" => Ok(Self::Legacy),
            "adaptive" => Ok(Self::Adaptive),
            _ => anyhow::bail!("choose --audio-mode legacy or adaptive"),
        }
    }
}
impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Adaptive => "adaptive",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Request {
    pub mode: Mode,
    pub lab: bool,
}

/// Finish clock synchronization on the same socket before calling this.
#[derive(Debug)]
pub struct Stream {
    seq: u32,
    last_pts: u64,
}

impl Stream {
    pub fn start(io: &mut (impl Read + Write)) -> Result<Self> {
        Self::start_with(
            io,
            Request {
                mode: Mode::Legacy,
                lab: false,
            },
        )
    }
    pub fn start_with(io: &mut (impl Read + Write), request: Request) -> Result<Self> {
        if request.lab {
            let flag = u32::from(request.mode == Mode::Adaptive);
            Header::new(Kind::LabAudio, 0, 0).send(io, &flag.to_be_bytes())?;
        } else {
            let kind = match request.mode {
                Mode::Legacy => Kind::Audio,
                Mode::Adaptive => Kind::AdaptiveAudio,
            };
            Header::new(kind, 0, 0).send(io, &[])?;
        }
        io.flush()?;
        let mut descriptor = vec![];
        let h = Header::receive(io, &mut descriptor)?;
        h.expect(Kind::AudioConfig, 0, 0)?;
        ensure!(
            h.pts_us == 0
                && descriptor
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32::from_be_bytes(*b))
                    .eq([RATE, CHANNELS, BITS, PACKET_FRAMES]),
            "unsupported system playback format"
        );
        Ok(Self {
            seq: 0,
            last_pts: 0,
        })
    }

    /// Caller owns and may reuse the packet buffer. Stat counters, playout
    /// buffering and recording are independent consumers above the protocol.
    pub fn read(&mut self, io: &mut impl Read, pcm: &mut Vec<u8>) -> Result<Header> {
        let h = Header::receive(io, pcm)?;
        h.expect(Kind::Pcm, 0, self.seq)?;
        ensure!(h.pts_us > self.last_pts, "non-increasing audio PTS");
        self.seq = self.seq.wrapping_add(1);
        self.last_pts = h.pts_us;
        Ok(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[derive(Default)]
    struct Socket {
        input: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }
    impl Read for Socket {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(b)
        }
    }
    impl Write for Socket {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.sent.write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn feed(format: [u32; 4]) -> Result<Socket> {
        let mut s = Socket::default();
        Header::new(Kind::AudioConfig, 0, 0).send(
            s.input.get_mut(),
            &format
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>(),
        )?;
        Ok(s)
    }
    #[test]
    fn lab_audio_is_explicit_and_cannot_fall_back_to_the_global_mix() -> Result<()> {
        for mode in [Mode::Legacy, Mode::Adaptive] {
            let mut socket = feed([RATE, CHANNELS, BITS, PACKET_FRAMES])?;
            Stream::start_with(&mut socket, Request { mode, lab: true })?;
            let mut payload = vec![];
            let h = Header::receive(&mut &socket.sent[..], &mut payload)?;
            h.expect(Kind::LabAudio, 0, 0)?;
            assert_eq!(payload, u32::from(mode == Mode::Adaptive).to_be_bytes());
            let mut regular = feed([RATE, CHANNELS, BITS, PACKET_FRAMES])?;
            Stream::start_with(&mut regular, Request { mode, lab: false })?;
            assert_eq!(
                regular.sent[5],
                if mode == Mode::Adaptive { 39 } else { 31 }
            );
            assert_eq!(mode.label().parse::<Mode>()?, mode);
        }
        assert!("auto".parse::<Mode>().is_err());
        Ok(())
    }
    #[test]
    fn fixed_format_and_monotonic_pts() -> Result<()> {
        assert_eq!((PACKET_BYTES, PACKET_US), (1920, 10_000));
        let mut s = feed([48000, 2, 16, 480])?;
        for (seq, pts) in [(0, 1000), (1, 11000), (2, 11000)] {
            let mut h = Header::new(Kind::Pcm, 0, seq);
            h.pts_us = pts;
            h.send(s.input.get_mut(), &[0x19; 1920])?;
        }
        let mut stream = Stream::start(&mut s)?;
        assert_eq!(s.sent, Header::new(Kind::Audio, 0, 0).encode(0)?);
        let mut data = vec![];
        assert_eq!(stream.read(&mut s, &mut data)?.pts_us, 1000);
        assert_eq!(data, [0x19; 1920]);
        assert_eq!(stream.read(&mut s, &mut data)?.seq, 1);
        assert!(stream.read(&mut s, &mut data).is_err());
        Ok(())
    }
    #[test]
    fn rejects_bad_format_lengths_sequence_and_errors() -> Result<()> {
        for format in [
            [44100, 2, 16, 480],
            [48000, 1, 16, 480],
            [48000, 2, 24, 480],
            [48000, 2, 16, 960],
        ] {
            assert!(Stream::start(&mut feed(format)?).is_err());
        }
        let mut s = Socket::default();
        Header::new(Kind::Error, 0, 0).send(s.input.get_mut(), b"audio access denied")?;
        assert!(
            Stream::start(&mut s)
                .unwrap_err()
                .to_string()
                .contains("denied")
        );
        for (kind, display, seq, pts) in [
            (Kind::Pcm, 1, 0, 42),
            (Kind::Pcm, 0, 1, 42),
            (Kind::Pcm, 0, 0, 0),
            (Kind::Video, 0, 0, 42),
        ] {
            let mut s = feed([48000, 2, 16, 480])?;
            let mut h = Header::new(kind, display, seq);
            h.pts_us = pts;
            h.send(s.input.get_mut(), &[0; 1920])?;
            let mut stream = Stream::start(&mut s)?;
            assert!(stream.read(&mut s, &mut vec![]).is_err());
        }
        for n in [0, 4, 1919, 1921, 3840] {
            assert!(Header::new(Kind::Pcm, 0, 0).encode(n).is_err());
        }
        Ok(())
    }
}
