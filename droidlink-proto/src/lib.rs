//! DroidLink wire v1. All integers use network byte order.
pub mod audio;
pub mod clipboard;
pub mod controls;
pub mod file;
pub mod gop;
pub mod touch;
pub mod transfer;
use anyhow::{Result, bail, ensure};
use std::io::{Read, Write};

pub const MAX: usize = 8 << 20;
pub const HEADER: usize = 28;
pub const KEY: u16 = 1;
pub const CONFIG: u16 = 2;
pub const MAX_CLIP: u64 = 256 << 10;
pub const BLOCK: usize = 256 << 10;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ping = 1,
    Pong,
    Ack,
    Error,
    Stream,
    Video,
    End,
    Touch,
    Push,
    Pull,
    Block,
    Digest,
    SetClip,
    GetClip,
    Stamp,
    Display,
    FilePut,
    FileGet,
    Prefix,
    Proceed,
    LiveTouch,
    Key,
    Text,
    Copy,
    ClipText,
    Rejected,
    Scroll,
    Paste,
    VideoConfig,
    CancelTouch,
    Audio,
    AudioConfig,
    Pcm,
    Bitrate,
    BitrateStatus,
    ScreenPower,
    Profile,
    ProfileStatus,
    AdaptiveAudio,
    LabAudio,
    ClipOpen,
    ClipPoll,
    ClipRead,
    ClipWrite,
    ClipUpdate,
    ClipTrial,
    RequestIdr,
    IdrStatus,
}

impl TryFrom<u8> for Kind {
    type Error = anyhow::Error;
    fn try_from(x: u8) -> Result<Self> {
        use Kind::*;
        const KINDS: [Kind; 48] = [
            Ping,
            Pong,
            Ack,
            Error,
            Stream,
            Video,
            End,
            Touch,
            Push,
            Pull,
            Block,
            Digest,
            SetClip,
            GetClip,
            Stamp,
            Display,
            FilePut,
            FileGet,
            Prefix,
            Proceed,
            LiveTouch,
            Key,
            Text,
            Copy,
            ClipText,
            Rejected,
            Scroll,
            Paste,
            VideoConfig,
            CancelTouch,
            Audio,
            AudioConfig,
            Pcm,
            Bitrate,
            BitrateStatus,
            ScreenPower,
            Profile,
            ProfileStatus,
            AdaptiveAudio,
            LabAudio,
            ClipOpen,
            ClipPoll,
            ClipRead,
            ClipWrite,
            ClipUpdate,
            ClipTrial,
            RequestIdr,
            IdrStatus,
        ];
        KINDS
            .get(usize::from(x).wrapping_sub(1))
            .copied()
            .ok_or_else(|| anyhow::anyhow!("invalid opcode {x}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub flags: u16,
    pub display: u32,
    pub seq: u32,
    pub pts_us: u64,
}
impl Header {
    pub fn new(kind: Kind, display: u32, seq: u32) -> Self {
        Self {
            kind,
            flags: 0,
            display,
            seq,
            pts_us: 0,
        }
    }
    fn check(&self, n: usize) -> Result<()> {
        use Kind::*;
        ensure!(self.display <= i32::MAX as u32, "invalid display");
        ensure!(
            self.flags & !(if self.kind == Video { KEY | CONFIG } else { 0 }) == 0,
            "invalid flags"
        );
        ensure!(
            match self.kind {
                Ping | Pong | End | Ack | SetClip | GetClip => n == 0,
                Touch => (13..=94).contains(&n) && (n - 4).is_multiple_of(9),
                Digest => n == 32,
                Block => (1..=BLOCK).contains(&n),
                Push | Pull | Error => (1..=4096).contains(&n),
                Video => (1..=MAX).contains(&n),
                Stream | Display => n == 24,
                Stamp => n == 8,
                FilePut | FileGet => (10..=4105).contains(&n),
                Prefix => n == 40,
                Proceed | LiveTouch | Copy | CancelTouch => n == 0,
                Key => n == 8,
                Scroll => n == 16,
                VideoConfig => n == 24,
                Rejected | Bitrate | BitrateStatus => n == 4,
                ScreenPower => n == 1,
                Audio | AdaptiveAudio => n == 0,
                LabAudio => n == 4,
                ClipOpen | ClipPoll | ClipRead => n == 0,
                ClipWrite | ClipUpdate => (1..=MAX_CLIP as usize).contains(&n),
                ClipTrial => n == 16,
                RequestIdr => n == 0,
                IdrStatus => n == 4,
                Profile | ProfileStatus => n == 16,
                AudioConfig => n == 16,
                Pcm => n == audio::PACKET_BYTES,
                Text | ClipText | Paste => (1..=MAX_CLIP as usize).contains(&n),
            },
            "invalid {:?} length {n}",
            self.kind
        );
        Ok(())
    }
    pub fn encode(&self, n: usize) -> Result<[u8; HEADER]> {
        self.check(n)?;
        let mut b = [0u8; HEADER];
        b[..5].copy_from_slice(b"DLNK\x01");
        b[5] = self.kind as u8;
        b[6..8].copy_from_slice(&self.flags.to_be_bytes());
        b[8..12].copy_from_slice(&self.display.to_be_bytes());
        b[12..16].copy_from_slice(&self.seq.to_be_bytes());
        b[16..24].copy_from_slice(&self.pts_us.to_be_bytes());
        b[24..].copy_from_slice(&(n as u32).to_be_bytes());
        Ok(b)
    }
    pub fn decode(b: &[u8; HEADER]) -> Result<(Self, usize)> {
        ensure!(&b[..5] == b"DLNK\x01", "wire magic/version mismatch");
        let h = Self {
            kind: Kind::try_from(b[5])?,
            flags: u16::from_be_bytes(b[6..8].try_into()?),
            display: u32::from_be_bytes(b[8..12].try_into()?),
            seq: u32::from_be_bytes(b[12..16].try_into()?),
            pts_us: u64::from_be_bytes(b[16..24].try_into()?),
        };
        let n = u32::from_be_bytes(b[24..].try_into()?) as usize;
        h.check(n)?;
        Ok((h, n))
    }
    pub fn send(&self, w: &mut impl Write, data: &[u8]) -> Result<()> {
        w.write_all(&self.encode(data.len())?)?;
        w.write_all(data)?;
        Ok(())
    }
    /// Reuse the payload buffer on the hot path.
    pub fn receive(r: &mut impl Read, data: &mut Vec<u8>) -> Result<Self> {
        let mut b = [0; HEADER];
        r.read_exact(&mut b)?;
        let (h, n) = Self::decode(&b)?;
        data.resize(n, 0);
        r.read_exact(data)?;
        if h.kind == Kind::Error {
            bail!("agent: {}", String::from_utf8_lossy(data));
        }
        Ok(h)
    }
    pub fn expect(&self, kind: Kind, display: u32, seq: u32) -> Result<()> {
        ensure!(
            (self.kind, self.display, self.seq) == (kind, display, seq),
            "unexpected frame {self:?}, expected {kind:?}/{display}/{seq}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn golden_and_bounds() -> Result<()> {
        let h = Header {
            kind: Kind::Video,
            flags: 3,
            display: 7,
            seq: 42,
            pts_us: 60,
        };
        let b = h.encode(1)?;
        assert_eq!(
            &b,
            b"DLNK\x01\x06\0\x03\0\0\0\x07\0\0\0*\0\0\0\0\0\0\0<\0\0\0\x01"
        );
        assert_eq!(Header::decode(&b)?, (h, 1));
        assert!(h.encode(MAX + 1).is_err());
        for i in [0, 4, 5, 6, 8, 24] {
            let mut bad = b;
            bad[i] = 0xff;
            assert!(Header::decode(&bad).is_err());
        }
        for n in 0..=HEADER {
            assert!(Header::receive(&mut &b[..n], &mut vec![]).is_err());
        }
        assert!(h.expect(Kind::Video, 0, 42).is_err());
        Ok(())
    }
    #[test]
    fn live_touch_opcode_round_trip_and_length_check() -> Result<()> {
        let h = Header::new(Kind::LiveTouch, 3, 0);
        let raw = h.encode(0)?;
        assert_eq!(raw[5], 21);
        assert_eq!(Header::decode(&raw)?, (h, 0));
        assert!(h.encode(1).is_err());
        assert_eq!(Kind::try_from(21)?, Kind::LiveTouch);
        for (id, kind, len) in [
            (37, Kind::Profile, 16),
            (38, Kind::ProfileStatus, 16),
            (39, Kind::AdaptiveAudio, 0),
            (40, Kind::LabAudio, 4),
            (47, Kind::RequestIdr, 0),
            (48, Kind::IdrStatus, 4),
        ] {
            assert_eq!(Kind::try_from(id)?, kind);
            let h = Header::new(kind, 0, 0);
            assert_eq!(Header::decode(&h.encode(len)?)?, (h, len));
            assert!(h.encode(len + 1).is_err());
            if len > 0 {
                assert!(h.encode(len - 1).is_err());
            }
        }
        assert!(Kind::try_from(49).is_err());
        Ok(())
    }
    #[test]
    fn fragmented_read() -> Result<()> {
        let h = Header::new(Kind::Video, 42, 0);
        let mut v = vec![];
        h.send(&mut v, b"frame")?;
        let mut data = vec![];
        for i in 0..v.len() {
            assert_eq!(
                Header::receive(&mut (&v[..i]).chain(&v[i..]), &mut data)?,
                h
            );
            assert_eq!(&data, b"frame");
        }
        Ok(())
    }
}
