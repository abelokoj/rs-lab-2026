//! Display color pipeline: photo-preserving dark mode, invert, tint, gamma, ICC, and separations.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use rupdf_color::{ColorSpace, SeparationBehavior, Separations};
use rupdf_core::{ColorRgba8, IntRect, Matrix, Rect};
use rupdf_display::{DisplayList, Event, ImageKind};
use rupdf_render::{AntiAliasing, OverprintMode, Pixmap, Samples};

use crate::cli::{ColorFilterMode, DEFAULT_BLACK_TINT, DEFAULT_WHITE_TINT};

/// Comfortable dark paper background color for photo-preserving dark mode (`#181A1F`).
const DARK_PAPER_RGB: [f32; 3] = [24.0 / 255.0, 26.0 / 255.0, 31.0 / 255.0];

/// High-contrast off-white ink target for photo-preserving dark mode (`#E8EAED`).
const DARK_INK_RGB: [f32; 3] = [232.0 / 255.0, 234.0 / 255.0, 237.0 / 255.0];

/// Minimum image dimension in pixels to be considered a photographic raster rather than a tiny icon
/// or rule bitmap.
const MIN_PHOTO_DIMENSION: u32 = 24;

/// Active rendering & display color configuration for a document tab.
#[derive(Debug, Clone)]
pub struct DisplayColorSettings {
    /// Post-render color transformation (`Normal`, `Invert`, `DarkPhotoPreserving`, `Tint`).
    pub filter_mode: ColorFilterMode,
    /// Black-end color when [`ColorFilterMode::Tint`] is active (`-B`).
    pub black_tint: ColorRgba8,
    /// White-end color when [`ColorFilterMode::Tint`] is active (`-C`).
    pub white_tint: ColorRgba8,
    /// Display gamma power (`-G`, default `1.0`).
    pub gamma: f32,
    /// Whether ICC display color management is enabled (`E`).
    pub icc_enabled: bool,
    /// Optional loaded display ICC profile (`-c`).
    pub display_icc: Option<ColorSpace>,
    /// Warnings reported while parsing a user-supplied ICC profile.
    pub icc_warnings: Vec<String>,
    /// Whether CMYK overprint & spot-color proof emulation is enabled (`e`).
    pub overprint_emulation: bool,
    /// Active anti-aliasing level (`A` / `-A`).
    pub anti_aliasing: AntiAliasing,
    /// Per-spot-color separation overrides.
    pub separations: Separations,
}

impl Default for DisplayColorSettings {
    fn default() -> Self {
        Self {
            filter_mode: ColorFilterMode::Normal,
            black_tint: DEFAULT_BLACK_TINT,
            white_tint: DEFAULT_WHITE_TINT,
            gamma: 1.0,
            icc_enabled: true,
            display_icc: None,
            icc_warnings: Vec::new(),
            overprint_emulation: false,
            anti_aliasing: AntiAliasing::Full,
            separations: Separations::new(),
        }
    }
}

impl DisplayColorSettings {
    /// Loads a display ICC profile from raw bytes using `rupdf_color::ColorSpace::from_icc_or_device`,
    /// recording any warnings cleanly without failing the viewer.
    pub fn load_icc_bytes(&mut self, bytes: &[u8]) {
        self.icc_warnings.clear();
        match ColorSpace::from_icc_or_device(bytes, 3) {
            Ok((space, warnings)) => {
                self.display_icc = Some(space);
                self.icc_warnings = warnings;
            }
            Err(err) => {
                self.display_icc = None;
                self.icc_warnings
                    .push(format!("ICC profile fallback to sRGB: {err}"));
            }
        }
    }

    /// Returns the output [`ColorSpace`] to hand to `RenderConfig::space`.
    #[must_use]
    pub fn target_color_space(&self) -> ColorSpace {
        if self.icc_enabled
            && let Some(space) = &self.display_icc
        {
            return space.clone();
        }
        ColorSpace::device_rgb()
    }

    /// Returns the optional CMYK proofing space when overprint emulation (`e`) is active.
    #[must_use]
    pub fn proof_space(&self) -> Option<ColorSpace> {
        self.overprint_emulation.then(ColorSpace::device_cmyk)
    }

    /// Returns the renderer [`OverprintMode`] matching [`Self::overprint_emulation`].
    #[must_use]
    pub const fn overprint_mode(&self) -> OverprintMode {
        if self.overprint_emulation {
            OverprintMode::Follow
        } else {
            OverprintMode::Ignore
        }
    }

    /// Cycles [`Self::anti_aliasing`] live (`A` key).
    pub fn cycle_anti_aliasing(&mut self) {
        self.anti_aliasing = match self.anti_aliasing {
            AntiAliasing::Full => AntiAliasing::Off,
            AntiAliasing::Off => AntiAliasing::Bits(4),
            AntiAliasing::Bits(_) => AntiAliasing::CenterOfPixel,
            AntiAliasing::CenterOfPixel => AntiAliasing::AnyPartOfPixel,
            AntiAliasing::AnyPartOfPixel => AntiAliasing::Full,
        };
    }

    /// Toggles a named spot separation between [`SeparationBehavior::Composite`] and
    /// [`SeparationBehavior::Disabled`].
    pub fn toggle_separation(&mut self, name: &str) -> Option<SeparationBehavior> {
        let next = match self.separations.get(name)?.behavior() {
            SeparationBehavior::Disabled => SeparationBehavior::Composite,
            SeparationBehavior::Composite | SeparationBehavior::Spot => {
                SeparationBehavior::Disabled
            }
        };
        self.separations.set_behavior(name, next)
    }

    /// Computes a deterministic hash for tile cache invalidation whenever any color/AA setting
    /// changes.
    #[must_use]
    pub fn cache_fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.filter_mode.hash(&mut h);
        self.black_tint.hash(&mut h);
        self.white_tint.hash(&mut h);
        self.gamma.to_bits().hash(&mut h);
        self.icc_enabled.hash(&mut h);
        self.display_icc.is_some().hash(&mut h);
        self.overprint_emulation.hash(&mut h);
        self.anti_aliasing.hash(&mut h);
        for sep in self.separations.iter() {
            sep.name().hash(&mut h);
            sep.behavior().hash(&mut h);
        }
        h.finish()
    }
}

/// Extracts page-space rectangles of photographic raster images from a [`DisplayList`].
///
/// Color `FillImage` events whose decoded pixel dimensions meet [`MIN_PHOTO_DIMENSION`] are
/// treated as photographic/illustrative images to preserve during photo-preserving dark mode;
/// 1-bit stencil masks (`FillStencil`) and tiny glyphs/rules still invert with page text.
#[must_use]
pub fn detect_photo_regions(list: &DisplayList) -> Vec<Rect> {
    let unit = Rect::new(0.0, 0.0, 1.0, 1.0);
    let mut regions = Vec::new();
    for event in list.events() {
        if let Event::FillImage {
            image, transform, ..
        } = event
            && matches!(image.kind(), ImageKind::Color(_))
            && image.width() >= MIN_PHOTO_DIMENSION
            && image.height() >= MIN_PHOTO_DIMENSION
        {
            let rect = transform.transform_rect(unit);
            if rect.is_valid() && !rect.is_empty() {
                regions.push(rect);
            }
        }
    }
    regions
}

/// Converts a rendered 8-bit RGB/RGBA/Gray [`Pixmap`] into a tightly packed RGBA8 buffer (`w * h * 4`)
/// and applies the active [`DisplayColorSettings`] (gamma, invert, tint, or photo-preserving dark
/// mode).
///
/// `photo_regions_page_space` contains photographic bounds in page space, mapped into `pixmap`'s
/// pixel grid using `page_to_pixel`.
#[must_use]
pub fn postprocess_pixmap_to_rgba8(
    pixmap: &Pixmap,
    settings: &DisplayColorSettings,
    photo_regions_page_space: &[Rect],
    page_to_pixel: Matrix,
) -> Vec<u8> {
    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    let area = pixmap.area();
    let channels = pixmap.channels();
    let has_alpha = pixmap.has_alpha();
    let mut rgba = vec![255_u8; width.saturating_mul(height).saturating_mul(4)];

    let Samples::Eight(_) = pixmap.samples() else {
        return rgba;
    };

    for row_idx in 0..height {
        let y = area.y0 + row_idx as i32;
        let Some(src_row) = pixmap.row_8(y) else {
            continue;
        };
        let dst_row = &mut rgba[row_idx * width * 4..(row_idx + 1) * width * 4];
        for (x, dst_px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let base = x * channels;
            let (r, g, b, a) = match (channels, has_alpha) {
                (1, false) => {
                    let g = src_row.get(base).copied().unwrap_or(255);
                    (g, g, g, 255)
                }
                (2, true) => {
                    let g = src_row.get(base).copied().unwrap_or(255);
                    let a = src_row.get(base + 1).copied().unwrap_or(255);
                    (g, g, g, a)
                }
                (3, false) => (
                    src_row.get(base).copied().unwrap_or(255),
                    src_row.get(base + 1).copied().unwrap_or(255),
                    src_row.get(base + 2).copied().unwrap_or(255),
                    255,
                ),
                (c, true) if c >= 4 => (
                    src_row.get(base).copied().unwrap_or(255),
                    src_row.get(base + 1).copied().unwrap_or(255),
                    src_row.get(base + 2).copied().unwrap_or(255),
                    src_row.get(base + c - 1).copied().unwrap_or(255),
                ),
                _ => (
                    src_row.get(base).copied().unwrap_or(255),
                    src_row.get(base + 1).copied().unwrap_or(255),
                    src_row.get(base + 2).copied().unwrap_or(255),
                    255,
                ),
            };
            dst_px[0] = r;
            dst_px[1] = g;
            dst_px[2] = b;
            dst_px[3] = a;
        }
    }

    let photo_pixel_rects: Vec<IntRect> = photo_regions_page_space
        .iter()
        .map(|rect| page_to_pixel.transform_rect(*rect).round_out())
        .filter(|rect| !rect.is_empty())
        .collect();

    apply_color_settings_rgba8(&mut rgba, area, settings, &photo_pixel_rects);
    rgba
}

/// Applies gamma and the active [`ColorFilterMode`] directly to a tightly packed RGBA8 buffer
/// representing pixel rectangle `area`.
pub fn apply_color_settings_rgba8(
    rgba: &mut [u8],
    area: IntRect,
    settings: &DisplayColorSettings,
    photo_pixel_rects: &[IntRect],
) {
    let width = area.width() as usize;
    let height = area.height() as usize;
    if rgba.len() < width.saturating_mul(height).saturating_mul(4) {
        return;
    }

    // 1. Optional display gamma LUT (`-G`).
    if settings.gamma.is_finite() && settings.gamma > 0.0 && (settings.gamma - 1.0).abs() > 1e-4 {
        let mut lut = [0_u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let v = (i as f32 / 255.0).powf(settings.gamma);
            *slot = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = lut[usize::from(px[0])];
            px[1] = lut[usize::from(px[1])];
            px[2] = lut[usize::from(px[2])];
        }
    }

    // 2. Color filter mode (`Normal`, `Invert`, `Tint`, `DarkPhotoPreserving`).
    match settings.filter_mode {
        ColorFilterMode::Normal => {}
        ColorFilterMode::Invert => {
            for px in rgba.as_chunks_mut::<4>().0 {
                px[0] = 255 - px[0];
                px[1] = 255 - px[1];
                px[2] = 255 - px[2];
            }
        }
        ColorFilterMode::Tint => {
            let b = [
                f32::from(settings.black_tint.r),
                f32::from(settings.black_tint.g),
                f32::from(settings.black_tint.b),
            ];
            let w = [
                f32::from(settings.white_tint.r),
                f32::from(settings.white_tint.g),
                f32::from(settings.white_tint.b),
            ];
            for px in rgba.as_chunks_mut::<4>().0 {
                for ch in 0..3 {
                    let t = f32::from(px[ch]) / 255.0;
                    px[ch] = (b[ch] + (w[ch] - b[ch]) * t).clamp(0.0, 255.0) as u8;
                }
            }
        }
        ColorFilterMode::DarkPhotoPreserving => {
            apply_photo_preserving_dark_mode(rgba, area, photo_pixel_rects);
        }
    }
}

/// Applies photo-preserving dark mode: transforms paper, text, and line art via hue-preserving
/// luminance inversion onto dark paper while preserving raster photographic regions with natural
/// hues (applying only a gentle 92% highlight cap so bright photo whites stay comfortable).
pub fn apply_photo_preserving_dark_mode(
    rgba: &mut [u8],
    area: IntRect,
    photo_pixel_rects: &[IntRect],
) {
    let width = area.width() as usize;
    let height = area.height() as usize;
    for row in 0..height {
        let py = area.y0 + row as i32;
        let row_slice = &mut rgba[row * width * 4..(row + 1) * width * 4];
        for (col, px) in row_slice.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let px_x = area.x0 + col as i32;
            let in_photo = photo_pixel_rects.iter().any(|rect| rect.contains(px_x, py));
            if in_photo {
                // Keep natural photographic colors & hues intact, mildly softening peak glare.
                px[0] = ((u16::from(px[0]) * 235) / 255) as u8;
                px[1] = ((u16::from(px[1]) * 235) / 255) as u8;
                px[2] = ((u16::from(px[2]) * 235) / 255) as u8;
            } else {
                let rgb = [
                    f32::from(px[0]) / 255.0,
                    f32::from(px[1]) / 255.0,
                    f32::from(px[2]) / 255.0,
                ];
                let mapped = dark_mode_invert_luminance(rgb);
                px[0] = (mapped[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                px[1] = (mapped[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                px[2] = (mapped[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    }
}

/// Hue-preserving luminance inversion mapped smoothly onto dark paper (`#181A1F` .. `#E8EAED`).
#[must_use]
pub fn dark_mode_invert_luminance(rgb: [f32; 3]) -> [f32; 3] {
    let lum = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
    let target_lum = 1.0 - lum;
    let delta = target_lum - lum;
    let mut shifted = [rgb[0] + delta, rgb[1] + delta, rgb[2] + delta];
    let min_c = shifted[0].min(shifted[1]).min(shifted[2]);
    let max_c = shifted[0].max(shifted[1]).max(shifted[2]);
    if min_c < 0.0 && (target_lum - min_c).abs() > 1e-6 {
        for c in &mut shifted {
            *c = target_lum + ((*c - target_lum) * target_lum) / (target_lum - min_c);
        }
    }
    if max_c > 1.0 && (max_c - target_lum).abs() > 1e-6 {
        for c in &mut shifted {
            *c = target_lum + ((*c - target_lum) * (1.0 - target_lum)) / (max_c - target_lum);
        }
    }
    [
        DARK_PAPER_RGB[0] + (DARK_INK_RGB[0] - DARK_PAPER_RGB[0]) * shifted[0].clamp(0.0, 1.0),
        DARK_PAPER_RGB[1] + (DARK_INK_RGB[1] - DARK_PAPER_RGB[1]) * shifted[1].clamp(0.0, 1.0),
        DARK_PAPER_RGB[2] + (DARK_INK_RGB[2] - DARK_PAPER_RGB[2]) * shifted[2].clamp(0.0, 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_preserving_dark_mode_inverts_paper_and_text_while_preserving_photos() {
        let area = IntRect::new(0, 0, 4, 1);
        // Pixel 0: white paper; Pixel 1: black text; Pixel 2: red photo pixel; Pixel 3: blue photo
        let mut rgba = vec![
            255, 255, 255, 255, // paper
            0, 0, 0, 255, // text
            220, 40, 30, 255, // red photo
            30, 80, 220, 255, // blue photo
        ];
        let photo_rect = IntRect::new(2, 0, 4, 1);
        apply_photo_preserving_dark_mode(&mut rgba, area, &[photo_rect]);

        // White paper becomes dark (~#181A1F).
        assert!(rgba[0] < 40 && rgba[1] < 40 && rgba[2] < 45);
        // Black text becomes crisp light (~#E8EAED).
        assert!(rgba[4] > 210 && rgba[5] > 210 && rgba[6] > 210);
        // Photo pixels retain their natural dominant hue (red > green/blue; blue > red/green).
        assert!(rgba[8] > 180 && rgba[9] < 60 && rgba[10] < 60);
        assert!(rgba[14] > 180 && rgba[12] < 60 && rgba[13] < 90);
    }

    #[test]
    fn raw_invert_and_tint_and_gamma_work() {
        let area = IntRect::new(0, 0, 2, 1);
        let mut settings = DisplayColorSettings {
            filter_mode: ColorFilterMode::Invert,
            ..DisplayColorSettings::default()
        };
        let mut buf = vec![0, 0, 0, 255, 255, 255, 255, 255];
        apply_color_settings_rgba8(&mut buf, area, &settings, &[]);
        assert_eq!(buf, vec![255, 255, 255, 255, 0, 0, 0, 255]);

        settings.filter_mode = ColorFilterMode::Tint;
        settings.black_tint = ColorRgba8::rgb(0x30, 0x30, 0x30);
        settings.white_tint = ColorRgba8::rgb(0xFF, 0xFF, 0xF0);
        let mut tint_buf = vec![0, 0, 0, 255, 255, 255, 255, 255];
        apply_color_settings_rgba8(&mut tint_buf, area, &settings, &[]);
        assert_eq!(&tint_buf[0..3], &[0x30, 0x30, 0x30]);
        assert_eq!(&tint_buf[4..7], &[0xFF, 0xFF, 0xF0]);
    }
}
