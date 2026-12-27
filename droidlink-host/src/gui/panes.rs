// SPDX-License-Identifier: MIT OR Apache-2.0
//! Process-wide observations use atomics only. No viewer holds a lock while
//! another window pumps messages, presents a surface, or waits for ADB.
#![cfg_attr(not(windows), allow(dead_code))]
use anyhow::{Result, ensure};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub fn displays(value: &str) -> Result<Vec<u32>> {
    let mut result = Vec::new();
    for item in value.split(',') {
        let id: u32 = item.parse()?;
        ensure!(
            id <= i32::MAX as u32 && !result.contains(&id),
            "duplicate or invalid display {id}"
        );
        ensure!(
            result.len() < 16,
            "too many simultaneous displays (maximum 16)"
        );
        result.push(id);
    }
    Ok(result)
}

#[derive(Default)]
struct Counter {
    frames: AtomicU64,
    overlapping: AtomicU64,
    after_close: AtomicU64,
    closed: AtomicBool,
}

pub struct Group(Vec<Counter>);

impl Group {
    pub fn new(n: usize) -> Self {
        Self((0..n).map(|_| Counter::default()).collect())
    }

    pub fn reference(&self, index: usize) -> bool {
        self.0
            .iter()
            .position(|c| !c.closed.load(Ordering::Acquire) && c.frames.load(Ordering::Relaxed) > 0)
            == Some(index)
    }

    pub fn presented(&self, index: usize) {
        let own = &self.0[index];
        own.frames.fetch_add(1, Ordering::Relaxed);
        if self.0.len() == 1 {
            return;
        }
        if self.0.iter().enumerate().any(|(other, c)| {
            other != index
                && c.frames.load(Ordering::Acquire) > 0
                && !c.closed.load(Ordering::Acquire)
        }) {
            own.overlapping.fetch_add(1, Ordering::Relaxed);
        }
        if index != 0 && self.0[0].closed.load(Ordering::Acquire) {
            own.after_close.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn close(&self, index: usize) {
        self.0[index].closed.store(true, Ordering::Release);
    }

    pub fn report(&self, ids: &[u32], test_close: bool, bench: bool) -> Result<()> {
        for (&id, c) in ids.iter().zip(&self.0) {
            let frames = c.frames.load(Ordering::Acquire);
            let overlap = c.overlapping.load(Ordering::Acquire);
            let after = c.after_close.load(Ordering::Acquire);
            crate::report!(
                "pane display={id} frames={frames} overlapping={overlap} after_first_close={after} device_removed=false"
            );
            if self.0.len() > 1 && (test_close || bench) {
                ensure!(overlap > 0, "display {id} had no overlap");
            }
            if test_close && id != ids[0] {
                ensure!(after > 0, "display {id} stalled after first close");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_unique_android_ids_and_rejects_overflow() {
        assert_eq!(displays("0,2").unwrap(), [0, 2]);
        for s in ["", "0,0", "4,", "1,,3", "2147483648", "0,-1", "0, 1"] {
            assert!(displays(s).is_err());
        }
    }

    #[test]
    fn close_requires_surviving_presents() {
        let group = Group::new(2);
        group.presented(0);
        group.presented(1);
        group.presented(0);
        assert!(group.reference(0) && !group.reference(1));
        group.close(0);
        assert!(!group.reference(0) && group.reference(1));
        assert!(group.report(&[3, 4], true, false).is_err());
        group.presented(1);
        assert!(group.report(&[3, 4], true, false).is_ok());
    }
}
