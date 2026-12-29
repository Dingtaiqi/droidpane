//! Win32 messages are handled on the owner thread. Never keep a RefCell
//! borrow across a call that may synchronously send another window message.
use super::{
    clipboard::{Client, Intent},
    input::{Action, Characters, Coord, InputQueue, Phase, key_code},
    layout::{Bounds, Viewport},
    native,
    tiling::{Cell, Pane, Screen},
};
use anyhow::{Result, ensure};
use droidlink_proto::controls::{self, Command};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::mpsc::SyncSender,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
            Gdi::{
                BLACK_BRUSH, EnumDisplayMonitors, GetMonitorInfoW, GetStockObject, HBRUSH, HDC,
                HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
                MonitorFromWindow, ScreenToClient,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{
                AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, MDT_EFFECTIVE_DPI,
                SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_MENU, VK_RMENU, VK_SHIFT,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

#[derive(Default)]
struct State {
    quit: bool,
    resize: Option<(u32, u32)>,
    owner: Option<HWND>,
    pane: Option<Pane>,
    cell: Option<Cell>,
    revision: u64,
    moving: bool,
    placing: bool,
    release: bool,
    saved: Option<(i32, WINDOWPLACEMENT, Option<Bounds>)>,
    input: Option<InputQueue>,
    clipboard: Option<Client>,
    upload: Option<SyncSender<Vec<PathBuf>>>,
    view: Option<(Viewport, u32, u32)>,
    drag: Option<Drag>,
    text: Characters,
    capture: bool,
    record: bool,
    profile: Option<u8>,
    tile: bool,
    next_monitor: bool,
    mute: bool,
    volume_delta: i32,
    hide_stats: bool,
    status: Option<(String, Instant)>,
}
#[derive(Clone, Copy)]
struct Drag {
    anchor: Option<Coord>,
    last: Coord,
}
thread_local! {
    static STATE:RefCell<State>=RefCell::new(State::default());
}

fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(f)
}
pub fn connect(input: InputQueue, upload: SyncSender<Vec<PathBuf>>, clipboard: Option<Client>) {
    state(|st| {
        st.input = Some(input);
        st.clipboard = clipboard;
        st.upload = Some(upload);
    });
}
pub fn clipboard_status() -> super::hud::Clip {
    state(|s| {
        s.clipboard
            .as_ref()
            .map_or(super::hud::Clip::Off, Client::status)
    })
}

pub fn power_off() -> bool {
    state(|s| {
        s.input
            .as_ref()
            .is_some_and(|q| q.enqueue(Action::Request(Command::ScreenPower { on: false })))
    })
}

fn submit_clipboard(epoch: u64, version: u32, intent: Intent) {
    if !state(|s| {
        s.clipboard
            .as_ref()
            .is_some_and(|c| c.submit(epoch, version, intent))
    }) {
        status("Clipboard is busy or unavailable");
    }
}

pub fn copied(hwnd: HWND, epoch: u64, version: u32, text: String) {
    if unsafe { GetForegroundWindow() } == hwnd
        && state(|s| s.view.is_some() && s.input.as_ref().is_some_and(|q| q.current(epoch)))
    {
        submit_clipboard(epoch, version, Intent::Selected(text));
    }
}

pub fn status(text: impl Into<String>) {
    state(|st| st.status = Some((text.into(), Instant::now())));
}
pub fn audio_keys() -> (bool, i32) {
    state(|s| {
        (
            std::mem::take(&mut s.mute),
            std::mem::take(&mut s.volume_delta),
        )
    })
}
pub fn take_record() -> bool {
    state(|s| std::mem::take(&mut s.record))
}
pub fn take_profile() -> Option<u8> {
    state(|s| s.profile.take())
}
pub fn lab_key(hwnd: HWND, key: usize) -> Result<()> {
    ensure!(
        matches!(key, 0x31..=0x33 | 0x52 | 0x54 | 0x4e),
        "invalid lab key"
    );
    unsafe {
        ensure!(
            !IsWindowVisible(hwnd).as_bool() && GetKeyState(i32::from(VK_CONTROL.0)) >= 0,
            "lab key requires hidden owner without Ctrl"
        );
        SendMessageW(
            hwnd,
            WM_SYSKEYDOWN,
            Some(WPARAM(key)),
            Some(LPARAM(1 << 29)),
        );
    }
    Ok(())
}
pub fn take_capture() -> bool {
    state(|st| std::mem::take(&mut st.capture))
}
pub fn stats_enabled() -> bool {
    state(|st| !st.hide_stats)
}
pub fn set_title(hwnd: HWND, base: &str, detail: &str) {
    let mut title = base.to_string();
    if stats_enabled() && !detail.is_empty() {
        title.push_str("  ·  ");
        title.push_str(detail);
    }
    state(|st| {
        if let Some((msg, at)) = &st.status
            && at.elapsed() < Duration::from_secs(4)
        {
            title = format!("{base}  ·  {msg}");
        }
    });
    let wide: Vec<_> = title.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
    }
}
fn send(action: Action) -> bool {
    let accepted = state(|st| st.input.as_ref().is_some_and(|q| q.enqueue(action)));
    if !accepted {
        status("Input is busy or offline");
    }
    accepted
}
fn key(code: u32, meta: u32) {
    send(Action::Request(Command::Key { code, meta }));
}

pub fn viewport(v: Viewport, w: u32, h: u32) {
    state(|st| {
        if st.view.is_none()
            && let Some(client) = &mut st.clipboard
        {
            client.focus(st.owner == Some(unsafe { GetForegroundWindow() }));
        }
        st.view = Some((v, w, h));
    });
}
fn position(x: i32, y: i32) -> Option<Coord> {
    let (v, w, h) = state(|st| st.view)?;
    v.map_to_device(x, y, w, h)
}
fn coords(lp: LPARAM) -> (i32, i32) {
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}
fn touch(phase: Phase, drag: Drag) -> bool {
    if let Some((x, y)) = drag.anchor {
        let Some((_, w, h)) = state(|st| st.view) else {
            return false;
        };
        let [a, b] = Viewport::pinch_pair(x, y, drag.last.0, drag.last.1, w, h);
        return send(Action::Touch(phase, a, Some(b)));
    }
    send(Action::Touch(phase, drag.last, None))
}
fn cancel_drag() {
    if state(|st| st.drag.take().is_some()) {
        send(Action::Request(Command::CancelTouch));
        unsafe {
            let _ = ReleaseCapture();
        }
    }
}
pub fn invalidate() {
    let captured = state(|st| {
        st.view = None;
        if let Some(client) = &mut st.clipboard {
            client.focus(false);
        }
        st.text = Characters::default();
        if let Some(q) = &st.input {
            q.invalidate();
        }
        st.drag.take().is_some()
    });
    if captured {
        unsafe {
            let _ = ReleaseCapture();
        }
    }
}
fn pointer(hwnd: HWND, msg: u32, lp: LPARAM) {
    let (x, y) = coords(lp);
    let point = position(x, y);
    match msg {
        WM_LBUTTONDOWN => {
            let Some(p) = point else {
                return;
            };
            if !state(|st| st.input.is_some()) {
                return;
            }
            let pinch = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
            let drag = Drag {
                anchor: pinch.then_some(p),
                last: p,
            };
            if touch(Phase::Start, drag) {
                unsafe {
                    SetCapture(hwnd);
                }
                state(|st| st.drag = Some(drag));
            }
        }
        WM_MOUSEMOVE | WM_LBUTTONUP => {
            let Some(mut drag) = state(|st| st.drag) else {
                return;
            };
            if let Some(p) = point {
                drag.last = p;
            }
            if msg == WM_LBUTTONUP {
                state(|st| st.drag = None);
                unsafe {
                    let _ = ReleaseCapture();
                }
                touch(Phase::End, drag);
            } else if point.is_some() {
                state(|st| st.drag = Some(drag));
                touch(Phase::Drag, drag);
            }
        }
        _ => {}
    }
}
fn wheel(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) {
    let (x, y) = coords(lp);
    let mut point = POINT { x, y };
    if !unsafe { ScreenToClient(hwnd, &mut point) }.as_bool() {
        return;
    }
    let Some((x, y)) = position(point.x, point.y) else {
        return;
    };
    let delta = (wp.0 >> 16) as i16 as i32;
    if delta != 0 {
        let (vertical, horizontal) = if msg == WM_MOUSEWHEEL {
            (delta, 0)
        } else {
            (0, delta)
        };
        send(Action::Request(Command::Scroll {
            x,
            y,
            vertical,
            horizontal,
        }));
    }
}
fn keyboard(hwnd: HWND, vk: u16, sys: bool, lp: LPARAM) -> bool {
    let held = |v: u16| unsafe { GetKeyState(i32::from(v)) } < 0;
    let shift = held(VK_SHIFT.0);
    let ctrl = held(VK_CONTROL.0);
    let alt = held(VK_MENU.0) || (sys && lp.0 & (1 << 29) != 0);
    let repeating = lp.0 & (1 << 30) != 0;
    let altgr = ctrl && held(VK_RMENU.0);
    if altgr {
        return false;
    }
    if alt && !ctrl {
        match vk {
            0x31..=0x33
            | 0x52
            | 0x54
            | 0x4e
            | 0x46
            | 0x48
            | 0x42
            | 0x53
            | 0x49
            | 0x50
            | 0x4f
            | 0x4d
            | 0xbb
            | 0xbd
            | 0x6b
            | 0x6d => {
                if !repeating {
                    match vk {
                        0x31..=0x33 => state(|s| s.profile = Some((vk - 0x30) as u8)),
                        0x52 => state(|s| s.record = !s.record),
                        0x54 => state(|s| {
                            s.tile = true;
                            s.release = shift;
                        }),
                        0x4e => state(|s| s.next_monitor = true),
                        0x46 => toggle(hwnd),
                        0x48 => key(3, 0),
                        0x42 => key(4, 0),
                        0x53 => state(|st| st.capture = true),
                        0x4d => state(|st| st.mute = !st.mute),
                        0xbb | 0x6b => state(|st| st.volume_delta = (st.volume_delta + 5).min(200)),
                        0xbd | 0x6d => {
                            state(|st| st.volume_delta = (st.volume_delta - 5).max(-200))
                        }
                        0x4f => super::overlay::toggle(hwnd),
                        0x50 => {
                            send(Action::TogglePower);
                        }
                        _ => state(|st| st.hide_stats = !st.hide_stats),
                    }
                }
                return true;
            }
            0x73 => return false, // Alt+F4 is still a desktop close request.
            _ => {}
        }
    }
    if vk == 0x7a && !alt && !ctrl && !shift {
        if !repeating {
            toggle(hwnd);
        }
        return true;
    }
    if vk == 0x1b && state(|st| st.saved.is_some()) {
        if !repeating {
            toggle(hwnd);
        }
        return true;
    }
    if !state(|st| st.input.is_some() && st.view.is_some()) {
        if vk == 0x1b {
            state(|st| st.quit = true);
            return true;
        }
        return false;
    }
    if ctrl && !alt && matches!(vk, 0x43 | 0x56) {
        if !repeating && unsafe { GetForegroundWindow() } == hwnd {
            let version = native::clipboard_version();
            if vk == 0x43 && !shift {
                send(Action::Copy(version));
            } else if let Some(epoch) = state(|s| s.input.as_ref().and_then(InputQueue::epoch)) {
                let intent = match (vk, shift) {
                    (0x43, true) => Intent::Pull,
                    (0x56, true) => Intent::Push,
                    _ => Intent::Paste,
                };
                submit_clipboard(epoch, version, intent);
            } else {
                status("Input offline");
            }
        }
        return true;
    }
    let meta = if ctrl { controls::CTRL } else { 0 }
        | if shift { controls::SHIFT } else { 0 }
        | if alt { controls::ALT } else { 0 };
    if let Some(code) = key_code(vk, ctrl || alt) {
        key(code, meta);
        true
    } else {
        false
    }
}
fn character(c: char) {
    if !c.is_control() && state(|st| st.input.is_some() && st.view.is_some()) {
        send(Action::Request(Command::Text(c.to_string())));
    }
}
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => state(|st| st.quit = true),
        WM_DESTROY => {
            state(|st| st.quit = true);
            unsafe {
                PostQuitMessage(0);
            }
        }
        super::overlay::READY => super::overlay::ready(),
        WM_MOVE | WM_SHOWWINDOW => {
            super::overlay::reposition(msg == WM_SHOWWINDOW && wp.0 == 0);
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        WM_SIZE => {
            super::overlay::reposition(wp.0 == SIZE_MINIMIZED as usize);
            let w = (lp.0 & 0xffff) as u32;
            let h = ((lp.0 >> 16) & 0xffff) as u32;
            state(|st| {
                st.resize = Some((w, h));
                if let Some((_, nw, nh)) = st.view {
                    st.view = Some((Viewport::fit(w, h, nw, nh), nw, nh));
                }
            });
        }
        WM_KEYDOWN | WM_SYSKEYDOWN if keyboard(hwnd, wp.0 as u16, msg == WM_SYSKEYDOWN, lp) => {}
        WM_SYSCHAR => {}
        WM_CHAR => {
            if let Some(c) = state(|st| st.text.accept(wp.0 as u16)) {
                character(c);
            }
        }
        WM_UNICHAR => {
            if wp.0 == 0xffff {
                return LRESULT(1);
            }
            if let Some(c) = char::from_u32(wp.0 as u32) {
                character(c);
            }
        }
        WM_SETFOCUS => state(|s| {
            if let Some(c) = &mut s.clipboard {
                c.focus(s.view.is_some());
            }
        }),
        WM_CLIPBOARDUPDATE => {
            if unsafe { GetForegroundWindow() } == hwnd {
                state(|s| {
                    if let (Some(input), Some(client)) = (&s.input, &mut s.clipboard) {
                        client.changed(input);
                    }
                });
            }
        }
        WM_KILLFOCUS | WM_CAPTURECHANGED | WM_CANCELMODE => {
            state(|st| {
                st.text = Characters::default();
                // A late clipboard reply from a background display must not
                // overwrite text in the newly focused window.
                if msg == WM_KILLFOCUS {
                    if let Some(client) = &mut st.clipboard {
                        client.focus(false)
                    }
                    if let Some(q) = &st.input {
                        q.invalidate()
                    }
                }
            });
            cancel_drag();
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP => pointer(hwnd, msg, lp),
        WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            if state(|st| st.view.is_some()) {
                key(if msg == WM_RBUTTONDOWN { 4 } else { 3 }, 0);
            }
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => wheel(hwnd, msg, wp, lp),
        WM_DROPFILES => {
            let batch = native::dropped_files(wp.0);
            match batch {
                Ok(files)
                    if state(|st| {
                        st.upload
                            .as_ref()
                            .is_some_and(|tx| tx.try_send(files.clone()).is_ok())
                    }) =>
                {
                    status("Queued for Download")
                }
                _ => status("Drop refused or queue full"),
            }
        }
        WM_ENTERSIZEMOVE => state(|s| s.moving = true),
        WM_EXITSIZEMOVE => {
            state(|s| s.moving = false);
            pin(hwnd);
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => state(|s| s.tile = true),
        WM_DPICHANGED if lp.0 != 0 => {
            // The suggested RECT is only valid inside the message handler.
            let r = unsafe { *(lp.0 as *const RECT) };
            if state(|st| st.saved.is_none() && !st.placing) {
                let display = unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST) };
                let work = screen(display).map_or_else(|| monitor(hwnd, false), |m| m.work);
                let b = bounds(r);
                place(hwnd, b.place(work, (b.w, b.h), 0, false));
                if state(|s| s.cell.is_some_and(|c| c.manual) && !s.moving) {
                    pin(hwnd);
                } else {
                    state(|s| s.tile = true);
                }
            }
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}
fn bounds(r: RECT) -> Bounds {
    Bounds {
        x: r.left,
        y: r.top,
        w: r.right - r.left,
        h: r.bottom - r.top,
    }
}
fn monitor(hwnd: HWND, full: bool) -> Bounds {
    let mut m = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let display = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(display, &mut m).as_bool() {
            return Bounds {
                x: 0,
                y: 0,
                w: GetSystemMetrics(SM_CXSCREEN),
                h: GetSystemMetrics(SM_CYSCREEN),
            };
        }
    }
    bounds(if full { m.rcMonitor } else { m.rcWork })
}
fn place(hwnd: HWND, r: Bounds) {
    state(|s| s.placing = true);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            r.x,
            r.y,
            r.w,
            r.h,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
    state(|s| s.placing = false);
}
fn toggle(hwnd: HWND) {
    let prior = state(|st| st.saved.take());
    unsafe {
        if let Some((style, saved, hidden)) = prior {
            SetWindowLongW(hwnd, GWL_STYLE, style);
            // SetWindowPlacement can restore a normal show command even
            // when a test window has never been visible.
            if let Some(r) = hidden {
                place(hwnd, r);
            } else {
                let _ = SetWindowPlacement(hwnd, &saved);
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        } else {
            let mut saved = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut saved).is_err() {
                return;
            }
            let style = GetWindowLongW(hwnd, GWL_STYLE);
            let hidden = if !IsWindowVisible(hwnd).as_bool() {
                let mut rect = RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_err() {
                    return;
                }
                Some(bounds(rect))
            } else {
                None
            };
            state(|st| st.saved = Some((style, saved, hidden)));
            SetWindowLongW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as i32));
            place(hwnd, monitor(hwnd, true));
        }
    }
}
pub fn fit(hwnd: HWND, w: u32, h: u32, initial: bool) -> Result<(u32, u32)> {
    unsafe {
        if state(|st| st.saved.is_none()) && !IsZoomed(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
        {
            let cell = state(|s| s.cell);
            if cell.is_some_and(|c| c.manual) || state(|s| s.moving) {
                return client(hwnd);
            }
            let work = cell.map_or_else(|| monitor(hwnd, false), |c| c.area);
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect)?;
            let old = bounds(rect);
            let dpi = cell.map_or_else(|| GetDpiForWindow(hwnd).max(96), |c| c.dpi);
            let mut border = RECT::default();
            let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
            AdjustWindowRectExForDpi(&mut border, style, false, WINDOW_EX_STYLE(0), dpi)?;
            let b = bounds(border);
            let maxw = (work.w - b.w).max(1) as u32;
            let maxh = (work.h - b.h).max(1) as u32;
            let limit = if initial {
                (w.max(320).min(maxw), h.max(240).min(maxh))
            } else {
                let long = (old.w - b.w).max(old.h - b.h).max(240) as u32;
                (long.min(maxw), long.min(maxh))
            };
            let v = Viewport::fit(limit.0, limit.1, w, h);
            let size = (v.width as i32 + b.w, v.height as i32 + b.h);
            place(hwnd, old.place(work, size, (dpi / 8) as i32, initial));
        }
        client(hwnd)
    }
}
pub fn client(hwnd: HWND) -> Result<(u32, u32)> {
    let mut r = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut r)?;
    }
    Ok((
        (r.right - r.left).max(0) as u32,
        (r.bottom - r.top).max(0) as u32,
    ))
}
pub fn close_lab(hwnd: HWND) -> Result<()> {
    ensure!(
        !unsafe { IsWindowVisible(hwnd) }.as_bool(),
        "refusing to close visible window"
    );
    unsafe {
        SendMessageW(hwnd, WM_CLOSE, None, None);
    }
    Ok(())
}
/// A clipboard owner on this thread can receive a synchronous
/// WM_DESTROYCLIPBOARD during a worker write. Keep servicing sent messages
/// during shutdown without dequeuing new keyboard/mouse input.
pub fn drain_sent() {
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
    }
}
pub fn pump_messages() -> (bool, Option<(u32, u32)>) {
    let mut msg = MSG::default();
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        if msg.message == WM_QUIT {
            return (true, None);
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    refresh();
    state(|st| (st.quit, st.resize.take()))
}

pub struct Window(pub HWND);
impl Drop for Window {
    fn drop(&mut self) {
        super::overlay::close();
        drop(state(|s| s.clipboard.take()));
        if let Some(pane) = state(|s| s.pane.take()) {
            pane.close();
        }
        unsafe {
            let _ = DestroyWindow(self.0);
        }
        state(|st| *st = State::default());
    }
}
impl Window {
    pub fn create(
        title: &str,
        w: u32,
        h: u32,
        hidden: bool,
        live: bool,
        pane: Option<Pane>,
    ) -> Result<Self> {
        state(|st| {
            *st = State {
                revision: pane.as_ref().map_or(0, Pane::revision),
                cell: pane.as_ref().and_then(Pane::cell),
                pane,
                ..State::default()
            }
        });
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(None)?;
            let class = w!("DroidPaneWindowClass");
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                lpszClassName: class,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            let style = if hidden && !live {
                WS_POPUP
            } else {
                WS_OVERLAPPEDWINDOW
            };
            AdjustWindowRectExForDpi(
                &mut rect,
                style,
                false,
                WINDOW_EX_STYLE(0),
                GetDpiForSystem(),
            )?;
            let name: Vec<_> = title.encode_utf16().chain(Some(0)).collect();
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(name.as_ptr()),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let window = Self(hwnd);
            let dark = 1i32;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const i32).cast(),
                4,
            );
            if live {
                native::allow_files(hwnd);
            }
            if !hidden {
                state(|s| s.owner = Some(hwnd));
                if let Some(cell) = state(|s| s.cell.filter(|c| c.manual)) {
                    place(hwnd, cell.area);
                } else {
                    fit(hwnd, w, h, true)?;
                }
                let _ = ShowWindow(hwnd, SW_SHOW);
            } else {
                let (x, y) = client(hwnd)?;
                ensure!(x > 0 && y > 0, "hidden client has no extent");
            }
            Ok(window)
        }
    }
}

/// Exercise the real owner thread and its own hidden HWND without synthesizing
/// global desktop input or touching the system clipboard.
pub fn check_hotkeys(hwnd: HWND) -> Result<()> {
    let alt =
        |vk| unsafe { SendMessageW(hwnd, WM_SYSKEYDOWN, Some(WPARAM(vk)), Some(LPARAM(1 << 29))) };
    ensure!(
        !unsafe { IsWindowVisible(hwnd) }.as_bool(),
        "UI test window is visible"
    );
    lab_key(hwnd, 0x52)?;
    ensure!(take_record() && !take_record(), "Alt+R");
    for level in 1..=3 {
        lab_key(hwnd, 0x30 + level)?;
        ensure!(
            take_profile() == Some(level as u8) && take_profile().is_none(),
            "profile hotkey"
        );
    }
    lab_key(hwnd, 0x54)?;
    lab_key(hwnd, 0x4e)?;
    ensure!(
        state(|s| std::mem::take(&mut s.tile) && std::mem::take(&mut s.next_monitor)),
        "layout hotkeys"
    );
    super::overlay::check_hotkey(hwnd, || {
        alt(0x4f);
    })?;
    let stats = stats_enabled();
    alt(0x49);
    ensure!(stats != stats_enabled(), "Alt+I");
    alt(0x49);
    alt(0x46);
    ensure!(state(|st| st.saved.is_some()), "Alt+F enter");
    alt(0x46);
    ensure!(state(|st| st.saved.is_none()), "Alt+F exit");
    alt(0x4d);
    alt(0xbb);
    ensure!(audio_keys() == (true, 5), "Alt+M / Alt+plus");
    alt(0xbd);
    ensure!(audio_keys() == (false, -5), "Alt+minus");
    alt(0x53);
    ensure!(take_capture(), "Alt+S");
    let q = InputQueue::default();
    q.connection(true);
    state(|s| s.input = Some(q.clone()));
    alt(0x50);
    ensure!(q.power_requested(), "Alt+P");
    state(|s| s.input = None);
    ensure!(
        !unsafe { IsWindowVisible(hwnd) }.as_bool(),
        "window shown during verification"
    );
    Ok(())
}

/// Only for the named lab stream. Never post to another process or use
/// desktop-global input. Android terminates these events in the lab View.
pub fn exercise_input(hwnd: HWND) -> Result<bool> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    if !state(|s| s.input.as_ref().is_some_and(InputQueue::connected) && s.view.is_some()) {
        return Ok(false);
    }
    let (w, h) = client(hwnd)?;
    let mut centre = POINT {
        x: (w / 2) as i32,
        y: (h / 2) as i32,
    };
    unsafe {
        ensure!(!IsWindowVisible(hwnd).as_bool(), "expected a hidden lab");
        if [VK_SHIFT, VK_CONTROL, VK_MENU]
            .iter()
            .any(|v| GetKeyState(i32::from(v.0)) < 0)
        {
            return Ok(false);
        }
        ensure!(
            ClientToScreen(hwnd, &mut centre).as_bool(),
            "lab coordinate transformation"
        );
        let pos = LPARAM(((centre.y as u16 as usize) << 16 | centre.x as u16 as usize) as isize);
        for vk in [0x25, 0x27] {
            SendMessageW(hwnd, WM_KEYDOWN, Some(WPARAM(vk)), Some(LPARAM(1)));
            SendMessageW(hwnd, WM_KEYUP, Some(WPARAM(vk)), Some(LPARAM(1)));
        }
        for notch in [120i16, -120i16] {
            SendMessageW(
                hwnd,
                WM_MOUSEWHEEL,
                Some(WPARAM((notch as u16 as usize) << 16)),
                Some(pos),
            );
        }
    }
    crate::report!("lab_win32 WM_KEYDOWN=2 WM_KEYUP=2 WM_MOUSEWHEEL=2 hidden=true");
    Ok(true)
}

fn screen(handle: HMONITOR) -> Option<Screen> {
    let mut m = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut y) = (0, 0);
    unsafe {
        if !GetMonitorInfoW(handle, &mut m).as_bool() {
            return None;
        }
        if GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut y).is_err() {
            dpi = GetDpiForSystem();
        }
    }
    let work = bounds(m.rcWork);
    (work.w > 0 && work.h > 0).then_some(Screen {
        work,
        dpi: dpi.clamp(48, 768),
    })
}

pub fn monitors() -> Result<Vec<Screen>> {
    unsafe extern "system" fn collect(
        handle: HMONITOR,
        _: HDC,
        _: *mut RECT,
        context: LPARAM,
    ) -> windows::core::BOOL {
        // SAFETY: EnumDisplayMonitors is synchronous. Only this callback
        // has access to the vector while the enumeration is running.
        if let Some(display) = screen(handle) {
            unsafe {
                (&mut *(context.0 as *mut Vec<Screen>)).push(display);
            }
        }
        true.into()
    }
    let mut result = Vec::<Screen>::new();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&mut result as *mut Vec<Screen>) as isize),
        )
        .ok()?;
    }
    result.sort_by_key(|s| {
        let r = s.work;
        let primary = r.x <= 0 && r.y <= 0 && r.x + r.w > 0 && r.y + r.h > 0;
        (!primary, r.x, r.y)
    });
    result.dedup_by_key(|s| s.work);
    ensure!(!result.is_empty(), "no monitor work areas");
    Ok(result)
}

fn pin(hwnd: HWND) {
    let Some(pane) = state(|s| s.pane.clone().filter(|_| s.saved.is_none())) else {
        return;
    };
    let mut rect = RECT::default();
    unsafe {
        if IsZoomed(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || GetWindowRect(hwnd, &mut rect).is_err()
        {
            return;
        }
        pane.pin(bounds(rect), GetDpiForWindow(hwnd).clamp(48, 768));
    }
    state(|s| s.cell = pane.cell());
}

fn refresh() {
    let Some((hwnd, pane)) = state(|s| {
        if s.moving || s.saved.is_some() {
            return None;
        }
        s.owner.zip(s.pane.clone())
    }) else {
        return;
    };
    if unsafe { IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() } {
        return;
    }
    let (tile, next, release) = state(|s| {
        (
            std::mem::take(&mut s.tile),
            std::mem::take(&mut s.next_monitor),
            std::mem::take(&mut s.release),
        )
    });
    if tile || next {
        match monitors() {
            Ok(areas) => pane.retile(areas, next, release),
            Err(_) => status("Unable to enumerate displays"),
        }
    }
    let revision = pane.revision();
    if state(|s| s.revision == revision) {
        return;
    }
    let cell = pane.cell();
    state(|s| {
        s.revision = revision;
        s.cell = cell;
    });
    match cell {
        Some(c) if !c.manual => {
            // Keep geometry inside the assigned physical work area through
            // any DPI transition. WM_SIZE resizes the swap chain normally.
            let (w, h) = state(|s| s.view.map(|(_, w, h)| (w, h)))
                .unwrap_or((c.area.w as u32, c.area.h as u32));
            if let Err(e) = fit(hwnd, w, h, true) {
                eprintln!("window layout: {e:#}");
            }
        }
        None => status("No free work area for this window"),
        _ => {}
    }
}

/// Exercise monitor enumeration and the owner-thread reflow on the hidden
/// self-test HWND. No foreground input, window enumeration or activation.
pub fn check_placement(hwnd: HWND) -> Result<()> {
    let screens = monitors()?;
    let group = super::tiling::Group::new(&[17, 23], screens.clone(), None)?;
    let pane = group.pane(0);
    let rect = || -> Result<Bounds> {
        let mut r = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut r)?;
        }
        Ok(bounds(r))
    };
    ensure!(
        !unsafe { IsWindowVisible(hwnd) }.as_bool(),
        "expected hidden layout probe"
    );
    state(|s| {
        s.owner = Some(hwnd);
        s.pane = Some(pane.clone());
        s.revision = 0;
    });
    refresh();
    let automatic = pane.cell().ok_or_else(|| anyhow::anyhow!("missing tile"))?;
    let displayed = rect()?;
    let a = automatic.area;
    ensure!(
        displayed.x >= a.x
            && displayed.y >= a.y
            && displayed.x + displayed.w <= a.x + a.w
            && displayed.y + displayed.h <= a.y + a.h,
        "owner outside work area"
    );
    unsafe {
        SendMessageW(hwnd, WM_ENTERSIZEMOVE, None, None);
    }
    let work = screens[0].work;
    let fixed = Bounds {
        x: work.x + 24,
        y: work.y + 24,
        w: work.w / 4,
        h: work.h / 4,
    };
    place(hwnd, fixed);
    unsafe {
        SendMessageW(hwnd, WM_EXITSIZEMOVE, None, None);
    }
    let fixed = rect()?;
    lab_key(hwnd, 0x54)?;
    refresh();
    ensure!(
        rect()? == fixed && pane.cell().is_some_and(|c| c.manual),
        "reflow moved a manual window"
    );
    lab_key(hwnd, 0x4e)?;
    refresh();
    ensure!(rect()? == fixed, "monitor rotation moved a manual window");
    state(|s| {
        s.tile = true;
        s.release = true;
    });
    refresh();
    ensure!(
        pane.cell().is_some_and(|c| !c.manual),
        "failed to release pinned placement"
    );
    ensure!(
        !unsafe { IsWindowVisible(hwnd) }.as_bool(),
        "layout probe shown"
    );
    crate::report!(
        "PASS hidden-layout monitors={} primary_dpi={} retile=true preserved=true release=true",
        screens.len(),
        screens[0].dpi
    );
    Ok(())
}
