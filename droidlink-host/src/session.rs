//! A session owns exactly one temporary deployment and forward.
//! Input and file writes are never replayed after a connection failure.
use crate::adb::Adb;
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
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
    agent: Option<TcpStream>,
    forward: Option<String>,
}
impl Drop for Deployment {
    fn drop(&mut self) {
        if let Some(ref p) = self.forward {
            let _ = self.adb.run(&["forward", "--remove", p], vec![], 5);
        }
        drop(self.agent.take());
        let _ = self.adb.run(&["shell", "rm", "-f", &self.jar], vec![], 5);
    }
}
impl Deployment {
    fn create(adb: Adb, external_jar: Option<&str>) -> Result<Self> {
        let socket = unique()?;
        ensure!(adb.serial.is_some(), "deployment requires a pinned device");
        let d = Self {
            adb,
            jar: format!("/data/local/tmp/{socket}.jar"),
            socket,
            agent: None,
            forward: None,
        };
        if let Some(local) = external_jar {
            d.adb.run(&["push", local, &d.jar], vec![], 60)?;
        } else {
            d.adb.deploy(&d.jar, JAR)?;
        }
        d.adb.text(&["shell", "chmod", "400", &d.jar])?;
        Ok(d)
    }
    fn launch(mut self) -> Result<Session> {
        let token = random::<32>()?;
        let mut agent = self.adb.service(&format!(
            "exec:CLASSPATH={} app_process / link.Agent {}",
            self.jar, self.socket
        ))?;
        agent.set_read_timeout(Some(Duration::from_secs(12)))?;
        agent.write_all(&token)?;
        let mut ready = String::new();
        let mut out = BufReader::new(&agent);
        loop {
            let n = out.read_line(&mut ready)?;
            ensure!(
                n > 0 && ready.len() <= 8192,
                "app_process did not become ready: {ready}"
            );
            if ready.lines().last() == Some("READY") {
                break;
            }
        }
        self.agent = Some(agent);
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
        Deployment::create(adb.pinned()?, jar)?.launch()
    }
}
/// Explicit one-shot probe. No ordinary session can request this over the wire.
pub fn debug_root(adb: &Adb, jar: Option<&str>) -> Result<String> {
    // Resolve once before even the first baseline query. If the selected
    // device disappears, all subsequent steps fail on that same serial.
    let selected = adb.pinned()?;
    let base = selected.doctor()?;
    let d = Deployment::create(selected, jar)?;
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
    let report = String::from_utf8(out)?.replace("\r\n", "\n");
    let sections = report
        .strip_prefix("uid=0\n[display]\n")
        .and_then(|s| s.split_once("\n[input]\n"));
    ensure!(
        sections.is_some_and(|(d, i)| !d.trim().is_empty() && !i.trim().is_empty()),
        "root probe did not confirm UID 0 with both display and input diagnostics"
    );
    Ok(format!(
        "[base]\n{base}\n[debug-root]\n{}",
        report.trim_end()
    ))
}
