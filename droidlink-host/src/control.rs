//! Cooperative shutdown. The signal handler never runs ADB or unwinds other
//! threads. The owner closes its stream, joins the watcher and runs cleanup.
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

// A viewer owns just its own sessions. Only a real process interrupt is global.
// Watchers explicitly inherit this scope because thread locals do not propagate.
thread_local! {
    static LOCAL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}
pub fn cancelled() -> bool {
    crate::interrupt::requested()
        || LOCAL.with_borrow(|flag| flag.as_ref().is_some_and(|s| s.load(Ordering::Acquire)))
}
#[cfg(any(windows, test))]
pub fn scoped<T>(stop: Arc<AtomicBool>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<AtomicBool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOCAL.set(self.0.take());
        }
    }
    let _restore = Restore(LOCAL.replace(Some(stop)));
    f()
}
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
        let scope = LOCAL.with_borrow(Clone::clone);
        let worker = thread::spawn(move || {
            LOCAL.set(scope);
            use std::io::{ErrorKind, Read};
            let mut b = [0; 1024];
            let mut ended = None;
            loop {
                if !matches!(
                    rx.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return;
                }
                if cancelled() {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
                if let Some(deadline) = ended {
                    // The launch channel and the forwarded socket are
                    // independent. Allow an already sent final digest/ACK
                    // to drain, then interrupt a stranded forward. Healthy
                    // transfers, including long prefix checks, have no deadline.
                    if std::time::Instant::now() >= deadline {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    continue;
                }
                match launch.read(&mut b) {
                    Ok(0) => {
                        ended = Some(std::time::Instant::now() + Duration::from_millis(750));
                    }
                    Err(e)
                        if e.kind() != ErrorKind::WouldBlock
                            && e.kind() != ErrorKind::Interrupted =>
                    {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    _ => (),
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
    fn closing_one_view_only_interrupts_its_own_watcher() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let pair = || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let b = listener.accept().unwrap().0;
            b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            (a, b)
        };
        let (io1, mut p1) = pair();
        let (io2, mut p2) = pair();
        let (agent1, _guard1) = pair();
        let (agent2, _guard2) = pair();
        let stop = Arc::new(AtomicBool::new(false));
        let _a = scoped(stop.clone(), || Watcher::new(&io1, &agent1).unwrap());
        let _b = scoped(Arc::default(), || Watcher::new(&io2, &agent2).unwrap());
        stop.store(true, Ordering::Release);
        assert_eq!(p1.read(&mut [0u8]).unwrap(), 0);
        assert!(!cancelled());
        (&io2).write_all(b"v4").unwrap();
        let mut second = [0; 2];
        p2.read_exact(&mut second).unwrap();
        assert_eq!(&second, b"v4");
        scoped(stop, || assert!(cancelled()));
        assert!(!cancelled());
    }
    #[test]
    fn capped_backoff() {
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6, 255].map(|n| backoff(n).as_millis()),
            [200, 400, 800, 1600, 3200, 5000, 5000, 5000]
        );
    }
}
