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

// Shut the connection down first so no new read can wait for data.
// On Winsock a recv already in progress can outlive SD_BOTH indefinitely
// unless the peer sends FIN. Cancel only this connection's pending I/O.
fn disconnect(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
    #[cfg(windows)]
    {
        use std::{ffi::c_void, os::windows::io::AsRawSocket};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CancelIoEx(file: *mut c_void, overlapped: *mut c_void) -> i32;
        }
        // SAFETY: the watcher owns this socket clone for the whole call.
        // A null request selects outstanding operations on the socket. The
        // caller of each operation still owns its buffer until it returns.
        // ERROR_NOT_FOUND is normal if nothing is pending.
        let _ = unsafe { CancelIoEx(stream.as_raw_socket() as *mut _, std::ptr::null_mut()) };
    }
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
                    disconnect(&stream);
                    return;
                }
                if let Some(deadline) = ended {
                    // The launch channel and the forwarded socket are
                    // independent. Allow an already sent final digest/ACK
                    // to drain, then interrupt a stranded forward. Healthy
                    // transfers, including long prefix checks, have no deadline.
                    if std::time::Instant::now() >= deadline {
                        disconnect(&stream);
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
                        disconnect(&stream);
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
    fn local_pair() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let here = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let peer = listener.accept().unwrap().0;
        for stream in [&here, &peer] {
            stream
                .set_read_timeout(Some(Duration::from_secs(6)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        (here, peer)
    }

    fn terminal(result: &std::io::Result<usize>) -> bool {
        use std::io::ErrorKind;
        match result {
            Ok(0) => true,
            Err(e) => {
                matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::NotConnected
                        | ErrorKind::BrokenPipe
                ) || cfg!(windows) && e.raw_os_error() == Some(10058)
            }
            _ => false,
        }
    }

    fn blocked_forward(cancel: bool) {
        use std::io::{Read, Write};
        use std::time::Instant;
        let (mut host, mut peer) = local_pair();
        let (launch, launch_peer) = local_pair();
        let (mut other, mut other_peer) = local_pair();
        let (other_launch, _second) = local_pair();
        let stop = Arc::new(AtomicBool::new(false));
        let _watch = scoped(stop.clone(), || Watcher::new(&host, &launch).unwrap());
        let _control = scoped(Arc::default(), || {
            Watcher::new(&other, &other_launch).unwrap()
        });
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (ready, armed) = mpsc::sync_channel(0);
        thread::scope(|scope| {
            let read = scope.spawn(|| {
                ready.send(()).unwrap();
                let first = host.read(&mut [0]);
                let first_at = Instant::now();
                let second = host.read(&mut [0]);
                (first, first_at, second, Instant::now())
            });
            armed.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(75));
            assert!(!read.is_finished());
            let cut = Instant::now();
            if cancel {
                stop.store(true, Ordering::Release);
            } else {
                launch_peer.shutdown(Shutdown::Write).unwrap();
            }
            // Never ACK the FIN or drop the peer to make the test pass.
            let observed = peer.read(&mut [0]);
            let peer_at = Instant::now();
            let (first, first_at, second, second_at) = read.join().unwrap();
            let limit = cut + Duration::from_secs(3);
            assert!(terminal(&observed) && peer_at <= limit, "peer {observed:?}");
            let interrupted = cfg!(windows)
                && first
                    .as_ref()
                    .is_err_and(|e| matches!(e.raw_os_error(), Some(10004 | 995)));
            assert!(
                first_at >= cut && first_at <= limit && (terminal(&first) || interrupted),
                "host {first:?}"
            );
            assert!(
                terminal(&second)
                    && second_at <= limit
                    && second_at.duration_since(first_at) <= Duration::from_millis(250),
                "terminal read {second:?}"
            );
        });
        other.write_all(b"ok").unwrap();
        let mut ack = [0; 2];
        other_peer.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"ok");
        assert!(!cancelled());
    }

    #[test]
    fn launch_eof_interrupts_an_already_pending_forward_read() {
        blocked_forward(false);
    }

    #[test]
    fn local_stop_interrupts_an_already_pending_forward_read() {
        blocked_forward(true);
    }

    #[test]
    fn launch_eof_keeps_final_bytes_drainable_during_grace() {
        use std::io::{Read, Write};
        let (mut io, mut peer) = local_pair();
        let (agent, owner) = local_pair();
        let guard = Watcher::new(&io, &agent).unwrap();
        owner.shutdown(Shutdown::Write).unwrap();
        thread::sleep(Duration::from_millis(175));
        peer.write_all(b"digest").unwrap();
        let mut last = [0; 6];
        io.read_exact(&mut last).unwrap();
        assert_eq!(&last, b"digest");
        io.write_all(b"ack").unwrap();
        peer.read_exact(&mut last[..3]).unwrap();
        assert_eq!(&last[..3], b"ack");
        drop(guard);
    }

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
