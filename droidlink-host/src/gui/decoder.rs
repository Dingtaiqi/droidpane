//! Low-latency H.264 / HEVC video decoders for Windows:
//! 1. Native Windows Media Foundation MFT (hardware preferred, zero external deps).
//! 2. Low-latency FFmpeg subprocess pipe (fallback + full HEVC/AV compatibility).
use super::color::{Aperture, crop_nv12, validate_size};
pub use super::color::{ColorSpace, nv12_to_bgra};
use anyhow::{Context, Result, bail, ensure};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CLSID_MSH265DecoderMFT, IMF2DBuffer, IMFActivate, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_GEOMETRIC_APERTURE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_VERSION, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFNominalRange_0_255, MFNominalRange_16_235, MFSTARTUP_FULL, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::{AgileReference, GUID, Interface};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn from_u32(v: u32) -> Self {
        if v == 1 { Self::Hevc } else { Self::H264 }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderChoice {
    Auto,
    Mf,
    Ffmpeg,
}

impl DecoderChoice {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "mf" => Ok(Self::Mf),
            "ffmpeg" => Ok(Self::Ffmpeg),
            other => bail!("invalid decoder {other}; expected auto, mf or ffmpeg"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Nv12,
    #[allow(dead_code)]
    Bgra,
}

/// One immediate context is shared by MFT and the UI. The renderer enables
/// ID3D11Multithread protection before making the device available here.
#[derive(Clone)]
pub struct DecoderDevice {
    pub device: ID3D11Device,
    manager: AgileReference<IMFDXGIDeviceManager>,
    disabled: Arc<AtomicBool>,
}
impl DecoderDevice {
    /// Initialize once for the full device lifetime. ResetDevice invalidates
    /// other MFT handles, so attaching a decoder must never call it again.
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let mut token = 0;
        let mut manager = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        }
        let manager = manager.context("no DXGI device manager")?;
        unsafe {
            manager.ResetDevice(device, token)?;
        }
        Ok(Self {
            device: device.clone(),
            manager: AgileReference::new(&manager)?,
            disabled: Arc::default(),
        })
    }

    /// Retain the same manager, but let one decoder negotiate a software
    /// fallback independently of every other display.
    pub fn for_window(&self) -> Self {
        Self {
            disabled: Arc::default(),
            ..self.clone()
        }
    }
    pub fn available(&self) -> bool {
        !self.disabled.load(Ordering::Acquire)
    }
    pub fn disable(&self, reason: &anyhow::Error) {
        if !self.disabled.swap(true, Ordering::AcqRel) {
            eprintln!("dxgi-zero-copy disabled, using cpu-upload: {reason:#}");
        }
    }
}

/// The texture object alone does not pin a particular decoder array slice.
/// The MFT thread retains the IMFSample while this lease is live. Only the
/// D3D11 texture and a Send + Sync token travel through the frame mailbox.
#[derive(Clone)]
pub struct GpuSurface {
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
    pub left: u32,
    pub top: u32,
    pub full_extent: bool,
    _lease: Arc<()>,
}

pub struct DecodedFrame {
    pub gpu: Option<GpuSurface>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
    #[allow(dead_code)]
    pub pts_us: u64,
    pub decode_us: u64,
    pub color_space: ColorSpace,
}

pub trait VideoDecoder {
    fn name(&self) -> &'static str;
    fn push_access_unit(&mut self, data: &[u8], pts_us: u64) -> Result<Vec<DecodedFrame>>;
    fn flush(&mut self) -> Result<Vec<DecodedFrame>> {
        Ok(Vec::new())
    }
}

pub fn create_decoder(
    choice: DecoderChoice,
    codec: Codec,
    width: u32,
    height: u32,
    device: Option<DecoderDevice>,
) -> Result<Box<dyn VideoDecoder>> {
    validate_size(width, height)?;
    if choice == DecoderChoice::Ffmpeg {
        return Ok(Box::new(FfmpegDecoder::new(codec, width, height)?));
    }
    if let Some(device) = device.filter(DecoderDevice::available) {
        match MfDecoder::new(codec, width, height, Some(device.clone())) {
            Ok(mf) => return Ok(Box::new(mf)),
            Err(e) => device.disable(&e),
        }
    }
    match MfDecoder::new(codec, width, height, None) {
        Ok(mf) => Ok(Box::new(mf)),
        Err(e) if choice == DecoderChoice::Auto => {
            eprintln!("MF decoder unavailable ({e:#}), falling back to ffmpeg");
            Ok(Box::new(FfmpegDecoder::new(codec, width, height)?))
        }
        Err(e) => Err(e),
    }
}

/// Generate a smooth animated NV12 test frame for `--demo` without external files.
pub fn generate_demo_nv12(width: u32, height: u32, frame_idx: u64, buf: &mut Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    buf.resize(w * h * 3 / 2, 128);
    let (y_plane, uv_plane) = buf.split_at_mut(w * h);
    let t = (frame_idx * 4) as usize;
    let bar_x = (frame_idx as usize * 7) % w.max(1);
    for row in 0..h {
        let base_y = (28 + ((row + t) % 200)) as u8;
        let line = &mut y_plane[row * w..(row + 1) * w];
        for (col, px) in line.iter_mut().enumerate() {
            let in_bar = col >= bar_x && col < bar_x + 28;
            let in_grid = (row % 64 < 2) || (col % 64 < 2);
            *px = if in_bar {
                235
            } else if in_grid {
                180
            } else {
                base_y.wrapping_add(((col / 16) % 32) as u8)
            };
        }
    }
    let uv_h = h / 2;
    let half_w = w / 2;
    for row in 0..uv_h {
        let line = &mut uv_plane[row * w..(row + 1) * w];
        let u_val = (64 + ((row + frame_idx as usize * 2) % 128)) as u8;
        for col in 0..half_w {
            let v_val = (64 + ((col + frame_idx as usize * 3) % 128)) as u8;
            line[col * 2] = u_val;
            line[col * 2 + 1] = v_val;
        }
    }
}

pub struct ComMfGuard {
    com_init: bool,
    mf_init: bool,
}

impl ComMfGuard {
    pub fn new() -> Result<Self> {
        let com_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let mut guard = Self {
            com_init,
            mf_init: false,
        };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup failed")?;
        guard.mf_init = true;
        Ok(guard)
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        if self.mf_init {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.com_init {
            unsafe { CoUninitialize() };
        }
    }
}

fn aperture(media: &IMFMediaType, w: u32, h: u32, expected: (u32, u32)) -> Aperture {
    for key in [MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE] {
        let mut bytes = [0u8; size_of::<MFVideoArea>()];
        let mut len = 0;
        if unsafe { media.GetBlob(&key, &mut bytes, Some(&mut len)) }.is_err()
            || len as usize != bytes.len()
        {
            continue;
        }
        // MFVideoArea is a repr(C) structure of integer fields.
        let area = unsafe { bytes.as_ptr().cast::<MFVideoArea>().read_unaligned() };
        let (left, top) = (area.OffsetX.value as u32, area.OffsetY.value as u32);
        let (width, height) = (area.Area.cx as u32, area.Area.cy as u32);
        if left.saturating_add(width) <= w
            && top.saturating_add(height) <= h
            && left.is_multiple_of(2)
            && top.is_multiple_of(2)
            && validate_size(width, height).is_ok()
        {
            return Aperture {
                left,
                top,
                width,
                height,
            };
        }
    }
    let (ew, eh) = expected;
    let (width, height) = if w >= ew && h >= eh && w - ew < 32 && h - eh < 32 {
        expected
    } else {
        (w, h)
    };
    Aperture {
        left: 0,
        top: 0,
        width,
        height,
    }
}

fn attach_manager(mft: &IMFTransform, device: &DecoderDevice) -> Result<IMFDXGIDeviceManager> {
    unsafe {
        let attrs = mft.GetAttributes()?;
        ensure!(
            attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
            "MFT does not advertise MF_SA_D3D11_AWARE"
        );
        let manager = device.manager.resolve()?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .context("MFT_MESSAGE_SET_D3D_MANAGER rejected")?;
        Ok(manager)
    }
}

/// This type is intentionally !Send. Create and drive the MFT in one apartment.
/// Release pinned output samples, transform and manager before MFShutdown.
struct MfDecoder {
    pinned: Vec<(Weak<()>, IMFSample)>,
    // Some drivers defer checking the codec profile until the first SPS.
    // Keep compressed sample references only until the first successful output.
    startup: Option<(Vec<IMFSample>, usize)>,
    mft: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    device: Option<DecoderDevice>,
    requested: (u32, u32),
    visible: Aperture,
    width: u32,
    height: u32,
    stride: u32,
    provides_samples: bool,
    out_buf_size: u32,
    codec: Codec,
    color_space: ColorSpace,
    _guard: ComMfGuard,
}

impl MfDecoder {
    fn new(codec: Codec, width: u32, height: u32, device: Option<DecoderDevice>) -> Result<Self> {
        let guard = ComMfGuard::new()?;
        let subtype = match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        };
        let mft = activate_decoder(codec, subtype)?;
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let manager = device
            .as_ref()
            .map(|d| attach_manager(&mft, d))
            .transpose()?;
        let in_type = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(60, 1))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // Mirror the MediaCodec request before negotiating decoder output.
            in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mft.SetInputType(0, &in_type, 0)
                .context("MFT SetInputType failed")?;
        }

        let mut dec = Self {
            _guard: guard,
            pinned: Vec::new(),
            startup: device.as_ref().map(|_| (Vec::new(), 0)),
            _manager: manager,
            device,
            requested: (width, height),
            visible: Aperture {
                left: 0,
                top: 0,
                width,
                height,
            },
            mft,
            width,
            height,
            stride: width,
            provides_samples: false,
            out_buf_size: width * height * 3 / 2,
            codec,
            color_space: ColorSpace::default(),
        };
        dec.configure_nv12_output()?;
        unsafe {
            let _ = dec
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        Ok(dec)
    }

    fn configure_nv12_output(&mut self) -> Result<()> {
        let mut selected = None;
        for idx in 0..32u32 {
            let Ok(mt) = (unsafe { self.mft.GetOutputAvailableType(0, idx) }) else {
                break;
            };
            if let Ok(sub) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }
                && sub == MFVideoFormat_NV12
            {
                selected = Some(mt);
                break;
            }
        }
        let mt = match selected {
            Some(m) => m,
            None => {
                let m = unsafe { MFCreateMediaType()? };
                unsafe {
                    m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    m.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                }
                m
            }
        };
        unsafe {
            self.mft
                .SetOutputType(0, &mt, 0)
                .context("MFT SetOutputType NV12 failed")?;
        }
        let current = unsafe { self.mft.GetOutputCurrentType(0)? };
        if let Ok(packed) = unsafe { current.GetUINT64(&MF_MT_FRAME_SIZE) } {
            let (w, h) = unpack_u32_pair(packed);
            if w > 0 && h > 0 {
                validate_size(w, h)?;
                self.width = w;
                self.height = h;
            }
        }
        self.visible = aperture(&current, self.width, self.height, self.requested);
        self.stride = unsafe { current.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .ok()
            .map(|s| (s as i32).unsigned_abs())
            .filter(|&s| s >= self.width)
            .unwrap_or(self.width);
        let bt709 = match unsafe { current.GetUINT32(&MF_MT_YUV_MATRIX) }.ok() {
            Some(v) if v == MFVideoTransferMatrix_BT601.0 as u32 => Some(false),
            Some(v) if v == MFVideoTransferMatrix_BT709.0 as u32 => Some(true),
            _ => None,
        };
        let full_range = match unsafe { current.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) }.ok() {
            Some(v) if v == MFNominalRange_0_255.0 as u32 => Some(true),
            Some(v) if v == MFNominalRange_16_235.0 as u32 => Some(false),
            _ => None,
        };
        self.color_space = ColorSpace::negotiated(bt709, full_range);
        eprintln!(
            "mf_color coded={}x{} matrix={bt709:?} full_range={full_range:?} effective_bt709={} effective_full={}",
            self.width, self.height, self.color_space.bt709, self.color_space.full_range
        );
        let info = unsafe { self.mft.GetOutputStreamInfo(0)? };
        self.provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0
            || (self.device.is_some()
                && info.dwFlags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32 != 0);
        let min_nv12 = self
            .stride
            .checked_mul(self.height + self.height / 2)
            .context("invalid NV12 stride")?;
        self.out_buf_size = info.cbSize.max(min_nv12);
        Ok(())
    }

    fn surface(&mut self, sample: &IMFSample, device: &DecoderDevice) -> Result<GpuSurface> {
        // Never call ConvertToContiguousBuffer/Lock before querying the DXGI buffer.
        let buffer = unsafe { sample.GetBufferByIndex(0)? };
        let dxgi: IMFDXGIBuffer = buffer
            .cast()
            .context("MFT returned a system-memory sample")?;
        let mut raw = std::ptr::null_mut();
        unsafe {
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
        }
        ensure!(!raw.is_null(), "null decoder texture");
        // GetResource hands the caller one reference.
        let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
        let subresource = unsafe { dxgi.GetSubresourceIndex()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        let view = self.visible;
        ensure!(
            unsafe { texture.GetDevice()? } == device.device,
            "decoder returned a different D3D11 device"
        );
        ensure!(
            desc.Format == DXGI_FORMAT_NV12
                && desc.MipLevels == 1
                && subresource < desc.ArraySize
                && desc.Width >= view.left + view.width
                && desc.Height >= view.top + view.height,
            "unsupported decoder surface {desc:?}, subresource {subresource}"
        );
        let lease = Arc::new(());
        self.pinned.push((Arc::downgrade(&lease), sample.clone()));
        Ok(GpuSurface {
            texture,
            subresource,
            left: view.left,
            top: view.top,
            full_extent: view.full_extent(self.requested),
            _lease: lease,
        })
    }

    fn frame(&mut self, sample: &IMFSample, start: Instant) -> Result<DecodedFrame> {
        let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(0).max(0) as u64;
        let mut gpu = None;
        if let Some(d) = self.device.clone().filter(DecoderDevice::available) {
            match self.surface(sample, &d) {
                Ok(surface) => gpu = Some(surface),
                Err(e) => d.disable(&e),
            }
        }
        let data = if gpu.is_some() {
            Vec::new()
        } else {
            let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
            copy_nv12_from_buffer(&buffer, self.width, self.height, self.stride, self.visible)?
        };
        Ok(DecodedFrame {
            width: self.visible.width,
            height: self.visible.height,
            stride: self.visible.width,
            format: PixelFormat::Nv12,
            gpu,
            data,
            pts_us: pts_100ns / 10,
            decode_us: start.elapsed().as_micros() as u64,
            color_space: self.color_space,
        })
    }

    fn submit(&mut self, sample: &IMFSample, start: Instant) -> Result<Vec<DecodedFrame>> {
        let mut out = Vec::new();
        let mut submitted = false;
        for _ in 0..4 {
            match unsafe { self.mft.ProcessInput(0, sample, 0) } {
                Ok(()) => {
                    submitted = true;
                    break;
                }
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.drain_outputs(start, &mut out)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(submitted, "MFT rejected input buffer");
        self.drain_outputs(start, &mut out)?;
        Ok(out)
    }

    fn drain_outputs(&mut self, start: Instant, out: &mut Vec<DecodedFrame>) -> Result<()> {
        let mut changes = 0;
        loop {
            self.pinned.retain(|(lease, _)| lease.strong_count() != 0);
            let sample = if self.provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample()? };
                let b = unsafe { MFCreateMemoryBuffer(self.out_buf_size)? };
                unsafe { s.AddBuffer(&b)? };
                Some(s)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.mft.ProcessOutput(0, &mut buffers, &mut status) };
            let returned_sample = unsafe { std::mem::ManuallyDrop::take(&mut buffers[0].pSample) };
            unsafe {
                let _ = std::mem::ManuallyDrop::take(&mut buffers[0].pEvents);
            }
            match res {
                Ok(()) => {
                    if buffers[0].dwStatus & MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
                        == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32
                    {
                        break;
                    }
                    let Some(s) = returned_sample else {
                        break;
                    };
                    out.push(self.frame(&s, start)?);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    changes += 1;
                    ensure!(changes <= 8, "MFT repeated stream changes without output");
                    self.configure_nv12_output()?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

impl VideoDecoder for MfDecoder {
    fn name(&self) -> &'static str {
        match self.codec {
            Codec::H264 => "mf-h264",
            Codec::Hevc => "mf-hevc",
        }
    }

    fn push_access_unit(&mut self, data: &[u8], pts_us: u64) -> Result<Vec<DecodedFrame>> {
        let start = Instant::now();
        self.pinned.retain(|(lease, _)| lease.strong_count() != 0);
        let buf = unsafe { MFCreateMemoryBuffer(u32::try_from(data.len())?)? };
        unsafe {
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(data.len() as u32)?;
        }
        let sample = unsafe { MFCreateSample()? };
        unsafe {
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(i64::try_from(pts_us).unwrap_or(i64::MAX).saturating_mul(10))?;
            sample.SetSampleDuration(166_667)?;
        }
        if let Some((samples, bytes)) = &mut self.startup {
            *bytes += data.len();
            if samples.len() < 32 && *bytes <= droidlink_proto::gop::CAPACITY {
                samples.push(sample.clone());
            } else {
                self.startup = None;
            }
        }
        match self.submit(&sample, start) {
            Ok(frames) => {
                if !frames.is_empty() {
                    self.startup = None;
                }
                Ok(frames)
            }
            Err(error) => {
                let Some(device) = &self.device else {
                    return Err(error);
                };
                let Some((samples, _)) = self.startup.take() else {
                    return Err(error);
                };
                device.disable(&error);
                let (w, h) = self.requested;
                let mut cpu =
                    Self::new(self.codec, w, h, None).context("reopen MFT without DXGI")?;
                let mut recovered = Vec::new();
                for input in samples {
                    recovered.extend(
                        cpu.submit(&input, start)
                            .context("replay compressed startup input")?,
                    );
                }
                *self = cpu;
                Ok(recovered)
            }
        }
    }

    fn flush(&mut self) -> Result<Vec<DecodedFrame>> {
        let start = Instant::now();
        let mut out = Vec::new();
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drain_outputs(start, &mut out)?;
        Ok(out)
    }
}

fn activate_decoder(codec: Codec, subtype: GUID) -> Result<IMFTransform> {
    // Prefer synchronous Microsoft decoders. They support D3D11 acceleration
    // through a device manager. Asynchronous MFTs require a separate event loop.
    let clsid = match codec {
        Codec::H264 => CLSID_MSH264DecoderMFT,
        Codec::Hevc => CLSID_MSH265DecoderMFT,
    };
    if let Ok(mft) =
        unsafe { CoCreateInstance::<_, IMFTransform>(&clsid, None, CLSCTX_INPROC_SERVER) }
    {
        return Ok(mft);
    }
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let enum_res = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut activates,
            &mut count,
        )
    };
    if enum_res.is_ok() && !activates.is_null() {
        // Each IMFActivate in the CoTaskMem array owns a COM reference.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
        let mut result = None;
        for slot in slice {
            if let Some(act) = slot.take()
                && result.is_none()
                && let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() }
            {
                let asynchronous = unsafe {
                    mft.GetAttributes()
                        .and_then(|attrs| attrs.GetUINT32(&MF_TRANSFORM_ASYNC))
                }
                .unwrap_or(0);
                if asynchronous == 0 {
                    result = Some(mft);
                }
            }
        }
        unsafe { CoTaskMemFree(Some(activates.cast())) };
        if let Some(mft) = result {
            return Ok(mft);
        }
    }
    bail!(
        "no synchronous Media Foundation decoder available for {}",
        codec.as_str()
    )
}

fn copy_nv12_from_buffer(
    buf: &IMFMediaBuffer,
    width: u32,
    height: u32,
    stride: u32,
    visible: Aperture,
) -> Result<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    let rows = h + h / 2;
    if let Ok(b) = buf.cast::<IMF2DBuffer>() {
        // ContiguousCopyTo removes physical stride and hardware padding.
        let len = unsafe { b.GetContiguousLength()? } as usize;
        if len >= w * rows {
            let mut bytes = vec![0u8; len];
            unsafe {
                b.ContiguousCopyTo(&mut bytes)?;
            }
            if visible.left == 0
                && visible.top == 0
                && (visible.width, visible.height) == (width, height)
            {
                bytes.truncate(w * rows);
                return Ok(bytes);
            }
            return crop_nv12(&bytes, w, h, visible);
        }
    }
    let mut ptr = std::ptr::null_mut();
    let mut len = 0;
    unsafe {
        buf.Lock(&mut ptr, None, Some(&mut len))?;
    }
    let result = if ptr.is_null() || len == 0 {
        Err(anyhow::anyhow!("empty MF sample"))
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        let pitch = if bytes.len() >= stride as usize * rows {
            stride as usize
        } else {
            w
        };
        crop_nv12(bytes, pitch, h, visible)
    };
    unsafe {
        buf.Unlock()?;
    }
    result
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn unpack_u32_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

/// Low-latency FFmpeg subprocess pipe decoder (works for H.264 and HEVC).
pub struct FfmpegDecoder {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Result<DecodedFrame>>,
    reader: Option<JoinHandle<()>>,
    codec: Codec,
}

impl FfmpegDecoder {
    pub fn new(codec: Codec, width: u32, height: u32) -> Result<Self> {
        let frame_bytes = (width as usize) * (height as usize) * 3 / 2;
        let mut child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-flags",
                "low_delay",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-f",
                codec.as_str(),
                "-i",
                "pipe:0",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "nv12",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("failed to spawn ffmpeg (install ffmpeg or use --decoder mf)")?;

        let stdin = child.stdin.take().context("missing ffmpeg stdin")?;
        let mut stdout = child.stdout.take().context("missing ffmpeg stdout")?;
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            use std::io::Read;
            let mut seq = 0u64;
            loop {
                let mut buf = vec![0u8; frame_bytes];
                let t0 = Instant::now();
                match stdout.read_exact(&mut buf) {
                    Ok(()) => {
                        let frame = DecodedFrame {
                            gpu: None,
                            width,
                            height,
                            stride: width,
                            format: PixelFormat::Nv12,
                            data: buf,
                            pts_us: seq * 16_667,
                            decode_us: t0.elapsed().as_micros() as u64,
                            color_space: ColorSpace::default(),
                        };
                        seq += 1;
                        if tx.send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => {
                        let _ = tx.send(Err(e.into()));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            rx,
            reader: Some(reader),
            codec,
        })
    }
}

impl VideoDecoder for FfmpegDecoder {
    fn name(&self) -> &'static str {
        match self.codec {
            Codec::H264 => "ffmpeg-h264",
            Codec::Hevc => "ffmpeg-hevc",
        }
    }

    fn push_access_unit(&mut self, data: &[u8], _pts_us: u64) -> Result<Vec<DecodedFrame>> {
        let start = Instant::now();
        if let Some(stdin) = self.stdin.as_mut() {
            stdin.write_all(data).context("ffmpeg stdin write failed")?;
            stdin.flush()?;
        }
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            let mut frame = item?;
            frame.decode_us = start.elapsed().as_micros() as u64;
            out.push(frame);
        }
        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<DecodedFrame>> {
        drop(self.stdin.take());
        let mut out = Vec::new();
        while let Ok(item) = self.rx.recv() {
            out.push(item?);
        }
        Ok(out)
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(j) = self.reader.take() {
            let _ = j.join();
        }
    }
}
