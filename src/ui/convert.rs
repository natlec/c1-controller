//! Conversion from the camera's YCbCr pixel formats to packed RGB, for the
//! preview.

use crate::linux::v4l2;

const SHIFT: i32 = 14;

/// Fixed-point YCbCr to RGB coefficients.
pub struct Matrix {
    y_offset: i32,
    y_scale: i32,
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

impl Matrix {
    /// Selects the matrix and range the driver reported for the negotiated
    /// format.
    pub fn for_format(pix: &v4l2::PixFormat) -> Self {
        let bt709 = match pix.ycbcr_enc {
            0 => pix.colorspace == v4l2::COLORSPACE_REC709,
            enc => enc == v4l2::YCBCR_ENC_709,
        };
        let full = match pix.quantization {
            0 => pix.colorspace == v4l2::COLORSPACE_JPEG,
            q => q == v4l2::QUANTIZATION_FULL_RANGE,
        };
        Self::new(bt709, full)
    }

    pub fn new(bt709: bool, full_range: bool) -> Self {
        let (kr, kb) = if bt709 { (0.2126, 0.0722) } else { (0.299, 0.114) };
        let kg = 1.0 - kr - kb;
        let (y_offset, y_scale, c_scale) = if full_range {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let fixed = |v: f64| (v * f64::from(1 << SHIFT)).round() as i32;
        Self {
            y_offset,
            y_scale: fixed(y_scale),
            rv: fixed(2.0 * (1.0 - kr) * c_scale),
            gu: fixed(2.0 * (1.0 - kb) * kb / kg * c_scale),
            gv: fixed(2.0 * (1.0 - kr) * kr / kg * c_scale),
            bu: fixed(2.0 * (1.0 - kb) * c_scale),
        }
    }

    #[inline]
    fn rgb(&self, y: u8, u: u8, v: u8, out: &mut [u8; 3]) {
        let y =
            (i32::from(y) - self.y_offset) * self.y_scale + (1 << (SHIFT - 1));
        let u = i32::from(u) - 128;
        let v = i32::from(v) - 128;
        out[0] = ((y + self.rv * v) >> SHIFT).clamp(0, 255) as u8;
        out[1] = ((y - self.gu * u - self.gv * v) >> SHIFT).clamp(0, 255) as u8;
        out[2] = ((y + self.bu * u) >> SHIFT).clamp(0, 255) as u8;
    }
}

/// An RGB image with three bytes per pixel and no row padding.
pub struct Rgb {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

/// Converts NV12: a luma plane followed by a half-height plane of interleaved
/// Cb and Cr.
///
/// `step` subsamples the output: 2 halves each dimension, which keeps a 4K
/// preview cheap. A `step` of 0 is treated as 1. Returns `None` if `src` is too
/// short for the stated size.
pub fn nv12(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    step: usize,
    m: &Matrix,
) -> Option<Rgb> {
    let step = step.max(1);
    let stride = stride.max(width);
    let (width, height) = (width & !1, height & !1);
    if width == 0 || height == 0 || src.len() < stride * height * 3 / 2 {
        return None;
    }
    let (luma, chroma) = src.split_at(stride * height);
    let (ow, oh) = (width / step, height / step);
    let mut data = vec![0; ow * oh * 3];
    for (oy, row) in data.chunks_exact_mut(ow * 3).enumerate() {
        let sy = oy * step;
        let y_row = &luma[sy * stride..][..width];
        let c_row = &chroma[(sy / 2) * stride..][..width];
        for (ox, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let sx = ox * step;
            let c = sx & !1;
            m.rgb(y_row[sx], c_row[c], c_row[c + 1], px);
        }
    }
    Some(Rgb { width: ow, height: oh, data })
}

/// Converts YUYV, which packs two pixels into four bytes: Y0, Cb, Y1, Cr.
/// `step` and the return value are as for [`nv12`].
pub fn yuyv(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    step: usize,
    m: &Matrix,
) -> Option<Rgb> {
    let step = step.max(1);
    let stride = stride.max(width * 2);
    let width = width & !1;
    if width == 0 || height == 0 || src.len() < stride * height {
        return None;
    }
    let (ow, oh) = (width / step, height / step);
    let mut data = vec![0; ow * oh * 3];
    for (oy, row) in data.chunks_exact_mut(ow * 3).enumerate() {
        let line = &src[oy * step * stride..][..width * 2];
        for (ox, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let sx = ox * step;
            let pair = (sx & !1) * 2;
            m.rgb(line[sx * 2], line[pair + 1], line[pair + 3], px);
        }
    }
    Some(Rgb { width: ow, height: oh, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: &[u8], b: [u8; 3]) -> bool {
        a.iter().zip(b).all(|(&x, y)| (i32::from(x) - i32::from(y)).abs() <= 2)
    }

    #[test]
    fn nv12_known_colours() {
        let m = Matrix::new(false, false);
        // 2x2 frames: four luma bytes, one U/V pair.
        let white =
            nv12(&[235, 235, 235, 235, 128, 128], 2, 2, 2, 1, &m).unwrap();
        assert!(near(&white.data[..3], [255, 255, 255]));
        let black = nv12(&[16, 16, 16, 16, 128, 128], 2, 2, 2, 1, &m).unwrap();
        assert!(near(&black.data[..3], [0, 0, 0]));
        // BT.601 limited-range red is Y=81 Cb=90 Cr=240.
        let red = nv12(&[81, 81, 81, 81, 90, 240], 2, 2, 2, 1, &m).unwrap();
        assert!(near(&red.data[9..], [255, 0, 0]));
    }

    #[test]
    fn nv12_respects_stride_and_step() {
        let m = Matrix::new(false, true);
        // 4x2 picture stored with 6-byte rows; halved output is 2x1.
        let mut src = vec![0u8; 6 * 3];
        src[0] = 200;
        src[2] = 50;
        src[12..18].copy_from_slice(&[128; 6]);
        let out = nv12(&src, 4, 2, 6, 2, &m).unwrap();
        assert_eq!((out.width, out.height), (2, 1));
        assert!(near(&out.data, [200, 200, 200]));
        assert!(near(&out.data[3..], [50, 50, 50]));
    }

    #[test]
    fn short_buffers_are_rejected() {
        let m = Matrix::new(false, false);
        assert!(nv12(&[0; 5], 2, 2, 2, 1, &m).is_none());
        assert!(yuyv(&[0; 7], 2, 2, 4, 1, &m).is_none());
    }

    #[test]
    fn yuyv_known_colours() {
        let m = Matrix::new(false, false);
        let out = yuyv(&[235, 128, 16, 128], 2, 1, 4, 1, &m).unwrap();
        assert!(near(&out.data[..3], [255, 255, 255]));
        assert!(near(&out.data[3..], [0, 0, 0]));
    }
}
