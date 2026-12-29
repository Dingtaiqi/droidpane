// SPDX-License-Identifier: MIT OR Apache-2.0
//! One optional owned tool window per viewer. All text drawing happens on
//! a bounded worker, independently of video, capture, input and recording.
use super::hud::{Placement, Reading};
use anyhow::{Result, ensure};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    thread::{self, JoinHandle},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::w,
};
#[path = "hud_canvas.rs"]
mod canvas;
#[path = "hud_check.rs"]
mod check;
use canvas::Canvas;
pub use check::{bench_result, check_hotkey};

pub const READY: u32 = WM_APP + 0x61;
const STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(
    WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0,
);

struct Image {
    size: Placement,
    pixels: Vec<u8>,
}
type Request = (Placement, Reading);

fn paint(owner: usize, samples: Receiver<Request>, output: SyncSender<Result<Image>>) {
    let mut canvas: Option<Canvas> = None;
    while let Ok((size, reading)) = samples.recv() {
        let frame = (|| -> Result<Image> {
            if canvas.as_ref().is_none_or(|c| c.placement != size) {
                canvas = Some(Canvas::new(size)?);
            }
            let pixels = canvas.as_ref().expect("HUD canvas").paint(reading)?;
            Ok(Image { size, pixels })
        })();
        match output.try_send(frame) {
            Ok(()) => {
                // No pointers or handles travel in the notification. A queued
                // message from an older overlay can only poll the new channel.
                if unsafe { PostMessageW(Some(HWND(owner as _)), READY, WPARAM(0), LPARAM(0)) }
                    .is_err()
                {
                    break;
                }
            }
            Err(TrySendError::Full(_)) => continue,
            Err(TrySendError::Disconnected(_)) => break,
        }
    }
}

thread_local! {
    static HUD:RefCell<Option<Rc<Overlay>>>=const{RefCell::new(None)};
}
struct Popup(HWND);
impl Drop for Popup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

struct Overlay {
    owner: HWND,
    popup: Popup,
    hidden: bool,
    producer: Option<(SyncSender<Request>, JoinHandle<()>)>,
    images: Receiver<Result<Image>>,
    canvas: Cell<Option<Canvas>>,
    current: Cell<Option<Placement>>,
    updates: Cell<u32>,
    shown: Cell<bool>,
}

impl Overlay {
    fn new(owner: HWND) -> Result<Self> {
        let popup = Popup(unsafe {
            CreateWindowExW(
                STYLE,
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_DISABLED,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                None,
                None,
            )?
        });
        // Each side can queue just one sample. A slow paint cannot accumulate
        // historical overlays or block the window's Present loop.
        let (send, rx) = mpsc::sync_channel(1);
        let (tx, images) = mpsc::sync_channel(1);
        let id = owner.0 as usize;
        let worker = thread::Builder::new()
            .name("pane-hud".into())
            .spawn(move || paint(id, rx, tx))?;
        Ok(Self {
            owner,
            popup,
            hidden: !unsafe { IsWindowVisible(owner) }.as_bool(),
            producer: Some((send, worker)),
            images,
            canvas: Cell::new(None),
            current: Cell::new(None),
            updates: Cell::new(0),
            shown: Cell::new(false),
        })
    }
    fn bounds(&self) -> Result<(POINT, Option<Placement>)> {
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(self.owner, &mut rect)?;
        }
        let dpi = unsafe { GetDpiForWindow(self.owner) }.max(96);
        let panel = Placement::fit(rect.right, rect.bottom, dpi);
        let mut origin = POINT::default();
        if let Some(p) = panel {
            origin.x = p.margin;
            origin.y = p.margin;
        }
        ensure!(
            unsafe { ClientToScreen(self.owner, &mut origin) }.as_bool(),
            "cannot locate HUD"
        );
        Ok((origin, panel))
    }
    fn hide(&self) {
        if unsafe { IsWindowVisible(self.popup.0) }.as_bool() {
            unsafe {
                let _ = ShowWindow(self.popup.0, SW_HIDE);
            }
        }
    }
    fn position(&self) -> Result<()> {
        if self.hidden
            || !unsafe { IsWindowVisible(self.owner) }.as_bool()
            || unsafe { IsIconic(self.owner) }.as_bool()
        {
            self.hide();
            return Ok(());
        }
        let (origin, fit) = self.bounds()?;
        if fit.is_none() || fit != self.current.get() {
            self.hide();
        } else {
            unsafe {
                SetWindowPos(
                    self.popup.0,
                    None,
                    origin.x,
                    origin.y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                )?
            };
            self.shown.set(true);
        }
        Ok(())
    }
    fn submit(&self, reading: Reading) -> Result<()> {
        let (_, fit) = self.bounds()?;
        let Some(size) = fit.or_else(|| {
            if self.hidden {
                Placement::fit(640, 480, 96)
            } else {
                None
            }
        }) else {
            self.hide();
            return Ok(());
        };
        match self
            .producer
            .as_ref()
            .expect("active HUD")
            .0
            .try_send((size, reading))
        {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => anyhow::bail!("HUD painter stopped"),
        }
    }
    fn present(&self) -> Result<()> {
        let image = match self.images.try_recv() {
            Ok(result) => result?,
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Disconnected) => anyhow::bail!("HUD painter stopped"),
        };
        let (origin, fit) = self.bounds()?;
        if !self.hidden && fit != Some(image.size) {
            self.hide();
            return Ok(());
        }
        let mut canvas = match self.canvas.take() {
            Some(old) if old.placement == image.size => old,
            _ => Canvas::new(image.size)?,
        };
        canvas.update(self.popup.0, origin, &image.pixels)?;
        self.canvas.set(Some(canvas));
        let moved = self.current.replace(Some(image.size)) != Some(image.size);
        self.updates.set(self.updates.get().saturating_add(1));
        if moved || !unsafe { IsWindowVisible(self.popup.0) }.as_bool() {
            self.position()?;
        }
        Ok(())
    }
}
impl Drop for Overlay {
    fn drop(&mut self) {
        self.hide();
        if let Some((sender, worker)) = self.producer.take() {
            drop(sender);
            // The worker only sends asynchronous wakeups. It never borrows
            // the HWND, waits on a video lock or calls SendMessage.
            if worker.join().is_err() {
                eprintln!("HUD painter stopped unexpectedly");
            }
        }
        crate::report!(
            "hud_closed updates={} hidden={} shown={}",
            self.updates.get(),
            self.hidden,
            self.shown.get()
        );
    }
}

fn panel() -> Option<Rc<Overlay>> {
    HUD.with_borrow(Clone::clone)
}
pub fn enabled() -> bool {
    HUD.with_borrow(Option::is_some)
}
pub fn open(owner: HWND) -> Result<()> {
    if !enabled() {
        let p = Rc::new(Overlay::new(owner)?);
        HUD.set(Some(p));
    }
    Ok(())
}
pub fn close() {
    drop(HUD.take());
}
fn handle(result: Result<()>) {
    if let Err(e) = result {
        close();
        eprintln!("HUD unavailable: {e:#}");
        super::window::status("Performance overlay unavailable");
    }
}
pub fn toggle(owner: HWND) {
    if enabled() {
        close()
    } else {
        handle(open(owner))
    }
}
pub fn reposition(hide: bool) {
    if let Some(p) = panel() {
        if hide {
            p.hide()
        } else {
            handle(p.position());
        }
    }
}
pub fn update(make: impl FnOnce() -> Reading) {
    if let Some(p) = panel() {
        handle(p.submit(make()));
    }
}
pub fn ready() {
    if let Some(p) = panel() {
        handle(p.present());
    }
}
