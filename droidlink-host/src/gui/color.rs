//! NV12 reference conversion and coded-to-visible geometry shared by CPU
//! fallback, screenshots and display-independent tests.
use anyhow::{Result, ensure};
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
    /// Screen size is independent of colorimetry. Android requests BT.709
    /// studio range on every generation. Keep that contract if an MFT omits
    /// either attribute, while honoring explicit matrix and range metadata.
    pub fn negotiated(matrix_709: Option<bool>, full: Option<bool>) -> Self {
        Self {
            bt709: matrix_709.unwrap_or(true),
            full_range: full.unwrap_or(false),
        }
    }
}

pub fn validate_size(w: u32, h: u32) -> Result<()> {
    ensure!(
        (2..=16384).contains(&w)
            && (2..=16384).contains(&h)
            && w.is_multiple_of(2)
            && h.is_multiple_of(2),
        "invalid NV12 dimensions {w}x{h}"
    );
    Ok(())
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

/// Coded surfaces may include macroblock padding (e.g. 1088 for 1080p).
/// MF reports the display aperture independently of its buffer stride.
#[derive(Clone, Copy)]
pub struct Aperture {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

#[cfg(any(windows, test))]
impl Aperture {
    /// The stream descriptor gives the picture extent for this generation.
    /// The allocation may contain alignment rows outside that picture.
    pub fn full_extent(self, requested: (u32, u32)) -> bool {
        (self.width, self.height) == requested
    }
}

pub fn crop_nv12(src: &[u8], pitch: usize, coded_height: usize, v: Aperture) -> Result<Vec<u8>> {
    let (w, h) = (v.width as usize, v.height as usize);
    let (left, top) = (v.left as usize, v.top as usize);
    ensure!(
        src.len() >= pitch * (coded_height + coded_height / 2)
            && pitch >= left + w
            && coded_height >= top + h,
        "short MF NV12 sample"
    );
    if pitch == w && coded_height == h {
        return Ok(src[..w * (h + h / 2)].to_vec());
    }
    let mut out = Vec::with_capacity(w * (h + h / 2));
    for y in (top..top + h).chain(coded_height + top / 2..coded_height + (top + h) / 2) {
        let offset = y * pitch + left;
        out.extend_from_slice(&src[offset..offset + w]);
    }
    Ok(out)
}

// BT.709 studio YCbCr and its independent full-range RGB reference.
// Saturated red/green detect a BT.601 matrix, gray endpoints catch range errors.
pub const PATCHES: [([u8; 3], [u8; 3]); 6] = [
    ([16, 128, 128], [0, 0, 0]),
    ([235, 128, 128], [255, 255, 255]),
    ([63, 102, 240], [255, 0, 0]),
    ([173, 42, 26], [0, 255, 0]),
    ([32, 240, 118], [0, 0, 255]),
    ([126, 128, 128], [128, 128, 128]),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(components: [u8; 3], cs: ColorSpace) -> [u8; 3] {
        let [y, u, v] = components;
        let mut bgra = Vec::new();
        nv12_to_bgra(
            &[y, y, 77, 77, y, y, 77, 77, u, v, 77, 77],
            2,
            2,
            4,
            cs,
            &mut bgra,
        );
        assert_eq!(bgra.len(), 16);
        for pixel in bgra.as_chunks::<4>().0 {
            assert_eq!(pixel[3], 255);
            assert_eq!(pixel.as_slice(), &bgra[..4]);
        }
        [bgra[2], bgra[1], bgra[0]]
    }

    #[test]
    fn bt709_limited_primaries_and_endpoints() {
        assert_eq!(ColorSpace::negotiated(None, None), ColorSpace::default());
        assert!(ColorSpace::negotiated(None, Some(true)).bt709);
        for (codes, reference) in PATCHES {
            let actual = rgb(codes, ColorSpace::default());
            for (x, y) in actual.iter().zip(reference) {
                assert!(x.abs_diff(y) <= 1, "{codes:?}: {actual:?} vs {reference:?}");
            }
        }
    }

    #[test]
    fn rotation_and_small_surfaces_preserve_droidpane_color() {
        for (w, h) in [
            (540, 960),
            (960, 540),
            (540, 960),
            (432, 768),
            (576, 1280),
            (1280, 576),
            (432, 240),
        ] {
            validate_size(w, h).unwrap();
            let cs = ColorSpace::negotiated(
                if w >= 1280 || h >= 720 {
                    Some(true)
                } else {
                    None
                },
                None,
            );
            assert_eq!(cs, ColorSpace::default(), "{w}x{h}");
            assert_eq!(rgb([63, 102, 240], cs), [255, 1, 0]);
        }
    }

    #[test]
    fn explicit_matrix_and_nominal_range_are_independent() {
        assert!(!ColorSpace::negotiated(Some(false), None).bt709);
        assert!(ColorSpace::negotiated(None, Some(true)).full_range);
        for bt709 in [false, true] {
            let full = ColorSpace {
                bt709,
                full_range: true,
            };
            assert_eq!(rgb([16, 128, 128], full), [16; 3]);
            assert_eq!(rgb([235, 128, 128], full), [235; 3]);
            let limited = ColorSpace {
                bt709,
                full_range: false,
            };
            assert_eq!(rgb([16, 128, 128], limited), [0; 3]);
            assert_eq!(rgb([235, 128, 128], limited), [255; 3]);
        }
        assert_eq!(
            rgb(
                [81, 90, 240],
                ColorSpace {
                    bt709: false,
                    full_range: false
                }
            ),
            [255, 0, 0]
        );
        assert!(rgb([81, 90, 240], ColorSpace::default())[1] > 20);
    }

    #[test]
    fn visible_extent_follows_the_stream_instead_of_the_padded_texture() {
        let hd = Aperture {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        assert!(hd.full_extent((1920, 1080)));
        // A 1088-row allocation can back a 1080-row stream. A 1088-row
        // stream with a 1080-row aperture is an actual bottom crop.
        assert!(!hd.full_extent((1920, 1088)));
        assert!(!hd.full_extent((1922, 1080)));
        assert!(!hd.full_extent((1080, 1920)));
        assert!(!hd.full_extent((960, 540)));
    }

    #[test]
    fn padded_surface_crops_chroma_at_coded_height() {
        let visible = Aperture {
            left: 2,
            top: 2,
            width: 2,
            height: 2,
        };
        let mut sample = [0u8; 6 * 6 * 3 / 2];
        sample[14..16].copy_from_slice(&[47, 48]);
        sample[20..22].copy_from_slice(&[49, 50]);
        sample[44..46].copy_from_slice(&[99, 112]);
        assert_eq!(
            crop_nv12(&sample, 6, 6, visible).unwrap(),
            [47, 48, 49, 50, 99, 112]
        );
        assert!(crop_nv12(&sample[..44], 6, 6, visible).is_err());
        assert!(validate_size(1080, 1920).is_ok());
        assert!(validate_size(1920, 1081).is_err());
        assert!(validate_size(0, 0).is_err());
        assert!(validate_size(u32::MAX, 2).is_err());
    }
}
