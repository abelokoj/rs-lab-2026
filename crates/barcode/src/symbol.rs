//! Encoded barcode symbols and raster, vector [`DisplayList`], and SVG output.

use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::ColorSpace;
use rupdf_core::{IntRect, Limits, Matrix, Path, PathSegment, Point, Rect};
use rupdf_display::{DisplayList, Event, FillRule};
use rupdf_render::{PixelFormat, Pixmap, Samples};

use crate::hri::{GLYPH_ADVANCE, GLYPH_H, GLYPH_W, append_hri_path, glyph_rows};
use crate::{BarcodeColor, BarcodeError, BarcodeFormat, EccLevel, EncodeOptions, HriMode};

/// Geometric layout of modules inside a [`BarcodeSymbol`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolGeometry {
    /// Square grid modules (QR, Micro QR, `rMQR`, Data Matrix, Aztec, stacked codes).
    SquareModules,
    /// Vertical bars for 1D linear symbologies.
    LinearBars {
        /// Bar height in module units.
        bar_height_modules: u32,
    },
    /// Staggered close-packed hexagonal grid with central concentric bullseye (`MaxiCode`).
    Hexagonal {
        /// Number of staggered hexagonal rows (33 for ISO/IEC 16023).
        rows: u32,
        /// Number of columns per row (30 for ISO/IEC 16023).
        cols: u32,
    },
}

/// An encoded barcode ready for inspection or rendering to a [`Pixmap`], [`ImageData`],
/// vector [`DisplayList`], or SVG document.
#[derive(Debug, Clone, PartialEq)]
pub struct BarcodeSymbol {
    format: BarcodeFormat,
    width: u32,
    height: u32,
    quiet_zone: u32,
    geometry: SymbolGeometry,
    modules: Vec<u8>,
    payload_text: String,
    ecc_level: Option<EccLevel>,
    version: Option<String>,
    foreground: BarcodeColor,
    background: BarcodeColor,
    module_size: u32,
    hri: HriMode,
    limits: Limits,
}

/// Vertical HRI band height in module units when [`HriMode::Below`] or [`HriMode::Above`] is active.
const HRI_BAND_MODULES: u32 = 10;

impl BarcodeSymbol {
    /// Constructs a validated symbol from encoder output and options.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor taking all validated symbol fields"
    )]
    pub(crate) fn new(
        format: BarcodeFormat,
        width: u32,
        height: u32,
        geometry: SymbolGeometry,
        modules: Vec<u8>,
        payload_text: String,
        ecc_level: Option<EccLevel>,
        version: Option<String>,
        options: &EncodeOptions,
    ) -> Result<Self, BarcodeError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .ok_or(BarcodeError::LimitExceeded("symbol dimensions"))?;
        if width == 0 || height == 0 || modules.len() != expected {
            return Err(BarcodeError::InvalidOptions(String::from(
                "encoded module buffer does not match symbol dimensions",
            )));
        }
        let quiet_zone = options
            .quiet_zone
            .unwrap_or_else(|| format.default_quiet_zone());
        Ok(Self {
            format,
            width,
            height,
            quiet_zone,
            geometry,
            modules,
            payload_text,
            ecc_level,
            version,
            foreground: options.foreground.clone(),
            background: options.background.clone(),
            module_size: options.module_size.max(1),
            hri: options.hri,
            limits: options.limits,
        })
    }

    /// Returns the symbology format.
    #[must_use]
    pub const fn format(&self) -> BarcodeFormat {
        self.format
    }

    /// Returns the symbol width in modules, excluding quiet zones.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Returns the symbol height in modules, excluding quiet zones.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the quiet zone width in modules on each side.
    #[must_use]
    pub const fn quiet_zone(&self) -> u32 {
        self.quiet_zone
    }

    /// Returns total width in modules including quiet zones on left and right.
    #[must_use]
    pub const fn total_width(&self) -> u32 {
        self.width.saturating_add(self.quiet_zone.saturating_mul(2))
    }

    /// Returns total height in modules including quiet zones and optional HRI band.
    #[must_use]
    pub const fn total_height(&self) -> u32 {
        let base_h = match self.geometry {
            SymbolGeometry::LinearBars { bar_height_modules } => {
                if self.height <= 1 {
                    bar_height_modules
                } else {
                    self.height
                }
            }
            SymbolGeometry::SquareModules | SymbolGeometry::Hexagonal { .. } => self.height,
        };
        let hri_extra = match self.hri {
            HriMode::None => 0,
            HriMode::Below | HriMode::Above => HRI_BAND_MODULES,
        };
        base_h
            .saturating_add(self.quiet_zone.saturating_mul(2))
            .saturating_add(hri_extra)
    }

    /// Returns the module geometry descriptor.
    #[must_use]
    pub const fn geometry(&self) -> SymbolGeometry {
        self.geometry
    }

    /// Returns `true` if the module at `(x, y)` is dark (`1`), or `false` if light or out of bounds.
    #[must_use]
    pub fn module(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.modules
            .get((y as usize) * (self.width as usize) + (x as usize))
            .is_some_and(|&v| v != 0)
    }

    /// Returns the raw row-major module slice (`1` = dark, `0` = light).
    #[must_use]
    pub fn modules(&self) -> &[u8] {
        &self.modules
    }

    /// Returns the canonical human-readable payload string.
    #[must_use]
    pub fn payload_text(&self) -> &str {
        &self.payload_text
    }

    /// Returns the effective error correction level, if applicable.
    #[must_use]
    pub const fn ecc_level(&self) -> Option<EccLevel> {
        self.ecc_level
    }

    /// Returns the version or size identifier (e.g., `"V1"`, `"M3"`, `"16x16"`).
    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// Renders this symbol as a crisp 8-bit sRGB [`Pixmap`] at `scale` pixels per module.
    ///
    /// Pass `0` to use the `module_size` stored from [`EncodeOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`BarcodeError::LimitExceeded`] if the pixel buffer exceeds `limits.max_bitmap`,
    /// or [`BarcodeError::Pixmap`] if pixmap creation fails.
    pub fn to_pixmap(&self, scale: u32) -> Result<Pixmap, BarcodeError> {
        let scale = if scale == 0 { self.module_size } else { scale };
        let (pw, ph, rgb) = self.rasterize_rgb(scale)?;
        let area = IntRect::new(0, 0, pw as i32, ph as i32);
        let format = PixelFormat::new(ColorSpace::device_rgb());
        let stride = (pw as usize) * 3;
        Ok(Pixmap::from_samples(
            area,
            format,
            stride,
            Samples::Eight(rgb),
        )?)
    }

    /// Renders this symbol as an 8-bit sRGB [`ImageData`] at `scale` pixels per module.
    ///
    /// Pass `0` to use the `module_size` stored from [`EncodeOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`BarcodeError::LimitExceeded`] if the pixel buffer exceeds `limits.max_bitmap`.
    pub fn to_image_data(&self, scale: u32) -> Result<ImageData, BarcodeError> {
        let scale = if scale == 0 { self.module_size } else { scale };
        let (pw, ph, rgb) = self.rasterize_rgb(scale)?;
        Ok(ImageData {
            width: pw,
            height: ph,
            bits_per_component: 8,
            model: SampleModel::Rgb,
            alpha: AlphaMode::None,
            stride: (pw as usize) * 3,
            data: rgb,
            icc: None,
            dpi: Some((300.0, 300.0)),
            orientation: 1,
        })
    }

    /// Builds a resolution-independent vector [`DisplayList`] placing this symbol inside `rect`.
    ///
    /// Adjacent dark modules along each row are merged into minimal rectangles; `MaxiCode` emits
    /// true six-vertex hexagonal polygons and cubic-Bezier circular bullseye rings.
    #[must_use]
    pub fn to_display_list(&self, rect: Rect) -> DisplayList {
        let mut builder = DisplayList::builder(rect);
        if rect.is_empty() {
            return builder.finish();
        }
        // 1. Background rectangle.
        let mut bg_path = Path::new();
        bg_path.rect(rect);
        builder.push(Event::FillPath {
            path: Arc::new(bg_path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: self.background.to_paint(),
        });

        let tw = self.total_width() as f32;
        let th = self.total_height() as f32;
        let sx = rect.width() / tw.max(1.0);
        let sy = rect.height() / th.max(1.0);
        let qz = self.quiet_zone as f32;
        let hri_top = match self.hri {
            HriMode::Above => HRI_BAND_MODULES as f32,
            HriMode::None | HriMode::Below => 0.0,
        };
        let sym_x0 = rect.x0 + qz * sx;
        let sym_y0 = rect.y0 + (qz + hri_top) * sy;

        let mut fg_path = Path::new();
        match self.geometry {
            SymbolGeometry::LinearBars { bar_height_modules } if self.height == 1 => {
                let bar_h = (bar_height_modules as f32) * sy;
                self.append_row_runs(&mut fg_path, 0, sym_x0, sym_y0, sx, bar_h);
            }
            SymbolGeometry::SquareModules | SymbolGeometry::LinearBars { .. } => {
                for y in 0..self.height {
                    let y0 = sym_y0 + (y as f32) * sy;
                    self.append_row_runs(&mut fg_path, y, sym_x0, y0, sx, sy);
                }
            }
            SymbolGeometry::Hexagonal { rows, cols } => {
                self.append_hex_grid(
                    &mut fg_path,
                    rows,
                    cols,
                    Point::new(sym_x0, sym_y0),
                    (sx, sy),
                );
            }
        }

        // Optional vector HRI text.
        match self.hri {
            HriMode::None => {}
            HriMode::Above => {
                let band = Rect::new(
                    sym_x0,
                    rect.y0 + qz * sy,
                    rect.x1 - qz * sx,
                    rect.y0 + (qz + HRI_BAND_MODULES as f32) * sy,
                );
                append_hri_path(&mut fg_path, &self.payload_text, band);
            }
            HriMode::Below => {
                let band = Rect::new(
                    sym_x0,
                    rect.y1 - (qz + HRI_BAND_MODULES as f32) * sy,
                    rect.x1 - qz * sx,
                    rect.y1 - qz * sy,
                );
                append_hri_path(&mut fg_path, &self.payload_text, band);
            }
        }

        if !fg_path.is_empty() {
            builder.push(Event::FillPath {
                path: Arc::new(fg_path),
                rule: FillRule::EvenOdd,
                transform: Matrix::IDENTITY,
                paint: self.foreground.to_paint(),
            });
        }
        builder.finish()
    }

    /// Exports this symbol as a standalone SVG string sized at `module_px` pixels per module.
    #[must_use]
    pub fn to_svg(&self, module_px: f32) -> String {
        let unit = if module_px.is_finite() && module_px > 0.0 {
            module_px
        } else {
            self.module_size as f32
        };
        let total_w = (self.total_width() as f32) * unit;
        let total_h = (self.total_height() as f32) * unit;
        let fg = self.foreground.to_rgba8();
        let bg = self.background.to_rgba8();
        let fg_hex = format!("#{:02x}{:02x}{:02x}", fg.r, fg.g, fg.b);
        let bg_hex = format!("#{:02x}{:02x}{:02x}", bg.r, bg.g, bg.b);

        let mut svg = String::with_capacity(1024);
        let _ = writeln!(
            svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {total_w:.2} {total_h:.2}\" width=\"{total_w:.2}\" height=\"{total_h:.2}\">"
        );
        let _ = writeln!(
            svg,
            "  <rect width=\"{total_w:.2}\" height=\"{total_h:.2}\" fill=\"{bg_hex}\"/>"
        );
        let list = self.to_display_list(Rect::new(0.0, 0.0, total_w, total_h));
        let mut d = String::new();
        for event in list.events() {
            if let Event::FillPath { path, .. } = event {
                // Skip the background rectangle (first event).
                if d.is_empty() && path.segments().len() == 5 {
                    let b = path.bounds();
                    if (b.width() - total_w).abs() < 1e-3 && (b.height() - total_h).abs() < 1e-3 {
                        continue;
                    }
                }
                for seg in path.segments() {
                    match *seg {
                        PathSegment::MoveTo(p) => {
                            let _ = write!(d, "M{:.2} {:.2}", p.x, p.y);
                        }
                        PathSegment::LineTo(p) => {
                            let _ = write!(d, "L{:.2} {:.2}", p.x, p.y);
                        }
                        PathSegment::CurveTo(c1, c2, end) => {
                            let _ = write!(
                                d,
                                "C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2}",
                                c1.x, c1.y, c2.x, c2.y, end.x, end.y
                            );
                        }
                        PathSegment::Close => {
                            d.push('Z');
                        }
                    }
                }
            }
        }
        if !d.is_empty() {
            let _ = writeln!(
                svg,
                "  <path fill=\"{fg_hex}\" fill-rule=\"evenodd\" d=\"{d}\"/>"
            );
        }
        svg.push_str("</svg>\n");
        svg
    }

    fn append_row_runs(&self, path: &mut Path, y: u32, x0: f32, y0: f32, sx: f32, row_h: f32) {
        let mut x = 0_u32;
        while x < self.width {
            if self.module(x, y) {
                let start = x;
                while x < self.width && self.module(x, y) {
                    x += 1;
                }
                path.rect(Rect::new(
                    x0 + (start as f32) * sx,
                    y0,
                    x0 + (x as f32) * sx,
                    y0 + row_h,
                ));
            } else {
                x += 1;
            }
        }
    }

    fn append_hex_grid(
        &self,
        path: &mut Path,
        rows: u32,
        cols: u32,
        origin: Point,
        scale: (f32, f32),
    ) {
        let (sym_x0, sym_y0) = (origin.x, origin.y);
        let (sx, sy) = scale;
        let row_pitch = sy * 0.88;
        let y_base = sym_y0 + (rows as f32) * 0.5 * (sy - row_pitch);
        // Pointy-top hexagons for MaxiCode (33 rows x 30 cols; odd rows shifted +0.5 col).
        let rx = sx * 0.48;
        let ry = row_pitch * 0.56;
        for r in 0..rows.min(self.height) {
            let row_cols = if r % 2 == 1 {
                cols.saturating_sub(1)
            } else {
                cols
            };
            let shift = if r % 2 == 1 { 0.5 } else { 0.0 };
            for c in 0..row_cols.min(self.width) {
                if !self.module(c, r) {
                    continue;
                }
                let cx = sym_x0 + (c as f32 + 0.5 + shift) * sx;
                let cy = y_base + (r as f32 + 0.5) * row_pitch;
                path.move_to(Point::new(cx, cy - ry))
                    .line_to(Point::new(cx + rx, cy - ry * 0.5))
                    .line_to(Point::new(cx + rx, cy + ry * 0.5))
                    .line_to(Point::new(cx, cy + ry))
                    .line_to(Point::new(cx - rx, cy + ry * 0.5))
                    .line_to(Point::new(cx - rx, cy - ry * 0.5))
                    .close();
            }
        }
        // Central 3-ring MaxiCode concentric bullseye (even-odd filled rings).
        let cx = sym_x0 + 14.25 * sx;
        let cy = sym_y0 + (rows as f32) * 0.5 * sy;
        for &(r_outer, r_inner) in &[
            (4.28_f32, 3.56_f32),
            (2.85_f32, 2.13_f32),
            (1.42_f32, 0.70_f32),
        ] {
            append_circle(path, cx, cy, r_outer * sx, r_outer * sy);
            append_circle(path, cx, cy, r_inner * sx, r_inner * sy);
        }
    }

    fn rasterize_rgb(&self, scale: u32) -> Result<(u32, u32, Vec<u8>), BarcodeError> {
        let tw = self.total_width();
        let th = self.total_height();
        let pw = tw
            .checked_mul(scale)
            .ok_or(BarcodeError::LimitExceeded("bitmap dimensions"))?;
        let ph = th
            .checked_mul(scale)
            .ok_or(BarcodeError::LimitExceeded("bitmap dimensions"))?;
        let byte_len = (pw as usize)
            .checked_mul(ph as usize)
            .and_then(|px| px.checked_mul(3))
            .ok_or(BarcodeError::LimitExceeded("bitmap memory"))?;
        if byte_len > self.limits.max_bitmap || pw > i32::MAX as u32 || ph > i32::MAX as u32 {
            return Err(BarcodeError::LimitExceeded("bitmap memory"));
        }

        let fg = self.foreground.to_rgba8();
        let bg = self.background.to_rgba8();
        let mut buf = vec![0_u8; byte_len];
        for px in buf.as_chunks_mut::<3>().0 {
            px[0] = bg.r;
            px[1] = bg.g;
            px[2] = bg.b;
        }

        let qz = self.quiet_zone;
        let hri_top = match self.hri {
            HriMode::Above => HRI_BAND_MODULES,
            HriMode::None | HriMode::Below => 0,
        };
        let ox = qz * scale;
        let oy = (qz + hri_top) * scale;

        let mut canvas = RgbCanvas {
            buf: &mut buf,
            width: pw,
            height: ph,
        };
        let fg_rgb = [fg.r, fg.g, fg.b];

        match self.geometry {
            SymbolGeometry::LinearBars { bar_height_modules } if self.height == 1 => {
                let bar_px_h = bar_height_modules * scale;
                for mx in 0..self.width {
                    if !self.module(mx, 0) {
                        continue;
                    }
                    canvas.fill_rect(ox + mx * scale, oy, scale, bar_px_h, fg_rgb);
                }
            }
            SymbolGeometry::SquareModules | SymbolGeometry::LinearBars { .. } => {
                for my in 0..self.height {
                    for mx in 0..self.width {
                        if !self.module(mx, my) {
                            continue;
                        }
                        canvas.fill_rect(ox + mx * scale, oy + my * scale, scale, scale, fg_rgb);
                    }
                }
            }
            SymbolGeometry::Hexagonal { rows, cols } => {
                let s = scale as f32;
                let row_pitch = s * 0.88;
                let y_base = oy as f32 + (rows as f32) * 0.5 * (s - row_pitch);
                let rx = s * 0.48;
                let ry = row_pitch * 0.56;
                for r in 0..rows.min(self.height) {
                    let row_cols = if r % 2 == 1 {
                        cols.saturating_sub(1)
                    } else {
                        cols
                    };
                    let shift = if r % 2 == 1 { 0.5 } else { 0.0 };
                    for c in 0..row_cols.min(self.width) {
                        if !self.module(c, r) {
                            continue;
                        }
                        let cx = ox as f32 + (c as f32 + 0.5 + shift) * s;
                        let cy = y_base + (r as f32 + 0.5) * row_pitch;
                        canvas.fill_hex(cx, cy, rx, ry, fg_rgb);
                    }
                }
                // Bullseye concentric rings centered at ISO/IEC 16023 finder origin.
                let cx = ox as f32 + 14.25 * s;
                let cy = oy as f32 + (rows as f32) * 0.5 * s;
                let max_r = (4.35 * s).ceil() as i32;
                let y0 = ((cy as i32) - max_r).max(0) as u32;
                let y1 = ((cy as i32) + max_r).min(ph as i32 - 1).max(0) as u32;
                let x0 = ((cx as i32) - max_r).max(0) as u32;
                let x1 = ((cx as i32) + max_r).min(pw as i32 - 1).max(0) as u32;
                let bg_rgb = [bg.r, bg.g, bg.b];
                for py in y0..=y1 {
                    for px in x0..=x1 {
                        let dx = (px as f32 + 0.5 - cx) / s;
                        let dy = (py as f32 + 0.5 - cy) / s;
                        let dist = dx.hypot(dy);
                        if dist <= 4.28 {
                            let dark = (3.56..=4.28).contains(&dist)
                                || (2.13..=2.85).contains(&dist)
                                || (0.70..=1.42).contains(&dist);
                            canvas.set_pixel(px, py, if dark { fg_rgb } else { bg_rgb });
                        }
                    }
                }
            }
        }

        // Rasterize HRI text if requested.
        if self.hri != HriMode::None {
            let band_y = match self.hri {
                HriMode::Above => qz * scale,
                HriMode::Below => (th - qz - HRI_BAND_MODULES) * scale,
                HriMode::None => 0,
            };
            let band_w = self.width * scale;
            let band_h = HRI_BAND_MODULES * scale;
            canvas.draw_hri(ox, band_y, band_w, band_h, &self.payload_text, fg_rgb);
        }

        Ok((pw, ph, buf))
    }
}

struct RgbCanvas<'a> {
    buf: &'a mut [u8],
    width: u32,
    height: u32,
}

impl RgbCanvas<'_> {
    #[inline]
    fn set_pixel(&mut self, x: u32, y: u32, rgb: [u8; 3]) {
        if x < self.width && y < self.height {
            let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 3;
            if let Some(dst) = self.buf.get_mut(idx..idx + 3) {
                dst.copy_from_slice(&rgb);
            }
        }
    }

    fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, rgb: [u8; 3]) {
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        for py in y..y1 {
            let row_start = (py as usize) * (self.width as usize) * 3;
            for px in x..x1 {
                let idx = row_start + (px as usize) * 3;
                if let Some(dst) = self.buf.get_mut(idx..idx + 3) {
                    dst.copy_from_slice(&rgb);
                }
            }
        }
    }

    fn fill_hex(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, rgb: [u8; 3]) {
        let x0 = (cx - rx).floor().max(0.0) as u32;
        let x1 = (cx + rx).ceil().min(self.width as f32) as u32;
        let y0 = (cy - ry).floor().max(0.0) as u32;
        let y1 = (cy + ry).ceil().min(self.height as f32) as u32;
        for py in y0..y1 {
            let dy = ((py as f32) + 0.5 - cy).abs() / ry.max(1e-4);
            if dy > 1.0 {
                continue;
            }
            let max_dx = if dy <= 0.5 { 1.0 } else { 2.0 * (1.0 - dy) };
            for px in x0..x1 {
                let dx = ((px as f32) + 0.5 - cx).abs() / rx.max(1e-4);
                if dx <= max_dx {
                    self.set_pixel(px, py, rgb);
                }
            }
        }
    }

    fn draw_hri(&mut self, x0: u32, y0: u32, band_w: u32, band_h: u32, text: &str, rgb: [u8; 3]) {
        let chars: Vec<char> = text
            .chars()
            .filter(|ch| ch.is_ascii() && !ch.is_ascii_control())
            .take(64)
            .collect();
        if chars.is_empty() || band_w == 0 || band_h == 0 {
            return;
        }
        let total_units = (chars.len() as u32) * GLYPH_ADVANCE - 1;
        let cell = (band_w / total_units.max(1))
            .min((band_h * 4 / 5) / GLYPH_H)
            .max(1);
        let draw_w = total_units * cell;
        let draw_h = GLYPH_H * cell;
        let start_x = x0 + band_w.saturating_sub(draw_w) / 2;
        let start_y = y0 + band_h.saturating_sub(draw_h) / 2;
        for (idx, ch) in chars.into_iter().enumerate() {
            let gx = start_x + (idx as u32) * GLYPH_ADVANCE * cell;
            let rows = glyph_rows(ch);
            for (ry, &bits) in rows.iter().enumerate() {
                for rx in 0..GLYPH_W {
                    if ((bits >> (GLYPH_W - 1 - rx)) & 1) != 0 {
                        self.fill_rect(
                            gx + rx * cell,
                            start_y + (ry as u32) * cell,
                            cell,
                            cell,
                            rgb,
                        );
                    }
                }
            }
        }
    }
}

/// Appends an ellipse approximated by 4 cubic Bezier quadrants to `path`.
fn append_circle(path: &mut Path, cx: f32, cy: f32, rx: f32, ry: f32) {
    // 4/3 * (sqrt(2) - 1)
    const KAPPA: f32 = 0.552_284_8;
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    path.move_to(Point::new(cx + rx, cy))
        .curve_to(
            Point::new(cx + rx, cy + ky),
            Point::new(cx + kx, cy + ry),
            Point::new(cx, cy + ry),
        )
        .curve_to(
            Point::new(cx - kx, cy + ry),
            Point::new(cx - rx, cy + ky),
            Point::new(cx - rx, cy),
        )
        .curve_to(
            Point::new(cx - rx, cy - ky),
            Point::new(cx - kx, cy - ry),
            Point::new(cx, cy - ry),
        )
        .curve_to(
            Point::new(cx + kx, cy - ry),
            Point::new(cx + rx, cy - ky),
            Point::new(cx + rx, cy),
        )
        .close();
}
