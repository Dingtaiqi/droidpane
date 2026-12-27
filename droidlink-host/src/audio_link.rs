// SPDX-License-Identifier: MIT OR Apache-2.0
//! One device-wide playback mix per process. Its own authenticated deployment,
//! reader and cancellation scope keep denial, disconnection and back-pressure
//! independent of video. Neither the PCM nor a device's media titles are logged.
use crate::{control, session::DisplayLink, telemetry::Clock};
use anyhow::{Result, ensure};
use droidlink_proto::audio::{Mode, PACKET_BYTES, PACKET_US, Request, Stream};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub enum State {
    #[default]
    Connecting,
    Ready,
    Unavailable(String),
}

#[derive(Default, Clone)]
pub struct Status(Arc<Mutex<State>>);
impl Status {
    fn set(&self, state: State) {
        match &state {
            State::Connecting => {}
            State::Ready => eprintln!("Audio connected · 48 kHz stereo PCM16"),
            State::Unavailable(reason) => {
                eprintln!("Audio unavailable · {reason} · video continues")
            }
        }
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = state;
    }

    #[cfg(windows)]
    pub fn current(&self) -> State {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

struct End<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Drop for End<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

#[derive(Default)]
struct Gaps {
    last: Option<Instant>,
    max_us: u64,
    // Fixed 1 ms buckets. Long outliers remain visible in max_us.
    bins: [u64; 32],
}
impl Gaps {
    fn sample(&mut self) {
        let now = Instant::now();
        if let Some(previous) = self.last.replace(now) {
            let us = now.duration_since(previous).as_micros() as u64;
            self.max_us = self.max_us.max(us);
            self.bins[us.div_ceil(1000).min(31) as usize] += 1;
        }
    }
    fn percentile(&self, pct: u64) -> usize {
        let mut left = (self.bins.iter().sum::<u64>() * pct).div_ceil(100);
        self.bins
            .iter()
            .position(|&n| {
                left = left.saturating_sub(n);
                left == 0
            })
            .unwrap_or(0)
    }
}

pub struct Receiver {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Receiver {
    pub fn spawn(
        target: DisplayLink,
        mode: Mode,
        status: Status,
        mut consume: impl FnMut(u64, Option<Instant>, &[u8]) + Send + 'static,
        stop_playback: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::default());
        let local = stop.clone();
        let worker = thread::Builder::new()
            .name("system-audio".into())
            .spawn(move || {
                control::scoped(local, || {
                    let result = Self::read(&target, mode, &status, &mut consume, stop_playback);
                    if let Err(e) = result
                        && !control::cancelled()
                    {
                        status.set(State::Unavailable(format!("{e:#}")));
                    }
                });
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }

    fn read(
        target: &DisplayLink,
        mode: Mode,
        status: &Status,
        consume: &mut impl FnMut(u64, Option<Instant>, &[u8]),
        stop_playback: impl FnOnce(),
    ) -> Result<()> {
        let request = Request {
            mode,
            lab: target.is_lab(),
        };
        let mut session = match target.open() {
            Ok(session) => session,
            Err(e) => {
                stop_playback();
                return Err(e);
            }
        };
        // Stop the endpoint before waiting for ADB cleanup. Otherwise it
        // would continue requesting audio after its producer has shut down.
        let _end = End(Some(stop_playback));
        let io = &mut session.io;
        io.set_read_timeout(Some(Duration::from_secs(5)))?;
        let clock = Clock::sync(io)?;
        let mut stream = Stream::start_with(io, request)?;
        let mut pcm = Vec::with_capacity(PACKET_BYTES);
        status.set(State::Ready);
        let mut packets = 0u64;
        let mut discontinuities = 0u64;
        let mut previous = None;
        let mut timed = 0u64;
        let mut total_us = 0u128;
        let mut gaps = Gaps::default();
        let result = loop {
            if control::cancelled() {
                break Ok(());
            }
            let header = match stream.read(io, &mut pcm) {
                Ok(h) => h,
                Err(e) => break Err(e),
            };
            gaps.sample();
            ensure!(pcm.len() == PACKET_BYTES, "invalid stereo packet size");
            let pts = header.pts_us;
            if previous.is_some_and(|p| pts.saturating_sub(p).abs_diff(PACKET_US) > PACKET_US / 2) {
                discontinuities += 1;
            }
            previous = Some(pts);
            let origin = clock.source_time(pts, pts, pts, clock.now());
            if let Some(t) = origin {
                timed += 1;
                total_us += t.elapsed().as_micros();
            }
            packets += 1;
            consume(pts, origin, &pcm);
        };
        crate::report!(
            "audio_rx packets={packets} discontinuities={discontinuities} timed={timed} capture_to_host_mean_us={} bytes={} gap_p50_ms={} gap_p95_ms={} gap_p99_ms={} max_gap_us={} audio_mode={} isolated={}",
            total_us / u128::from(timed.max(1)),
            packets * PACKET_BYTES as u64,
            gaps.percentile(50),
            gaps.percentile(95),
            gaps.percentile(99),
            gaps.max_us,
            request.mode.label(),
            request.lab
        );
        result
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.worker.take().is_some_and(|w| w.join().is_err()) {
            eprintln!("Audio worker failed, video remained independent");
        }
    }
}
