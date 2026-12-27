// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

// Small structural fixtures. NAL payloads need only the headers parsed by
// the muxer. Codec interoperability is checked separately with real encoders.
const IDR: &[u8] = &[
    0, 0, 0, 1, 0x67, 0x64, 0, 40, 0xac, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 10,
];
const P: &[u8] = &[0, 0, 1, 0x61, 11];
const PCM: &[u8; PACKET_BYTES] = &[0x2a; PACKET_BYTES];

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn temp() -> Result<(Temp, File)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = std::env::temp_dir().join(format!("droidpane-{}-{id}.mp4", std::process::id()));
    let file = File::create_new(&name)?;
    Ok((Temp(name), file))
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(data[offset..offset + 8].try_into().unwrap())
}
fn words(data: &[u8]) -> Vec<u32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_be_bytes)
        .collect()
}
fn atoms<'a>(mut bytes: &'a [u8], tag: &[u8; 4]) -> Vec<&'a [u8]> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let (header, size) = match u32_at(bytes, 0) {
            1 => (16, u64_at(bytes, 8) as usize),
            n => (8, n as usize),
        };
        assert!((header..=bytes.len()).contains(&size));
        if &bytes[4..8] == tag {
            found.push(&bytes[header..size]);
        }
        bytes = &bytes[size..];
    }
    found
}
fn atom<'a>(bytes: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
    let matches = atoms(bytes, tag);
    assert_eq!(matches.len(), 1, "expected one {tag:?}");
    matches[0]
}
fn stbl(track: &[u8]) -> &[u8] {
    atom(atom(atom(track, b"mdia"), b"minf"), b"stbl")
}

#[test]
fn indexed_annex_b_variable_timing_keyframes_and_rotation() -> Result<()> {
    let (path, file) = temp()?;
    let mut m = Muxer::new(file, 0, 25)?;
    for (t, w, h, au) in [
        (100_000, 640, 360, IDR),
        (120_000, 640, 360, P),
        (165_000, 360, 640, IDR),
        (200_000, 360, 640, P),
        (240_000, 640, 360, IDR),
    ] {
        m.video(t, w, h, au)?;
    }
    m.finish()?;
    let bytes = fs::read(&path.0)?;
    assert_eq!(&atom(&bytes, b"ftyp")[..4], b"isom");
    let media = atom(&bytes, b"mdat");
    assert_eq!(media.len(), 30);
    assert_eq!(&media[..12], &[0, 0, 0, 2, 0x65, 10, 0, 0, 0, 2, 0x61, 11]);
    let movie = atom(&bytes, b"moov");
    let mvhd = atom(movie, b"mvhd");
    assert_eq!(mvhd[0], 1);
    assert_eq!(u32_at(mvhd, 20), 1_000_000);
    assert_eq!(u64_at(mvhd, 24), 180_000);
    let table = stbl(atom(movie, b"trak"));
    assert_eq!(
        words(atom(table, b"stts")),
        [0, 4, 1, 20_000, 1, 45_000, 1, 35_000, 2, 40_000]
    );
    assert_eq!(words(atom(table, b"stss")), [0, 3, 1, 3, 5]);
    assert_eq!(
        words(atom(table, b"stsc")),
        [0, 3, 1, 1, 1, 3, 1, 2, 5, 1, 1]
    );
    assert_eq!(words(atom(table, b"stsz")), [0, 0, 5, 6, 6, 6, 6, 6]);
    let offsets = atom(table, b"co64");
    for i in 0..5 {
        let p = u64_at(offsets, 8 + 8 * i) as usize;
        assert_eq!(&bytes[p..p + 6], &media[6 * i..6 * i + 6]);
    }
    let entries = atom(table, b"stsd");
    assert_eq!(u32_at(entries, 4), 2);
    let descriptions = atoms(&entries[8..], b"avc1");
    assert_eq!(descriptions.len(), 2);
    assert_eq!(&descriptions[0][24..28], &[2, 128, 1, 104]);
    assert_eq!(&descriptions[1][24..28], &[1, 104, 2, 128]);
    let fields = &descriptions[0][78..];
    let avcc = atom(fields, b"avcC");
    assert_eq!(&avcc[..6], &[1, 100, 0, 40, 255, 225]);
    assert!(avcc.ends_with(&[0xfd, 0xf8, 0xf8, 0]));
    assert_eq!(atom(fields, b"colr"), b"nclx\0\x01\0\x01\0\x01\0");
    Ok(())
}

#[test]
fn hevc_profile_uses_unescaped_fields_and_keeps_parameter_bytes() -> Result<()> {
    // Main profile, two temporal layers, 4:2:0, 8 bits.
    let sps = &[
        0x42, 1, 2, 1, 96, 0, 0, 3, 0, 128, 0, 0, 3, 0, 0, 3, 0, 186, 0, 0, 0xa0, 10, 8, 12, 23, 46,
    ];
    let data = [
        &[0, 0, 1, 0x40, 1, 3, 0, 0, 1][..],
        sps,
        &[0, 0, 1, 0x44, 1, 8, 0, 0, 1, 0x26, 1, 7],
    ]
    .concat();
    let (path, file) = temp()?;
    let mut m = Muxer::new(file, 1, 60)?;
    m.video(10, 320, 192, &data)?;
    m.finish()?;
    let bytes = fs::read(&path.0)?;
    let stsd = atom(stbl(atom(atom(&bytes, b"moov"), b"trak")), b"stsd");
    let cfg = atom(&atom(&stsd[8..], b"hvc1")[78..], b"hvcC");
    assert_eq!(&cfg[..13], &[1, 1, 96, 0, 0, 0, 128, 0, 0, 0, 0, 0, 186]);
    assert_eq!(&cfg[16..23], &[0xfd, 0xf8, 0xf8, 0, 0, 19, 3]);
    assert_eq!(cfg[23], 0xa0);
    assert!(cfg.windows(sps.len()).any(|n| n == sps));
    assert_eq!(atom(&bytes, b"mdat"), &[0, 0, 0, 3, 0x26, 1, 7]);
    Ok(())
}

#[test]
fn pcm_starts_late_uses_one_sample_per_stereo_frame_and_trims_tail() -> Result<()> {
    let (path, file) = temp()?;
    let mut m = Muxer::new(file, 0, 25)?;
    m.video(1_000_000, 640, 360, IDR)?;
    for p in 0..6 {
        m.audio(1_015_000 + p * 10_000, PCM)?;
    }
    m.finish()?;
    let bytes = fs::read(&path.0)?;
    let tracks = atoms(atom(&bytes, b"moov"), b"trak");
    assert_eq!(tracks.len(), 2);
    let edits = atom(atom(tracks[1], b"edts"), b"elst");
    assert_eq!(u32_at(edits, 4), 2);
    assert_eq!(u64_at(edits, 8), 15_000);
    assert_eq!(u64_at(edits, 16), u64::MAX);
    assert_eq!(u64_at(edits, 28), 25_000);
    let table = stbl(tracks[1]);
    assert_eq!(words(atom(table, b"stsz")), [0, 4, 1200]);
    assert_eq!(words(atom(table, b"stts")), [0, 1, 1200, 1]);
    assert_eq!(words(atom(table, b"stsc")), [0, 1, 1, 1200, 1]);
    let ipcm = atom(&atom(table, b"stsd")[8..], b"ipcm");
    assert_eq!(u32_at(ipcm, 24), 48_000 << 16);
    assert_eq!(atom(&ipcm[28..], b"pcmC"), &[0, 0, 0, 0, 1, 16]);
    let start = u64_at(atom(table, b"co64"), 8) as usize;
    assert_eq!(&bytes[start..start + PCM.len()], PCM);
    Ok(())
}

#[test]
fn pcm_pre_roll_and_discontinuities_are_bounded() -> Result<()> {
    let (_path, file) = temp()?;
    let mut m = Muxer::new(file, 0, 25)?;
    for p in 0..=PRE_ROLL {
        m.audio(p as u64 * 10_000, PCM)?;
    }
    assert_eq!(m.early.len(), PRE_ROLL);
    m.video(2_005_000, 640, 360, IDR)?;
    assert_eq!(m.audio.samples, 240);
    m.audio(2_010_000, PCM)?;
    assert_eq!(m.audio.samples, 720);
    m.audio(2_050_000, PCM)?;
    assert_eq!(m.audio.samples, 2640);
    m.audio(2_010_000, PCM)?;
    assert_eq!(m.audio.samples, 2640);
    m.audio(u64::MAX, PCM)?;
    assert_eq!(m.audio.samples, 2640);
    assert!(m.audio_ended);
    m.video(2_060_000, 640, 360, P)?;
    m.finish()
}

#[test]
fn rejects_missing_configuration_and_bad_picture_but_finalizes_valid_prefix() -> Result<()> {
    let (path, file) = temp()?;
    let mut m = Muxer::new(file, 0, 25)?;
    for input in [
        &[][..],
        P,
        &[0, 0, 1, 0x65, 1],
        &[0, 0, 1, 0x67, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4],
    ] {
        assert!(m.video(100, 640, 360, input).is_err());
    }
    assert!(m.audio(1_000, &[0; 8]).is_err());
    m.video(100, 640, 360, IDR)?;
    m.video(100, 640, 360, P)?;
    m.video(50, 640, 360, P)?;
    assert!(m.video(200, 360, 640, P).is_err());
    m.finish()?;
    let data = fs::read(&path.0)?;
    let table = stbl(atom(atom(&data, b"moov"), b"trak"));
    assert_eq!(words(atom(table, b"stts")), [0, 1, 3, 40_000]);
    let (_path, file) = temp()?;
    assert!(Muxer::new(file, 0, 30)?.finish().is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn sparse_mdat_beyond_four_gib_and_long_track_durations_use_64_bits() -> Result<()> {
    use std::io::Read;
    let (path, file) = temp()?;
    let mut m = Muxer::new(file, 0, 25)?;
    let start = m.mdat;
    let beyond = 0x1_0000_0100;
    m.file.seek(SeekFrom::Start(beyond))?;
    m.position = beyond;
    for t in [1, 3_000_000_001, 6_000_000_001] {
        m.video(t, 640, 360, IDR)?;
    }
    let end = m.position;
    m.finish()?;
    let mut file = File::open(&path.0)?;
    file.seek(SeekFrom::Start(start))?;
    let mut header = [0; 16];
    file.read_exact(&mut header)?;
    assert_eq!(u32_at(&header, 0), 1);
    assert_eq!(u64_at(&header, 8), end - start);
    file.seek(SeekFrom::Start(end))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let movie = atom(&tail, b"moov");
    assert_eq!(u64_at(atom(movie, b"mvhd"), 24), 6_000_040_000);
    let table = stbl(atom(movie, b"trak"));
    assert_eq!(u64_at(atom(table, b"co64"), 8), beyond);
    Ok(())
}

#[test]
fn fragmented_prefix_is_durable_before_finish_and_carries_in_band_sets() -> Result<()> {
    let (path, file) = temp()?;
    let mut m = Muxer::open(file, 0, 25, Format::Fmp4, true)?;
    let mut first_prefix = vec![];
    for n in 0..=26 {
        let (w, h) = if n < 13 { (640, 360) } else { (360, 640) };
        let t = 1_000_000 + n * 40_000;
        m.video(t, w, h, if n % 13 == 0 { IDR } else { P })?;
        if n == 13 {
            first_prefix = fs::read(&path.0)?;
            assert_eq!(atoms(&first_prefix, b"moof").len(), 1);
            assert_eq!(atoms(&first_prefix, b"mdat").len(), 1);
        }
        for i in 0..4 {
            m.audio(t + 5_000 + i * 10_000, PCM)?;
        }
    }
    let prefix = fs::read(&path.0)?;
    assert!(prefix.starts_with(&first_prefix));
    assert_eq!(atoms(&prefix, b"moof").len(), 2);
    assert_eq!(atoms(&prefix, b"mdat").len(), 2);
    let movie = atom(&prefix, b"moov");
    assert_eq!(atoms(atom(movie, b"mvex"), b"trex").len(), 2);
    let tracks = atoms(movie, b"trak");
    assert_eq!(tracks.len(), 2);
    let video = stbl(tracks[0]);
    assert_eq!(words(atom(video, b"stsz")), [0, 0, 0]);
    assert_eq!(words(atom(video, b"stts")), [0, 0]);
    let stsd = atom(video, b"stsd");
    let avc = atom(&stsd[8..], b"avc3");
    assert_eq!(&avc[24..28], &[2, 128, 1, 104]);
    assert_eq!(
        atoms(&atom(stbl(tracks[1]), b"stsd")[8..], b"ipcm").len(),
        1
    );
    for (i, (head, media)) in atoms(&prefix, b"moof")
        .iter()
        .zip(atoms(&prefix, b"mdat"))
        .enumerate()
    {
        assert_eq!(words(atom(head, b"mfhd")), [0, i as u32 + 1]);
        let runs = atoms(head, b"traf");
        assert_eq!(runs.len(), 2);
        assert_eq!(words(atom(runs[0], b"tfhd")), [0x020000, 1]);
        assert_eq!(words(atom(runs[1], b"tfhd")), [0x020018, 2, 1, 4]);
        assert_eq!(u64_at(atom(runs[0], b"tfdt"), 4), 520_000 * i as u64);
        assert_eq!(
            u64_at(atom(runs[1], b"tfdt"), 4),
            if i == 0 { 240 } else { 24960 }
        );
        let video = words(atom(runs[0], b"trun"));
        assert_eq!(&video[..3], &[0x701, 13, head.len() as u32 + 16]);
        assert_eq!(
            &video[3..9],
            &[40_000, 21, 0x02000000, 40_000, 6, 0x01010000]
        );
        assert_eq!(&media[..5], &[0, 0, 0, 5, 0x67]);
        let audio = words(atom(runs[1], b"trun"));
        assert_eq!(
            audio,
            [
                1,
                if i == 0 { 24720 } else { 24960 },
                video[2] + 21 + 12 * 6
            ]
        );
        assert_eq!(&media[93..97], &[0x2a; 4]);
        assert_eq!(media.len(), 93 + audio[1] as usize * 4);
    }
    m.finish()?;
    let done = fs::read(&path.0)?;
    assert!(done.starts_with(&prefix));
    assert_eq!(atoms(&done, b"moof").len(), 3);
    assert_eq!(atoms(&done, b"mdat").len(), 3);
    let tail = atoms(&done, b"moof")[2];
    assert_eq!(u32_at(atom(atoms(tail, b"traf")[1], b"trun"), 4), 1920);
    Ok(())
}

#[test]
fn fragmented_single_video_track_survives_abrupt_drop() -> Result<()> {
    let (path, file) = temp()?;
    let mut m = Muxer::open(file, 0, 30, Format::Fmp4, false)?;
    m.video(1_000_000, 640, 360, IDR)?;
    m.video(1_500_000, 640, 360, P)?;
    assert!(m.audio(1_600_000, PCM).is_err());
    drop(m);
    let data = fs::read(&path.0)?;
    assert_eq!(atoms(atom(&data, b"moov"), b"trak").len(), 1);
    let video = atom(atom(&data, b"moof"), b"traf");
    assert_eq!(u32_at(atom(video, b"trun"), 4), 1);
    assert_eq!(atom(&data, b"mdat").len(), 21);
    assert_eq!("fmp4".parse::<Format>()?, Format::Fmp4);
    assert_eq!("mp4".parse::<Format>()?, Format::Mp4);
    assert!("webm".parse::<Format>().is_err());
    Ok(())
}
