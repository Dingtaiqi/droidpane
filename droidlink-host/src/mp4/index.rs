// SPDX-License-Identifier: MIT OR Apache-2.0
//! Index generation is deferred until all sample offsets and timestamps are
//! known. Both movie and media headers use version 1 for 64-bit durations.
use super::{AUDIO_HZ, Description, Muxer, PCM_BYTES, VIDEO_HZ, pcm_us};
use anyhow::{Context, Result};

type Tag = &'static [u8; 4];

#[derive(Default)]
struct Boxes(Vec<u8>);
impl Boxes {
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn u16(&mut self, n: u16) {
        self.bytes(&n.to_be_bytes());
    }
    fn u32(&mut self, n: u32) {
        self.bytes(&n.to_be_bytes());
    }
    fn u64(&mut self, n: u64) {
        self.bytes(&n.to_be_bytes());
    }
    fn count(&mut self, n: usize) -> Result<()> {
        self.u32(u32::try_from(n)?);
        Ok(())
    }
    fn atom(&mut self, tag: Tag, fill: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let pos = self.0.len();
        self.u32(0);
        self.bytes(tag);
        fill(self)?;
        let size = u32::try_from(self.0.len() - pos).context("MP4 metadata box too large")?;
        self.0[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
        Ok(())
    }
    fn full(
        &mut self,
        tag: Tag,
        version_flags: u32,
        fill: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        self.atom(tag, |b| {
            b.u32(version_flags);
            fill(b)
        })
    }
    fn matrix(&mut self) {
        for v in [1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30] {
            self.u32(v);
        }
    }
    fn timing(&mut self, scale: u32, duration: u64) {
        self.bytes(&[0; 16]); // creation and modification time
        self.u32(scale);
        self.u64(duration);
    }
    fn data_reference(&mut self) -> Result<()> {
        self.atom(b"dinf", |b| {
            b.full(b"dref", 0, |b| {
                b.u32(1);
                b.full(b"url ", 1, |_| Ok(()))
            })
        })
    }
}

pub(super) fn ftyp(hevc: bool, fragmented: bool) -> Result<Vec<u8>> {
    let mut b = Boxes::default();
    b.atom(b"ftyp", |b| {
        b.bytes(b"isom");
        b.u32(0x200);
        b.bytes(b"isomiso6mp41");
        b.bytes(entry_tag(hevc, fragmented));
        Ok(())
    })?;
    Ok(b.0)
}
pub(super) fn movie(m: &Muxer, duration: u64) -> Result<Vec<u8>> {
    let mut b = Boxes::default();
    let has_audio = m
        .fragments
        .as_ref()
        .map_or(m.audio.samples != 0, |f| f.audio_enabled);
    b.atom(b"moov", |b| {
        b.full(b"mvhd", 1 << 24, |b| {
            b.timing(VIDEO_HZ, duration);
            b.u32(1 << 16);
            b.u16(1 << 8);
            b.bytes(&[0; 10]);
            b.matrix();
            b.bytes(&[0; 24]);
            b.u32(if has_audio { 3 } else { 2 });
            Ok(())
        })?;
        Track::Video(m, duration).write(b)?;
        if has_audio {
            Track::Audio(&m.audio, m.fragments.is_some()).write(b)?;
        }
        if m.fragments.is_some() {
            b.atom(b"mvex", |b| {
                for id in 1..=if has_audio { 2 } else { 1 } {
                    b.full(b"trex", 0, |b| {
                        b.u32(id);
                        b.u32(1);
                        b.bytes(&[0; 12]);
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(())
    })?;
    Ok(b.0)
}

enum Track<'a> {
    Video(&'a Muxer, u64),
    Audio(&'a super::Pcm, bool),
}
impl Track<'_> {
    fn write(&self, b: &mut Boxes) -> Result<()> {
        let (id, scale, duration, delay_us, play_us, w, h) = match self {
            Self::Video(m, time) => {
                let first = &m.descriptions[0];
                (1, VIDEO_HZ, *time, 0, *time, first.width, first.height)
            }
            Self::Audio(a, _) => (
                2,
                AUDIO_HZ,
                u64::from(a.samples),
                a.delay_us,
                pcm_us(a.samples),
                0,
                0,
            ),
        };
        let audio = matches!(self, Self::Audio(..));
        b.atom(b"trak", |b| {
            b.full(b"tkhd", (1 << 24) | 7, |b| {
                b.bytes(&[0; 16]);
                b.u32(id);
                b.u32(0);
                b.u64(
                    delay_us
                        .checked_add(play_us)
                        .context("track duration overflow")?,
                );
                b.bytes(&[0; 12]);
                b.u16(if audio { 1 << 8 } else { 0 });
                b.u16(0);
                b.matrix();
                b.u32(u32::from(w) << 16);
                b.u32(u32::from(h) << 16);
                Ok(())
            })?;
            if delay_us != 0 {
                // Empty edit and actual media duration use the movie timebase.
                // Media time 0 is the first 48 kHz stereo sample.
                b.atom(b"edts", |b| {
                    b.full(b"elst", 1 << 24, |b| {
                        b.u32(2);
                        b.u64(delay_us);
                        b.u64(u64::MAX);
                        b.u32(1 << 16);
                        b.u64(play_us);
                        b.u64(0);
                        b.u32(1 << 16);
                        Ok(())
                    })
                })?;
            }
            b.atom(b"mdia", |b| {
                b.full(b"mdhd", 1 << 24, |b| {
                    b.timing(scale, duration);
                    b.u16(0x55c4); // und
                    b.u16(0);
                    Ok(())
                })?;
                b.full(b"hdlr", 0, |b| {
                    b.u32(0);
                    b.bytes(if audio { b"soun" } else { b"vide" });
                    b.bytes(&[0; 12]);
                    b.bytes(if audio {
                        b"SoundHandler\0"
                    } else {
                        b"VideoHandler\0"
                    });
                    Ok(())
                })?;
                b.atom(b"minf", |b| {
                    if audio {
                        b.full(b"smhd", 0, |b| {
                            b.u32(0);
                            Ok(())
                        })?;
                    } else {
                        b.full(b"vmhd", 1, |b| {
                            b.u64(0);
                            Ok(())
                        })?;
                    }
                    b.data_reference()?;
                    b.atom(b"stbl", |b| self.samples(b))
                })
            })
        })
    }

    fn samples(&self, b: &mut Boxes) -> Result<()> {
        match self {
            Self::Video(m, _) => {
                b.full(b"stsd", 0, |b| {
                    b.count(m.descriptions.len())?;
                    for d in &m.descriptions {
                        visual(b, m.hevc, m.fragments.is_some(), d)?;
                    }
                    Ok(())
                })?;
                if m.fragments.is_some() {
                    return b.empty_tables();
                }
                b.full(b"stts", 0, |b| {
                    let runs = || m.frames.chunk_by(|a, b| a.duration == b.duration);
                    b.count(runs().count())?;
                    for run in runs() {
                        b.count(run.len())?;
                        b.u32(run[0].duration);
                    }
                    Ok(())
                })?;
                b.full(b"stss", 0, |b| {
                    b.count(m.frames.iter().filter(|f| f.key).count())?;
                    for (i, f) in m.frames.iter().enumerate() {
                        if f.key {
                            b.count(i + 1)?;
                        }
                    }
                    Ok(())
                })?;
                // One video frame per chunk. Switch descriptions only at IDRs.
                b.chunk_runs(m.frames.iter().map(|f| (1, f.description)))?;
                b.full(b"stsz", 0, |b| {
                    b.u32(0);
                    b.count(m.frames.len())?;
                    for frame in &m.frames {
                        b.u32(frame.size);
                    }
                    Ok(())
                })?;
                b.offsets(m.frames.iter().map(|s| s.offset))
            }
            Self::Audio(a, fragmented) => {
                b.full(b"stsd", 0, |b| {
                    b.u32(1);
                    b.atom(b"ipcm", |b| {
                        b.bytes(&[0; 6]);
                        b.u16(1);
                        b.u64(0);
                        b.u16(2);
                        b.u16(16);
                        b.u32(0);
                        b.u32(AUDIO_HZ << 16);
                        // ISO/IEC 23003-5, little-endian integer PCM.
                        b.full(b"pcmC", 0, |b| {
                            b.bytes(&[1, 16]);
                            Ok(())
                        })
                    })
                })?;
                if *fragmented {
                    return b.empty_tables();
                }
                b.full(b"stts", 0, |b| {
                    b.u32(1);
                    b.u32(a.samples);
                    b.u32(1);
                    Ok(())
                })?;
                b.chunk_runs(a.chunks.iter().map(|c| (c.samples, 1)))?;
                b.full(b"stsz", 0, |b| {
                    b.u32(PCM_BYTES);
                    b.u32(a.samples);
                    Ok(())
                })?;
                b.offsets(a.chunks.iter().map(|c| c.offset))
            }
        }
    }
}
impl Boxes {
    fn empty_tables(&mut self) -> Result<()> {
        for tag in [b"stts", b"stsc", b"stsz", b"stco"] {
            self.full(tag, 0, |b| {
                if tag == b"stsz" {
                    b.u32(0);
                }
                b.u32(0);
                Ok(())
            })?;
        }
        Ok(())
    }
    fn chunk_runs(&mut self, chunks: impl Iterator<Item = (u32, u32)>) -> Result<()> {
        self.full(b"stsc", 0, |b| {
            let count = b.0.len();
            b.u32(0);
            let mut previous = None;
            let mut runs = 0u32;
            for (i, (samples, description)) in chunks.enumerate() {
                if previous != Some((samples, description)) {
                    b.count(i + 1)?;
                    b.u32(samples);
                    b.u32(description);
                    previous = Some((samples, description));
                    runs += 1;
                }
            }
            b.0[count..count + 4].copy_from_slice(&runs.to_be_bytes());
            Ok(())
        })
    }
    fn offsets(&mut self, offsets: impl ExactSizeIterator<Item = u64>) -> Result<()> {
        self.full(b"co64", 0, |b| {
            b.count(offsets.len())?;
            for offset in offsets {
                b.u64(offset);
            }
            Ok(())
        })
    }
}

fn entry_tag(hevc: bool, fragmented: bool) -> Tag {
    match (hevc, fragmented) {
        (true, true) => b"hev1",
        (false, true) => b"avc3",
        (true, false) => b"hvc1",
        (false, false) => b"avc1",
    }
}

fn visual(b: &mut Boxes, hevc: bool, fragmented: bool, d: &Description) -> Result<()> {
    b.atom(entry_tag(hevc, fragmented), |b| {
        b.bytes(&[0; 6]);
        b.u16(1);
        b.bytes(&[0; 16]);
        b.u16(d.width);
        b.u16(d.height);
        b.u32(72 << 16);
        b.u32(72 << 16);
        b.u32(0);
        b.u16(1);
        b.bytes(&[0; 32]);
        b.u16(24);
        b.u16(0xffff);
        b.atom(if hevc { b"hvcC" } else { b"avcC" }, |b| {
            b.bytes(&d.config);
            Ok(())
        })?;
        b.atom(b"colr", |b| {
            b.bytes(b"nclx");
            b.u16(1);
            b.u16(1);
            b.u16(1);
            b.bytes(&[0]); // BT.709, limited range
            Ok(())
        })?;
        b.atom(b"pasp", |b| {
            b.u32(1);
            b.u32(1);
            Ok(())
        })
    })
}

/// Offsets in both runs are signed displacements from this moof. Fill
/// them after writing both traf boxes so the optional audio run is accounted for.
pub(super) fn moof(m: &Muxer, audio_samples: u32) -> Result<Vec<u8>> {
    let f = m.fragments.as_ref().context("missing fragment state")?;
    let mut b = Boxes::default();
    let mut video_offset = 0;
    let mut audio_offset = 0;
    b.atom(b"moof", |b| {
        b.full(b"mfhd", 0, |b| {
            b.u32(f.sequence);
            Ok(())
        })?;
        b.atom(b"traf", |b| {
            b.full(b"tfhd", 0x020000, |b| {
                b.u32(1);
                Ok(())
            })?;
            b.full(b"tfdt", 1 << 24, |b| {
                b.u64(f.video_time);
                Ok(())
            })?;
            b.full(b"trun", 0x701, |b| {
                b.count(m.frames.len())?;
                video_offset = b.0.len();
                b.u32(0);
                for s in &m.frames {
                    b.u32(s.duration);
                    b.u32(s.size);
                    b.u32(if s.key { 0x02000000 } else { 0x01010000 });
                }
                Ok(())
            })
        })?;
        if audio_samples > 0 {
            b.atom(b"traf", |b| {
                // Each stereo frame has duration 1 at 48 kHz and size 4.
                b.full(b"tfhd", 0x020018, |b| {
                    b.u32(2);
                    b.u32(1);
                    b.u32(PCM_BYTES);
                    Ok(())
                })?;
                b.full(b"tfdt", 1 << 24, |b| {
                    b.u64(super::audio_ticks(m.audio.delay_us) + u64::from(f.audio_time));
                    Ok(())
                })?;
                b.full(b"trun", 1, |b| {
                    b.u32(audio_samples);
                    audio_offset = b.0.len();
                    b.u32(0);
                    Ok(())
                })
            })?;
        }
        Ok(())
    })?;
    let start = b.0.len() + 8;
    b.0[video_offset..video_offset + 4].copy_from_slice(&i32::try_from(start)?.to_be_bytes());
    if audio_samples > 0 {
        b.0[audio_offset..audio_offset + 4]
            .copy_from_slice(&i32::try_from(start + f.video.len())?.to_be_bytes());
    }
    Ok(b.0)
}
