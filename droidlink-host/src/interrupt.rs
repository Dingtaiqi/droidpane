//! Keep signal handlers async-signal-safe. Normal control flow owns the ADB
//! child, socket and port guards, so shutdown follows the same path as EOF.
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
pub fn shutdown() {
    STOP.store(true, Ordering::Release);
}

pub fn requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[cfg(unix)]
pub fn install() -> std::io::Result<()> {
    extern "C" fn request(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }
    // SAFETY: fully initialize the sigaction before use. Only an atomic flag is
    // modified inside the process-lifetime handler. No SA_RESTART on shutdown.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn install() -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    unsafe extern "system" fn request(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            STOP.store(true, Ordering::Relaxed);
            1
        } else {
            0
        }
    }
    // SAFETY: static function with the required ABI, valid until process exit.
    if unsafe { SetConsoleCtrlHandler(Some(request), 1) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
