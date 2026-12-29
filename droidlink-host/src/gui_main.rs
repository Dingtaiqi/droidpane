#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "console")]
#[cfg_attr(not(windows), allow(dead_code))]
mod abr;
#[cfg_attr(not(windows), allow(dead_code))]
mod adaptation;
#[allow(dead_code)]
mod adb;
#[cfg_attr(not(windows), allow(dead_code))]
mod audio_link;
#[allow(dead_code)]
mod bridge;
#[cfg_attr(not(windows), allow(dead_code))]
mod clipboard;
#[allow(dead_code)]
mod control;
#[allow(dead_code)]
mod data;
mod gui;
#[allow(dead_code)]
mod interrupt;
#[cfg(windows)]
#[allow(dead_code)]
mod mapping;
#[cfg_attr(not(windows), allow(dead_code))]
mod mp4;
#[cfg_attr(not(windows), allow(dead_code))]
mod profile;
#[cfg_attr(not(windows), allow(dead_code))]
mod recording;
#[allow(dead_code)]
mod session;
#[allow(dead_code)]
mod telemetry;
#[allow(dead_code)]
mod video;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod wasapi;

use anyhow::Result;

fn main() -> Result<()> {
    if let Err(e) = interrupt::install() {
        #[cfg(windows)]
        if e.raw_os_error() != Some(6) {
            return Err(e.into());
        }
        #[cfg(not(windows))]
        return Err(e.into());
    }
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    gui::run_gui(&args)
}
