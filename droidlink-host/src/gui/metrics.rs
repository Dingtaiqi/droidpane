// SPDX-License-Identifier: MIT OR Apache-2.0
//! JSON Lines emitted on a single writer thread. Every string in the
//! schema is chosen from a fixed vocabulary, never from device or file data.
use crate::recording::State;
use anyhow::{Result, ensure};
use droidlink_proto::audio::Mode;
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::mpsc::{self, SyncSender},
    thread::{self, JoinHandle},
};

#[derive(Clone, Copy)]
pub enum Event {
    Sample,
    Recording,
    Profile,
    Closed,
}
impl Event {
    fn label(self) -> &'static str {
        match self {
            Self::Sample => "sample",
            Self::Recording => "recording",
            Self::Profile => "profile",
            Self::Closed => "closed",
        }
    }
}
pub struct Sample {
    pub event: Event,
    pub display: u32,
    pub elapsed_ms: u64,
    pub frames: u64,
    pub dropped: u64,
    pub sync_skipped: u64,
    pub rate_milli: u64,
    pub video_kbps: u64,
    pub generation: u32,
    pub profile: u8,
    pub rejected: u8,
    pub recording: State,
    pub mode: Option<Mode>,
    pub audio: Option<[u64; 5]>,
}
impl Sample {
    fn line(&self, mut w: impl Write) -> io::Result<()> {
        let audio = if let Some([underruns, missing, jitter, target, skew]) = self.audio {
            format!(
                r#"{{"underruns":{underruns},"missing_frames":{missing},"jitter_p95_us":{jitter},"target_us":{target},"av_abs_mean_us":{skew}}}"#
            )
        } else {
            String::from("null")
        };
        writeln!(
            w,
            r#"{{"schema":1,"event":"{}","display":{},"elapsed_ms":{},"frames":{},"mailbox_drops":{},"sync_skipped":{},"fps_milli":{},"video_kbps":{},"generation":{},"profile":{},"rejected_profile":{},"recording":"{}","audio_mode":"{}","audio":{audio}}}"#,
            self.event.label(),
            self.display,
            self.elapsed_ms,
            self.frames,
            self.dropped,
            self.sync_skipped,
            self.rate_milli,
            self.video_kbps,
            self.generation,
            self.profile,
            self.rejected,
            self.recording.label(),
            self.mode.map_or("off", Mode::label)
        )
    }
}

#[derive(Clone, Default)]
pub struct Sink(Option<SyncSender<Sample>>);
impl Sink {
    pub fn send(&self, s: Sample) -> Result<()> {
        if let Some(tx) = &self.0 {
            ensure!(
                tx.try_send(s).is_ok(),
                "telemetry writer stopped or queue full"
            );
        }
        Ok(())
    }
}
pub struct Writer(JoinHandle<io::Result<()>>);
impl Writer {
    pub fn open(path: &Path) -> Result<(Sink, Self)> {
        let mut out: Box<dyn Write + Send> = if path == Path::new("-") {
            crate::telemetry::reserve_stdout();
            Box::new(io::stdout())
        } else {
            Box::new(File::create_new(path)?)
        };
        let (tx, rx) = mpsc::sync_channel::<Sample>(256);
        let job = thread::Builder::new()
            .name("metrics-json".into())
            .spawn(move || {
                while let Ok(sample) = rx.recv() {
                    sample.line(&mut out)?;
                    out.flush()?;
                }
                Ok(())
            })?;
        Ok((Sink(Some(tx)), Self(job)))
    }
    pub fn finish(self) -> Result<()> {
        self.0
            .join()
            .map_err(|_| anyhow::anyhow!("telemetry writer panicked"))??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_lines_and_failure_states_are_preserved() -> Result<()> {
        let path = std::env::temp_dir().join(format!("{}.jsonl", crate::session::unique()?));
        let (sink, worker) = Writer::open(&path)?;
        assert!(Writer::open(&path).is_err());
        for (display, event, recording) in [
            (0, Event::Sample, State::Idle),
            (1, Event::Recording, State::Failed),
            (2, Event::Profile, State::Waiting),
            (3, Event::Closed, State::Idle),
        ] {
            sink.send(Sample {
                display,
                event,
                elapsed_ms: 100,
                frames: 12,
                dropped: 1,
                sync_skipped: 2,
                rate_milli: 60000,
                video_kbps: 4000,
                generation: 1,
                profile: 2,
                rejected: 0,
                recording,
                mode: Some(Mode::Adaptive),
                audio: (display < 2).then_some([1, 2, 3, 4, 5]),
            })?;
        }
        drop(sink);
        worker.finish()?;
        let data = std::fs::read_to_string(&path)?;
        std::fs::remove_file(path)?;
        assert_eq!(data.lines().count(), 4);
        let failed = data.lines().nth(1).unwrap();
        assert!(failed.contains(r#""event":"recording","display":1"#));
        assert!(failed.contains(r#""recording":"failed","audio_mode":"adaptive""#));
        assert!(failed.ends_with(r#""av_abs_mean_us":5}}"#));
        assert!(data.lines().last().unwrap().ends_with(r#""audio":null}"#));
        Ok(())
    }
}
