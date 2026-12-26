use anyhow::{Result, ensure};
use droidlink_proto::{CONFIG, Header, Kind};
#[cfg(windows)]
use std::io::{self, Write};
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

#[derive(Default)]
pub struct Stats {
    pub bytes: u64,
    pub frames: u32,
    pub packets: u32,
    pub dropped: u32,
    pub elapsed: f64,
}
impl Stats {
    pub fn summary(&self, mode: &str, display: u32, rtt: u128) -> String {
        format!(
            "{mode} display={display} packets={} frames={} bytes={} seconds={:.6} fps={:.2} MBps={:.3} ping_rtt_us={rtt} shm_skipped={}",
            self.packets,
            self.frames,
            self.bytes,
            self.elapsed,
            self.frames as f64 / self.elapsed,
            self.bytes as f64 / self.elapsed / 1e6,
            self.dropped
        )
    }
}
pub fn stream(
    io: &mut TcpStream,
    cfg: Config,
    mut sink: impl FnMut(Header, &[u8]) -> Result<bool>,
) -> Result<Stats> {
    let mut stats = Stats::default();
    let mut data = vec![];
    let start = Instant::now();
    Header::new(Kind::Stream, cfg.display, 0).send(io, &cfg.encode()?)?;
    loop {
        let h = Header::receive(io, &mut data)?;
        if h.kind == Kind::End {
            h.expect(Kind::End, cfg.display, stats.packets)?;
            break;
        }
        h.expect(Kind::Video, cfg.display, stats.packets)?;
        if !sink(h, &data)? {
            stats.dropped += 1;
        }
        stats.bytes += data.len() as u64;
        stats.frames += u32::from(h.flags & CONFIG == 0);
        stats.packets = stats
            .packets
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("too many frames"))?;
    }
    stats.elapsed = start.elapsed().as_secs_f64();
    ensure!(stats.frames > 0, "no encoded frames");
    Ok(stats)
}
pub fn real(io: &mut TcpStream, cfg: Config, rtt: u128) -> Result<String> {
    #[cfg(windows)]
    let mut publisher = crate::mapping::Publisher::new(cfg.display)?;
    #[cfg(windows)]
    {
        println!("mapping={}", publisher.name);
        io::stdout().flush()?;
    }
    let stats = stream(io, cfg, |_h, _data| {
        #[cfg(windows)]
        return publisher.publish(_h, [cfg.width, cfg.height, cfg.codec], _data);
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
