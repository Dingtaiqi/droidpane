use crate::telemetry::{Clock, Telemetry};
use anyhow::{Result, ensure};
use droidlink_proto::{CONFIG, Header, Kind, gop::Gop};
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
                && (1..=600).contains(&self.seconds)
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
    mut sink: impl FnMut(Header, Geometry, Option<&Gop>) -> Result<bool>,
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
    let mut screens = Displays::default();
    let mut gop = Gop::new(cfg.codec)?;
    let mut data = vec![];
    let start = Instant::now();
    let mut reported = start;
    Header::new(Kind::Stream, cfg.display, 0).send(io, &cfg.encode()?)?;
    loop {
        crate::control::active()?;
        let marker = Header::receive(io, &mut data)?;
        stats.elapsed = start.elapsed().as_secs_f64();
        if reported.elapsed() >= Duration::from_secs(1) {
            eprintln!("{}", stats.summary("live", cfg.display, rtt));
            reported = Instant::now();
        }
        match marker.kind {
            Kind::Display => {
                screens.update(marker, &data)?;
                if marker.display == cfg.display {
                    gop.reset();
                    sink(
                        marker,
                        screens
                            .active
                            .get(&cfg.display)
                            .copied()
                            .unwrap_or_default(),
                        None,
                    )?;
                }
                continue;
            }
            Kind::Pong => {
                marker.expect(Kind::Pong, cfg.display, stats.packets)?;
                continue;
            }
            Kind::End => {
                marker.expect(Kind::End, cfg.display, stats.packets)?;
                break;
            }
            _ => marker.expect(Kind::Stamp, cfg.display, stats.packets)?,
        }
        let mode = *screens
            .active
            .get(&cfg.display)
            .ok_or_else(|| anyhow::anyhow!("video from inactive display"))?;
        let encoded = u64::from_be_bytes(data.as_slice().try_into()?);
        let h = Header::receive(io, &mut data)?;
        let received = stats.metrics.clock.now();
        h.expect(Kind::Video, cfg.display, stats.packets)?;
        let ready = gop.push(h, &data)?;
        let mut published = false;
        if ready {
            published = sink(h, mode, Some(&gop))?;
            if published {
                stats.published += 1;
            } else {
                stats.dropped += 1;
            }
        } else if h.flags & CONFIG != 0 {
            sink(h, mode, None)?;
        } else {
            stats.waiting += 1;
        }
        stats.bytes += data.len() as u64;
        if h.flags & CONFIG == 0 || ready {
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
pub fn real(io: &mut TcpStream, cfg: Config, rtt: u128) -> Result<String> {
    #[cfg(windows)]
    let mut publisher = crate::mapping::Publisher::new(cfg.display, cfg.codec)?;
    #[cfg(windows)]
    {
        println!("mapping={}", publisher.name);
        io::stdout().flush()?;
    }
    let stats = stream(io, cfg, rtt, |_h, _mode, _gop| {
        #[cfg(windows)]
        return publisher.publish(_h, _mode, _gop);
        #[cfg(not(windows))]
        Ok(true)
    })?;
    Ok(stats.summary("hardware-stream", cfg.display, rtt))
}
#[cfg(test)]
mod tests {
    use super::*;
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
