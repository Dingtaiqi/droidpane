// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per-display live profiles. The UI only updates the desired level. The
//! video owner serializes writes with ABR and validates acknowledgements.
use crate::video::{Config, Geometry};
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind};
use std::{
    io::Write,
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant},
};

pub struct Profile {
    desired: AtomicU8,
    applied: AtomicU8,
    rejected: AtomicU8,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            desired: AtomicU8::new(3),
            applied: AtomicU8::new(3),
            rejected: AtomicU8::new(0),
        }
    }
}
impl Profile {
    #[cfg(any(windows, test))]
    pub fn request(&self, level: u8) {
        if (1..=3).contains(&level) {
            self.rejected.store(0, Ordering::Release);
            self.desired.store(level, Ordering::Release);
        }
    }
    pub fn current(&self) -> u8 {
        self.applied.load(Ordering::Acquire)
    }
    #[cfg(any(windows, test))]
    pub fn rejected(&self) -> u8 {
        self.rejected.load(Ordering::Acquire)
    }
}

fn scaled(base: Config, level: u8) -> Config {
    let (quarters, limit, thirds) = match level {
        1 => (2, 30, 1),
        2 => (3, 45, 2),
        _ => return base,
    };
    let even = |n: u32| (n * quarters / 4).max(64) & !1;
    Config {
        width: even(base.width),
        height: even(base.height),
        fps: base.fps.min(limit),
        bps: (base.bps * thirds / 3).max(64_000),
        ..base
    }
}

/// Mirror the encoder's orientation, downscale and alignment rules. An
/// acknowledgement changes bounds only; the source identity stays pinned.
pub fn resize(g: &mut Geometry, c: Config) {
    let (mut w, mut h) = (c.width, c.height);
    if (g.native_width > g.native_height) != (w > h) {
        std::mem::swap(&mut w, &mut h);
    }
    let scale = 1f64
        .min(w as f64 / g.native_width as f64)
        .min(h as f64 / g.native_height as f64);
    let even = |n: u32| ((n as f64 * scale) as u32 & !1).max(64);
    g.width = even(g.native_width);
    g.height = even(g.native_height);
}

pub struct Updates<'a> {
    profile: Option<&'a Profile>,
    base: Config,
    seq: u32,
    pending: Option<(u8, Config, Instant)>,
}
impl<'a> Updates<'a> {
    pub fn new(profile: Option<&'a Profile>, base: Config) -> Self {
        if let Some(p) = profile {
            // STREAM always starts at the original caps. Reapply a user's
            // selection on a new transport, with fresh sequence numbers.
            p.applied.store(3, Ordering::Release);
        }
        Self {
            profile,
            base,
            seq: 0,
            pending: None,
        }
    }
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn send(&mut self, io: &mut impl Write) -> Result<()> {
        let Some(p) = self.profile else {
            return Ok(());
        };
        if let Some((_, _, at)) = self.pending {
            ensure!(
                at.elapsed() < Duration::from_secs(5),
                "profile acknowledgement timeout"
            );
            return Ok(());
        }
        let level = p.desired.load(Ordering::Acquire);
        if p.current() == level {
            return Ok(());
        }
        let c = scaled(self.base, level);
        self.seq = self.seq.wrapping_add(1).max(1);
        Header::new(Kind::Profile, c.display, self.seq).send(io, &c.encode()?[..16])?;
        self.pending = Some((level, c, Instant::now()));
        eprintln!(
            "profile_request display={} seq={} level={level} width={} height={} fps={} bps={}",
            c.display, self.seq, c.width, c.height, c.fps, c.bps
        );
        Ok(())
    }
    pub fn status(&mut self, h: Header, data: &[u8]) -> Result<Option<Config>> {
        h.expect(Kind::ProfileStatus, self.base.display, self.seq)?;
        let (Some(p), Some((level, c, at))) = (self.profile, self.pending) else {
            anyhow::bail!("unsolicited profile acknowledgement");
        };
        ensure!(h.pts_us != 0, "missing profile clock");
        let accepted = data == &c.encode()?[..16];
        ensure!(
            accepted || data == [0; 16],
            "mismatched profile acknowledgement"
        );
        self.pending = None;
        if accepted {
            p.applied.store(level, Ordering::Release);
            p.rejected.store(0, Ordering::Release);
        } else if p
            .desired
            .compare_exchange(level, p.current(), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            p.rejected.store(level, Ordering::Release);
        }
        eprintln!(
            "profile_ack display={} seq={} level={level} accepted={accepted} apply_rtt_us={}",
            c.display,
            self.seq,
            at.elapsed().as_micros()
        );
        Ok(accepted.then_some(c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_seq_receipt_and_reconnect_prevent_stale_or_partial_commits() -> Result<()> {
        let p = Profile::default();
        let base = Config {
            display: 14,
            width: 1920,
            height: 1080,
            fps: 60,
            bps: 9_000_000,
            ..Default::default()
        };
        let mut u = Updates::new(Some(&p), base);
        let mut wire = vec![];
        p.request(4);
        u.send(&mut wire)?;
        assert!(wire.is_empty());
        p.request(1);
        u.send(&mut wire)?;
        p.request(2);
        u.send(&mut wire)?;
        assert_eq!(wire.len(), 44);
        let mut body = vec![];
        Header::receive(&mut &wire[..], &mut body)?.expect(Kind::Profile, 14, 1)?;
        let expected: Vec<u8> = [960u32, 540, 30, 3_000_000]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        assert_eq!(body, expected);
        let mut ack = Header::new(Kind::ProfileStatus, 14, 1);
        assert!(u.status(ack, &body).is_err());
        ack.pts_us = 12;
        assert!(u.status(Header { display: 13, ..ack }, &body).is_err());
        assert!(u.status(Header { seq: 2, ..ack }, &body).is_err());
        assert!(u.status(ack, &[1; 16]).is_err());
        assert!(u.pending());
        assert_eq!(p.current(), 3);
        let applied = u.status(ack, &body)?.unwrap();
        assert_eq!(p.current(), 1);
        assert_eq!(applied.fps, 30);
        assert!(u.status(ack, &body).is_err());
        assert!(!u.pending());
        wire.clear();
        u.send(&mut wire)?;
        Header::receive(&mut &wire[..], &mut body)?.expect(Kind::Profile, 14, 2)?;
        assert_eq!(
            body,
            [1440u32, 810, 45, 6_000_000]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>()
        );
        ack.seq = 2;
        assert!(u.status(ack, &[0; 16])?.is_none());
        assert_eq!(p.rejected(), 2);
        assert_eq!(p.current(), 1);
        wire.clear();
        u.send(&mut wire)?;
        assert!(wire.is_empty());
        Updates::new(Some(&p), base).send(&mut wire)?;
        Header::receive(&mut &wire[..], &mut body)?.expect(Kind::Profile, 14, 1)?;
        assert_eq!(body, expected);
        Ok(())
    }
    #[test]
    fn source_geometry_changes_only_in_encoded_space() {
        let base = Config {
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let mut g = Geometry {
            native_width: 1080,
            native_height: 1920,
            rotation: 1,
            ..Default::default()
        };
        resize(&mut g, scaled(base, 1));
        assert_eq!((g.width, g.height), (540, 960));
        assert_eq!(
            (g.native_width, g.native_height, g.rotation),
            (1080, 1920, 1)
        );
        resize(&mut g, scaled(base, 3));
        assert_eq!((g.width, g.height), (1080, 1920));
        let low = scaled(
            Config {
                width: 66,
                height: 64,
                bps: 64_000,
                fps: 15,
                ..base
            },
            1,
        );
        assert_eq!(
            (low.width, low.height, low.fps, low.bps),
            (64, 64, 15, 64_000)
        );
    }
}
