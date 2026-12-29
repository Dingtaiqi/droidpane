//! Win32 ownership rules for Unicode clipboard data and shell drops.
use anyhow::{Context, Result, ensure};
use droidlink_proto::MAX_CLIP;
use std::{
    ffi::{OsString, c_void},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
};
use windows::Win32::Foundation::HWND;

type Handle = *mut c_void;
const UNICODE: u32 = 13;
const GMEM_MOVEABLE: u32 = 2;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(hwnd: Handle) -> i32;
    fn CloseClipboard() -> i32;
    fn GetClipboardData(fmt: u32) -> Handle;
    fn SetClipboardData(fmt: u32, h: Handle) -> Handle;
    fn EmptyClipboard() -> i32;
    fn GetClipboardSequenceNumber() -> u32;
    fn AddClipboardFormatListener(hwnd: Handle) -> i32;
    fn RemoveClipboardFormatListener(hwnd: Handle) -> i32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, len: usize) -> Handle;
    fn GlobalLock(h: Handle) -> Handle;
    fn GlobalUnlock(h: Handle) -> i32;
    fn GlobalSize(h: Handle) -> usize;
    fn GlobalFree(h: Handle) -> Handle;
}
#[link(name = "shell32")]
unsafe extern "system" {
    fn DragAcceptFiles(hwnd: Handle, accept: i32);
    fn DragQueryFileW(h: Handle, i: u32, out: *mut u16, n: u32) -> u32;
    fn DragFinish(h: Handle);
}
pub fn clipboard_version() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub struct Listener(HWND);
impl Listener {
    pub fn register(hwnd: HWND) -> Result<Self> {
        ensure!(
            unsafe { AddClipboardFormatListener(hwnd.0) } != 0,
            "clipboard listener unavailable"
        );
        Ok(Self(hwnd))
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        // Removed on the owning thread before DestroyWindow.
        unsafe {
            RemoveClipboardFormatListener(self.0.0);
        }
    }
}

struct Clipboard;
impl Clipboard {
    fn open(hwnd: HWND) -> Result<Self> {
        // The listener can fire just before the previous owner closes.
        // Wait only on the clipboard worker, with bounded contention retries.
        for delay in [0, 2, 4, 8, 16, 32] {
            if delay != 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay))
            }
            if unsafe { OpenClipboard(hwnd.0) } != 0 {
                return Ok(Self);
            }
        }
        anyhow::bail!("clipboard busy")
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}
struct Owned(Handle);
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            GlobalFree(self.0);
        }
    }
}
struct Lock(Handle, *mut u16);
impl Lock {
    fn new(h: Handle) -> Result<Self> {
        let p = unsafe { GlobalLock(h) }.cast::<u16>();
        ensure!(!p.is_null(), "text memory unavailable");
        Ok(Self(h, p))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            GlobalUnlock(self.0);
        }
    }
}

pub fn read_clipboard(hwnd: HWND) -> Result<String> {
    let _clip = Clipboard::open(hwnd)?;
    let h = unsafe { GetClipboardData(UNICODE) };
    ensure!(!h.is_null(), "no Unicode text");
    let size = unsafe { GlobalSize(h) } / 2;
    ensure!(size > 0, "empty clipboard");
    let lock = Lock::new(h)?;
    // Limit the scan even if a foreign application omitted the terminator.
    let words = unsafe { std::slice::from_raw_parts(lock.1, size.min(MAX_CLIP as usize + 1)) };
    let n = words
        .iter()
        .position(|c| *c == 0)
        .context("unterminated or oversize clipboard")?;
    let s = String::from_utf16(&words[..n])?;
    ensure!(
        !s.is_empty() && s.len() <= MAX_CLIP as usize,
        "empty or oversize clipboard"
    );
    Ok(s)
}
pub fn write_clipboard(
    hwnd: HWND,
    version: u32,
    s: &str,
    active: impl FnOnce() -> bool,
) -> Result<u32> {
    ensure!(
        !s.is_empty() && s.len() <= MAX_CLIP as usize && !s.contains('\0'),
        "invalid copied text"
    );
    let data: Vec<_> = s.encode_utf16().chain(Some(0)).collect();
    let mem = Owned(unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len() * 2) });
    ensure!(!mem.0.is_null(), "clipboard allocation");
    {
        let lock = Lock::new(mem.0)?;
        // The allocated movable block has room for all words and the NUL.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), lock.1, data.len());
        }
    }
    let _guard = Clipboard::open(hwnd)?;
    ensure!(
        active() && version == clipboard_version(),
        "clipboard changed during Android copy"
    );
    ensure!(unsafe { EmptyClipboard() } != 0, "cannot clear clipboard");
    ensure!(
        !unsafe { SetClipboardData(UNICODE, mem.0) }.is_null(),
        "clipboard rejected data"
    );
    std::mem::forget(mem); // After success the system owns the HGLOBAL.
    // Observe this write while no other owner can change the contents.
    Ok(clipboard_version())
}

pub fn allow_files(hwnd: HWND) {
    unsafe {
        DragAcceptFiles(hwnd.0, 1);
    }
}
pub fn dropped_files(h: usize) -> Result<Vec<PathBuf>> {
    struct DropFiles(Handle);
    impl Drop for DropFiles {
        fn drop(&mut self) {
            unsafe {
                DragFinish(self.0);
            }
        }
    }
    ensure!(h != 0, "missing drop");
    let drop = DropFiles(h as Handle);
    let count = unsafe { DragQueryFileW(drop.0, u32::MAX, ptr::null_mut(), 0) };
    ensure!((1..=32).contains(&count), "drop 1 to 32 files");
    let mut paths = Vec::new();
    for i in 0..count {
        let n = unsafe { DragQueryFileW(drop.0, i, ptr::null_mut(), 0) };
        ensure!((1..=32767).contains(&n), "invalid file name");
        let mut chars = vec![0; n as usize + 1];
        ensure!(
            unsafe { DragQueryFileW(drop.0, i, chars.as_mut_ptr(), n + 1) } == n,
            "truncated file name"
        );
        paths.push(PathBuf::from(OsString::from_wide(&chars[..n as usize])));
    }
    Ok(paths)
}

pub fn upload_name(path: &Path) -> Result<String> {
    let filename = path
        .file_name()
        .and_then(|x| x.to_str())
        .context("expected Unicode file name")?;
    ensure!(
        !filename.is_empty() && !filename.contains(['/', '\\', ':', '\0']) && filename.len() <= 255,
        "unsupported file name"
    );
    Ok(format!("/sdcard/Download/{filename}"))
}

/// Construct an in-process Unicode HDROP for the hidden acceptance window.
/// DragFinish in the actual WM_DROPFILES handler releases this allocation.
pub fn lab_drop(hwnd: HWND, path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::{
        Foundation::WPARAM,
        UI::WindowsAndMessaging::{SendMessageW, WM_DROPFILES},
    };
    ensure!(
        path.is_absolute() && path.is_file() && !path.is_symlink(),
        "bad lab file"
    );
    let text: Vec<_> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    ensure!(text.len() <= 32769, "lab file name too long");
    let header = [20u32, 0, 0, 0, 1]; // DROPFILES offset, POINT, non-client bit, Unicode bit.
    let mem = Owned(unsafe { GlobalAlloc(GMEM_MOVEABLE, 20 + 2 * text.len()) });
    ensure!(!mem.0.is_null(), "drop allocation");
    {
        let lock = Lock::new(mem.0)?;
        unsafe {
            ptr::copy_nonoverlapping(header.as_ptr().cast::<u8>(), lock.1.cast::<u8>(), 20);
            ptr::copy_nonoverlapping(text.as_ptr(), lock.1.add(10), text.len());
        }
    }
    let h = mem.0 as usize;
    std::mem::forget(mem);
    unsafe {
        SendMessageW(hwnd, WM_DROPFILES, Some(WPARAM(h)), None);
    }
    Ok(())
}
