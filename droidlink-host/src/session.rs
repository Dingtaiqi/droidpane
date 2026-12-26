//! A session owns exactly one temporary deployment and forward.
//! Input and file writes are never replayed after a connection failure.
use crate::adb::Adb;
use anyhow::{Context, Result, ensure};
use droidlink_proto::{Header, Kind};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const JAR: &[u8] = include_bytes!("../../target/android/droidlink-agent.jar");

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0; N];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("system RNG unavailable: {e}"))?;
    Ok(b)
}
pub fn unique() -> Result<String> {
    Ok(format!("dl-{:032x}", u128::from_be_bytes(random()?)))
}

struct Deployment {
    adb: Adb,
    jar: String,
    socket: String,
    child: Option<Child>,
    forward: Option<String>,
}
impl Drop for Deployment {
    fn drop(&mut self) {
        if let Some(ref p) = self.forward {
            let _ = self.adb.run(&["forward", "--remove", p], vec![], 5);
        }
        if let Some(mut c) = self.child.take() {
            if c.try_wait().ok().flatten().is_none() {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
        let _ = self.adb.run(&["shell", "rm", "-f", &self.jar], vec![], 5);
    }
}
impl Deployment {
    fn create(adb: &Adb, external_jar: Option<&str>) -> Result<Self> {
        let socket = unique()?;
        // Pin the selected device across launch, forwarding and cleanup.
        let serial = adb.text(&["get-serialno"])?;
        ensure!(
            !serial.is_empty() && serial != "unknown",
            "unable to identify selected device"
        );
        let adb = Adb {
            serial: Some(serial),
        };
        let d = Self {
            adb,
            jar: format!("/data/local/tmp/{socket}.jar"),
            socket,
            child: None,
            forward: None,
        };
        if let Some(local) = external_jar {
            d.adb.run(&["push", local, &d.jar], vec![], 60)?;
            d.adb.text(&["shell", "chmod", "400", &d.jar])?;
        } else {
            let cmd = format!(
                "umask 077 && set -C && cat > {} && chmod 400 {}",
                d.jar, d.jar
            );
            d.adb.run(&["shell", "-T", &cmd], JAR.to_vec(), 60)?;
        }
        Ok(d)
    }
    fn launch(mut self) -> Result<Session> {
        let token = random::<32>()?;
        let class = format!("CLASSPATH={}", self.jar);
        let child = self
            .adb
            .command()
            .args([
                "shell",
                "-T",
                &class,
                "app_process",
                "/",
                "link.Agent",
                &self.socket,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        self.child = Some(child);
        let c = self.child.as_mut().unwrap();
        c.stdin.as_mut().unwrap().write_all(&token)?;
        let out = c.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if line.trim() == "READY" {
                    let _ = tx.send(());
                } else {
                    eprintln!("agent: {line}");
                }
            }
        });
        rx.recv_timeout(Duration::from_secs(12))
            .context("app_process did not become ready")?;
        let port = self
            .adb
            .text(&[
                "forward",
                "tcp:0",
                &format!("localabstract:{}", self.socket),
            ])?
            .parse::<u16>()?;
        self.forward = Some(format!("tcp:{port}"));
        let mut io =
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))?;
        tune(&io)?;
        io.write_all(&token)?;
        let rtt_us = ping(&mut io)?;
        Ok(Session {
            io,
            rtt_us,
            _deployment: self,
        })
    }
}
pub fn tune(io: &TcpStream) -> Result<()> {
    io.set_nodelay(true)?;
    io.set_read_timeout(Some(Duration::from_secs(35)))?;
    io.set_write_timeout(Some(Duration::from_secs(35)))?;
    Ok(())
}
pub fn ping(io: &mut TcpStream) -> Result<u128> {
    let t = Instant::now();
    Header::new(Kind::Ping, 0, 0).send(io, &[])?;
    Header::receive(io, &mut vec![])?.expect(Kind::Pong, 0, 0)?;
    Ok(t.elapsed().as_micros())
}

pub struct Session {
    // Close TCP before dropping the agent/forward owner.
    pub io: TcpStream,
    pub rtt_us: u128,
    _deployment: Deployment,
}
impl Session {
    pub fn open(adb: &Adb, jar: Option<&str>) -> Result<Session> {
        Deployment::create(adb, jar)?.launch()
    }
}
/// Explicit one-shot probe. No ordinary session can request this over the wire.
pub fn debug_root(adb: &Adb, jar: Option<&str>) -> Result<String> {
    let d = Deployment::create(adb, jar)?;
    let class = format!("CLASSPATH={}", d.jar);
    let out = d.adb.run(
        &[
            "shell",
            "-T",
            &class,
            "app_process",
            "/",
            "link.Agent",
            "--debug-root",
        ],
        vec![],
        30,
    )?;
    Ok(String::from_utf8(out)?)
}
