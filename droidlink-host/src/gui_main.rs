#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "console")]
#[allow(dead_code)]
mod adb;
#[allow(dead_code)]
mod bridge;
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
#[allow(dead_code)]
mod session;
#[allow(dead_code)]
mod telemetry;
#[allow(dead_code)]
mod video;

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
