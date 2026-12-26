//! Single publisher, external readers. Both sides hold a kernel mutex while
//! accessing the mapped bytes. A reader never receives a mutable slice.
use anyhow::{Result, bail, ensure};
use droidlink_proto::{Header, MAX};
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::*,
    System::{Memory::*, Threading::*},
};

const SIZE: usize = 64 + MAX;
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
struct Owned(HANDLE);
impl Owned {
    fn new(handle: HANDLE) -> Result<Self> {
        if handle.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(handle))
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
struct Lock<'a>(&'a Owned);
impl Drop for Lock<'_> {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0.0);
        }
    }
}
struct Mapping {
    _file: Owned,
    mutex: Owned,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}
impl Mapping {
    fn open(name: &str, write: bool) -> Result<Self> {
        ensure!(
            name.starts_with("Local\\DroidLink-") && !name.contains('\0'),
            "invalid mapping name"
        );
        let obj = wide(name);
        let guard = wide(&format!("{name}-Mutex"));
        // SAFETY: names are live, NUL terminated UTF-16; each successful handle
        // is immediately owned. Map exactly SIZE even when opening other processes.
        unsafe {
            let mutex = if write {
                let h = Owned::new(CreateMutexW(ptr::null(), 0, guard.as_ptr()))?;
                ensure!(GetLastError() != ERROR_ALREADY_EXISTS, "mutex exists");
                h
            } else {
                Owned::new(OpenMutexW(
                    0x00100000 | MUTEX_MODIFY_STATE,
                    0,
                    guard.as_ptr(),
                ))?
            };
            let file = if write {
                let h = Owned::new(CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    ptr::null(),
                    PAGE_READWRITE,
                    0,
                    SIZE as u32,
                    obj.as_ptr(),
                ))?;
                ensure!(GetLastError() != ERROR_ALREADY_EXISTS, "mapping exists");
                h
            } else {
                Owned::new(OpenFileMappingW(FILE_MAP_READ, 0, obj.as_ptr()))?
            };
            let view = MapViewOfFile(
                file.0,
                if write { FILE_MAP_WRITE } else { FILE_MAP_READ },
                0,
                0,
                SIZE,
            );
            if view.Value.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            Ok(Self {
                _file: file,
                mutex,
                view,
            })
        }
    }
    fn acquire(&self, ms: u32) -> Result<Option<Lock<'_>>> {
        match unsafe { WaitForSingleObject(self.mutex.0, ms) } {
            WAIT_OBJECT_0 => Ok(Some(Lock(&self.mutex))),
            WAIT_TIMEOUT => Ok(None),
            WAIT_ABANDONED => {
                drop(Lock(&self.mutex));
                bail!("abandoned frame lock")
            }
            _ => Err(io::Error::last_os_error().into()),
        }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view);
        }
    }
}
pub struct Publisher {
    mapping: Mapping,
    pub name: String,
}
impl Publisher {
    pub fn new(display: u32) -> Result<Self> {
        let name = format!(
            "Local\\DroidLink-{}-{display}-{}",
            std::process::id(),
            crate::session::unique()?
        );
        let mapping = Mapping::open(&name, true)?;
        Ok(Self { mapping, name })
    }
    pub fn publish(&mut self, h: Header, dimensions: [u32; 3], data: &[u8]) -> Result<bool> {
        ensure!(
            !data.is_empty() && data.len() <= MAX,
            "invalid video length"
        );
        let Some(_lock) = self.mapping.acquire(2)? else {
            return Ok(false);
        };
        let [width, height, codec] = dimensions;
        let mut meta = [0; 64];
        meta[..4].copy_from_slice(b"DLFB");
        for (i, v) in [
            1,
            h.display,
            h.seq,
            h.flags as u32,
            data.len() as u32,
            width,
            height,
        ]
        .iter()
        .enumerate()
        {
            meta[4 + i * 4..8 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        meta[32..40].copy_from_slice(&h.pts_us.to_le_bytes());
        meta[40..44].copy_from_slice(&codec.to_le_bytes());
        // SAFETY: write-enabled view spans SIZE, payload is bounded above and
        // comes from a private Rust allocation. The mutex covers both copies.
        unsafe {
            let p = self.mapping.view.Value.cast::<u8>();
            ptr::copy_nonoverlapping(data.as_ptr(), p.add(64), data.len());
            ptr::copy_nonoverlapping(meta.as_ptr(), p, 64);
        }
        Ok(true)
    }
}
pub fn inspect(name: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let map = Mapping::open(name, false)?;
    let _lock = map
        .acquire(2000)?
        .ok_or_else(|| anyhow::anyhow!("view busy"))?;
    // SAFETY: the mapping spans SIZE and the mutex prevents mutation during
    // this immutable borrow. No borrowed bytes outlive the lock or mapping.
    let b = unsafe { std::slice::from_raw_parts(map.view.Value.cast::<u8>(), SIZE) };
    let field = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    ensure!(&b[..4] == b"DLFB" && field(4) == 1, "frame not ready");
    let n = field(20) as usize;
    ensure!((1..=MAX).contains(&n), "invalid frame length");
    Ok(format!(
        "display={} seq={} flags={} bytes={n} width={} height={} codec={} pts_us={} sha256={:x}",
        field(8),
        field(12),
        field(16),
        field(24),
        field(28),
        field(40),
        u64::from_le_bytes(b[32..40].try_into()?),
        Sha256::digest(&b[64..64 + n])
    ))
}
