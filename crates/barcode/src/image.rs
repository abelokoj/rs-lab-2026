//! Image conversion, Otsu/adaptive local binarization, rotations, connected components,
//! and 3×3 projective homography perspective grid sampling.

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind};
use rupdf_core::{CancelToken, Limits, Point, Quad, Rect};
use rupdf_render::{Depth, Pixmap};

use crate::{BarcodeError, SymbolOrientation};

/// Single-channel 8-bit luminance image (`0` = black, `255` = white).
#[derive(Debug, Clone)]
pub(crate) struct GrayImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) data: Vec<u8>,
}

impl GrayImage {
    /// Allocates a grayscale image filled with `255` (white), enforcing `limits.max_bitmap`.
    pub(crate) fn new(width: u32, height: u32, limits: &Limits) -> Result<Self, BarcodeError> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .ok_or(BarcodeError::LimitExceeded("grayscale image dimensions"))?;
        if width == 0 || height == 0 {
            return Err(BarcodeError::DecodeFailed(String::from(
                "image has zero width or height",
            )));
        }
        if len > limits.max_bitmap {
            return Err(BarcodeError::LimitExceeded("bitmap memory"));
        }
        Ok(Self {
            width,
            height,
            data: vec![255; len],
        })
    }

    /// Converts any [`Pixmap`] (Gray/RGB/BGR/CMYK/Lab/ICC/Separation, 8/16-bit, optional alpha)
    /// into an 8-bit luminance [`GrayImage`].
    pub(crate) fn from_pixmap(pixmap: &Pixmap, limits: &Limits) -> Result<Self, BarcodeError> {
        let w = pixmap.width();
        let h = pixmap.height();
        let mut out = Self::new(w, h, limits)?;
        let area = pixmap.area();
        let kind = pixmap.color_space().kind();
        let depth = pixmap.format().depth;
        let channels = pixmap.channels();
        let colorants = pixmap.format().colorants();
        let has_alpha = pixmap.has_alpha();

        // Fast path for standard 8-bit spaces; fallback converts via rupdf-color to DeviceGray.
        if depth == Depth::Eight
            && matches!(
                kind,
                ColorSpaceKind::Gray
                    | ColorSpaceKind::Rgb
                    | ColorSpaceKind::Bgr
                    | ColorSpaceKind::Cmyk
            )
        {
            for row_idx in 0..h {
                let y = area.y0 + row_idx as i32;
                let Some(src) = pixmap.row_8(y) else {
                    continue;
                };
                let dst_row = (row_idx as usize) * (w as usize);
                for x in 0..(w as usize) {
                    let base = x * channels;
                    let Some(px) = src.get(base..base + channels) else {
                        continue;
                    };
                    let luma = match kind {
                        ColorSpaceKind::Gray => px[0],
                        ColorSpaceKind::Rgb => rgb_luma(px[0], px[1], px[2]),
                        ColorSpaceKind::Bgr => rgb_luma(px[2], px[1], px[0]),
                        ColorSpaceKind::Cmyk => cmyk_luma(px[0], px[1], px[2], px[3]),
                        _ => 255,
                    };
                    let final_luma = if has_alpha {
                        let a = u16::from(px[colorants]);
                        // Premultiplied alpha composited onto white paper (255).
                        if kind == ColorSpaceKind::Cmyk {
                            // Subtractive CMYK: alpha already multiplies ink; luma is ink-inverted.
                            let ink = 255_u16.saturating_sub(u16::from(luma));
                            255_u16.saturating_sub((ink * a + 127) / 255) as u8
                        } else {
                            (u16::from(luma) + (255 - a)).min(255) as u8
                        }
                    } else {
                        luma
                    };
                    out.data[dst_row + x] = final_luma;
                }
            }
            return Ok(out);
        }

        // General color space or 16-bit fallback: convert to opaque 8-bit DeviceGray.
        let opaque = if has_alpha {
            pixmap.to_opaque().unwrap_or_else(|_| pixmap.clone())
        } else {
            pixmap.clone()
        };
        let gray_pm = opaque
            .convert(&ColorSpace::device_gray(), ColorParams::default())?
            .to_depth(Depth::Eight)?;
        let g_area = gray_pm.area();
        let g_channels = gray_pm.channels();
        for row_idx in 0..h {
            let y = g_area.y0 + row_idx as i32;
            let Some(src) = gray_pm.row_8(y) else {
                continue;
            };
            let dst_row = (row_idx as usize) * (w as usize);
            for x in 0..(w as usize) {
                if let Some(&v) = src.get(x * g_channels) {
                    out.data[dst_row + x] = v;
                }
            }
        }
        Ok(out)
    }

    /// Converts any [`ImageData`] (1/8/16-bit, Gray/RGB/CMYK/Lab/Indexed/Other, optional alpha)
    /// into an 8-bit luminance [`GrayImage`].
    pub(crate) fn from_image_data(
        image: &ImageData,
        limits: &Limits,
    ) -> Result<Self, BarcodeError> {
        let w = image.width;
        let h = image.height;
        let mut out = Self::new(w, h, limits)?;
        let spp = image.samples_per_pixel();
        let comps = image.model.components();
        let has_alpha = image.alpha != AlphaMode::None;

        if image.bits_per_component == 1 {
            for y in 0..h {
                let Some(row) = image.row(y) else {
                    continue;
                };
                let dst_row = (y as usize) * (w as usize);
                for x in 0..(w as usize) {
                    let byte = row.get(x / 8).copied().unwrap_or(0xFF);
                    let bit = (byte >> (7 - (x % 8))) & 1;
                    out.data[dst_row + x] = if bit != 0 { 255 } else { 0 };
                }
            }
            return Ok(out);
        }

        let bpc_bytes: usize = match image.bits_per_component {
            8 => 1,
            16 => 2,
            other => {
                return Err(BarcodeError::DecodeFailed(format!(
                    "unsupported bits per component: {other}"
                )));
            }
        };

        for y in 0..h {
            let Some(row) = image.row(y) else {
                continue;
            };
            let dst_row = (y as usize) * (w as usize);
            for x in 0..(w as usize) {
                let sample = |ch: usize| -> u8 {
                    let off = (x * spp + ch) * bpc_bytes;
                    // 16-bit samples in ImageData are big-endian, so high byte is first.
                    row.get(off).copied().unwrap_or(255)
                };
                let base_luma = match &image.model {
                    SampleModel::Gray => sample(0),
                    SampleModel::Rgb => rgb_luma(sample(0), sample(1), sample(2)),
                    SampleModel::Cmyk => cmyk_luma(sample(0), sample(1), sample(2), sample(3)),
                    SampleModel::Lab => sample(0),
                    SampleModel::Indexed { palette } => {
                        let idx = usize::from(sample(0)) * 3;
                        if let Some(rgb) = palette.get(idx..idx + 3) {
                            rgb_luma(rgb[0], rgb[1], rgb[2])
                        } else {
                            255
                        }
                    }
                    SampleModel::Other(_) => {
                        let mut sum = 0_u32;
                        for ch in 0..comps.max(1) {
                            sum += u32::from(sample(ch));
                        }
                        (sum / (comps.max(1) as u32)) as u8
                    }
                    _ => sample(0),
                };
                let final_luma = if has_alpha {
                    let a = u16::from(sample(comps));
                    match image.alpha {
                        AlphaMode::None => base_luma,
                        AlphaMode::Straight => {
                            ((u16::from(base_luma) * a + 255 * (255 - a) + 127) / 255) as u8
                        }
                        AlphaMode::Premultiplied => {
                            (u16::from(base_luma) + (255 - a)).min(255) as u8
                        }
                    }
                } else {
                    base_luma
                };
                out.data[dst_row + x] = final_luma;
            }
        }
        Ok(out)
    }

    /// Computes global Otsu threshold over the image histogram.
    pub(crate) fn otsu_threshold(&self) -> u8 {
        let mut hist = [0_u64; 256];
        for &v in &self.data {
            hist[usize::from(v)] += 1;
        }
        let total = self.data.len() as f64;
        if total == 0.0 {
            return 128;
        }
        let mut sum_all = 0.0_f64;
        for (i, &count) in hist.iter().enumerate() {
            sum_all += (i as f64) * (count as f64);
        }
        let mut w_bg = 0.0_f64;
        let mut sum_bg = 0.0_f64;
        let mut best_var = -1.0_f64;
        let mut best_t = 128_u8;
        for (t, &count) in hist.iter().enumerate() {
            w_bg += count as f64;
            if w_bg == 0.0 {
                continue;
            }
            let w_fg = total - w_bg;
            if w_fg == 0.0 {
                break;
            }
            sum_bg += (t as f64) * (count as f64);
            let m_bg = sum_bg / w_bg;
            let m_fg = (sum_all - sum_bg) / w_fg;
            let diff = m_bg - m_fg;
            let var = w_bg * w_fg * diff * diff;
            if var > best_var {
                best_var = var;
                best_t = t as u8;
            }
        }
        best_t
    }

    /// Binarizes with global Otsu threshold (`true` = dark module).
    pub(crate) fn binarize_otsu(&self) -> BitMatrix {
        let t = self.otsu_threshold();
        let mut bits = BitMatrix::new(self.width, self.height);
        for (dst, &v) in bits.bits.iter_mut().zip(&self.data) {
            *dst = u8::from(v <= t);
        }
        bits
    }

    /// Binarizes with local adaptive hybrid block thresholding (`O(W * H)` integral image).
    ///
    /// Regions with low local contrast fall back to the neighbor mean / Otsu midpoint so blank
    /// document margins stay light instead of filling with sensor noise.
    pub(crate) fn binarize_adaptive(&self) -> BitMatrix {
        let w = self.width as usize;
        let h = self.height as usize;
        if w < 16 || h < 16 {
            return self.binarize_otsu();
        }
        let global_t = self.otsu_threshold();
        let block = 8_usize;
        let bw = w.div_ceil(block);
        let bh = h.div_ceil(block);
        let mut black_points = vec![0_u8; bw * bh];

        for by in 0..bh {
            let y0 = by * block;
            let y1 = (y0 + block).min(h);
            for bx in 0..bw {
                let x0 = bx * block;
                let x1 = (x0 + block).min(w);
                let mut sum = 0_u32;
                let mut count = 0_u32;
                let mut min_v = 255_u8;
                let mut max_v = 0_u8;
                for y in y0..y1 {
                    let row = &self.data[y * w + x0..y * w + x1];
                    for &v in row {
                        sum += u32::from(v);
                        count += 1;
                        if v < min_v {
                            min_v = v;
                        }
                        if v > max_v {
                            max_v = v;
                        }
                    }
                }
                let mut avg = (sum / count.max(1)) as u8;
                if max_v.saturating_sub(min_v) <= 24 {
                    // Low-contrast block: bias toward light if close to white, or use neighbors.
                    avg = if min_v > global_t {
                        min_v / 2
                    } else {
                        avg.min(global_t)
                    };
                    if bx > 0 && by > 0 {
                        let neighbor_avg = (u16::from(black_points[(by - 1) * bw + bx])
                            + 2 * u16::from(black_points[by * bw + (bx - 1)])
                            + u16::from(black_points[(by - 1) * bw + (bx - 1)]))
                            / 4;
                        if u16::from(min_v) < neighbor_avg {
                            avg = neighbor_avg as u8;
                        }
                    }
                }
                black_points[by * bw + bx] = avg;
            }
        }

        let mut bits = BitMatrix::new(self.width, self.height);
        for by in 0..bh {
            let y0 = by * block;
            let y1 = (y0 + block).min(h);
            let top = by.saturating_sub(2);
            let bot = (by + 2).min(bh - 1);
            for bx in 0..bw {
                let x0 = bx * block;
                let x1 = (x0 + block).min(w);
                let left = bx.saturating_sub(2);
                let right = (bx + 2).min(bw - 1);
                let mut sum = 0_u32;
                let mut cnt = 0_u32;
                for ny in top..=bot {
                    for nx in left..=right {
                        sum += u32::from(black_points[ny * bw + nx]);
                        cnt += 1;
                    }
                }
                let threshold = (sum / cnt.max(1)) as u8;
                for y in y0..y1 {
                    let row_off = y * w;
                    for x in x0..x1 {
                        bits.bits[row_off + x] = u8::from(self.data[row_off + x] <= threshold);
                    }
                }
            }
        }
        bits
    }
}

/// Binary 2D matrix (`1` = dark module / foreground, `0` = light / background).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BitMatrix {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bits: Vec<u8>,
}

impl BitMatrix {
    /// Creates an all-light (`0`) matrix of `width × height`.
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bits: vec![0; (width as usize).saturating_mul(height as usize)],
        }
    }

    /// Returns `true` if `(x, y)` is dark (`1`). Out-of-bounds returns `false`.
    #[inline]
    pub(crate) fn get(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.bits[(y as usize) * (self.width as usize) + (x as usize)] != 0
    }

    /// Signed-coordinate read; out-of-bounds returns `false`.
    #[inline]
    pub(crate) fn get_i32(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return false;
        }
        self.get(x as u32, y as u32)
    }

    /// Sets `(x, y)` to dark (`true`) or light (`false`).
    #[inline]
    pub(crate) fn set(&mut self, x: u32, y: u32, dark: bool) {
        if x < self.width && y < self.height {
            self.bits[(y as usize) * (self.width as usize) + (x as usize)] = u8::from(dark);
        }
    }

    /// Returns a polarity-inverted copy (white-on-black symbols).
    pub(crate) fn inverted(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            bits: self.bits.iter().map(|&b| 1 - b).collect(),
        }
    }

    /// Rotates the matrix clockwise by `orientation` (`Deg0`, `Deg90`, `Deg180`, `Deg270`).
    pub(crate) fn rotated(&self, orientation: SymbolOrientation) -> Self {
        let w = self.width;
        let h = self.height;
        match orientation {
            SymbolOrientation::Deg0 | SymbolOrientation::Angle(_) => self.clone(),
            SymbolOrientation::Deg90 => {
                // (x, y) in src -> (h - 1 - y, x) in dst (size h x w).
                let mut dst = Self::new(h, w);
                for y in 0..h {
                    for x in 0..w {
                        if self.get(x, y) {
                            dst.set(h - 1 - y, x, true);
                        }
                    }
                }
                dst
            }
            SymbolOrientation::Deg180 => {
                let mut dst = Self::new(w, h);
                for y in 0..h {
                    for x in 0..w {
                        if self.get(x, y) {
                            dst.set(w - 1 - x, h - 1 - y, true);
                        }
                    }
                }
                dst
            }
            SymbolOrientation::Deg270 => {
                // (x, y) in src -> (y, w - 1 - x) in dst (size h x w).
                let mut dst = Self::new(h, w);
                for y in 0..h {
                    for x in 0..w {
                        if self.get(x, y) {
                            dst.set(y, w - 1 - x, true);
                        }
                    }
                }
                dst
            }
        }
    }

    /// Extracts a cropped sub-matrix covering `[x0..x1) × [y0..y1)`.
    pub(crate) fn crop(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> Self {
        let x0 = x0.min(self.width);
        let y0 = y0.min(self.height);
        let x1 = x1.min(self.width).max(x0);
        let y1 = y1.min(self.height).max(y0);
        let w = x1 - x0;
        let h = y1 - y0;
        let mut out = Self::new(w, h);
        for y in 0..h {
            let src_off = ((y0 + y) as usize) * (self.width as usize) + (x0 as usize);
            let dst_off = (y as usize) * (w as usize);
            out.bits[dst_off..dst_off + w as usize]
                .copy_from_slice(&self.bits[src_off..src_off + w as usize]);
        }
        out
    }

    /// Samples a `cols × rows` grid through projective [`PerspectiveTransform`].
    pub(crate) fn sample_grid(
        &self,
        cols: u32,
        rows: u32,
        transform: &PerspectiveTransform,
    ) -> Option<Self> {
        if cols == 0 || rows == 0 {
            return None;
        }
        let mut grid = Self::new(cols, rows);
        for r in 0..rows {
            let v = r as f64 + 0.5;
            for c in 0..cols {
                let u = c as f64 + 0.5;
                let (x, y) = transform.transform(u, v)?;
                let ix = x.floor() as i32;
                let iy = y.floor() as i32;
                if ix < -1 || iy < -1 || ix > self.width as i32 || iy > self.height as i32 {
                    return None;
                }
                let cx = ix.clamp(0, self.width as i32 - 1) as u32;
                let cy = iy.clamp(0, self.height as i32 - 1) as u32;
                grid.set(c, r, self.get(cx, cy));
            }
        }
        Some(grid)
    }

    /// Finds bounding boxes of dark connected regions (downsampled for large pages) to guide
    /// multi-barcode localization.
    pub(crate) fn candidate_regions(
        &self,
        cancel: &CancelToken,
    ) -> Result<Vec<Rect>, BarcodeError> {
        let step = ((self.width.max(self.height)) / 256).max(1);
        let dw = self.width.div_ceil(step) as usize;
        let dh = self.height.div_ceil(step) as usize;
        // Dilate slightly by merging dark pixels within each cell so barcode bars fuse into blobs.
        let mut grid = vec![false; dw * dh];
        for cy in 0..dh {
            if cy % 32 == 0 {
                cancel.check()?;
            }
            let y0 = (cy as u32) * step;
            let y1 = (y0 + step).min(self.height);
            for cx in 0..dw {
                let x0 = (cx as u32) * step;
                let x1 = (x0 + step).min(self.width);
                let mut dark = false;
                'cell: for y in y0..y1 {
                    for x in x0..x1 {
                        if self.get(x, y) {
                            dark = true;
                            break 'cell;
                        }
                    }
                }
                grid[cy * dw + cx] = dark;
            }
        }

        // Morphological 1-cell dilation to bridge narrow spaces between bars.
        let mut dilated = vec![false; dw * dh];
        for cy in 0..dh {
            for cx in 0..dw {
                if !grid[cy * dw + cx] {
                    continue;
                }
                let y0 = cy.saturating_sub(2);
                let y1 = (cy + 2).min(dh - 1);
                let x0 = cx.saturating_sub(2);
                let x1 = (cx + 2).min(dw - 1);
                for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        dilated[ny * dw + nx] = true;
                    }
                }
            }
        }

        let mut visited = vec![false; dw * dh];
        let mut regions = Vec::new();
        let mut stack = Vec::new();
        for cy in 0..dh {
            if cy % 32 == 0 {
                cancel.check()?;
            }
            for cx in 0..dw {
                let idx = cy * dw + cx;
                if !dilated[idx] || visited[idx] {
                    continue;
                }
                visited[idx] = true;
                stack.clear();
                stack.push((cx, cy));
                let (mut min_x, mut min_y, mut max_x, mut max_y) = (cx, cy, cx, cy);
                let mut count = 0_usize;
                while let Some((px, py)) = stack.pop() {
                    count += 1;
                    min_x = min_x.min(px);
                    min_y = min_y.min(py);
                    max_x = max_x.max(px);
                    max_y = max_y.max(py);
                    for (dx, dy) in [(-1_isize, 0), (1, 0), (0, -1_isize), (0, 1)] {
                        let nx = px as isize + dx;
                        let ny = py as isize + dy;
                        if nx >= 0 && ny >= 0 && (nx as usize) < dw && (ny as usize) < dh {
                            let nidx = (ny as usize) * dw + (nx as usize);
                            if dilated[nidx] && !visited[nidx] {
                                visited[nidx] = true;
                                stack.push((nx as usize, ny as usize));
                            }
                        }
                    }
                }
                if count >= 4 {
                    let pad = (step * 4) as f32;
                    let r = Rect::new(
                        ((min_x as u32 * step) as f32 - pad).max(0.0),
                        ((min_y as u32 * step) as f32 - pad).max(0.0),
                        (((max_x as u32 + 1) * step) as f32 + pad).min(self.width as f32),
                        (((max_y as u32 + 1) * step) as f32 + pad).min(self.height as f32),
                    );
                    if r.width() >= 16.0 && r.height() >= 8.0 {
                        regions.push(r);
                    }
                }
            }
        }
        // Largest regions first, bounded to avoid DoS on noisy pages.
        regions.sort_by(|a, b| {
            let area_a = a.width() * a.height();
            let area_b = b.width() * b.height();
            area_b.total_cmp(&area_a)
        });
        regions.truncate(48);
        Ok(regions)
    }
}

/// Maps a point detected in a `rotated` image back into the original unrotated image coordinates.
pub(crate) fn unrotate_point(
    pt: Point,
    orig_w: f32,
    orig_h: f32,
    rotation: SymbolOrientation,
) -> Point {
    match rotation {
        SymbolOrientation::Deg0 | SymbolOrientation::Angle(_) => pt,
        // Forward Deg90: (x, y) -> (orig_h - y, x) => inverse: (rx, ry) -> (ry, orig_h - rx).
        SymbolOrientation::Deg90 => Point::new(pt.y, orig_h - pt.x),
        // Forward Deg180: (x, y) -> (orig_w - x, orig_h - y).
        SymbolOrientation::Deg180 => Point::new(orig_w - pt.x, orig_h - pt.y),
        // Forward Deg270: (x, y) -> (y, orig_w - x) => inverse: (rx, ry) -> (orig_w - ry, rx).
        SymbolOrientation::Deg270 => Point::new(orig_w - pt.y, pt.x),
    }
}

/// Maps a [`Quad`] detected in a rotated image back into original coordinates.
pub(crate) fn unrotate_quad(
    quad: Quad,
    orig_w: f32,
    orig_h: f32,
    rotation: SymbolOrientation,
) -> Quad {
    Quad {
        ul: unrotate_point(quad.ul, orig_w, orig_h, rotation),
        ur: unrotate_point(quad.ur, orig_w, orig_h, rotation),
        ll: unrotate_point(quad.ll, orig_w, orig_h, rotation),
        lr: unrotate_point(quad.lr, orig_w, orig_h, rotation),
    }
}

/// 3×3 projective homography mapping `(u, v)` grid coordinates to `(x, y)` image coordinates.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PerspectiveTransform {
    a11: f64,
    a12: f64,
    a13: f64,
    a21: f64,
    a22: f64,
    a23: f64,
    a31: f64,
    a32: f64,
    a33: f64,
}

impl PerspectiveTransform {
    /// Builds a homography mapping unit square `(0,0),(1,0),(1,1),(0,1)` to `quad`.
    pub(crate) fn square_to_quad(quad: [(f64, f64); 4]) -> Option<Self> {
        let [(x0, y0), (x1, y1), (x2, y2), (x3, y3)] = quad;
        let dx3 = x0 - x1 + x2 - x3;
        let dy3 = y0 - y1 + y2 - y3;
        if dx3.abs() < 1e-12 && dy3.abs() < 1e-12 {
            // Affine case.
            return Some(Self {
                a11: x1 - x0,
                a21: x2 - x1,
                a31: x0,
                a12: y1 - y0,
                a22: y2 - y1,
                a32: y0,
                a13: 0.0,
                a23: 0.0,
                a33: 1.0,
            });
        }
        let dx1 = x1 - x2;
        let dx2 = x3 - x2;
        let dy1 = y1 - y2;
        let dy2 = y3 - y2;
        let denom = dx1 * dy2 - dx2 * dy1;
        if denom.abs() < 1e-12 {
            return None;
        }
        let a13 = (dx3 * dy2 - dx2 * dy3) / denom;
        let a23 = (dx1 * dy3 - dx3 * dy1) / denom;
        Some(Self {
            a11: x1 - x0 + a13 * x1,
            a21: x3 - x0 + a23 * x3,
            a31: x0,
            a12: y1 - y0 + a13 * y1,
            a22: y3 - y0 + a23 * y3,
            a32: y0,
            a13,
            a23,
            a33: 1.0,
        })
    }

    /// Computes the adjugate (scaled inverse) of this 3×3 matrix.
    pub(crate) fn adjoint(self) -> Self {
        Self {
            a11: self.a22 * self.a33 - self.a23 * self.a32,
            a21: self.a23 * self.a31 - self.a21 * self.a33,
            a31: self.a21 * self.a32 - self.a22 * self.a31,
            a12: self.a13 * self.a32 - self.a12 * self.a33,
            a22: self.a11 * self.a33 - self.a13 * self.a31,
            a32: self.a12 * self.a31 - self.a11 * self.a32,
            a13: self.a12 * self.a23 - self.a13 * self.a22,
            a23: self.a13 * self.a21 - self.a11 * self.a23,
            a33: self.a11 * self.a22 - self.a12 * self.a21,
        }
    }

    /// Multiplies `self * other`.
    pub(crate) fn times(self, other: Self) -> Self {
        Self {
            a11: self.a11 * other.a11 + self.a21 * other.a12 + self.a31 * other.a13,
            a21: self.a11 * other.a21 + self.a21 * other.a22 + self.a31 * other.a23,
            a31: self.a11 * other.a31 + self.a21 * other.a32 + self.a31 * other.a33,
            a12: self.a12 * other.a11 + self.a22 * other.a12 + self.a32 * other.a13,
            a22: self.a12 * other.a21 + self.a22 * other.a22 + self.a32 * other.a23,
            a32: self.a12 * other.a31 + self.a22 * other.a32 + self.a32 * other.a33,
            a13: self.a13 * other.a11 + self.a23 * other.a12 + self.a33 * other.a13,
            a23: self.a13 * other.a21 + self.a23 * other.a22 + self.a33 * other.a23,
            a33: self.a13 * other.a31 + self.a23 * other.a32 + self.a33 * other.a33,
        }
    }

    /// Builds a homography mapping arbitrary quadrilateral `src` (4 corners in clockwise order
    /// TL, TR, BR, BL) to `dst`.
    pub(crate) fn quad_to_quad(src: [(f64, f64); 4], dst: [(f64, f64); 4]) -> Option<Self> {
        let q_to_s = Self::square_to_quad(src)?.adjoint();
        let s_to_q = Self::square_to_quad(dst)?;
        Some(s_to_q.times(q_to_s))
    }

    /// Projects point `(u, v)` through the homography.
    #[inline]
    pub(crate) fn transform(&self, u: f64, v: f64) -> Option<(f64, f64)> {
        let denom = self.a13 * u + self.a23 * v + self.a33;
        if denom.abs() < 1e-12 || !denom.is_finite() {
            return None;
        }
        let x = (self.a11 * u + self.a21 * v + self.a31) / denom;
        let y = (self.a12 * u + self.a22 * v + self.a32) / denom;
        if x.is_finite() && y.is_finite() {
            Some((x, y))
        } else {
            None
        }
    }
}

/// Computes Rec. 601 perceptual luminance from sRGB bytes.
#[inline]
fn rgb_luma(r: u8, g: u8, b: u8) -> u8 {
    ((77_u32 * u32::from(r) + 150_u32 * u32::from(g) + 29_u32 * u32::from(b) + 128) >> 8) as u8
}

/// Estimates paper-relative luminance from CMYK ink channels (`0` = no ink, `255` = full ink).
#[inline]
fn cmyk_luma(c: u8, m: u8, y: u8, k: u8) -> u8 {
    let inv_k = 255_u32 - u32::from(k);
    let r = ((255 - u32::from(c)) * inv_k + 127) / 255;
    let g = ((255 - u32::from(m)) * inv_k + 127) / 255;
    let b = ((255 - u32::from(y)) * inv_k + 127) / 255;
    rgb_luma(r as u8, g as u8, b as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perspective_homography_maps_all_four_corners() {
        let src = [(0.0, 0.0), (21.0, 0.0), (21.0, 21.0), (0.0, 21.0)];
        let dst = [(12.0, 8.0), (96.0, 14.0), (88.0, 102.0), (6.0, 94.0)];
        let h = PerspectiveTransform::quad_to_quad(src, dst).expect("valid homography");
        for (s, d) in src.iter().zip(dst.iter()) {
            let (x, y) = h.transform(s.0, s.1).expect("finite projection");
            assert!(
                (x - d.0).abs() < 1e-6 && (y - d.1).abs() < 1e-6,
                "got ({x}, {y}), want {d:?}"
            );
        }
    }

    #[test]
    fn bit_matrix_rotations_invert_quads() {
        let mut m = BitMatrix::new(10, 6);
        m.set(2, 1, true);
        for rot in [
            SymbolOrientation::Deg0,
            SymbolOrientation::Deg90,
            SymbolOrientation::Deg180,
            SymbolOrientation::Deg270,
        ] {
            let r = m.rotated(rot);
            let mut found = None;
            for y in 0..r.height {
                for x in 0..r.width {
                    if r.get(x, y) {
                        found = Some(Point::new(x as f32 + 0.5, y as f32 + 0.5));
                    }
                }
            }
            let pt = found.expect("set pixel must survive rotation");
            let back = unrotate_point(pt, 10.0, 6.0, rot);
            assert!(
                (back.x - 2.5).abs() < 1e-4 && (back.y - 1.5).abs() < 1e-4,
                "rot {rot:?}: got {back:?}"
            );
        }
    }
}
