//! Pure-Rust software RGBA8 framebuffer compositor for viewer chrome, panels, overlays, and modals.

use rupdf_core::{Point, Quad, Rect};
use rupdf_pdf::content::LayerVisibility;
use rupdf_pdf::interactive::Form;
use rupdf_pdf::syntax::ObjRef;

use crate::actions::{Action, PanelKind, PlatformCommand};
use crate::panels::pdf_rect_to_page_rect;
use crate::tabs::{ModalDialog, STATUS_BAR_HEIGHT, TAB_BAR_HEIGHT, TOOLBAR_HEIGHT, ViewerApp};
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

    /// Draws ASCII/Latin text at `(x, y)` using the built-in crisp 5x7 bitmap font scaled by
    /// `pixel_scale` (`1..=4`), clipping horizontally at `max_x`.
    pub fn draw_text(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        pixel_scale: i32,
        max_x: i32,
        rgba: [u8; 4],
    ) {
        let s = pixel_scale.clamp(1, 4);
        let advance = 6 * s;
        let mut cx = x;
        for ch in text.chars() {
            if cx + 5 * s > max_x {
                break;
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
            cx += advance;
        }
    }
}

/// Interactive chrome hit target produced by [`UiCompositor::compose`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiHitTarget {
    /// Switch to open tab `usize`.
    SelectTab(usize),
    /// Close tab `usize`.
    CloseTab(usize),
    /// Execute a toolbar or menu [`Action`].
    Action(Action),
    /// Toggle/select a sidebar [`PanelKind`].
    Panel(PanelKind),
    /// Click an outline row.
    OutlineRow(usize),
    /// Click a sidebar thumbnail page.
    ThumbnailPage(usize),
    /// Toggle an optional content layer.
    ToggleLayer(ObjRef),
    /// Jump to search hit index.
    SearchHit(usize),
    /// Jump to undo/redo snapshot index.
    HistoryStep(usize),
    /// Toggle spot color separation by name.
    ToggleSpotInk(String),
    /// Toggle high-contrast UI theme.
    ToggleHighContrast,
    /// Dismiss diagnostics warning banner.
    DismissWarnings,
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
#[derive(Debug, Clone, Default)]
pub struct UiCompositor;

impl UiCompositor {
    /// Creates a new UI compositor.
    #[must_use]
    pub const fn new() -> Self {
        Self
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
        self.draw_canvas(app, fb, canvas_rect, theme, font_scale);

        let is_presentation = app.active_tab().is_some_and(|t| t.presentation_mode);
        if !is_presentation {
            let tab_h = (TAB_BAR_HEIGHT * scale).round();
            let tool_h = (TOOLBAR_HEIGHT * scale).round();
            let status_h = (STATUS_BAR_HEIGHT * scale).round();

            // 2. Tab bar
            self.draw_tab_bar(app, fb, &mut layout, tab_h, theme, font_scale);

            // 3. Toolbar
            Self::draw_toolbar(app, fb, &mut layout, tab_h, tool_h, theme, font_scale);

            // 4. Collapsible sidebar
            if let Some(panel) = app.active_panel {
                let side_w = (app.sidebar_width * scale).round();
                let side_rect = Rect::new(
                    0.0,
                    tab_h + tool_h,
                    side_w,
                    (win_h as f32 - status_h).max(tab_h + tool_h),
                );
                Self::draw_sidebar(app, panel, fb, &mut layout, side_rect, theme, font_scale);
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
                fb.draw_text(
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
        canvas_rect: Rect,
        theme: UiTheme,
        font_scale: i32,
    ) {
        let Some(tab) = app.active_tab() else {
            fb.draw_text(
                canvas_rect.x0 as i32 + 32,
                canvas_rect.y0 as i32 + 32,
                "RuPDF Viewer - Press Ctrl+O to open a document or F1 for shortcuts.",
                font_scale,
                canvas_rect.x1 as i32 - 16,
                theme.text_muted,
            );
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
            fb.draw_text(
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
            for (tkey, area) in visible_tile_specs(&placed, &tab.viewport, doc_gen, fp) {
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
                                    fb.draw_text(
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
            fb.draw_text(
                x + 6,
                (h - 7 * font_scale) / 2,
                &title,
                font_scale,
                x + tab_w - 22,
                theme.text,
            );
            let close_rect = Rect::new(
                (x + tab_w - 20) as f32,
                4.0,
                (x + tab_w - 4) as f32,
                (h - 4) as f32,
            );
            fb.draw_text(
                x + tab_w - 16,
                (h - 7 * font_scale) / 2,
                "x",
                font_scale,
                x + tab_w - 2,
                theme.text_muted,
            );
            layout.regions.push(UiHitRegion {
                rect,
                target: UiHitTarget::SelectTab(idx),
            });
            layout.regions.push(UiHitRegion {
                rect: close_rect,
                target: UiHitTarget::CloseTab(idx),
            });
            x += tab_w + 4;
        }

        // "+" button to open another document tab.
        let plus_w = 28 * font_scale;
        let plus_rect = Rect::new(x as f32, 3.0, (x + plus_w) as f32, (h - 3) as f32);
        fb.fill_rect(x, 3, x + plus_w, h - 3, theme.surface_bg);
        fb.draw_text(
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

    fn draw_toolbar(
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
            fb.draw_text(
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

    fn draw_sidebar(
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
        fb.draw_text(
            x0 + 8,
            y0 + 6,
            panel.title(),
            font_scale,
            x1 - 8,
            theme.text,
        );

        let Some(tab) = app.active_tab() else {
            return;
        };
        let row_h = 20 * font_scale;
        let mut y = y0 + header_h + 6;

        match panel {
            PanelKind::Outline => {
                if tab.outline.rows().is_empty() {
                    fb.draw_text(
                        x0 + 8,
                        y,
                        "(No outline)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                }
                for (idx, row) in tab.outline.rows().iter().enumerate() {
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
                    fb.draw_text(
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
                let doc_gen = tab.cache.generation();
                let fp = tab.color.settings.cache_fingerprint();
                let thumb_h = 110 * font_scale;
                for page in 0..tab.viewport.page_count() {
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
                    fb.draw_text(
                        x0 + 16,
                        y + thumb_h - 14,
                        &format!("Page {}", page + 1),
                        font_scale,
                        x1 - 8,
                        theme.text,
                    );
                    layout.regions.push(UiHitRegion {
                        rect: Rect::new(x0 as f32, y as f32, x1 as f32, (y + thumb_h) as f32),
                        target: UiHitTarget::ThumbnailPage(page),
                    });
                    y += thumb_h + 6;
                }
            }
            PanelKind::Layers => {
                if tab.layers.rows().is_empty() {
                    fb.draw_text(
                        x0 + 8,
                        y,
                        "(No layers)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                }
                for row in tab.layers.rows() {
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
                    fb.draw_text(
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
                fb.draw_text(
                    x0 + 10,
                    y + 4,
                    &format!("Find: {}{cursor}", tab.search.query),
                    font_scale,
                    x1 - 10,
                    theme.text,
                );
                y += row_h + 6;
                if let Some(msg) = &tab.search.status_message {
                    fb.draw_text(x0 + 8, y, msg, font_scale, x1 - 8, theme.text_muted);
                    y += row_h;
                }
                for (idx, hit) in tab.search.hits.iter().enumerate() {
                    if y + row_h > y1 {
                        break;
                    }
                    if tab.search.active_hit == Some(idx) {
                        fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.accent_bg);
                    }
                    fb.draw_text(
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
                fb.draw_text(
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
                for annot in &tab.annotations.page_annotations {
                    if y + row_h > y1 {
                        break;
                    }
                    let line = format!("{}: {}", annot.subtype_name, annot.contents);
                    fb.draw_text(x0 + 8, y + 4, &line, font_scale, x1 - 8, theme.text);
                    y += row_h;
                }
            }
            PanelKind::Forms => {
                fb.draw_text(
                    x0 + 8,
                    y,
                    &format!("AcroForm fields: {}", tab.forms.fields.len()),
                    font_scale,
                    x1 - 8,
                    theme.text_muted,
                );
                y += row_h;
                for field in &tab.forms.fields {
                    if y + row_h > y1 {
                        break;
                    }
                    let line = format!("{} ({:?})", field.full_name, field.kind);
                    fb.draw_text(x0 + 8, y + 4, &line, font_scale, x1 - 8, theme.text);
                    y += row_h;
                }
            }
            PanelKind::Redaction => {
                fb.draw_text(
                    x0 + 8,
                    y,
                    &format!("Pending areas: {}", tab.redaction.pending_areas.len()),
                    font_scale,
                    x1 - 8,
                    theme.text,
                );
                y += row_h;
                if let Some(report) = &tab.redaction.last_report {
                    fb.draw_text(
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
                }
            }
            PanelKind::Signatures => {
                if tab.signatures.reports.is_empty() && tab.signatures.fields.is_empty() {
                    fb.draw_text(
                        x0 + 8,
                        y,
                        "(No digital signatures)",
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                }
                for report in &tab.signatures.reports {
                    if y + row_h * 2 > y1 {
                        break;
                    }
                    let signer = report.signer_name.as_deref().unwrap_or("Unknown");
                    fb.draw_text(
                        x0 + 8,
                        y,
                        &format!("{}: {signer}", report.field_name),
                        font_scale,
                        x1 - 8,
                        theme.text,
                    );
                    y += row_h;
                    fb.draw_text(
                        x0 + 12,
                        y,
                        &format!(
                            "Digest:{} Sig:{:?}",
                            if report.digest_matches { "OK" } else { "BAD" },
                            report.signature_check
                        ),
                        font_scale,
                        x1 - 8,
                        theme.text_muted,
                    );
                    y += row_h;
                }
            }
            PanelKind::History => {
                if let Some(history) = &tab.history {
                    for (idx, entry) in history.entries().iter().enumerate() {
                        if y + row_h > y1 {
                            break;
                        }
                        if idx == history.position() {
                            fb.fill_rect(x0 + 2, y, x1 - 3, y + row_h - 2, theme.accent_bg);
                        }
                        fb.draw_text(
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
                fb.fill_rect(x0 + 6, y, x1 - 6, y + row_h, theme.surface_bg);
                fb.draw_text(
                    x0 + 10,
                    y + 4,
                    &format!("> {}_", tab.js_console.input),
                    font_scale,
                    x1 - 10,
                    theme.text,
                );
                y += row_h + 6;
                for entry in tab.js_console.logs.iter().rev() {
                    if y + row_h > y1 {
                        break;
                    }
                    fb.draw_text(x0 + 8, y, &entry.text, font_scale, x1 - 8, theme.text_muted);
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
                    fb.draw_text(x0 + 8, y, &line, font_scale, x1 - 8, theme.text);
                    y += row_h;
                }
                y += 4;
                fb.draw_text(
                    x0 + 8,
                    y,
                    "Page Inks / Spots:",
                    font_scale,
                    x1 - 8,
                    theme.text_muted,
                );
                y += row_h;
                for ink in &tab.color.page_inks {
                    if y + row_h > y1 {
                        break;
                    }
                    let enabled =
                        tab.color.settings.separations.get(ink).is_none_or(|s| {
                            s.behavior() != rupdf_color::SeparationBehavior::Disabled
                        });
                    let mark = if enabled { "[x]" } else { "[ ]" };
                    fb.draw_text(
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
        fb.draw_text(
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
            ModalDialog::ConfirmQuitUnsaved { dirty_tabs } => (
                "Quit With Unsaved Changes?",
                vec![
                    format!("Unsaved tabs: {}", dirty_tabs.join(", ")),
                    "Press Enter to discard and quit, or Esc to stay.".to_owned(),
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

        fb.draw_text(x0 + 16, y, title, font_scale, x1 - 16, theme.text);
        y += row_h + 6;
        fb.fill_rect(x0 + 12, y - 4, x1 - 12, y - 3, theme.border);

        let footer_y = y1 - 36 * font_scale;
        for line in body_lines {
            if y + row_h > footer_y {
                break;
            }
            fb.draw_text(x0 + 16, y, &line, font_scale, x1 - 16, theme.text_muted);
            y += row_h;
        }

        // Confirm / Close buttons.
        let btn_w = 88 * font_scale;
        let btn_h = 24 * font_scale;
        let ok_x = x1 - btn_w * 2 - 24;
        let cancel_x = x1 - btn_w - 14;
        fb.fill_rect(
            ok_x,
            footer_y,
            ok_x + btn_w,
            footer_y + btn_h,
            theme.accent_bg,
        );
        fb.draw_text(
            ok_x + 12,
            footer_y + 6,
            "OK",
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
        fb.draw_text(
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
        UiHitTarget::CloseTab(idx) => {
            app.close_tab(idx);
            vec![
                PlatformCommand::SetWindowTitle(app.window_title()),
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
            };
            app.handle_action(act, None)
        }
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
}
