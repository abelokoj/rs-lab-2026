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

    /// Converts any [`ImageData`] (1/2/4/8/16-bit, Gray/RGB/CMYK/Lab/Indexed/Other, optional alpha)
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
        let bpc = image.bits_per_component;
        if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
            return Err(BarcodeError::DecodeFailed(format!(
                "unsupported bits per component: {bpc}"
            )));
        }

        for y in 0..h {
            let Some(row) = image.row(y) else {
                continue;
            };
            let dst_row = (y as usize) * (w as usize);
            for x in 0..(w as usize) {
                let raw_sample = |ch: usize| -> u16 {
                    let idx = x * spp + ch;
                    match bpc {
                        1 => {
                            let byte = row.get(idx / 8).copied().unwrap_or(0xFF);
                            u16::from((byte >> (7 - (idx % 8))) & 1)
                        }
                        2 => {
                            let byte = row.get(idx / 4).copied().unwrap_or(0xFF);
                            u16::from((byte >> ((3 - (idx % 4)) * 2)) & 0x03)
                        }
                        4 => {
                            let byte = row.get(idx / 2).copied().unwrap_or(0xFF);
                            u16::from((byte >> ((1 - (idx % 2)) * 4)) & 0x0F)
                        }
                        8 => u16::from(row.get(idx).copied().unwrap_or(255)),
                        _ => {
                            let hi = row.get(idx * 2).copied().unwrap_or(255);
                            let lo = row.get(idx * 2 + 1).copied().unwrap_or(255);
                            u16::from_be_bytes([hi, lo])
                        }
                    }
                };
                let sample = |ch: usize| -> u8 {
                    let raw = raw_sample(ch);
                    match bpc {
                        1 => (raw as u8) * 255,
                        2 => (raw as u8) * 85,
                        4 => (raw as u8) * 17,
                        8 => raw as u8,
                        _ => (raw >> 8) as u8,
                    }
                };
                let base_luma = match &image.model {
                    SampleModel::Gray => sample(0),
                    SampleModel::Rgb => rgb_luma(sample(0), sample(1), sample(2)),
                    SampleModel::Cmyk => cmyk_luma(sample(0), sample(1), sample(2), sample(3)),
                    SampleModel::Lab => sample(0),
                    SampleModel::Indexed { palette } => {
                        let idx = usize::from(raw_sample(0)) * 3;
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

/// Computes clockwise [`SymbolOrientation`] from the top edge vector `ul -> ur`.
pub(crate) fn orientation_from_top_edge(ul: (f64, f64), ur: (f64, f64)) -> SymbolOrientation {
    let angle = (ur.1 - ul.1)
        .atan2(ur.0 - ul.0)
        .to_degrees()
        .rem_euclid(360.0);
    let deg = (angle.round() as i32).rem_euclid(360);
    if deg <= 4 || deg >= 356 {
        SymbolOrientation::Deg0
    } else if (deg - 90).abs() <= 4 {
        SymbolOrientation::Deg90
    } else if (deg - 180).abs() <= 4 {
        SymbolOrientation::Deg180
    } else if (deg - 270).abs() <= 4 {
        SymbolOrientation::Deg270
    } else {
        SymbolOrientation::Angle(deg as i16)
    }
}

/// Flood-fills a 4-connected dark square ring surrounding `(cx, cy)` starting at `(seed_x, seed_y)`
/// and fits its four outer quadrilateral corners in clockwise order.
pub(crate) fn trace_isolated_ring_quad(
    matrix: &BitMatrix,
    seed_x: i32,
    seed_y: i32,
    cx: f64,
    cy: f64,
    max_radius: i32,
    max_pixels: usize,
) -> Option<[(f64, f64); 4]> {
    if !matrix.get_i32(seed_x, seed_y) || max_radius < 3 {
        return None;
    }
    let wx0 = ((cx.round() as i32) - max_radius).max(0);
    let wy0 = ((cy.round() as i32) - max_radius).max(0);
    let wx1 = ((cx.round() as i32) + max_radius + 1).min(matrix.width as i32);
    let wy1 = ((cy.round() as i32) + max_radius + 1).min(matrix.height as i32);
    if seed_x <= wx0 || seed_x + 1 >= wx1 || seed_y <= wy0 || seed_y + 1 >= wy1 {
        return None;
    }
    let ww = (wx1 - wx0) as usize;
    let wh = (wy1 - wy0) as usize;
    let mut visited = vec![false; ww * wh];
    let idx_of = |x: i32, y: i32| ((y - wy0) as usize) * ww + ((x - wx0) as usize);

    let mut queue = Vec::with_capacity(256);
    visited[idx_of(seed_x, seed_y)] = true;
    queue.push((seed_x, seed_y));
    let mut head = 0_usize;
    let (mut min_px, mut min_py) = (seed_x, seed_y);
    let (mut max_px, mut max_py) = (seed_x, seed_y);

    while head < queue.len() {
        let (px, py) = queue[head];
        head += 1;
        if px <= wx0 || px + 1 >= wx1 || py <= wy0 || py + 1 >= wy1 {
            return None;
        }
        min_px = min_px.min(px);
        min_py = min_py.min(py);
        max_px = max_px.max(px);
        max_py = max_py.max(py);
        for (dx, dy) in [(-1_i32, 0), (1, 0), (0, -1_i32), (0, 1)] {
            let nx = px + dx;
            let ny = py + dy;
            if nx >= wx0 && nx < wx1 && ny >= wy0 && ny < wy1 {
                let nidx = idx_of(nx, ny);
                if !visited[nidx] && matrix.get_i32(nx, ny) {
                    visited[nidx] = true;
                    queue.push((nx, ny));
                    if queue.len() > max_pixels {
                        return None;
                    }
                }
            }
        }
    }

    // Center must lie strictly inside the ring's bounding box.
    if !(f64::from(min_px) < cx
        && cx < f64::from(max_px + 1)
        && f64::from(min_py) < cy
        && cy < f64::from(max_py + 1))
    {
        return None;
    }

    // Collect outward-facing pixel-edge midpoints and pixel corners on the outer wall.
    let mut edge_pts = Vec::with_capacity(queue.len() * 2);
    for &(px, py) in &queue {
        let xf = f64::from(px);
        let yf = f64::from(py);
        let top_open = py == wy0 || !visited[idx_of(px, py - 1)];
        let bot_open = py + 1 == wy1 || !visited[idx_of(px, py + 1)];
        let left_open = px == wx0 || !visited[idx_of(px - 1, py)];
        let right_open = px + 1 == wx1 || !visited[idx_of(px + 1, py)];
        if top_open && yf < cy {
            edge_pts.push((xf + 0.5, yf));
            edge_pts.push((xf, yf));
            edge_pts.push((xf + 1.0, yf));
        }
        if bot_open && yf + 1.0 > cy {
            edge_pts.push((xf + 0.5, yf + 1.0));
            edge_pts.push((xf, yf + 1.0));
            edge_pts.push((xf + 1.0, yf + 1.0));
        }
        if left_open && xf < cx {
            edge_pts.push((xf, yf + 0.5));
            edge_pts.push((xf, yf));
            edge_pts.push((xf, yf + 1.0));
        }
        if right_open && xf + 1.0 > cx {
            edge_pts.push((xf + 1.0, yf + 0.5));
            edge_pts.push((xf + 1.0, yf));
            edge_pts.push((xf + 1.0, yf + 1.0));
        }
    }
    fit_quad_from_points(&edge_pts, Some((cx, cy)))
}

/// Extracts the four outer quadrilateral corners (clockwise) of a skewed or rotated dark matrix
/// symbol inside `[x0..x1) x [y0..y1)`.
pub(crate) fn region_outer_quad_corners(
    matrix: &BitMatrix,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Option<[(f64, f64); 4]> {
    let x1 = x1.min(matrix.width);
    let y1 = y1.min(matrix.height);
    if x1 <= x0 + 4 || y1 <= y0 + 4 {
        return None;
    }
    let mut pts = Vec::with_capacity(((x1 - x0) + (y1 - y0)) as usize * 4);
    for y in y0..y1 {
        let mut first_x = None;
        let mut last_x = 0_u32;
        for x in x0..x1 {
            if matrix.get(x, y) {
                if first_x.is_none() {
                    first_x = Some(x);
                }
                last_x = x;
            }
        }
        if let Some(fx) = first_x {
            let yf = f64::from(y);
            let fxf = f64::from(fx);
            let lxf = f64::from(last_x) + 1.0;
            pts.push((fxf, yf));
            pts.push((fxf, yf + 0.5));
            pts.push((fxf, yf + 1.0));
            pts.push((lxf, yf));
            pts.push((lxf, yf + 0.5));
            pts.push((lxf, yf + 1.0));
        }
    }
    for x in x0..x1 {
        let mut first_y = None;
        let mut last_y = 0_u32;
        for y in y0..y1 {
            if matrix.get(x, y) {
                if first_y.is_none() {
                    first_y = Some(y);
                }
                last_y = y;
            }
        }
        if let Some(fy) = first_y {
            let xf = f64::from(x);
            let fyf = f64::from(fy);
            let lyf = f64::from(last_y) + 1.0;
            pts.push((xf, fyf));
            pts.push((xf + 0.5, fyf));
            pts.push((xf + 1.0, fyf));
            pts.push((xf, lyf));
            pts.push((xf + 0.5, lyf));
            pts.push((xf + 1.0, lyf));
        }
    }
    fit_quad_from_points(&pts, None)
}

/// Fits a clockwise four-corner convex quadrilateral to `points` via 2D convex hull + orthogonal
/// least-squares edge line intersection.
pub(crate) fn fit_quad_from_points(
    points: &[(f64, f64)],
    known_center: Option<(f64, f64)>,
) -> Option<[(f64, f64); 4]> {
    if points.len() < 8 {
        return None;
    }
    let hull = convex_hull(points);
    if hull.len() < 4 {
        return None;
    }
    let (cx, cy) = known_center.unwrap_or_else(|| {
        let n = hull.len() as f64;
        let sx: f64 = hull.iter().map(|p| p.0).sum();
        let sy: f64 = hull.iter().map(|p| p.1).sum();
        (sx / n, sy / n)
    });

    // 1. Farthest hull vertex from center -> p0, farthest from p0 -> p2 (diagonal),
    //    and extremes perpendicular to p0->p2 -> p1 (clockwise) and p3 (counter-clockwise).
    let p0 = *hull.iter().max_by(|a, b| {
        let da = (a.0 - cx).powi(2) + (a.1 - cy).powi(2);
        let db = (b.0 - cx).powi(2) + (b.1 - cy).powi(2);
        da.total_cmp(&db)
    })?;
    let p2 = *hull.iter().max_by(|a, b| {
        let da = (a.0 - p0.0).powi(2) + (a.1 - p0.1).powi(2);
        let db = (b.0 - p0.0).powi(2) + (b.1 - p0.1).powi(2);
        da.total_cmp(&db)
    })?;
    let dx = p2.0 - p0.0;
    let dy = p2.1 - p0.1;
    let diag = dx.hypot(dy);
    if diag < 4.0 {
        return None;
    }

    let mut min_cross = f64::INFINITY;
    let mut max_cross = f64::NEG_INFINITY;
    let mut p1 = p0;
    let mut p3 = p0;
    for &q in &hull {
        // In screen coords (x right, y down), clockwise vertex between p0 and p2 has cross < 0.
        let cross = dx * (q.1 - p0.1) - dy * (q.0 - p0.0);
        if cross < min_cross {
            min_cross = cross;
            p1 = q;
        }
        if cross > max_cross {
            max_cross = cross;
            p3 = q;
        }
    }
    if min_cross > -diag * 1.5 || max_cross < diag * 1.5 {
        return None;
    }
    let init = [p0, p1, p2, p3];

    // 2. Sample points uniformly along the 2D convex hull perimeter so alternating timing gaps
    //    (e.g. Data Matrix top/right borders) never leak interior pixels into the edge fits, and
    //    exclude 16% near each initial vertex so a missing 1x1 corner module does not skew lines.
    let mut hull_samples = Vec::with_capacity(256);
    for idx in 0..hull.len() {
        let a = hull[idx];
        let b = hull[(idx + 1) % hull.len()];
        let seg_len = (b.0 - a.0).hypot(b.1 - a.1);
        let steps = (seg_len.ceil() as usize).max(1);
        for s in 0..steps {
            let t = (s as f64 + 0.5) / (steps as f64);
            hull_samples.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
        }
    }

    let mut side_pts: [Vec<(f64, f64)>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let side_lens: [f64; 4] = std::array::from_fn(|e| {
        let a = init[e];
        let b = init[(e + 1) % 4];
        (b.0 - a.0).hypot(b.1 - a.1)
    });
    if side_lens.iter().any(|&l| l < 3.0) {
        return None;
    }

    let max_perp = (diag * 0.08).max(2.5);
    for &q in &hull_samples {
        let mut best_e = None;
        let mut best_d = max_perp;
        for e in 0..4 {
            let a = init[e];
            let b = init[(e + 1) % 4];
            let slen = side_lens[e];
            let ux = (b.0 - a.0) / slen;
            let uy = (b.1 - a.1) / slen;
            let proj = (q.0 - a.0) * ux + (q.1 - a.1) * uy;
            if proj < slen * 0.16 || proj > slen * 0.84 {
                continue;
            }
            let perp = ((q.0 - a.0) * uy - (q.1 - a.1) * ux).abs();
            if perp < best_d {
                best_d = perp;
                best_e = Some(e);
            }
        }
        if let Some(e) = best_e {
            side_pts[e].push(q);
        }
    }

    let mut refined = init;
    if side_pts.iter().all(|v| v.len() >= 3) {
        let lines: [Option<(f64, f64, f64)>; 4] =
            std::array::from_fn(|e| fit_line_orthogonal(&side_pts[e]));
        if let [Some(l0), Some(l1), Some(l2), Some(l3)] = lines
            && let (Some(c0), Some(c1), Some(c2), Some(c3)) = (
                intersect_lines(l3, l0),
                intersect_lines(l0, l1),
                intersect_lines(l1, l2),
                intersect_lines(l2, l3),
            )
        {
            let cand = [c0, c1, c2, c3];
            let tol = (diag * 0.25).max(3.5);
            let sane = cand
                .iter()
                .zip(init.iter())
                .all(|(c, p)| (c.0 - p.0).hypot(c.1 - p.1) <= tol);
            if sane {
                refined = cand;
            }
        }
    }

    // Rotate cyclic order so index 0 is the top-left-most corner (minimum x + y).
    let mut start = 0_usize;
    for i in 1..4 {
        if refined[i].0 + refined[i].1 < refined[start].0 + refined[start].1 {
            start = i;
        }
    }
    Some([
        refined[start],
        refined[(start + 1) % 4],
        refined[(start + 2) % 4],
        refined[(start + 3) % 4],
    ])
}

/// Andrew's monotone-chain 2D convex hull in counter-clockwise / lexicographic order.
fn convex_hull(points: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut sorted: Vec<(f64, f64)> = points.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    sorted.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6);
    if sorted.len() <= 2 {
        return sorted;
    }
    let cross = |o: (f64, f64), a: (f64, f64), b: (f64, f64)| -> f64 {
        (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
    };
    let mut lower: Vec<(f64, f64)> = Vec::with_capacity(sorted.len());
    for &p in &sorted {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<(f64, f64)> = Vec::with_capacity(sorted.len());
    for &p in sorted.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Fits line `a*x + b*y + c = 0` (`a^2 + b^2 = 1`) minimizing orthogonal squared distances.
fn fit_line_orthogonal(pts: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    if pts.len() < 2 {
        return None;
    }
    let n = pts.len() as f64;
    let mx = pts.iter().map(|p| p.0).sum::<f64>() / n;
    let my = pts.iter().map(|p| p.1).sum::<f64>() / n;
    let mut sxx = 0.0_f64;
    let mut sxy = 0.0_f64;
    let mut syy = 0.0_f64;
    for &(x, y) in pts {
        let dx = x - mx;
        let dy = y - my;
        sxx += dx * dx;
        sxy += dx * dy;
        syy += dy * dy;
    }
    // Smallest-eigenvalue eigenvector of [[sxx, sxy], [sxy, syy]] is the line normal (a, b).
    let trace = sxx + syy;
    if trace < 1e-9 {
        return None;
    }
    let diff = sxx - syy;
    let disc = (diff * diff + 4.0 * sxy * sxy).sqrt();
    let lambda_min = 0.5 * (trace - disc);
    let (nx, ny) = if sxy.abs() > 1e-9 {
        (sxy, lambda_min - sxx)
    } else if sxx <= syy {
        (1.0, 0.0)
    } else {
        (0.0, 1.0)
    };
    let norm = nx.hypot(ny);
    if norm < 1e-12 {
        return None;
    }
    let a = nx / norm;
    let b = ny / norm;
    let c = -(a * mx + b * my);
    Some((a, b, c))
}

fn intersect_lines(l1: (f64, f64, f64), l2: (f64, f64, f64)) -> Option<(f64, f64)> {
    let det = l1.0 * l2.1 - l2.0 * l1.1;
    if det.abs() < 1e-9 {
        return None;
    }
    let x = (l1.1 * l2.2 - l2.1 * l1.2) / det;
    let y = (l2.0 * l1.2 - l1.0 * l2.2) / det;
    (x.is_finite() && y.is_finite()).then_some((x, y))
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
pub(crate) fn rotate_pixmap_for_test(pixmap: &Pixmap, degrees_cw: f64) -> Pixmap {
    use rupdf_core::IntRect;
    use rupdf_render::{PixelFormat, Samples};

    let sw = pixmap.width() as i32;
    let sh = pixmap.height() as i32;
    let rad = degrees_cw.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let diag = ((sw as f64).hypot(sh as f64).ceil() as i32) + 24;
    let dw = diag;
    let dh = diag;
    let scx = f64::from(sw) * 0.5;
    let scy = f64::from(sh) * 0.5;
    let dcx = f64::from(dw) * 0.5;
    let dcy = f64::from(dh) * 0.5;
    let ch = pixmap.channels();
    let area = pixmap.area();
    let mut out = vec![255_u8; (dw as usize) * (dh as usize) * 3];

    for dy in 0..dh {
        for dx in 0..dw {
            let rx = (f64::from(dx) + 0.5) - dcx;
            let ry = (f64::from(dy) + 0.5) - dcy;
            // Inverse clockwise rotation maps destination back to source.
            let sx = (rx * cos_a + ry * sin_a + scx).floor() as i32;
            let sy = (-rx * sin_a + ry * cos_a + scy).floor() as i32;
            if sx >= 0
                && sx < sw
                && sy >= 0
                && sy < sh
                && let Some(src_row) = pixmap.row_8(area.y0 + sy)
            {
                let sbase = (sx as usize) * ch;
                let dbase = ((dy as usize) * (dw as usize) + (dx as usize)) * 3;
                out[dbase] = src_row[sbase];
                out[dbase + 1] = src_row.get(sbase + 1).copied().unwrap_or(src_row[sbase]);
                out[dbase + 2] = src_row.get(sbase + 2).copied().unwrap_or(src_row[sbase]);
            }
        }
    }
    Pixmap::from_samples(
        IntRect::new(0, 0, dw, dh),
        PixelFormat::new(ColorSpace::device_rgb()),
        (dw as usize) * 3,
        Samples::Eight(out),
    )
    .expect("valid rotated test pixmap")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BarcodeFormat, DecodeOptions, EncodeOptions, decode_image, encode};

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

    #[test]
    fn one_bit_indexed_inverted_palette_image_decodes_cleanly() {
        // BAR-17 regression: 1-bit ImageData with inverted palette (index 0 = white, index 1 = black)
        // must evaluate palette luminance instead of hardcoding 0=black, 1=white.
        let sym = encode(
            BarcodeFormat::QrCode,
            "PALETTE-1BIT-ISO",
            &EncodeOptions::default(),
        )
        .expect("encode QR");
        let rgb_img = sym.to_image_data(4).expect("rasterize QR");
        let w = rgb_img.width as usize;
        let h = rgb_img.height as usize;
        let stride_1bit = w.div_ceil(8);
        let mut packed = vec![0_u8; stride_1bit * h];
        for y in 0..h {
            let row = rgb_img.row(y as u32).expect("row");
            for x in 0..w {
                let is_dark = row[x * 3] < 128;
                // Inverted palette: index 1 = dark, index 0 = white.
                if is_dark {
                    packed[y * stride_1bit + (x / 8)] |= 1 << (7 - (x % 8));
                }
            }
        }
        let indexed = ImageData {
            width: rgb_img.width,
            height: rgb_img.height,
            bits_per_component: 1,
            model: SampleModel::Indexed {
                palette: vec![255_u8, 255, 255, 0, 0, 0].into(),
            },
            alpha: AlphaMode::None,
            stride: stride_1bit,
            data: packed,
            icc: None,
            dpi: None,
            orientation: 1,
        };
        let dec_opts = DecodeOptions {
            effort: crate::ScanEffort::Fast,
            ..Default::default()
        };
        let found = decode_image(&indexed, &dec_opts).expect("decode 1-bit indexed");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "PALETTE-1BIT-ISO");
    }
}
