// SPDX-License-Identifier: MIT OR Apache-2.0
//! Independent sync-frame requests. Only a complete random-access picture
//! closes a recovery interval. An encoder submission alone does not.
use anyhow::{Result, ensure};

pub const SPACING_US: u64 = 750_000;
const ACK_US: u64 = 1_500_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    References,
    Drain,
}
impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Self::References => "references",
            Self::Drain => "drain",
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub seq: u32,
    pub reason: Reason,
}

#[derive(Default)]
pub struct Recovery {
    enabled: bool,
    seq: u32,
    lost_since: Option<u64>,
    blocked: u32,
    downshift: bool,
    drain: bool,
    last: Option<u64>,
    pending: Option<(u32, u64)>,
    retired: Option<u32>,
    awaiting_picture: Option<(u32, u64)>,
}
impl Recovery {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }
    pub fn reset_picture(&mut self) {
        self.lost_since = None;
        self.blocked = 0;
        self.drain = false;
        self.downshift = false;
        self.awaiting_picture = None;
    }
    pub fn idle(&self) -> bool {
        self.pending.is_none()
    }
    // After a downshift wait for the first recovery step. An extra key
    // picture while the queue is full would increase the very backlog.
    pub fn rate(&mut self, old: u32, new: u32) {
        if new < old {
            self.downshift = true;
            self.drain = false;
        }
        if new > old && self.downshift {
            self.downshift = false;
            self.drain = true;
        }
    }
    pub fn picture(&mut self, now: u64, ready: bool, key: bool) -> Option<(u32, u64)> {
        if !ready {
            self.lost_since.get_or_insert(now);
            self.blocked = self.blocked.saturating_add(1);
        } else if key {
            self.lost_since = None;
            self.blocked = 0;
            self.drain = false;
            return self
                .awaiting_picture
                .take()
                .map(|(seq, t)| (seq, now.saturating_sub(t)));
        }
        None
    }
    pub fn expire(&mut self, now: u64) -> Option<u32> {
        let (seq, t) = self.pending?;
        if now.saturating_sub(t) < ACK_US {
            return None;
        }
        self.retired = Some(seq);
        self.pending = None;
        self.enabled = false;
        Some(seq)
    }
    pub fn due(&mut self, now: u64) -> Option<Request> {
        if !self.enabled
            || self.pending.is_some()
            || self
                .last
                .is_some_and(|t| now.saturating_sub(t) < SPACING_US)
        {
            return None;
        }
        let reason = if self.blocked >= 2
            || self
                .lost_since
                .is_some_and(|t| now.saturating_sub(t) >= 80_000)
        {
            Reason::References
        } else if self.drain {
            Reason::Drain
        } else {
            return None;
        };
        self.drain = false;
        self.seq = self.seq.wrapping_add(1).max(1);
        self.last = Some(now);
        self.pending = Some((self.seq, now));
        self.awaiting_picture = Some((self.seq, now));
        Some(Request {
            seq: self.seq,
            reason,
        })
    }
    pub fn status(&mut self, seq: u32, accepted: u32, now: u64) -> Result<Option<u64>> {
        ensure!(accepted <= 1 && seq != 0, "invalid sync response");
        if self.retired == Some(seq) {
            self.retired = None;
            return Ok(None);
        }
        let (expected, sent) = self
            .pending
            .ok_or_else(|| anyhow::anyhow!("unsolicited sync response"))?;
        ensure!(expected == seq, "unexpected sync sequence");
        self.pending = None;
        if accepted == 0 {
            self.enabled = false;
            self.awaiting_picture = None;
        }
        Ok(Some(now.saturating_sub(sent)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_ready_key_picture_completes_reference_recovery() -> Result<()> {
        let mut r = Recovery::new(true);
        assert!(r.picture(0, false, false).is_none());
        assert!(r.due(1).is_none());
        r.picture(10_000, false, true);
        let req = r.due(10_000).unwrap();
        assert_eq!(req.reason, Reason::References);
        assert_eq!(req.seq, 1);
        assert!(r.status(2, 1, 11_000).is_err());
        assert!(r.status(1, 2, 11_000).is_err());
        assert_eq!(r.status(1, 1, 12_000)?, Some(2000));
        assert!(r.picture(13_000, false, true).is_none());
        assert!(r.picture(14_000, true, false).is_none());
        assert!(r.due(759_999).is_none());
        assert_eq!(r.picture(40_000, true, true), Some((1, 30_000)));
        assert!(r.due(900_000).is_none());
        Ok(())
    }
    #[test]
    fn rejection_and_silence_never_block_profile_changes() -> Result<()> {
        for reject in [true, false] {
            let mut r = Recovery::new(true);
            r.picture(100, false, false);
            assert!(r.due(80_099).is_none());
            let req = r.due(80_100).unwrap();
            assert!(!r.idle());
            if reject {
                r.status(req.seq, 0, 85_000)?;
            } else {
                assert_eq!(r.expire(1_580_099), None);
                assert_eq!(r.expire(1_580_100), Some(1));
                assert_eq!(r.status(1, 1, 1_580_101)?, None);
            }
            assert!(r.idle() && r.due(2_000_000).is_none());
            assert!(r.status(1, 1, 3_000_000).is_err());
        }
        Ok(())
    }
    #[test]
    fn a_congestion_episode_issues_one_refresh_after_recovery() -> Result<()> {
        let mut r = Recovery::new(true);
        r.rate(8, 6);
        r.rate(6, 4);
        assert!(r.due(1).is_none());
        r.rate(4, 5);
        assert_eq!(r.due(10).unwrap().reason, Reason::Drain);
        r.status(1, 1, 12)?;
        r.rate(5, 6);
        assert!(r.due(800_000).is_none());
        r.picture(900_000, false, false);
        r.reset_picture();
        assert!(r.due(1_900_000).is_none());
        assert!(Recovery::new(false).due(0).is_none());
        Ok(())
    }
}
