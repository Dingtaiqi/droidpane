//! Read-only device probes. No agent or privileged command is used here.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct Adb {
    pub serial: Option<String>,
}

impl Adb {
    pub fn command(&self) -> Command {
        let mut c = Command::new(std::env::var_os("ADB").unwrap_or_else(|| "adb".into()));
        if let Some(s) = &self.serial {
            c.arg("-s").arg(s);
        }
        c
    }
    pub fn run(&self, args: &[&str], body: Vec<u8>, timeout: u64) -> Result<Vec<u8>> {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("launch adb (set ADB if needed)")?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let tx = thread::spawn(move || stdin.write_all(&body));
        let rx = thread::spawn(move || {
            let mut b = Vec::new();
            stdout.read_to_end(&mut b)?;
            Ok::<_, std::io::Error>(b)
        });
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if start.elapsed() > Duration::from_secs(timeout) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "adb timed out").into(),
                );
            }
            thread::sleep(Duration::from_millis(2));
        };
        if !status.success() && matches!(args.first(), Some(&"get-serialno" | &"get-state")) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                format!("adb {} failed ({status})", args[0]),
            )
            .into());
        }
        ensure!(status.success(), "adb {} failed ({status})", args[0]);
        tx.join()
            .map_err(|_| anyhow::anyhow!("adb input thread"))??;
        Ok(rx
            .join()
            .map_err(|_| anyhow::anyhow!("adb output thread"))??)
    }
    pub fn text(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8(self.run(args, vec![], 15)?)?
            .trim()
            .to_owned())
    }
    pub fn displays(&self) -> Result<String> {
        let raw = self.text(&["shell", "dumpsys", "display"])?;
        let rows = raw
            .lines()
            .map(str::trim)
            .filter(|l| {
                l.starts_with("mDisplayInfo=DisplayInfo{")
                    || l.starts_with("mBaseDisplayInfo=DisplayInfo{")
            })
            .collect::<Vec<_>>();
        if rows.is_empty() {
            let fallback = self.text(&["shell", "cmd", "display", "get-displays"])?;
            ensure!(
                fallback.contains("Display"),
                "no display metadata available"
            );
            return Ok(fallback);
        }
        Ok(rows.join("\n"))
    }
    pub fn doctor(&self) -> Result<String> {
        let state = self.text(&["get-state"])?;
        ensure!(state == "device", "device is not online");
        let version = self.text(&["shell", "getprop", "ro.build.version.release"])?;
        let api = self.text(&["shell", "getprop", "ro.build.version.sdk"])?;
        let size = self.text(&["shell", "wm", "size"])?;
        let density = self.text(&["shell", "wm", "density"])?;
        Ok(format!(
            "state={state} Android={version} sdk={api} agent=not-deployed root=off\n{size}\n{density}"
        ))
    }
    pub fn bench(&self, mib: usize) -> Result<String> {
        ensure!((1..=64).contains(&mib), "adb-bench accepts 1..64 MiB");
        let n = mib << 20;
        let body = (0..n)
            .map(|i| (i.wrapping_mul(173) ^ (i >> 11)) as u8)
            .collect::<Vec<_>>();
        let hash = Sha256::digest(&body);
        let device = self.pinned()?;
        let mut output = vec![0; n];
        let start = Instant::now();
        // Raw, non-PTY service. The device echoes exactly n bytes from stdin.
        let mut rx = device.service(&format!("exec:head -c {n}"))?;
        let mut tx = rx.try_clone()?;
        let writer = thread::spawn(move || tx.write_all(&body));
        let result = rx.read_exact(&mut output);
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("ADB echo writer"))??;
        result.context("short ADB echo")?;
        let sec = start.elapsed().as_secs_f64();
        ensure!(
            output.len() == n && Sha256::digest(&output) == hash,
            "adb echo mismatch ({} of {n})",
            output.len()
        );
        Ok(format!(
            "adb-echo payload_bytes={n} seconds={sec:.6} roundtrip_payload_MBps={:.3} bidirectional_total_MBps={:.3} sha256={hash:x} PASS",
            n as f64 / sec / 1e6,
            2.0 * n as f64 / sec / 1e6
        ))
    }
}
