// SPDX-License-Identifier: MIT OR Apache-2.0
//! Device-wide PCM playout. The ADB reader never enters COM or waits for
//! endpoint space. Source time, gain and drift use the original stereo PCM
//! clock even on endpoints whose native sample format or clock differs.

use droidlink_proto::audio::{CHANNELS, PACKET_BYTES, PACKET_FRAMES, RATE};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

mod clock;
use clock::{Anchor, Servo};
#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::Output;

const BLOCK: usize = PACKET_FRAMES as usize;
const BUFFERED_PACKETS: usize = 8;
const MAX_PPM: i32 = 6_000;
const US: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Float,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[derive(Debug, Clone, Copy)]
struct Format {
    rate: u32,
    channels: usize,
    encoding: Encoding,
}

impl Format {
    fn stride(self) -> usize {
        self.channels
            * match self.encoding {
                Encoding::Pcm16 => 2,
                Encoding::Pcm24 => 3,
                Encoding::Pcm32 | Encoding::Float => 4,
            }
    }

    // Only front L/R receive audio on surround endpoints. The caller clears
    // all other channels. Encode through bytes to avoid alignment assumptions.
    fn write(self, out: &mut [u8], pair: [f32; 2], gain: f32) {
        let channels = self.channels.min(2);
        for (slot, value) in out
            .chunks_exact_mut(self.stride() / self.channels)
            .take(channels)
            .zip(pair)
        {
            let sample = if channels == 1 {
                (pair[0] + pair[1]) * 0.5
            } else {
                value
            };
            let normalized = (sample * gain / 32768.0).clamp(-1.0, 1.0);
            match self.encoding {
                Encoding::Float => slot.copy_from_slice(&normalized.to_le_bytes()),
                Encoding::Pcm16 => {
                    slot.copy_from_slice(&((normalized * 32768.0).round() as i16).to_le_bytes())
                }
                Encoding::Pcm24 => slot
                    .copy_from_slice(&((normalized * 2_147_483_648.0) as i32).to_le_bytes()[1..]),
                Encoding::Pcm32 => {
                    slot.copy_from_slice(&((normalized * 2_147_483_648.0) as i32).to_le_bytes())
                }
            }
        }
    }
}

struct Packet {
    arrived: Instant,
    pts_us: u64,
    origin: Option<Instant>,
    data: [u8; PACKET_BYTES],
}

impl Packet {
    fn sample(&self, frame: usize) -> [f32; 2] {
        let pos = frame * CHANNELS as usize * 2;
        let read = |n| i16::from_le_bytes([self.data[n], self.data[n + 1]]) as f32;
        [read(pos), read(pos + 2)]
    }
}

#[derive(Default)]
struct Stats {
    events: u64,
    received: u64,
    played: u64,
    underruns: u64,
    missing: u64,
    rebuffer: u64,
    dropped: u64,
    measured: u64,
    delay_us: u128,
    last_delay: Option<u64>,
    last_av: Option<i64>,
    av_samples: u64,
    abs_av_us: u128,
    max_ppm: u32,
    // 0..=249 ms in one-ms buckets and an overflow bucket.
    latency: Vec<u64>,
}

impl Stats {
    fn latency(&mut self, elapsed: u64) {
        self.measured += 1;
        self.delay_us += u128::from(elapsed);
        self.last_delay = Some(elapsed);
        self.latency[(elapsed / 1000).min(250) as usize] += 1;
    }

    fn percentile(&self, percent: u64) -> u64 {
        let mut count = 0;
        let rank = (self.measured * percent).div_ceil(100);
        for (ms, n) in self.latency.iter().enumerate() {
            count += n;
            if count >= rank {
                return ms as u64;
            }
        }
        0
    }
}

struct Mixer {
    servo: Option<Servo>,
    anchor: Option<Anchor>,
    queue: VecDeque<Packet>,
    // Fractional position in the first packet, never in endpoint frames.
    phase: f64,
    running: bool,
    reserve_us: i64,
    stable_us: u64,
    ppm: i32,
    stats: Stats,
}

impl Mixer {
    fn new(adaptive: bool) -> Self {
        Self {
            servo: adaptive.then(Servo::default),
            anchor: None,
            queue: VecDeque::with_capacity(BUFFERED_PACKETS),
            phase: 0.0,
            running: false,
            reserve_us: 0,
            stable_us: 0,
            ppm: 0,
            stats: Stats {
                latency: vec![0; 251],
                ..Stats::default()
            },
        }
    }

    fn discard(&mut self) {
        self.queue.pop_front();
        self.phase = 0.0;
        self.stats.dropped += 1;
    }

    fn push(&mut self, packet: Packet) {
        self.stats.received += 1;
        if let Some(s) = &mut self.servo {
            s.arrival(packet.arrived);
        }
        if self.queue.len() == BUFFERED_PACKETS {
            self.discard();
        }
        self.queue.push_back(packet);
    }

    /// Many playback HALs deliver 20 ms or more as adjacent 10 ms reads.
    /// A batch is not extra clock lead to spend. Keep enough jitter reserve
    /// for the corresponding quiet interval, without adding delay for a
    /// source that already tracks the endpoint's event clock.
    fn batch(&mut self, packets: usize) {
        if self.servo.is_none() && packets >= 2 {
            let extra = 8_000 + (packets.saturating_sub(2).min(2) as i64) * 3_000;
            self.reserve_us = self.reserve_us.max(extra);
        }
    }

    fn available(&self) -> f64 {
        self.queue.len() as f64 * f64::from(PACKET_FRAMES) - self.phase
    }

    fn first_time(&self) -> Option<u64> {
        let head = self.queue.front()?;
        Some(
            head.pts_us
                .saturating_add((self.phase * US / f64::from(RATE)) as u64),
        )
    }

    /// PTS of the head sample minus the last presented video clock advanced
    /// to when this write should reach the endpoint. A stale, zero or relative
    /// video timestamp must never stop playout.
    fn skew(&self, video: Option<(u64, Instant)>, now: Instant, padding_us: u64) -> Option<i64> {
        let (pts, when) = video?;
        let age = now.saturating_duration_since(when);
        if pts == 0 || age > Duration::from_millis(250) {
            return None;
        }
        let projected = pts
            .saturating_add(age.as_micros() as u64)
            .saturating_add(padding_us);
        let audio = self.first_time()?;
        if projected.abs_diff(audio) > 500_000 {
            return None;
        }
        Some((i128::from(audio) - i128::from(projected)) as i64)
    }

    /// Change the local sample increment by at most 0.6%. Positive skew
    /// means audio leads, so consume less. Queue pressure has opposite sign.
    /// Limit the authority of a late video frame and recover independently
    /// of video during pause, rotation or decoder restart.
    fn regulate(&mut self, skew: Option<i64>, quantum_us: u64) {
        let queued = (self.available() * US / f64::from(RATE)) as i64;
        if let Some(s) = &mut self.servo {
            self.ppm = s.correct(queued, skew, self.ppm, quantum_us);
            self.stats.max_ppm = self.stats.max_ppm.max(self.ppm.unsigned_abs());
            return;
        }
        self.stable_us += quantum_us;
        if self.stable_us >= 8_000_000 {
            self.stable_us = 0;
            self.reserve_us = (self.reserve_us - 1000).max(0);
        }
        let target = 15_000 + (quantum_us / 2).min(5_000) as i64 + self.reserve_us;
        // Never spend the entire jitter reserve to chase an earlier video
        // frame. With a lagging video clock we can add at most 15 ms.
        let goal = target + skew.unwrap_or(0).clamp(-8_000, 30_000) / 2;
        let adjustment = (queued - goal) * 2 / 5;
        let wanted = adjustment.clamp(-i64::from(MAX_PPM), i64::from(MAX_PPM)) as i32;
        self.ppm = (self.ppm * 15 + wanted) / 16;
        self.stats.max_ppm = self.stats.max_ppm.max(self.ppm.unsigned_abs());
    }

    fn sample(&self) -> [f32; 2] {
        let n = self.phase as usize;
        let fraction = (self.phase - n as f64) as f32;
        let a = self.queue[0].sample(n);
        if fraction == 0.0 {
            return a;
        }
        let b = if n + 1 == BLOCK {
            self.queue.get(1).map_or(a, |next| next.sample(0))
        } else {
            self.queue[0].sample(n + 1)
        };
        [
            a[0] + (b[0] - a[0]) * fraction,
            a[1] + (b[1] - a[1]) * fraction,
        ]
    }

    fn advance(&mut self, step: f64) {
        self.phase += step;
        if self.phase >= BLOCK as f64 {
            self.phase -= BLOCK as f64;
            self.queue.pop_front();
            if self.queue.is_empty() {
                self.phase = 0.0;
            }
        }
    }

    /// Returns the number of non-starved output frames (including muted
    /// playback). Padding counts samples already submitted to WASAPI.
    fn render(&mut self, out: &mut [u8], fmt: Format, timing: Timing, gain: f32) -> usize {
        let Timing {
            now,
            padding_us,
            video,
        } = timing;
        let count = out.len() / fmt.stride();
        let quantum_us = count as u64 * 1_000_000 / u64::from(fmt.rate);
        out.fill(0);
        self.stats.events += 1;
        self.anchor = None;
        if let Some(s) = &mut self.servo {
            s.update(quantum_us);
        }

        // Never replay a long backlog after a device glitch or a suspended
        // process. Trim stale capture data before making a new clock estimate.
        while self.queue.front().is_some_and(|head| {
            head.origin
                .is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(160))
        }) {
            self.discard();
        }
        let mut skew = self.skew(video, now, padding_us);
        while self.queue.len() > 4 && (self.queue.len() > 7 || skew.is_some_and(|us| us < -85_000))
        {
            self.discard();
            skew = self.skew(video, now, padding_us);
        }
        // Two packets absorb a normal 10 ms delivery cadence. A HAL that
        // supplies several packets in one burst together with USB jitter
        // needs additional headroom. Count recovery silence separately.
        if !self.running {
            let wait = match &self.servo {
                Some(s) => self.available() * US / f64::from(RATE) < s.initial_us() as f64,
                None => {
                    self.queue.len()
                        < 2 + usize::from(self.reserve_us > 0)
                            + usize::from(self.reserve_us > 12000)
                }
            };
            if wait {
                if self.stats.underruns > 0 {
                    self.stats.rebuffer += count as u64;
                }
                return 0;
            }
            self.running = true;
        }
        if self.servo.is_some() {
            self.anchor = self.first_time().map(|pts_us| Anchor {
                pts_us,
                when: now + Duration::from_micros(padding_us),
            });
        }
        self.stats.last_av = skew;
        if let Some(us) = skew {
            self.stats.av_samples += 1;
            self.stats.abs_av_us += u128::from(us.unsigned_abs());
        }
        self.regulate(skew, quantum_us);
        if let Some(origin) = self.queue.front().and_then(|head| head.origin) {
            let offset = (self.phase * US / f64::from(RATE)) as u64;
            let delay = (now.saturating_duration_since(origin).as_micros() as u64)
                .saturating_add(padding_us)
                .saturating_sub(offset);
            self.stats.latency(delay);
        }
        // Rounding a fractional phase can leave a 1-2 frame deficit at a
        // packet edge. Use the remaining drift budget for this event rather
        // than throwing away the whole jitter reserve and rebuffering.
        let nominal = f64::from(RATE) / f64::from(fmt.rate);
        let adjusted = nominal * (1.0 + f64::from(self.ppm) / US);
        let min_step = nominal * (1.0 - f64::from(MAX_PPM) / US);
        let step = adjusted.min((self.available() / count.max(1) as f64).max(min_step));
        let mut played = 0;
        for dst in out.chunks_exact_mut(fmt.stride()) {
            if self.queue.is_empty() {
                self.stats.underruns += 1;
                self.anchor = None;
                if let Some(s) = &mut self.servo {
                    s.starved();
                }
                self.stats.missing += (count - played) as u64;
                self.running = false;
                self.reserve_us = (self.reserve_us + 6000).min(18000);
                self.stable_us = 0;
                self.ppm = 0;
                break;
            }
            if gain > 0.0 {
                fmt.write(dst, self.sample(), gain);
            }
            self.advance(step);
            played += 1;
        }
        self.stats.played += played as u64;
        played
    }
}

struct Timing {
    now: Instant,
    padding_us: u64,
    video: Option<(u64, Instant)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEREO: Format = Format {
        rate: 48_000,
        channels: 2,
        encoding: Encoding::Pcm16,
    };

    fn block(i: u64, origin: Option<Instant>) -> Packet {
        let mut data = [0; PACKET_BYTES];
        for pair in data.as_chunks_mut::<4>().0 {
            pair[..2].copy_from_slice(&12345i16.to_le_bytes());
            pair[2..].copy_from_slice(&(-10000i16).to_le_bytes());
        }
        Packet {
            arrived: Instant::now(),
            pts_us: 2_000_000 + i * 10_000,
            origin,
            data,
        }
    }
    fn timing(now: Instant) -> Timing {
        Timing {
            now,
            padding_us: 0,
            video: None,
        }
    }
    #[test]
    fn gain_clips_instead_of_wrapping_and_front_pair_isolated() {
        let mut output = [0u8; 4];
        STEREO.write(&mut output, [30_000.0, -25_000.0], 2.0);
        assert_eq!(output, [255, 127, 0, 128]);
        let mono = Format {
            channels: 1,
            ..STEREO
        };
        mono.write(&mut output[..2], [1000.0, -2000.0], 0.5);
        assert_eq!(i16::from_le_bytes(output[..2].try_into().unwrap()), -250);
        let mut six = [0u8; 24];
        let surround = Format {
            channels: 6,
            encoding: Encoding::Float,
            ..STEREO
        };
        surround.write(&mut six, [16384.0, -8192.0], 2.0);
        assert_eq!(&six[..4], &1.0f32.to_le_bytes());
        assert_eq!(&six[4..8], &(-0.5f32).to_le_bytes());
        assert_eq!(six[8..], [0; 16]);
        for encoding in [Encoding::Pcm24, Encoding::Pcm32] {
            let fmt = Format { encoding, ..STEREO };
            let mut packed = vec![0; fmt.stride()];
            fmt.write(&mut packed, [16384.0, -16384.0], 1.0);
            assert_eq!(packed[fmt.stride() / 2 - 1], 64);
            assert_eq!(packed[fmt.stride() - 1], 192);
        }
    }
    #[test]
    fn resamples_and_mute_consumes_unmodified_source_time() {
        for (rate, frames) in [(44100, 441), (48000, 480), (96000, 960)] {
            let mut m = Mixer::new(false);
            let now = Instant::now();
            let mut out = vec![0xff; frames * 4];
            let fmt = Format { rate, ..STEREO };
            m.push(block(0, Some(now - Duration::from_millis(22))));
            assert_eq!(m.render(&mut out, fmt, timing(now), 1.0), 0);
            assert!(out.iter().all(|&x| x == 0));
            m.push(block(1, Some(now - Duration::from_millis(12))));
            assert_eq!(
                m.render(
                    &mut out,
                    fmt,
                    Timing {
                        padding_us: 3000,
                        ..timing(now)
                    },
                    1.0
                ),
                frames
            );
            assert_eq!(m.stats.last_delay, Some(25_000));
            assert_eq!(m.stats.percentile(95), 25);
            assert_eq!(&out[..2], &12345i16.to_le_bytes());
            assert_eq!(&out[frames * 4 - 2..], &(-10_000i16).to_le_bytes());
            assert!(m.first_time().unwrap().abs_diff(2_010_000) <= 1);
            m.push(block(2, None));
            assert_eq!(m.render(&mut out, fmt, timing(now), 0.0), frames);
            assert!(out.iter().all(|&x| x == 0));
            assert!(m.first_time().unwrap().abs_diff(2_020_000) <= 1);
            assert_eq!(m.stats.underruns, 0);
        }
    }
    #[test]
    fn fractional_edge_absorbs_a_single_frame_deficit_within_budget() {
        let mut m = Mixer::new(false);
        let mut out = [0u8; 480 * 4];
        m.push(block(1, None));
        m.running = true;
        m.phase = 1.3;
        m.ppm = 1000;
        assert_eq!(m.render(&mut out, STEREO, timing(Instant::now()), 1.0), 480);
        assert_eq!(m.stats.underruns, 0);
        assert_eq!(m.stats.missing, 0);
    }
    #[test]
    fn no_replay_after_pause_and_rebuffer_only_once() {
        let mut m = Mixer::new(false);
        let now = Instant::now();
        let mut out = vec![0; 4 * 480];
        for i in 0..10 {
            m.push(block(i, Some(now - Duration::from_millis(200))));
        }
        assert_eq!(m.queue.len(), BUFFERED_PACKETS);
        assert_eq!(m.render(&mut out, STEREO, timing(now), 1.0), 0);
        assert_eq!(m.stats.dropped, 10);
        for i in 10..12 {
            m.push(block(i, None));
        }
        for _ in 0..5 {
            m.render(&mut out, STEREO, timing(now), 1.0);
        }
        assert_eq!(m.stats.underruns, 1);
        // A slowing resampler can stretch the last source sample over the
        // boundary by one frame. The remainder of this event must be silent.
        assert!(m.stats.played.abs_diff(960) <= 1);
        assert_eq!(m.stats.played + m.stats.missing, 3 * 480);
        assert!(!m.running);
        for i in 12..14 {
            m.push(block(i, None));
        }
        assert_eq!(m.render(&mut out, STEREO, timing(now), 1.0), 0);
        assert_eq!(m.stats.rebuffer, 3 * 480);
        m.push(block(14, None));
        assert_eq!(m.render(&mut out, STEREO, timing(now), 1.0), 480);
        assert!(m.running);
    }
    #[test]
    fn compares_monotonic_clock_and_limits_drift() {
        let mut m = Mixer::new(false);
        let now = Instant::now();
        m.push(block(0, None));
        m.push(block(1, None));
        assert_eq!(
            m.skew(Some((1_967_000, now - Duration::from_millis(5))), now, 3000),
            Some(25_000)
        );
        assert_eq!(
            m.skew(Some((2_017_000, now - Duration::from_millis(5))), now, 3000),
            Some(-25_000)
        );
        for stale in [
            (1, now),
            (0, now),
            (1_980_000, now - Duration::from_millis(251)),
        ] {
            assert_eq!(m.skew(Some(stale), now, 0), None);
        }
        for _ in 0..150 {
            m.regulate(Some(25_000), 10_000);
        }
        assert!(m.ppm < 0 && m.ppm >= -MAX_PPM);
        for _ in 0..150 {
            m.regulate(Some(-25_000), 10_000);
        }
        assert!(m.ppm > 0 && m.ppm <= MAX_PPM);
        m.push(block(2, None));
        m.push(block(3, None));
        for _ in 0..150 {
            m.regulate(None, 10_000);
        }
        assert!(m.ppm > 0 && m.ppm <= MAX_PPM);
    }
    #[test]
    fn bounded_queue_tracks_fast_and_slow_source_clocks() {
        // Simulated event time only. Twenty seconds of audio in each direction,
        // and one in five packets delayed by 1 ms. No sleeping or real device.
        for ppm in [-900i64, 900] {
            let start = Instant::now();
            let mut mixer = Mixer::new(false);
            let mut written = 0;
            let mut out = [0u8; 240 * 4];
            let period_us = 10_000 - ppm / 100;
            for tick in 0..4000 {
                let us = 20_000 + tick * 5000;
                let now = start + Duration::from_micros(us);
                while (written + 1) * period_us as u64 + u64::from(written % 5 == 3) * 1000 <= us {
                    let origin = start + Duration::from_micros(written * period_us as u64);
                    let mut packet = block(written, Some(origin));
                    packet.pts_us = 2_000_000 + written * period_us as u64;
                    mixer.push(packet);
                    written += 1;
                }
                let mut t = timing(now);
                // Paused video in the middle must not freeze the device clock.
                if !(1500..2500).contains(&tick) {
                    t.video = Some((2_000_000 + us - 20_000, now));
                }
                mixer.render(&mut out, STEREO, t, 0.0);
            }
            assert_eq!(mixer.stats.underruns, 0);
            assert_eq!(mixer.stats.dropped, 0);
            assert!(mixer.stats.av_samples > 2500);
            assert!(mixer.stats.percentile(95) < 35);
            assert!(mixer.stats.max_ppm <= MAX_PPM as u32);
            assert!((20.0..1500.0).contains(&mixer.available()));
        }
    }
    #[test]
    fn two_packet_hal_bursts_do_not_drain_the_jitter_reserve() {
        let mut m = Mixer::new(false);
        let mut out = [0u8; 480 * 4];
        let start = Instant::now();
        let mut packet = 0;
        for tick in 0..2400u64 {
            let now = start + Duration::from_millis(10 * tick + 30);
            // Every 13th 20 ms capture burst arrives one event late.
            let mut batch = 0;
            while packet + u64::from((packet / 2) % 13 == 2) <= tick {
                for _ in 0..2 {
                    m.push(block(
                        packet,
                        Some(start + Duration::from_millis(packet * 10)),
                    ));
                    packet += 1;
                    batch += 1;
                }
            }
            m.batch(batch);
            m.render(
                &mut out,
                STEREO,
                Timing {
                    now,
                    padding_us: 3000,
                    video: Some((2_000_000 + tick * 10_000 + 10_000, now)),
                },
                0.0,
            );
        }
        assert_eq!(m.stats.underruns, 0);
        assert_eq!(m.stats.dropped, 0);
        assert!(m.stats.percentile(95) < 75);
    }
    #[test]
    fn adaptive_mixer_survives_hal_bursts_clock_drift_and_short_link_stalls() {
        for ppm in [-700i64, 700] {
            let mut mixer = Mixer::new(true);
            let start = Instant::now();
            let mut out = [0u8; 240 * 4];
            let mut written = 0u64;
            let period = (10_000 - ppm / 100) as u64;
            for event in 0..4800u64 {
                let elapsed = event * 5_000;
                let now = start + Duration::from_micros(elapsed);
                let mut batch = 0;
                loop {
                    let jitter = match (written / 2) % 37 {
                        4 => 10_000,
                        9 => 5_000,
                        _ => 0,
                    };
                    let arrived = (written + 2) * period + jitter;
                    if arrived > elapsed {
                        break;
                    }
                    for _ in 0..2 {
                        let at = start + Duration::from_micros(written * period);
                        let mut p = block(written, Some(at));
                        p.arrived = start + Duration::from_micros(arrived);
                        p.pts_us = 2_000_000 + written * period;
                        mixer.push(p);
                        batch += 1;
                        written += 1;
                    }
                }
                mixer.batch(batch);
                let video =
                    (!(1200..2400).contains(&event)).then_some((2_000_000 + elapsed - 40_000, now));
                mixer.render(
                    &mut out,
                    STEREO,
                    Timing {
                        now,
                        padding_us: 3000,
                        video,
                    },
                    0.0,
                );
            }
            assert_eq!(mixer.stats.underruns, 0);
            assert_eq!(mixer.stats.missing, 0);
            assert_eq!(mixer.stats.dropped, 0);
            assert!(mixer.stats.av_samples > 3500);
            assert!(mixer.stats.max_ppm <= MAX_PPM as u32);
            assert!(mixer.stats.percentile(95) < 70);
            assert!(mixer.anchor.is_some());
            let servo = mixer.servo.unwrap();
            assert!((9_000..=12_000).contains(&servo.jitter_us));
            assert!((27_000..=32_000).contains(&servo.target_us));
        }
    }
    #[test]
    fn fractional_interpolation_across_packet_boundary() {
        let mut m = Mixer::new(false);
        m.push(block(0, None));
        let mut second = block(1, None);
        second.data[..2].copy_from_slice(&(-12_345i16).to_le_bytes());
        m.push(second);
        m.phase = 479.5;
        assert_eq!(m.sample(), [0.0, -10000.0]);
        m.advance(0.5);
        assert_eq!(m.sample(), [-12345.0, -10000.0]);
        assert_eq!(m.first_time(), Some(2_010_000));
    }
}
