//! An external encoder/decoder oracle for the exact published snapshot bytes.
//! Requires FFmpeg with libopenh264 and libkvazaar. No device or media files.
use anyhow::{Context, Result, ensure};
use droidlink_proto::{CONFIG, Header, KEY, Kind, gop::Gop};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    process::{Command, Stdio},
    thread,
};

const COUNT: usize = 48;
const PERIOD: usize = 12;
const FRAME: usize = 192 * 128 * 3 / 2;

fn ffmpeg(args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-xerror"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start ffmpeg")?;
    let mut sender = child.stdin.take().unwrap();
    let out = thread::scope(|scope| {
        let writer = scope.spawn(move || sender.write_all(input));
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        writer.join().unwrap()?;
        Ok::<_, anyhow::Error>(output.stdout)
    })?;
    Ok(out)
}

fn encode(codec: &str) -> Result<Vec<u8>> {
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=192x128:rate=24",
        "-frames:v",
        "48",
        "-g",
        "12",
        "-bf",
        "0",
        "-threads",
        "2",
        "-pix_fmt",
        "yuv420p",
    ];
    if codec == "h264" {
        args.extend(["-c:v", "libopenh264", "-bsf:v", "h264_metadata=aud=insert"]);
    } else {
        args.extend([
            "-c:v",
            "libkvazaar",
            "-kvazaar-params",
            "preset=ultrafast,period=12,gop=0,open-gop=0,threads=2,owf=0,vps-period=1",
            "-bsf:v",
            "hevc_metadata=aud=insert",
        ]);
    }
    args.extend(["-f", codec, "pipe:1"]);
    ffmpeg(&args, &[])
}

fn decode(codec: &str, data: &[u8]) -> Result<Vec<u8>> {
    ffmpeg(
        &[
            "-err_detect",
            "explode",
            "-threads",
            "2",
            "-f",
            codec,
            "-i",
            "pipe:0",
            "-fps_mode",
            "passthrough",
            "-threads",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
        data,
    )
}

// Use a deliberately separate parser based on FFmpeg-inserted AUD markers.
// Input to the oracle comes only from the fixtures generated above.
fn aus(input: &[u8], hevc: bool) -> Result<Vec<Vec<&[u8]>>> {
    let mut starts: Vec<_> = input
        .windows(3)
        .enumerate()
        .filter_map(|(i, p)| (p == [0, 0, 1]).then_some(i))
        .collect();
    starts.push(input.len());
    let mut groups: Vec<Vec<&[u8]>> = vec![];
    for bounds in starts.windows(2) {
        let mut end = bounds[1];
        if end < input.len() && end > 0 && input[end - 1] == 0 {
            end -= 1;
        }
        let n = &input[bounds[0] + 3..end];
        ensure!(!n.is_empty());
        if matches!((hevc, nal_type(n, hevc)), (true, 35) | (false, 9)) {
            groups.push(vec![]);
        }
        groups.last_mut().context("missing AUD")?.push(n);
    }
    ensure!(groups.len() == COUNT, "unexpected fixture length");
    Ok(groups)
}
fn nal_type(n: &[u8], hevc: bool) -> u8 {
    if hevc { (n[0] >> 1) & 63 } else { n[0] & 31 }
}

fn framed(nals: &[&[u8]], length_prefixed: bool) -> Vec<u8> {
    let mut bytes = vec![];
    for n in nals {
        let marker = if length_prefixed { n.len() as u32 } else { 1 };
        bytes.extend(marker.to_be_bytes());
        bytes.extend(*n);
    }
    bytes
}

fn exercise(hevc: bool, lengths: bool, groups: &[Vec<&[u8]>], reference: &[u8]) -> Result<()> {
    let codec = if hevc { "hevc" } else { "h264" };
    let mut g = Gop::new(hevc as u32)?;
    let mut seq = 0;
    let mut checks = 0;
    let mut decoded = 0;
    let mut skipped = 0;
    let mut first = 0;
    for (i, units) in groups.iter().enumerate() {
        let (sets, slices): (Vec<_>, Vec<_>) = units
            .iter()
            .copied()
            .partition(|n| matches!((hevc, nal_type(n, hevc)), (true, 32..=34) | (false, 7..=8)));
        // Exercise out-of-band parameter sets sent just once, separately.
        if lengths && i == 0 {
            ensure!(sets.len() == 2 + usize::from(hevc));
            for set in &sets {
                let mut h = Header::new(Kind::Video, 1, seq);
                seq += 1;
                h.flags = CONFIG;
                ensure!(!g.push(h, &framed(&[set], true))?);
            }
        }
        let mut h = Header::new(Kind::Video, 1, seq);
        seq += 1;
        if matches!(i, 5 | 26) {
            continue; // deliberately lose a reference frame
        }
        if matches!(i, 6 | 27) {
            h.flags = KEY; // a misleading key bit must not resynchronize
        }
        let payload = framed(if lengths { &slices } else { units }, lengths);
        let ready = g.push(h, &payload)?;
        if matches!(i,6..=11|27..=35) {
            ensure!(
                !ready && g.bytes().is_empty(),
                "published a broken picture at {i}"
            );
            skipped += 1;
            continue;
        }
        ensure!(ready, "missed recovery at {i}");
        if i % PERIOD == 0 {
            first = h.seq;
        }
        ensure!(g.config_len() > 0 && g.first_seq() == first && g.last_seq() == h.seq);
        if matches!(i, 0 | 4 | 12 | 16 | 23 | 24 | 25 | 36 | 43 | 47) {
            let decoded_gop =
                decode(codec, g.bytes()).with_context(|| format!("{codec} AU {i}"))?;
            let expected = &reference[(i - i % PERIOD) * FRAME..(i + 1) * FRAME];
            ensure!(
                decoded_gop == expected,
                "pixel mismatch at {i}, {} vs {} bytes",
                decoded_gop.len(),
                expected.len()
            );
            checks += 1;
            decoded += decoded_gop.len() / FRAME;
        }
    }
    ensure!(checks == 10 && skipped == 15);
    println!(
        "PASS {codec} mode={} frames={COUNT} lost=2 suppressed={skipped} snapshots={checks} pixel_equal_frames={decoded} reference_yuv_sha256={:x}",
        if lengths {
            "length4_startup_csd"
        } else {
            "annex_b_repeated_csd"
        },
        Sha256::digest(reference)
    );
    Ok(())
}

fn main() -> Result<()> {
    for hevc in [false, true] {
        let codec = if hevc { "hevc" } else { "h264" };
        let input = encode(codec)?;
        let reference = decode(codec, &input)?;
        ensure!(reference.len() == COUNT * FRAME);
        let groups = aus(&input, hevc)?;
        for lengths in [false, true] {
            exercise(hevc, lengths, &groups, &reference)?;
        }
    }
    Ok(())
}
