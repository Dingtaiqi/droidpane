// SPDX-License-Identifier: MIT OR Apache-2.0
//! One independent feedback loop per video stream, normally sampled every
//! 500 ms. A probe reports socket backlog plus mean time in the sink, the
//! number of replaced mailbox frames, and a fresh round trip measurement.
pub mod recovery;

// Frame stamps and receive times come from independent monotonic domains.
// Subtract increments, never raw timestamps on different clocks.
#[derive(Default, Debug, Clone)]
pub struct Arrival {
    previous: Option<(u64, u64)>,
    jitter: u64,
    excess: u64,
    queue: u64,
    valid: u32,
}
impl Arrival {
    pub fn observe(&mut self, sent: u64, received: u64) {
        if sent == 0 {
            *self = Self::default();
            return;
        }
        let Some((prev, rx)) = self.previous.replace((sent, received)) else {
            return;
        };
        let tx_gap = sent.saturating_sub(prev);
        if tx_gap == 0 || tx_gap > 1_500_000 || received < rx {
            *self = Self {
                previous: Some((sent, received)),
                ..Self::default()
            };
            return;
        }
        let rx_gap = received - rx;
        let deviation = tx_gap.abs_diff(rx_gap).min(120_000);
        self.jitter = (15 * self.jitter + deviation + 8) / 16;
        // A backlog rises when the receiver falls behind, then drains as
        // arrivals catch up. Leak 500 ppm to accommodate slow clock drift.
        self.excess = self
            .excess
            .saturating_add(rx_gap)
            .saturating_sub(tx_gap + tx_gap.div_ceil(2000))
            .min(500_000);
        self.queue = (7 * self.queue + self.excess + 4) / 8;
        self.valid = self.valid.saturating_add(1);
    }
    pub fn estimates(&self) -> (u64, u64) {
        if self.valid < 4 {
            (0, 0)
        } else {
            (self.jitter, self.queue)
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub frames: u32,
    pub overwritten: u64,
    pub queue_us: u64,
    pub rtt_us: u64,
    pub jitter_us: u64,
}

pub struct Controller {
    ceiling: u32,
    floor: u32,
    bitrate: u32,
    frame_us: u64,
    base_rtt: Option<u64>,
    busy: u8,
    clear: u8,
}

impl Controller {
    pub fn new(max_bps: u32, fps: u32) -> Self {
        Self {
            ceiling: max_bps,
            floor: (max_bps / 5).max(64_000).min(max_bps),
            bitrate: max_bps,
            frame_us: 1_000_000 / u64::from(fps.max(1)),
            base_rtt: None,
            busy: 0,
            clear: 0,
        }
    }

    pub fn observe(&mut self, s: Sample) -> Option<u32> {
        if s.frames == 0 {
            self.busy = 0;
            self.clear = 0;
            return None;
        }
        // Remember the lowest round trip. Let the floor rise slowly on a
        // changed link. Cap the first observation so that a congested start
        // is detectable, without permanently penalizing a slower transport.
        let baseline = self.base_rtt.unwrap_or(s.rtt_us.min(20_000));
        let excess = s.rtt_us.saturating_sub(baseline);
        self.base_rtt = Some(s.rtt_us.min(baseline.saturating_add(250)));
        let lost_pct = s.overwritten.min(u64::from(s.frames)) * 100 / u64::from(s.frames);
        let late = s.queue_us >= (self.frame_us * 3 / 2).max(10_000);
        let rtt_rising = excess >= (baseline / 2).max(10_000);
        let uneven = s.jitter_us >= (self.frame_us * 2 / 3).max(7_000)
            && (s.queue_us >= self.frame_us / 4 || s.jitter_us >= self.frame_us);
        let pressure = (s.overwritten >= 2 && lost_pct >= 10) || late || rtt_rising || uneven;
        let healthy = lost_pct <= 4
            && s.queue_us < (self.frame_us * 3 / 4).max(5_000)
            && excess <= (baseline / 4).max(5_000)
            && s.jitter_us < (self.frame_us / 2).max(5_000);

        // Two bad samples to decrease, three clean samples to start recovery.
        // The gap between thresholds prevents a single slow IDR, reordered
        // probe, or occasional UI resize from toggling the encoder rate.
        let next = if pressure {
            self.clear = 0;
            self.busy += 1;
            if self.busy < 2 {
                return None;
            }
            self.busy = 0;
            (self.bitrate - self.bitrate.div_ceil(4)).max(self.floor)
        } else if healthy && self.bitrate < self.ceiling {
            self.busy = 0;
            self.clear += 1;
            if self.clear < 3 {
                return None;
            }
            self.clear = 1;
            self.bitrate
                .saturating_add((self.ceiling / 8).max(1))
                .min(self.ceiling)
        } else {
            self.busy = 0;
            self.clear = 0;
            return None;
        };
        if next == self.bitrate {
            return None;
        }
        self.bitrate = next;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn clean() -> Sample {
        Sample {
            frames: 30,
            overwritten: 0,
            queue_us: 700,
            rtt_us: 1_300,
            jitter_us: 0,
        }
    }
    fn late() -> Sample {
        Sample {
            queue_us: 40_000,
            ..clean()
        }
    }
    fn slow() -> Sample {
        Sample {
            rtt_us: 32_000,
            ..clean()
        }
    }
    fn loss() -> Sample {
        Sample {
            overwritten: 4,
            ..clean()
        }
    }

    #[test]
    fn paired_clocks_measure_jitter_without_conflating_capture_cadence() {
        let mut a = Arrival::default();
        let mut t = 1_000_000_000_000_u64;
        for i in 0..120 {
            t += if i % 2 == 0 { 10_000 } else { 41_000 };
            a.observe(t, t - 999_000_000_000);
        }
        assert_eq!(a.estimates(), (0, 0));
        for i in 0..120 {
            t += 16_667;
            a.observe(t, t - 999_000_000_000 + 16_000 * (i % 2));
        }
        let (jitter, queue) = a.estimates();
        assert!((15980..=16010).contains(&jitter) && (6800..=9000).contains(&queue));
        let mut c = Controller::new(8_000_000, 60);
        let varying = Sample {
            jitter_us: jitter,
            queue_us: queue,
            ..clean()
        };
        assert_eq!(c.observe(varying), None);
        assert_eq!(c.observe(varying), Some(6_000_000));
        a.observe(t - 10, 42);
        assert_eq!(a.estimates(), (0, 0));
        a.observe(0, 0);
        assert_eq!(a.previous, None);
    }
    #[test]
    fn every_signal_can_back_off_and_recover_without_overshoot() {
        for pressure in [late, slow, loss] {
            let mut c = Controller::new(8_000_000, 60);
            assert_eq!(c.observe(clean()), None);
            assert_eq!(c.observe(pressure()), None);
            assert_eq!(c.observe(pressure()), Some(6_000_000));
            assert_eq!(c.observe(clean()), None);
            assert_eq!(c.observe(clean()), None);
            assert_eq!(c.observe(clean()), Some(7_000_000));
            assert_eq!(c.observe(clean()), None);
            assert_eq!(c.observe(clean()), Some(8_000_000));
            assert_eq!(c.observe(clean()), None);
        }
    }
    #[test]
    fn spikes_idle_and_dead_band_do_not_oscillate() {
        let mut c = Controller::new(3_000_000, 60);
        for _ in 0..20 {
            for s in [
                clean(),
                late(),
                clean(),
                slow(),
                Sample {
                    frames: 0,
                    ..loss()
                },
                loss(),
                Sample {
                    queue_us: 15_000,
                    ..clean()
                },
            ] {
                assert_eq!(c.observe(s), None);
            }
        }
    }
    #[test]
    fn saturates_at_rate_limits_without_duplicate_commands() {
        for max in [64_000, 64_001, 128_000, 8_000_001, 200_000_000] {
            let mut c = Controller::new(max, 60);
            for _ in 0..100 {
                c.observe(loss());
            }
            assert_eq!(c.bitrate, (max / 5).max(64_000));
            assert_eq!(c.observe(loss()), None);
            assert_eq!(c.observe(loss()), None);
            for _ in 0..100 {
                c.observe(clean());
            }
            assert_eq!(c.bitrate, max);
        }
    }
}
