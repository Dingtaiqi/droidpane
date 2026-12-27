// SPDX-License-Identifier: MIT OR Apache-2.0
//! ISO BMFF recording. Classic files keep an index until finalization.
//! Fragmented files checkpoint bounded groups of samples as they arrive.
//! The live encoder requests zero B frames, so decode and presentation order
//! coincide and every video sample has its own nonzero decode duration.
mod config;
mod fragment;
mod index;
use fragment::Fragments;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use config::Description;
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufWriter, Seek, SeekFrom, Write},
};

const VIDEO_HZ: u32 = 1_000_000;
const AUDIO_HZ: u32 = 48_000;
const PCM_BYTES: u32 = 4;
const PACKET_BYTES: usize = (AUDIO_HZ / 100 * PCM_BYTES) as usize;
const PRE_ROLL: usize = 200; // two seconds when the audio agent starts first

struct Frame {
    offset: u64,
    size: u32,
    duration: u32,
    description: u32,
    key: bool,
}

struct Chunk {
    offset: u64,
    samples: u32,
}

#[derive(Default)]
struct Pcm {
    delay_us: u64,
    samples: u32,
    chunks: Vec<Chunk>,
}

fn audio_ticks(us: u64) -> u64 {
    ((u128::from(us) * u128::from(AUDIO_HZ) + u128::from(VIDEO_HZ / 2)) / u128::from(VIDEO_HZ))
        as u64
}
fn pcm_us(samples: u32) -> u64 {
    (u64::from(samples) * u64::from(VIDEO_HZ)).div_ceil(u64::from(AUDIO_HZ))
}
impl Pcm {
    fn trim(&mut self, end_us: u64) {
        // A final audio callback can race with the last video mailbox update.
        let available = u128::from(end_us.saturating_sub(self.delay_us));
        let limit = (available * u128::from(AUDIO_HZ) / u128::from(VIDEO_HZ))
            .min(u128::from(self.samples)) as u32;
        let mut extra = self.samples - limit;
        while extra > 0 {
            let last = self.chunks.last_mut().expect("nonempty PCM track");
            let n = extra.min(last.samples);
            last.samples -= n;
            extra -= n;
            if last.samples == 0 {
                self.chunks.pop();
            }
        }
        self.samples = limit;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Mp4,
    Fmp4,
}
impl std::str::FromStr for Format {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "mp4" => Ok(Self::Mp4),
            "fmp4" => Ok(Self::Fmp4),
            _ => anyhow::bail!("recording format must be mp4 or fmp4"),
        }
    }
}
pub struct Muxer {
    fragments: Option<Fragments>,
    file: BufWriter<File>,
    hevc: bool,
    nominal: u32,
    mdat: u64,
    position: u64,
    sample: Vec<u8>,
    descriptions: Vec<Description>,
    frames: Vec<Frame>,
    first_pts: u64,
    last_pts: u64,
    audio: Pcm,
    early: VecDeque<(u64, Vec<u8>)>,
    audio_ended: bool,
}

impl Muxer {
    #[cfg(test)]
    pub fn new(file: File, codec: u32, fps: u32) -> Result<Self> {
        Self::open(file, codec, fps, Format::Mp4, false)
    }
    pub fn open(file: File, codec: u32, fps: u32, format: Format, audio: bool) -> Result<Self> {
        ensure!(
            codec <= 1 && (1..=240).contains(&fps),
            "invalid MP4 codec or frame rate"
        );
        ensure!(file.metadata()?.len() == 0, "MP4 output must be empty");
        let mut file = BufWriter::with_capacity(256 << 10, file);
        let fragmented = format == Format::Fmp4;
        let ftyp = index::ftyp(codec == 1, fragmented)?;
        file.write_all(&ftyp)?;
        let mdat = ftyp.len() as u64;
        if !fragmented {
            file.write_all(&1u32.to_be_bytes())?;
            file.write_all(b"mdat")?;
            file.write_all(&0u64.to_be_bytes())?;
        }
        Ok(Self {
            fragments: fragmented.then(|| Fragments::new(audio)),
            file,
            hevc: codec == 1,
            nominal: (VIDEO_HZ + fps / 2) / fps,
            mdat,
            position: mdat + 16,
            sample: Vec::new(),
            descriptions: Vec::new(),
            frames: Vec::new(),
            first_pts: 0,
            last_pts: 0,
            audio: Pcm::default(),
            early: VecDeque::new(),
            audio_ended: false,
        })
    }

    pub fn video(&mut self, pts_us: u64, width: u32, height: u32, annex_b: &[u8]) -> Result<()> {
        ensure!(width > 0 && height > 0, "empty MP4 picture");
        let (width, height) = (u16::try_from(width)?, u16::try_from(height)?);
        ensure!(
            self.frames.len() < u32::MAX as usize,
            "MP4 video index exhausted"
        );
        let config = config::convert(
            self.hevc,
            annex_b,
            &mut self.sample,
            self.fragments.is_some(),
        )?;
        let key = config.is_some();
        let description = if let Some(config) = config {
            let next = Description {
                width,
                height,
                config,
            };
            if self.fragments.is_some() {
                // In-band parameter sets allow decoder changes without
                // seeking back to patch an already durable movie header.
                if self.descriptions.is_empty() {
                    self.descriptions.push(next);
                } else {
                    self.descriptions[0] = next;
                }
                1
            } else if let Some(i) = self.descriptions.iter().position(|d| *d == next) {
                i as u32 + 1
            } else {
                let n = u32::try_from(self.descriptions.len() + 1)?;
                self.descriptions.push(next);
                n
            }
        } else {
            let n = self
                .frames
                .last()
                .context("video does not start at an IDR")?
                .description;
            let entry = &self.descriptions[n as usize - 1];
            ensure!(
                (width, height) == (entry.width, entry.height),
                "geometry changed without IDR"
            );
            n
        };
        let size = u32::try_from(self.sample.len())?;

        if let Some(last) = self.frames.last_mut() {
            // A restarted codec can repeat or reset PTS. Do not manufacture
            // an enormous unsigned delta or a zero-duration video sample.
            if let Some(delta) = pts_us.checked_sub(self.last_pts)
                && let Ok(duration @ 1..) = u32::try_from(delta)
            {
                last.duration = duration;
            }
        } else {
            self.first_pts = pts_us;
            if self.fragments.is_some() {
                self.file.write_all(&index::movie(self, 0)?)?;
            }
        }
        if let Some(f) = &self.fragments {
            if f.due(&self.frames) {
                self.checkpoint(false)?;
            }
            let f = self.fragments.as_mut().unwrap();
            f.video.extend_from_slice(&self.sample);
        } else {
            self.file.write_all(&self.sample)?;
        }
        self.last_pts = pts_us;
        self.frames.push(Frame {
            offset: self.position,
            size,
            duration: self.nominal,
            description,
            key,
        });
        self.position += u64::from(size);
        while let Some((time, pcm)) = self.early.pop_front() {
            self.audio(time, &pcm)?;
        }
        Ok(())
    }

    pub fn audio(&mut self, pts_us: u64, pcm: &[u8]) -> Result<()> {
        ensure!(pcm.len() == PACKET_BYTES, "expected 10 ms stereo PCM16");
        if self.audio_ended {
            return Ok(());
        }
        if self.frames.is_empty() {
            if self.early.len() == PRE_ROLL {
                self.early.pop_front();
            }
            self.early.push_back((pts_us, pcm.to_vec()));
            return Ok(());
        }
        // Use Android monotonic timestamps, never host callback arrival order.
        // Discard pre-roll outside the video interval to whole stereo frames.
        let skip = audio_ticks(self.first_pts.saturating_sub(pts_us));
        if skip >= u64::from(AUDIO_HZ / 100) {
            return Ok(());
        }
        let pcm = &pcm[skip as usize * PCM_BYTES as usize..];
        let elapsed = pts_us.saturating_sub(self.first_pts);
        if self.audio.samples == 0 {
            self.audio.delay_us = elapsed;
        }
        let expected = audio_ticks(elapsed.saturating_sub(self.audio.delay_us));
        let written = u64::from(self.audio.samples);
        // Keep the PCM byte stream intact across normal timestamp jitter.
        // Correct a discontinuity over 20 ms at stereo-frame granularity.
        const JITTER: u64 = (AUDIO_HZ / 50) as u64;
        let late = expected.saturating_sub(written);
        let early = written.saturating_sub(expected);
        if late > JITTER {
            // Bound work irrespective of the device timestamp. A very large
            // gap ends this optional track rather than queuing unbounded zeros.
            if late > u64::from(AUDIO_HZ) * 5 {
                self.audio_ended = true;
                eprintln!("mp4 audio gap exceeds 5 seconds, ending PCM track");
                return Ok(());
            }
            let zeros = [0; 8192];
            let mut left = late as usize * PCM_BYTES as usize;
            while left != 0 {
                let n = left.min(zeros.len());
                self.write_pcm(&zeros[..n])?;
                left -= n;
            }
        } else if early > JITTER {
            // More than two packets ahead of the source. The entire new
            // packet overlaps previously recorded PCM.
            return Ok(());
        }
        self.write_pcm(pcm)
    }

    fn write_pcm(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let frames = u32::try_from(data.len())? / PCM_BYTES;
        let track = &mut self.audio;
        let samples = track
            .samples
            .checked_add(frames)
            .context("MP4 PCM sample count exceeds 32 bits")?;
        if let Some(f) = &mut self.fragments {
            ensure!(f.audio_enabled, "PCM supplied to video-only recording");
            ensure!(
                f.pcm.len() + data.len() <= (AUDIO_HZ * PCM_BYTES * 6) as usize,
                "video stalled, PCM exceeded fragment bound"
            );
            f.pcm.extend_from_slice(data);
            track.samples = samples;
            return Ok(());
        }
        self.file.write_all(data)?;
        if let Some(last) = track.chunks.last_mut()
            && last.offset + u64::from(last.samples) * u64::from(PCM_BYTES) == self.position
            && last.samples + frames <= AUDIO_HZ
        {
            last.samples += frames;
        } else {
            track.chunks.push(Chunk {
                offset: self.position,
                samples: frames,
            });
        }
        track.samples = samples;
        self.position += data.len() as u64;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        ensure!(!self.frames.is_empty(), "no video samples to finalize");
        if self.fragments.is_some() {
            return self.checkpoint(true);
        }
        let duration = self.frames.iter().map(|s| u64::from(s.duration)).sum();
        self.audio.trim(duration);
        let moov = index::movie(&self, duration)?;
        self.file.write_all(&moov)?;
        self.file.seek(SeekFrom::Start(self.mdat + 8))?;
        self.file
            .write_all(&(self.position - self.mdat).to_be_bytes())?;
        self.file.flush()?;
        self.file.get_ref().sync_data()?;
        Ok(())
    }
}
