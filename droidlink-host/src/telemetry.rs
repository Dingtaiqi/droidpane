//! Host and Android use independent monotonic clocks. Five samples select
//! the smallest RTT. Treat midpoint as an estimate, not a measured one-way delay.
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind};
use std::{collections::VecDeque, net::TcpStream, time::Instant};

// Reserve stdout for machine-readable telemetry only when requested.
// Other runs retain their existing human-readable output streams.
static JSON_STDOUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(any(windows, test))]
pub fn reserve_stdout() {
    JSON_STDOUT.store(true, std::sync::atomic::Ordering::Release);
}
pub fn report(args: std::fmt::Arguments<'_>) {
    if JSON_STDOUT.load(std::sync::atomic::Ordering::Acquire) {
        eprintln!("{args}");
    } else {
        println!("{args}");
    }
}
#[macro_export]
macro_rules! report {
    ($($arg:tt)*) => { $crate::telemetry::report(format_args!($($arg)*)) };
}

pub struct Clock {
    epoch: Instant,
    rtt: u64,
    offset: i128,
}
impl Clock {
    pub fn sync(io: &mut TcpStream) -> Result<Self> {
        let mut clock = Self {
            epoch: Instant::now(),
            rtt: u64::MAX,
            offset: 0,
        };
        for seq in 1..=5 {
            let begin = clock.now();
            Header::new(Kind::Ping, 0, seq).send(io, &[])?;
            let pong = Header::receive(io, &mut vec![])?;
            let finish = clock.now();
            pong.expect(Kind::Pong, 0, seq)?;
            ensure!(
                pong.pts_us != 0,
                "peer does not supply a monotonic timestamp"
            );
            let rtt = finish - begin;
            if rtt < clock.rtt {
                clock.rtt = rtt;
                clock.offset = i128::from(begin + rtt / 2) - i128::from(pong.pts_us);
            }
        }
        Ok(clock)
    }
    pub fn now(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
    /// Estimate a source presentation time in the host monotonic domain.
    /// Do not carry relative codec timestamps into the desktop latency HUD.
    pub fn source_time(&self, pts: u64, encoded: u64, sent: u64, received: u64) -> Option<Instant> {
        if pts == 0 || encoded < pts || encoded - pts > 5_000_000 || sent < encoded {
            return None;
        }
        self.elapsed(received, sent)?;
        let delta = self.elapsed(received, pts)?;
        self.epoch
            .checked_add(std::time::Duration::from_micros(received))?
            .checked_sub(std::time::Duration::from_micros(delta))
    }
    /// A media-clock fallback only. A relative codec PTS says nothing about
    /// capture latency, so never feed this estimate into source_time or HUD
    /// samples. Prefer device encode time, then send time, finally calibrated
    /// host receipt if both stamps are missing or outside the stream timeout.
    pub fn media_reference(&self, encoded: u64, sent: u64, received: u64) -> u64 {
        let recent = |stamp| {
            stamp != 0
                && self
                    .elapsed(received, stamp)
                    .is_some_and(|d| d <= 6_000_000)
        };
        if recent(sent) {
            if encoded <= sent && recent(encoded) {
                return encoded;
            }
            return sent;
        }
        (i128::from(received) - self.offset).clamp(1, i128::from(u64::MAX)) as u64
    }
    fn error(&self, now: u64) -> u64 {
        // Illustrative 200 ppm relative drift allowance plus rounding.
        self.rtt.div_ceil(2) + now.div_ceil(5000) + 2
    }
    fn elapsed(&self, host: u64, remote: u64) -> Option<u64> {
        let diff = i128::from(host) - i128::from(remote) - self.offset;
        if diff < -i128::from(self.error(host)) || diff > 60_000_000 {
            return None;
        }
        Some(diff.max(0) as u64)
    }
}
#[derive(Default)]
struct Samples(VecDeque<u64>);
impl Samples {
    fn add(&mut self, v: u64) {
        if self.0.len() == 4096 {
            self.0.pop_front();
        }
        self.0.push_back(v);
    }
    fn report(&self) -> String {
        let mut s = self.0.iter().copied().collect::<Vec<_>>();
        if s.is_empty() {
            return "n/a".to_owned();
        }
        s.sort_unstable();
        let q = |p: usize| s[(s.len() * p).div_ceil(100) - 1];
        format!("{}/{}/{}", q(50), q(95), q(99))
    }
}
pub struct Telemetry {
    pub clock: Clock,
    transport: Samples,
    encode: Samples,
    e2e: Samples,
    buffer: Samples,
    invalid: u64,
}
impl Telemetry {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            transport: Samples::default(),
            encode: Samples::default(),
            e2e: Samples::default(),
            buffer: Samples::default(),
            invalid: 0,
        }
    }
    pub fn record(&mut self, pts: u64, encoded: u64, sent: u64, received: u64, published: bool) {
        let end = self.clock.now();
        let wire = self.clock.elapsed(received, sent);
        if let Some(t) = wire {
            self.transport.add(t);
        }
        if published {
            self.buffer.add(end - received);
        }
        // Some encoders return relative or rewritten PTS. Never compare such a
        // timestamp to the host epoch, nor count skipped publications as e2e.
        if pts > 0
            && encoded >= pts
            && encoded - pts <= 5_000_000
            && sent >= encoded
            && wire.is_some()
        {
            self.encode.add(encoded - pts);
            if published && let Some(e2e) = self.clock.elapsed(end, pts) {
                self.e2e.add(e2e);
            }
        } else {
            self.invalid += 1;
        }
    }
    pub fn report(&self) -> String {
        format!(
            "calibration_rtt_us={} uncertainty_est_us={} p50/p95/p99_us encode={} transport={} buffer={} end_to_end={} invalid_clock_samples={}",
            self.clock.rtt,
            self.clock.error(self.clock.now()),
            self.encode.report(),
            self.transport.report(),
            self.buffer.report(),
            self.e2e.report(),
            self.invalid
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_domains_and_bad_pts() {
        let c = Clock {
            epoch: Instant::now(),
            offset: -9_000_000,
            rtt: 100,
        };
        assert_eq!(c.elapsed(600, 9_000_500), Some(100));
        assert_eq!(c.elapsed(500, 9_000_700), None);
        assert_eq!(c.error(10_000_000), 2052);
        assert_eq!(
            c.source_time(9_000_050, 9_000_100, 9_000_200, 500),
            Some(c.epoch + std::time::Duration::from_micros(50))
        );
        assert_eq!(c.source_time(50, 9_000_100, 9_000_200, 500), None);
        let mut t = Telemetry::new(c);
        t.record(12, 9_000_000, 9_000_000, 0, true);
        assert_eq!(t.encode.report(), "n/a");
        assert_eq!(t.invalid, 1);
    }
    #[test]
    fn media_fallback_checks_both_stamps_without_generating_hud_latency() {
        let mut c = Clock {
            epoch: Instant::now(),
            offset: -90_000_000,
            rtt: 80,
        };
        assert_eq!(c.media_reference(90_000_500, 90_000_560, 600), 90_000_500);
        assert_eq!(c.media_reference(90_000_580, 90_000_560, 600), 90_000_560);
        assert_eq!(c.media_reference(0, 90_000_560, 600), 90_000_560);
        assert_eq!(c.media_reference(1, 90_000_560, 600), 90_000_560);
        assert_eq!(c.media_reference(0, 0, 600), 90_000_600);
        assert_eq!(c.media_reference(12, u64::MAX, 600), 90_000_600);
        assert_eq!(c.media_reference(2, 3, 600), 90_000_600);
        assert!(c.source_time(16_667, 90_000_500, 90_000_560, 600).is_none());
        c.offset = 15_000;
        assert_eq!(c.media_reference(0, 0, 600), 1);
        c.offset = -1;
        assert_eq!(c.media_reference(0, 0, u64::MAX), u64::MAX);
    }

    #[test]
    fn rolling_quantiles() {
        let mut q = Samples::default();
        for i in 1..=100 {
            q.add(i);
        }
        assert_eq!(q.report(), "50/95/99");
        for _ in 0..4096 {
            q.add(9);
        }
        assert_eq!(q.report(), "9/9/9");
    }
}
