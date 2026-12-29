use crate::{
    adaptation::Adaptation,
    profile::{self, Profile, Updates},
    recording::Feed,
    telemetry::{Clock, Telemetry},
};
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind, gop::Gop};
#[cfg(windows)]
use std::io::{self, Write};
use std::{collections::BTreeMap, time::Duration};
use std::{net::TcpStream, time::Instant};

#[derive(Clone, Copy)]
pub struct Config {
    pub display: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bps: u32,
    /// Zero is reserved for the continuous CLI mode.
    pub seconds: u32,
    pub codec: u32,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            display: 0,
            width: 720,
            height: 1280,
            fps: 60,
            bps: 8_000_000,
            seconds: 5,
            codec: 0,
        }
    }
}
impl Config {
    pub fn encode(&self) -> Result<Vec<u8>> {
        ensure!(
            (64..=8192).contains(&self.width)
                && (64..=8192).contains(&self.height)
                && (self.width | self.height).is_multiple_of(2)
                && (1..=240).contains(&self.fps)
                && (64000..=200000000).contains(&self.bps)
                && self.seconds <= 600
                && self.codec <= 1,
            "invalid stream config"
        );
        Ok([
            self.width,
            self.height,
            self.fps,
            self.bps,
            self.seconds,
            self.codec,
        ]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect())
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub native_width: u32,
    pub native_height: u32,
    pub rotation: u32,
    pub width: u32,
    pub height: u32,
}
#[derive(Default)]
struct Displays {
    active: BTreeMap<u32, Geometry>,
    events: u32,
}
impl Displays {
    fn update(&mut self, h: Header, data: &[u8]) -> Result<()> {
        h.expect(Kind::Display, h.display, self.events)?;
        ensure!(data.len() == 24, "display descriptor length");
        let mut v = [0; 6];
        for (dst, src) in v.iter_mut().zip(data.as_chunks::<4>().0) {
            *dst = u32::from_be_bytes(*src);
        }
        let [code, native_width, native_height, rotation, width, height] = v;
        let old = self.active.get(&h.display);
        let mode = Geometry {
            native_width,
            native_height,
            rotation,
            width,
            height,
        };
        let event = match code {
            1 if old.is_none() && self.active.len() < 256 => "added",
            2 if old.is_some() && mode == Geometry::default() => "removed",
            3 if old.is_some_and(|g| {
                g.rotation == rotation
                    && (g.native_width, g.native_height) != (native_width, native_height)
            }) =>
            {
                "resized"
            }
            4 if old.is_some_and(|g| g.rotation != rotation) => "rotated",
            _ => anyhow::bail!("invalid display transition {code}"),
        };
        if code == 2 {
            self.active.remove(&h.display);
        } else {
            ensure!(
                (1..=65536).contains(&native_width)
                    && (1..=65536).contains(&native_height)
                    && rotation < 4
                    && (64..=8192).contains(&width)
                    && (64..=8192).contains(&height)
                    && (width | height).is_multiple_of(2),
                "invalid display mode"
            );
            self.active.insert(h.display, mode);
        }
        self.events += 1;
        eprintln!(
            "display_event={event} id={} native={native_width}x{native_height} rotation={} encoded={width}x{height}",
            h.display,
            90 * rotation
        );
        Ok(())
    }
}

pub struct Stats {
    pub bytes: u64,
    pub frames: u32,
    pub packets: u32,
    pub dropped: u32,
    pub waiting: u32,
    pub published: u32,
    pub elapsed: f64,
    metrics: Telemetry,
}
impl Stats {
    pub fn summary(&self, mode: &str, display: u32, rtt: u128) -> String {
        format!(
            "{mode} display={display} packets={} frames={} bytes={} seconds={:.6} fps={:.2} MBps={:.3} ping_rtt_us={rtt} shm_skipped={} dropped_waiting_idr={} published={} {}",
            self.packets,
            self.frames,
            self.bytes,
            self.elapsed,
            self.frames as f64 / self.elapsed,
            self.bytes as f64 / self.elapsed / 1e6,
            self.dropped,
            self.waiting,
            self.published,
            self.metrics.report()
        )
    }
}
pub fn stream(
    io: &mut TcpStream,
    cfg: Config,
    rtt: u128,
    reconnects: u8,
    mut sink: impl FnMut(Header, Geometry, Option<&Gop>) -> Result<bool>,
) -> Result<Stats> {
    stream_timed(
        io,
        cfg,
        rtt,
        reconnects,
        StreamExtras::default(),
        |h, mode, gop, _, _| sink(h, mode, gop),
    )
}

fn verify_config(data: &[u8], codec: u32, mode: Geometry) -> Result<()> {
    let expected = [
        codec,
        mode.native_width,
        mode.native_height,
        mode.rotation,
        mode.width,
        mode.height,
    ];
    ensure!(
        data.len() == 24
            && data
                .as_chunks::<4>()
                .0
                .iter()
                .zip(expected)
                .all(|(a, b)| a == &b.to_be_bytes()),
        "encoder/display configuration mismatch"
    );
    Ok(())
}

/// The codec timestamp in the wire header is passed through to the decoder.
/// Keep the clock used by PCM / MP4 separate from real latency observations.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTime {
    pub origin: Option<Instant>,
    pub media_us: u64,
}

#[derive(Default)]
struct Timeline {
    // Previous (codec timestamp, Android monotonic timestamp) in this epoch.
    relative: Option<(u64, u64)>,
}
impl Timeline {
    fn rebase(&mut self, pts: u64, reference: u64) -> u64 {
        // Preserve the inter-frame intervals across encoder and USB jitter.
        // A reset, wrap, duplicate or an implausible offset starts a new
        // anchor, bounded to a quarter-second around the device reference.
        let projected = self.relative.and_then(|(prior, mapped)| {
            let delta = pts.checked_sub(prior).filter(|d| *d > 0)?;
            mapped.checked_add(delta)
        });
        let time = projected
            .filter(|t| t.abs_diff(reference) <= 250_000)
            .unwrap_or(reference);
        self.relative = Some((pts, time));
        time
    }

    fn frame(
        &mut self,
        clock: &Clock,
        pts: u64,
        encoded: u64,
        sent: u64,
        received: u64,
    ) -> FrameTime {
        let mut timing = FrameTime {
            origin: clock.source_time(pts, encoded, sent, received),
            media_us: pts,
        };
        if timing.origin.is_some() {
            self.relative = None;
        } else {
            timing.media_us = self.rebase(pts, clock.media_reference(encoded, sent, received));
        }
        timing
    }
}

/// MFT output can be delayed or reordered. Match by unchanged codec PTS;
/// the raw FFmpeg pipe has synthetic PTS, so use input order for that path.
/// The agent requests no B frames. Never retain a stale generation on reset.
#[cfg(any(windows, test))]
#[derive(Default)]
pub struct FrameTimes(std::collections::VecDeque<(u64, FrameTime)>);
#[cfg(any(windows, test))]
impl FrameTimes {
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn push(&mut self, pts: u64, timing: FrameTime) {
        if timing.media_us == 0 && timing.origin.is_none() {
            return;
        }
        if self.0.len() == 64 {
            self.0.pop_front();
        }
        self.0.push_back((pts, timing));
    }
    pub fn take(&mut self, pts: u64, synthetic: bool) -> FrameTime {
        if synthetic {
            // FIFO is adequate to steer audio. A synthetic timestamp must
            // never be reported as a measured source-to-Present latency.
            return FrameTime {
                origin: None,
                media_us: self.0.pop_front().map_or(0, |(_, t)| t.media_us),
            };
        }
        self.0
            .iter()
            .position(|(time, _)| *time == pts)
            .and_then(|i| self.0.remove(i))
            .map_or_else(FrameTime::default, |(_, timing)| timing)
    }
}

#[derive(Default, Clone, Copy)]
pub struct StreamExtras<'a> {
    pub record: Option<&'a Feed>,
    pub profile: Option<&'a Profile>,
    pub adaptive: bool,
    pub request_idr: bool,
    pub overwrites: Option<&'a dyn Fn() -> u64>,
}
impl StreamExtras<'_> {
    fn drops(&self, stats: &Stats) -> u64 {
        self.overwrites
            .map_or(0, |read| read())
            .saturating_add(u64::from(stats.dropped))
    }
}

pub fn stream_timed(
    io: &mut TcpStream,
    cfg: Config,
    rtt: u128,
    reconnects: u8,
    extras: StreamExtras<'_>,
    mut sink: impl FnMut(Header, Geometry, Option<&Gop>, FrameTime, u64) -> Result<bool>,
) -> Result<Stats> {
    io.set_read_timeout(Some(Duration::from_secs(6)))?;
    let clock = Clock::sync(io)?;
    let mut stats = Stats {
        bytes: 0,
        frames: 0,
        packets: 0,
        dropped: 0,
        waiting: 0,
        published: 0,
        elapsed: 0.0,
        metrics: Telemetry::new(clock),
    };
    let mut invalidation: Option<(Header, Geometry)> = None;
    let mut screens = Displays::default();
    let mut gop = Gop::new(cfg.codec)?;
    let mut data = vec![];
    let start = Instant::now();
    let mut reported = start;
    let mut previous = None;
    let mut timeline = Timeline::default();
    let mut updates = Updates::new(extras.profile, cfg);
    let mut waiting_config = false;
    let mut adaptation = Adaptation::new(
        extras.adaptive,
        extras.request_idr,
        cfg.display,
        cfg.bps,
        cfg.fps,
        extras.drops(&stats),
    );
    Header::new(Kind::Stream, cfg.display, 0).send(io, &cfg.encode()?)?;
    loop {
        crate::control::active()?;
        // Advance even on an idle heartbeat or while waiting for a decodable GOP.
        adaptation.tick(
            io,
            stats.metrics.clock.now(),
            !updates.pending() && !waiting_config && screens.active.contains_key(&cfg.display),
        )?;
        if adaptation.idle() && !waiting_config && screens.active.contains_key(&cfg.display) {
            updates.send(io)?;
        }
        let marker = Header::receive(io, &mut data)?;
        // A slow consumer may hold the shared mutex when a display is
        // removed. Retry even on PONGs with no new video until it clears.
        if let Some((event, mode)) = invalidation
            && sink(event, mode, None, FrameTime::default(), stats.bytes)?
        {
            invalidation = None;
        }
        stats.elapsed = start.elapsed().as_secs_f64();
        if reported.elapsed() >= Duration::from_secs(1) {
            eprintln!(
                "{} reconnects={reconnects}",
                stats.summary("live", cfg.display, rtt)
            );
            reported = Instant::now();
        }
        match marker.kind {
            Kind::Display => {
                screens.update(marker, &data)?;
                if marker.display == cfg.display {
                    gop.reset();
                    adaptation.reset_picture();
                    timeline = Timeline::default();
                    previous = None;
                    let mode = screens
                        .active
                        .get(&cfg.display)
                        .copied()
                        .unwrap_or_default();
                    invalidation = (!sink(marker, mode, None, FrameTime::default(), stats.bytes)?)
                        .then_some((marker, mode));
                }
                continue;
            }
            Kind::VideoConfig => {
                // A descriptor shares the next video sequence and starts a
                // fresh decoder generation even on a 180-degree turn.
                marker.expect(Kind::VideoConfig, cfg.display, stats.packets)?;
                let mode = *screens
                    .active
                    .get(&cfg.display)
                    .ok_or_else(|| anyhow::anyhow!("inactive display configuration"))?;
                verify_config(&data, cfg.codec, mode)?;
                waiting_config = false;
                adaptation.reset_picture();
                gop.reset();
                timeline = Timeline::default();
                previous = None;
                invalidation = (!sink(marker, mode, None, FrameTime::default(), stats.bytes)?)
                    .then_some((marker, mode));
                eprintln!(
                    "video_config display={} seq={} native={}x{} encoded={}x{} rotation={} codec={}",
                    cfg.display,
                    stats.packets,
                    mode.native_width,
                    mode.native_height,
                    mode.width,
                    mode.height,
                    90 * mode.rotation,
                    cfg.codec
                );
                continue;
            }
            Kind::ProfileStatus => {
                if let Some(c) = updates.status(marker, &data)? {
                    let mode = screens
                        .active
                        .get_mut(&cfg.display)
                        .ok_or_else(|| anyhow::anyhow!("inactive display profile"))?;
                    profile::resize(mode, c);
                    adaptation.reconfigure(c.bps, c.fps, extras.drops(&stats));
                    waiting_config = true;
                }
                continue;
            }
            Kind::IdrStatus => {
                adaptation.idr_status(marker, &data, stats.metrics.clock.now())?;
                continue;
            }
            Kind::BitrateStatus => {
                adaptation.status(marker, &data)?;
                continue;
            }
            Kind::Pong if marker.pts_us != 0 => {
                adaptation.pong(io, marker, extras.drops(&stats))?;
                continue;
            }
            Kind::Pong => {
                marker.expect(Kind::Pong, cfg.display, stats.packets)?;
                continue;
            }
            Kind::End => {
                marker.expect(Kind::End, cfg.display, stats.packets)?;
                ensure!(cfg.seconds != 0, "continuous stream ended unexpectedly");
                break;
            }
            _ => marker.expect(Kind::Stamp, cfg.display, stats.packets)?,
        }
        let mode = *screens
            .active
            .get(&cfg.display)
            .ok_or_else(|| anyhow::anyhow!("video from inactive display"))?;
        ensure!(
            !waiting_config,
            "missing video descriptor after profile change"
        );
        let encoded = u64::from_be_bytes(data.as_slice().try_into()?);
        let h = Header::receive(io, &mut data)?;
        let received = stats.metrics.clock.now();
        h.expect(Kind::Video, cfg.display, stats.packets)?;
        let ready = gop.push(h, &data)?;
        if extras.adaptive && gop.has_picture() {
            adaptation.picture(
                marker.pts_us,
                received,
                ready,
                ready && gop.first_seq() == h.seq,
            );
        }
        let mut published = false;
        if ready {
            let timing = timeline.frame(
                &stats.metrics.clock,
                h.pts_us,
                encoded,
                marker.pts_us,
                received,
            );
            if let Some(feed) = extras.record {
                feed.video(mode, timing.media_us, &gop, &mut previous);
            }
            published = sink(h, mode, Some(&gop), timing, stats.bytes + data.len() as u64)?;
            if !updates.pending() {
                adaptation.frame(io, stats.metrics.clock.now().saturating_sub(received))?;
            }
            if published {
                invalidation = None;
                stats.published += 1;
            } else {
                stats.dropped += 1;
            }
        } else {
            if gop.configuration_changed() {
                invalidation =
                    (!sink(h, mode, None, FrameTime::default(), stats.bytes)?).then_some((h, mode));
            }
            if gop.has_picture() {
                stats.waiting += 1;
            }
        }
        stats.bytes += data.len() as u64;
        if gop.has_picture() {
            stats.frames += 1;
            stats
                .metrics
                .record(h.pts_us, encoded, marker.pts_us, received, published);
        }
        stats.packets = stats
            .packets
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("too many frames"))?;
    }
    ensure!(stats.published > 0, "no complete decodable GOP published");
    Ok(stats)
}
pub fn real(
    io: &mut TcpStream,
    cfg: Config,
    rtt: u128,
    reconnects: u8,
    extras: StreamExtras<'_>,
    on_first: impl FnOnce(),
) -> Result<String> {
    let mut on_first = Some(on_first);
    #[cfg(windows)]
    let mut publisher = crate::mapping::Publisher::new(cfg.display, cfg.codec)?;
    #[cfg(windows)]
    {
        println!("mapping={}", publisher.name);
        io::stdout().flush()?;
    }
    let stats = stream_timed(io, cfg, rtt, reconnects, extras, |_h, _mode, _gop, _, _| {
        #[cfg(windows)]
        let published = publisher.publish(_h, _mode, _gop)?;
        #[cfg(not(windows))]
        let published = true;
        if published
            && _gop.is_some()
            && let Some(ready) = on_first.take()
        {
            ready();
        }
        Ok(published)
    })?;
    Ok(stats.summary("hardware-stream", cfg.display, rtt))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_pts_preserves_variable_intervals_and_bounds_discontinuities() {
        let mut clock = Timeline::default();
        let reference = 7_200_000_000;
        assert_eq!(clock.rebase(83_333, reference), reference);
        assert_eq!(
            clock.rebase(103_333, reference + 24_500),
            reference + 20_000
        );
        assert_eq!(
            clock.rebase(148_333, reference + 72_000),
            reference + 65_000
        );
        assert_eq!(
            clock.rebase(148_333, reference + 90_000),
            reference + 90_000
        );
        assert_eq!(clock.rebase(0, reference + 100_000), reference + 100_000);
        assert_eq!(
            clock.rebase(20_000, reference + 121_000),
            reference + 120_000
        );
        assert_eq!(
            clock.rebase(8_000_000, reference + 140_000),
            reference + 140_000
        );
        assert_eq!(
            clock.rebase(8_020_000, reference + 170_000),
            reference + 160_000
        );
        assert_eq!(
            clock.rebase(u64::MAX, reference + 180_000),
            reference + 180_000
        );
        assert_eq!(clock.rebase(1, reference + 200_000), reference + 200_000);
    }

    #[test]
    fn decoder_timing_preserves_pts_order_and_fences_stale_generations() {
        let origin = Some(Instant::now());
        let at = |media_us| FrameTime { origin, media_us };
        let mut times = FrameTimes::default();
        times.push(500, at(1_000_000));
        times.push(700, at(1_000_200));
        assert_eq!(times.take(700, false), at(1_000_200));
        assert_eq!(times.take(600, false), FrameTime::default());
        assert_eq!(times.take(500, false), at(1_000_000));
        for i in 0..66 {
            times.push(i, at(i + 100));
        }
        assert_eq!(times.take(0, false), FrameTime::default());
        assert_eq!(
            times.take(33_334, true),
            FrameTime {
                origin: None,
                media_us: 102
            }
        );
        assert_eq!(times.take(50_001, true).media_us, 103);
        times.clear();
        assert_eq!(times.take(65, false), FrameTime::default());
        assert_eq!(times.take(0, true), FrameTime::default());
    }

    #[test]
    fn video_config_must_match_current_source() {
        let mode = Geometry {
            native_width: 1440,
            native_height: 3200,
            rotation: 2,
            width: 576,
            height: 1280,
        };
        let bytes = [1u32, 1440, 3200, 2, 576, 1280]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>();
        assert!(verify_config(&bytes, 1, mode).is_ok());
        assert!(verify_config(&bytes, 0, mode).is_err());
        assert!(verify_config(&bytes[..23], 1, mode).is_err());
        for idx in [3, 7, 11, 15, 19, 23] {
            let mut wrong = bytes.clone();
            wrong[idx] ^= 1;
            assert!(verify_config(&wrong, 1, mode).is_err());
        }
    }
    #[test]
    fn rejects_unsupported_geometry() {
        let c = Config::default();
        assert_eq!(c.encode().unwrap().len(), 24);
        for bad in [
            Config { width: 721, ..c },
            Config { height: 0, ..c },
            Config { fps: 0, ..c },
            Config { seconds: 601, ..c },
            Config { codec: 2, ..c },
        ] {
            assert!(bad.encode().is_err());
        }
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use droidlink_proto::CONFIG;
    fn stream_check(config_flag: u16, skip_reset: bool) -> Result<(Stats, bool, usize)> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut io = TcpStream::connect(listener.local_addr()?)?;
        let worker = std::thread::spawn(move || -> Result<()> {
            let mut peer = listener.accept()?.0;
            let mut buf = vec![];
            let epoch = Instant::now();
            let now = || 3_000_000 + epoch.elapsed().as_micros() as u64;
            for seq in 1..=5 {
                Header::receive(&mut peer, &mut buf)?.expect(Kind::Ping, 0, seq)?;
                let mut pong = Header::new(Kind::Pong, 0, seq);
                pong.pts_us = now();
                pong.send(&mut peer, &[])?;
            }
            Header::receive(&mut peer, &mut buf)?.expect(Kind::Stream, 0, 0)?;
            let event = |a: [u32; 6]| a.into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>();
            Header::new(Kind::Display, 0, 0)
                .send(&mut peer, &event([1, 720, 1280, 0, 720, 1280]))?;
            let csd: &[u8] = &[0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 9];
            let idr: &[u8] = &[0, 0, 0, 1, 0x65, 9];
            for (seq, flags, body) in [(0, config_flag, csd), (1, 1, idr)] {
                let mut h = Header::new(Kind::Video, 0, seq);
                h.flags = flags;
                h.pts_us = now() - 10;
                let mut stamp = Header::new(Kind::Stamp, 0, seq);
                stamp.pts_us = now();
                stamp.send(&mut peer, &stamp.pts_us.to_be_bytes())?;
                h.send(&mut peer, body)?;
            }
            Header::new(Kind::Display, 0, 1).send(&mut peer, &event([2, 0, 0, 0, 0, 0]))?;
            for _ in 0..4 {
                Header::new(Kind::Pong, 0, 2).send(&mut peer, &[])?;
            }
            Header::new(Kind::End, 0, 2).send(&mut peer, &[])?;
            Ok(())
        });
        let mut valid = false;
        let mut attempts = 0;
        let stats = stream(&mut io, Config::default(), 0, 0, |h, _mode, gop| {
            if h.kind == Kind::Display && h.seq == 1 {
                attempts += 1;
                if skip_reset && attempts == 1 {
                    return Ok(false);
                }
            }
            valid = gop.is_some();
            Ok(true)
        })?;
        worker.join().unwrap()?;
        println!(
            "frames={} published={} waiting={} dropped={} old_valid={} invalidation_attempts={}",
            stats.frames, stats.published, stats.waiting, stats.dropped, valid, attempts
        );
        Ok((stats, valid, attempts))
    }
    #[test]
    fn missing_references_require_a_real_picture_after_the_sync_reply() -> Result<()> {
        for codec in [0, 1] {
            for accepted in [0u32, 1] {
                let server = std::net::TcpListener::bind("127.0.0.1:0")?;
                let mut io = TcpStream::connect(server.local_addr()?)?;
                io.set_nodelay(true)?;
                let worker = std::thread::spawn(move || -> Result<()> {
                    let mut peer = server.accept()?.0;
                    peer.set_nodelay(true)?;
                    peer.set_read_timeout(Some(Duration::from_secs(2)))?;
                    let mut buf = Vec::new();
                    for seq in 1..=5 {
                        Header::receive(&mut peer, &mut buf)?.expect(Kind::Ping, 0, seq)?;
                        let mut p = Header::new(Kind::Pong, 0, seq);
                        p.pts_us = 3_000_000;
                        p.send(&mut peer, &[])?;
                    }
                    Header::receive(&mut peer, &mut buf)?.expect(Kind::Stream, 17, 0)?;
                    let fields =
                        |a: [u32; 6]| a.into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>();
                    Header::new(Kind::Display, 17, 0)
                        .send(&mut peer, &fields([1, 1280, 720, 0, 1280, 720]))?;
                    Header::new(Kind::VideoConfig, 17, 0)
                        .send(&mut peer, &fields([codec, 1280, 720, 0, 1280, 720]))?;
                    let (config, delta, key): (&[u8], &[u8], &[u8]) = if codec == 0 {
                        (
                            &[0, 0, 1, 0x67, 5, 0, 0, 1, 0x68, 5],
                            &[0, 0, 1, 0x61, 9],
                            &[0, 0, 1, 0x65, 9],
                        )
                    } else {
                        (
                            &[0, 0, 1, 64, 1, 9, 0, 0, 1, 66, 1, 9, 0, 0, 1, 68, 1, 9],
                            &[0, 0, 1, 2, 1, 9],
                            &[0, 0, 1, 38, 1, 9],
                        )
                    };
                    for (seq, body) in [(0, config), (1, delta), (2, delta), (3, delta), (4, key)] {
                        let mut stamp = Header::new(Kind::Stamp, 17, seq);
                        stamp.pts_us = 3_000_000 + u64::from(seq) * 16_667;
                        let mut video = Header::new(Kind::Video, 17, seq);
                        video.pts_us = stamp.pts_us;
                        // Deliberately lie about the key bit on a delta.
                        video.flags = if seq == 3 { droidlink_proto::KEY } else { 0 };
                        stamp.send(&mut peer, &stamp.pts_us.to_be_bytes())?;
                        video.send(&mut peer, body)?;
                        if seq == 2 {
                            Header::receive(&mut peer, &mut buf)?.expect(
                                Kind::RequestIdr,
                                17,
                                1,
                            )?;
                            assert!(buf.is_empty());
                            let mut h = Header::new(Kind::IdrStatus, 17, 1);
                            h.pts_us = stamp.pts_us + 50;
                            h.send(&mut peer, &accepted.to_be_bytes())?;
                        }
                    }
                    Header::new(Kind::End, 17, 5).send(&mut peer, &[])?;
                    Ok(())
                });
                let mut visible = Vec::new();
                let stats = stream_timed(
                    &mut io,
                    Config {
                        codec,
                        display: 17,
                        width: 1280,
                        height: 720,
                        ..Default::default()
                    },
                    0,
                    0,
                    StreamExtras {
                        adaptive: true,
                        request_idr: true,
                        ..Default::default()
                    },
                    |h, _, gop, _, _| {
                        if let Some(g) = gop {
                            visible.push((h.seq, g.first_seq(), g.config_len()));
                        }
                        Ok(true)
                    },
                )?;
                worker.join().unwrap()?;
                assert_eq!((stats.frames, stats.waiting, stats.published), (4, 3, 1));
                assert!(matches!(visible.as_slice(),[(4,4,len)] if *len>0));
            }
        }
        Ok(())
    }

    #[test]
    fn profile_change_keeps_transport_and_requires_verified_new_descriptor() -> Result<()> {
        for valid in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let mut io = TcpStream::connect(listener.local_addr()?)?;
            let worker = std::thread::spawn(move || -> Result<()> {
                let mut peer = listener.accept()?.0;
                peer.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut buf = vec![];
                for seq in 1..=5 {
                    Header::receive(&mut peer, &mut buf)?.expect(Kind::Ping, 0, seq)?;
                    let mut pong = Header::new(Kind::Pong, 0, seq);
                    pong.pts_us = 2_000_000;
                    pong.send(&mut peer, &[])?;
                }
                Header::receive(&mut peer, &mut buf)?.expect(Kind::Stream, 17, 0)?;
                let fields =
                    |v: [u32; 6]| v.into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>();
                Header::new(Kind::Display, 17, 0)
                    .send(&mut peer, &fields([1, 1280, 720, 0, 1280, 720]))?;
                Header::receive(&mut peer, &mut buf)?.expect(Kind::Profile, 17, 1)?;
                assert_eq!(
                    buf,
                    [640u32, 360, 30, 2_000_000]
                        .into_iter()
                        .flat_map(u32::to_be_bytes)
                        .collect::<Vec<_>>()
                );
                let mut ack = Header::new(Kind::ProfileStatus, 17, 1);
                ack.pts_us = 2_000_100;
                ack.send(&mut peer, &buf)?;
                if valid {
                    Header::new(Kind::VideoConfig, 17, 0)
                        .send(&mut peer, &fields([0, 1280, 720, 0, 640, 360]))?;
                }
                let mut stamp = Header::new(Kind::Stamp, 17, 0);
                stamp.pts_us = 2_000_200;
                stamp.send(&mut peer, &stamp.pts_us.to_be_bytes())?;
                if valid {
                    let mut h = Header::new(Kind::Video, 17, 0);
                    h.pts_us = 2_000_150;
                    h.send(
                        &mut peer,
                        &[0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 9],
                    )?;
                    Header::new(Kind::End, 17, 1).send(&mut peer, &[])?;
                }
                Ok(())
            });
            let p = Profile::default();
            p.request(1);
            let c = Config {
                display: 17,
                width: 1280,
                height: 720,
                bps: 6_000_000,
                ..Default::default()
            };
            let result = stream_timed(
                &mut io,
                c,
                0,
                0,
                StreamExtras {
                    profile: Some(&p),
                    adaptive: true,
                    ..Default::default()
                },
                |_, mode, gop, _, _| {
                    if gop.is_some() {
                        assert_eq!((mode.width, mode.height), (640, 360));
                        assert_eq!((mode.native_width, mode.native_height), (1280, 720));
                    }
                    Ok(true)
                },
            );
            worker.join().unwrap()?;
            if valid {
                assert_eq!(result?.published, 1);
                assert_eq!(p.current(), 1);
            } else {
                assert!(
                    result
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("missing video descriptor")
                );
            }
        }
        Ok(())
    }
    #[test]
    fn relative_stream_retains_pcm_track_and_does_not_invent_hud_samples() -> Result<()> {
        use crate::recording::Recording;
        const CLOCK: u64 = 7_200_000_000;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut io = TcpStream::connect(listener.local_addr()?)?;
        let worker = std::thread::spawn(move || -> Result<()> {
            let mut peer = listener.accept()?.0;
            peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut bytes = Vec::new();
            for seq in 1..=5 {
                Header::receive(&mut peer, &mut bytes)?.expect(Kind::Ping, 0, seq)?;
                let mut pong = Header::new(Kind::Pong, 0, seq);
                pong.pts_us = CLOCK + 200_000;
                pong.send(&mut peer, &[])?;
            }
            Header::receive(&mut peer, &mut bytes)?.expect(Kind::Stream, 0, 0)?;
            let event = [1u32, 640, 360, 0, 640, 360]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            Header::new(Kind::Display, 0, 0).send(&mut peer, &event)?;
            let idr: &[u8] = &[
                0, 0, 0, 1, 0x67, 0x64, 0, 40, 0xac, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 10,
            ];
            let delta: &[u8] = &[0, 0, 1, 0x61, 11];
            for (seq, pts, encoded, au) in [
                (0, 83_333, CLOCK, idr),
                (1, 103_333, CLOCK + 26_000, delta),
                (2, 148_333, CLOCK + 63_000, delta),
            ] {
                let mut stamp = Header::new(Kind::Stamp, 0, seq);
                stamp.pts_us = encoded + 1000;
                stamp.send(&mut peer, &encoded.to_be_bytes())?;
                let mut video = Header::new(Kind::Video, 0, seq);
                video.pts_us = pts;
                video.send(&mut peer, au)?;
            }
            Header::new(Kind::End, 0, 3).send(&mut peer, &[])?;
            Ok(())
        });
        let path = std::env::temp_dir().join(format!("{}.mp4", crate::session::unique()?));
        let rec = Recording::create(&path, 0, 25)?;
        rec.feed.audio(CLOCK, &[0x2a; 1920]);
        let extras = StreamExtras {
            record: Some(&rec.feed),
            ..Default::default()
        };
        let mut traces = Vec::new();
        let stats = stream_timed(
            &mut io,
            Config::default(),
            0,
            0,
            extras,
            |h, _, gop, t, _| {
                if gop.is_some() {
                    traces.push((h.pts_us, t.media_us, t.origin));
                }
                Ok(true)
            },
        )?;
        worker.join().unwrap()?;
        rec.finish()?;
        let bytes = std::fs::read(&path)?;
        std::fs::remove_file(path)?;
        assert_eq!(
            traces,
            [
                (83_333, CLOCK, None),
                (103_333, CLOCK + 20_000, None),
                (148_333, CLOCK + 65_000, None)
            ]
        );
        assert!(
            stats
                .summary("fixture", 0, 0)
                .contains("invalid_clock_samples=3")
        );
        assert!(bytes.windows(4).any(|w| w == b"ipcm"));
        assert!(bytes.windows(1920).any(|w| w == [0x2a; 1920]));
        Ok(())
    }

    #[test]
    fn baseline() -> Result<()> {
        let (s, valid, _) = stream_check(CONFIG, false)?;
        assert!(!valid && s.frames == 1 && s.waiting == 0);
        Ok(())
    }
    #[test]
    fn invalidation_retries_on_heartbeat() -> Result<()> {
        let (_, valid, attempts) = stream_check(CONFIG, true)?;
        assert_eq!(attempts, 2);
        assert!(!valid, "old frame still visible");
        Ok(())
    }
    #[test]
    fn unflagged_config_fps() -> Result<()> {
        let (s, _, _) = stream_check(0, false)?;
        assert_eq!(s.frames, 1);
        Ok(())
    }
    #[test]
    fn annexb_3byte_collision() -> Result<()> {
        let mut g = Gop::new(0)?;
        assert!(!g.push(
            Header::new(Kind::Video, 0, 0),
            &[0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 9]
        )?);
        let mut idr = vec![0, 0, 1, 0x65];
        idr.resize(361, 0xb8);
        assert!(g.push(Header::new(Kind::Video, 0, 1), &idr)?);
        Ok(())
    }
}
