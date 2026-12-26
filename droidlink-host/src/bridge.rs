//! Standard ADB smart socket on the local server. Binary payloads never pass
//! through Windows console streams. Only a pinned device receives a request.
use crate::adb::Adb;
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn port() -> Result<u16> {
    if let Ok(spec) = std::env::var("ADB_SERVER_SOCKET") {
        let p = spec
            .strip_prefix("tcp:")
            .context("expected a local TCP ADB server")?;
        return Ok(p
            .strip_prefix("localhost:")
            .or_else(|| p.strip_prefix("127.0.0.1:"))
            .unwrap_or(p)
            .parse()?);
    }
    if let Ok(host) = std::env::var("ANDROID_ADB_SERVER_ADDRESS") {
        ensure!(
            matches!(host.as_str(), "localhost" | "127.0.0.1"),
            "expected a local ADB server"
        );
    }
    Ok(std::env::var("ANDROID_ADB_SERVER_PORT")
        .unwrap_or_else(|_| "5037".into())
        .parse()?)
}
fn request(io: &mut TcpStream, cmd: &str) -> Result<()> {
    ensure!(cmd.len() <= 65535, "ADB request too long");
    io.write_all(format!("{:04x}{cmd}", cmd.len()).as_bytes())?;
    let mut id = [0; 4];
    io.read_exact(&mut id)?;
    if &id == b"FAIL" {
        io.read_exact(&mut id)?;
        let n = usize::from_str_radix(std::str::from_utf8(&id)?, 16)?;
        let mut msg = vec![0; n];
        io.read_exact(&mut msg)?;
        let message = String::from_utf8_lossy(&msg);
        let lower = message.to_ascii_lowercase();
        if lower.contains("device offline")
            || lower.contains("no devices/emulators found")
            || (lower.contains("device") && lower.contains("not found"))
            || lower.contains("transport closed")
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                format!("ADB: {message}"),
            )
            .into());
        }
        bail!("ADB: {message}");
    }
    ensure!(&id == b"OKAY", "invalid ADB response");
    Ok(())
}
impl Adb {
    pub fn pinned(&self) -> Result<Adb> {
        let serial = self.text(&["get-serialno"])?;
        if serial.is_empty() || serial == "unknown" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "unable to identify selected device",
            )
            .into());
        }
        ensure!(
            self.serial
                .as_ref()
                .is_none_or(|expected| expected == &serial),
            "ADB returned a different device"
        );
        Ok(Adb {
            serial: Some(serial),
        })
    }
    pub fn service(&self, service: &str) -> Result<TcpStream> {
        let serial = self.serial.as_ref().context("device not selected")?;
        let mut io =
            TcpStream::connect_timeout(&([127, 0, 0, 1], port()?).into(), Duration::from_secs(5))?;
        io.set_nodelay(true)?;
        io.set_read_timeout(Some(Duration::from_secs(30)))?;
        io.set_write_timeout(Some(Duration::from_secs(30)))?;
        request(&mut io, &format!("host:transport:{serial}"))?;
        request(&mut io, service)?;
        Ok(io)
    }
    pub fn deploy(&self, path: &str, jar: &[u8]) -> Result<()> {
        let mut io = self.service("sync:")?;
        fn packet(io: &mut TcpStream, id: &[u8; 4], body: &[u8]) -> Result<()> {
            io.write_all(id)?;
            io.write_all(&(body.len() as u32).to_le_bytes())?;
            io.write_all(body)?;
            Ok(())
        }
        packet(&mut io, b"SEND", format!("{path},{}", 0o100400).as_bytes())?;
        for chunk in jar.chunks(65536) {
            packet(&mut io, b"DATA", chunk)?;
        }
        let mtime = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as u32;
        io.write_all(b"DONE")?;
        io.write_all(&mtime.to_le_bytes())?;
        let mut result = [0; 8];
        io.read_exact(&mut result)?;
        if &result[..4] == b"FAIL" {
            let n = u32::from_le_bytes(result[4..].try_into()?);
            ensure!(n <= 65536, "excessive ADB error");
            let mut msg = vec![0; n as usize];
            io.read_exact(&mut msg)?;
            bail!("ADB push: {}", String::from_utf8_lossy(&msg));
        }
        ensure!(&result[..4] == b"OKAY", "ADB sync failed");
        Ok(())
    }
}
