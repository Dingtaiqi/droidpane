//! One device-wide playback mix per process. Its own authenticated deployment,
//! reader and cancellation scope keep denial, disconnection and back-pressure
//! independent of video. Neither the PCM nor a device's media titles are logged.
use crate::{adb::Adb, control, session::Session, telemetry::Clock};
use anyhow::{Result, ensure};
use droidlink_proto::audio::{PACKET_BYTES, PACKET_US, Stream};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default, Clone)]
pub struct Status(Arc<Mutex<Option<String>>>);
impl Status {
    fn set(&self, message: String) {
        eprintln!("{message}");
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
    }

    #[cfg(windows)]
    pub fn current(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

pub struct Receiver {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Receiver {
    pub fn spawn(
        adb: Adb,
        jar: Option<String>,
        status: Status,
        mut consume: impl FnMut(u64, Option<Instant>, &[u8]) + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::default());
        let local = stop.clone();
        let worker = thread::Builder::new().name("system-audio".into()).spawn(move || {
            control::scoped(local, || {
                let mut packets = 0u64;
                let mut discontinuities = 0u64;
                let mut previous = None;
                let mut timed = 0u64;
                let mut total_us = 0u128;
                let result = (|| -> Result<()> {
                    let mut session = Session::open(&adb, jar.as_deref())?;
                    let io = &mut session.io;
                    io.set_read_timeout(Some(Duration::from_secs(5)))?;
                    let clock = Clock::sync(io)?;
                    let mut stream = Stream::start(io)?;
                    let mut pcm = Vec::with_capacity(PACKET_BYTES);
                    status.set("Audio connected · 48 kHz stereo PCM16".into());
                    while !control::cancelled() {
                        let header = stream.read(io,&mut pcm)?;
                        ensure!(pcm.len() == PACKET_BYTES, "invalid stereo packet size");
                        let pts = header.pts_us;
                        if previous.is_some_and(|p| pts.saturating_sub(p).abs_diff(PACKET_US)>PACKET_US/2) {
                            discontinuities+=1;
                        }
                        previous = Some(pts);
                        let origin = clock.source_time(pts, pts, pts, clock.now());
                        if let Some(t) = origin {
                            timed+=1;
                            total_us+=t.elapsed().as_micros();
                        }
                        packets += 1;
                        consume(pts, origin, &pcm);
                    }
                    Ok(())
                })();
                if let Err(e) = result && !control::cancelled() {
                    status.set(format!("Audio unavailable · {e:#} · video continues"));
                }
                println!("audio_rx packets={packets} discontinuities={discontinuities} timed={timed} capture_to_host_mean_us={} bytes={}",
                    total_us / u128::from(timed.max(1)),packets*PACKET_BYTES as u64);
            });
        })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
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
