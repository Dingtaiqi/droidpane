//! Arrival jitter, queue control and projection of the actual endpoint clock.
//! All arrays are fixed-size, including the percentile estimator in the
//! render callback. Timestamp packets at transport ingress, before batching.
use super::MAX_PPM;
use std::time::{Duration, Instant};

const WINDOW: usize = 128;
const BINS: usize = 65;
const PERIOD: u64 = droidlink_proto::audio::PACKET_US;

pub(super) struct Servo {
    last: Option<Instant>,
    samples: [u8; WINDOW],
    counts: [u8; BINS],
    next: usize,
    used: usize,
    pub jitter_us: i64,
    pub target_us: i64,
    reserve_us: i64,
    phase_us: i64,
    integral: i64,
}
impl Default for Servo {
    fn default() -> Self {
        Self {
            last: None,
            samples: [0; WINDOW],
            counts: [0; BINS],
            next: 0,
            used: 0,
            jitter_us: 0,
            target_us: 30_000,
            reserve_us: 0,
            phase_us: 0,
            integral: 0,
        }
    }
}
impl Servo {
    pub fn arrival(&mut self, now: Instant) {
        let Some(last) = self.last.replace(now) else {
            return;
        };
        let gap = now.saturating_duration_since(last).as_micros() as u64;
        let bucket = gap.abs_diff(PERIOD).div_ceil(1000).min((BINS - 1) as u64) as usize;
        if self.used == WINDOW {
            self.counts[self.samples[self.next] as usize] -= 1;
        } else {
            self.used += 1;
        }
        self.samples[self.next] = bucket as u8;
        self.counts[bucket] += 1;
        self.next = (self.next + 1) % WINDOW;
        let mut rank = (self.used * 95).div_ceil(100);
        for (ms, &n) in self.counts.iter().enumerate() {
            rank = rank.saturating_sub(n as usize);
            if rank == 0 {
                self.jitter_us = ms as i64 * 1000;
                break;
            }
        }
        // Decay after a quiet period over several seconds. A single large
        // callback must not permanently increase the latency floor.
        self.reserve_us = (self.reserve_us - 20).max(0);
    }

    pub fn starved(&mut self) {
        self.reserve_us = (self.reserve_us + 6_000).min(15_000);
        self.phase_us = 0;
        self.integral = 0;
    }

    pub fn update(&mut self, quantum_us: u64) {
        let desired = (19_000
            + (quantum_us / 2).min(6_000) as i64
            + self.jitter_us.min(24_000)
            + self.reserve_us)
            .clamp(22_000, 52_000);
        // Raise the floor rapidly, release it gradually. The resampler
        // independently limits both the magnitude and the slew of drift.
        self.target_us += (desired - self.target_us).clamp(-50, 1_000);
    }
    pub fn initial_us(&self) -> i64 {
        self.target_us
            .max((20_000 + self.jitter_us + self.reserve_us).min(52_000))
    }
    pub fn correct(&mut self, queued_us: i64, skew: Option<i64>, ppm: i32, quantum_us: u64) -> i32 {
        // A positive phase error means audio leads. Increase the target to
        // slow it down. Suppress isolated late video and stale generations.
        let sample = skew.unwrap_or(0).clamp(-40_000, 40_000);
        self.phase_us += (sample - self.phase_us) / 16;
        let error = queued_us - self.target_us - (self.phase_us / 3).clamp(-3_000, 8_000);
        let step_us = quantum_us.min(20_000) as i64;
        // Low-frequency clock error accumulates in ppm. Anti-windup
        // prevents decoder pauses from spending the whole drift budget.
        self.integral = (self.integral + error.clamp(-5000, 5000) * step_us / 1000)
            .clamp(-24_000_000, 24_000_000);
        let request = (error / 3 + self.integral / 12_000)
            .clamp(-i64::from(MAX_PPM), i64::from(MAX_PPM)) as i32;
        ppm + ((request - ppm) / 12).clamp(-240, 240)
    }
}

/// The first sample in this event will leave the WASAPI queue at `when`.
/// This estimate does not include any speaker or wireless transport delay.
#[derive(Clone, Copy)]
pub(super) struct Anchor {
    pub pts_us: u64,
    pub when: Instant,
}
impl Anchor {
    pub fn deadline(self, video_us: u64, now: Instant) -> Instant {
        if video_us == 0
            || self.pts_us == 0
            || self.pts_us.abs_diff(video_us) > 250_000
            || now.saturating_duration_since(self.when) > Duration::from_millis(100)
        {
            return now;
        }
        let difference = i128::from(video_us) - i128::from(self.pts_us);
        let delta = difference + self.when.saturating_duration_since(now).as_micros() as i128
            - now.saturating_duration_since(self.when).as_micros() as i128;
        now + Duration::from_micros(delta.clamp(0, 60_000) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rolling_p95_decays_and_ignores_rare_outliers() {
        let mut s = Servo::default();
        let mut now = Instant::now();
        s.arrival(now);
        for i in 0..128 {
            now += Duration::from_millis(if i % 2 == 0 { 1 } else { 19 });
            s.arrival(now);
            s.update(5_000);
        }
        assert_eq!(s.jitter_us, 9_000);
        let high = s.target_us;
        assert_eq!(high, 30_500);
        for i in 0..400 {
            now += Duration::from_millis(if i % 64 == 0 { 50 } else { 10 });
            s.arrival(now);
            s.update(5_000);
        }
        assert_eq!(s.jitter_us, 0);
        assert_eq!(s.target_us, 22_000);
        s.starved();
        assert!(s.initial_us() >= 26_000);
    }
    #[test]
    fn slew_signed_phase_and_integral_stay_bounded() {
        for (skew, sign) in [(30_000, -1), (-30_000, 1)] {
            let mut s = Servo::default();
            let mut ppm = 0;
            for _ in 0..1000 {
                let next = s.correct(30_000, Some(skew), ppm, 10_000);
                assert!((next - ppm).abs() <= 240);
                assert!(next.abs() <= MAX_PPM);
                ppm = next;
            }
            assert_eq!(ppm.signum(), sign);
            for _ in 0..400 {
                ppm = s.correct(30_000, Some(skew), ppm, 10_000);
            }
            assert!(ppm.abs() > 2000);
        }
    }
    #[test]
    fn audio_padding_projects_video_deadlines_and_expires() {
        let now = Instant::now();
        let anchor = Anchor {
            pts_us: 2_000_000,
            when: now + Duration::from_millis(5),
        };
        assert_eq!(
            anchor.deadline(2_023_000, now),
            now + Duration::from_millis(28)
        );
        assert_eq!(
            anchor.deadline(2_200_000, now),
            now + Duration::from_millis(60)
        );
        assert_eq!(anchor.deadline(1_990_000, now), now);
        for stamp in [0, 1, u64::MAX] {
            assert_eq!(anchor.deadline(stamp, now), now);
        }
        let stale = now + Duration::from_millis(106);
        assert_eq!(anchor.deadline(2_200_000, stale), stale);
    }
}
