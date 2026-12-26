//! Low-latency H.264 / HEVC video decoders for Windows:
//! 1. Native Windows Media Foundation MFT (hardware preferred, zero external deps).
//! 2. Low-latency FFmpeg subprocess pipe (fallback + full HEVC/AV compatibility).
use anyhow::{Context, Result, bail, ensure};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFMediaBuffer, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_VERSION, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFNominalRange_0_255,
    MFNominalRange_16_235, MFSTARTUP_FULL, MFShutdown, MFStartup, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::{GUID, Interface};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CLSID_MS_H264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
const MF_CATEGORY_VIDEO_DECODER: GUID = GUID::from_u128(0xd6c02d4b_6833_45b4_971a_05a4b04bab91);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorSpace {
    pub bt709: bool,
    pub full_range: bool,
}

impl Default for ColorSpace {
    fn default() -> Self {
        Self {
            bt709: true,
            full_range: false,
        }
    }
}

impl ColorSpace {
    pub fn for_size(width: u32, height: u32) -> Self {
        Self {
            bt709: width >= 1280 || height >= 720,
            full_range: false,
        }
    }
}

pub struct DecodedFrame {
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

pub trait VideoDecoder: Send {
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
) -> Result<Box<dyn VideoDecoder>> {
    match choice {
        DecoderChoice::Mf => Ok(Box::new(MfDecoder::new(codec, width, height)?)),
        DecoderChoice::Ffmpeg => Ok(Box::new(FfmpegDecoder::new(codec, width, height)?)),
        DecoderChoice::Auto => match MfDecoder::new(codec, width, height) {
            Ok(mf) => Ok(Box::new(mf)),
            Err(e) => {
                eprintln!("MF decoder unavailable ({e:#}), falling back to ffmpeg");
                Ok(Box::new(FfmpegDecoder::new(codec, width, height)?))
            }
        },
    }
}

/// Convert tightly packed NV12 (`w*h` Y + `w*h/2` UV) to BGRA32 using the frame color space.
pub fn nv12_to_bgra(
    nv12: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    cs: ColorSpace,
    out: &mut Vec<u8>,
) {
    let w = width as usize;
    let h = height as usize;
    let s = stride as usize;
    let y_plane = &nv12[..s * h];
    let uv_plane = &nv12[s * h..];
    out.resize(w * h * 4, 255);
    // Fixed-point (<< 8) coefficients for BT.709 / BT.601 in studio or full range.
    let (y_off, y_mul, rv, gu, gv, bu) = match (cs.bt709, cs.full_range) {
        (true, false) => (16, 298, 459, -55, -136, 541),
        (true, true) => (0, 256, 403, -48, -120, 475),
        (false, false) => (16, 298, 409, -100, -208, 516),
        (false, true) => (0, 256, 359, -88, -183, 454),
    };
    for row in 0..h {
        let y_row = &y_plane[row * s..row * s + w];
        let uv_row = &uv_plane[(row / 2) * s..];
        let dst = &mut out[row * w * 4..(row + 1) * w * 4];
        for (col, &y_byte) in y_row.iter().enumerate() {
            let y = (i32::from(y_byte) - y_off).max(0) * y_mul;
            let uv_idx = (col / 2) * 2;
            let u = i32::from(uv_row[uv_idx]) - 128;
            let v = i32::from(uv_row[uv_idx + 1]) - 128;
            let r = ((y + rv * v + 128) >> 8).clamp(0, 255) as u8;
            let g = ((y + gu * u + gv * v + 128) >> 8).clamp(0, 255) as u8;
            let b = ((y + bu * u + 128) >> 8).clamp(0, 255) as u8;
            let p = col * 4;
            dst[p] = b;
            dst[p + 1] = g;
            dst[p + 2] = r;
            dst[p + 3] = 255;
        }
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

struct ComMfGuard {
    com_init: bool,
    mf_init: bool,
}

impl ComMfGuard {
    fn new() -> Result<Self> {
        let com_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup failed")?;
        Ok(Self {
            com_init,
            mf_init: true,
        })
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

/// Native Windows Media Foundation MFT decoder (zero external binaries).
pub struct MfDecoder {
    _guard: ComMfGuard,
    mft: IMFTransform,
    width: u32,
    height: u32,
    stride: u32,
    provides_samples: bool,
    out_buf_size: u32,
    codec: Codec,
    color_space: ColorSpace,
}

// SAFETY: MfDecoder owns its COM apartment initialization/MFT exclusively on the
// single decoder thread that drives it.
unsafe impl Send for MfDecoder {}

impl MfDecoder {
    pub fn new(codec: Codec, width: u32, height: u32) -> Result<Self> {
        let guard = ComMfGuard::new()?;
        let subtype = match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        };
        let mft = activate_decoder(codec, subtype)?;
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }

        let in_type = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(60, 1))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &in_type, 0)
                .context("MFT SetInputType failed")?;
        }

        let mut dec = Self {
            _guard: guard,
            mft,
            width,
            height,
            stride: width,
            provides_samples: false,
            out_buf_size: width * height * 3 / 2,
            codec,
            color_space: ColorSpace::for_size(width, height),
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
                self.width = w;
                self.height = h;
            }
        }
        self.stride = unsafe { current.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .ok()
            .map(|s| (s as i32).unsigned_abs())
            .filter(|&s| s >= self.width)
            .unwrap_or(self.width);
        let bt709 = match unsafe { current.GetUINT32(&MF_MT_YUV_MATRIX) }.ok() {
            Some(v) if v == MFVideoTransferMatrix_BT601.0 as u32 => false,
            Some(v) if v == MFVideoTransferMatrix_BT709.0 as u32 => true,
            _ => self.width >= 1280 || self.height >= 720,
        };
        let full_range = match unsafe { current.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) }.ok() {
            Some(v) if v == MFNominalRange_0_255.0 as u32 => true,
            Some(v) if v == MFNominalRange_16_235.0 as u32 => false,
            _ => false,
        };
        self.color_space = ColorSpace { bt709, full_range };
        let info = unsafe { self.mft.GetOutputStreamInfo(0)? };
        self.provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let min_nv12 = self.stride * self.height * 3 / 2;
        self.out_buf_size = info.cbSize.max(min_nv12);
        Ok(())
    }

    fn drain_outputs(&mut self, start: Instant, out: &mut Vec<DecodedFrame>) -> Result<()> {
        loop {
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
                    if let Some(s) = returned_sample {
                        let pts_100ns = unsafe { s.GetSampleTime() }.unwrap_or(0).max(0) as u64;
                        let buf = unsafe { s.ConvertToContiguousBuffer()? };
                        let frame_data =
                            copy_nv12_from_buffer(&buf, self.width, self.height, self.stride)?;
                        out.push(DecodedFrame {
                            width: self.width,
                            height: self.height,
                            stride: self.width,
                            format: PixelFormat::Nv12,
                            data: frame_data,
                            pts_us: pts_100ns / 10,
                            decode_us: start.elapsed().as_micros() as u64,
                            color_space: self.color_space,
                        });
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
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
        let buf = unsafe { MFCreateMemoryBuffer(data.len() as u32)? };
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
            sample.SetSampleTime((pts_us * 10) as i64)?;
        }
        let mut out = Vec::new();
        let mut submitted = false;
        for _ in 0..4 {
            match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                Ok(()) => {
                    submitted = true;
                    break;
                }
                Err(e) if e.code().0 == 0xC00D_6D75u32 as i32 => {
                    self.drain_outputs(start, &mut out)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(submitted, "MFT rejected input buffer");
        self.drain_outputs(start, &mut out)?;
        Ok(out)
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
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let enum_res = unsafe {
        MFTEnumEx(
            MF_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut activates,
            &mut count,
        )
    };
    if enum_res.is_ok() && !activates.is_null() && count > 0 {
        let mut activated = None;
        let slice = unsafe { std::slice::from_raw_parts(activates, count as usize) };
        for act in slice.iter().flatten() {
            if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                activated = Some(mft);
                break;
            }
        }
        unsafe { CoTaskMemFree(Some(activates.cast())) };
        if let Some(mft) = activated {
            return Ok(mft);
        }
    }
    if codec == Codec::H264 {
        let mft: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MS_H264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)? };
        return Ok(mft);
    }
    bail!(
        "no Media Foundation decoder available for {}",
        codec.as_str()
    )
}

fn copy_nv12_from_buffer(
    buf: &IMFMediaBuffer,
    width: u32,
    height: u32,
    fallback_stride: u32,
) -> Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let uv_h = h / 2;
    let mut out = vec![0u8; w * h + w * uv_h];

    if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
        let mut scanline = std::ptr::null_mut();
        let mut pitch = 0i32;
        if unsafe { buf2d.Lock2D(&mut scanline, &mut pitch) }.is_ok() {
            let p = pitch.unsigned_abs() as usize;
            let src = unsafe { std::slice::from_raw_parts(scanline, p * (h + uv_h)) };
            copy_tight_nv12(src, w, h, p, &mut out);
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            return Ok(out);
        }
    }

    let mut ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len))? };
    let stride = (fallback_stride as usize).max(w);
    let need = stride * (h + uv_h);
    let avail = cur_len as usize;
    if avail >= need {
        let src = unsafe { std::slice::from_raw_parts(ptr, avail) };
        copy_tight_nv12(src, w, h, stride, &mut out);
    } else if avail >= w * (h + uv_h) {
        let src = unsafe { std::slice::from_raw_parts(ptr, avail) };
        copy_tight_nv12(src, w, h, w, &mut out);
    } else {
        unsafe {
            let _ = buf.Unlock();
        }
        bail!("MF NV12 buffer too small: {avail} < {}", w * (h + uv_h));
    }
    unsafe {
        let _ = buf.Unlock();
    }
    Ok(out)
}

fn copy_tight_nv12(src: &[u8], w: usize, h: usize, stride: usize, dst: &mut [u8]) {
    let uv_h = h / 2;
    if stride == w {
        let total = w * (h + uv_h);
        dst[..total].copy_from_slice(&src[..total]);
        return;
    }
    for row in 0..h {
        dst[row * w..(row + 1) * w].copy_from_slice(&src[row * stride..row * stride + w]);
    }
    let uv_src = &src[stride * h..];
    let uv_dst = &mut dst[w * h..];
    for row in 0..uv_h {
        uv_dst[row * w..(row + 1) * w].copy_from_slice(&uv_src[row * stride..row * stride + w]);
    }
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
                "-fflags",
                "nobuffer",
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
                            width,
                            height,
                            stride: width,
                            format: PixelFormat::Nv12,
                            data: buf,
                            pts_us: seq * 16_667,
                            decode_us: t0.elapsed().as_micros() as u64,
                            color_space: ColorSpace::for_size(width, height),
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
