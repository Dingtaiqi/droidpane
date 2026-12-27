// SPDX-License-Identifier: MIT OR Apache-2.0
//! A small queue *after* decode. This keeps the reader and the latest-frame
//! mailbox moving while video waits for actual audio playout. A reset drops
//! all old-generation GPU surfaces before allowing another picture through.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_PICTURES: usize = 5;
pub struct Schedule<T> {
    items: VecDeque<(Instant, T)>,
    generation: Option<u64>,
    pub skipped: u64,
}
impl<T> Default for Schedule<T> {
    fn default() -> Self {
        Self {
            items: VecDeque::with_capacity(MAX_PICTURES),
            generation: None,
            skipped: 0,
        }
    }
}
impl<T> Schedule<T> {
    pub fn wait(&self, now: Instant) -> Duration {
        let poll = Duration::from_millis(5);
        self.items.front().map_or(poll, |(due, _)| {
            due.saturating_duration_since(now).min(poll)
        })
    }
    pub fn reset(&mut self) {
        self.skipped += self.items.len() as u64;
        self.items.clear();
        self.generation = None;
    }
    pub fn push(&mut self, generation: u64, due: Instant, frame: T) {
        if self.generation != Some(generation) {
            self.reset();
            self.generation = Some(generation);
        }
        if self.items.len() == MAX_PICTURES {
            self.items.pop_front();
            self.skipped += 1;
        }
        self.items.push_back((due, frame));
    }
    pub fn take(&mut self, now: Instant) -> Option<T> {
        // If the owner was suspended, prefer the most recent due frame.
        if let Some(n) = self.items.iter().rposition(|(t, _)| *t <= now) {
            self.skipped += n as u64;
            self.items.drain(..n);
        } else if self.items.len() < MAX_PICTURES {
            return None;
        }
        self.items.pop_front().map(|(_, item)| item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schedule_never_replays_invalid_generations_or_waits_unboundedly() {
        let now = Instant::now();
        let mut q = Schedule::default();
        let due = now + Duration::from_millis(3);
        q.push(1, due, 1);
        assert_eq!(q.wait(now), Duration::from_millis(3));
        assert_eq!(q.take(now), None);
        let next = due + Duration::from_millis(2);
        q.push(2, next, 2);
        // Even when the old frame is already due, it belongs to the
        // previous decoder generation and must never reach Present.
        assert_eq!(q.take(due), None);
        assert_eq!(q.skipped, 1);
        assert_eq!(q.take(next), Some(2));
        for i in 3..8 {
            q.push(2, due, i);
        }
        assert_eq!(q.take(now), Some(3));
        assert_eq!(q.take(due), Some(7));
        assert_eq!(q.skipped, 4);
        q.push(3, due, 9);
        q.reset();
        assert_eq!(q.take(due), None);
    }
}
