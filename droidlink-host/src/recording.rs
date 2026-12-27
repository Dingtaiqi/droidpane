// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded asynchronous muxing. Consume only newly published compressed AUs,
//! upstream of decoder/mailbox drops. Disk stalls cannot delay the ADB reader.
//! Stop on queue exhaustion rather than silently creating a broken inter-frame
//! chain, and try to finalize the intact prefix even after an input error.
use crate::{mp4::Muxer, video::Geometry};
use anyhow::{Context, Result, ensure};
use droidlink_proto::gop::Gop;
use std::{
    fs::File,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
};

const MAX_QUEUE: usize = 32 << 20;
enum Data {
    Video(Geometry, u64),
    Audio(u64),
}
struct Packet {
    kind: Data,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Limit {
    queued: AtomicUsize,
    // Sticky across all feed clones. A worker error must be visible even if
    // the stream never produces another access unit.
    failed: AtomicBool,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct Feed {
    tx: SyncSender<Option<Packet>>,
    limit: Arc<Limit>,
}
impl Feed {
    pub fn failed(&self) -> bool {
        self.limit.failed.load(Ordering::Acquire)
    }

    fn send(&self, kind: Data, bytes: &[u8]) {
        let l = &self.limit;
        if l.closed.load(Ordering::Acquire) || self.failed() {
            return;
        }
        if l.queued
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(bytes.len()).filter(|&n| n <= MAX_QUEUE)
            })
            .is_err()
        {
            self.fail();
            return;
        }
        let packet = Packet {
            kind,
            bytes: bytes.to_vec(),
        };
        if self.tx.try_send(Some(packet)).is_err() {
            l.queued.fetch_sub(bytes.len(), Ordering::AcqRel);
            if !l.closed.load(Ordering::Acquire) {
                self.fail();
            }
        }
    }

    fn fail(&self) {
        if !self.limit.failed.swap(true, Ordering::AcqRel) {
            eprintln!("Recording stopped: muxer failed or queue exceeded its bound");
        }
    }

    pub fn audio(&self, pts_us: u64, pcm: &[u8]) {
        self.send(Data::Audio(pts_us), pcm);
    }

    /// The GOP buffer is normalized to Annex B. Beginning a new epoch with
    /// the entire prefix supplies parameter sets immediately before each IDR.
    pub fn video(
        &self,
        mode: Geometry,
        pts_us: u64,
        gop: &Gop,
        previous: &mut Option<(u32, usize)>,
    ) {
        let bytes = gop.bytes();
        let off = match *previous {
            Some((first, len)) if first == gop.first_seq() && len < bytes.len() => len,
            _ => 0,
        };
        *previous = Some((gop.first_seq(), bytes.len()));
        self.send(Data::Video(mode, pts_us), &bytes[off..]);
    }

    pub fn close(&self) {
        self.limit.closed.store(true, Ordering::Release);
    }
}

pub struct Recording {
    pub feed: Feed,
    job: Option<JoinHandle<Result<()>>>,
}
impl Recording {
    pub fn create(path: &Path, codec: u32, fps: u32) -> Result<Self> {
        let file = File::create_new(path)
            .with_context(|| format!("create new recording {}", path.display()))?;
        let mut muxer = Muxer::new(file, codec, fps)?;
        let (tx, rx) = mpsc::sync_channel::<Option<Packet>>(384);
        let limit = Arc::new(Limit::default());
        let count = limit.clone();
        let name = path.to_owned();
        let job = thread::Builder::new().name("mp4".into()).spawn(move || {
            let mut frames = 0u64;
            let mut audio = 0u64;
            let mut error = None;
            while let Ok(Some(Packet { kind, bytes })) = rx.recv() {
                count.queued.fetch_sub(bytes.len(), Ordering::AcqRel);
                let result = match kind {
                    Data::Video(g, pts) => muxer
                        .video(pts, g.width, g.height, &bytes)
                        .inspect(|()| frames += 1),
                    Data::Audio(pts) => muxer.audio(pts, &bytes).inspect(|()| audio += 1),
                };
                if let Err(e) = result {
                    count.failed.store(true, Ordering::Release);
                    eprintln!("recording sample error: {e:#}");
                    error = Some(e);
                    break;
                }
            }
            let result = muxer
                .finish()
                .inspect_err(|_| count.failed.store(true, Ordering::Release));
            if frames == 0 {
                // create_new guarantees ownership. Never leave a misleading
                // empty MP4 after an agent launch or permission failure.
                let _ = std::fs::remove_file(&name);
            }
            if let Some(e) = error {
                return Err(e);
            }
            result?;
            ensure!(frames > 0, "recording contains no decodable video");
            ensure!(
                !count.failed.load(Ordering::Acquire),
                "recording truncated (writer queue full)"
            );
            println!(
                "mp4 finalized=true frames={frames} pcm_packets={audio} file={}",
                name.display()
            );
            Ok(())
        })?;
        Ok(Self {
            feed: Feed { tx, limit },
            job: Some(job),
        })
    }

    pub fn finish(mut self) -> Result<()> {
        self.join()
    }
    fn join(&mut self) -> Result<()> {
        if let Some(job) = self.job.take() {
            self.feed.close();
            let _ = self.feed.tx.send(None);
            job.join().map_err(|_| {
                self.feed.limit.failed.store(true, Ordering::Release);
                anyhow::anyhow!("recording thread panicked")
            })??;
        }
        Ok(())
    }
}
impl Drop for Recording {
    fn drop(&mut self) {
        if let Err(e) = self.join() {
            eprintln!("recording finalize: {e:#}");
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use droidlink_proto::{Header, Kind};
    const IDR: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x64, 0, 40, 0xac, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 10,
    ];
    const DELTA: &[u8] = &[0, 0, 1, 0x61, 11];

    #[test]
    fn capture_is_nonblocking_and_stops_on_overflow() {
        let (tx, rx) = mpsc::sync_channel(1);
        let feed = Feed {
            tx,
            limit: Arc::default(),
        };
        feed.audio(0, &[0, 0, 0, 0]);
        feed.audio(1, &[1, 1, 1, 1]);
        assert!(feed.failed());
        assert_eq!(feed.limit.queued.load(Ordering::Acquire), 4);
        assert_eq!(rx.try_recv().unwrap().unwrap().bytes, [0; 4]);
        feed.audio(2, &[2; 4]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn rejected_byte_reservation_marks_all_clones_without_blocking() {
        let (tx, rx) = mpsc::sync_channel(2);
        let feed = Feed {
            tx,
            limit: Arc::default(),
        };
        let reader = feed.clone();
        feed.limit.queued.store(MAX_QUEUE, Ordering::Release);
        feed.audio(0, &[0; 4]);
        assert!(reader.failed());
        assert_eq!(reader.limit.queued.load(Ordering::Acquire), MAX_QUEUE);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn sample_failure_is_visible_before_finish_without_another_send() -> Result<()> {
        let path = std::env::temp_dir().join(format!("{}.mp4", crate::session::unique()?));
        let rec = Recording::create(&path, 0, 60)?;
        let observer = rec.feed.clone();
        assert!(!observer.failed());
        rec.feed.audio(0, &[0; 4]); // Counted as an error by the real muxer.
        let start = std::time::Instant::now();
        while !observer.failed() && start.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(observer.failed(), "writer failure not propagated");
        let error = rec.finish().unwrap_err().to_string();
        assert!(
            error.contains("10 ms stereo PCM16"),
            "unexpected error: {error}"
        );
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn gop_deltas_are_not_duplicated_and_closed_feed_ignores_late_pcm() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(8);
        let feed = Feed {
            tx,
            limit: Arc::default(),
        };
        let mut gop = Gop::new(0)?;
        let mut previous = None;
        let mut sizes = vec![];
        for (i, au) in [IDR, DELTA, DELTA, IDR, DELTA].iter().enumerate() {
            assert!(gop.push(Header::new(Kind::Video, 2, i as u32), au)?);
            feed.video(Geometry::default(), i as u64, &gop, &mut previous);
            sizes.push(rx.try_recv()?.unwrap().bytes.len());
        }
        assert!(sizes[0] > 6);
        assert_eq!(sizes, [sizes[0], 6, 6, sizes[0], 6]);
        feed.close();
        feed.audio(6, &[0; 1920]);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn empty_capture_cleans_up_and_never_overwrites() -> Result<()> {
        let path = std::env::temp_dir().join(format!("{}.mp4", crate::session::unique()?));
        let rec = Recording::create(&path, 0, 60)?;
        assert!(Recording::create(&path, 0, 30).is_err());
        let observer = rec.feed.clone();
        assert!(rec.finish().is_err());
        assert!(observer.failed());
        assert!(!path.exists());
        std::fs::write(&path, b"existing")?;
        assert!(Recording::create(&path, 0, 60).is_err());
        assert_eq!(std::fs::read(&path)?, b"existing");
        std::fs::remove_file(path)?;
        Ok(())
    }
}
