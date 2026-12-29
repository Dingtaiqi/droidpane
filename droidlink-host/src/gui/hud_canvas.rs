// SPDX-License-Identifier: MIT OR Apache-2.0
//! A GDI canvas is local to one thread. Only a small owned BGRA buffer
//! crosses the channel, never an HDC, an MFT sample or the swap chain.
use super::{Placement, Reading};
use crate::recording::State;
use anyhow::{Result, ensure};
use std::ptr;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, POINT, RECT, SIZE},
        Graphics::Gdi::*,
        UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
    },
    core::w,
};

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | ((g as u32) << 8) | ((b as u32) << 16))
}
const BASE: COLORREF = rgb(16, 24, 39);
const HEADER: COLORREF = rgb(24, 39, 58);
const RULE: COLORREF = rgb(60, 76, 94);
const TEXT: COLORREF = rgb(243, 248, 253);
const HINT: COLORREF = rgb(181, 201, 219);
const GOOD: COLORREF = rgb(106, 245, 207);
const ALERT: COLORREF = rgb(255, 153, 144);

pub(super) struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    data: *mut u8,
    pub placement: Placement,
}
impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            let _ = DeleteDC(self.dc);
        }
    }
}
struct Font(HDC, HFONT, HGDIOBJ);
impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.0, self.2);
            let _ = DeleteObject(self.1.into());
        }
    }
}

impl Canvas {
    pub fn new(placement: Placement) -> Result<Self> {
        let dc = unsafe { CreateCompatibleDC(None) };
        ensure!(!dc.is_invalid(), "cannot create HUD DC");
        let mut result = Self {
            dc,
            bitmap: HBITMAP::default(),
            previous: HGDIOBJ::default(),
            data: ptr::null_mut(),
            placement,
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: placement.width,
                biHeight: -placement.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = ptr::null_mut();
        unsafe {
            result.bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            ensure!(!bits.is_null(), "missing HUD pixels");
            result.data = bits.cast();
            // BI_RGB does not define the high byte. Initialize the complete
            // allocation before GDI draws and Rust reads back all four bytes.
            ptr::write_bytes(result.data, 0, result.len());
            result.previous = SelectObject(dc, result.bitmap.into());
            ensure!(!result.previous.is_invalid(), "cannot select HUD bitmap");
            SetBkMode(dc, TRANSPARENT);
        }
        Ok(result)
    }

    fn font(&self, height: i32, weight: FONT_WEIGHT) -> Result<Font> {
        unsafe {
            let font = CreateFontW(
                -self.placement.px(height),
                0,
                0,
                0,
                weight.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                DEFAULT_PITCH.0.into(),
                w!("Segoe UI"),
            );
            ensure!(!font.is_invalid(), "cannot create HUD typeface");
            let old = SelectObject(self.dc, font.into());
            if old.is_invalid() {
                let _ = DeleteObject(font.into());
                anyhow::bail!("cannot select HUD typeface");
            }
            Ok(Font(self.dc, font, old))
        }
    }

    fn rect(&self, [x, y, w, h]: [i32; 4]) -> RECT {
        let p = self.placement;
        RECT {
            left: p.px(x),
            top: p.px(y),
            right: p.px(x + w),
            bottom: p.px(y + h),
        }
    }
    fn fill(&self, box_: [i32; 4], color: COLORREF) -> Result<()> {
        unsafe {
            SetDCBrushColor(self.dc, color);
            let brush = HBRUSH(GetStockObject(DC_BRUSH).0);
            ensure!(
                FillRect(self.dc, &self.rect(box_), brush) != 0,
                "HUD fill failed"
            );
        }
        Ok(())
    }
    fn text(
        &self,
        area: [i32; 4],
        label: &str,
        tint: COLORREF,
        align: DRAW_TEXT_FORMAT,
    ) -> Result<()> {
        let mut units: Vec<_> = label.encode_utf16().collect();
        unsafe {
            SetTextColor(self.dc, tint);
            ensure!(
                DrawTextW(
                    self.dc,
                    &mut units,
                    &mut self.rect(area),
                    align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX
                ) > 0,
                "cannot draw HUD text"
            );
        }
        Ok(())
    }
    fn len(&self) -> usize {
        self.placement.width as usize * self.placement.height as usize * 4
    }

    pub fn paint(&self, reading: Reading) -> Result<Vec<u8>> {
        use crate::gui::hud::{HEIGHT, WIDTH};
        let rows = reading.labels();
        self.fill([0, 0, WIDTH, HEIGHT], BASE)?;
        self.fill([0, 0, WIDTH, 33], HEADER)?;
        self.fill([0, 0, 3, 33], GOOD)?;
        self.fill([12, 101, 280, 1], RULE)?;
        {
            let _font = self.font(16, FW_SEMIBOLD)?;
            self.text([12, 0, 140, 33], &rows[0], GOOD, DT_LEFT)?;
            self.text([152, 0, 140, 33], &rows[1], TEXT, DT_RIGHT)?;
        }
        {
            let _font = self.font(12, FW_SEMIBOLD)?;
            self.text([12, 35, 100, 20], "Latency · ms", HINT, DT_LEFT)?;
            self.text([116, 35, 82, 20], "P50", HINT, DT_RIGHT)?;
            self.text([208, 35, 84, 20], "P99", HINT, DT_RIGHT)?;
        }
        {
            let _font = self.font(14, FW_NORMAL)?;
            for (row, label) in ["Decode", "Present"].iter().enumerate() {
                let y = 55 + row as i32 * 21;
                self.text([12, y, 100, 21], label, TEXT, DT_LEFT)?;
                self.text([116, y, 82, 21], &rows[2 + row * 2], TEXT, DT_RIGHT)?;
                self.text([208, y, 84, 21], &rows[3 + row * 2], TEXT, DT_RIGHT)?;
            }
        }
        {
            let _font = self.font(12, FW_SEMIBOLD)?;
            self.text([12, 102, 98, 30], &rows[6], TEXT, DT_LEFT)?;
            self.text(
                [110, 102, 82, 30],
                &rows[7],
                match reading.recording {
                    State::Active | State::Failed => ALERT,
                    _ => HINT,
                },
                DT_CENTER,
            )?;
            self.text([192, 102, 100, 30], &rows[8], HINT, DT_RIGHT)?;
        }
        unsafe {
            ensure!(GdiFlush().as_bool(), "HUD drawing incomplete");
            // A top-down, 32-bit DIB has exactly width*4 bytes per row.
            // The selected bitmap stays alive until the copy completes.
            Ok(std::slice::from_raw_parts(self.data, self.len()).to_vec())
        }
    }

    // Used by the hidden-window probe only, after UpdateLayeredWindow.
    pub fn signature(&self) -> Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        unsafe {
            ensure!(GdiFlush().as_bool(), "HUD probe incomplete");
            Ok(Sha256::digest(std::slice::from_raw_parts(self.data, self.len())).into())
        }
    }

    pub fn update(&mut self, popup: HWND, origin: POINT, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() == self.len(), "HUD dimensions changed");
        let size = SIZE {
            cx: self.placement.width,
            cy: self.placement.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 231,
            AlphaFormat: 0,
        };
        unsafe {
            // UpdateLayeredWindow copies our panel, never the video texture.
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.data, bytes.len());
            UpdateLayeredWindow(
                popup,
                None,
                Some(&origin),
                Some(&size),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    }
}
