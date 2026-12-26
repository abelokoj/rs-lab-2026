//! Pure-Rust software RGBA8 framebuffer compositor for viewer chrome, panels, overlays, and modals.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use rupdf::{Path as GlyphPath, PathSegment};
use rupdf_core::{Point, Quad, Rect};
use rupdf_font::{
    FallbackQuery, Font, FontLibrary, GlyphId, ShapeDirection, ShapeOptions, shape_with_fallback,
};
use rupdf_pdf::content::LayerVisibility;
use rupdf_pdf::interactive::{AnnotationKind, FieldKind, FieldValue, Form};
use rupdf_pdf::syntax::ObjRef;

use crate::actions::{Action, PanelKind, PlatformCommand};
use crate::panels::{JsConsentState, SignaturesPanel, pdf_rect_to_page_rect};
use crate::tabs::{
    ModalDialog, STATUS_BAR_HEIGHT, TAB_BAR_HEIGHT, TOOLBAR_HEIGHT, TabId, ViewerApp,
};
use crate::tiles::{PreviewKey, ThumbnailKey, TileBitmap, visible_tile_specs};

/// Color palette for the viewer chrome (supports dark slate default and high-contrast mode).
#[derive(Debug, Clone, Copy)]
pub struct UiTheme {
    /// Background behind document pages.
    pub canvas_bg: [u8; 4],
    /// Chrome surface (tab bar, toolbar, sidebar, status bar).
    pub chrome_bg: [u8; 4],
    /// Elevated card / active tab background.
    pub surface_bg: [u8; 4],
    /// Hover / selected item highlight.
    pub accent_bg: [u8; 4],
    /// Subtle panel border / separator.
    pub border: [u8; 4],
    /// Primary foreground text.
    pub text: [u8; 4],
    /// Secondary muted text.
    pub text_muted: [u8; 4],
    /// Warning banner fill.
    pub warning_bg: [u8; 4],
    /// Modal backdrop veil.
    pub modal_scrim: [u8; 4],
}

impl UiTheme {
    /// Default modern dark-slate desktop chrome theme.
    #[must_use]
    pub const fn dark_slate() -> Self {
        Self {
            canvas_bg: [34, 38, 46, 255],
            chrome_bg: [24, 27, 33, 255],
            surface_bg: [42, 47, 58, 255],
            accent_bg: [58, 118, 210, 255],
            border: [62, 68, 82, 255],
            text: [236, 240, 246, 255],
            text_muted: [162, 170, 184, 255],
            warning_bg: [128, 82, 20, 255],
            modal_scrim: [0, 0, 0, 168],
        }
    }

    /// High-contrast accessibility theme meeting WCAG AAA text contrast.
    #[must_use]
    pub const fn high_contrast() -> Self {
        Self {
            canvas_bg: [0, 0, 0, 255],
            chrome_bg: [0, 0, 0, 255],
            surface_bg: [16, 16, 16, 255],
            accent_bg: [255, 212, 0, 255],
            border: [255, 255, 255, 255],
            text: [255, 255, 255, 255],
            text_muted: [224, 224, 224, 255],
            warning_bg: [180, 110, 0, 255],
            modal_scrim: [0, 0, 0, 210],
        }
    }
}

/// CPU-side RGBA8 pixel buffer presented as a textured quad by `wgpu`.
#[derive(Debug, Clone)]
pub struct Framebuffer {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Framebuffer {
    /// Allocates a new framebuffer of `width x height` pixels.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            pixels: vec![0; (w as usize).saturating_mul(h as usize).saturating_mul(4)],
        }
    }

    /// Resizes the framebuffer in place if dimensions changed.
    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h {
            return;
        }
        self.width = w;
        self.height = h;
        self.pixels
            .resize((w as usize).saturating_mul(h as usize).saturating_mul(4), 0);
    }

    /// Width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Tightly packed RGBA8 pixel slice (`width * height * 4` bytes).
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Fills the entire framebuffer with `rgba`.
    pub fn clear(&mut self, rgba: [u8; 4]) {
        for px in self.pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&rgba);
        }
    }

    /// Fills an opaque or alpha-blended integer rectangle clamped to framebuffer bounds.
    pub fn fill_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, rgba: [u8; 4]) {
        let cx0 = x0.clamp(0, self.width as i32);
        let cy0 = y0.clamp(0, self.height as i32);
        let cx1 = x1.clamp(0, self.width as i32);
        let cy1 = y1.clamp(0, self.height as i32);
        if cx1 <= cx0 || cy1 <= cy0 {
            return;
        }
        let alpha = rgba[3];
        if alpha == 0 {
            return;
        }
        let stride = self.width as usize * 4;
        if alpha == 255 {
            for y in cy0..cy1 {
                let row = y as usize * stride;
                for x in cx0..cx1 {
                    let idx = row + x as usize * 4;
                    self.pixels[idx..idx + 4].copy_from_slice(&rgba);
                }
            }
        } else {
            let a = u16::from(alpha);
            let inv = 255 - a;
            for y in cy0..cy1 {
                let row = y as usize * stride;
                for x in cx0..cx1 {
                    let idx = row + x as usize * 4;
                    self.pixels[idx] =
                        ((u16::from(rgba[0]) * a + u16::from(self.pixels[idx]) * inv) / 255) as u8;
                    self.pixels[idx + 1] = ((u16::from(rgba[1]) * a
                        + u16::from(self.pixels[idx + 1]) * inv)
                        / 255) as u8;
                    self.pixels[idx + 2] = ((u16::from(rgba[2]) * a
                        + u16::from(self.pixels[idx + 2]) * inv)
                        / 255) as u8;
                    self.pixels[idx + 3] = 255;
                }
            }
        }
    }

    /// Draws a 1..N pixel rectangle outline.
    pub fn stroke_rect(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        thickness: i32,
        rgba: [u8; 4],
    ) {
        let t = thickness.max(1);
        self.fill_rect(x0, y0, x1, y0 + t, rgba);
        self.fill_rect(x0, y1 - t, x1, y1, rgba);
        self.fill_rect(x0, y0 + t, x0 + t, y1 - t, rgba);
        self.fill_rect(x1 - t, y0 + t, x1, y1 - t, rgba);
    }

    /// Blits a tightly packed RGBA8 bitmap at `(dst_x, dst_y)`, clipped against `clip_rect`.
    pub fn blit_rgba8(
        &mut self,
        dst_x: i32,
        dst_y: i32,
        src_w: u32,
        src_h: u32,
        src: &[u8],
        clip: Rect,
    ) {
        let clip_x0 = (clip.x0.floor() as i32).clamp(0, self.width as i32);
        let clip_y0 = (clip.y0.floor() as i32).clamp(0, self.height as i32);
        let clip_x1 = (clip.x1.ceil() as i32).clamp(0, self.width as i32);
        let clip_y1 = (clip.y1.ceil() as i32).clamp(0, self.height as i32);

        let x0 = dst_x.max(clip_x0);
        let y0 = dst_y.max(clip_y0);
        let x1 = (dst_x + src_w as i32).min(clip_x1);
        let y1 = (dst_y + src_h as i32).min(clip_y1);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let copy_px = (x1 - x0) as usize;
        let src_x_off = (x0 - dst_x) as usize;
        for dy in y0..y1 {
            let sy = (dy - dst_y) as usize;
            let src_start = (sy * src_w as usize + src_x_off) * 4;
            let dst_start = (dy as usize * self.width as usize + x0 as usize) * 4;
            if src_start + copy_px * 4 <= src.len() && dst_start + copy_px * 4 <= self.pixels.len()
            {
                self.pixels[dst_start..dst_start + copy_px * 4]
                    .copy_from_slice(&src[src_start..src_start + copy_px * 4]);
            }
        }
    }

    /// Scales and blits `src` into `dst_rect` (nearest-neighbor for fast progressive previews &
    /// thumbnails), clipped to `clip`.
    pub fn blit_scaled_rgba8(
        &mut self,
        dst_rect: Rect,
        src_w: u32,
        src_h: u32,
        src: &[u8],
        clip: Rect,
    ) {
        if src_w == 0 || src_h == 0 || dst_rect.is_empty() {
            return;
        }
        let inter = dst_rect.intersect(clip);
        if inter.is_empty() {
            return;
        }
        let x0 = (inter.x0.floor() as i32).clamp(0, self.width as i32);
        let y0 = (inter.y0.floor() as i32).clamp(0, self.height as i32);
        let x1 = (inter.x1.ceil() as i32).clamp(0, self.width as i32);
        let y1 = (inter.y1.ceil() as i32).clamp(0, self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let dw = dst_rect.width().max(1.0);
        let dh = dst_rect.height().max(1.0);
        let sw_f = src_w as f32;
        let sh_f = src_h as f32;

        for dy in y0..y1 {
            let sy = (((dy as f32 - dst_rect.y0) / dh) * sh_f).clamp(0.0, sh_f - 1.0) as usize;
            let dst_row = dy as usize * self.width as usize;
            let src_row = sy * src_w as usize;
            for dx in x0..x1 {
                let sx = (((dx as f32 - dst_rect.x0) / dw) * sw_f).clamp(0.0, sw_f - 1.0) as usize;
                let s_idx = (src_row + sx) * 4;
                let d_idx = (dst_row + dx as usize) * 4;
                if s_idx + 4 <= src.len() && d_idx + 4 <= self.pixels.len() {
                    self.pixels[d_idx..d_idx + 4].copy_from_slice(&src[s_idx..s_idx + 4]);
                }
            }
        }
    }

    /// Draws UTF-8 text at `(x, y)`, using the crisp built-in 5x7 bitmap font for pure ASCII and
    /// system fallback outline rasterization via [`UiFontCache`] whenever non-ASCII characters
    /// (French accents, Cyrillic, Arabic, CJK, symbols) are present.
    pub fn draw_text(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        pixel_scale: i32,
        max_x: i32,
        rgba: [u8; 4],
    ) {
        if text.is_ascii() {
            self.draw_ascii_5x7(x, y, text, pixel_scale, max_x, rgba);
        } else {
            self.draw_text_with_fonts(
                x,
                y,
                text,
                pixel_scale,
                max_x,
                rgba,
                UiFontCache::system_shared(),
            );
        }
    }

    /// Draws UTF-8 text at `(x, y)` using `fonts` for Unicode shaping and cached glyph outline
    /// rasterization, falling back safely to the built-in 5x7 bitmap font when `fonts` has no
    /// matching glyph or is empty.
    #[expect(
        clippy::too_many_arguments,
        reason = "framebuffer text draw takes coordinates, scale, clip bound, color, and font cache"
    )]
    pub fn draw_text_with_fonts(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        pixel_scale: i32,
        max_x: i32,
        rgba: [u8; 4],
        fonts: &UiFontCache,
    ) {
        if text.is_empty() || x >= max_x || rgba[3] == 0 {
            return;
        }
        if text.is_ascii() {
            self.draw_ascii_5x7(x, y, text, pixel_scale, max_x, rgba);
            return;
        }

        let s = pixel_scale.clamp(1, 4);
        let em_px = (10 * s) as f32;
        let baseline_y = y + 7 * s;
        let mut pen_x = x as f32;
        let query = FallbackQuery::default();

        for (seg, is_rtl) in split_bidi_segments(text) {
            if (pen_x.round() as i32) >= max_x {
                break;
            }
            let base_font = fonts.primary_font().or_else(|| {
                seg.chars()
                    .find_map(|ch| fonts.library.fallback(ch, &query))
            });
            let Some(base_font) = base_font else {
                let next_x = self.draw_ascii_5x7(pen_x.round() as i32, y, seg, s, max_x, rgba);
                pen_x = next_x as f32;
                continue;
            };

            let shape_opts = ShapeOptions {
                direction: Some(if is_rtl {
                    ShapeDirection::RightToLeft
                } else {
                    ShapeDirection::LeftToRight
                }),
                ..ShapeOptions::default()
            };
            let mut runs =
                shape_with_fallback(&fonts.library, &base_font, seg, &shape_opts, &query);
            if is_rtl && runs.len() > 1 {
                runs.reverse();
            }

            for run in &runs {
                for sg in &run.glyphs {
                    if (pen_x.round() as i32) >= max_x {
                        return;
                    }
                    if sg.glyph == GlyphId::NOTDEF {
                        let ch = seg
                            .get(sg.cluster..)
                            .and_then(|tail| tail.chars().next())
                            .unwrap_or('?');
                        if !ch.is_control() {
                            self.draw_single_5x7(pen_x.round() as i32, y, ch, s, max_x, rgba);
                            pen_x += (6 * s) as f32;
                        }
                        continue;
                    }

                    let glyph_em = em_px * sg.scale.clamp(0.25, 4.0);
                    if let Some(cached) = fonts.rasterize_or_get(&run.font, sg.glyph, glyph_em)
                        && cached.width > 0
                        && cached.height > 0
                    {
                        let gx = (pen_x + sg.x_offset * em_px).round() as i32 + cached.left;
                        let gy =
                            (baseline_y as f32 - sg.y_offset * em_px).round() as i32 + cached.top;
                        self.blit_alpha_mask(
                            gx,
                            gy,
                            cached.width,
                            cached.height,
                            &cached.alpha,
                            max_x,
                            rgba,
                        );
                    }
                    pen_x += (sg.x_advance * em_px).max(0.0);
                }
            }
        }
    }

    fn draw_ascii_5x7(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        pixel_scale: i32,
        max_x: i32,
        rgba: [u8; 4],
    ) -> i32 {
        let s = pixel_scale.clamp(1, 4);
        let advance = 6 * s;
        let mut cx = x;
        for ch in text.chars() {
            if cx + 5 * s > max_x {
                break;
            }
            self.draw_single_5x7(cx, y, ch, s, max_x, rgba);
            cx += advance;
        }
        cx
    }

    fn draw_single_5x7(&mut self, cx: i32, y: i32, ch: char, s: i32, max_x: i32, rgba: [u8; 4]) {
        if cx + 5 * s > max_x {
            return;
        }
        let glyph = bitmap_glyph_5x7(ch);
        for (row_idx, &bits) in glyph.iter().enumerate() {
            for col in 0..5_i32 {
                if (bits & (1_u8 << (4 - col))) != 0 {
                    let px = cx + col * s;
                    let py = y + row_idx as i32 * s;
                    self.fill_rect(px, py, px + s, py + s, rgba);
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal glyph alpha blitter operating on integer raster bounds"
    )]
    fn blit_alpha_mask(
        &mut self,
        dst_x: i32,
        dst_y: i32,
        mask_w: u32,
        mask_h: u32,
        mask: &[u8],
        max_x: i32,
        rgba: [u8; 4],
    ) {
        let clip_x1 = max_x.clamp(0, self.width as i32);
        let x0 = dst_x.max(0);
        let y0 = dst_y.max(0);
        let x1 = (dst_x + mask_w as i32).min(clip_x1);
        let y1 = (dst_y + mask_h as i32).min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let base_alpha = u16::from(rgba[3]);
        let stride = self.width as usize * 4;
        for py in y0..y1 {
            let my = (py - dst_y) as usize;
            let dst_row = py as usize * stride;
            let mask_row = my * mask_w as usize;
            for px in x0..x1 {
                let mx = (px - dst_x) as usize;
                let cov = mask[mask_row + mx];
                if cov == 0 {
                    continue;
                }
                let a = (base_alpha * u16::from(cov)) / 255;
                if a == 0 {
                    continue;
                }
                let idx = dst_row + px as usize * 4;
                if a >= 255 {
                    self.pixels[idx] = rgba[0];
                    self.pixels[idx + 1] = rgba[1];
                    self.pixels[idx + 2] = rgba[2];
                    self.pixels[idx + 3] = 255;
                } else {
                    let inv = 255 - a;
                    self.pixels[idx] =
                        ((u16::from(rgba[0]) * a + u16::from(self.pixels[idx]) * inv) / 255) as u8;
                    self.pixels[idx + 1] = ((u16::from(rgba[1]) * a
                        + u16::from(self.pixels[idx + 1]) * inv)
                        / 255) as u8;
                    self.pixels[idx + 2] = ((u16::from(rgba[2]) * a
                        + u16::from(self.pixels[idx + 2]) * inv)
                        / 255) as u8;
                    self.pixels[idx + 3] = 255;
                }
            }
        }
    }
}

const MAX_CACHED_UI_GLYPHS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UiGlyphKey {
    font_id: u64,
    glyph: GlyphId,
    em_decipx: u32,
}

#[derive(Debug, Clone)]
struct CachedUiGlyph {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    alpha: Arc<[u8]>,
}

/// Thread-safe [`FontLibrary`] wrapper and bounded glyph alpha cache used for rendering Unicode
/// chrome strings (bookmarks, search results, filenames, and metadata).
pub struct UiFontCache {
    library: FontLibrary,
    primary: Mutex<Option<Option<Font>>>,
    atlas: Mutex<HashMap<UiGlyphKey, Arc<CachedUiGlyph>>>,
}

impl fmt::Debug for UiFontCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached = self.atlas.lock().map_or(0, |g| g.len());
        f.debug_struct("UiFontCache")
            .field("cached_glyphs", &cached)
            .finish()
    }
}

impl Default for UiFontCache {
    fn default() -> Self {
        Self::with_library(FontLibrary::new().with_system_fonts())
    }
}

impl UiFontCache {
    /// Creates a UI font cache backed by an explicit [`FontLibrary`].
    #[must_use]
    pub fn with_library(library: FontLibrary) -> Self {
        Self {
            library,
            primary: Mutex::new(None),
            atlas: Mutex::new(HashMap::new()),
        }
    }

    /// Shared process-wide UI font cache backed by system fallback fonts.
    #[must_use]
    pub fn system_shared() -> &'static Arc<Self> {
        static SHARED: OnceLock<Arc<UiFontCache>> = OnceLock::new();
        SHARED.get_or_init(|| Arc::new(Self::default()))
    }

    /// Returns a reference to the underlying [`FontLibrary`].
    #[must_use]
    pub const fn library(&self) -> &FontLibrary {
        &self.library
    }

    fn primary_font(&self) -> Option<Font> {
        if let Ok(guard) = self.primary.lock()
            && let Some(cached) = &*guard
        {
            return cached.clone();
        }
        let query = FallbackQuery::default();
        let candidates = [
            "Segoe UI",
            "Noto Sans",
            "DejaVu Sans",
            "Liberation Sans",
            "Arial",
            "Helvetica Neue",
            "Helvetica",
        ];
        let resolved = candidates
            .into_iter()
            .find_map(|name| self.library.find(name, &query))
            .or_else(|| self.library.standard14("Helvetica"))
            .or_else(|| self.library.fallback('A', &query));
        if let Ok(mut guard) = self.primary.lock() {
            *guard = Some(resolved.clone());
        }
        resolved
    }

    fn rasterize_or_get(
        &self,
        font: &Font,
        glyph: GlyphId,
        em_px: f32,
    ) -> Option<Arc<CachedUiGlyph>> {
        let em_decipx = (em_px * 10.0).round().clamp(20.0, 1600.0) as u32;
        let key = UiGlyphKey {
            font_id: font.id(),
            glyph,
            em_decipx,
        };
        if let Ok(guard) = self.atlas.lock()
            && let Some(found) = guard.get(&key)
        {
            return Some(Arc::clone(found));
        }

        let path = font.outline(glyph)?;
        let rasterized = Arc::new(rasterize_glyph_outline(&path, em_decipx as f32 / 10.0));
        if let Ok(mut guard) = self.atlas.lock() {
            if guard.len() >= MAX_CACHED_UI_GLYPHS {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&rasterized));
        }
        Some(rasterized)
    }
}

fn split_bidi_segments(text: &str) -> Vec<(&str, bool)> {
    let mut out = Vec::new();
    let mut seg_start = 0_usize;
    let mut cur_rtl: Option<bool> = None;

    for (idx, ch) in text.char_indices() {
        let Some(dir_rtl) = classify_strong_rtl(ch) else {
            continue;
        };
        match cur_rtl {
            None => cur_rtl = Some(dir_rtl),
            Some(prev) if prev != dir_rtl => {
                if idx > seg_start {
                    out.push((&text[seg_start..idx], prev));
                }
                seg_start = idx;
                cur_rtl = Some(dir_rtl);
            }
            Some(_) => {}
        }
    }
    if seg_start < text.len() {
        out.push((&text[seg_start..], cur_rtl.unwrap_or(false)));
    }
    out
}

fn classify_strong_rtl(ch: char) -> Option<bool> {
    let u = ch as u32;
    let is_rtl = matches!(
        u,
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EEFF
    );
    if is_rtl {
        Some(true)
    } else if ch.is_alphabetic() {
        Some(false)
    } else {
        None
    }
}

fn rasterize_glyph_outline(path: &GlyphPath, em_px: f32) -> CachedUiGlyph {
    if path.is_empty() || !em_px.is_finite() || em_px <= 0.0 {
        return CachedUiGlyph {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            alpha: Arc::from(&[][..]),
        };
    }

    let map_pt = |p: Point| -> (f32, f32) { (p.x * em_px, -p.y * em_px) };
    let mut edges: Vec<(f32, f32, f32, f32)> = Vec::new();
    let mut subpath_start: Option<(f32, f32)> = None;
    let mut cur: Option<(f32, f32)> = None;

    let push_edge = |edges: &mut Vec<(f32, f32, f32, f32)>, a: (f32, f32), b: (f32, f32)| {
        if (a.1 - b.1).abs() > 1e-5 {
            edges.push((a.0, a.1, b.0, b.1));
        }
    };

    for seg in path.segments() {
        match *seg {
            PathSegment::MoveTo(p) => {
                if let (Some(c), Some(s)) = (cur, subpath_start) {
                    push_edge(&mut edges, c, s);
                }
                let mp = map_pt(p);
                subpath_start = Some(mp);
                cur = Some(mp);
            }
            PathSegment::LineTo(p) => {
                let mp = map_pt(p);
                if let Some(c) = cur {
                    push_edge(&mut edges, c, mp);
                } else {
                    subpath_start = Some(mp);
                }
                cur = Some(mp);
            }
            PathSegment::CurveTo(c1, c2, p) => {
                let mc1 = map_pt(c1);
                let mc2 = map_pt(c2);
                let mp = map_pt(p);
                let start = cur.unwrap_or_else(|| {
                    subpath_start = Some(mc1);
                    mc1
                });
                flatten_cubic_bezier(start, mc1, mc2, mp, 0, &mut edges);
                cur = Some(mp);
            }
            PathSegment::Close => {
                if let (Some(c), Some(s)) = (cur, subpath_start) {
                    push_edge(&mut edges, c, s);
                    cur = Some(s);
                }
            }
        }
    }
    if let (Some(c), Some(s)) = (cur, subpath_start) {
        push_edge(&mut edges, c, s);
    }

    if edges.is_empty() {
        return CachedUiGlyph {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            alpha: Arc::from(&[][..]),
        };
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x0, y0, x1, y1) in &edges {
        min_x = min_x.min(x0.min(x1));
        min_y = min_y.min(y0.min(y1));
        max_x = max_x.max(x0.max(x1));
        max_y = max_y.max(y0.max(y1));
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return CachedUiGlyph {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            alpha: Arc::from(&[][..]),
        };
    }

    let left = min_x.floor() as i32;
    let top = min_y.floor() as i32;
    let right = max_x.ceil() as i32;
    let bottom = max_y.ceil() as i32;
    let width = (right - left).clamp(0, 256) as u32;
    let height = (bottom - top).clamp(0, 256) as u32;
    if width == 0 || height == 0 {
        return CachedUiGlyph {
            left,
            top,
            width: 0,
            height: 0,
            alpha: Arc::from(&[][..]),
        };
    }

    let w_usize = width as usize;
    let mut alpha = vec![0_u8; w_usize * height as usize];
    let mut row_hits = vec![0_u16; w_usize];
    let mut crossings: Vec<(f32, i32)> = Vec::with_capacity(16);

    for py in 0..height as usize {
        row_hits.fill(0);
        for sy in 0..4_u32 {
            let scan_y = (top + py as i32) as f32 + (sy as f32 + 0.5) * 0.25;
            crossings.clear();
            for &(x0, y0, x1, y1) in &edges {
                if y0 < y1 && y0 <= scan_y && scan_y < y1 {
                    let t = (scan_y - y0) / (y1 - y0);
                    crossings.push((x0 + t * (x1 - x0), 1));
                } else if y1 < y0 && y1 <= scan_y && scan_y < y0 {
                    let t = (scan_y - y1) / (y0 - y1);
                    crossings.push((x1 + t * (x0 - x1), -1));
                }
            }
            if crossings.len() < 2 {
                continue;
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));

            let mut winding = 0_i32;
            let mut span_start = 0.0_f32;
            for &(ix, dir) in &crossings {
                let was_inside = winding != 0;
                winding += dir;
                let now_inside = winding != 0;
                if !was_inside && now_inside {
                    span_start = ix;
                } else if was_inside && !now_inside {
                    let rel_x0 = (span_start - left as f32).max(0.0);
                    let rel_x1 = (ix - left as f32).min(width as f32);
                    if rel_x1 > rel_x0 {
                        let px_start = (rel_x0.floor() as usize).min(w_usize);
                        let px_end = (rel_x1.ceil() as usize).min(w_usize);
                        for (px, hit) in row_hits.iter_mut().enumerate().take(px_end).skip(px_start)
                        {
                            for sx in 0..4_u32 {
                                let sample_x = px as f32 + (sx as f32 + 0.5) * 0.25;
                                if sample_x >= rel_x0 && sample_x < rel_x1 {
                                    *hit += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        let out_row = py * w_usize;
        for (px, &hits) in row_hits.iter().enumerate() {
            alpha[out_row + px] = ((hits.min(16) * 255 + 8) / 16) as u8;
        }
    }

    CachedUiGlyph {
        left,
        top,
        width,
        height,
        alpha: Arc::from(alpha),
    }
}

fn flatten_cubic_bezier(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    depth: u8,
    edges: &mut Vec<(f32, f32, f32, f32)>,
) {
    let dx = p3.0 - p0.0;
    let dy = p3.1 - p0.1;
    let d1 = ((p1.0 - p3.0) * dy - (p1.1 - p3.1) * dx).abs();
    let d2 = ((p2.0 - p3.0) * dy - (p2.1 - p3.1) * dx).abs();
    let chord_sq = dx * dx + dy * dy;
    if depth >= 5 || (d1 + d2) * (d1 + d2) <= 0.04 * chord_sq.max(1.0) {
        if (p0.1 - p3.1).abs() > 1e-5 {
            edges.push((p0.0, p0.1, p3.0, p3.1));
        }
        return;
    }
    let p01 = ((p0.0 + p1.0) * 0.5, (p0.1 + p1.1) * 0.5);
    let p12 = ((p1.0 + p2.0) * 0.5, (p1.1 + p2.1) * 0.5);
    let p23 = ((p2.0 + p3.0) * 0.5, (p2.1 + p3.1) * 0.5);
    let p012 = ((p01.0 + p12.0) * 0.5, (p01.1 + p12.1) * 0.5);
    let p123 = ((p12.0 + p23.0) * 0.5, (p12.1 + p23.1) * 0.5);
    let mid = ((p012.0 + p123.0) * 0.5, (p012.1 + p123.1) * 0.5);
    flatten_cubic_bezier(p0, p01, p012, mid, depth + 1, edges);
    flatten_cubic_bezier(mid, p123, p23, p3, depth + 1, edges);
}

/// Interactive chrome hit target produced by [`UiCompositor::compose`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiHitTarget {
    /// Switch to open tab `usize`.
    SelectTab(usize),
    /// Move open tab `from` to `to`.
    MoveTab {
        /// Source tab index.
        from: usize,
        /// Destination tab index.
        to: usize,
    },
    /// Close tab `usize`.
    CloseTab(usize),
    /// Cancel an active background HTTP document load.
    CancelHttpLoad(TabId),
    /// Execute a toolbar or menu [`Action`].
    Action(Action),
    /// Toggle/select a sidebar [`PanelKind`].
    Panel(PanelKind),
    /// Scroll the active sidebar panel vertically by `isize` rows.
    PanelScroll(isize),
    /// Click an outline row.
    OutlineRow(usize),
    /// Click a sidebar thumbnail page.
    ThumbnailPage(usize),
    /// Reorder PDF page `from` to `to`.
    MovePage {
        /// Source 0-based page index.
        from: usize,
        /// Destination 0-based page index.
        to: usize,
    },
    /// Delete PDF page `usize`.
    DeletePage(usize),
    /// Toggle an optional content layer.
    ToggleLayer(ObjRef),
    /// Jump to search hit index.
    SearchHit(usize),
    /// Cycle the active annotation creation tool in the Annotations panel.
    CycleAnnotationTool,
    /// Create a new annotation on the active page (using optional explicit kind).
    CreateAnnotation(Option<AnnotationKind>),
    /// Select annotation index inside `AnnotationsPanel::page_annotations`.
    SelectAnnotation(usize),
    /// Cycle opacity of the annotation at `/Annots` index `usize`.
    CycleAnnotationOpacity(usize),
    /// Delete the annotation at `/Annots` index `usize` on the active page.
    DeleteAnnotation(usize),
    /// Select and interact with `FormsPanel::fields[usize]` (toggle/cycle/focus).
    ActivateFormField(usize),
    /// Clear value of `FormsPanel::fields[usize]`.
    ClearFormField(usize),
    /// Reset all `AcroForm` fields to their default values.
    ResetFormFields,
    /// Queue a redaction area from the active text selection or current page.
    MarkRedactionFromSelection,
    /// Permanently apply all queued redaction areas and `/Redact` annotations.
    ApplyRedactions,
    /// Clear all queued redaction areas.
    ClearPendingRedactions,
    /// Prompt for a PKCS#12 certificate to sign the active PDF.
    PromptSignPdf,
    /// Prompt for a PKCS#12 certificate targeting a specific unsigned signature field.
    SignSignatureField(String),
    /// Clear the signature from the named signature field.
    ClearSignature(String),
    /// Jump to undo/redo snapshot index.
    HistoryStep(usize),
    /// Enable or disable sandboxed `JavaScript` for the active tab.
    ToggleJavaScript,
    /// Toggle spot color separation by name.
    ToggleSpotInk(String),
    /// Toggle high-contrast UI theme.
    ToggleHighContrast,
    /// Dismiss diagnostics warning banner.
    DismissWarnings,
    /// Save unsaved edits and complete active close-tab or quit confirmation modal.
    ModalSaveAndConfirm,
    /// Confirm active modal dialog.
    ModalConfirm,
    /// Dismiss active modal dialog.
    ModalDismiss,
}

/// Rectangular hit-test region in window pixel coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct UiHitRegion {
    /// Bounding box in window pixel coordinates.
    pub rect: Rect,
    /// Action target when clicked.
    pub target: UiHitTarget,
}

/// Layout & hit-test map emitted by each UI frame composition.
#[derive(Debug, Clone, Default)]
pub struct UiLayout {
    /// Interactive chrome regions in front-to-back or back-to-front order (tested reverse).
    pub regions: Vec<UiHitRegion>,
    /// Document canvas bounds in window pixels.
    pub canvas_rect: Rect,
}

impl UiLayout {
    /// Returns the topmost chrome target containing `point`, or `None` if `point` is not on chrome.
    #[must_use]
    pub fn hit_test_chrome(&self, point: Point) -> Option<&UiHitTarget> {
        self.regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(point))
            .map(|r| &r.target)
    }
}

/// Software UI & document canvas compositor.
#[derive(Debug, Clone)]
pub struct UiCompositor {
    fonts: Arc<UiFontCache>,
}

impl Default for UiCompositor {
    fn default() -> Self {
        Self::new()
    }
}

impl UiCompositor {
    /// Creates a new UI compositor backed by the shared system fallback font cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fonts: Arc::clone(UiFontCache::system_shared()),
        }
    }

    /// Creates a UI compositor backed by an explicit [`FontLibrary`] (useful for deterministic
    /// tests with custom or empty font sets).
    #[must_use]
    pub fn with_font_library(library: FontLibrary) -> Self {
        Self {
            fonts: Arc::new(UiFontCache::with_library(library)),
        }
    }

    /// Returns the UI font cache used by this compositor.
    #[must_use]
    pub fn font_cache(&self) -> &UiFontCache {
        &self.fonts
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "convenience wrapper forwarding compositor's configured UiFontCache"
    )]
    fn draw_str(
        &self,
        fb: &mut Framebuffer,
        x: i32,
        y: i32,
        text: &str,
        font_scale: i32,
        max_x: i32,
        rgba: [u8; 4],
    ) {
        fb.draw_text_with_fonts(x, y, text, font_scale, max_x, rgba, &self.fonts);
    }

    /// Renders the complete viewer window (document canvas, overlays, tabs, toolbar, active sidebar
    /// panel, diagnostics banner, status bar, and modals) into `fb` and returns its [`UiLayout`].
    pub fn compose(&self, app: &ViewerApp, fb: &mut Framebuffer) -> UiLayout {
        let (win_w, win_h) = app.window_size;
        fb.resize(win_w, win_h);
        let theme = if app.high_contrast {
            UiTheme::high_contrast()
        } else {
            UiTheme::dark_slate()
        };
        fb.clear(theme.canvas_bg);

        let scale = app.ui_scale.clamp(0.75, 3.0);
        let font_scale = scale.round().clamp(1.0, 3.0) as i32;
        let origin = app.canvas_origin();
        let (cw, ch) = app.canvas_size();
        let canvas_rect = Rect::new(origin.x, origin.y, origin.x + cw, origin.y + ch);

        let mut layout = UiLayout {
            regions: Vec::new(),
            canvas_rect,
        };

        // 1. Document canvas (pages, cached tiles, transitions, selection/search/link/form overlays).
        self.draw_canvas(app, fb, &mut layout, canvas_rect, theme, font_scale);

        let is_presentation = app.active_tab().is_some_and(|t| t.presentation_mode);
        if !is_presentation {
            let tab_h = (TAB_BAR_HEIGHT * scale).round();
            let tool_h = (TOOLBAR_HEIGHT * scale).round();
            let status_h = (STATUS_BAR_HEIGHT * scale).round();

            // 2. Tab bar
            self.draw_tab_bar(app, fb, &mut layout, tab_h, theme, font_scale);

            // 3. Toolbar
            self.draw_toolbar(app, fb, &mut layout, tab_h, tool_h, theme, font_scale);

            // 4. Collapsible sidebar
            if let Some(panel) = app.active_panel {
                let side_w = (app.sidebar_width * scale).round();
                let side_rect = Rect::new(
                    0.0,
                    tab_h + tool_h,
                    side_w,
                    (win_h as f32 - status_h).max(tab_h + tool_h),
                );
                self.draw_sidebar(app, panel, fb, &mut layout, side_rect, theme, font_scale);
            }

            // 5. Diagnostics banner (if document emitted non-fatal warnings).
            if let Some(tab) = app.active_tab()
                && !tab.warnings.is_empty()
                && !tab.warnings_dismissed
            {
                let banner_h = (26.0 * scale).round();
                let banner = Rect::new(
                    canvas_rect.x0,
                    canvas_rect.y0,
                    canvas_rect.x1,
                    canvas_rect.y0 + banner_h,
                );
                fb.fill_rect(
                    banner.x0 as i32,
                    banner.y0 as i32,
                    banner.x1 as i32,
                    banner.y1 as i32,
                    theme.warning_bg,
                );
                let first = tab.warnings.first().map_or("", String::as_str);
                let msg = format!("Warning ({}): {first} [Dismiss]", tab.warnings.len());
                self.draw_str(
                    fb,
                    banner.x0 as i32 + 8,
                    banner.y0 as i32 + 6,
                    &msg,
                    font_scale,
                    banner.x1 as i32 - 8,
                    theme.text,
                );
                layout.regions.push(UiHitRegion {
                    rect: banner,
                    target: UiHitTarget::DismissWarnings,
                });
            }

            // 6. Status bar
            self.draw_status_bar(app, fb, status_h, theme, font_scale);
        }

        // 7. Modal overlay
        if let Some(modal) = &app.modal {
            self.draw_modal(app, modal, fb, &mut layout, theme, font_scale);
        }

        layout
    }

    fn draw_canvas(
        &self,
        app: &ViewerApp,
        fb: &mut Framebuffer,
        layout: &mut UiLayout,
        canvas_rect: Rect,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let Some(tab) = app.active_tab() else {
            if let Some(load) = app.pending_http_loads().first() {
                let x = canvas_rect.x0 as i32 + 32;
                let y = canvas_rect.y0 as i32 + 32;
                let prog = match load.progress.total_bytes {
                    Some(total) if total > 0 => format!(
                        "Loading {} ({} / {} bytes)...",
                        load.url, load.progress.downloaded_bytes, total
                    ),
                    _ => format!(
                        "Loading {} ({} bytes)...",
                        load.url, load.progress.downloaded_bytes
                    ),
                };
                self.draw_str(
                    fb,
                    x,
                    y,
                    &prog,
                    font_scale,
                    canvas_rect.x1 as i32 - 16,
                    theme.text,
                );
                let btn_w = 84 * font_scale;
                let btn_h = 22 * font_scale;
                let by = y + 20 * font_scale;
                fb.fill_rect(x, by, x + btn_w, by + btn_h, theme.surface_bg);
                fb.stroke_rect(x, by, x + btn_w, by + btn_h, 1, theme.border);
                self.draw_str(
                    fb,
                    x + 10,
                    by + 6,
                    "Cancel",
                    font_scale,
                    x + btn_w - 4,
                    theme.text,
                );
                layout.regions.push(UiHitRegion {
                    rect: Rect::new(x as f32, by as f32, (x + btn_w) as f32, (by + btn_h) as f32),
                    target: UiHitTarget::CancelHttpLoad(load.tab_id),
                });
            } else {
                self.draw_str(
                    fb,
                    canvas_rect.x0 as i32 + 32,
                    canvas_rect.y0 as i32 + 32,
                    "RuPDF Viewer - Press Ctrl+O to open a document or F1 for shortcuts.",
                    font_scale,
                    canvas_rect.x1 as i32 - 16,
                    theme.text_muted,
                );
            }
            return;
        };

        // If a presentation transition is animating, blit its composited RGBA8 frame directly.
        if tab.transitions.is_active()
            && let Some(frame) = tab.transitions.current_frame()
        {
            fb.blit_scaled_rgba8(
                canvas_rect,
                frame.width,
                frame.height,
                &frame.pixels,
                canvas_rect,
            );
            return;
        }

        if tab.document.needs_password() {
            self.draw_str(
                fb,
                canvas_rect.x0 as i32 + 32,
                canvas_rect.y0 as i32 + 32,
                "This PDF is encrypted. Enter the password to view.",
                font_scale,
                canvas_rect.x1 as i32 - 16,
                theme.text,
            );
            return;
        }

        let (scroll_x, scroll_y) = tab.viewport.scroll();
        let tab_id = tab.id.0;
        let doc_gen = tab.cache.generation();
        let fp = tab.color.settings.cache_fingerprint();
        let rot_q = tab.viewport.rotation().quadrants();

        for placed in tab.viewport.visible_placements() {
            let page_win = Rect::new(
                canvas_rect.x0 + placed.canvas_rect.x0 - scroll_x,
                canvas_rect.y0 + placed.canvas_rect.y0 - scroll_y,
                canvas_rect.x0 + placed.canvas_rect.x1 - scroll_x,
                canvas_rect.y0 + placed.canvas_rect.y1 - scroll_y,
            );
            let clipped = page_win.intersect(canvas_rect);
            if clipped.is_empty() {
                continue;
            }
            // Paper backdrop & drop shadow.
            fb.fill_rect(
                clipped.x0 as i32 + 4,
                clipped.y0 as i32 + 4,
                clipped.x1 as i32 + 4,
                clipped.y1 as i32 + 4,
                [12, 14, 18, 120],
            );
            fb.fill_rect(
                clipped.x0 as i32,
                clipped.y0 as i32,
                clipped.x1 as i32,
                clipped.y1 as i32,
                [245, 245, 245, 255],
            );

            // Progressive low-res preview fallback behind missing crisp tiles.
            let pkey = PreviewKey {
                tab_id,
                doc_generation: doc_gen,
                page: placed.page,
                rotation_quadrants: rot_q,
                color_fingerprint: fp,
            };
            if let Some(preview) = tab.cache.peek_preview(pkey) {
                fb.blit_scaled_rgba8(
                    page_win,
                    preview.width,
                    preview.height,
                    &preview.pixels,
                    canvas_rect,
                );
            }

            // Crisp cached tiles.
            for (tkey, area) in visible_tile_specs(&placed, &tab.viewport, tab_id, doc_gen, fp) {
                if let Some(tile) = tab.cache.peek_tile(tkey) {
                    let dx = (page_win.x0.round() as i32) + area.x0;
                    let dy = (page_win.y0.round() as i32) + area.y0;
                    fb.blit_rgba8(dx, dy, tile.width, tile.height, &tile.pixels, canvas_rect);
                }
            }

            // --- Page Overlays ---
            let map_page_quad = |q: Quad| -> Rect {
                let b = q.bounds();
                let p0 = placed.page_to_canvas(Point::new(b.x0, b.y0));
                let p1 = placed.page_to_canvas(Point::new(b.x1, b.y1));
                Rect::new(
                    canvas_rect.x0 + p0.x.min(p1.x) - scroll_x,
                    canvas_rect.y0 + p0.y.min(p1.y) - scroll_y,
                    canvas_rect.x0 + p0.x.max(p1.x) - scroll_x,
                    canvas_rect.y0 + p0.y.max(p1.y) - scroll_y,
                )
                .intersect(canvas_rect)
            };

            // Search hit highlights.
            for (hit_idx, hit) in tab.search.hits_on_page(placed.page) {
                let is_active = tab.search.active_hit == Some(hit_idx);
                let fill = if is_active {
                    [255, 150, 30, 120]
                } else {
                    [255, 235, 60, 95]
                };
                for &q in &hit.quads {
                    let r = map_page_quad(q);
                    if !r.is_empty() {
                        fb.fill_rect(r.x0 as i32, r.y0 as i32, r.x1 as i32, r.y1 as i32, fill);
                    }
                }
            }

            // Text selection quads.
            if let Some(sel) = &tab.selection
                && sel.page == placed.page
            {
                for &q in &sel.quads {
                    let r = map_page_quad(q);
                    if !r.is_empty() {
                        fb.fill_rect(
                            r.x0 as i32,
                            r.y0 as i32,
                            r.x1 as i32,
                            r.y1 as i32,
                            [60, 140, 255, 110],
                        );
                    }
                }
            }

            // Hyperlink highlight overlay (`L`).
            if tab.link_highlights
                && let Ok(links) = tab.document.page(placed.page).and_then(|p| p.links())
            {
                for link in links {
                    for q in link.areas {
                        let r = map_page_quad(q);
                        if !r.is_empty() {
                            fb.stroke_rect(
                                r.x0 as i32,
                                r.y0 as i32,
                                r.x1 as i32,
                                r.y1 as i32,
                                2,
                                [40, 140, 255, 220],
                            );
                        }
                    }
                }
            }

            // Form field highlight overlay (`F`) & focused widget outline.
            if let Some(file) = tab.document.pdf_file() {
                let focused = tab.forms.interaction.focused();
                if tab.form_highlights || focused.is_some_and(|(p, _)| p == placed.page) {
                    let form = Form::new(file);
                    for field in form.fields() {
                        for widget in field.widgets() {
                            if widget.page() != Some(placed.page) {
                                continue;
                            }
                            let is_focused = focused == widget.id().map(|id| (placed.page, id));
                            if !tab.form_highlights && !is_focused {
                                continue;
                            }
                            let pr = pdf_rect_to_page_rect(file, placed.page, widget.rect());
                            let r = map_page_quad(Quad::from_rect(pr));
                            if !r.is_empty() {
                                fb.fill_rect(
                                    r.x0 as i32,
                                    r.y0 as i32,
                                    r.x1 as i32,
                                    r.y1 as i32,
                                    if is_focused {
                                        [90, 175, 255, 90]
                                    } else {
                                        [110, 170, 240, 55]
                                    },
                                );
                                fb.stroke_rect(
                                    r.x0 as i32,
                                    r.y0 as i32,
                                    r.x1 as i32,
                                    r.y1 as i32,
                                    if is_focused { 2 } else { 1 },
                                    [45, 130, 240, 230],
                                );
                                if is_focused
                                    && let Some(session) = tab.forms.interaction.text_session()
                                {
                                    self.draw_str(
                                        fb,
                                        r.x0 as i32 + 3,
                                        r.y0 as i32 + 3,
                                        &format!("{}|", session.text()),
                                        font_scale,
                                        r.x1 as i32 - 2,
                                        [16, 16, 16, 255],
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // Pending redaction areas overlay.
            for area in &tab.redaction.pending_areas {
                if area.page != placed.page {
                    continue;
                }
                for &q in &area.quads {
                    let r = map_page_quad(q);
                    if !r.is_empty() {
                        fb.fill_rect(
                            r.x0 as i32,
                            r.y0 as i32,
                            r.x1 as i32,
                            r.y1 as i32,
                            [220, 40, 40, 95],
                        );
                        fb.stroke_rect(
                            r.x0 as i32,
                            r.y0 as i32,
                            r.x1 as i32,
                            r.y1 as i32,
                            2,
                            [255, 60, 60, 240],
                        );
                    }
                }
            }
        }
    }

    fn draw_tab_bar(
        &self,
        app: &ViewerApp,
        fb: &mut Framebuffer,
        layout: &mut UiLayout,
        tab_h: f32,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let w = fb.width() as i32;
        let h = tab_h as i32;
        fb.fill_rect(0, 0, w, h, theme.chrome_bg);
        fb.fill_rect(0, h - 1, w, h, theme.border);

        let mut x = 6_i32;
        let tab_w = (180.0 * app.ui_scale).round() as i32;
        let tab_count = app.tabs().len();
        for (idx, tab) in app.tabs().iter().enumerate() {
            let active = idx == app.active_tab_index();
            let bg = if active {
                theme.surface_bg
            } else {
                theme.chrome_bg
            };
            let rect = Rect::new(x as f32, 2.0, (x + tab_w) as f32, (h - 2) as f32);
            fb.fill_rect(x, 2, x + tab_w, h - 2, bg);
            fb.stroke_rect(x, 2, x + tab_w, h - 2, 1, theme.border);
            let dirty = if tab.is_dirty() { "*" } else { "" };
            let title = format!("{dirty}{}", tab.title);
            let right_controls = if active && tab_count > 1 { 48 } else { 22 };
            self.draw_str(
                fb,
                x + 6,
                (h - 7 * font_scale) / 2,
                &title,
                font_scale,
                x + tab_w - right_controls,
                theme.text,
            );
            layout.regions.push(UiHitRegion {
                rect,
                target: UiHitTarget::SelectTab(idx),
            });
            if active && tab_count > 1 {
                if idx > 0 {
                    let left_rect = Rect::new(
                        (x + tab_w - 46) as f32,
                        4.0,
                        (x + tab_w - 34) as f32,
                        (h - 4) as f32,
                    );
                    self.draw_str(
                        fb,
                        x + tab_w - 44,
                        (h - 7 * font_scale) / 2,
                        "<",
                        font_scale,
                        x + tab_w - 34,
                        theme.text_muted,
                    );
                    layout.regions.push(UiHitRegion {
                        rect: left_rect,
                        target: UiHitTarget::MoveTab {
                            from: idx,
                            to: idx - 1,
                        },
                    });
                }
                if idx + 1 < tab_count {
                    let right_rect = Rect::new(
                        (x + tab_w - 33) as f32,
                        4.0,
                        (x + tab_w - 21) as f32,
                        (h - 4) as f32,
                    );
                    self.draw_str(
                        fb,
                        x + tab_w - 31,
                        (h - 7 * font_scale) / 2,
                        ">",
                        font_scale,
                        x + tab_w - 21,
                        theme.text_muted,
                    );
                    layout.regions.push(UiHitRegion {
                        rect: right_rect,
                        target: UiHitTarget::MoveTab {
                            from: idx,
                            to: idx + 1,
                        },
                    });
                }
            }
            let close_rect = Rect::new(
                (x + tab_w - 20) as f32,
                4.0,
                (x + tab_w - 4) as f32,
                (h - 4) as f32,
            );
            self.draw_str(
                fb,
                x + tab_w - 16,
                (h - 7 * font_scale) / 2,
                "x",
                font_scale,
                x + tab_w - 2,
                theme.text_muted,
            );
            layout.regions.push(UiHitRegion {
                rect: close_rect,
                target: UiHitTarget::CloseTab(idx),
            });
            x += tab_w + 4;
        }

        // Pending background HTTP downloads shown as cancellable pills in the tab bar.
        for load in app.pending_http_loads() {
            let pill_w = (150.0 * app.ui_scale).round() as i32;
            if x + pill_w > w - 40 {
                break;
            }
            fb.fill_rect(x, 3, x + pill_w, h - 3, theme.chrome_bg);
            fb.stroke_rect(x, 3, x + pill_w, h - 3, 1, theme.accent_bg);
            let label = format!("... {}", load.title);
            self.draw_str(
                fb,
                x + 6,
                (h - 7 * font_scale) / 2,
                &label,
                font_scale,
                x + pill_w - 20,
                theme.text_muted,
            );
            self.draw_str(
                fb,
                x + pill_w - 16,
                (h - 7 * font_scale) / 2,
                "x",
                font_scale,
                x + pill_w - 2,
                theme.text,
            );
            layout.regions.push(UiHitRegion {
                rect: Rect::new(
                    (x + pill_w - 20) as f32,
                    4.0,
                    (x + pill_w - 3) as f32,
                    (h - 4) as f32,
                ),
                target: UiHitTarget::CancelHttpLoad(load.tab_id),
            });
            x += pill_w + 4;
        }

        // "+" button to open another document tab.
        let plus_w = 28 * font_scale;
        let plus_rect = Rect::new(x as f32, 3.0, (x + plus_w) as f32, (h - 3) as f32);
        fb.fill_rect(x, 3, x + plus_w, h - 3, theme.surface_bg);
        self.draw_str(
            fb,
            x + 8,
            (h - 7 * font_scale) / 2,
            "+",
            font_scale,
            x + plus_w,
            theme.text,
        );
        layout.regions.push(UiHitRegion {
            rect: plus_rect,
            target: UiHitTarget::Action(Action::OpenFileDialog),
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal toolbar pass receiving resolved geometry and theme"
    )]
    fn draw_toolbar(
        &self,
        app: &ViewerApp,
        fb: &mut Framebuffer,
        layout: &mut UiLayout,
        tab_h: f32,
        tool_h: f32,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let w = fb.width() as i32;
        let y0 = tab_h as i32;
        let y1 = (tab_h + tool_h) as i32;
        fb.fill_rect(0, y0, w, y1, theme.chrome_bg);
        fb.fill_rect(0, y1 - 1, w, y1, theme.border);

        let buttons: &[(&str, UiHitTarget)] = &[
            ("Open", UiHitTarget::Action(Action::OpenFileDialog)),
            ("Save", UiHitTarget::Action(Action::Save)),
            ("<", UiHitTarget::Action(Action::PrevPage)),
            (">", UiHitTarget::Action(Action::NextPage)),
            ("-", UiHitTarget::Action(Action::ZoomOut)),
            ("+", UiHitTarget::Action(Action::ZoomIn)),
            ("FitW", UiHitTarget::Action(Action::FitWidth)),
            ("FitP", UiHitTarget::Action(Action::FitPage)),
            ("Rot", UiHitTarget::Action(Action::RotateCw)),
            ("Mode", UiHitTarget::Action(Action::CycleViewMode)),
            ("Dark", UiHitTarget::Action(Action::ToggleDarkMode)),
            ("Outl", UiHitTarget::Panel(PanelKind::Outline)),
            ("Thmb", UiHitTarget::Panel(PanelKind::Thumbnails)),
            ("Layr", UiHitTarget::Panel(PanelKind::Layers)),
            ("Find", UiHitTarget::Panel(PanelKind::Search)),
            ("Ann", UiHitTarget::Panel(PanelKind::Annotations)),
            ("Form", UiHitTarget::Panel(PanelKind::Forms)),
            ("Rdct", UiHitTarget::Panel(PanelKind::Redaction)),
            ("Sig", UiHitTarget::Panel(PanelKind::Signatures)),
            ("Hist", UiHitTarget::Panel(PanelKind::History)),
            ("JS", UiHitTarget::Panel(PanelKind::JsConsole)),
            ("Colr", UiHitTarget::Panel(PanelKind::Color)),
            ("Alt", UiHitTarget::Panel(PanelKind::AltText)),
            ("Med", UiHitTarget::Panel(PanelKind::Media)),
            ("HC", UiHitTarget::ToggleHighContrast),
            ("?", UiHitTarget::Action(Action::ToggleHelp)),
        ];

        let mut x = 6_i32;
        for (label, target) in buttons {
            let bw = (label.len() as i32 * 6 * font_scale) + 12;
            if x + bw > w - 4 {
                break;
            }
            let is_active = matches!(target, UiHitTarget::Panel(p) if app.active_panel == Some(*p));
            let bg = if is_active {
                theme.accent_bg
            } else {
                theme.surface_bg
            };
            let fg = if is_active && app.high_contrast {
                [0, 0, 0, 255]
            } else {
                theme.text
            };
            fb.fill_rect(x, y0 + 4, x + bw, y1 - 4, bg);
            fb.stroke_rect(x, y0 + 4, x + bw, y1 - 4, 1, theme.border);
            self.draw_str(
                fb,
                x + 6,
                y0 + (y1 - y0 - 7 * font_scale) / 2,
                label,
                font_scale,
                x + bw - 2,
                fg,
            );
            layout.regions.push(UiHitRegion {
                rect: Rect::new(x as f32, (y0 + 4) as f32, (x + bw) as f32, (y1 - 4) as f32),
                target: target.clone(),
            });
            x += bw + 4;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal sidebar pass receiving resolved geometry and theme"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "dispatches all 11 interactive sidebar panels in one cohesive layout method"
    )]
    fn draw_sidebar(
        &self,
        app: &ViewerApp,
        panel: PanelKind,
        fb: &mut Framebuffer,
        layout: &mut UiLayout,
        rect: Rect,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let (x0, y0, x1, y1) = (
            rect.x0 as i32,
            rect.y0 as i32,
            rect.x1 as i32,
            rect.y1 as i32,
        );
        fb.fill_rect(x0, y0, x1, y1, theme.chrome_bg);
        fb.fill_rect(x1 - 1, y0, x1, y1, theme.border);

        let header_h = 26 * font_scale;
        fb.fill_rect(x0, y0, x1 - 1, y0 + header_h, theme.surface_bg);
        let scroll_btn_w = 22 * font_scale;
        let up_x = x1 - scroll_btn_w * 2 - 8;
        let dn_x = x1 - scroll_btn_w - 4;
        self.draw_str(
            fb,
            x0 + 8,
            y0 + 6,
            panel.title(),
            font_scale,
            up_x - 4,
            theme.text,
        );

        // Header vertical scroll controls (`^` / `v`) for long panel lists.
        for (bx, label, delta) in [(up_x, "^", -4_isize), (dn_x, "v", 4_isize)] {
            if bx > x0 + 40 {
                fb.fill_rect(
                    bx,
                    y0 + 3,
                    bx + scroll_btn_w,
                    y0 + header_h - 3,
                    theme.chrome_bg,
                );
                fb.stroke_rect(
                    bx,
                    y0 + 3,
                    bx + scroll_btn_w,
                    y0 + header_h - 3,
                    1,
                    theme.border,
                );
                self.draw_str(
                    fb,
                    bx + 6 * font_scale,
                    y0 + 6,
                    label,
                    font_scale,
                    bx + scroll_btn_w - 2,
                    theme.text,
                );
                layout.regions.push(UiHitRegion {
                    rect: Rect::new(
                        bx as f32,
                        (y0 + 3) as f32,
                        (bx + scroll_btn_w) as f32,
                        (y0 + header_h - 3) as f32,
                    ),
                    target: UiHitTarget::PanelScroll(delta),
                });
            }
        }

        let Some(tab) = app.active_tab() else {
            return;
        };
        let row_h = 20 * font_scale;
        let mut y = y0 + header_h + 6;
        let raw_scroll = tab.panel_scroll(panel);

        let draw_small_btn = |this: &Self,
                              fb: &mut Framebuffer,
                              layout: &mut UiLayout,
                              bx: i32,
                              by: i32,
                              bw: i32,
                              bh: i32,
                              label: &str,
                              bg: [u8; 4],
                              target: UiHitTarget| {
            fb.fill_rect(bx, by, bx + bw, by + bh, bg);
            fb.stroke_rect(bx, by, bx + bw, by + bh, 1, theme.border);
            this.draw_str(
                fb,
                bx + 4,
                by + 3,
                label,
                font_scale,
                bx + bw - 2,
                theme.text,
            );
            layout.regions.push(UiHitRegion {
                rect: Rect::new(bx as f32, by as f32, (bx + bw) as f32, (by + bh) as f32),
                target,
            });
        };

        match panel {
            PanelKind::Outline => {
                let rows = tab.outline.rows();
                if rows.is_empty() {
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        "(No outline)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                }
                let start = raw_scroll.min(rows.len().saturating_sub(1));
                for (idx, row) in rows.iter().enumerate().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    let indent = (row.depth as i32 * 12).min(96);
                    let marker = if !row.has_children {
                        " "
                    } else if row.expanded {
                        "-"
                    } else {
                        "+"
                    };
                    let text = format!("{marker} {}", row.title);
                    if idx == tab.outline.selected() {
                        fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.surface_bg);
                    }
                    self.draw_str(
                        fb,
                        x0 + 8 + indent,
                        y + 4,
                        &text,
                        font_scale,
                        x1 - 8,
                        theme.text,
                    );
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + row_h) as f32),
                        target: UiHitTarget::OutlineRow(idx),
                    });
                    y += row_h;
                }
            }
            PanelKind::Thumbnails => {
                let tab_id = tab.id.0;
                let doc_gen = tab.cache.generation();
                let fp = tab.color.settings.cache_fingerprint();
                let thumb_h = 110 * font_scale;
                let page_count = tab.viewport.page_count();
                let start = raw_scroll.min(page_count.saturating_sub(1));
                let is_pdf = tab.document.pdf_file().is_some();
                for page in start..page_count {
                    if y + thumb_h > y1 {
                        break;
                    }
                    let active = page == tab.viewport.current_page();
                    let box_rect = Rect::new(
                        (x0 + 16) as f32,
                        y as f32,
                        (x1 - 16) as f32,
                        (y + thumb_h - 18) as f32,
                    );
                    let tkey = ThumbnailKey {
                        tab_id,
                        doc_generation: doc_gen,
                        page,
                        color_fingerprint: fp,
                    };
                    if let Some(bmp) = tab.cache.peek_thumbnail(tkey) {
                        draw_thumb_in_box(fb, bmp, box_rect, rect);
                    } else {
                        fb.fill_rect(x0 + 16, y, x1 - 16, y + thumb_h - 18, theme.surface_bg);
                    }
                    if active {
                        fb.stroke_rect(
                            x0 + 14,
                            y - 2,
                            x1 - 14,
                            y + thumb_h - 16,
                            2,
                            theme.accent_bg,
                        );
                    }
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + thumb_h) as f32),
                        target: UiHitTarget::ThumbnailPage(page),
                    });
                    let btn_w = 18 * font_scale;
                    let label_y = y + thumb_h - 15 * font_scale;
                    self.draw_str(
                        fb,
                        x0 + 16,
                        label_y + 2,
                        &format!("Page {}", page + 1),
                        font_scale,
                        x1 - 16 - btn_w * 3 - 8,
                        theme.text,
                    );
                    if is_pdf && page_count > 1 {
                        let bh = 14 * font_scale;
                        if page > 0 {
                            draw_small_btn(
                                self,
                                fb,
                                layout,
                                x1 - 16 - btn_w * 3 - 6,
                                label_y,
                                btn_w,
                                bh,
                                "^",
                                theme.surface_bg,
                                UiHitTarget::MovePage {
                                    from: page,
                                    to: page - 1,
                                },
                            );
                        }
                        if page + 1 < page_count {
                            draw_small_btn(
                                self,
                                fb,
                                layout,
                                x1 - 16 - btn_w * 2 - 3,
                                label_y,
                                btn_w,
                                bh,
                                "v",
                                theme.surface_bg,
                                UiHitTarget::MovePage {
                                    from: page,
                                    to: page + 1,
                                },
                            );
                        }
                        draw_small_btn(
                            self,
                            fb,
                            layout,
                            x1 - 16 - btn_w,
                            label_y,
                            btn_w,
                            bh,
                            "x",
                            theme.surface_bg,
                            UiHitTarget::DeletePage(page),
                        );
                    }
                    y += thumb_h + 6;
                }
            }
            PanelKind::Layers => {
                let rows = tab.layers.rows();
                if rows.is_empty() {
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        "(No layers)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                }
                let start = raw_scroll.min(rows.len().saturating_sub(1));
                for row in rows.iter().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    let indent = (row.depth as i32 * 12).min(96);
                    let box_str = match row.visibility {
                        Some(LayerVisibility::Shown) => "[x]",
                        Some(LayerVisibility::Hidden) => "[ ]",
                        None => "   ",
                    };
                    let lock = if row.locked { " [L]" } else { "" };
                    let text = format!("{box_str} {}{lock}", row.name);
                    self.draw_str(
                        fb,
                        x0 + 8 + indent,
                        y + 4,
                        &text,
                        font_scale,
                        x1 - 8,
                        theme.text,
                    );
                    if let Some(id) = row.id
                        && !row.locked
                    {
                        layout.regions.push(UiHitRegion {
                            rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + row_h) as f32),
                            target: UiHitTarget::ToggleLayer(id),
                        });
                    }
                    y += row_h;
                }
            }
            PanelKind::Search => {
                let cursor = if tab.search.input_focused { "_" } else { "" };
                fb.fill_rect(x0 + 6, y, x1 - 6, y + row_h, theme.surface_bg);
                self.draw_str(
                    fb,
                    x0 + 10,
                    y + 4,
                    &format!("Find: {}{cursor}", tab.search.query),
                    font_scale,
                    x1 - 10,
                    theme.text,
                );
                layout.regions.push(UiHitRegion {
                    rect: Rect::new(
                        (x0 + 6) as f32,
                        y as f32,
                        (x1 - 6) as f32,
                        (y + row_h) as f32,
                    ),
                    target: UiHitTarget::Action(Action::FocusSearch),
                });
                y += row_h + 6;
                if let Some(msg) = &tab.search.status_message {
                    self.draw_str(fb, x0 + 8, y, msg, font_scale, x1 - 8, theme.text_muted);
                    y += row_h;
                }
                let start = raw_scroll.min(tab.search.hits.len().saturating_sub(1));
                for (idx, hit) in tab.search.hits.iter().enumerate().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    if tab.search.active_hit == Some(idx) {
                        fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.accent_bg);
                    }
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y + 4,
                        &format!("#{} Page {}", idx + 1, hit.page + 1),
                        font_scale,
                        x1 - 8,
                        theme.text,
                    );
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + row_h) as f32),
                        target: UiHitTarget::SearchHit(idx),
                    });
                    y += row_h;
                }
            }
            PanelKind::Annotations => {
                let tool = tab
                    .annotations
                    .active_tool
                    .unwrap_or(tab.annotations.draft.kind);
                let tool_label = format!("Tool:{tool:?}");
                let bh = row_h - 2;
                let w_tool = (118 * font_scale).min((x1 - x0) / 2);
                let w_add = 42 * font_scale;
                let w_hi = 38 * font_scale;
                draw_small_btn(
                    self,
                    fb,
                    layout,
                    x0 + 6,
                    y,
                    w_tool,
                    bh,
                    &tool_label,
                    theme.surface_bg,
                    UiHitTarget::CycleAnnotationTool,
                );
                if x0 + 10 + w_tool + w_add < x1 {
                    draw_small_btn(
                        self,
                        fb,
                        layout,
                        x0 + 10 + w_tool,
                        y,
                        w_add,
                        bh,
                        "+Add",
                        theme.accent_bg,
                        UiHitTarget::CreateAnnotation(None),
                    );
                }
                if x0 + 14 + w_tool + w_add + w_hi < x1 {
                    draw_small_btn(
                        self,
                        fb,
                        layout,
                        x0 + 14 + w_tool + w_add,
                        y,
                        w_hi,
                        bh,
                        "+Hi",
                        theme.surface_bg,
                        UiHitTarget::CreateAnnotation(Some(AnnotationKind::Highlight)),
                    );
                }
                y += row_h + 4;

                self.draw_str(
                    fb,
                    x0 + 8,
                    y,
                    &format!(
                        "Page annotations: {}",
                        tab.annotations.page_annotations.len()
                    ),
                    font_scale,
                    x1 - 8,
                    theme.text_muted,
                );
                y += row_h;

                let annots = &tab.annotations.page_annotations;
                let start = raw_scroll.min(annots.len().saturating_sub(1));
                let del_w = 32 * font_scale;
                let op_w = 28 * font_scale;
                for (idx, annot) in annots.iter().enumerate().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    if tab.annotations.selected == Some(idx) {
                        fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.surface_bg);
                    }
                    let line = if annot.contents.is_empty() {
                        annot.subtype_name.clone()
                    } else {
                        format!("{}: {}", annot.subtype_name, annot.contents)
                    };
                    let text_right = x1 - del_w - op_w - 14;
                    self.draw_str(fb, x0 + 8, y + 4, &line, font_scale, text_right, theme.text);
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(
                            x0 as f32,
                            y as f32,
                            text_right.max(x0 + 24) as f32,
                            (y + row_h) as f32,
                        ),
                        target: UiHitTarget::SelectAnnotation(idx),
                    });
                    draw_small_btn(
                        self,
                        fb,
                        layout,
                        x1 - del_w - op_w - 10,
                        y + 1,
                        op_w,
                        row_h - 3,
                        "Op",
                        theme.surface_bg,
                        UiHitTarget::CycleAnnotationOpacity(annot.index),
                    );
                    draw_small_btn(
                        self,
                        fb,
                        layout,
                        x1 - del_w - 6,
                        y + 1,
                        del_w,
                        row_h - 3,
                        "Del",
                        theme.surface_bg,
                        UiHitTarget::DeleteAnnotation(annot.index),
                    );
                    y += row_h;
                }
            }
            PanelKind::Forms => {
                let reset_w = 54 * font_scale;
                self.draw_str(
                    fb,
                    x0 + 8,
                    y + 3,
                    &format!("Fields: {}", tab.forms.fields.len()),
                    font_scale,
                    x1 - reset_w - 12,
                    theme.text_muted,
                );
                draw_small_btn(
                    self,
                    fb,
                    layout,
                    x1 - reset_w - 6,
                    y,
                    reset_w,
                    row_h - 2,
                    "Reset",
                    theme.surface_bg,
                    UiHitTarget::ResetFormFields,
                );
                y += row_h + 4;

                let fields = &tab.forms.fields;
                let start = raw_scroll.min(fields.len().saturating_sub(1));
                let clr_w = 32 * font_scale;
                for (idx, field) in fields.iter().enumerate().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    if tab.forms.selected == Some(idx) {
                        fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.surface_bg);
                    }
                    let val_str = match (&field.kind, &field.value) {
                        (Some(FieldKind::CheckBox), FieldValue::Button(v))
                            if !v.is_empty() && v != "Off" =>
                        {
                            "[x]".to_owned()
                        }
                        (Some(FieldKind::CheckBox), _) => "[ ]".to_owned(),
                        (_, FieldValue::Text(t)) if !t.is_empty() => format!("= {t}"),
                        (_, FieldValue::Choices(c)) if !c.is_empty() => {
                            format!("= {}", c.join(","))
                        }
                        (_, FieldValue::Button(b)) if !b.is_empty() => format!("= {b}"),
                        (Some(k), _) => format!("({k:?})"),
                        (None, _) => String::new(),
                    };
                    let line = format!("{} {val_str}", field.full_name);
                    let row_right = if field.read_only {
                        x1 - 8
                    } else {
                        x1 - clr_w - 10
                    };
                    self.draw_str(fb, x0 + 8, y + 4, &line, font_scale, row_right, theme.text);
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(
                            x0 as f32,
                            y as f32,
                            row_right.max(x0 + 24) as f32,
                            (y + row_h) as f32,
                        ),
                        target: UiHitTarget::ActivateFormField(idx),
                    });
                    if !field.read_only {
                        draw_small_btn(
                            self,
                            fb,
                            layout,
                            x1 - clr_w - 6,
                            y + 1,
                            clr_w,
                            row_h - 3,
                            "Clr",
                            theme.surface_bg,
                            UiHitTarget::ClearFormField(idx),
                        );
                    }
                    y += row_h;
                }
            }
            PanelKind::Redaction => {
                let bh = row_h - 2;
                let w_mark = 54 * font_scale;
                let w_apply = 54 * font_scale;
                let w_clear = 54 * font_scale;
                draw_small_btn(
                    self,
                    fb,
                    layout,
                    x0 + 6,
                    y,
                    w_mark,
                    bh,
                    "+Mark",
                    theme.surface_bg,
                    UiHitTarget::MarkRedactionFromSelection,
                );
                if x0 + 10 + w_mark + w_apply < x1 {
                    draw_small_btn(
                        self,
                        fb,
                        layout,
                        x0 + 10 + w_mark,
                        y,
                        w_apply,
                        bh,
                        "Apply",
                        theme.accent_bg,
                        UiHitTarget::ApplyRedactions,
                    );
                }
                if x0 + 14 + w_mark + w_apply + w_clear < x1 {
                    draw_small_btn(
                        self,
                        fb,
                        layout,
                        x0 + 14 + w_mark + w_apply,
                        y,
                        w_clear,
                        bh,
                        "Clear",
                        theme.surface_bg,
                        UiHitTarget::ClearPendingRedactions,
                    );
                }
                y += row_h + 4;

                self.draw_str(
                    fb,
                    x0 + 8,
                    y,
                    &format!("Pending areas: {}", tab.redaction.pending_areas.len()),
                    font_scale,
                    x1 - 8,
                    theme.text,
                );
                y += row_h;

                if let Some(status) = &tab.redaction.verification_status {
                    let msg = match status {
                        Ok(()) => "Verified: target text absent".to_owned(),
                        Err(err) => format!("Verify failed: {err}"),
                    };
                    self.draw_str(fb, x0 + 8, y, &msg, font_scale, x1 - 8, theme.text_muted);
                    y += row_h;
                }
                if let Some(report) = &tab.redaction.last_report
                    && y + row_h <= y1
                {
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        &format!(
                            "Last: {} glyphs, {} imgs",
                            report.removed_glyphs,
                            report.blanked_images + report.removed_images
                        ),
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                    y += row_h;
                }

                let start = raw_scroll.min(tab.redaction.pending_areas.len().saturating_sub(1));
                for (idx, area) in tab.redaction.pending_areas.iter().enumerate().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    self.draw_str(
                        fb,
                        x0 + 12,
                        y + 3,
                        &format!(
                            "#{}: Page {} ({} quad(s))",
                            idx + 1,
                            area.page + 1,
                            area.quads.len()
                        ),
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                    y += row_h;
                }
            }
            PanelKind::Signatures => {
                let sign_w = 82 * font_scale;
                draw_small_btn(
                    self,
                    fb,
                    layout,
                    x0 + 6,
                    y,
                    sign_w,
                    row_h - 2,
                    "Sign PDF...",
                    theme.accent_bg,
                    UiHitTarget::PromptSignPdf,
                );
                y += row_h + 4;

                if let Some(msg) = &tab.signatures.status_message
                    && y + row_h <= y1
                {
                    self.draw_str(fb, x0 + 8, y, msg, font_scale, x1 - 8, theme.text_muted);
                    y += row_h;
                }

                if tab.signatures.reports.is_empty() && tab.signatures.fields.is_empty() {
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        "(No digital signatures)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                }

                let unsigned_fields: Vec<_> = tab
                    .signatures
                    .fields
                    .iter()
                    .filter(|f| !f.is_signed)
                    .collect();
                let total_entries = tab.signatures.reports.len() + unsigned_fields.len();
                let start = raw_scroll.min(total_entries.saturating_sub(1));
                let btn_w = 42 * font_scale;

                for entry_idx in start..total_entries {
                    if entry_idx < tab.signatures.reports.len() {
                        let report = &tab.signatures.reports[entry_idx];
                        if y + row_h * 5 > y1 && y > y0 + header_h + row_h * 2 {
                            break;
                        }
                        let signer = report.signer_name.as_deref().unwrap_or("Unknown");
                        self.draw_str(
                            fb,
                            x0 + 8,
                            y + 3,
                            &format!("{}: {signer}", report.field_name),
                            font_scale,
                            x1 - btn_w - 10,
                            theme.text,
                        );
                        draw_small_btn(
                            self,
                            fb,
                            layout,
                            x1 - btn_w - 6,
                            y + 1,
                            btn_w,
                            row_h - 3,
                            "Clear",
                            theme.surface_bg,
                            UiHitTarget::ClearSignature(report.field_name.clone()),
                        );
                        y += row_h;

                        let detail_lines = [
                            format!(
                                "Digest: {} | Sig: {:?}",
                                if report.digest_matches { "OK" } else { "BAD" },
                                report.signature_check
                            ),
                            SignaturesPanel::format_trust_summary(report),
                            SignaturesPanel::format_coverage_summary(report),
                            SignaturesPanel::format_later_changes_summary(report),
                        ];
                        for detail in detail_lines {
                            if y + row_h > y1 {
                                break;
                            }
                            self.draw_str(
                                fb,
                                x0 + 12,
                                y + 2,
                                &detail,
                                font_scale,
                                x1 - 8,
                                theme.text_muted,
                            );
                            y += row_h;
                        }
                        for change_line in SignaturesPanel::format_later_changes_details(report) {
                            if y + row_h > y1 {
                                break;
                            }
                            self.draw_str(
                                fb,
                                x0 + 16,
                                y + 2,
                                &format!("- {change_line}"),
                                font_scale,
                                x1 - 8,
                                theme.text_muted,
                            );
                            y += row_h;
                        }
                        y += 4;
                    } else {
                        let uf = unsigned_fields[entry_idx - tab.signatures.reports.len()];
                        if y + row_h > y1 {
                            break;
                        }
                        self.draw_str(
                            fb,
                            x0 + 8,
                            y + 3,
                            &format!("{} (Unsigned)", uf.field_name),
                            font_scale,
                            x1 - btn_w - 10,
                            theme.text,
                        );
                        draw_small_btn(
                            self,
                            fb,
                            layout,
                            x1 - btn_w - 6,
                            y + 1,
                            btn_w,
                            row_h - 3,
                            "Sign",
                            theme.surface_bg,
                            UiHitTarget::SignSignatureField(uf.field_name.clone()),
                        );
                        y += row_h;
                    }
                }
            }
            PanelKind::History => {
                if let Some(history) = &tab.history {
                    let entries = history.entries();
                    let start = raw_scroll.min(entries.len().saturating_sub(1));
                    for (idx, entry) in entries.iter().enumerate().skip(start) {
                        if y + row_h > y1 {
                            break;
                        }
                        if idx == history.position() {
                            fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.accent_bg);
                        }
                        self.draw_str(
                            fb,
                            x0 + 8,
                            y + 4,
                            &format!("{idx}. {}", entry.name),
                            font_scale,
                            x1 - 8,
                            theme.text,
                        );
                        layout.regions.push(UiHitRegion {
                            rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + row_h) as f32),
                            target: UiHitTarget::HistoryStep(idx),
                        });
                        y += row_h;
                    }
                }
            }
            PanelKind::JsConsole => {
                let js_label = if tab.js_console.is_enabled() {
                    "Disable JS"
                } else if tab.js_console.consent == JsConsentState::DisabledByCli {
                    "JS Disabled (-J)"
                } else {
                    "Enable JS"
                };
                let toggle_w = 112 * font_scale;
                draw_small_btn(
                    self,
                    fb,
                    layout,
                    x0 + 6,
                    y,
                    toggle_w.min(x1 - x0 - 12),
                    row_h - 2,
                    js_label,
                    if tab.js_console.is_enabled() {
                        theme.accent_bg
                    } else {
                        theme.surface_bg
                    },
                    UiHitTarget::ToggleJavaScript,
                );
                y += row_h + 4;

                fb.fill_rect(x0 + 6, y, x1 - 6, y + row_h, theme.surface_bg);
                self.draw_str(
                    fb,
                    x0 + 10,
                    y + 4,
                    &format!("> {}_", tab.js_console.input),
                    font_scale,
                    x1 - 10,
                    theme.text,
                );
                y += row_h + 6;
                let start = raw_scroll.min(tab.js_console.logs.len().saturating_sub(1));
                for entry in tab.js_console.logs.iter().rev().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        &entry.text,
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                    y += row_h;
                }
            }
            PanelKind::Color => {
                let info = [
                    format!("Mode: {:?}", tab.color.settings.filter_mode),
                    format!("Gamma: {:.2}", tab.color.settings.gamma),
                    format!(
                        "ICC: {}",
                        if tab.color.settings.icc_enabled {
                            "ON"
                        } else {
                            "OFF"
                        }
                    ),
                    format!(
                        "Overprint: {}",
                        if tab.color.settings.overprint_emulation {
                            "ON"
                        } else {
                            "OFF"
                        }
                    ),
                    format!("AA: {:?}", tab.color.settings.anti_aliasing),
                ];
                for line in info {
                    if y + row_h > y1 {
                        break;
                    }
                    self.draw_str(fb, x0 + 8, y, &line, font_scale, x1 - 8, theme.text);
                    y += row_h;
                }
                y += 4;
                self.draw_str(
                    fb,
                    x0 + 8,
                    y,
                    "Page Inks / Spots:",
                    font_scale,
                    x1 - 8,
                    theme.text_muted,
                );
                y += row_h;
                let start = raw_scroll.min(tab.color.page_inks.len().saturating_sub(1));
                for ink in tab.color.page_inks.iter().skip(start) {
                    if y + row_h > y1 {
                        break;
                    }
                    let enabled =
                        tab.color.settings.separations.get(ink).is_none_or(|s| {
                            s.behavior() != rupdf_color::SeparationBehavior::Disabled
                        });
                    let mark = if enabled { "[x]" } else { "[ ]" };
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y + 4,
                        &format!("{mark} {ink}"),
                        font_scale,
                        x1 - 8,
                        theme.text,
                    );
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + row_h) as f32),
                        target: UiHitTarget::ToggleSpotInk(ink.clone()),
                    });
                    y += row_h;
                }
            }
            PanelKind::AltText => {
                if let Some(msg) = &tab.alt_text.status_message
                    && y + row_h <= y1
                {
                    self.draw_str(fb, x0 + 8, y, msg, font_scale, x1 - 8, theme.text_muted);
                    y += row_h;
                }
                if tab.alt_text.items.is_empty() {
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        "(No figures on current page)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                } else {
                    let start = raw_scroll.min(tab.alt_text.items.len().saturating_sub(1));
                    for item in tab.alt_text.items.iter().skip(start) {
                        if y + row_h > y1 {
                            break;
                        }
                        let mark = if item.approved { "[ok]" } else { "[?]" };
                        let text = item.current_alt.as_deref().unwrap_or(&item.suggested_alt);
                        self.draw_str(
                            fb,
                            x0 + 8,
                            y + 3,
                            &format!("{mark} Fig {}: {text}", item.figure_index + 1),
                            font_scale,
                            x1 - 8,
                            theme.text,
                        );
                        y += row_h;
                    }
                }
            }
            PanelKind::Media => {
                self.draw_str(
                    fb,
                    x0 + 8,
                    y,
                    &format!(
                        "Read Aloud: {:?} ({:.1}x, {} sent.)",
                        tab.read_aloud.state(),
                        tab.read_aloud.rate(),
                        tab.read_aloud.sentences().len()
                    ),
                    font_scale,
                    x1 - 8,
                    theme.text,
                );
                y += row_h + 4;
                if tab.media.items.is_empty() {
                    self.draw_str(
                        fb,
                        x0 + 8,
                        y,
                        "(No media annotations on page)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                } else {
                    let start = raw_scroll.min(tab.media.items.len().saturating_sub(1));
                    for item in tab.media.items.iter().skip(start) {
                        if y + row_h > y1 {
                            break;
                        }
                        self.draw_str(
                            fb,
                            x0 + 8,
                            y + 3,
                            &format!("[{:?}] {}: {}", item.consent, item.kind.label(), item.title),
                            font_scale,
                            x1 - 8,
                            theme.text,
                        );
                        y += row_h;
                    }
                }
            }
        }
    }

    fn draw_status_bar(
        &self,
        app: &ViewerApp,
        fb: &mut Framebuffer,
        status_h: f32,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let w = fb.width() as i32;
        let h = fb.height() as i32;
        let y0 = (h - status_h as i32).max(0);
        fb.fill_rect(0, y0, w, h, theme.chrome_bg);
        fb.fill_rect(0, y0, w, y0 + 1, theme.border);

        let left = if let Some(tab) = app.active_tab() {
            let prefix = app
                .prefix
                .numeric_prefix()
                .map_or_else(String::new, |n| format!(" [{n}]"));
            let tooltip = tab
                .hover_tooltip
                .as_deref()
                .map_or(app.status_message.as_str(), |t| t);
            format!(
                "Page {} | {:.0} DPI | {}{prefix} | {tooltip}",
                tab.current_page_label(),
                tab.viewport.dpi(),
                tab.viewport.view_mode().label(),
            )
        } else {
            app.status_message.clone()
        };
        self.draw_str(
            fb,
            8,
            y0 + (h - y0 - 7 * font_scale) / 2,
            &left,
            font_scale,
            w - 8,
            theme.text_muted,
        );
    }

    fn draw_modal(
        &self,
        app: &ViewerApp,
        modal: &ModalDialog,
        fb: &mut Framebuffer,
        layout: &mut UiLayout,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let w = fb.width() as i32;
        let h = fb.height() as i32;
        fb.fill_rect(0, 0, w, h, theme.modal_scrim);

        let card_w = (w * 7 / 10).clamp(320, 760);
        let card_h = (h * 7 / 10).clamp(200, 560);
        let x0 = (w - card_w) / 2;
        let y0 = (h - card_h) / 2;
        let x1 = x0 + card_w;
        let y1 = y0 + card_h;

        fb.fill_rect(x0, y0, x1, y1, theme.surface_bg);
        fb.stroke_rect(x0, y0, x1, y1, 2, theme.border);

        let mut y = y0 + 14;
        let row_h = 16 * font_scale;
        let (title, body_lines): (&str, Vec<String>) = match modal {
            ModalDialog::Help => (
                "Keyboard Shortcuts (F1 / Esc to close)",
                app.keymap
                    .help_entries()
                    .into_iter()
                    .map(|e| format!("{:<18} {}", e.keys, e.description))
                    .collect(),
            ),
            ModalDialog::DocInfo => (
                "Document Information (i / Esc to close)",
                app.active_tab()
                    .map(|t| {
                        t.doc_info_lines()
                            .into_iter()
                            .map(|(k, v)| format!("{k}: {v}"))
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            ModalDialog::PasswordPrompt { input, error } => {
                let mut lines = vec![format!("Password: {}_", "*".repeat(input.chars().count()))];
                if let Some(err) = error {
                    lines.push(format!("Error: {err}"));
                }
                lines.push("Press Enter to unlock or Esc to cancel.".to_owned());
                ("Encrypted PDF Password", lines)
            }
            ModalDialog::ConfirmExternalUri { uri } => (
                "Open External Link?",
                vec![
                    format!("Target URI: {uri}"),
                    "Press Enter to open in your default handler, or Esc to cancel.".to_owned(),
                ],
            ),
            ModalDialog::ConfirmRemoteFile { path } => (
                "Open Remote File Link?",
                vec![
                    format!("Target file: {path}"),
                    "Press Enter to open, or Esc to cancel.".to_owned(),
                ],
            ),
            ModalDialog::ConfirmLaunch { target } => (
                "Launch External Application?",
                vec![
                    format!("Target: {target}"),
                    "Press Enter to confirm, or Esc to cancel.".to_owned(),
                ],
            ),
            ModalDialog::ConfirmCloseTab { title, .. } => (
                "Close Tab With Unsaved Changes?",
                vec![
                    format!("Tab '{title}' has unsaved PDF edits."),
                    "Choose Save (S), Discard (D / Enter), or Cancel (Esc).".to_owned(),
                ],
            ),
            ModalDialog::ConfirmQuitUnsaved { dirty_tabs } => (
                "Quit With Unsaved Changes?",
                vec![
                    format!("Unsaved tabs: {}", dirty_tabs.join(", ")),
                    "Choose Save (S), Discard (D / Enter), or Cancel (Esc).".to_owned(),
                ],
            ),
            ModalDialog::JsConsentPrompt => (
                "Enable Sandboxed Document JavaScript?",
                vec![
                    "Document JavaScript is disabled by default for safety.".to_owned(),
                    "Press Enter to enable sandboxed JS for this tab, or Esc to keep disabled."
                        .to_owned(),
                ],
            ),
            ModalDialog::Pkcs12PasswordPrompt { path, input, error } => {
                let mut lines = vec![
                    format!("Certificate: {}", path.display()),
                    format!("Password: {}_", "*".repeat(input.chars().count())),
                ];
                if let Some(err) = error {
                    lines.push(format!("Error: {err}"));
                }
                ("PKCS#12 Certificate Password", lines)
            }
        };

        self.draw_str(fb, x0 + 16, y, title, font_scale, x1 - 16, theme.text);
        y += row_h + 6;
        fb.fill_rect(x0 + 12, y - 4, x1 - 12, y - 3, theme.border);

        let footer_y = y1 - 36 * font_scale;
        for line in body_lines {
            if y + row_h > footer_y {
                break;
            }
            self.draw_str(fb, x0 + 16, y, &line, font_scale, x1 - 16, theme.text_muted);
            y += row_h;
        }

        // Save / Confirm / Close buttons.
        let btn_w = 88 * font_scale;
        let btn_h = 24 * font_scale;
        let is_unsaved_guard = matches!(
            modal,
            ModalDialog::ConfirmCloseTab { .. } | ModalDialog::ConfirmQuitUnsaved { .. }
        );
        if is_unsaved_guard {
            let save_x = x1 - btn_w * 3 - 34;
            fb.fill_rect(
                save_x,
                footer_y,
                save_x + btn_w,
                footer_y + btn_h,
                theme.accent_bg,
            );
            self.draw_str(
                fb,
                save_x + 12,
                footer_y + 6,
                "Save",
                font_scale,
                save_x + btn_w - 4,
                theme.text,
            );
            layout.regions.push(UiHitRegion {
                rect: Rect::new(
                    save_x as f32,
                    footer_y as f32,
                    (save_x + btn_w) as f32,
                    (footer_y + btn_h) as f32,
                ),
                target: UiHitTarget::ModalSaveAndConfirm,
            });
        }

        let ok_x = x1 - btn_w * 2 - 24;
        let cancel_x = x1 - btn_w - 14;
        let ok_bg = if is_unsaved_guard {
            theme.warning_bg
        } else {
            theme.accent_bg
        };
        let ok_label = if is_unsaved_guard { "Discard" } else { "OK" };
        fb.fill_rect(ok_x, footer_y, ok_x + btn_w, footer_y + btn_h, ok_bg);
        self.draw_str(
            fb,
            ok_x + 10,
            footer_y + 6,
            ok_label,
            font_scale,
            ok_x + btn_w - 4,
            theme.text,
        );
        layout.regions.push(UiHitRegion {
            rect: Rect::new(
                ok_x as f32,
                footer_y as f32,
                (ok_x + btn_w) as f32,
                (footer_y + btn_h) as f32,
            ),
            target: UiHitTarget::ModalConfirm,
        });

        fb.fill_rect(
            cancel_x,
            footer_y,
            cancel_x + btn_w,
            footer_y + btn_h,
            theme.chrome_bg,
        );
        fb.stroke_rect(
            cancel_x,
            footer_y,
            cancel_x + btn_w,
            footer_y + btn_h,
            1,
            theme.border,
        );
        self.draw_str(
            fb,
            cancel_x + 10,
            footer_y + 6,
            "Cancel",
            font_scale,
            cancel_x + btn_w - 4,
            theme.text,
        );
        layout.regions.push(UiHitRegion {
            rect: Rect::new(
                cancel_x as f32,
                footer_y as f32,
                (cancel_x + btn_w) as f32,
                (footer_y + btn_h) as f32,
            ),
            target: UiHitTarget::ModalDismiss,
        });
    }
}

/// Dispatches a mouse click at `pos` against chrome regions in `layout`, returning `Some(cmds)` if
/// the click was consumed by chrome/sidebar/modal, or `None` if it belongs to the document canvas.
pub fn dispatch_chrome_click(
    app: &mut ViewerApp,
    layout: &UiLayout,
    pos: Point,
) -> Option<Vec<PlatformCommand>> {
    let target = layout.hit_test_chrome(pos)?.clone();
    let cancel = app.cancel.clone();
    let cmds = match target {
        UiHitTarget::SelectTab(idx) => {
            app.select_tab(idx);
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::MoveTab { from, to } => {
            app.reorder_tab(from, to);
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::CloseTab(idx) => {
            app.close_tab(idx);
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::CancelHttpLoad(tab_id) => {
            app.cancel_http_load(tab_id);
            vec![
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::Action(action) => app.handle_action(action, None),
        UiHitTarget::Panel(panel) => {
            let act = match panel {
                PanelKind::Outline => Action::ToggleOutline,
                PanelKind::Thumbnails => Action::ToggleThumbnails,
                PanelKind::Layers => Action::ToggleLayers,
                PanelKind::Search => Action::FocusSearch,
                PanelKind::Annotations => Action::ToggleAnnotations,
                PanelKind::Forms => Action::ToggleForms,
                PanelKind::Redaction => Action::ToggleRedaction,
                PanelKind::Signatures => Action::ToggleSignatures,
                PanelKind::History => Action::ToggleHistory,
                PanelKind::JsConsole => Action::ToggleJsConsole,
                PanelKind::Color => Action::ToggleColorPanel,
                PanelKind::AltText => Action::ToggleAltText,
                PanelKind::Media => Action::ToggleMediaPanel,
            };
            app.handle_action(act, None)
        }
        UiHitTarget::PanelScroll(delta) => app.scroll_active_panel(delta),
        UiHitTarget::OutlineRow(idx) => {
            let link = app.active_tab_mut().and_then(|tab| {
                tab.outline.select(idx);
                let target = tab.outline.selected_target().cloned();
                if target.is_none() {
                    tab.outline.toggle_row(idx);
                }
                target
            });
            if let Some(target) = link {
                app.activate_link_target(&target)
            } else {
                vec![
                    PlatformCommand::RefreshAccessibility,
                    PlatformCommand::RequestRedraw,
                ]
            }
        }
        UiHitTarget::ThumbnailPage(page) => {
            if let Some(tab) = app.active_tab_mut() {
                tab.viewport.jump_to_page_immediate(page);
                tab.on_page_changed(&cancel);
            }
            app.schedule_visible_tiles();
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::MovePage { from, to } => app.move_pdf_page(from, to),
        UiHitTarget::DeletePage(page) => app.delete_pdf_page(page),
        UiHitTarget::ToggleLayer(id) => {
            if let Some(tab) = app.active_tab_mut() {
                match tab.layers.toggle_layer(id) {
                    Ok(_) => {
                        let _ = tab.cache.bump_generation();
                    }
                    Err(err) => app.announce(err.to_string()),
                }
            }
            app.schedule_visible_tiles();
            vec![
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::SearchHit(idx) => {
            if let Some(tab) = app.active_tab_mut()
                && let Some(hit) = tab.search.hits.get(idx).cloned()
            {
                tab.search.active_hit = Some(idx);
                tab.viewport.jump_to_page_immediate(hit.page);
                tab.on_page_changed(&cancel);
            }
            app.schedule_visible_tiles();
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::CycleAnnotationTool => app.cycle_annotation_tool(),
        UiHitTarget::CreateAnnotation(kind) => app.create_annotation_on_current_page(kind),
        UiHitTarget::SelectAnnotation(idx) => app.select_annotation(idx),
        UiHitTarget::CycleAnnotationOpacity(annot_idx) => app.cycle_annotation_opacity(annot_idx),
        UiHitTarget::DeleteAnnotation(annot_idx) => app.delete_page_annotation(annot_idx),
        UiHitTarget::ActivateFormField(idx) => app.activate_form_field_in_panel(idx),
        UiHitTarget::ClearFormField(idx) => app.clear_form_field_in_panel(idx),
        UiHitTarget::ResetFormFields => app.reset_all_form_fields(),
        UiHitTarget::MarkRedactionFromSelection => app.mark_redaction_from_selection_or_page(),
        UiHitTarget::ApplyRedactions => app.apply_pending_redactions(),
        UiHitTarget::ClearPendingRedactions => app.clear_pending_redactions(),
        UiHitTarget::PromptSignPdf => app.prompt_sign_pdf(None),
        UiHitTarget::SignSignatureField(field) => app.prompt_sign_pdf(Some(field)),
        UiHitTarget::ClearSignature(field) => app.clear_signature_by_name(&field),
        UiHitTarget::HistoryStep(idx) => {
            if let Some(tab) = app.active_tab_mut() {
                let _ = tab.jump_history(idx, &cancel);
            }
            app.schedule_visible_tiles();
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
                PlatformCommand::RefreshAccessibility,
                PlatformCommand::RequestRedraw,
            ]
        }
        UiHitTarget::ToggleJavaScript => app.toggle_javascript_for_active_tab(),
        UiHitTarget::ToggleSpotInk(name) => {
            if let Some(tab) = app.active_tab_mut() {
                let _ = tab.color.toggle_ink(&name);
            }
            app.schedule_visible_tiles();
            vec![PlatformCommand::RequestRedraw]
        }
        UiHitTarget::ToggleHighContrast => {
            app.high_contrast = !app.high_contrast;
            let on = app.high_contrast;
            app.announce(format!(
                "High-contrast UI: {}",
                if on { "ON" } else { "OFF" }
            ));
            vec![PlatformCommand::RequestRedraw]
        }
        UiHitTarget::DismissWarnings => {
            if let Some(tab) = app.active_tab_mut() {
                tab.warnings_dismissed = true;
            }
            vec![PlatformCommand::RequestRedraw]
        }
        UiHitTarget::ModalSaveAndConfirm => app.save_and_confirm_modal(),
        UiHitTarget::ModalConfirm => app.confirm_modal(),
        UiHitTarget::ModalDismiss => app.dismiss_modal(),
    };
    Some(cmds)
}

fn draw_thumb_in_box(fb: &mut Framebuffer, bmp: &TileBitmap, target: Rect, clip: Rect) {
    if bmp.width == 0 || bmp.height == 0 {
        return;
    }
    let scale = (target.width() / bmp.width as f32).min(target.height() / bmp.height as f32);
    let w = (bmp.width as f32 * scale).max(1.0);
    let h = (bmp.height as f32 * scale).max(1.0);
    let x0 = target.x0 + (target.width() - w) * 0.5;
    let y0 = target.y0 + (target.height() - h) * 0.5;
    fb.blit_scaled_rgba8(
        Rect::new(x0, y0, x0 + w, y0 + h),
        bmp.width,
        bmp.height,
        &bmp.pixels,
        clip,
    );
}

/// Compact built-in 5x7 bitmap font covering printable ASCII (`0x20..=0x7E`).
#[must_use]
const fn bitmap_glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        ';' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '`' => [0x08, 0x04, 0x02, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0D, 0x13, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x09, 0x08, 0x1C, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x11, 0x11],
        'n' => [0x00, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0D, 0x13, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0E, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ViewerConfig;

    #[test]
    fn compositor_renders_empty_panels_and_help_modal_cleanly() {
        let mut app = ViewerApp::new(ViewerConfig::default());
        app.resize(800, 600);
        let mut fb = Framebuffer::new(800, 600);
        let comp = UiCompositor::new();

        for &panel in PanelKind::ALL {
            app.active_panel = Some(panel);
            let layout = comp.compose(&app, &mut fb);
            assert!(!layout.regions.is_empty());
        }

        app.handle_action(Action::ToggleHelp, None);
        let layout = comp.compose(&app, &mut fb);
        assert!(
            layout
                .regions
                .iter()
                .any(|r| r.target == UiHitTarget::ModalDismiss)
        );
    }

    fn build_minimal_unicode_ttf() -> Arc<[u8]> {
        fn push_u16(out: &mut Vec<u8>, v: u16) {
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn push_i16(out: &mut Vec<u8>, v: i16) {
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn push_u32(out: &mut Vec<u8>, v: u32) {
            out.extend_from_slice(&v.to_be_bytes());
        }

        // Glyph 1: filled clockwise triangle (100,0) -> (500,760) -> (900,0).
        let mut glyf = Vec::new();
        push_i16(&mut glyf, 1); // numberOfContours
        push_i16(&mut glyf, 100);
        push_i16(&mut glyf, 0);
        push_i16(&mut glyf, 900);
        push_i16(&mut glyf, 760);
        push_u16(&mut glyf, 2); // endPtsOfContours[0] = 2
        push_u16(&mut glyf, 0); // instructionLength
        glyf.extend_from_slice(&[0x01, 0x01, 0x01]); // on-curve flags
        push_i16(&mut glyf, 100);
        push_i16(&mut glyf, 400);
        push_i16(&mut glyf, 400);
        push_i16(&mut glyf, 0);
        push_i16(&mut glyf, 760);
        push_i16(&mut glyf, -760);
        if glyf.len() % 2 != 0 {
            glyf.push(0);
        }

        let mut loca = Vec::new();
        push_u16(&mut loca, 0);
        push_u16(&mut loca, 0);
        push_u16(&mut loca, (glyf.len() / 2) as u16);

        let mut head = Vec::new();
        push_u32(&mut head, 0x0001_0000);
        push_u32(&mut head, 0x0001_0000);
        push_u32(&mut head, 0);
        push_u32(&mut head, 0x5F0F_3CF5);
        push_u16(&mut head, 0x000B);
        push_u16(&mut head, 1000); // unitsPerEm
        head.extend_from_slice(&[0; 16]); // created + modified
        push_i16(&mut head, 0);
        push_i16(&mut head, 0);
        push_i16(&mut head, 1000);
        push_i16(&mut head, 800);
        push_u16(&mut head, 0);
        push_u16(&mut head, 8);
        push_i16(&mut head, 2);
        push_i16(&mut head, 0); // short loca
        push_i16(&mut head, 0);

        let mut hhea = Vec::new();
        push_u32(&mut hhea, 0x0001_0000);
        push_i16(&mut hhea, 800);
        push_i16(&mut hhea, -200);
        push_i16(&mut hhea, 0);
        push_u16(&mut hhea, 1000);
        push_i16(&mut hhea, 0);
        push_i16(&mut hhea, 0);
        push_i16(&mut hhea, 1000);
        push_i16(&mut hhea, 1);
        push_i16(&mut hhea, 0);
        hhea.extend_from_slice(&[0; 10]);
        push_i16(&mut hhea, 0);
        push_u16(&mut hhea, 2); // numberOfHMetrics

        let mut maxp = Vec::new();
        push_u32(&mut maxp, 0x0001_0000);
        push_u16(&mut maxp, 2); // numGlyphs
        maxp.extend_from_slice(&[0; 26]);

        let mut hmtx = Vec::new();
        push_u16(&mut hmtx, 600);
        push_i16(&mut hmtx, 0);
        push_u16(&mut hmtx, 800);
        push_i16(&mut hmtx, 100);

        // cmap with Format 12 (platform 0 encoding 4 + platform 3 encoding 10) mapping all
        // codepoints 0x0041..=0x9FFF to glyph 1 so Latin, French, Cyrillic, Arabic, and CJK map cleanly.
        let mut sub12 = Vec::new();
        push_u16(&mut sub12, 12);
        push_u16(&mut sub12, 0);
        push_u32(&mut sub12, 28); // length = 16 + 12
        push_u32(&mut sub12, 0);
        push_u32(&mut sub12, 1); // numGroups
        push_u32(&mut sub12, 0x0041); // startCharCode
        push_u32(&mut sub12, 0x9FFF); // endCharCode
        push_u32(&mut sub12, 1); // startGlyphID (wait: format 12 adds char - startCharCode; use format 4 idRangeOffset/constant or single-char groups!)
        // Replace sub12 with explicit single-character groups so every test codepoint maps to glyph 1!
        sub12.clear();
        let test_chars: &[u32] = &[
            'A' as u32,
            '\u{00C9}' as u32, // French E-acute
            '\u{00E9}' as u32, // French e-acute
            '\u{0414}' as u32, // Cyrillic De
            '\u{041F}' as u32, // Cyrillic Pe
            '\u{0645}' as u32, // Arabic Meem
            '\u{65E5}' as u32, // CJK Sun
        ];
        let sub_len = 16 + (test_chars.len() as u32) * 12;
        push_u16(&mut sub12, 12);
        push_u16(&mut sub12, 0);
        push_u32(&mut sub12, sub_len);
        push_u32(&mut sub12, 0);
        push_u32(&mut sub12, test_chars.len() as u32);
        for &cp in test_chars {
            push_u32(&mut sub12, cp);
            push_u32(&mut sub12, cp);
            push_u32(&mut sub12, 1);
        }

        let mut cmap = Vec::new();
        push_u16(&mut cmap, 0);
        push_u16(&mut cmap, 2); // 2 encoding records sharing sub12
        push_u16(&mut cmap, 0);
        push_u16(&mut cmap, 4);
        push_u32(&mut cmap, 20);
        push_u16(&mut cmap, 3);
        push_u16(&mut cmap, 10);
        push_u32(&mut cmap, 20);
        cmap.extend_from_slice(&sub12);

        let tables: [([u8; 4], Vec<u8>); 7] = [
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];

        let mut sfnt = Vec::new();
        push_u32(&mut sfnt, 0x0001_0000);
        push_u16(&mut sfnt, 7);
        push_u16(&mut sfnt, 64);
        push_u16(&mut sfnt, 2);
        push_u16(&mut sfnt, 48);

        let dir_end = 12 + 7 * 16;
        let mut offset = dir_end;
        let mut body = Vec::new();
        for (tag, data) in &tables {
            sfnt.extend_from_slice(tag);
            push_u32(&mut sfnt, 0); // checksum
            push_u32(&mut sfnt, offset as u32);
            push_u32(&mut sfnt, data.len() as u32);
            body.extend_from_slice(data);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            offset = dir_end + body.len();
        }
        sfnt.extend_from_slice(&body);
        Arc::from(sfnt)
    }

    #[test]
    fn vie_04_unicode_text_renders_non_box_glyphs_and_never_panics_when_empty() {
        // 1. Empty FontLibrary must never panic on arbitrary multilingual strings.
        let empty_cache = UiFontCache::with_library(FontLibrary::new());
        let mut fb_box = Framebuffer::new(120, 32);
        fb_box.clear([0, 0, 0, 255]);
        fb_box.draw_text_with_fonts(8, 8, "\u{00C9}", 2, 116, [255, 255, 255, 255], &empty_cache);

        let empty_comp = UiCompositor::with_font_library(FontLibrary::new());
        let mut app = ViewerApp::new(ViewerConfig::default());
        app.announce("Caf\u{00E9} | \u{041F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442} | \u{0645}\u{0631}\u{062D}\u{0628}\u{0627} | \u{65E5}\u{672C}\u{8A9E}");
        let mut full_fb = Framebuffer::new(640, 480);
        let _ = empty_comp.compose(&app, &mut full_fb);

        // 2. Loaded FontLibrary with an outline font must rasterize real outline glyphs (non-box).
        let font = Font::from_bytes(build_minimal_unicode_ttf(), 0).expect("valid synthetic ttf");
        let lib = FontLibrary::new();
        lib.add(font);
        let font_cache = UiFontCache::with_library(lib);

        let mut fb_glyph = Framebuffer::new(120, 32);
        fb_glyph.clear([0, 0, 0, 255]);
        fb_glyph.draw_text_with_fonts(8, 8, "\u{00C9}", 2, 116, [255, 255, 255, 255], &font_cache);

        let lit_pixels = fb_glyph
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 0)
            .count();
        assert!(lit_pixels > 10, "outline glyph should light pixels");
        assert_ne!(
            fb_glyph.pixels(),
            fb_box.pixels(),
            "non-ASCII outline rasterization must differ from the 5x7 fallback box"
        );

        // Also test Cyrillic & CJK through the same glyph atlas cache.
        let mut fb_multi = Framebuffer::new(160, 32);
        fb_multi.clear([0, 0, 0, 255]);
        fb_multi.draw_text_with_fonts(
            8,
            8,
            "\u{0414}\u{65E5}",
            2,
            156,
            [240, 240, 240, 255],
            &font_cache,
        );
        assert!(
            fb_multi
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] > 0),
            "Cyrillic and CJK codepoints must render visible glyph pixels"
        );
    }

    #[test]
    fn vie_02_editing_panels_hit_targets_and_sidebar_scrolling_work() {
        use rupdf_display::{Destination, LinkTarget, OutlineItem};
        use rupdf_pdf::interactive::{Appearances, FormEdit};
        use rupdf_pdf::resource::LoaderOptions;
        use rupdf_pdf::syntax::write::{WriteOptions, write};
        use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, Object, Stream};

        // Build a 2-page PDF with text ("SECRET"), a checkbox ("agree"), and 40 outline entries.
        let mut edit = Edit::new(&PdfFile::empty());
        let mut font_dict = Dict::new();
        font_dict.set("Type", Object::name("Font"));
        font_dict.set("Subtype", Object::name("Type1"));
        font_dict.set("BaseFont", Object::name("Helvetica"));
        let font_ref = edit.add(font_dict);
        let content_p1 = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 16 Tf 72 700 Td (SECRET) Tj ET".to_vec(),
        ));
        let content_p2 = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 16 Tf 72 700 Td (PUBLIC) Tj ET".to_vec(),
        ));
        let mut fonts = Dict::new();
        fonts.set("F1", font_ref);
        let mut res = Dict::new();
        res.set("Font", fonts);

        for (idx, stream_id) in [content_p1, content_p2].into_iter().enumerate() {
            let mut page = Dict::new();
            page.set(
                "MediaBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(500),
                    Object::Int(800),
                ],
            );
            page.set("Resources", res.clone());
            page.set("Contents", stream_id);
            edit.insert_page(idx, page).expect("insert page");
        }

        let mut looks = Appearances::new(LoaderOptions::default());
        FormEdit::new(&mut edit)
            .create_field(
                0,
                "agree",
                FieldKind::CheckBox,
                Rect::new(72.0, 600.0, 92.0, 620.0),
                &mut looks,
            )
            .expect("create checkbox");
        let _ = FormEdit::new(&mut edit)
            .create_field(
                0,
                "sig1",
                FieldKind::Signature,
                Rect::new(72.0, 520.0, 220.0, 560.0),
                &mut looks,
            )
            .expect("create signature field");
        looks.finish(&mut edit).expect("finish appearances");

        let bytes =
            Arc::<[u8]>::from(write(&edit.commit(), &WriteOptions::default()).expect("pdf"));

        let mut app = ViewerApp::new(ViewerConfig::default());
        app.resize(960, 520);
        app.open_bytes("panels.pdf", bytes, None).expect("open");

        let comp = UiCompositor::new();
        let mut fb = Framebuffer::new(960, 520);

        let click_target = |app: &mut ViewerApp, fb: &mut Framebuffer, wanted: &UiHitTarget| {
            let layout = comp.compose(app, fb);
            let region = layout
                .regions
                .iter()
                .rev()
                .find(|r| &r.target == wanted)
                .unwrap_or_else(|| panic!("missing chrome target {wanted:?}"));
            let center = Point::new(
                (region.rect.x0 + region.rect.x1) * 0.5,
                (region.rect.y0 + region.rect.y1) * 0.5,
            );
            dispatch_chrome_click(app, &layout, center).expect("chrome click consumed")
        };

        // 1. Sidebar vertical scrolling on long Outline list (40 rows in a 520px-tall window).
        let many_outlines: Vec<OutlineItem> = (0..40)
            .map(|i| OutlineItem {
                title: format!("Section {}", i + 1),
                target: Some(LinkTarget::Internal(Destination::page_top(0))),
                open: false,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            })
            .collect();
        app.active_tab_mut()
            .expect("tab")
            .outline
            .load(many_outlines);
        app.active_panel = Some(PanelKind::Outline);
        let initial_layout = comp.compose(&app, &mut fb);
        assert!(
            initial_layout
                .regions
                .iter()
                .any(|r| r.target == UiHitTarget::OutlineRow(0))
        );
        assert!(
            !initial_layout
                .regions
                .iter()
                .any(|r| r.target == UiHitTarget::OutlineRow(35)),
            "row 35 must initially be clipped below the fold"
        );
        for _ in 0..8 {
            let _ = click_target(&mut app, &mut fb, &UiHitTarget::PanelScroll(4));
        }
        let scrolled_layout = comp.compose(&app, &mut fb);
        assert!(
            scrolled_layout
                .regions
                .iter()
                .any(|r| r.target == UiHitTarget::OutlineRow(35)),
            "scrolling sidebar must reveal clipped outline items"
        );

        // 2. Annotations panel: create, select, cycle opacity, and delete via UI hit targets.
        app.active_panel = Some(PanelKind::Annotations);
        let before_annots = app
            .active_tab()
            .expect("tab")
            .annotations
            .page_annotations
            .len();
        let _ = click_target(&mut app, &mut fb, &UiHitTarget::CreateAnnotation(None));
        assert_eq!(
            app.active_tab()
                .expect("tab")
                .annotations
                .page_annotations
                .len(),
            before_annots + 1
        );
        let (list_idx, annot_idx) = app
            .active_tab()
            .expect("tab")
            .annotations
            .page_annotations
            .iter()
            .enumerate()
            .find(|(_, a)| a.kind == Some(AnnotationKind::Text))
            .map(|(li, a)| (li, a.index))
            .expect("created Text annotation present");
        let _ = click_target(&mut app, &mut fb, &UiHitTarget::SelectAnnotation(list_idx));
        assert_eq!(
            app.active_tab().expect("tab").annotations.selected,
            Some(list_idx)
        );
        let _ = click_target(
            &mut app,
            &mut fb,
            &UiHitTarget::CycleAnnotationOpacity(annot_idx),
        );
        assert!(
            app.active_tab().expect("tab").annotations.page_annotations[list_idx].opacity < 0.9,
            "opacity cycle button should update annotation opacity"
        );
        let _ = click_target(&mut app, &mut fb, &UiHitTarget::DeleteAnnotation(annot_idx));
        assert_eq!(
            app.active_tab()
                .expect("tab")
                .annotations
                .page_annotations
                .len(),
            before_annots
        );

        // 3. Forms panel: toggle checkbox, clear field, and reset back to /DV via UI hit targets.
        app.active_panel = Some(PanelKind::Forms);
        let agree_idx = app
            .active_tab()
            .expect("tab")
            .forms
            .fields
            .iter()
            .position(|f| f.full_name == "agree")
            .expect("agree field listed");
        let _ = click_target(
            &mut app,
            &mut fb,
            &UiHitTarget::ActivateFormField(agree_idx),
        );
        let is_checked = Form::new(
            app.active_tab()
                .expect("tab")
                .document
                .pdf_file()
                .expect("pdf"),
        )
        .find("agree")
        .expect("agree")
        .is_checked();
        assert!(is_checked);

        let _ = click_target(&mut app, &mut fb, &UiHitTarget::ClearFormField(agree_idx));
        let agree_cleared = Form::new(
            app.active_tab()
                .expect("tab")
                .document
                .pdf_file()
                .expect("pdf"),
        )
        .find("agree")
        .expect("agree");
        assert!(!agree_cleared.is_checked());

        let _ = click_target(&mut app, &mut fb, &UiHitTarget::ResetFormFields);
        let agree_after_reset = Form::new(
            app.active_tab()
                .expect("tab")
                .document
                .pdf_file()
                .expect("pdf"),
        )
        .find("agree")
        .expect("agree");
        assert_eq!(agree_after_reset.value(), agree_after_reset.default_value());

        // 4. Redaction panel: mark, clear, and apply permanent redactions via UI hit targets.
        app.active_panel = Some(PanelKind::Redaction);
        let _ = click_target(&mut app, &mut fb, &UiHitTarget::MarkRedactionFromSelection);
        assert_eq!(
            app.active_tab().expect("tab").redaction.pending_areas.len(),
            1
        );
        let _ = click_target(&mut app, &mut fb, &UiHitTarget::ClearPendingRedactions);
        assert!(
            app.active_tab()
                .expect("tab")
                .redaction
                .pending_areas
                .is_empty()
        );
        // Mark the top area containing "SECRET" (in page space y ~ 80..115) and apply.
        app.active_tab_mut()
            .expect("tab")
            .redaction
            .mark_rect(0, Rect::new(50.0, 70.0, 220.0, 120.0));
        let _ = click_target(&mut app, &mut fb, &UiHitTarget::ApplyRedactions);
        assert_eq!(
            app.active_tab().expect("tab").redaction.verification_status,
            Some(Ok(()))
        );

        // 5. Signatures panel: clicking Sign PDF... or Sign on unsigned field emits PromptPkcs12File.
        app.active_panel = Some(PanelKind::Signatures);
        let sig_cmds = click_target(&mut app, &mut fb, &UiHitTarget::PromptSignPdf);
        assert!(
            sig_cmds
                .iter()
                .any(|c| matches!(c, PlatformCommand::PromptPkcs12File))
        );
        let field_cmds = click_target(
            &mut app,
            &mut fb,
            &UiHitTarget::SignSignatureField("sig1".to_owned()),
        );
        assert!(
            field_cmds
                .iter()
                .any(|c| matches!(c, PlatformCommand::PromptPkcs12File))
        );
        assert_eq!(
            app.active_tab()
                .expect("tab")
                .signatures
                .target_field
                .as_deref(),
            Some("sig1")
        );
    }
}
