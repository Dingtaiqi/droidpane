// SPDX-License-Identifier: MIT OR Apache-2.0
//! A single pending job per window keeps the decoder lease budget bounded.
//! The direct path passes a texture lease to an MTA worker. It never requests
//! a desktop capture or accesses a flip-discard buffer after Present.
use super::{Readback, Source, encode_png};
use crate::gui::{
    decoder::{ColorSpace, GpuSurface, nv12_to_bgra},
    renderer::D3D11Renderer,
    window,
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Graphics::{
            Direct3D11::{ID3D11DeviceContext, ID3D11Multithread},
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
                WICConvertBitmapSource, WICDecodeMetadataCacheOnLoad,
            },
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
    },
    core::Interface,
};

enum Pixels {
    Decoder(ID3D11DeviceContext, GpuSurface),
    Upload(ID3D11DeviceContext, Readback),
    Nv12(Vec<u8>),
    Bgra(Vec<u8>),
}

struct Task {
    width: u32,
    height: u32,
    color: ColorSpace,
    destination: Option<PathBuf>,
    expected: Option<Vec<u8>>,
    path: &'static str,
}
enum Job {
    Unprotected(Task, Readback, Instant),
    Encoding(JoinHandle<Result<PathBuf>>),
}

pub struct Screenshots {
    initial: Option<PathBuf>,
    pending: Option<Job>,
    required: bool,
}
impl Drop for Screenshots {
    fn drop(&mut self) {
        if let Some(Job::Encoding(job)) = self.pending.take() {
            let _ = job.join();
        }
    }
}

impl Screenshots {
    pub fn new(initial: Option<PathBuf>) -> Self {
        Self {
            initial,
            pending: None,
            required: false,
        }
    }
    // Schedule only after Present has retained the corresponding native image.
    pub fn tick(&mut self, r: &D3D11Renderer, active: bool) -> Result<bool> {
        let pressed = window::take_capture();
        if let Some(job) = self.pending.take() {
            if pressed {
                window::status("A screenshot is still being saved");
            }
            match job.step(&r.context, false) {
                Ok(Some(job)) => self.pending = Some(job),
                Ok(None) => return Ok(self.required),
                Err(e) if self.required => return Err(e),
                Err(e) => failed(&e),
            }
        } else if active && (self.initial.is_some() || pressed) {
            self.required = self.initial.is_some();
            match Task::start(r, self.initial.take(), None) {
                Ok(job) => self.pending = Some(job),
                Err(e) if self.required => return Err(e),
                Err(e) => failed(&e),
            }
        } else if pressed {
            window::status("Waiting for a video frame");
        }
        Ok(false)
    }
    pub fn finish(&mut self, r: &D3D11Renderer) -> Result<()> {
        ensure!(
            self.initial.is_none(),
            "no video frame available for the requested screenshot"
        );
        if let Some(job) = self.pending.take()
            && let Err(e) = job.step(&r.context, true)
        {
            if self.required {
                return Err(e);
            }
            failed(&e);
        }
        Ok(())
    }

    pub fn verify(r: &D3D11Renderer, path: &Path) -> Result<()> {
        // Only explicit offline probes read the source a second time.
        let expected = r.last.as_ref().context("missing test input")?.bgra(
            &r.context,
            r.bgra.as_ref().map_or(&[], |b| b.scratch.as_slice()),
        )?;
        let job = Task::start(r, Some(path.to_owned()), Some(expected))?;
        ensure!(
            job.step(&r.context, true)?.is_none(),
            "screenshot probe pending"
        );
        Ok(())
    }
}

fn failed(e: &anyhow::Error) {
    eprintln!("screenshot failed: {e:#}");
    window::status("Screenshot failed");
}

impl Job {
    fn step(self, context: &ID3D11DeviceContext, finish: bool) -> Result<Option<Self>> {
        let worker = match self {
            Self::Unprotected(task, readback, started) => {
                // Legacy single-threaded D3D11 contexts cannot be used from
                // the encoder. Map on this thread only when already ready.
                let bytes = if finish {
                    readback.read(context, true)?
                } else if let Some(bytes) = readback.mapped(context, true)? {
                    bytes
                } else {
                    ensure!(
                        started.elapsed() < Duration::from_secs(3),
                        "GPU readback timed out"
                    );
                    return Ok(Some(Self::Unprotected(task, readback, started)));
                };
                task.spawn(Pixels::Nv12(bytes))?
            }
            Self::Encoding(worker) => worker,
        };
        if !finish && !worker.is_finished() {
            return Ok(Some(Self::Encoding(worker)));
        }
        let path = worker
            .join()
            .map_err(|_| anyhow::anyhow!("PNG worker stopped"))??;
        window::status(format!("Saved {}", path.display()));
        Ok(None)
    }
}

impl Task {
    fn start(
        r: &D3D11Renderer,
        destination: Option<PathBuf>,
        expected: Option<Vec<u8>>,
    ) -> Result<Job> {
        let snap = r.last.as_ref().context("no frame")?;
        let task = Task {
            width: snap.width,
            height: snap.height,
            color: snap.color,
            destination,
            expected,
            path: r.path(),
        };
        let pixels = match &snap.source {
            // DecoderDevice is constructed only after enabling multithread
            // protection. Keep the sample alive through the asynchronous map.
            Source::Decoder(gpu) => Pixels::Decoder(r.context.clone(), gpu.clone()),
            Source::Uploaded(tex) => {
                // This texture can be overwritten by the next video frame.
                // Order the GPU copy now, before handing the staging copy off.
                let readback = Readback::queue(&r.context, tex, 0, 0, 0, snap.width, snap.height)?;
                let protected = r
                    .context
                    .cast::<ID3D11Multithread>()
                    .or_else(|_| r.device.cast())
                    .is_ok_and(|mt| unsafe { mt.GetMultithreadProtected().as_bool() });
                if !protected {
                    unsafe { r.context.Flush() }
                    return Ok(Job::Unprotected(task, readback, Instant::now()));
                }
                Pixels::Upload(r.context.clone(), readback)
            }
            Source::Bgra => Pixels::Bgra(
                r.bgra
                    .as_ref()
                    .context("missing BGRA scratch")?
                    .scratch
                    .clone(),
            ),
        };
        Ok(Job::Encoding(task.spawn(pixels)?))
    }
    fn spawn(self, pixels: Pixels) -> Result<JoinHandle<Result<PathBuf>>> {
        Ok(thread::Builder::new()
            .name("pane-png".into())
            .spawn(move || {
                unsafe {
                    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                }
                struct Com;
                impl Drop for Com {
                    fn drop(&mut self) {
                        unsafe { CoUninitialize() }
                    }
                }
                let _com = Com;
                self.encode(pixels)
            })?)
    }
    fn frame(&self, pixels: Pixels) -> Result<Vec<u8>> {
        let nv12 = match pixels {
            Pixels::Decoder(ctx, source) => {
                let readback = Readback::queue(
                    &ctx,
                    &source.texture,
                    source.subresource,
                    source.left,
                    source.top,
                    self.width,
                    self.height,
                )?;
                let bytes = readback.read(&ctx, true)?;
                drop(source);
                bytes
            }
            Pixels::Upload(ctx, readback) => readback.read(&ctx, true)?,
            Pixels::Nv12(bytes) => bytes,
            Pixels::Bgra(bytes) => return Ok(bytes),
        };
        let mut bgra = Vec::new();
        nv12_to_bgra(
            &nv12,
            self.width,
            self.height,
            self.width,
            self.color,
            &mut bgra,
        );
        Ok(bgra)
    }
    fn encode(self, pixels: Pixels) -> Result<PathBuf> {
        // The decoder lease is no longer retained during WIC and file I/O.
        let bgra = self.frame(pixels)?;
        let bytes = encode_png(self.width, self.height, &bgra)?;
        if let Some(expected) = self.expected {
            ensure!(
                expected == bgra,
                "readback changed while capture was pending"
            );
            verify_pixels(&bytes, self.width, self.height, &expected)?;
            crate::report!(
                "screenshot_pixels path={} width={} height={} compared={} differing=0 bgra_sha256={:x}",
                self.path,
                self.width,
                self.height,
                u64::from(self.width) * u64::from(self.height),
                Sha256::digest(&bgra)
            );
        }
        let dest = match self.destination {
            Some(path) => path,
            None => std::env::current_dir()?
                .join(format!("DroidPane-{}.png", crate::session::unique()?)),
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .context("cannot create screenshot, use a new file")?;
        if let Err(e) = file.write_all(&bytes).and_then(|()| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return Err(e.into());
        }
        crate::report!(
            "screenshot saved=true width={} height={} path={} matrix={} range={} bytes={} async=true",
            self.width,
            self.height,
            self.path,
            if self.color.bt709 { "bt709" } else { "bt601" },
            if self.color.full_range {
                "full"
            } else {
                "limited"
            },
            bytes.len()
        );
        Ok(dest)
    }
}

fn verify_pixels(bytes: &[u8], w: u32, h: u32, expected: &[u8]) -> Result<()> {
    // All stream and decoder references are released before bytes goes away.
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let decoder =
            wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)?;
        let frame = decoder.GetFrame(0)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        ensure!((width, height) == (w, h), "PNG dimensions changed");
        let source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
        let mut pixels = vec![0u8; expected.len()];
        source.CopyPixels(std::ptr::null(), width * 4, &mut pixels)?;
        ensure!(pixels == expected, "PNG pixel mismatch");
    }
    Ok(())
}
