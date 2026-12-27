//! Explicit snapshot and benchmark probes. No readback runs on the normal DXGI path.
use super::decoder::{ColorSpace, GpuSurface, nv12_to_bgra};
use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Com::{
    STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET, StructuredStorage::CreateStreamOnHGlobal,
};

pub(super) enum Source {
    Decoder(GpuSurface),
    Uploaded(ID3D11Texture2D),
    Bgra,
}

pub(super) struct Snapshot {
    pub source: Source,
    pub width: u32,
    pub height: u32,
    pub color: ColorSpace,
}

impl Snapshot {
    pub fn png(&self, context: &ID3D11DeviceContext, scratch: &[u8]) -> Result<Vec<u8>> {
        let (width, height) = (self.width, self.height);
        // The source survives flip-discard and window resizes. Save native pixels,
        // never the scaled desktop, title bar or the margins around the picture.
        let nv12 = match &self.source {
            Source::Decoder(gpu) => read_surface(context, gpu, width, height)?,
            Source::Uploaded(texture) => read_pixels(context, texture, 0, 0, 0, width, height)?,
            Source::Bgra => return encode_png(width, height, scratch),
        };
        let mut pixels = Vec::new();
        nv12_to_bgra(&nv12, width, height, width, self.color, &mut pixels);
        encode_png(width, height, &pixels)
    }
}

pub(super) fn read_surface(
    context: &ID3D11DeviceContext,
    gpu: &GpuSurface,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    read_pixels(
        context,
        &gpu.texture,
        gpu.subresource,
        gpu.left,
        gpu.top,
        width,
        height,
    )
}

pub(super) fn read_pixels(
    context: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    index: u32,
    left: u32,
    top: u32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        tex.GetDesc(&mut desc);
    }
    ensure!(
        desc.MipLevels == 1
            && index < desc.ArraySize
            && left.saturating_add(width) <= desc.Width
            && top.saturating_add(height) <= desc.Height
            && matches!(desc.Format, DXGI_FORMAT_NV12 | DXGI_FORMAT_B8G8R8A8_UNORM),
        "invalid readback rectangle, slice or format"
    );
    let staging_desc = D3D11_TEXTURE2D_DESC {
        ArraySize: 1,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
        ..desc
    };
    let mut staging = None;
    unsafe {
        tex.GetDevice()?
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
    }
    let staging = staging.context("create readback texture")?;
    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.CopySubresourceRegion(&staging, 0, 0, 0, 0, tex, index, None);
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
    }
    let nv12 = desc.Format == DXGI_FORMAT_NV12;
    let pitch = map.RowPitch as usize;
    let coded = desc.Height as usize;
    let rows = height as usize;
    let step = if nv12 { 1 } else { 4 };
    let bytes = width as usize * step;
    let uv = if nv12 { rows / 2 } else { 0 };
    let x = left as usize * step;
    let y = top as usize;
    let mut pixels = Vec::with_capacity(bytes * (rows + uv));
    // UV starts after all coded Y rows, including decoder padding (1088 etc.).
    for row in (y..y + rows).chain(coded + y / 2..coded + y / 2 + uv) {
        let data = unsafe {
            std::slice::from_raw_parts(map.pData.cast::<u8>().add(row * pitch + x), bytes)
        };
        pixels.extend_from_slice(data);
    }
    unsafe {
        context.Unmap(&staging, 0);
    }
    Ok(pixels)
}

fn encode_png(width: u32, height: u32, bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() == width as usize * height as usize * 4,
        "invalid BGRA snapshot"
    );
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut props = None;
        encoder.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.context("no PNG frame")?;
        frame.Initialize(props.as_ref())?;
        frame.SetSize(width, height)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        ensure!(
            format == GUID_WICPixelFormat32bppBGRA,
            "PNG encoder rejected BGRA"
        );
        frame.WritePixels(height, width * 4, bytes)?;
        frame.Commit()?;
        encoder.Commit()?;
        drop(frame);
        drop(encoder);
        let mut st = STATSTG::default();
        stream.Stat(&mut st, STATFLAG_NONAME)?;
        let size = u32::try_from(st.cbSize)?;
        ensure!(
            (33..=512 << 20).contains(&size),
            "invalid encoded image length"
        );
        let mut out = vec![0u8; size as usize];
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut got = 0;
        stream
            .Read(out.as_mut_ptr().cast(), size, Some(&mut got))
            .ok()?;
        ensure!(
            got == size && out.starts_with(b"\x89PNG\r\n\x1a\n"),
            "short PNG read"
        );
        Ok(out)
    }
}
