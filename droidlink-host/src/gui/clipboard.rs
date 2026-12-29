// SPDX-License-Identifier: MIT OR Apache-2.0
//! Focus-bound text synchronization. No system clipboard reads or session I/O
//! take place in the window callback. Never log clipboard contents or digests.
use super::{
    input::{Action, ClipboardChanges, Feedback, InputQueue},
    native,
};
use crate::{clipboard::Link, control, session::DisplayLink};
use anyhow::{Result, ensure};
use droidlink_proto::controls::Command;
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::GetForegroundWindow};

#[path = "clipboard_check.rs"]
mod check;
pub(super) use check::run as self_test;

// The Win32 sequence rejects races with other applications. The input
// generation rejects stale user requests after focus, geometry or reconnect.
#[derive(Clone, Copy)]
struct Stamp {
    epoch: u64,
    version: u32,
}
pub enum Intent {
    Pull,
    Push,
    Paste,
    Selected(String),
}
struct Work(Stamp, Intent);
type Updates = Arc<Mutex<ClipboardChanges>>;

const WAITING: u8 = 0;
const CONNECTED: u8 = 1;
const UNAVAILABLE: u8 = 2;
const BACKOFF: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(500);

pub struct Client {
    _listener: Option<native::Listener>,
    auto: bool,
    ready: Arc<AtomicBool>,
    health: Arc<AtomicU8>,
    events: Updates,
    tx: SyncSender<Work>,
}

pub struct Worker {
    owner: usize,
    auto: bool,
    ready: Arc<AtomicBool>,
    health: Arc<AtomicU8>,
    events: Updates,
    rx: Receiver<Work>,
    input: InputQueue,
    notice: SyncSender<Feedback>,
    target: DisplayLink,
}

impl Client {
    pub fn new(
        hwnd: HWND,
        auto: bool,
        input: InputQueue,
        notice: SyncSender<Feedback>,
        target: DisplayLink,
    ) -> (Self, Worker) {
        let listener = if auto {
            native::Listener::register(hwnd)
                .map_err(|_| {
                    eprintln!("clipboard listener unavailable, automatic sync disabled");
                    let _ = notice.try_send(Feedback::Status("Automatic clipboard unavailable"));
                })
                .ok()
        } else {
            None
        };
        let auto = listener.is_some();
        let (tx, rx) = mpsc::sync_channel(4);
        let ready = Arc::new(AtomicBool::new(false));
        let health = Arc::new(AtomicU8::new(WAITING));
        let events = Updates::default();
        let worker = Worker {
            owner: hwnd.0 as usize,
            auto,
            ready: ready.clone(),
            health: health.clone(),
            events: events.clone(),
            rx,
            input,
            notice,
            target,
        };
        (
            Self {
                _listener: listener,
                auto,
                ready,
                health,
                events,
                tx,
            },
            worker,
        )
    }
    pub fn focus(&mut self, active: bool) {
        if self.auto {
            // Do not send text that was already present on attach or refocus.
            let version = native::clipboard_version();
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset(version);
        }
        self.ready.store(active, Ordering::Release);
    }
    pub fn changed(&mut self, input: &InputQueue) {
        if !self.auto || !self.ready.load(Ordering::Acquire) {
            return;
        }
        let version = native::clipboard_version();
        let epoch = input.epoch();
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .changed(epoch, version);
    }
    pub fn submit(&self, epoch: u64, version: u32, intent: Intent) -> bool {
        self.ready.load(Ordering::Acquire)
            && self
                .tx
                .try_send(Work(Stamp { epoch, version }, intent))
                .is_ok()
    }
    pub fn status(&self) -> super::hud::Clip {
        use super::hud::Clip;
        if !self.auto {
            return Clip::Off;
        }
        if !self.ready.load(Ordering::Acquire) {
            return Clip::Idle;
        }
        match self.health.load(Ordering::Acquire) {
            CONNECTED => Clip::Auto,
            UNAVAILABLE => Clip::Unavailable,
            _ => Clip::Waiting,
        }
    }
}

#[derive(Default)]
struct History {
    version: Option<u32>,
    last: Option<[u8; 32]>,
}
impl History {
    fn remember(&mut self, version: u32, text: &str) {
        self.version = Some(version);
        self.last = Some(Sha256::digest(text.as_bytes()).into());
    }
    fn same_text(&self, text: &str) -> bool {
        self.last == Some(Sha256::digest(text.as_bytes()).into())
    }
    fn read(&self, hwnd: HWND, version: u32, explicit: bool) -> Result<Option<String>> {
        if !explicit && self.version == Some(version) {
            return Ok(None);
        }
        ensure!(version == native::clipboard_version(), "clipboard changed");
        let text = native::read_clipboard(hwnd)?;
        ensure!(version == native::clipboard_version(), "clipboard changed");
        Ok((explicit || !self.same_text(&text)).then_some(text))
    }
    fn publish(
        &mut self,
        hwnd: HWND,
        version: u32,
        text: &str,
        explicit: bool,
        current: impl FnOnce() -> bool,
    ) -> Result<bool> {
        if !explicit && self.same_text(text) {
            return Ok(false);
        }
        let written = native::write_clipboard(hwnd, version, text, current)?;
        self.remember(written, text);
        Ok(true)
    }
}

struct State {
    epoch: u64,
    history: History,
    link: Option<Link>,
    poll_at: Instant,
}
impl State {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            history: History::default(),
            link: None,
            poll_at: Instant::now(),
        }
    }
}

impl Worker {
    fn owner(&self) -> HWND {
        // The owner joins this worker before destroying its HWND.
        HWND(self.owner as _)
    }
    fn active(&self) -> Option<u64> {
        if !self.ready.load(Ordering::Acquire)
            || control::cancelled()
            || unsafe { GetForegroundWindow() } != self.owner()
        {
            return None;
        }
        self.input.epoch()
    }
    fn note(&self, epoch: u64, text: &'static str) {
        if self.active() == Some(epoch) {
            let _ = self.notice.try_send(Feedback::Status(text));
        }
    }
    fn connected<T>(
        &self,
        s: &mut State,
        version: u32,
        f: impl FnOnce(&mut Link) -> Result<T>,
    ) -> Result<T> {
        // On a new session connect only reads a revision, never prior contents.
        // A foreground transition while the link opens cancels the operation.
        let result = (|| {
            if s.link.is_none() {
                s.link = Some(Link::connect(&self.target)?);
            }
            ensure!(
                self.active() == Some(s.epoch) && native::clipboard_version() == version,
                "clipboard request expired"
            );
            f(s.link.as_mut().expect("connected"))
        })();
        if result.is_err() || !self.auto {
            s.link.take();
        }
        if result.is_err() {
            s.poll_at = Instant::now() + BACKOFF;
            if self.health.swap(UNAVAILABLE, Ordering::AcqRel) != UNAVAILABLE {
                self.note(s.epoch, "Android clipboard unavailable or changed");
            }
        } else {
            self.health.store(CONNECTED, Ordering::Release);
        }
        result
    }
    fn process(&self, s: &mut State, Work(stamp, intent): Work, explicit: bool) -> Result<()> {
        let Stamp { epoch, version } = stamp;
        if epoch != s.epoch || self.active() != Some(epoch) {
            return Ok(());
        }
        let current = || self.active() == Some(epoch);
        match intent {
            Intent::Selected(text) => {
                s.history
                    .publish(self.owner(), version, &text, true, current)?;
                self.note(epoch, "Copied selection from Android");
            }
            Intent::Pull => {
                let result =
                    self.connected(
                        s,
                        version,
                        |link| {
                            if explicit { link.read() } else { link.poll() }
                        },
                    )?;
                if let Some(text) = result {
                    if s.history
                        .publish(self.owner(), version, &text, explicit, current)?
                        && explicit
                    {
                        self.note(epoch, "Copied from Android");
                    }
                } else if explicit {
                    self.note(epoch, "No usable Android clipboard text");
                }
            }
            Intent::Push | Intent::Paste => {
                let Some(text) = s.history.read(self.owner(), version, explicit)? else {
                    return Ok(());
                };
                if !current() {
                    return Ok(());
                }
                if matches!(intent, Intent::Paste) {
                    // Android's Paste sets the text and injects one paste.
                    // Rechecking the epoch and enqueueing are a single step.
                    ensure!(
                        self.input.enqueue_if_current(
                            Some(epoch),
                            Action::Request(Command::Paste(text.clone()))
                        ),
                        "paste expired"
                    );
                } else {
                    self.connected(s, version, |link| link.write(&text))?;
                    if explicit {
                        self.note(epoch, "Copied to Android");
                    }
                }
                s.history.remember(version, &text);
            }
        }
        Ok(())
    }
    pub fn run(self) {
        let mut session: Option<State> = None;
        while !control::cancelled() {
            let request = match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(work) => Some(work),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            };
            let Some(epoch) = self.active() else {
                session.take();
                self.health.store(WAITING, Ordering::Release);
                continue;
            };
            if session.as_ref().is_none_or(|s| s.epoch != epoch) {
                session = Some(State::new(epoch));
            }
            let s = session.as_mut().expect("current session");
            if let Some(work) = request {
                if self.process(s, work, true).is_err() {
                    self.note(epoch, "Clipboard busy, changed or unsupported");
                }
                continue;
            }
            if !self.auto {
                continue;
            }
            let (version, changed) = self
                .events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(epoch);
            let stamp = Stamp { epoch, version };
            if changed {
                let _ = self.process(s, Work(stamp, Intent::Push), false);
            } else if Instant::now() >= s.poll_at && version == native::clipboard_version() {
                s.poll_at = Instant::now() + POLL;
                let _ = self.process(s, Work(stamp, Intent::Pull), false);
            }
        }
    }
}
