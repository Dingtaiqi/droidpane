//! Exercise the actual Java frame reader, gesture state machine and file sender.
//! Run from the workspace root after building the Android agent.
use anyhow::{Result, ensure};
use droidlink_proto::{BLOCK, Header, Kind, gop::Gop, touch::multi_touch, transfer};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn round_trip(fingers: usize, bytes: usize, corrupt: bool) -> Result<()> {
    let path: Vec<_> = (0..fingers as u32)
        .map(|p| [20 + p, 50 + p, 600 - p, 1600 - p])
        .collect();
    let mut request = vec![];
    let events = multi_touch(&path, 117)?;
    for (i, event) in events.iter().enumerate() {
        event.send(&mut request, 17, i as u32)?;
    }
    let payload: Vec<_> = (0..bytes).map(|n| (n ^ (n >> 7)) as u8).collect();
    let receipt = transfer::send(&mut payload.as_slice(), &mut request, bytes as u64)?;
    if corrupt {
        *request.last_mut().unwrap() ^= 1;
    }
    let mut jvm = Command::new("java")
        .args([
            "-Xmx128m",
            "-cp",
            "target/android/classes.jar:target/android/test",
            "link.Check",
            "interop",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Check consumes and verifies the complete transfer before writing a reply.
    let mut input = jvm.stdin.take().unwrap();
    let writer = std::thread::spawn(move || input.write_all(&request));
    let reply = jvm.wait_with_output()?;
    writer.join().expect("writer thread failed")?;
    let stderr = String::from_utf8_lossy(&reply.stderr);
    if corrupt {
        ensure!(
            !reply.status.success()
                && stderr.contains("digest mismatch")
                && reply.stdout.is_empty(),
            "expected digest rejection, got {stderr}"
        );
    } else {
        ensure!(reply.status.success(), "Java decoder failed: {stderr}");
        let mut result = vec![];
        let mut source = reply.stdout.as_slice();
        let received = transfer::receive(&mut source, &mut result, bytes as u64)?;
        ensure!(
            received == receipt && result == payload && source.is_empty(),
            "transfer mismatch"
        );
    }
    println!(
        "PASS display=17 fingers={fingers} events={} bytes={bytes} corrupt={corrupt}",
        events.len()
    );
    Ok(())
}

// Decode the Java encoder adapter's actual wire output with the production
// Rust reader and GOP assembler, including an output-format change.
fn video(hevc: bool) -> Result<()> {
    let codec = if hevc { "hevc" } else { "avc" };
    let output = Command::new("java")
        .args([
            "-Xmx32m",
            "-cp",
            "target/android/classes.jar:target/android/test",
            "link.VideoProbe",
            codec,
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "JVM video probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut reader = output.stdout.as_slice();
    let mut gop = Gop::new(u32::from(hevc))?;
    let mut data = vec![];
    let mut expected = vec![];
    let mut csd = vec![];
    let mut previous = 0;
    for (seq, flags) in [2, 2, 1, 0, 2, 1].into_iter().enumerate() {
        let seq = seq as u32;
        let stamp = Header::receive(&mut reader, &mut data)?;
        stamp.expect(Kind::Stamp, 17, seq)?;
        ensure!(u64::from_be_bytes(data.as_slice().try_into()?) == 300 + u64::from(seq));
        ensure!(stamp.pts_us >= previous);
        previous = stamp.pts_us;
        let h = Header::receive(&mut reader, &mut data)?;
        h.expect(Kind::Video, 17, seq)?;
        ensure!(h.flags == flags);
        let published = gop.push(h, &data)?;
        ensure!(
            published == matches!(seq, 2 | 3 | 5),
            "unexpected publication at {seq}"
        );
        ensure!(gop.has_picture() == published);
        if !published {
            ensure!(gop.bytes().is_empty() && gop.configuration_changed());
            if seq != 1 {
                let pps = if seq == 0 { 0x12 } else { 0x22 };
                csd = if hevc {
                    vec![
                        0, 0, 0, 1, 0x40, 1, 0x10, 0, 0, 0, 1, 0x42, 1, 0x11, 0, 0, 0, 1, 0x44, 1,
                        pps,
                    ]
                } else {
                    vec![0, 0, 0, 1, 0x67, 0x11, 0, 0, 0, 1, 0x68, pps]
                };
            }
            continue;
        }
        if seq != 3 {
            expected.clone_from(&csd);
        }
        expected.extend([0, 0, 0, 1]);
        if hevc {
            expected.extend([
                match seq {
                    2 => 0x26,
                    3 => 0x02,
                    _ => 0x28,
                },
                1,
            ]);
        } else {
            expected.push(if seq == 3 { 0x61 } else { 0x65 });
        }
        expected.push(match seq {
            2 => 0x31,
            3 => 0x32,
            _ => 0x33,
        });
        ensure!(gop.first_seq() == if seq == 5 { 5 } else { 2 });
        ensure!(gop.last_seq() == seq && gop.config_len() == csd.len());
        ensure!(gop.bytes() == expected, "mismatched {codec} GOP at {seq}");
    }
    Header::receive(&mut reader, &mut data)?.expect(Kind::End, 17, 6)?;
    ensure!(reader.is_empty());
    println!(
        "PASS JVM -> Rust {codec} display=17 pairs=6 publications=3 duplicate CSD, delta and replacement IDR byte exact"
    );
    Ok(())
}

fn main() -> Result<()> {
    for (fingers, bytes) in [
        (1, 0),
        (2, 1),
        (3, BLOCK - 1),
        (5, BLOCK),
        (8, BLOCK + 1),
        (10, 2 * BLOCK),
    ] {
        round_trip(fingers, bytes, false)?;
    }
    round_trip(2, BLOCK + 31, true)?;
    video(false)?;
    video(true)
}
