//! One loopback request per connection. A fresh capability is sent only to
//! the process owning stdout. Arguments use NUL separators to preserve spaces.
use crate::{Options, session};
use anyhow::{Result, ensure};
use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};

fn request(mut conn: TcpStream, key: &str, opts: &Options) -> Result<bool> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    conn.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut input = String::new();
    (&mut conn).take(524289).read_to_string(&mut input)?;
    ensure!(input.len() <= 524288, "oversize request");
    let mut fields = input.split('\0');
    ensure!(fields.next() == Some(key), "unauthorized request");
    let args = fields.collect::<Vec<_>>();
    if args == ["quit"] {
        conn.write_all(b"OK\0")?;
        return Ok(true);
    }
    let reply = if matches!(
        args.first().copied(),
        Some("hold-test-map" | "ipc" | "frame-info" | "stream-bench" | "self-test")
    ) || args.contains(&"--debug-root")
    {
        "ERR\0command unavailable over IPC".to_string()
    } else {
        match opts.execute(&args) {
            Ok(v) => format!("OK\0{v}"),
            Err(e) => format!("ERR\0{e:#}"),
        }
    };
    conn.write_all(reply.as_bytes())?;
    Ok(false)
}
pub fn run(opts: &Options) -> Result<String> {
    let sock = TcpListener::bind(("127.0.0.1", 0))?;
    let key = session::unique()?;
    println!("READY {} {key}", sock.local_addr()?.port());
    io::stdout().flush()?;
    sock.set_nonblocking(true)?;
    while !crate::control::cancelled() {
        let (stream, _) = match sock.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_nonblocking(false)?;
        match request(stream, &key, opts) {
            Ok(true) => return Ok(String::new()),
            Ok(false) => (),
            Err(e) => eprintln!("IPC: {e}"),
        }
    }
    Ok(String::new())
}
