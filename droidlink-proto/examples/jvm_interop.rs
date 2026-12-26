//! Exercise the actual Java frame reader, gesture state machine and file sender.
//! Run from the workspace root after building the Android agent.
use anyhow::{Result, ensure};
use droidlink_proto::{BLOCK, touch::multi_touch, transfer};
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
    round_trip(2, BLOCK + 31, true)
}
