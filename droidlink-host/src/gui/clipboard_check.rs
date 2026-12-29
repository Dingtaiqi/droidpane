// SPDX-License-Identifier: MIT OR Apache-2.0
//! Local-only Win32 clipboard integration test. A desktop alone does not
//! isolate clipboard data. Require a freshly created noninteractive station.
use super::{History, native};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};
use windows::{
    Win32::{Foundation::HWND, System::Threading::GetCurrentThreadId, UI::WindowsAndMessaging::*},
    core::w,
};
type Handle = *mut c_void;
const CWF_CREATE_ONLY: u32 = 1;
const GENERIC_ALL: u32 = 0x10000000;
const WSF_VISIBLE: u32 = 1;
const UOI_FLAGS: i32 = 1;
const UOI_NAME: i32 = 2;
#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowStationW(
        name: *const u16,
        flags: u32,
        access: u32,
        security: *const c_void,
    ) -> Handle;
    fn CloseWindowStation(handle: Handle) -> i32;
    fn GetProcessWindowStation() -> Handle;
    fn SetProcessWindowStation(handle: Handle) -> i32;
    fn GetUserObjectInformationW(
        handle: Handle,
        index: i32,
        out: *mut c_void,
        size: u32,
        used: *mut u32,
    ) -> i32;
    fn CreateDesktopW(
        name: *const u16,
        device: *const u16,
        mode: *const c_void,
        flags: u32,
        access: u32,
        security: *const c_void,
    ) -> Handle;
    fn CloseDesktop(handle: Handle) -> i32;
    fn SetThreadDesktop(handle: Handle) -> i32;
    fn GetThreadDesktop(id: u32) -> Handle;
}
fn name(handle: Handle) -> Result<String> {
    let mut units = [0u16; 256];
    let mut bytes = 0;
    ensure!(
        unsafe {
            GetUserObjectInformationW(
                handle,
                UOI_NAME,
                units.as_mut_ptr().cast(),
                size_of_val(&units) as u32,
                &mut bytes,
            )
        } != 0,
        "cannot verify private object name"
    );
    let n = units
        .iter()
        .position(|&c| c == 0)
        .context("station name too long")?;
    ensure!(n > 0, "missing private object name");
    Ok(String::from_utf16(&units[..n])?)
}
fn private_name(handle: Handle) -> Result<String> {
    // USEROBJECTFLAGS has two BOOLs followed by dwFlags.
    let mut flags = [0u32; 3];
    let mut n = 0;
    ensure!(
        unsafe {
            GetUserObjectInformationW(
                handle,
                UOI_FLAGS,
                flags.as_mut_ptr().cast(),
                size_of_val(&flags) as u32,
                &mut n,
            )
        } != 0
            && flags[2] & WSF_VISIBLE == 0,
        "refusing a visible window station"
    );
    let value = name(handle)?;
    ensure!(
        !value.eq_ignore_ascii_case("WinSta0"),
        "refusing an interactive clipboard"
    );
    Ok(value)
}
struct Station(Handle, Handle);
impl Drop for Station {
    fn drop(&mut self) {
        unsafe {
            SetProcessWindowStation(self.0);
            CloseWindowStation(self.1);
        }
    }
}
struct Desktop(Handle);
impl Drop for Desktop {
    fn drop(&mut self) {
        unsafe {
            CloseDesktop(self.0);
        }
    }
}
struct Owner(HWND);
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

pub fn run() -> Result<()> {
    let original = unsafe { GetProcessWindowStation() };
    ensure!(!original.is_null(), "missing current window station");
    // Named stations may be restricted by policy. With a null name Windows
    // chooses one from the logon identifier. Never open a pre-existing one.
    let label = crate::session::unique()?;
    let wide: Vec<_> = label.encode_utf16().chain(Some(0)).collect();
    let open =
        |name| unsafe { CreateWindowStationW(name, CWF_CREATE_ONLY, GENERIC_ALL, ptr::null()) };
    let mut private = open(wide.as_ptr());
    if private.is_null() {
        private = open(ptr::null());
    }
    ensure!(
        !private.is_null() && private != original,
        "cannot allocate a private station, clipboard untouched"
    );
    let _guard = Station(original, private);
    let station = private_name(private)?;
    ensure!(
        unsafe { SetProcessWindowStation(private) } != 0,
        "cannot select isolated station"
    );
    let desktop = Desktop(unsafe {
        CreateDesktopW(
            wide.as_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            GENERIC_ALL,
            ptr::null(),
        )
    });
    ensure!(!desktop.0.is_null(), "cannot create private desktop");
    let raw = desktop.0 as usize;
    let reply = std::thread::spawn(move || -> Result<()> {
        ensure!(
            unsafe { SetThreadDesktop(raw as Handle) } != 0,
            "cannot select isolated desktop"
        );
        ensure!(
            name(unsafe { GetThreadDesktop(GetCurrentThreadId()) })? == label,
            "unexpected thread desktop"
        );
        // Only now can a test use the clipboard. This process never calls
        // SwitchDesktop, creates a visible window or synthesizes system input.
        let owner = Owner(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                1,
                1,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        });
        ensure!(
            private_name(unsafe { GetProcessWindowStation() })? == station,
            "unexpected station"
        );
        exercise(owner.0)
    })
    .join()
    .map_err(|_| anyhow::anyhow!("clipboard check stopped"))?;
    reply?;
    drop(desktop);
    drop(_guard);
    ensure!(
        unsafe { GetProcessWindowStation() } == original,
        "could not restore process station"
    );
    crate::report!(
        "PASS clipboard-self-test isolated_station=true host_to_peer=1 peer_to_host=1 echoes=0 listener=true unicode=true stale_rejected=true oversized_rejected=true wire=tcp-loopback stale_generation=true replay_rejected=true"
    );
    Ok(())
}

fn changed(hwnd: HWND) -> Result<u32> {
    let start = Instant::now();
    loop {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.hwnd == hwnd && message.message == WM_CLIPBOARDUPDATE {
                return Ok(native::clipboard_version());
            }
            unsafe {
                DispatchMessageW(&message);
            }
        }
        ensure!(
            start.elapsed() < Duration::from_secs(2),
            "no clipboard update message"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn exercise(hwnd: HWND) -> Result<()> {
    let _listener = native::Listener::register(hwnd)?;
    let mut history = History::default();
    let first = "host\n文字 📋";
    let second = "peer\n回送 🎨";
    let initial = native::clipboard_version();
    native::write_clipboard(hwnd, initial, first, || true)?;
    let version = changed(hwnd)?;
    let sent = history
        .read(hwnd, version, false)?
        .context("missing host update")?;
    ensure!(
        sent == first && version != initial,
        "host readback mismatch"
    );
    let mut changes = crate::gui::input::ClipboardChanges::default();
    changes.reset(initial);
    changes.changed(Some(1), version);
    changes.changed(Some(1), version);
    ensure!(
        changes.take(1) == (version, true) && changes.take(1) == (version, false),
        "duplicate local update"
    );
    let incoming = protocol_round_trip(&sent, second)?;
    history.remember(version, &sent);
    ensure!(
        !history.publish(hwnd, version, &sent, false, || true)?,
        "unexpected return echo"
    );
    ensure!(
        history.publish(hwnd, version, &incoming, false, || true)?,
        "missing peer update"
    );
    let latest = changed(hwnd)?;
    ensure!(
        latest != version && history.read(hwnd, latest, false)?.is_none(),
        "clipboard loop"
    );
    ensure!(
        history.read(hwnd, latest, true)?.as_deref() == Some(second),
        "explicit pull mismatch"
    );
    ensure!(
        history
            .publish(hwnd, version, first, true, || true)
            .is_err(),
        "accepted stale update"
    );
    ensure!(
        history
            .publish(hwnd, latest, first, true, || false)
            .is_err(),
        "ignored focus loss"
    );
    let large = "a".repeat(droidlink_proto::MAX_CLIP as usize + 1);
    for invalid in ["", "x\0y", &large] {
        ensure!(
            history
                .publish(hwnd, latest, invalid, true, || true)
                .is_err(),
            "invalid text accepted"
        );
    }
    ensure!(
        native::read_clipboard(hwnd)? == second,
        "rejected update changed clipboard"
    );
    Ok(())
}

// Each case uses two local, bounded blocking sockets. The real client issues
// requests, while this endpoint checks the wire fields without sharing the
// client state machine. Only synthetic markers enter the test connection.
fn protocol_round_trip(host_text: &str, device_text: &str) -> Result<String> {
    use droidlink_proto::{Header, Kind, clipboard::Client};
    use std::net::{TcpListener, TcpStream};
    let pair = || -> Result<(TcpStream, TcpStream)> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let local = TcpStream::connect(listener.local_addr()?)?;
        let (remote, address) = listener.accept()?;
        ensure!(address == local.local_addr()?, "unexpected test connection");
        for fd in [&local, &remote] {
            fd.set_read_timeout(Some(Duration::from_secs(3)))?;
            fd.set_write_timeout(Some(Duration::from_secs(3)))?;
            fd.set_nodelay(true)?;
        }
        Ok((local, remote))
    };
    let exchange = |peer: &mut TcpStream,
                    kind,
                    seq,
                    version,
                    payload: &[u8],
                    reply,
                    revision,
                    bytes: &[u8]|
     -> Result<()> {
        let mut body = Vec::new();
        let h = Header::receive(peer, &mut body)?;
        h.expect(kind, 0, seq)?;
        ensure!(
            h.pts_us == version && body == payload,
            "clipboard wire mismatch"
        );
        let mut response = Header::new(reply, 0, seq);
        response.pts_us = revision;
        response.send(peer, bytes)?;
        Ok(())
    };
    let text = std::thread::scope(|scope| -> Result<String> {
        let (mut local, mut peer) = pair()?;
        let server = scope.spawn(move || -> Result<()> {
            exchange(&mut peer, Kind::ClipOpen, 0, 0, &[], Kind::Ack, 1, &[])?;
            exchange(
                &mut peer,
                Kind::ClipWrite,
                1,
                1,
                host_text.as_bytes(),
                Kind::Ack,
                2,
                &[],
            )?;
            exchange(&mut peer, Kind::ClipPoll, 2, 2, &[], Kind::Ack, 2, &[])?;
            exchange(
                &mut peer,
                Kind::ClipPoll,
                3,
                2,
                &[],
                Kind::ClipUpdate,
                3,
                device_text.as_bytes(),
            )?;
            exchange(&mut peer, Kind::ClipPoll, 4, 3, &[], Kind::Ack, 3, &[])?;
            exchange(
                &mut peer,
                Kind::ClipRead,
                5,
                3,
                &[],
                Kind::ClipUpdate,
                3,
                device_text.as_bytes(),
            )?;
            exchange(&mut peer, Kind::End, 0, 0, &[], Kind::Ack, 0, &[])
        });
        let mut link = Client::start(&mut local, None)?;
        link.write(&mut local, host_text)?;
        ensure!(link.poll(&mut local)?.is_none(), "write produced an echo");
        let update = link.poll(&mut local)?.context("missing device update")?;
        ensure!(update == device_text, "incorrect device message");
        ensure!(link.poll(&mut local)?.is_none(), "duplicate device message");
        ensure!(
            link.read(&mut local)?.as_ref() == Some(&update),
            "explicit device read mismatch"
        );
        link.finish(&mut local)?;
        server
            .join()
            .map_err(|_| anyhow::anyhow!("clipboard peer stopped"))??;
        Ok(update)
    })?;

    for revision in [0, 1] {
        std::thread::scope(|scope| -> Result<()> {
            let (mut local, mut peer) = pair()?;
            let server = scope.spawn(move || -> Result<()> {
                exchange(&mut peer, Kind::ClipOpen, 0, 0, &[], Kind::Ack, 1, &[])?;
                exchange(
                    &mut peer,
                    Kind::ClipPoll,
                    1,
                    1,
                    &[],
                    Kind::ClipUpdate,
                    revision,
                    device_text.as_bytes(),
                )
            });
            let mut link = Client::start(&mut local, None)?;
            let err = link
                .poll(&mut local)
                .err()
                .context("stale clipboard update accepted")?;
            server
                .join()
                .map_err(|_| anyhow::anyhow!("clipboard peer stopped"))??;
            let wanted = if revision == 0 {
                "stale clipboard generation"
            } else {
                "replayed clipboard update"
            };
            ensure!(err.to_string() == wanted, "unexpected clipboard rejection");
            Ok(())
        })?;
    }
    Ok(text)
}
