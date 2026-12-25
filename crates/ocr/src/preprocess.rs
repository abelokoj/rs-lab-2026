//! Image normalization, adaptive binarization, skew correction, rotation, and morphology.

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind};
use rupdf_core::{IntRect, Limits};
use rupdf_render::{Depth, PixelFormat, Pixmap, Samples};

use crate::OcrError;

/// Maximum skew angle scanned during projection-profile skew estimation, in degrees.
const MAX_SKEW_DEGREES: f64 = 15.0;
/// Skew smaller than this threshold (in degrees) is left untouched to avoid resampling blur.
const MIN_DESKEW_DEGREES: f32 = 0.08;

/// Bounded 8-bit grayscale image in top-to-bottom row-major order (`0` = black ink, `255` = white).
#[derive(Debug, Clone, PartialEq)]
pub struct GrayBuffer {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    dpi: (f32, f32),
    origin: (i32, i32),
}

impl GrayBuffer {
    /// Creates a `GrayBuffer` from raw 8-bit grayscale pixels.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] if dimensions are zero or `pixels.len() != width * height`,
    /// or [`OcrError::LimitExceeded`] if the buffer exceeds `limits.max_bitmap`.
    pub fn from_pixels(
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        dpi: (f32, f32),
        limits: &Limits,
    ) -> Result<Self, OcrError> {
        let expected = checked_pixel_count(width, height, limits)?;
        if pixels.len() != expected {
            return Err(OcrError::InvalidInput(
                "grayscale pixel count does not match width * height",
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
            dpi: sanitize_dpi(dpi),
            origin: (0, 0),
        })
    }

    /// Creates a solid white (`255`) grayscale buffer.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] or [`OcrError::LimitExceeded`] on invalid dimensions.
    pub fn white(
        width: u32,
        height: u32,
        dpi: (f32, f32),
        limits: &Limits,
    ) -> Result<Self, OcrError> {
        let count = checked_pixel_count(width, height, limits)?;
        Ok(Self {
            width,
            height,
            pixels: vec![255; count],
            dpi: sanitize_dpi(dpi),
            origin: (0, 0),
        })
    }

    /// Extracts an 8-bit grayscale buffer from any [`Pixmap`] (8- or 16-bit, any color space,
    /// optional premultiplied alpha composited onto paper white).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::LimitExceeded`] or [`OcrError::Pixmap`] if conversion fails.
    pub fn from_pixmap(pixmap: &Pixmap, limits: &Limits) -> Result<Self, OcrError> {
        let count = checked_pixel_count(pixmap.width(), pixmap.height(), limits)?;
        let area = pixmap.area();
        let dpi = sanitize_dpi(pixmap.resolution());

        // Fast path for opaque 8-bit Gray or RGB pixmaps without spot channels.
        if !pixmap.has_alpha()
            && pixmap.format().spots.is_empty()
            && pixmap.format().depth == Depth::Eight
        {
            match pixmap.color_space().kind() {
                ColorSpaceKind::Gray => {
                    let mut pixels = Vec::with_capacity(count);
                    for y in area.y0..area.y1 {
                        if let Some(row) = pixmap.row_8(y) {
                            pixels.extend_from_slice(row);
                        }
                    }
                    return Ok(Self {
                        width: pixmap.width(),
                        height: pixmap.height(),
                        pixels,
                        dpi,
                        origin: (area.x0, area.y0),
                    });
                }
                ColorSpaceKind::Rgb => {
                    let mut pixels = Vec::with_capacity(count);
                    for y in area.y0..area.y1 {
                        if let Some(row) = pixmap.row_8(y) {
                            for rgb in row.as_chunks::<3>().0 {
                                pixels.push(rgb_to_luma(rgb[0], rgb[1], rgb[2]));
                            }
                        }
                    }
                    return Ok(Self {
                        width: pixmap.width(),
                        height: pixmap.height(),
                        pixels,
                        dpi,
                        origin: (area.x0, area.y0),
                    });
                }
                ColorSpaceKind::Bgr => {
                    let mut pixels = Vec::with_capacity(count);
                    for y in area.y0..area.y1 {
                        if let Some(row) = pixmap.row_8(y) {
                            for bgr in row.as_chunks::<3>().0 {
                                pixels.push(rgb_to_luma(bgr[2], bgr[1], bgr[0]));
                            }
                        }
                    }
                    return Ok(Self {
                        width: pixmap.width(),
                        height: pixmap.height(),
                        pixels,
                        dpi,
                        origin: (area.x0, area.y0),
                    });
                }
                _ => {}
            }
        }

        // General path: convert to DeviceGray first (handles Lab/CMYK/ICC/Separations cleanly),
        // then flatten alpha onto paper white and convert to 8-bit.
        let mut gray = pixmap.convert(&ColorSpace::device_gray(), ColorParams::default())?;
        if gray.has_alpha() {
            gray = gray.to_opaque()?;
        }
        let gray8 = gray.to_depth(Depth::Eight)?;
        let channels = gray8.channels();
        let mut pixels = Vec::with_capacity(count);
        for y in area.y0..area.y1 {
            if let Some(row) = gray8.row_8(y) {
                pixels.extend(row.iter().step_by(channels).copied());
            }
        }
        Ok(Self {
            width: gray8.width(),
            height: gray8.height(),
            pixels,
            dpi,
            origin: (area.x0, area.y0),
        })
    }

    /// Extracts an 8-bit grayscale buffer from a decoded [`ImageData`], compositing alpha over
    /// white and applying any EXIF orientation (`1..=8`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] or [`OcrError::LimitExceeded`] if the image is invalid
    /// or exceeds `limits.max_bitmap`.
    pub fn from_image_data(image: &ImageData, limits: &Limits) -> Result<Self, OcrError> {
        let count = checked_pixel_count(image.width, image.height, limits)?;
        let mut pixels = Vec::with_capacity(count);
        let spp = image.samples_per_pixel();
        let bpc = image.bits_per_component;

        for y in 0..image.height {
            let row = image
                .row(y)
                .ok_or(OcrError::InvalidInput("image row out of bounds"))?;
            if bpc == 1 {
                for x in 0..image.width as usize {
                    let byte = row.get(x / 8).copied().unwrap_or(0);
                    let bit = (byte >> (7 - (x % 8))) & 1;
                    pixels.push(if bit != 0 { 255 } else { 0 });
                }
                continue;
            }
            let bytes_per_sample = usize::from(bpc / 8).max(1);
            let pixel_bytes = spp * bytes_per_sample;
            for x in 0..image.width as usize {
                let start = x * pixel_bytes;
                let sample = |ch: usize| -> u8 {
                    let off = start + ch * bytes_per_sample;
                    if bpc == 16 {
                        let hi = row.get(off).copied().unwrap_or(0);
                        let lo = row.get(off + 1).copied().unwrap_or(0);
                        let v16 = u16::from_be_bytes([hi, lo]);
                        ((u32::from(v16) * 255 + 32_767) / 65_535) as u8
                    } else {
                        row.get(off).copied().unwrap_or(0)
                    }
                };
                let raw_luma = match &image.model {
                    SampleModel::Gray => sample(0),
                    SampleModel::Rgb => rgb_to_luma(sample(0), sample(1), sample(2)),
                    SampleModel::Cmyk => {
                        let (c, m, y_ink, k) = (
                            f32::from(sample(0)) / 255.0,
                            f32::from(sample(1)) / 255.0,
                            f32::from(sample(2)) / 255.0,
                            f32::from(sample(3)) / 255.0,
                        );
                        let r = ((1.0 - c) * (1.0 - k) * 255.0).round() as u8;
                        let g = ((1.0 - m) * (1.0 - k) * 255.0).round() as u8;
                        let b = ((1.0 - y_ink) * (1.0 - k) * 255.0).round() as u8;
                        rgb_to_luma(r, g, b)
                    }
                    SampleModel::Lab => sample(0),
                    SampleModel::Indexed { palette } => {
                        let idx = usize::from(sample(0)) * 3;
                        match palette.get(idx..idx + 3) {
                            Some([r, g, b]) => rgb_to_luma(*r, *g, *b),
                            _ => 0,
                        }
                    }
                    SampleModel::Other(_) => sample(0),
                    _ => sample(0),
                };
                let luma = match image.alpha {
                    AlphaMode::None => raw_luma,
                    AlphaMode::Straight => {
                        let a = u16::from(sample(spp - 1));
                        ((u16::from(raw_luma) * a + 255 * (255 - a) + 127) / 255) as u8
                    }
                    AlphaMode::Premultiplied => {
                        let a = sample(spp - 1);
                        raw_luma.saturating_add(255 - a)
                    }
                };
                pixels.push(luma);
            }
        }

        let base = Self {
            width: image.width,
            height: image.height,
            pixels,
            dpi: sanitize_dpi(image.dpi.unwrap_or((72.0, 72.0))),
            origin: (0, 0),
        };
        Ok(apply_exif_orientation(base, image.orientation))
    }

    /// Converts this grayscale buffer back into an opaque 8-bit `DeviceGray` [`Pixmap`].
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::Pixmap`] if the dimensions exceed `i32` bounds.
    pub fn to_pixmap(&self) -> Result<Pixmap, OcrError> {
        let w = i32::try_from(self.width).map_err(|_| OcrError::LimitExceeded("pixmap width"))?;
        let h = i32::try_from(self.height).map_err(|_| OcrError::LimitExceeded("pixmap height"))?;
        let area = IntRect::new(
            self.origin.0,
            self.origin.1,
            self.origin.0.saturating_add(w),
            self.origin.1.saturating_add(h),
        );
        let mut pixmap = Pixmap::from_samples(
            area,
            PixelFormat::new(ColorSpace::device_gray()),
            self.width as usize,
            Samples::Eight(self.pixels.clone()),
        )?;
        pixmap.set_resolution(self.dpi);
        Ok(pixmap)
    }

    /// Returns the image width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the image height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the resolution in dots per inch `(dpi_x, dpi_y)`.
    #[must_use]
    pub const fn dpi(&self) -> (f32, f32) {
        self.dpi
    }

    /// Returns the pixel-grid origin `(x0, y0)` inherited from a cropped or banded [`Pixmap`].
    #[must_use]
    pub const fn origin(&self) -> (i32, i32) {
        self.origin
    }

    /// Returns all grayscale samples in top-to-bottom row-major order.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns the pixel intensity at `(x, y)`, or `None` if out of bounds.
    #[must_use]
    pub fn get(&self, x: u32, y: u32) -> Option<u8> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.pixels
            .get(y as usize * self.width as usize + x as usize)
            .copied()
    }

    /// Extracts the sub-rectangle `rect` (clamped to image bounds).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] if the clamped rectangle is empty.
    pub fn crop(&self, rect: IntRect) -> Result<Self, OcrError> {
        let bounds = IntRect::new(0, 0, self.width as i32, self.height as i32);
        let clipped = bounds.intersect(rect);
        if clipped.is_empty() {
            return Err(OcrError::InvalidInput("crop rectangle is empty"));
        }
        let w = clipped.width();
        let h = clipped.height();
        let mut out = Vec::with_capacity(w as usize * h as usize);
        let stride = self.width as usize;
        for y in clipped.y0..clipped.y1 {
            let row_start = y as usize * stride + clipped.x0 as usize;
            out.extend_from_slice(&self.pixels[row_start..row_start + w as usize]);
        }
        Ok(Self {
            width: w,
            height: h,
            pixels: out,
            dpi: self.dpi,
            origin: (
                self.origin.0.saturating_add(clipped.x0),
                self.origin.1.saturating_add(clipped.y0),
            ),
        })
    }

    /// Rotates the image 90 degrees clockwise.
    #[must_use]
    pub fn rotate_90_cw(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![255_u8; w * h];
        for y in 0..h {
            let src_row = y * w;
            let dst_x = h - 1 - y;
            for x in 0..w {
                out[x * h + dst_x] = self.pixels[src_row + x];
            }
        }
        Self {
            width: self.height,
            height: self.width,
            pixels: out,
            dpi: (self.dpi.1, self.dpi.0),
            origin: (0, 0),
        }
    }

    /// Rotates the image 180 degrees.
    #[must_use]
    pub fn rotate_180(&self) -> Self {
        let mut pixels = self.pixels.clone();
        pixels.reverse();
        Self {
            width: self.width,
            height: self.height,
            pixels,
            dpi: self.dpi,
            origin: (0, 0),
        }
    }

    /// Rotates the image 270 degrees clockwise (90 degrees counter-clockwise).
    #[must_use]
    pub fn rotate_270_cw(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![255_u8; w * h];
        for y in 0..h {
            let src_row = y * w;
            for x in 0..w {
                let dst_y = w - 1 - x;
                out[dst_y * h + y] = self.pixels[src_row + x];
            }
        }
        Self {
            width: self.height,
            height: self.width,
            pixels: out,
            dpi: (self.dpi.1, self.dpi.0),
            origin: (0, 0),
        }
    }

    /// Mirrors the image horizontally.
    #[must_use]
    pub fn flip_horizontal(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut pixels = vec![255_u8; w * h];
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                pixels[row + (w - 1 - x)] = self.pixels[row + x];
            }
        }
        Self {
            width: self.width,
            height: self.height,
            pixels,
            dpi: self.dpi,
            origin: self.origin,
        }
    }

    /// Rotates the image counter-clockwise by `degrees` (straightening a clockwise skew of
    /// `degrees`) using bilinear interpolation, filling outside pixels with white (`255`).
    #[must_use]
    pub fn deskew_by_degrees(&self, degrees: f32) -> Self {
        if !degrees.is_finite() || degrees.abs() < MIN_DESKEW_DEGREES {
            return self.clone();
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let (sin, cos) = f64::from(degrees).to_radians().sin_cos();
        let cx = w as f64 / 2.0;
        let cy = h as f64 / 2.0;
        let mut out = vec![255_u8; w * h];

        for y in 0..h {
            let dy = (y as f64 + 0.5) - cy;
            let row = y * w;
            for x in 0..w {
                let dx = (x as f64 + 0.5) - cx;
                // Sample source rotated clockwise by `degrees` to undo clockwise skew.
                let sx = cx + dx * cos - dy * sin - 0.5;
                let sy = cy + dx * sin + dy * cos - 0.5;
                if sx < -0.5 || sy < -0.5 || sx > w as f64 - 0.5 || sy > h as f64 - 0.5 {
                    continue;
                }
                let x0 = sx.floor() as isize;
                let y0 = sy.floor() as isize;
                let fx = (sx - x0 as f64) as f32;
                let fy = (sy - y0 as f64) as f32;
                let sample = |ix: isize, iy: isize| -> f32 {
                    if ix >= 0 && iy >= 0 && (ix as usize) < w && (iy as usize) < h {
                        f32::from(self.pixels[iy as usize * w + ix as usize])
                    } else {
                        255.0
                    }
                };
                let v00 = sample(x0, y0);
                let v10 = sample(x0 + 1, y0);
                let v01 = sample(x0, y0 + 1);
                let v11 = sample(x0 + 1, y0 + 1);
                let v = v00 * (1.0 - fx) * (1.0 - fy)
                    + v10 * fx * (1.0 - fy)
                    + v01 * (1.0 - fx) * fy
                    + v11 * fx * fy;
                out[row + x] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        Self {
            width: self.width,
            height: self.height,
            pixels: out,
            dpi: self.dpi,
            origin: self.origin,
        }
    }
}

fn apply_exif_orientation(buf: GrayBuffer, orientation: u8) -> GrayBuffer {
    match orientation {
        2 => buf.flip_horizontal(),
        3 => buf.rotate_180(),
        4 => buf.rotate_180().flip_horizontal(),
        5 => buf.rotate_90_cw().flip_horizontal(),
        6 => buf.rotate_90_cw(),
        7 => buf.rotate_270_cw().flip_horizontal(),
        8 => buf.rotate_270_cw(),
        _ => buf,
    }
}

fn checked_pixel_count(width: u32, height: u32, limits: &Limits) -> Result<usize, OcrError> {
    if width == 0 || height == 0 {
        return Err(OcrError::InvalidInput("image has zero width or height"));
    }
    let count = (width as usize)
        .checked_mul(height as usize)
        .ok_or(OcrError::LimitExceeded("image pixel count overflow"))?;
    if count > limits.max_bitmap {
        return Err(OcrError::LimitExceeded("image bitmap memory"));
    }
    Ok(count)
}

fn sanitize_dpi(dpi: (f32, f32)) -> (f32, f32) {
    let fix = |v: f32| if v.is_finite() && v > 1.0 { v } else { 72.0 };
    (fix(dpi.0), fix(dpi.1))
}

#[inline]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> u8 {
    // ITU-R BT.709 integer luminance approximation (0.2126 R + 0.7152 G + 0.0722 B).
    ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19 + 128) >> 8) as u8
}

/// Binary foreground/background mask (`1` = foreground ink, `0` = background paper).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryImage {
    width: u32,
    height: u32,
    bits: Vec<u8>,
}

impl BinaryImage {
    /// Creates a blank (all-background) binary image.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] or [`OcrError::LimitExceeded`] on invalid dimensions.
    pub fn new(width: u32, height: u32, limits: &Limits) -> Result<Self, OcrError> {
        let count = checked_pixel_count(width, height, limits)?;
        Ok(Self {
            width,
            height,
            bits: vec![0; count],
        })
    }

    /// Creates a binary image from a `0`/`1` byte buffer (any non-zero byte becomes `1`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] if `bits.len() != width * height`.
    pub fn from_mask(width: u32, height: u32, mut bits: Vec<u8>) -> Result<Self, OcrError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .filter(|&n| n > 0)
            .ok_or(OcrError::InvalidInput("invalid binary image dimensions"))?;
        if bits.len() != expected {
            return Err(OcrError::InvalidInput(
                "binary mask length does not match width * height",
            ));
        }
        for b in &mut bits {
            *b = u8::from(*b != 0);
        }
        Ok(Self {
            width,
            height,
            bits,
        })
    }

    /// Returns the width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the raw `0`/`1` mask slice in row-major order.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bits
    }

    /// Returns `true` if pixel `(x, y)` is foreground ink.
    #[must_use]
    pub fn is_ink(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.bits[y as usize * self.width as usize + x as usize] != 0
    }

    /// Sets pixel `(x, y)` to foreground ink.
    pub fn set_ink(&mut self, x: u32, y: u32) {
        if x < self.width && y < self.height {
            self.bits[y as usize * self.width as usize + x as usize] = 1;
        }
    }

    /// Clears pixel `(x, y)` to background paper.
    pub fn clear_ink(&mut self, x: u32, y: u32) {
        if x < self.width && y < self.height {
            self.bits[y as usize * self.width as usize + x as usize] = 0;
        }
    }

    /// Returns the number of foreground ink pixels.
    #[must_use]
    pub fn ink_count(&self) -> usize {
        self.bits.iter().filter(|&&b| b != 0).count()
    }

    /// Inverts foreground and background in place.
    pub fn invert(&mut self) {
        for b in &mut self.bits {
            *b = u8::from(*b == 0);
        }
    }

    /// Inverts the image if more than 72% of pixels are dark (light text on dark background).
    pub fn normalize_polarity(&mut self) {
        let total = self.bits.len();
        if total > 0 && self.ink_count() * 100 > total * 72 {
            self.invert();
        }
    }

    /// Crops a sub-region clamped to image bounds.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] if the intersection is empty.
    pub fn crop(&self, rect: IntRect) -> Result<Self, OcrError> {
        let bounds = IntRect::new(0, 0, self.width as i32, self.height as i32);
        let clipped = bounds.intersect(rect);
        if clipped.is_empty() {
            return Err(OcrError::InvalidInput("binary crop rectangle is empty"));
        }
        let w = clipped.width();
        let h = clipped.height();
        let stride = self.width as usize;
        let mut out = Vec::with_capacity(w as usize * h as usize);
        for y in clipped.y0..clipped.y1 {
            let start = y as usize * stride + clipped.x0 as usize;
            out.extend_from_slice(&self.bits[start..start + w as usize]);
        }
        Ok(Self {
            width: w,
            height: h,
            bits: out,
        })
    }

    /// Rotates the binary image 90 degrees clockwise.
    #[must_use]
    pub fn rotate_90_cw(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut bits = vec![0_u8; w * h];
        for y in 0..h {
            let src_row = y * w;
            let dst_x = h - 1 - y;
            for x in 0..w {
                bits[x * h + dst_x] = self.bits[src_row + x];
            }
        }
        Self {
            width: self.height,
            height: self.width,
            bits,
        }
    }

    /// Rotates the binary image 180 degrees.
    #[must_use]
    pub fn rotate_180(&self) -> Self {
        let mut bits = self.bits.clone();
        bits.reverse();
        Self {
            width: self.width,
            height: self.height,
            bits,
        }
    }

    /// Rotates the binary image 270 degrees clockwise (90 degrees counter-clockwise).
    #[must_use]
    pub fn rotate_270_cw(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut bits = vec![0_u8; w * h];
        for y in 0..h {
            let src_row = y * w;
            for x in 0..w {
                let dst_y = w - 1 - x;
                bits[dst_y * h + y] = self.bits[src_row + x];
            }
        }
        Self {
            width: self.height,
            height: self.width,
            bits,
        }
    }

    /// Performs 3×3 binary erosion (a foreground pixel survives only if all 8 neighbors are ink).
    #[must_use]
    pub fn erode_3x3(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![0_u8; w * h];
        if w < 3 || h < 3 {
            return Self {
                width: self.width,
                height: self.height,
                bits: out,
            };
        }
        for y in 1..h - 1 {
            let r_prev = (y - 1) * w;
            let r_cur = y * w;
            let r_next = (y + 1) * w;
            for x in 1..w - 1 {
                let all_ink = self.bits[r_prev + x - 1]
                    & self.bits[r_prev + x]
                    & self.bits[r_prev + x + 1]
                    & self.bits[r_cur + x - 1]
                    & self.bits[r_cur + x]
                    & self.bits[r_cur + x + 1]
                    & self.bits[r_next + x - 1]
                    & self.bits[r_next + x]
                    & self.bits[r_next + x + 1];
                out[r_cur + x] = all_ink;
            }
        }
        Self {
            width: self.width,
            height: self.height,
            bits: out,
        }
    }

    /// Performs 3×3 binary dilation (a pixel becomes ink if any pixel in its 3×3 neighborhood is ink).
    #[must_use]
    pub fn dilate_3x3(&self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![0_u8; w * h];
        for y in 0..h {
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(h - 1);
            for x in 0..w {
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(w - 1);
                let mut any = 0_u8;
                'outer: for ny in y0..=y1 {
                    let row = ny * w;
                    for nx in x0..=x1 {
                        if self.bits[row + nx] != 0 {
                            any = 1;
                            break 'outer;
                        }
                    }
                }
                out[y * w + x] = any;
            }
        }
        Self {
            width: self.width,
            height: self.height,
            bits: out,
        }
    }

    /// Morphological opening (erosion followed by dilation) to remove isolated bright/dark noise.
    #[must_use]
    pub fn morph_open(&self) -> Self {
        self.erode_3x3().dilate_3x3()
    }

    /// Morphological closing (dilation followed by erosion) to bridge hairline breaks in strokes.
    #[must_use]
    pub fn morph_close(&self) -> Self {
        self.dilate_3x3().erode_3x3()
    }

    /// Removes isolated ink speckles with 8-connected area strictly smaller than `min_area`.
    #[must_use]
    pub fn despeckle(&self, min_area: usize) -> Self {
        if min_area <= 1 {
            return self.clone();
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let mut visited = vec![false; w * h];
        let mut bits = self.bits.clone();
        let mut stack = Vec::new();
        let mut cluster = Vec::new();

        for start in 0..bits.len() {
            if bits[start] == 0 || visited[start] {
                continue;
            }
            visited[start] = true;
            stack.clear();
            cluster.clear();
            stack.push(start);
            while let Some(idx) = stack.pop() {
                cluster.push(idx);
                let (cx, cy) = (idx % w, idx / w);
                let y0 = cy.saturating_sub(1);
                let y1 = (cy + 1).min(h - 1);
                let x0 = cx.saturating_sub(1);
                let x1 = (cx + 1).min(w - 1);
                for ny in y0..=y1 {
                    let row = ny * w;
                    for nx in x0..=x1 {
                        let nidx = row + nx;
                        if bits[nidx] != 0 && !visited[nidx] {
                            visited[nidx] = true;
                            stack.push(nidx);
                        }
                    }
                }
            }
            if cluster.len() < min_area {
                for &idx in &cluster {
                    bits[idx] = 0;
                }
            }
        }
        Self {
            width: self.width,
            height: self.height,
            bits,
        }
    }
}

/// Thresholding algorithm used to separate text ink from paper background.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
#[derive(Default)]
pub enum BinarizeMethod {
    /// Chooses Otsu on clean bimodal pages and Sauvola on unevenly lit scans.
    #[default]
    Auto,
    /// Global Otsu's maximum between-class variance threshold.
    Otsu,
    /// Sauvola & Pietikäinen local adaptive thresholding via $O(1)$ integral images.
    Sauvola {
        /// Odd window side length in pixels (clamped to `3..=127`).
        window_size: u32,
        /// Sensitivity parameter `k` (typically `0.2` to `0.5`).
        k: f32,
        /// Dynamic range of standard deviation `R` (typically `128.0`).
        r: f32,
    },
    /// Niblack local adaptive thresholding via $O(1)$ integral images.
    Niblack {
        /// Odd window side length in pixels (clamped to `3..=127`).
        window_size: u32,
        /// Offset weight `k` (typically `-0.2`).
        k: f32,
    },
    /// Fixed intensity cutoff: pixels strictly darker than or equal to threshold become ink.
    Fixed(u8),
}

/// Computes Otsu's optimal global intensity threshold for `gray`, plus its normalized
/// separability score $\eta \in [0, 1]$.
#[must_use]
pub fn otsu_threshold_with_separability(gray: &GrayBuffer) -> (u8, f32) {
    let mut hist = [0_u64; 256];
    for &p in gray.pixels() {
        hist[usize::from(p)] += 1;
    }
    let total = gray.pixels().len() as f64;
    if total == 0.0 {
        return (128, 0.0);
    }
    let mut sum_all = 0.0_f64;
    let mut sum_sq_all = 0.0_f64;
    for (lvl, &cnt) in hist.iter().enumerate() {
        let c = cnt as f64;
        let l = lvl as f64;
        sum_all += l * c;
        sum_sq_all += l * l * c;
    }
    let global_mean = sum_all / total;
    let total_var = (sum_sq_all / total - global_mean * global_mean).max(0.0);
    if total_var < 1e-6 {
        return (128, 0.0);
    }

    let mut w_bg = 0.0_f64;
    let mut sum_bg = 0.0_f64;
    let mut best_between = -1.0_f64;
    let mut best_thresh = 128_u8;

    for (lvl, &cnt) in hist.iter().enumerate() {
        w_bg += cnt as f64;
        if w_bg == 0.0 {
            continue;
        }
        let w_fg = total - w_bg;
        if w_fg == 0.0 {
            break;
        }
        sum_bg += lvl as f64 * cnt as f64;
        let m_bg = sum_bg / w_bg;
        let m_fg = (sum_all - sum_bg) / w_fg;
        let diff = m_bg - m_fg;
        let between = (w_bg / total) * (w_fg / total) * diff * diff;
        if between > best_between {
            best_between = between;
            best_thresh = lvl as u8;
        }
    }
    let separability = (best_between / total_var).clamp(0.0, 1.0) as f32;
    (best_thresh, separability)
}

/// Computes Otsu's optimal global intensity threshold for `gray`.
#[must_use]
pub fn otsu_threshold(gray: &GrayBuffer) -> u8 {
    otsu_threshold_with_separability(gray).0
}

/// Converts `gray` into a [`BinaryImage`] using `method`.
#[must_use]
pub fn binarize(gray: &GrayBuffer, method: BinarizeMethod) -> BinaryImage {
    let effective = match method {
        BinarizeMethod::Auto => {
            let (thresh, sep) = otsu_threshold_with_separability(gray);
            // High Otsu separability indicates clean bimodal contrast; uneven lighting lowers eta.
            if sep >= 0.65 || gray.width() < 24 || gray.height() < 24 {
                BinarizeMethod::Fixed(thresh)
            } else {
                let win = ((gray.dpi().0 / 12.0).round() as u32).clamp(15, 51) | 1;
                BinarizeMethod::Sauvola {
                    window_size: win,
                    k: 0.28,
                    r: 128.0,
                }
            }
        }
        BinarizeMethod::Otsu => BinarizeMethod::Fixed(otsu_threshold(gray)),
        other => other,
    };

    match effective {
        BinarizeMethod::Fixed(threshold) => {
            let bits = gray
                .pixels()
                .iter()
                .map(|&p| u8::from(p <= threshold))
                .collect();
            BinaryImage {
                width: gray.width(),
                height: gray.height(),
                bits,
            }
        }
        BinarizeMethod::Sauvola { window_size, k, r } => {
            adaptive_integral_binarize(gray, window_size, AdaptiveKind::Sauvola { k, r })
        }
        BinarizeMethod::Niblack { window_size, k } => {
            adaptive_integral_binarize(gray, window_size, AdaptiveKind::Niblack { k })
        }
        BinarizeMethod::Auto | BinarizeMethod::Otsu => unreachable!("resolved above"),
    }
}

#[derive(Clone, Copy)]
enum AdaptiveKind {
    Sauvola { k: f32, r: f32 },
    Niblack { k: f32 },
}

/// $O(W \cdot H)$ summed-area-table local adaptive thresholding (`Sauvola` / `Niblack`).
fn adaptive_integral_binarize(
    gray: &GrayBuffer,
    window_size: u32,
    kind: AdaptiveKind,
) -> BinaryImage {
    let (w, h) = (gray.width() as usize, gray.height() as usize);
    let win = (window_size.clamp(3, 127) | 1) as usize;
    let half = win / 2;

    // 1-indexed integral images of size (w + 1) x (h + 1) for O(1) arbitrary window queries.
    let iw = w + 1;
    let mut sum = vec![0_u64; iw * (h + 1)];
    let mut sum_sq = vec![0_u64; iw * (h + 1)];
    let pixels = gray.pixels();

    for y in 0..h {
        let mut row_s = 0_u64;
        let mut row_sq = 0_u64;
        let src_row = y * w;
        let prev_row = y * iw;
        let cur_row = (y + 1) * iw;
        for x in 0..w {
            let v = u64::from(pixels[src_row + x]);
            row_s += v;
            row_sq += v * v;
            sum[cur_row + x + 1] = sum[prev_row + x + 1] + row_s;
            sum_sq[cur_row + x + 1] = sum_sq[prev_row + x + 1] + row_sq;
        }
    }

    let mut bits = vec![0_u8; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(half);
        let y1 = (y + half + 1).min(h);
        let top = y0 * iw;
        let bot = y1 * iw;
        let dst_row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(half);
            let x1 = (x + half + 1).min(w);
            let area = ((x1 - x0) * (y1 - y0)) as f64;
            let s = (sum[bot + x1] + sum[top + x0] - sum[top + x1] - sum[bot + x0]) as f64;
            let sq =
                (sum_sq[bot + x1] + sum_sq[top + x0] - sum_sq[top + x1] - sum_sq[bot + x0]) as f64;
            let mean = s / area;
            let var = (sq / area - mean * mean).max(0.0);
            let std_dev = var.sqrt();
            let px = f64::from(pixels[dst_row + x]);

            let threshold = match kind {
                AdaptiveKind::Sauvola { k, r } => {
                    let r_safe = f64::from(r).max(1.0);
                    mean * (1.0 + f64::from(k) * (std_dev / r_safe - 1.0))
                }
                AdaptiveKind::Niblack { k } => mean + f64::from(k) * std_dev,
            };
            // Flat bright margin guard prevents empty paper grain from becoming foreground ink.
            let is_ink = px < threshold && (std_dev >= 4.0 || px < 100.0);
            bits[dst_row + x] = u8::from(is_ink);
        }
    }

    BinaryImage {
        width: gray.width(),
        height: gray.height(),
        bits,
    }
}

/// Estimates clockwise page text skew in degrees (within `[-15.0, 15.0]`) from `gray`.
#[must_use]
pub fn estimate_skew(gray: &GrayBuffer) -> f32 {
    let (w, h) = (gray.width() as usize, gray.height() as usize);
    if w < 16 || h < 16 {
        return 0.0;
    }
    // Downsample large images so skew estimation runs in a few milliseconds.
    let step = (w.max(h) / 900).max(1);
    let thresh = otsu_threshold(gray);
    let mut points = Vec::new();
    let pixels = gray.pixels();
    for y in (0..h).step_by(step) {
        let row = y * w;
        for x in (0..w).step_by(step) {
            if pixels[row + x] <= thresh {
                points.push(((x / step) as f64, (y / step) as f64));
            }
        }
    }
    if points.len() < 16 {
        return 0.0;
    }
    let sw = w.div_ceil(step);
    let sh = h.div_ceil(step);
    let margin = sw as f64;
    let mut bins = vec![0.0_f64; sh + 2 * sw + 4];
    let mut score = |deg: f64| -> f64 {
        let (sin, cos) = deg.to_radians().sin_cos();
        bins.fill(0.0);
        for &(x, y) in &points {
            let pos = y * cos - x * sin + margin;
            let idx = pos as usize;
            let frac = pos - idx as f64;
            if let Some([a, b]) = bins.get_mut(idx..idx + 2) {
                *a += 1.0 - frac;
                *b += frac;
            }
        }
        bins.windows(2)
            .map(|pair| {
                let d = pair[1] - pair[0];
                d * d
            })
            .sum()
    };

    let mut best = (score(0.0), 0.0_f64);
    for (delta, reach) in [(0.5, MAX_SKEW_DEGREES), (0.1, 0.5), (0.02, 0.1)] {
        let center = best.1;
        let steps = (reach / delta).round() as i32;
        for i in -steps..=steps {
            let deg = (center + f64::from(i) * delta).clamp(-MAX_SKEW_DEGREES, MAX_SKEW_DEGREES);
            let s = score(deg);
            if s > best.0 {
                best = (s, deg);
            }
        }
    }
    best.1 as f32
}

/// Detects skew and returns a straightened [`Pixmap`] using `rupdf-render`'s deskew engine,
/// together with the detected clockwise skew angle in degrees.
///
/// # Errors
///
/// Returns [`OcrError::Pixmap`] if color conversion or allocation fails.
pub fn deskew_pixmap(pixmap: &Pixmap) -> Result<(Pixmap, f32), OcrError> {
    let angle = rupdf_render::detect_skew(pixmap)?;
    if angle.abs() < MIN_DESKEW_DEGREES {
        return Ok((pixmap.clone(), 0.0));
    }
    let straight = rupdf_render::deskew(pixmap)?;
    Ok((straight, angle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otsu_and_sauvola_binarize_clean_and_shaded_pages() {
        let limits = Limits::default();
        // Uneven illumination gradient across width + dark text strokes.
        let (w, h) = (120_u32, 48_u32);
        let mut pixels = vec![240_u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let bg = 130 + ((x * 110) / w) as u8;
                let is_stroke = (14..34).contains(&y) && ((x % 16) >= 4 && (x % 16) <= 7);
                pixels[(y * w + x) as usize] = if is_stroke { bg.saturating_sub(95) } else { bg };
            }
        }
        let gray = GrayBuffer::from_pixels(w, h, pixels, (150.0, 150.0), &limits).expect("gray");
        let sauvola = binarize(
            &gray,
            BinarizeMethod::Sauvola {
                window_size: 21,
                k: 0.25,
                r: 128.0,
            },
        );
        // Dark stroke pixels on both the dim left side and bright right side must be ink.
        assert!(sauvola.is_ink(5, 20));
        assert!(sauvola.is_ink(101, 20));
        // Background pixels on both sides must remain background.
        assert!(!sauvola.is_ink(2, 5));
        assert!(!sauvola.is_ink(115, 5));

        let niblack = binarize(
            &gray,
            BinarizeMethod::Niblack {
                window_size: 21,
                k: -0.2,
            },
        );
        assert!(niblack.is_ink(5, 20));
        assert!(niblack.is_ink(101, 20));
    }

    #[test]
    fn rotations_and_morphology_preserve_geometry() {
        let limits = Limits::default();
        let mut pixels = vec![255_u8; 6 * 4];
        pixels[1] = 0; // (x=1, y=0)
        let buf = GrayBuffer::from_pixels(6, 4, pixels, (72.0, 72.0), &limits).expect("buf");
        let r90 = buf.rotate_90_cw();
        assert_eq!((r90.width(), r90.height()), (4, 6));
        assert_eq!(r90.get(3, 1), Some(0));
        assert_eq!(r90.rotate_270_cw().pixels(), buf.pixels());
        assert_eq!(buf.rotate_180().rotate_180().pixels(), buf.pixels());

        let mut bin = BinaryImage::new(10, 10, &limits).expect("bin");
        bin.set_ink(1, 1); // 1-pixel noise speckle
        for y in 4..8 {
            for x in 4..8 {
                bin.set_ink(x, y);
            }
        }
        let clean = bin.despeckle(3);
        assert!(!clean.is_ink(1, 1));
        assert!(clean.is_ink(5, 5));
        let opened = bin.morph_open();
        assert!(!opened.is_ink(1, 1));
        assert!(opened.is_ink(5, 5));
    }

    #[test]
    fn skew_estimation_and_deskew_straighten_tilted_lines() {
        let limits = Limits::default();
        let (w, h) = (320_u32, 240_u32);
        let deg = 4.5_f64;
        let (sin, cos) = deg.to_radians().sin_cos();
        let mut pixels = vec![255_u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let ry = f64::from(y) * cos - f64::from(x) * sin;
                if ry.rem_euclid(24.0) < 8.0 && (30..290).contains(&x) {
                    pixels[(y * w + x) as usize] = 0;
                }
            }
        }
        let tilted =
            GrayBuffer::from_pixels(w, h, pixels, (150.0, 150.0), &limits).expect("tilted");
        let found = estimate_skew(&tilted);
        assert!((f64::from(found) - deg).abs() < 0.3, "found {found}");
        let straight = tilted.deskew_by_degrees(found);
        let residual = estimate_skew(&straight);
        assert!(residual.abs() < 0.3, "residual {residual}");
    }
}
