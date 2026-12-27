//! Bounded input path. Socket round trips never run on the window thread.
#![cfg_attr(not(windows), allow(dead_code))]
use anyhow::Result;
#[cfg(test)]
use anyhow::ensure;
use droidlink_proto::{
    Header, Kind,
    controls::{Command, Reply},
    touch::{DOWN, Event, MOVE, POINTER_DOWN, POINTER_UP, Point, UP},
};
use std::{
    collections::VecDeque,
    net::TcpStream,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
pub type Coord = (u32, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Start,
    Drag,
    End,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Touch(Phase, Coord, Option<Coord>),
    Request(Command),
    Copy(u32),
    TogglePower,
}
pub enum Feedback {
    Copied(u64, u32, String),
    Delivered(Kind),
    Uploaded,
    Status(&'static str),
}

#[derive(Default)]
struct Pending {
    connected: bool,
    generation: u64,
    actions: VecDeque<Action>,
}
#[derive(Clone, Default)]
pub struct InputQueue(Arc<(Mutex<Pending>, Condvar)>);

impl InputQueue {
    pub fn connected(&self) -> bool {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner()).connected
    }
    pub fn connection(&self, ready: bool) {
        let mut q = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        q.actions.clear();
        q.generation = q.generation.wrapping_add(1);
        q.connected = ready;
        self.0.1.notify_all();
    }
    pub fn current(&self, epoch: u64) -> bool {
        let q = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        q.connected && q.generation == epoch
    }
    /// Drop *all* pending commands from the old geometry, including taps,
    /// wheel, text and clipboard requests. Cancel an already transmitted DOWN.
    pub fn invalidate(&self) {
        let mut q = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        q.generation = q.generation.wrapping_add(1);
        q.actions.clear();
        if q.connected {
            q.actions.push_back(Action::Request(Command::CancelTouch));
            self.0.1.notify_one();
        }
    }
    pub fn enqueue(&self, action: Action) -> bool {
        let (lock, cv) = &*self.0;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !q.connected {
            return false;
        }
        if let Some(last) = q.actions.back_mut() {
            match (last, &action) {
                (old @ Action::Touch(Phase::Drag, ..), Action::Touch(Phase::Drag, ..)) => {
                    *old = action;
                    return true;
                }
                (Action::Request(Command::Text(a)), Action::Request(Command::Text(b)))
                    if a.len() + b.len() <= 1024 =>
                {
                    a.push_str(b);
                    return true;
                }
                _ => {}
            }
        }
        // Do not drop an UP when an application or clipboard reader stalls.
        // A forced cancel takes precedence over queued motion and stale input.
        if matches!(action, Action::Request(Command::CancelTouch)) {
            q.actions.retain(|a| {
                !matches!(a, Action::Touch(..) | Action::Request(Command::CancelTouch))
            });
        } else if q.actions.len() >= 63 && !matches!(action, Action::Touch(Phase::End, ..)) {
            return false;
        }
        if q.actions.len() >= 64 {
            q.actions.retain(|a| {
                !matches!(a, Action::Touch(..) | Action::Request(Command::CancelTouch))
            });
            if q.actions.len() >= 64 {
                q.actions.pop_back();
            }
            q.actions.push_back(Action::Request(Command::CancelTouch));
        } else {
            q.actions.push_back(action);
        }
        cv.notify_one();
        true
    }
    #[cfg(test)]
    fn next(&self, timeout: Duration) -> Option<Action> {
        self.take(timeout).map(|(_, action)| action)
    }
    fn take(&self, timeout: Duration) -> Option<(u64, Action)> {
        let (lock, cv) = &*self.0;
        let q = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut q, _) = cv
            .wait_timeout_while(q, timeout, |q| q.actions.is_empty() && q.connected)
            .unwrap_or_else(|e| e.into_inner());
        q.actions.pop_front().map(|a| (q.generation, a))
    }
}

#[derive(Default)]
pub struct Characters(Option<u16>);
impl Characters {
    pub fn accept(&mut self, unit: u16) -> Option<char> {
        let hi = self.0.take();
        match unit {
            0xd800..=0xdbff => {
                self.0 = Some(unit);
                None
            }
            0xdc00..=0xdfff => char::from_u32(
                0x10000 + (u32::from(hi?) - 0xd800) * 1024 + u32::from(unit) - 0xdc00,
            ),
            0..=31 | 127 => None,
            _ => char::from_u32(u32::from(unit)),
        }
    }
}

/// Windows VK codes to Android KeyEvent key codes. Printable characters
/// normally arrive through WM_CHAR after layout and IME translation.
pub fn key_code(vk: u16, chord: bool) -> Option<u32> {
    Some(match vk {
        0x08 => 67,
        0x09 => 61,
        0x0d => 66,
        0x1b => 111,
        0x20 if chord => 62,
        0x21 => 92,
        0x22 => 93,
        0x23 => 123,
        0x24 => 122,
        0x25 => 21,
        0x26 => 19,
        0x27 => 22,
        0x28 => 20,
        0x2d => 124,
        0x2e => 112,
        0x30..=0x39 if chord => u32::from(vk) - 0x30 + 7,
        0x41..=0x5a if chord => u32::from(vk) - 0x41 + 29,
        0x70..=0x7b => u32::from(vk) - 0x70 + 131,
        0x7c..=0x87 => u32::from(vk) - 0x7c + 326,
        0xa6 => 4,
        0xa7 => 125,
        _ => return None,
    })
}

fn send_touch(
    io: &mut TcpStream,
    display: u32,
    seq: &mut u32,
    action: u8,
    pts: &[Coord],
) -> Result<()> {
    let points = pts
        .iter()
        .enumerate()
        .map(|(i, &(x, y))| Point { id: i as u8, x, y })
        .collect();
    Event {
        action,
        index: u8::from(matches!(action, POINTER_UP | POINTER_DOWN)),
        ms: 0,
        points,
    }
    .send(io, display, *seq)?;
    *seq = seq.wrapping_add(1);
    Ok(())
}
/// Queue entries are consumed once. Only commands submitted after a fresh
/// connection handshake can reach a new input session.
pub fn drive(
    io: &mut TcpStream,
    display: u32,
    queue: &InputQueue,
    stop: &AtomicBool,
    mut feedback: impl FnMut(Feedback),
) -> Result<()> {
    io.set_read_timeout(Some(Duration::from_secs(5)))?;
    io.set_write_timeout(Some(Duration::from_secs(5)))?;
    Header::new(Kind::LiveTouch, display, 0).send(io, &[])?;
    let mut bytes = vec![];
    Header::receive(io, &mut bytes)?.expect(Kind::Ack, display, 0)?;
    let mut next = 1u32;
    let mut live = None;
    let mut touch_seq = 0u32;
    // A power override belongs to this connection. Only an ACK may change
    // our idea of its state. Android releases it when the connection ends.
    let mut panel_off = false;
    let mut since = Instant::now();
    queue.connection(true);
    struct Disconnect<'a>(&'a InputQueue);
    impl Drop for Disconnect<'_> {
        fn drop(&mut self) {
            self.0.connection(false);
        }
    }
    let _disconnect = Disconnect(queue);
    while !stop.load(Ordering::Acquire) && !crate::control::cancelled() {
        let Some((generation, action)) = queue.take(Duration::from_millis(40)) else {
            if since.elapsed() >= Duration::from_secs(2) {
                Header::new(Kind::Ping, 0, 0).send(io, &[])?;
                Header::receive(io, &mut bytes)?.expect(Kind::Pong, 0, 0)?;
                since = Instant::now();
            }
            continue;
        };
        since = Instant::now();
        if !queue.current(generation) {
            continue;
        }
        let (command, clipboard_version) = match action {
            Action::Touch(phase, a, b) => {
                let two = b.is_some();
                if phase == Phase::Start {
                    if live.is_some() {
                        continue;
                    }
                    live = Some(two);
                    touch_seq = 0;
                    send_touch(io, display, &mut touch_seq, DOWN, &[a])?;
                    if let Some(b) = b {
                        send_touch(io, display, &mut touch_seq, POINTER_DOWN, &[a, b])?;
                    }
                } else if live == Some(two) {
                    if phase == Phase::Drag {
                        if let Some(b) = b {
                            send_touch(io, display, &mut touch_seq, MOVE, &[a, b])?;
                        } else {
                            send_touch(io, display, &mut touch_seq, MOVE, &[a])?;
                        }
                    } else {
                        if let Some(b) = b {
                            send_touch(io, display, &mut touch_seq, POINTER_UP, &[a, b])?;
                        }
                        send_touch(io, display, &mut touch_seq, UP, &[a])?;
                        Header::receive(io, &mut bytes)?.expect(Kind::Ack, display, 0)?;
                        live = None;
                    }
                }
                continue;
            }
            Action::Request(command) => (command, None),
            Action::Copy(version) => (Command::Copy, Some(version)),
            Action::TogglePower => {
                if display != 0 {
                    feedback(Feedback::Status(
                        "Panel power is available on display 0 only",
                    ));
                    continue;
                }
                (Command::ScreenPower { on: panel_off }, None)
            }
        };
        if matches!(command, Command::CancelTouch) {
            live = None;
        }
        command.send(io, display, next)?;
        match command.reply(io, display, next)? {
            Reply::Done => match command {
                Command::Key { .. } => feedback(Feedback::Delivered(Kind::Key)),
                Command::Scroll { .. } => feedback(Feedback::Delivered(Kind::Scroll)),
                Command::ScreenPower { on } => {
                    panel_off = !on;
                    eprintln!("panel display={display} on={on} accepted=true");
                    feedback(Feedback::Status(if on {
                        "Panel override released"
                    } else {
                        "Panel off · Alt+O to restore"
                    }));
                }
                _ => {}
            },
            Reply::Clipboard(s) => {
                if let Some(version) = clipboard_version {
                    feedback(Feedback::Copied(generation, version, s));
                }
            }
            Reply::Unavailable | Reply::InputRejected
                if matches!(command, Command::ScreenPower { .. }) =>
            {
                eprintln!(
                    "panel display={display} accepted=false (unsupported or permission denied)"
                );
                feedback(Feedback::Status(
                    "Panel control unsupported or denied by Android",
                ));
            }
            Reply::Unavailable => feedback(Feedback::Status("Text or clipboard unavailable")),
            Reply::InputRejected => feedback(Feedback::Status("Android input rejected")),
        }
        next = next.wrapping_add(1).max(1);
    }
    let _ = Header::new(Kind::End, display, 0).send(io, &[]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout_keys_and_surrogate_pairs() {
        for (vk, code) in [
            (0x08, 67),
            (0x0d, 66),
            (0x25, 21),
            (0x2e, 112),
            (0x70, 131),
            (0x7b, 142),
            (0x87, 337),
        ] {
            assert_eq!(key_code(vk, false), Some(code));
        }
        assert_eq!(key_code(0x41, true), Some(29));
        assert_eq!(key_code(0x41, false), None);
        let mut chars = Characters::default();
        assert_eq!(
            "中😃文"
                .encode_utf16()
                .filter_map(|c| chars.accept(c))
                .collect::<String>(),
            "中😃文"
        );
        assert_eq!(chars.accept(0xd800), None);
        assert_eq!(chars.accept(13), None);
        assert_eq!(chars.accept(0xdc00), None);
        assert_eq!(chars.accept(3), None);
    }
    #[test]
    fn queue_coalesces_motion_reserves_release_and_drops_disconnected_input() {
        let q = InputQueue::default();
        let touch = |phase, x| Action::Touch(phase, (x, 2), None);
        assert!(!q.enqueue(touch(Phase::Start, 1)));
        q.connection(true);
        assert!(q.enqueue(touch(Phase::Start, 1)));
        for i in 1..=2000 {
            assert!(q.enqueue(touch(Phase::Drag, i)));
        }
        for i in 0..61 {
            assert!(q.enqueue(Action::Copy(i)));
        }
        assert!(!q.enqueue(Action::Copy(99)));
        assert!(q.enqueue(touch(Phase::End, 2000)));
        assert_eq!(q.next(Duration::ZERO), Some(touch(Phase::Start, 1)));
        assert_eq!(q.next(Duration::ZERO), Some(touch(Phase::Drag, 2000)));
        for i in 0..61 {
            assert_eq!(q.next(Duration::ZERO), Some(Action::Copy(i)));
        }
        assert_eq!(q.next(Duration::ZERO), Some(touch(Phase::End, 2000)));
        assert!(q.enqueue(touch(Phase::Start, 41)));
        q.connection(false);
        q.connection(true);
        assert_eq!(q.next(Duration::ZERO), None);
    }
    #[test]
    fn rotation_discards_old_click_wheel_copy_paste_and_surrogate_context() {
        let q = InputQueue::default();
        q.connection(true);
        let send = |a| assert!(q.enqueue(a));
        send(Action::Touch(Phase::Start, (10, 20), None));
        let (old, _) = q.take(Duration::ZERO).unwrap();
        assert!(q.current(old));
        send(Action::Touch(Phase::End, (10, 20), None));
        send(Action::Request(Command::Scroll {
            x: 8,
            y: 3,
            vertical: 60,
            horizontal: 0,
        }));
        send(Action::Copy(31));
        send(Action::Request(Command::Paste("stale".to_string())));
        q.invalidate();
        assert!(!q.current(old));
        assert_eq!(
            q.next(Duration::ZERO),
            Some(Action::Request(Command::CancelTouch))
        );
        assert_eq!(q.next(Duration::ZERO), None);
        send(Action::Copy(32));
        let (new, _) = q.take(Duration::ZERO).unwrap();
        assert!(q.current(new) && new != old);
        q.connection(false);
        assert!(!q.current(new));
    }
    #[test]
    fn panel_toggle_retries_off_only_on_a_new_keypress_after_a_denial() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let queue = InputQueue::default();
        let tx = queue.clone();
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let server = std::thread::spawn(move || -> Result<()> {
            let mut peer = listener.accept()?.0;
            peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut data = Vec::new();
            Header::receive(&mut peer, &mut data)?.expect(Kind::LiveTouch, 0, 0)?;
            Header::new(Kind::Ack, 0, 0).send(&mut peer, &[])?;
            let start = Instant::now();
            while !tx.connected() {
                ensure!(start.elapsed() < Duration::from_secs(2));
                std::thread::yield_now();
            }
            for (seq, on) in [(1, 0u8), (2, 0), (3, 1)] {
                assert!(tx.enqueue(Action::TogglePower));
                Header::receive(&mut peer, &mut data)?.expect(Kind::ScreenPower, 0, seq)?;
                assert_eq!(data, [on]);
                if seq == 1 {
                    Header::new(Kind::Rejected, 0, seq).send(&mut peer, &2u32.to_be_bytes())?;
                } else {
                    if seq == 3 {
                        flag.store(true, Ordering::Release);
                    }
                    Header::new(Kind::Ack, 0, seq).send(&mut peer, &[])?;
                }
            }
            Header::receive(&mut peer, &mut data)?.expect(Kind::End, 0, 0)?;
            Ok(())
        });
        let mut notes = Vec::new();
        drive(&mut client, 0, &queue, &done, |f| {
            if let Feedback::Status(s) = f {
                notes.push(s);
            }
        })?;
        server.join().unwrap()?;
        assert_eq!(notes.len(), 3);
        assert!(
            notes[0].contains("denied")
                && notes[1].contains("off")
                && notes[2].contains("released")
        );
        Ok(())
    }
    #[test]
    fn multiplex_controls_touch_pinch_and_denial_without_replay() -> Result<()> {
        use droidlink_proto::touch::State;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let queue = InputQueue::default();
        let tx = queue.clone();
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let server = std::thread::spawn(move || -> Result<()> {
            let mut peer = listener.accept()?.0;
            peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut data = vec![];
            Header::receive(&mut peer, &mut data)?.expect(Kind::LiveTouch, 17, 0)?;
            Header::new(Kind::Ack, 17, 0).send(&mut peer, &[])?;
            let start = Instant::now();
            let p = Some((200, 60));
            while !tx.enqueue(Action::Touch(Phase::Start, (320, 70), p)) {
                ensure!(start.elapsed() < Duration::from_secs(2));
                std::thread::yield_now();
            }
            assert!(tx.enqueue(Action::Touch(Phase::Drag, (300, 71), p)));
            assert!(tx.enqueue(Action::Touch(Phase::End, (300, 71), p)));
            assert!(tx.enqueue(Action::Copy(99)));
            assert!(tx.enqueue(Action::Request(Command::Text("中文".to_string()))));
            assert!(tx.enqueue(Action::Request(Command::Text("🐧".to_string()))));
            let mut touch = State::default();
            for (i, action) in [DOWN, POINTER_DOWN, MOVE, POINTER_UP, UP]
                .into_iter()
                .enumerate()
            {
                let h = Header::receive(&mut peer, &mut data)?;
                h.expect(Kind::Touch, 17, i as u32)?;
                let ev = Event::decode(h, &data)?;
                assert_eq!(ev.action, action);
                touch.apply(&ev)?;
            }
            assert!(touch.idle());
            Header::new(Kind::Ack, 17, 0).send(&mut peer, &[])?;
            Header::receive(&mut peer, &mut data)?.expect(Kind::Copy, 17, 1)?;
            Header::new(Kind::Rejected, 17, 1).send(&mut peer, &1u32.to_be_bytes())?;
            Header::receive(&mut peer, &mut data)?.expect(Kind::Text, 17, 2)?;
            assert_eq!(data, "中文🐧".as_bytes());
            flag.store(true, Ordering::Release);
            Header::new(Kind::Ack, 17, 2).send(&mut peer, &[])?;
            Header::receive(&mut peer, &mut data)?.expect(Kind::End, 17, 0)?;
            Ok(())
        });
        let mut refused = false;
        drive(&mut client, 17, &queue, &done, |feedback| {
            refused = matches!(feedback, Feedback::Status(_))
        })?;
        server.join().unwrap()?;
        assert!(refused);
        Ok(())
    }
}
