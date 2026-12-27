// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded asynchronous muxing. Consume only newly published compressed AUs,
//! upstream of decoder/mailbox drops. Disk stalls cannot delay the ADB reader.
//! Stop on queue exhaustion rather than silently creating a broken inter-frame
//! chain, and try to finalize the intact prefix even after an input error.
use crate::{
    mp4::{Format, Muxer},
    video::Geometry,
};
use anyhow::{Context, Result, ensure};
use droidlink_proto::gop::Gop;
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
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
    started: AtomicBool,
}

#[derive(Clone)]
struct Writer {
    tx: SyncSender<Packet>,
    limit: Arc<Limit>,
}
impl Writer {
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
        if self.tx.try_send(packet).is_err() {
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
        // A hotkey can attach midway through the previous GOP. Wait
        // for a complete IDR; a snapshot can contain multiple dependent AUs.
        if !self.limit.started.load(Ordering::Acquire) {
            if gop.first_seq() != gop.last_seq() {
                return;
            }
            *previous = None;
            self.limit.started.store(true, Ordering::Release);
        }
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

/// The reader holds this lock only to clone the channel handle. No file
/// operation, allocation of a video packet or worker join happens under it.
#[derive(Clone, Default)]
pub struct Feed(Arc<Mutex<Option<Writer>>>);
impl Feed {
    fn writer(&self) -> Option<Writer> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn replace(&self, next: Option<Writer>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }
    pub fn audio(&self, pts_us: u64, pcm: &[u8]) {
        if let Some(writer) = self.writer() {
            writer.audio(pts_us, pcm);
        }
    }
    pub fn video(
        &self,
        mode: Geometry,
        pts_us: u64,
        gop: &Gop,
        previous: &mut Option<(u32, usize)>,
    ) {
        if let Some(writer) = self.writer() {
            writer.video(mode, pts_us, gop, previous);
        }
    }
    #[cfg(test)]
    fn failed(&self) -> bool {
        self.writer().is_some_and(|w| w.failed())
    }
}

pub fn new_path(dir: &Path, display: u32) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    Ok(dir.join(format!(
        "display-{display}-{}.mp4",
        crate::session::unique()?
    )))
}

pub struct Recording {
    pub feed: Feed,
    job: Option<JoinHandle<Result<()>>>,
}
impl Recording {
    #[cfg(test)]
    pub fn create(path: &Path, codec: u32, fps: u32) -> Result<Self> {
        Self::open(path, codec, fps, Format::Mp4, true)
    }
    pub fn open(
        path: &Path,
        codec: u32,
        fps: u32,
        format: Format,
        audio_enabled: bool,
    ) -> Result<Self> {
        let file = File::create_new(path)
            .with_context(|| format!("create new recording {}", path.display()))?;
        let mut muxer = Muxer::open(file, codec, fps, format, audio_enabled).inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        })?;
        let (tx, rx) = mpsc::sync_channel::<Packet>(384);
        let limit = Arc::new(Limit::default());
        let count = limit.clone();
        let name = path.to_owned();
        let job = thread::Builder::new()
            .name("mp4".into())
            .spawn(move || {
                let mut frames = 0u64;
                let mut audio = 0u64;
                let mut error = None;
                while let Ok(Packet { kind, bytes }) = rx.recv() {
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
                crate::report!(
                    "mp4 finalized=true frames={frames} pcm_packets={audio} file={}",
                    name.display()
                );
                Ok(())
            })
            .inspect_err(|_| {
                let _ = std::fs::remove_file(path);
            })?;
        let feed = Feed::default();
        feed.replace(Some(Writer { tx, limit }));
        Ok(Self {
            feed,
            job: Some(job),
        })
    }

    pub fn finish(mut self) -> Result<()> {
        self.join()
    }
    fn end(&self) {
        if let Some(writer) = self.feed.writer() {
            writer.close();
            self.feed.replace(None);
        }
    }
    fn join(&mut self) -> Result<()> {
        if let Some(job) = self.job.take() {
            self.end();
            job.join()
                .map_err(|_| anyhow::anyhow!("recording thread panicked"))??;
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
    fn two_recorders_toggle_independently_and_restart_at_idr() -> Result<()> {
        let dir = std::env::temp_dir().join(crate::session::unique()?);
        let feeds = [Feed::default(), Feed::default()];
        let mut a = Recorder::new(feeds[0].clone());
        let mut b = Recorder::new(feeds[1].clone());
        let path = new_path(&dir, 42)?;
        let path_b = new_path(&dir, 43)?;
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("display-42-")
        );
        assert_ne!(path, path_b);
        let mut gop = Gop::new(0)?;
        let mut previous = [None; 2];
        let mode = Geometry {
            width: 640,
            height: 360,
            ..Default::default()
        };
        for (i, au) in [IDR, DELTA, IDR, DELTA, IDR, DELTA].iter().enumerate() {
            if i == 0 {
                b.start(Ok(path_b.clone()), 0, 30, Format::Fmp4, true);
            }
            if i == 1 {
                a.start(Ok(path.clone()), 0, 30, Format::Fmp4, true);
            }
            if i == 3 {
                a.stop();
            }
            assert!(gop.push(Header::new(Kind::Video, 2, i as u32), au)?);
            let pts = 1_000_000 + i as u64 * 33_333;
            for (n, feed) in feeds.iter().enumerate() {
                feed.audio(pts, &[0; 1920]);
                feed.video(mode, pts, &gop, &mut previous[n]);
            }
            if i == 1 {
                assert_eq!(a.poll().label(), "waiting_idr");
            }
            if i == 2 {
                assert_eq!(a.poll(), State::Active);
            }
            assert_eq!(b.poll(), State::Active);
        }
        a.finish()?;
        assert_eq!(a.poll(), State::Idle);
        b.finish()?;
        let first = std::fs::read(&path)?;
        assert!(first.windows(4).any(|bytes| bytes == b"moof"));
        assert!(std::fs::metadata(&path_b)?.len() > first.len() as u64);
        a.start(Ok(path.clone()), 0, 30, Format::Fmp4, true);
        assert_eq!(a.poll(), State::Failed);
        assert!(a.finish().is_err());
        assert_eq!(std::fs::read(&path)?, first);
        std::fs::remove_file(path)?;
        std::fs::remove_file(path_b)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn capture_is_nonblocking_and_stops_on_overflow() {
        let (tx, rx) = mpsc::sync_channel(1);
        let feed = Writer {
            tx,
            limit: Arc::default(),
        };
        feed.audio(0, &[0, 0, 0, 0]);
        feed.audio(1, &[1, 1, 1, 1]);
        assert!(feed.failed());
        assert_eq!(feed.limit.queued.load(Ordering::Acquire), 4);
        assert_eq!(rx.try_recv().unwrap().bytes, [0; 4]);
        feed.audio(2, &[2; 4]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn rejected_byte_reservation_marks_all_clones_without_blocking() {
        let (tx, rx) = mpsc::sync_channel(2);
        let feed = Writer {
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
        let feed = Writer {
            tx,
            limit: Arc::default(),
        };
        let mut gop = Gop::new(0)?;
        let mut previous = None;
        let mut sizes = vec![];
        for (i, au) in [IDR, DELTA, DELTA, IDR, DELTA].iter().enumerate() {
            assert!(gop.push(Header::new(Kind::Video, 2, i as u32), au)?);
            feed.video(Geometry::default(), i as u64, &gop, &mut previous);
            sizes.push(rx.try_recv()?.bytes.len());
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
        let observer = rec.feed.writer().unwrap().limit;
        assert!(rec.finish().is_err());
        assert!(observer.failed.load(Ordering::Acquire));
        assert!(!path.exists());
        std::fs::write(&path, b"existing")?;
        assert!(Recording::create(&path, 0, 60).is_err());
        assert_eq!(std::fs::read(&path)?, b"existing");
        std::fs::remove_file(path)?;
        Ok(())
    }
}

#[cfg(any(windows, test))]
mod control {
    use super::*;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum State {
        Idle,
        Waiting,
        Active,
        Stopping,
        Failed,
    }
    impl State {
        pub fn label(self) -> &'static str {
            match self {
                Self::Idle => "idle",
                Self::Waiting => "waiting_idr",
                Self::Active => "recording",
                Self::Stopping => "finalizing",
                Self::Failed => "failed",
            }
        }
    }
    /// One writer per display. A closing writer owns the channel drain,
    /// never the UI thread. Only a single pending finalizer is allowed.
    pub struct Recorder {
        feed: Feed,
        active: Option<Recording>,
        pending: Option<Recording>,
        error: Option<anyhow::Error>,
    }
    impl Recorder {
        pub fn new(feed: Feed) -> Self {
            Self {
                feed,
                active: None,
                pending: None,
                error: None,
            }
        }
        pub fn start(
            &mut self,
            path: Result<PathBuf>,
            codec: u32,
            fps: u32,
            format: Format,
            audio: bool,
        ) {
            if self.active.is_some() || self.pending.is_some() {
                return;
            }
            self.error = None;
            match path.and_then(|p| Recording::open(&p, codec, fps, format, audio)) {
                Ok(output) => {
                    self.feed.replace(output.feed.writer());
                    self.active = Some(output);
                }
                Err(e) => self.fail(e),
            }
        }
        fn fail(&mut self, e: anyhow::Error) {
            eprintln!("recording failed: {e:#}");
            self.error = Some(e);
        }
        pub fn stop(&mut self) {
            if let Some(rec) = self.active.take() {
                self.feed.replace(None);
                rec.end();
                self.pending = Some(rec);
            }
        }
        fn complete(&mut self) {
            if let Some(rec) = self.pending.take()
                && let Err(e) = rec.finish()
            {
                self.fail(e);
            }
        }
        pub fn poll(&mut self) -> State {
            if let Some(active) = self.active.as_ref() {
                if let Some(writer) = self.feed.writer()
                    && !writer.failed()
                    && active.job.as_ref().is_some_and(|w| !w.is_finished())
                {
                    return if writer.limit.started.load(Ordering::Acquire) {
                        State::Active
                    } else {
                        State::Waiting
                    };
                }
                self.stop();
                self.error = Some(anyhow::anyhow!("writer failed"));
            }
            if self
                .pending
                .as_ref()
                .and_then(|r| r.job.as_ref())
                .is_some_and(JoinHandle::is_finished)
            {
                self.complete();
            }
            if self.error.is_some() {
                State::Failed
            } else if self.pending.is_some() {
                State::Stopping
            } else {
                State::Idle
            }
        }
        pub fn finish(&mut self) -> Result<()> {
            self.stop();
            self.complete();
            if let Some(e) = self.error.take() {
                return Err(e);
            }
            Ok(())
        }
    }
    impl Drop for Recorder {
        fn drop(&mut self) {
            if let Err(e) = self.finish() {
                eprintln!("recording cleanup failed: {e:#}");
            }
        }
    }
}
#[cfg(any(windows, test))]
pub use control::{Recorder, State};
