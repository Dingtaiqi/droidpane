// SPDX-License-Identifier: MIT OR Apache-2.0
//! Only explicit offline checks wait for drawing to finish.
use super::{Overlay, READY, Reading, STYLE, close, enabled, open, panel};
use crate::{gui::hud::Clip, recording::State};
use anyhow::{Context, Result, ensure};
use std::{
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::HWND,
    System::Threading::{GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources},
    UI::WindowsAndMessaging::*,
};

fn painted(p: &Overlay, sample: Reading) -> Result<[u8; 32]> {
    let start = Instant::now();
    let initial = p.updates.get();
    p.submit(sample)?;
    while p.updates.get() == initial {
        let mut msg = MSG::default();
        if unsafe { PeekMessageW(&mut msg, Some(p.owner), READY, READY, PM_REMOVE) }.as_bool() {
            unsafe {
                DispatchMessageW(&msg);
            }
        } else {
            ensure!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for a HUD update"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
    if p.hidden {
        ensure!(
            !p.shown.get() && !unsafe { IsWindowVisible(p.popup.0) }.as_bool(),
            "hidden HUD became visible"
        );
    }
    let canvas = p.canvas.take().context("missing HUD bitmap")?;
    let hash = canvas.signature()?;
    p.canvas.set(Some(canvas));
    Ok(hash)
}

fn handles() -> [u32; 2] {
    unsafe {
        [GR_USEROBJECTS, GR_GDIOBJECTS].map(|class| GetGuiResources(GetCurrentProcess(), class))
    }
}

pub fn check_hotkey(owner: HWND, mut press: impl FnMut()) -> Result<()> {
    ensure!(
        !unsafe { IsWindowVisible(owner) }.as_bool(),
        "HUD self-test requires a hidden owner"
    );
    let before = enabled();
    close();
    let sample = Reading {
        fps: 59.5,
        mbps: Some(7.50),
        decode: [850, 1900],
        present: [1200, 2450],
        av_us: Some(3125),
        recording: State::Idle,
        clipboard: Clip::Auto,
    };
    let mut baseline = [0, 0];
    for cycle in 0..6 {
        press();
        let p = panel().context("Alt+O did not create a HUD")?;
        let handle = p.popup.0;
        let style = unsafe { GetWindowLongPtrW(handle, GWL_EXSTYLE) } as u32;
        ensure!(
            p.hidden
                && unsafe { GetWindow(handle, GW_OWNER) }? == owner
                && style & STYLE.0 == STYLE.0,
            "unexpected HUD owner or styles"
        );
        let a = painted(&p, sample)?;
        let b = painted(
            &p,
            Reading {
                fps: 24.0,
                recording: State::Active,
                clipboard: Clip::Off,
                ..sample
            },
        )?;
        ensure!(a != b && p.updates.get() == 2, "HUD bitmap did not refresh");
        drop(p);
        press();
        ensure!(
            !enabled() && !unsafe { IsWindow(Some(handle)) }.as_bool(),
            "Alt+O left the HUD open"
        );
        if cycle == 1 {
            baseline = handles();
        }
    }
    let after = handles();
    ensure!(
        after[0] <= baseline[0] && after[1] <= baseline[1],
        "HUD object count grew: {baseline:?} to {after:?}"
    );
    crate::report!(
        "PASS hidden-hud toggles=12 updates=12 retained=0 shown=false no_activate=true transparent=true user_objects={}->{} gdi_objects={}->{}",
        baseline[0],
        after[0],
        baseline[1],
        after[1]
    );
    if before {
        open(owner)?
    }
    Ok(())
}

pub fn bench_result(report: Reading) -> Result<()> {
    let p = panel().context("missing benchmark HUD")?;
    painted(&p, report)?;
    crate::report!(
        "hud_bench fps={:.2} decode_p50_us={} decode_p99_us={} present_p50_us={} present_p99_us={} hidden={} shown={} measured_before_hud=true",
        report.fps,
        report.decode[0],
        report.decode[1],
        report.present[0],
        report.present[1],
        p.hidden,
        p.shown.get()
    );
    Ok(())
}
