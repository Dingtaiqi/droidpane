//! Direct3D 11 flip-model hardware renderer with a single-pass GPU NV12 -> BGRA
//! VideoProcessor path and automatic BGRA fallback for adapters without video support.
use super::decoder::{ColorSpace, DecodedFrame, PixelFormat, nv12_to_bgra};
use super::layout::Viewport;
use anyhow::{Context, Result};
use std::mem::ManuallyDrop;
use std::time::Instant;
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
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
    staging_nv12: ID3D11Texture2D,
    gpu_nv12: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output_view: Option<ID3D11VideoProcessorOutputView>,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    last_color_space: Option<ColorSpace>,
}

struct BgraPath {
    staging_bgra: ID3D11Texture2D,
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
}

impl D3D11Renderer {
    pub fn new(hwnd: HWND, client_w: u32, client_h: u32, vsync: bool) -> Result<Self> {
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
        let waitable = if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
            unsafe {
                let _ = sc2.SetMaximumFrameLatency(1);
                sc2.GetFrameLatencyWaitableObject()
            }
        } else {
            HANDLE::default()
        };

        let mut renderer = Self {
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

    pub fn label(&self) -> &'static str {
        if self.video.is_some() {
            "d3d11-vp"
        } else {
            self.driver_label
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
        if let Some(vp) = self.video.as_mut() {
            vp.output_view = None;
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

    pub fn present_frame(&mut self, frame: &DecodedFrame) -> Result<u64> {
        let t0 = Instant::now();
        if !self.waitable.is_invalid() && !self.waitable.0.is_null() {
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(
                    self.waitable.0 as _,
                    100,
                );
            }
        }
        self.last_viewport = Viewport::fit(self.client_w, self.client_h, frame.width, frame.height);

        let used_vp = if frame.format == PixelFormat::Nv12
            && frame.width.is_multiple_of(2)
            && frame.height.is_multiple_of(2)
        {
            match self.try_render_nv12_vp(frame) {
                Ok(true) => true,
                Ok(false) => false,
                Err(_) => {
                    self.video = None;
                    false
                }
            }
        } else {
            false
        };

        if !used_vp {
            self.render_bgra_fallback(frame)?;
        }

        let present_flags = if !self.vsync && self.allow_tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            DXGI_PRESENT(0)
        };
        let sync = u32::from(self.vsync);
        unsafe {
            self.swapchain.Present(sync, present_flags).ok()?;
        }
        Ok(t0.elapsed().as_micros() as u64)
    }

    fn try_render_nv12_vp(&mut self, frame: &DecodedFrame) -> Result<bool> {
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
            self.video = self.create_video_path(frame.width, frame.height).ok();
        }
        let Some(vp) = self.video.as_mut() else {
            return Ok(false);
        };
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

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&vp.staging_nv12, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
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
                .copy_from_slice(&frame.data[row * src_stride..row * src_stride + w]);
        }
        let src_uv = &frame.data[src_stride * h..];
        let dst_uv = &mut dst_slice[dst_pitch * h..];
        for row in 0..uv_h {
            dst_uv[row * dst_pitch..row * dst_pitch + w]
                .copy_from_slice(&src_uv[row * src_stride..row * src_stride + w]);
        }
        unsafe {
            self.context.Unmap(&vp.staging_nv12, 0);
            self.context.CopyResource(&vp.gpu_nv12, &vp.staging_nv12);
        }

        if let Some(rtv) = &self.rtv {
            unsafe {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: frame.width as i32,
            bottom: frame.height as i32,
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
            pInputSurface: ManuallyDrop::new(Some(vp.input_view.clone())),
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
        Ok(true)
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
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_nv12))?;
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
            self.device
                .CreateTexture2D(&gpu_desc, None, Some(&mut gpu_nv12))?;
        }
        let gpu_nv12 = gpu_nv12.context("gpu NV12 failed")?;

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            video_device.CreateVideoProcessorInputView(
                &gpu_nv12,
                &enumerator,
                &in_desc,
                Some(&mut input_view),
            )?;
        }
        let input_view = input_view.context("VPIV failed")?;

        Ok(VideoPath {
            video_device,
            video_context,
            enumerator,
            processor,
            staging_nv12,
            gpu_nv12,
            input_view,
            output_view: None,
            src_w: width,
            src_h: height,
            dst_w: self.client_w,
            dst_h: self.client_h,
            last_color_space: None,
        })
    }

    fn render_bgra_fallback(&mut self, frame: &DecodedFrame) -> Result<()> {
        let need_rebuild = match &self.bgra {
            Some(b) => b.src_w != frame.width || b.src_h != frame.height,
            None => true,
        };
        if need_rebuild {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: frame.width,
                Height: frame.height,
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
            self.bgra = Some(BgraPath {
                staging_bgra: tex.context("staging BGRA failed")?,
                scratch: Vec::new(),
                src_w: frame.width,
                src_h: frame.height,
            });
        }
        let bp = self.bgra.as_mut().unwrap();
        let src_bytes = match frame.format {
            PixelFormat::Bgra => &frame.data,
            PixelFormat::Nv12 => {
                nv12_to_bgra(
                    &frame.data,
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.color_space,
                    &mut bp.scratch,
                );
                &bp.scratch
            }
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&bp.staging_bgra, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
        }
        let w = frame.width as usize;
        let h = frame.height as usize;
        let pitch = mapped.RowPitch as usize;
        let dst = unsafe { std::slice::from_raw_parts_mut(mapped.pData.cast::<u8>(), pitch * h) };
        for row in 0..h {
            dst[row * pitch..row * pitch + w * 4]
                .copy_from_slice(&src_bytes[row * w * 4..(row + 1) * w * 4]);
        }
        unsafe {
            self.context.Unmap(&bp.staging_bgra, 0);
        }
        if let Some(rtv) = &self.rtv {
            unsafe {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }
        let back: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
        let copy_w = frame.width.min(self.client_w);
        let copy_h = frame.height.min(self.client_h);
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(
                &back,
                0,
                0,
                0,
                0,
                &bp.staging_bgra,
                0,
                Some(&src_box),
            );
        }
        Ok(())
    }
}
