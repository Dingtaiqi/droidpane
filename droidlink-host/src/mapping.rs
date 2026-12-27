//! Single publisher, external readers. Both sides hold a kernel mutex while
//! accessing the mapped bytes. A reader never receives a mutable slice.
use crate::video::Geometry;
use anyhow::{Result, bail, ensure};
use droidlink_proto::{
    Header,
    gop::{CAPACITY, Gop},
};
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::*,
    System::{Memory::*, Threading::*},
};

const SIZE: usize = 64 + CAPACITY;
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
// A reader can hold the data mutex longer than the disconnect budget.
// A separate manual-reset event invalidates the view without touching
// protected memory. Open it only while inspecting a locked snapshot.
fn retirement_event(name: &str) -> Result<Option<Owned>> {
    let event = wide(&format!("{name}-Retired"));
    // SAFETY: the name is NUL terminated and the handle, if opened, is owned.
    let h = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, event.as_ptr()) };
    if h.is_null() && unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(Owned::new(h)?))
}

fn active(name: &str) -> Result<bool> {
    let Some(event) = retirement_event(name)? else {
        return Ok(false);
    };
    // SAFETY: the event remains open throughout this nonblocking poll.
    match unsafe { WaitForSingleObject(event.0, 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(io::Error::last_os_error().into()),
    }
}

pub struct Publisher {
    mapping: Mapping,
    retired: Owned,
    pub name: String,
    codec: u32,
    previous: Option<(u32, usize)>,
}
impl Publisher {
    pub fn new(display: u32, codec: u32) -> Result<Self> {
        let name = format!(
            "Local\\DroidLink-{}-{display}-{}",
            std::process::id(),
            crate::session::unique()?
        );
        let mapping = Mapping::open(&name, true)?;
        let event = wide(&format!("{name}-Retired"));
        // SAFETY: NUL-terminated name, default security, manual reset and
        // initially unsignaled. A reused named event cannot be trusted.
        let retired = unsafe {
            let owned = Owned::new(CreateEventW(ptr::null(), 1, 0, event.as_ptr()))?;
            ensure!(GetLastError() != ERROR_ALREADY_EXISTS, "event exists");
            owned
        };
        Ok(Self {
            mapping,
            retired,
            name,
            codec,
            previous: None,
        })
    }
    pub fn publish(&mut self, h: Header, mode: Geometry, gop: Option<&Gop>) -> Result<bool> {
        if gop.is_none() {
            self.previous = None;
        }
        let Some(_lock) = self.mapping.acquire(2)? else {
            return Ok(false);
        };
        let mut meta = [0; 64];
        let p = self.mapping.view.Value.cast::<u8>();
        if let Some(g) = gop {
            let data = g.bytes();
            ensure!(
                (1..=CAPACITY).contains(&data.len()) && g.last_seq() == h.seq,
                "invalid GOP"
            );
            let offset = match self.previous {
                Some((first, n)) if first == g.first_seq() && n <= data.len() => n,
                _ => 0,
            };
            meta[..4].copy_from_slice(b"DLFB");
            for (i, v) in [
                2,
                h.display,
                h.seq,
                h.flags as u32,
                data.len() as u32,
                mode.width,
                mode.height,
                h.pts_us as u32,
                (h.pts_us >> 32) as u32,
                self.codec,
                g.first_seq(),
                g.config_len() as u32,
                mode.rotation,
                mode.native_width,
                mode.native_height,
            ]
            .iter()
            .enumerate()
            {
                meta[4 + i * 4..8 + i * 4].copy_from_slice(&v.to_le_bytes());
            }
            // SAFETY: the mapping spans SIZE. Copy only the missing suffix of
            // the same immutable prefix, or the whole GOP after a new IDR.
            unsafe {
                ptr::copy_nonoverlapping(
                    data.as_ptr().add(offset),
                    p.add(64 + offset),
                    data.len() - offset,
                );
            }
            self.previous = Some((g.first_seq(), data.len()));
        }
        // SAFETY: kernel mutex is held until both bytes and metadata are ready.
        unsafe {
            ptr::copy_nonoverlapping(meta.as_ptr(), p, 64);
        }
        Ok(true)
    }
}
impl Drop for Publisher {
    fn drop(&mut self) {
        // SAFETY: the publisher still owns the event. Signal before trying
        // to clear the header so a busy reader can notice immediately.
        unsafe {
            SetEvent(self.retired.0);
        }
        // A separate reader may keep the old mapping alive across reconnects.
        // Do not leave a valid-looking snapshot when we can retire it safely.
        if let Ok(Some(_guard)) = self.mapping.acquire(100) {
            // SAFETY: the writable view spans SIZE and the mutex is still held.
            unsafe { ptr::write_bytes(self.mapping.view.Value.cast::<u8>(), 0, 64) }
        }
    }
}
pub fn inspect(name: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let map = Mapping::open(name, false)?;
    let _lock = map
        .acquire(2000)?
        .ok_or_else(|| anyhow::anyhow!("view busy"))?;
    ensure!(active(name)?, "GOP not ready");
    // SAFETY: mapping spans SIZE. No borrowed bytes outlive the mutex guard.
    let b = unsafe { std::slice::from_raw_parts(map.view.Value.cast::<u8>(), SIZE) };
    let field = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    ensure!(&b[..4] == b"DLFB" && field(4) == 2, "GOP not ready");
    let n = field(20) as usize;
    ensure!(
        (1..=CAPACITY).contains(&n)
            && field(44) <= field(12)
            && field(48) > 0
            && (field(48) as usize) < n,
        "invalid GOP header"
    );
    Ok(format!(
        "display={} first={} seq={} bytes={n} config={} width={} height={} codec={} rotation={} sha256={:x}",
        field(8),
        field(44),
        field(12),
        field(48),
        field(24),
        field(28),
        field(40),
        field(52),
        Sha256::digest(&b[64..64 + n])
    ))
}

pub struct ShmSnapshot {
    pub native_width: u32,
    pub native_height: u32,
    pub rotation: u32,
    pub seq: u32,
    pub first_seq: u32,
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub codec: u32,
    pub data: Vec<u8>,
}

/// Zero-copy read-only view over a publisher's `Local\DroidLink-*` mapping.
pub struct ShmReader {
    name: String,
    map: Mapping,
}

// SAFETY: ShmReader owns its Win32 handles exclusively and is moved to a
// single dedicated reader thread.
unsafe impl Send for ShmReader {}

impl ShmReader {
    pub fn open(name: &str) -> Result<Self> {
        let map = Mapping::open(name, false)?;
        Ok(Self {
            name: name.to_owned(),
            map,
        })
    }

    pub fn poll_latest(&self, last_seq: Option<u32>) -> Result<Option<ShmSnapshot>> {
        let Some(_lock) = self.map.acquire(5)? else {
            return Ok(None);
        };
        if !active(&self.name)? {
            bail!("shared mapping retired");
        }
        // SAFETY: mapping spans SIZE and mutex is held for the read copy.
        let b = unsafe { std::slice::from_raw_parts(self.map.view.Value.cast::<u8>(), SIZE) };
        let field = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        if &b[..4] != b"DLFB" || field(4) != 2 {
            return Ok(None);
        }
        let seq = field(12);
        if last_seq == Some(seq) {
            return Ok(None);
        }
        let n = field(20) as usize;
        if !(1..=CAPACITY).contains(&n) {
            return Ok(None);
        }
        let pts_us = u64::from(field(32)) | (u64::from(field(36)) << 32);
        ensure!(
            (64..=8192).contains(&field(24))
                && (64..=8192).contains(&field(28))
                && field(40) <= 1
                && field(52) <= 3
                && (1..=65536).contains(&field(56))
                && (1..=65536).contains(&field(60)),
            "invalid shared frame geometry"
        );
        Ok(Some(ShmSnapshot {
            rotation: field(52),
            native_width: field(56),
            native_height: field(60),
            seq,
            first_seq: field(44),
            width: field(24),
            height: field(28),
            pts_us,
            codec: field(40),
            data: b[64..64 + n].to_vec(),
        }))
    }
}

/// Separate process holds a read lock to exercise real backpressure.
pub fn hold(name: &str) -> Result<String> {
    use std::io::Write;
    let map = Mapping::open(name, false)?;
    let _lock = map
        .acquire(2000)?
        .ok_or_else(|| anyhow::anyhow!("view busy"))?;
    ensure!(active(name)?, "GOP not ready");
    println!("LOCKED");
    io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use droidlink_proto::Kind;

    fn ready_publisher() -> Result<Publisher> {
        let mut publisher = Publisher::new(17, 0)?;
        let mut gop = Gop::new(0)?;
        let h = Header::new(Kind::Video, 17, 0);
        assert!(gop.push(
            h,
            &[
                0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 9, 0, 0, 0, 1, 0x65, 9
            ]
        )?);
        assert!(publisher.publish(h, Geometry::default(), Some(&gop))?);
        assert!(inspect(&publisher.name)?.contains("display=17"));
        Ok(publisher)
    }

    #[test]
    fn publisher_exit_invalidates_reader_held_view() -> Result<()> {
        let publisher = ready_publisher()?;
        let name = publisher.name.clone();
        let reader = Mapping::open(&name, false)?;
        drop(publisher);
        {
            let _lock = reader.acquire(1000)?.expect("reader lock");
            // SAFETY: the 64-byte header is inside the locked view.
            let meta = unsafe { std::slice::from_raw_parts(reader.view.Value.cast::<u8>(), 64) };
            assert_eq!(meta, &[0; 64]);
        }
        assert!(!active(&name)?);
        assert_eq!(inspect(&name).unwrap_err().to_string(), "GOP not ready");
        drop(reader);
        assert!(Mapping::open(&name, false).is_err());
        Ok(())
    }

    #[test]
    fn held_mutex_cannot_hide_retirement_or_block_shutdown() -> Result<()> {
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };
        let publisher = ready_publisher()?;
        let name = publisher.name.clone();
        // Retain both objects so an unsignaled event cannot look retired
        // merely because the publisher closed its last handle.
        let _reader = Mapping::open(&name, false)?;
        let _watch = retirement_event(&name)?.expect("event exists");
        let (locked, ready) = mpsc::channel();
        let (release, until) = mpsc::channel();
        let other = name.clone();
        let worker = std::thread::spawn(move || -> Result<()> {
            let reader = Mapping::open(&other, false)?;
            let _lock = reader.acquire(2000)?.expect("lock held");
            ensure!(active(&other)?);
            locked.send(())?;
            until.recv_timeout(Duration::from_secs(5))?;
            ensure!(!active(&other)?, "stale GOP accepted under a busy mutex");
            Ok(())
        });
        ready.recv_timeout(Duration::from_secs(3))?;
        let t = Instant::now();
        drop(publisher);
        assert!(t.elapsed() < Duration::from_secs(2));
        release.send(())?;
        worker.join().unwrap()?;
        assert_eq!(inspect(&name).unwrap_err().to_string(), "GOP not ready");
        Ok(())
    }
}
