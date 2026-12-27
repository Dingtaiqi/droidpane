// SPDX-License-Identifier: MIT OR Apache-2.0
//! Checkpoint a media prefix without rewriting the movie header. The
//! uncommitted suffix is a free box extending to EOF. Publish its moof
//! header only after the complete mdat and metadata have reached storage.
use super::{Frame, Muxer, PCM_BYTES, audio_ticks, index};
use anyhow::{Context, Result, ensure};
use std::io::{Seek, SeekFrom, Write};

pub(super) struct Fragments {
    pub video: Vec<u8>,
    pub pcm: Vec<u8>,
    pub audio_enabled: bool,
    pub video_time: u64,
    pub audio_time: u32,
    pub sequence: u32,
    writing: bool,
}
impl Fragments {
    pub fn new(audio_enabled: bool) -> Self {
        Self {
            video: Vec::new(),
            pcm: Vec::new(),
            audio_enabled,
            video_time: 0,
            audio_time: 0,
            sequence: 1,
            writing: false,
        }
    }

    // Timestamp resets cannot defer checkpointing or grow memory forever.
    pub fn due(&self, frames: &[Frame]) -> bool {
        !frames.is_empty()
            && (frames.len() >= 120
                || self.video.len() >= 8 << 20
                || frames.iter().map(|s| u64::from(s.duration)).sum::<u64>() >= 500_000)
    }
}

impl Muxer {
    pub(super) fn checkpoint(&mut self, last: bool) -> Result<()> {
        let f = self.fragments.as_ref().context("missing fragment")?;
        ensure!(!f.writing, "previous fragment write failed");
        let duration = self
            .frames
            .iter()
            .map(|s| u64::from(s.duration))
            .sum::<u64>();
        let end = f
            .video_time
            .checked_add(duration)
            .context("video time overflow")?;
        let limit = audio_ticks(end.saturating_sub(self.audio.delay_us));
        let samples =
            (limit.min(u64::from(self.audio.samples)) as u32).saturating_sub(f.audio_time);
        let n = samples as usize * PCM_BYTES as usize;
        ensure!(n <= f.pcm.len(), "incomplete buffered audio");
        let moof = index::moof(self, samples)?;
        let f = self.fragments.as_mut().unwrap();
        let size = u32::try_from(8 + f.video.len() + n)?;
        f.writing = true;
        let mark = self.file.stream_position()?;
        self.file.write_all(b"\0\0\0\0free")?;
        self.file.write_all(&moof[8..])?;
        self.file.write_all(&size.to_be_bytes())?;
        self.file.write_all(b"mdat")?;
        self.file.write_all(&f.video)?;
        self.file.write_all(&f.pcm[..n])?;
        self.file.flush()?;
        self.file.get_ref().sync_data()?;
        self.file.seek(SeekFrom::Start(mark))?;
        self.file.write_all(&moof[..8])?;
        self.file.flush()?;
        self.file.get_ref().sync_data()?;
        self.file.seek(SeekFrom::End(0))?;
        f.writing = false;
        eprintln!(
            "fmp4 committed={} video_end_us={end} frames={} audio_frames={samples} final={last}",
            f.sequence,
            self.frames.len()
        );
        f.video_time = end;
        f.audio_time += samples;
        f.sequence = f
            .sequence
            .checked_add(1)
            .context("fragment sequence exhausted")?;
        self.frames.clear();
        f.video.clear();
        f.pcm.drain(..n);
        Ok(())
    }
}
