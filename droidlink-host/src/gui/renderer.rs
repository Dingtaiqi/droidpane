//! Direct3D 11 flip-model hardware renderer with a single-pass GPU NV12 -> BGRA
//! VideoProcessor path and automatic BGRA fallback for adapters without video support.
#[path = "capture.rs"]
mod capture;
use super::decoder::{
    self, ColorSpace, ComMfGuard, DecodedFrame, DecoderDevice, GpuSurface, PixelFormat,
    nv12_to_bgra,
};
use super::layout::Viewport;
use anyhow::{Context, Result, ensure};
pub use capture::Screenshots;
use capture::{Snapshot, Source};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::Instant;
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Query, ID3D11RenderTargetView,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice,
    IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::core::{BOOL, Interface};

struct VideoPath {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    upload: Option<Upload>,
    output_view: Option<ID3D11VideoProcessorOutputView>,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    last_color_space: Option<ColorSpace>,
}

struct Upload {
    staging_nv12: ID3D11Texture2D,
    gpu_nv12: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
}

struct BgraPath {
    staging_bgra: Option<ID3D11Texture2D>,
    scratch: Vec<u8>,
    src_w: u32,
    src_h: u32,
}

pub struct D3D11Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swapchain: IDXGISwapChain1,
    waitable: HANDLE,
    rtv: Option<ID3D11RenderTargetView>,
    video: Option<VideoPath>,
    bgra: Option<BgraPath>,
    client_w: u32,
    client_h: u32,
    vsync: bool,
    allow_tearing: bool,
    driver_label: &'static str,
    last_viewport: Viewport,
    device_for_decoder: Option<DecoderDevice>,
    path: &'static str,
    last: Option<Snapshot>,
    in_flight: VecDeque<(ID3D11Query, GpuSurface)>,
    free_queries: Vec<ID3D11Query>,
    _mf: ComMfGuard,
}

/// Created on the coordinator MTA and kept alive until every HWND and MFT
/// worker has terminated. D3D11 protects context calls, never the message loop,
/// socket reads, swap-chain waits or independent per-processor state.
pub struct SharedDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    driver_label: &'static str,
    decoder: Option<DecoderDevice>,
}

impl SharedDevice {
    pub fn new(windows: usize) -> Result<Self> {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        let mut driver_label = "d3d11-hw";

        let hw_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let created = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                hw_flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if created.is_err() {
            driver_label = "d3d11-hw-novid";
            let hw_basic = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if hw_basic.is_err() {
                driver_label = "d3d11-warp";
                unsafe {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_WARP,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                    .context("D3D11CreateDevice failed for hardware and WARP")?;
                }
            }
        }

        let device = device.context("missing ID3D11Device")?;
        let context = context.context("missing ID3D11DeviceContext")?;
        let protected = context
            .cast::<ID3D11Multithread>()
            .or_else(|_| device.cast())
            .is_ok_and(|mt| unsafe {
                let _ = mt.SetMultithreadProtected(true);
                mt.GetMultithreadProtected().as_bool()
            });
        ensure!(
            windows == 1 || protected,
            "shared context cannot enable ID3D11Multithread"
        );
        let decoder = if protected
            && driver_label == "d3d11-hw"
            && device.cast::<ID3D11VideoDevice>().is_ok()
            && context.cast::<ID3D11VideoContext>().is_ok()
        {
            DecoderDevice::new(&device)
                .map_err(|err| {
                    eprintln!("DXGI manager unavailable: {err:#}");
                })
                .ok()
        } else {
            None
        };
        crate::report!(
            "gpu_pool windows={windows} devices=1 managers={} driver={driver_label} multithread={protected}",
            u8::from(decoder.is_some())
        );
        Ok(Self {
            device,
            context,
            driver_label,
            decoder,
        })
    }

    pub fn verify(&self) -> Result<()> {
        unsafe { self.device.GetDeviceRemovedReason() }.context("shared D3D11 device was removed")
    }
}

impl D3D11Renderer {
    pub fn new(
        gpu: &SharedDevice,
        hwnd: HWND,
        client_w: u32,
        client_h: u32,
        vsync: bool,
    ) -> Result<Self> {
        let mf = ComMfGuard::new()?;
        let device = gpu.device.clone();
        let context = gpu.context.clone();
        let driver_label = gpu.driver_label;
        let device_for_decoder = gpu.decoder.as_ref().map(DecoderDevice::for_window);
        let dxgi_dev: IDXGIDevice = device.cast()?;
        let adapter: IDXGIAdapter = unsafe { dxgi_dev.GetAdapter()? };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

        let mut allow_tearing = false;
        if !vsync && let Ok(f5) = factory.cast::<IDXGIFactory5>() {
            let mut support = BOOL(0);
            if unsafe {
                f5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&mut support as *mut BOOL).cast(),
                    std::mem::size_of::<BOOL>() as u32,
                )
            }
            .is_ok()
            {
                allow_tearing = support.as_bool();
            }
        }

        let mut sc_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if allow_tearing {
            sc_flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: client_w.max(1),
            Height: client_h.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: sc_flags,
        };
        let swapchain = unsafe {
            factory
                .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
                .context("CreateSwapChainForHwnd failed")?
        };
        // Check the swap chain too. The decoder separately verifies every
        // leased texture against this device before publishing a GPU surface.
        let actual: ID3D11Device = unsafe { swapchain.GetDevice()? };
        ensure!(actual == device, "unexpected swap chain device");
        let waitable = if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
            unsafe {
                let _ = sc2.SetMaximumFrameLatency(1);
                sc2.GetFrameLatencyWaitableObject()
            }
        } else {
            HANDLE::default()
        };

        let mut renderer = Self {
            device_for_decoder,
            path: "pending",
            last: None,
            in_flight: VecDeque::new(),
            free_queries: Vec::new(),
            _mf: mf,
            device,
            context,
            swapchain,
            waitable,
            rtv: None,
            video: None,
            bgra: None,
            client_w: client_w.max(1),
            client_h: client_h.max(1),
            vsync,
            allow_tearing,
            driver_label,
            last_viewport: Viewport::fit(client_w.max(1), client_h.max(1), 1, 1),
        };
        renderer.rebuild_backbuffer_rtv()?;
        Ok(renderer)
    }

    pub fn decoder_device(&self, enabled: bool) -> Option<DecoderDevice> {
        self.device_for_decoder
            .clone()
            .filter(|d| enabled && d.available())
    }
    pub fn path(&self) -> &'static str {
        self.path
    }
    pub fn png(&self) -> Result<Vec<u8>> {
        let last = self
            .last
            .as_ref()
            .context("no displayed frame to capture")?;
        last.png(
            &self.context,
            self.bgra.as_ref().map_or(&[], |b| b.scratch.as_slice()),
        )
    }
    pub fn label(&self) -> &'static str {
        match self.path {
            "dxgi-zero-copy" => "d3d11-vp/dxgi-zero-copy",
            "cpu-upload" => "d3d11-vp/cpu-upload",
            "cpu-bgra" => "d3d11/cpu-bgra",
            _ => self.driver_label,
        }
    }

    pub fn last_viewport(&self) -> Viewport {
        self.last_viewport
    }

    fn rebuild_backbuffer_rtv(&mut self) -> Result<()> {
        let back: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
        let mut rtv = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&back, None, Some(&mut rtv))?;
        }
        self.rtv = rtv;
        Ok(())
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || (width == self.client_w && height == self.client_h) {
            return Ok(());
        }
        self.rtv = None;
        self.video = None;
        if let Some(bp) = self.bgra.as_mut() {
            bp.staging_bgra = None;
        }
        unsafe {
            self.context.Flush();
        }
        let mut sc_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if self.allow_tearing {
            sc_flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }
        unsafe {
            self.swapchain
                .ResizeBuffers(
                    2,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(sc_flags as i32),
                )
                .context("ResizeBuffers failed")?;
        }
        self.client_w = width;
        self.client_h = height;
        self.rebuild_backbuffer_rtv()?;
        Ok(())
    }

    /// Collect only completed BLTs. The query writes TRUE only after the GPU
    /// has finished reading this array slice. Keep at most three pending BLTs
    /// to avoid exhausting the transform's sample pool on a busy GPU.
    fn retire(&mut self, all: bool) -> Result<()> {
        let start = Instant::now();
        while let Some((query, _)) = self.in_flight.front() {
            let must_wait = all || self.in_flight.len() >= 3;
            let mut done = BOOL(0);
            let flags = if must_wait {
                0
            } else {
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32
            };
            unsafe {
                self.context.GetData(
                    query,
                    Some((&mut done as *mut BOOL).cast()),
                    size_of::<BOOL>() as u32,
                    flags,
                )?;
            }
            if done.as_bool() {
                let (query, _) = self.in_flight.pop_front().unwrap();
                self.free_queries.push(query);
            } else if !must_wait {
                break;
            } else {
                ensure!(
                    start.elapsed().as_millis() < 2000,
                    "decoder surface retirement timed out"
                );
                std::thread::yield_now();
            }
        }
        Ok(())
    }

    fn completion_query(&mut self) -> Result<ID3D11Query> {
        if let Some(query) = self.free_queries.pop() {
            return Ok(query);
        }
        let mut query = None;
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        unsafe {
            self.device.CreateQuery(&desc, Some(&mut query))?;
        }
        query.context("missing D3D11 event query")
    }

    pub fn present_frame(&mut self, frame: &DecodedFrame) -> Result<u64> {
        let start = Instant::now();
        self.render(frame)?;
        self.present()?;
        Ok(start.elapsed().as_micros() as u64)
    }

    /// A bench-only read of the *rendered* BGRA output before flip-discard.
    pub fn probe_frame(&mut self, frame: &DecodedFrame) -> Result<(Vec<u8>, Vec<u8>)> {
        self.render(frame)?;
        let back: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
        let vp = self.last_viewport;
        let pixels = capture::read_pixels(
            &self.context,
            &back,
            0,
            vp.x as u32,
            vp.y as u32,
            vp.width,
            vp.height,
        )?;
        if let Some(vp) = self.video.as_ref() {
            unsafe {
                if let Ok(vc1) = vp.video_context.cast::<ID3D11VideoContext1>() {
                    crate::report!(
                        "color_vp api=dxgi input={} output={}",
                        vc1.VideoProcessorGetStreamColorSpace1(&vp.processor, 0).0,
                        vc1.VideoProcessorGetOutputColorSpace1(&vp.processor).0
                    );
                } else {
                    crate::report!(
                        "color_vp api=d3d11 input={} output={}",
                        vp.video_context
                            .VideoProcessorGetStreamColorSpace(&vp.processor, 0)
                            ._bitfield,
                        vp.video_context
                            .VideoProcessorGetOutputColorSpace(&vp.processor)
                            ._bitfield
                    );
                }
            }
        }
        let nv12 = match &frame.gpu {
            Some(gpu) => capture::read_surface(&self.context, gpu, frame.width, frame.height)?,
            None => frame.data.clone(),
        };
        self.present()?;
        Ok((pixels, nv12))
    }

    fn render(&mut self, frame: &DecodedFrame) -> Result<()> {
        if !self.waitable.is_invalid() {
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(
                    self.waitable.0 as _,
                    100,
                );
            }
        }
        self.retire(false)?;
        self.last_viewport = Viewport::fit(self.client_w, self.client_h, frame.width, frame.height);
        let (width, height, color) = (frame.width, frame.height, frame.color_space);
        let readback;
        let mut bytes = frame.data.as_slice();
        if let Some(gpu) = frame.gpu.as_ref() {
            if let Some(device) = self.decoder_device(true) {
                let direct = self.completion_query().and_then(|q| {
                    self.render_nv12_vp(frame, Some(gpu), &[])?;
                    unsafe {
                        self.context.End(&q);
                    }
                    self.in_flight.push_back((q, gpu.clone()));
                    Ok(())
                });
                match direct {
                    Ok(()) => {
                        self.last = Some(Snapshot {
                            source: Source::Decoder(gpu.clone()),
                            width,
                            height,
                            color,
                        });
                        self.path = "dxgi-zero-copy";
                        return Ok(());
                    }
                    Err(e) => {
                        device.disable(&e);
                        self.video = None;
                    }
                }
            }
            // Only frames already published before the worker sees the disable
            // flag take this path. Subsequent frames arrive in system memory.
            readback = capture::read_surface(&self.context, gpu, width, height)?;
            bytes = &readback;
        }

        ensure!(
            frame.stride >= width
                && bytes.len()
                    >= frame.stride as usize
                        * height as usize
                        * (if frame.format == PixelFormat::Nv12 {
                            3
                        } else {
                            8
                        })
                        / 2,
            "short frame"
        );
        if frame.format == PixelFormat::Nv12 && width.is_multiple_of(2) && height.is_multiple_of(2)
        {
            match self.render_nv12_vp(frame, None, bytes) {
                Ok(()) => {
                    let upload = self
                        .video
                        .as_ref()
                        .and_then(|vp| vp.upload.as_ref())
                        .context("missing upload texture")?;
                    self.last = Some(Snapshot {
                        source: Source::Uploaded(upload.gpu_nv12.clone()),
                        width,
                        height,
                        color,
                    });
                    self.path = "cpu-upload";
                    return Ok(());
                }
                Err(e) => {
                    if self.path != "cpu-bgra" {
                        eprintln!("D3D11 video processor unavailable ({e:#}), using CPU BGRA");
                    }
                    self.video = None;
                }
            }
        }
        self.render_bgra_fallback(frame, bytes)?;
        self.last = Some(Snapshot {
            source: Source::Bgra,
            width,
            height,
            color,
        });
        self.path = "cpu-bgra";
        Ok(())
    }

    fn present(&self) -> Result<()> {
        let present_flags = if !self.vsync && self.allow_tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            DXGI_PRESENT(0)
        };
        let sync = u32::from(self.vsync);
        unsafe {
            self.swapchain.Present(sync, present_flags).ok()?;
        }
        Ok(())
    }

    fn render_nv12_vp(
        &mut self,
        frame: &DecodedFrame,
        gpu: Option<&GpuSurface>,
        bytes: &[u8],
    ) -> Result<()> {
        let need_rebuild = match &self.video {
            Some(vp) => {
                vp.src_w != frame.width
                    || vp.src_h != frame.height
                    || vp.dst_w != self.client_w
                    || vp.dst_h != self.client_h
            }
            None => true,
        };
        if need_rebuild {
            self.video = Some(self.create_video_path(frame.width, frame.height)?);
        }
        let vp = self.video.as_mut().context("missing video path")?;
        if vp.output_view.is_none() {
            let back: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov = None;
            unsafe {
                vp.video_device.CreateVideoProcessorOutputView(
                    &back,
                    &vp.enumerator,
                    &out_desc,
                    Some(&mut ov),
                )?;
            }
            vp.output_view = ov;
        }
        let output_view = vp.output_view.clone().context("missing VPOV")?;

        let input_view = if let Some(gpu) = gpu {
            // MipLevels == 1 was verified when acquiring the decoder texture.
            Self::input_view(vp, &gpu.texture, gpu.subresource)?
        } else {
            if vp.upload.is_none() {
                vp.upload = Some(Self::create_upload(&self.device, vp)?);
            }
            let upload = vp.upload.as_ref().context("missing CPU upload")?;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context.Map(
                    &upload.staging_nv12,
                    0,
                    D3D11_MAP_WRITE,
                    0,
                    Some(&mut mapped),
                )?;
            }
            let dst_pitch = mapped.RowPitch as usize;
            let src_stride = frame.stride as usize;
            let w = frame.width as usize;
            let h = frame.height as usize;
            let uv_h = h / 2;
            let dst_slice = unsafe {
                std::slice::from_raw_parts_mut(mapped.pData.cast::<u8>(), dst_pitch * (h + uv_h))
            };
            for row in 0..h {
                dst_slice[row * dst_pitch..row * dst_pitch + w]
                    .copy_from_slice(&bytes[row * src_stride..row * src_stride + w]);
            }
            let src_uv = &bytes[src_stride * h..];
            let dst_uv = &mut dst_slice[dst_pitch * h..];
            for row in 0..uv_h {
                dst_uv[row * dst_pitch..row * dst_pitch + w]
                    .copy_from_slice(&src_uv[row * src_stride..row * src_stride + w]);
            }
            unsafe {
                self.context.Unmap(&upload.staging_nv12, 0);
                self.context
                    .CopyResource(&upload.gpu_nv12, &upload.staging_nv12);
            }

            upload.input_view.clone()
        };
        // Exclude right/bottom crops even if the origin is zero.
        // A validated, opaque NV12 surface covering the entire client
        // replaces every RGB pixel in VideoProcessorBlt below. The swap
        // chain ignores alpha. A failed blit returns before Present and
        // both CPU fallback paths still clear their target.
        if !self.last_viewport.direct_frame_fills_target(
            (self.client_w, self.client_h),
            (frame.width, frame.height),
            gpu.filter(|g| g.full_extent).map(|g| (g.left, g.top)),
        ) && let Some(rtv) = &self.rtv
        {
            unsafe {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }

        let (left, top) = gpu.map_or((0, 0), |g| (g.left as i32, g.top as i32));
        let src_rect = RECT {
            left,
            top,
            right: left + frame.width as i32,
            bottom: top + frame.height as i32,
        };
        let dst_rect = RECT {
            left: self.last_viewport.x,
            top: self.last_viewport.y,
            right: self.last_viewport.x + self.last_viewport.width as i32,
            bottom: self.last_viewport.y + self.last_viewport.height as i32,
        };
        if vp.last_color_space != Some(frame.color_space) {
            unsafe {
                vp.video_context
                    .VideoProcessorSetStreamAutoProcessingMode(&vp.processor, 0, false);
                if let Ok(vc1) = vp.video_context.cast::<ID3D11VideoContext1>() {
                    let input_cs = match (frame.color_space.bt709, frame.color_space.full_range) {
                        (true, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                        (true, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                        (false, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
                        (false, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
                    };
                    vc1.VideoProcessorSetStreamColorSpace1(&vp.processor, 0, input_cs);
                    vc1.VideoProcessorSetOutputColorSpace1(
                        &vp.processor,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                } else {
                    // D3D11_VIDEO_PROCESSOR_COLOR_SPACE bitfield:
                    // bit 0: Usage (0=playback), bit 1: RGB_Range (0=full 0..255),
                    // bit 2: YCbCr_Matrix (0=BT.601, 1=BT.709),
                    // bits 4..5: Nominal_Range (1=16..235, 2=0..255).
                    let in_bits = ((u32::from(frame.color_space.bt709)) << 2)
                        | (if frame.color_space.full_range {
                            2u32
                        } else {
                            1u32
                        } << 4);
                    let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: in_bits };
                    let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                    vp.video_context
                        .VideoProcessorSetStreamColorSpace(&vp.processor, 0, &in_cs);
                    vp.video_context
                        .VideoProcessorSetOutputColorSpace(&vp.processor, &out_cs);
                }
            }
            vp.last_color_space = Some(frame.color_space);
        }

        let target_rect = RECT {
            left: 0,
            top: 0,
            right: self.client_w as i32,
            bottom: self.client_h as i32,
        };
        unsafe {
            vp.video_context.VideoProcessorSetStreamSourceRect(
                &vp.processor,
                0,
                true,
                Some(&src_rect),
            );
            vp.video_context.VideoProcessorSetStreamDestRect(
                &vp.processor,
                0,
                true,
                Some(&dst_rect),
            );
            vp.video_context.VideoProcessorSetOutputTargetRect(
                &vp.processor,
                true,
                Some(&target_rect),
            );
        }

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let res = unsafe {
            vp.video_context.VideoProcessorBlt(
                &vp.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
        }
        res?;
        Ok(())
    }

    fn create_video_path(&self, width: u32, height: u32) -> Result<VideoPath> {
        let video_device: ID3D11VideoDevice = self.device.cast()?;
        let video_context: ID3D11VideoContext = self.context.cast()?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: self.client_w,
            OutputHeight: self.client_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc)? };
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        Ok(VideoPath {
            video_device,
            video_context,
            enumerator,
            processor,
            upload: None,
            output_view: None,
            src_w: width,
            src_h: height,
            dst_w: self.client_w,
            dst_h: self.client_h,
            last_color_space: None,
        })
    }
    fn create_upload(device: &ID3D11Device, vp: &VideoPath) -> Result<Upload> {
        let (width, height) = (vp.src_w, vp.src_h);
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_nv12 = None;
        unsafe {
            device.CreateTexture2D(&staging_desc, None, Some(&mut staging_nv12))?;
        }
        let staging_nv12 = staging_nv12.context("staging NV12 failed")?;

        let gpu_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_DEFAULT,
            CPUAccessFlags: 0,
            BindFlags: 0,
            ..staging_desc
        };
        let mut gpu_nv12 = None;
        unsafe {
            device.CreateTexture2D(&gpu_desc, None, Some(&mut gpu_nv12))?;
        }
        let gpu_nv12 = gpu_nv12.context("gpu NV12 failed")?;

        let input_view = Self::input_view(vp, &gpu_nv12, 0)?;
        Ok(Upload {
            staging_nv12,
            gpu_nv12,
            input_view,
        })
    }

    fn input_view(
        vp: &VideoPath,
        texture: &ID3D11Texture2D,
        slice: u32,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            vp.video_device.CreateVideoProcessorInputView(
                texture,
                &vp.enumerator,
                &in_desc,
                Some(&mut input_view),
            )?;
        }
        input_view.context("missing VP input view")
    }

    fn render_bgra_fallback(&mut self, frame: &DecodedFrame, bytes: &[u8]) -> Result<()> {
        let bp = self.bgra.get_or_insert_with(|| BgraPath {
            staging_bgra: None,
            scratch: Vec::new(),
            src_w: 0,
            src_h: 0,
        });
        let vp = self.last_viewport;
        if bp.staging_bgra.is_none() || bp.src_w != vp.width || bp.src_h != vp.height {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: vp.width,
                Height: vp.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            }
            bp.staging_bgra = tex;
            bp.src_w = vp.width;
            bp.src_h = vp.height;
        }
        match frame.format {
            PixelFormat::Nv12 => nv12_to_bgra(
                bytes,
                frame.width,
                frame.height,
                frame.stride,
                frame.color_space,
                &mut bp.scratch,
            ),
            PixelFormat::Bgra => {
                bp.scratch.clear();
                for line in bytes
                    .chunks_exact(frame.stride as usize * 4)
                    .take(frame.height as usize)
                {
                    bp.scratch
                        .extend_from_slice(&line[..frame.width as usize * 4]);
                }
            }
        }
        let staging = bp
            .staging_bgra
            .as_ref()
            .context("missing BGRA staging texture")?;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut map))?;
        }
        let (w, h) = (vp.width as usize, vp.height as usize);
        let (sw, sh) = (frame.width as usize, frame.height as usize);
        for y in 0..h {
            let row = y * sh / h * sw * 4;
            let src = &bp.scratch[row..row + sw * 4];
            let dst = unsafe {
                std::slice::from_raw_parts_mut(
                    map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                    w * 4,
                )
            };
            if sw == w {
                dst.copy_from_slice(src);
            } else {
                for (x, p) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let off = x * sw / w * 4;
                    p.copy_from_slice(&src[off..off + 4]);
                }
            }
        }
        unsafe {
            self.context.Unmap(staging, 0);
            if let Some(rtv) = &self.rtv {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            self.context.CopySubresourceRegion(
                &back,
                0,
                vp.x as u32,
                vp.y as u32,
                0,
                staging,
                0,
                None,
            );
        }
        Ok(())
    }
}

impl Drop for D3D11Renderer {
    fn drop(&mut self) {
        let _ = self.retire(true);
        if !self.waitable.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.waitable);
            }
        }
    }
}
