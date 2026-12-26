//! Cooperative shutdown. The signal handler never runs ADB or unwinds other
//! threads. The owner closes its stream, joins the watcher and runs cleanup.
pub use crate::interrupt::requested as cancelled;
use anyhow::{Result, ensure};
use std::{
    net::{Shutdown, TcpStream},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
pub fn active() -> Result<()> {
    ensure!(!cancelled(), "cancelled");
    Ok(())
}

pub struct Watcher {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}
impl Watcher {
    pub fn new(io: &TcpStream, agent: &TcpStream) -> Result<Self> {
        let stream = io.try_clone()?;
        let mut launch = agent.try_clone()?;
        launch.set_nonblocking(true)?;
        let (stop, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            use std::io::{ErrorKind, Read};
            let mut b = [0; 1024];
            loop {
                if !matches!(
                    rx.recv_timeout(Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return;
                }
                if cancelled() {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
                match launch.read(&mut b) {
                    Ok(0) => break, // The normal exit can precede a final ACK in transit.
                    Err(e)
                        if e.kind() != ErrorKind::WouldBlock
                            && e.kind() != ErrorKind::Interrupted =>
                    {
                        let _ = stream.shutdown(Shutdown::Both);
                        break;
                    }
                    _ => (),
                }
            }
            // Keep handling Ctrl+C even if ADB closes the launch channel first.
            while matches!(
                rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                if cancelled() {
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
            }
        });
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(j) = self.worker.take() {
            let _ = j.join();
        }
    }
}
pub fn backoff(attempt: u8) -> Duration {
    Duration::from_millis((200_u64 << attempt.min(5)).min(5000))
}
pub fn wait(mut delay: Duration) -> Result<()> {
    while !delay.is_zero() {
        active()?;
        let step = delay.min(Duration::from_millis(50));
        thread::sleep(step);
        delay -= step;
    }
    active()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capped_backoff() {
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6, 255].map(|n| backoff(n).as_millis()),
            [200, 400, 800, 1600, 3200, 5000, 5000, 5000]
        );
    }
}
