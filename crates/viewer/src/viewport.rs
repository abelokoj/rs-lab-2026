//! Document viewport layout, smooth zoom/scroll physics, rotation, history, and bookmarks.

use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{Destination, DestinationView};

use crate::cli::{DEFAULT_DPI, MAX_DPI, MIN_DPI};

/// Spacing in physical pixels between adjacent pages in continuous/spread layouts.
pub const PAGE_GAP_PX: f32 = 16.0;

/// Step factor per zoom-in / zoom-out action (`1.18` gives smooth ~6 steps per doubling).
pub const ZOOM_STEP_FACTOR: f32 = 1.18;

/// Multi-page layout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ViewMode {
    /// Vertical continuous scrolling through all pages.
    #[default]
    Continuous,
    /// One page displayed at a time.
    Single,
    /// Two pages side-by-side (`[0, 1], [2, 3], ...`).
    Facing,
    /// Book spread: cover page `[0]` alone, then paired spreads `[1, 2], [3, 4], ...`.
    Book,
}

impl ViewMode {
    /// Advances to the next view mode in cycle order.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Continuous => Self::Single,
            Self::Single => Self::Facing,
            Self::Facing => Self::Book,
            Self::Book => Self::Continuous,
        }
    }

    /// Short display label for toolbars and accessibility announcements.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Continuous => "Continuous",
            Self::Single => "Single",
            Self::Facing => "Facing (2-up)",
            Self::Book => "Book Spread",
        }
    }
}

/// Automatic viewport fitting policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FitMode {
    /// Manual explicit DPI zoom.
    #[default]
    Free,
    /// Fit page width to viewport width (`W`).
    FitWidth,
    /// Fit page height to viewport height (`H`).
    FitHeight,
    /// Fit entire page inside viewport (`Z`).
    FitPage,
}

/// Clockwise view rotation in 90-degree quadrants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    /// Upright (`0°`).
    #[default]
    Deg0,
    /// Clockwise `90°`.
    Deg90,
    /// Upside-down `180°`.
    Deg180,
    /// Clockwise `270°` (`90°` counter-clockwise).
    Deg270,
}

impl Rotation {
    /// Rotates clockwise by 90 degrees (`]`).
    #[must_use]
    pub const fn cw(self) -> Self {
        match self {
            Self::Deg0 => Self::Deg90,
            Self::Deg90 => Self::Deg180,
            Self::Deg180 => Self::Deg270,
            Self::Deg270 => Self::Deg0,
        }
    }

    /// Rotates counter-clockwise by 90 degrees (`[`).
    #[must_use]
    pub const fn ccw(self) -> Self {
        match self {
            Self::Deg0 => Self::Deg270,
            Self::Deg90 => Self::Deg0,
            Self::Deg180 => Self::Deg90,
            Self::Deg270 => Self::Deg180,
        }
    }

    /// Angle in clockwise degrees (`0.0`, `90.0`, `180.0`, `270.0`).
    #[must_use]
    pub const fn degrees(self) -> f32 {
        match self {
            Self::Deg0 => 0.0,
            Self::Deg90 => 90.0,
            Self::Deg180 => 180.0,
            Self::Deg270 => 270.0,
        }
    }

    /// Quadrant index (`0..=3`) suitable for tile cache keys.
    #[must_use]
    pub const fn quadrants(self) -> u8 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 1,
            Self::Deg180 => 2,
            Self::Deg270 => 3,
        }
    }

    /// Returns `(width, height)` after rotating a page of `(w, h)` points.
    #[must_use]
    pub const fn rotated_size(self, width: f32, height: f32) -> (f32, f32) {
        match self {
            Self::Deg0 | Self::Deg180 => (width, height),
            Self::Deg90 | Self::Deg270 => (height, width),
        }
    }

    /// Affine matrix mapping page-space points `(0..w, 0..h)` to pixel-space coordinates
    /// `(0..px_w, 0..px_h)` at magnification `scale = dpi / 72.0`.
    #[must_use]
    pub fn page_to_pixel_matrix(self, page_bounds: Rect, scale: f32) -> Matrix {
        let base = Matrix::scale(scale, scale);
        let deg = self.degrees();
        if deg == 0.0 {
            return base;
        }
        let rotated = base.concat(Matrix::rotate(deg));
        let rect = rotated.transform_rect(page_bounds);
        if rect.is_valid() && !rect.is_infinite() {
            rotated.concat(Matrix::translate(-rect.x0, -rect.y0))
        } else {
            rotated
        }
    }
}

/// Stored navigation location for history stacks and numbered bookmarks (`0..=9`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookmarkPos {
    /// 0-based page index.
    pub page: usize,
    /// Horizontal scroll offset in canvas pixels.
    pub scroll_x: f32,
    /// Vertical scroll offset in canvas pixels.
    pub scroll_y: f32,
    /// Zoom resolution in DPI.
    pub dpi: f32,
}

/// Per-tab navigation history stack (`m` push, `t` back, `T` forward) and numbered bookmarks
/// (`<0..9>m` / `<0..9>t` / `'0..9`).
#[derive(Debug, Clone, Default)]
pub struct NavHistory {
    back: Vec<BookmarkPos>,
    forward: Vec<BookmarkPos>,
    bookmarks: [Option<BookmarkPos>; 10],
}

impl NavHistory {
    /// Maximum history depth retained per tab.
    const MAX_ENTRIES: usize = 256;

    /// Creates an empty navigation history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `pos` onto the back stack and clears the forward stack.
    pub fn push(&mut self, pos: BookmarkPos) {
        if self.back.last() == Some(&pos) {
            return;
        }
        if self.back.len() >= Self::MAX_ENTRIES {
            self.back.remove(0);
        }
        self.back.push(pos);
        self.forward.clear();
    }

    /// Steps back in history, pushing `current` onto the forward stack.
    pub fn go_back(&mut self, current: BookmarkPos) -> Option<BookmarkPos> {
        let target = self.back.pop()?;
        if self.forward.len() >= Self::MAX_ENTRIES {
            self.forward.remove(0);
        }
        self.forward.push(current);
        Some(target)
    }

    /// Steps forward in history, pushing `current` onto the back stack.
    pub fn go_forward(&mut self, current: BookmarkPos) -> Option<BookmarkPos> {
        let target = self.forward.pop()?;
        if self.back.len() >= Self::MAX_ENTRIES {
            self.back.remove(0);
        }
        self.back.push(current);
        Some(target)
    }

    /// Stores `pos` in numbered bookmark slot `0..=9`.
    pub fn set_bookmark(&mut self, slot: u8, pos: BookmarkPos) {
        if let Some(entry) = self.bookmarks.get_mut(usize::from(slot)) {
            *entry = Some(pos);
        }
    }

    /// Retrieves numbered bookmark slot `0..=9`, if set.
    #[must_use]
    pub fn bookmark(&self, slot: u8) -> Option<BookmarkPos> {
        self.bookmarks.get(usize::from(slot)).copied().flatten()
    }

    /// Returns the number of entries on the back stack.
    #[must_use]
    pub fn back_len(&self) -> usize {
        self.back.len()
    }

    /// Returns the number of entries on the forward stack.
    #[must_use]
    pub fn forward_len(&self) -> usize {
        self.forward.len()
    }
}

/// Placed page rectangle within the scrolled document canvas coordinate system.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PagePlacement {
    /// 0-based page index.
    pub page: usize,
    /// Original unrotated page bounds in points.
    pub page_bounds: Rect,
    /// Rectangle in document-canvas pixels (before subtracting viewport scroll offset).
    pub canvas_rect: Rect,
    /// Effective scale factor (`dpi / 72.0`).
    pub scale: f32,
    /// Active rotation.
    pub rotation: Rotation,
}

impl PagePlacement {
    /// Converts a canvas pixel position (already shifted by viewport scroll) to page-space
    /// coordinates, returning `None` if outside this page.
    #[must_use]
    pub fn canvas_to_page(&self, canvas_pt: Point) -> Option<Point> {
        if !self.canvas_rect.contains(canvas_pt) {
            return None;
        }
        let local = Point::new(
            canvas_pt.x - self.canvas_rect.x0,
            canvas_pt.y - self.canvas_rect.y0,
        );
        let matrix = self
            .rotation
            .page_to_pixel_matrix(self.page_bounds, self.scale);
        let inv = matrix.invert()?;
        Some(inv.transform_point(local))
    }

    /// Converts a page-space point to document-canvas pixels.
    #[must_use]
    pub fn page_to_canvas(&self, page_pt: Point) -> Point {
        let matrix = self
            .rotation
            .page_to_pixel_matrix(self.page_bounds, self.scale);
        let local = matrix.transform_point(page_pt);
        Point::new(self.canvas_rect.x0 + local.x, self.canvas_rect.y0 + local.y)
    }
}

/// Document viewport state with critically-damped smooth zoom and scroll animation.
#[derive(Debug, Clone)]
pub struct Viewport {
    /// Per-page sizes in points `(width, height)`.
    page_sizes: Vec<(f32, f32)>,
    /// Visible canvas area width in pixels.
    viewport_width: f32,
    /// Visible canvas area height in pixels.
    viewport_height: f32,
    /// Current 0-based active page index.
    current_page: usize,
    /// Multi-page layout mode.
    view_mode: ViewMode,
    /// Active fit policy.
    fit_mode: FitMode,
    /// Active view rotation.
    rotation: Rotation,
    /// Default reset DPI (from `-r`).
    default_dpi: f32,
    /// Current animated DPI.
    dpi: f32,
    /// Target DPI for smooth zoom animation.
    target_dpi: f32,
    /// Current animated horizontal scroll offset in canvas pixels.
    scroll_x: f32,
    /// Target horizontal scroll offset.
    target_scroll_x: f32,
    /// Current animated vertical scroll offset in canvas pixels.
    scroll_y: f32,
    /// Target vertical scroll offset.
    target_scroll_y: f32,
    /// Navigation history and numbered bookmarks.
    pub history: NavHistory,
}

impl Viewport {
    /// Creates a new viewport for a document with `page_sizes` (points) and initial canvas size.
    #[must_use]
    pub fn new(
        page_sizes: Vec<(f32, f32)>,
        viewport_width: f32,
        viewport_height: f32,
        initial_dpi: f32,
    ) -> Self {
        let dpi = initial_dpi.clamp(MIN_DPI, MAX_DPI);
        Self {
            page_sizes,
            viewport_width: viewport_width.max(1.0),
            viewport_height: viewport_height.max(1.0),
            current_page: 0,
            view_mode: ViewMode::Continuous,
            fit_mode: FitMode::Free,
            rotation: Rotation::Deg0,
            default_dpi: dpi,
            dpi,
            target_dpi: dpi,
            scroll_x: 0.0,
            target_scroll_x: 0.0,
            scroll_y: 0.0,
            target_scroll_y: 0.0,
            history: NavHistory::new(),
        }
    }

    /// Replaces the page size table (e.g. after reflow or page edit), clamping `current_page`.
    pub fn set_page_sizes(&mut self, page_sizes: Vec<(f32, f32)>) {
        self.page_sizes = page_sizes;
        if self.page_sizes.is_empty() {
            self.current_page = 0;
        } else if self.current_page >= self.page_sizes.len() {
            self.current_page = self.page_sizes.len() - 1;
        }
        self.recompute_fit_immediate();
        self.clamp_scroll();
    }

    /// Updates the viewport canvas pixel dimensions and re-applies any active [`FitMode`].
    pub fn resize(&mut self, width: f32, height: f32) {
        self.viewport_width = width.max(1.0);
        self.viewport_height = height.max(1.0);
        self.recompute_fit_immediate();
        self.clamp_scroll();
    }

    /// Returns the total number of pages tracked by this viewport.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.page_sizes.len()
    }

    /// Returns the 0-based active page index.
    #[must_use]
    pub const fn current_page(&self) -> usize {
        self.current_page
    }

    /// Returns the current effective DPI.
    #[must_use]
    pub const fn dpi(&self) -> f32 {
        self.dpi
    }

    /// Returns the target DPI.
    #[must_use]
    pub const fn target_dpi(&self) -> f32 {
        self.target_dpi
    }

    /// Returns the current magnification factor (`dpi / 72.0`).
    #[must_use]
    pub fn scale(&self) -> f32 {
        self.dpi / DEFAULT_DPI
    }

    /// Returns the active [`ViewMode`].
    #[must_use]
    pub const fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

    /// Switches layout [`ViewMode`] and keeps the active page centered.
    pub fn set_view_mode(&mut self, mode: ViewMode) {
        self.view_mode = mode;
        self.recompute_fit_immediate();
        self.jump_to_page_immediate(self.current_page);
    }

    /// Returns the active [`FitMode`].
    #[must_use]
    pub const fn fit_mode(&self) -> FitMode {
        self.fit_mode
    }

    /// Applies a [`FitMode`] and animates smoothly to the fitted DPI.
    pub fn set_fit_mode(&mut self, mode: FitMode) {
        self.fit_mode = mode;
        if let Some(fitted) = self.compute_fit_dpi(mode) {
            self.target_dpi = fitted.clamp(MIN_DPI, MAX_DPI);
            self.target_scroll_x = 0.0;
        }
    }

    /// Returns the active [`Rotation`].
    #[must_use]
    pub const fn rotation(&self) -> Rotation {
        self.rotation
    }

    /// Rotates the view clockwise by 90 degrees (`]`).
    pub fn rotate_cw(&mut self) {
        self.rotation = self.rotation.cw();
        self.recompute_fit_immediate();
        self.clamp_scroll();
    }

    /// Rotates the view counter-clockwise by 90 degrees (`[`).
    pub fn rotate_ccw(&mut self) {
        self.rotation = self.rotation.ccw();
        self.recompute_fit_immediate();
        self.clamp_scroll();
    }

    /// Returns the current scroll position `(scroll_x, scroll_y)` in canvas pixels.
    #[must_use]
    pub const fn scroll(&self) -> (f32, f32) {
        (self.scroll_x, self.scroll_y)
    }

    /// Returns the viewport canvas size `(width, height)` in pixels.
    #[must_use]
    pub const fn viewport_size(&self) -> (f32, f32) {
        (self.viewport_width, self.viewport_height)
    }

    /// Returns the visible rectangle in document-canvas coordinates.
    #[must_use]
    pub fn visible_canvas_rect(&self) -> Rect {
        Rect::new(
            self.scroll_x,
            self.scroll_y,
            self.scroll_x + self.viewport_width,
            self.scroll_y + self.viewport_height,
        )
    }

    /// Returns a [`BookmarkPos`] representing the current position.
    #[must_use]
    pub const fn bookmark_pos(&self) -> BookmarkPos {
        BookmarkPos {
            page: self.current_page,
            scroll_x: self.target_scroll_x,
            scroll_y: self.target_scroll_y,
            dpi: self.target_dpi,
        }
    }

    /// Restores a previously saved [`BookmarkPos`].
    pub fn restore_bookmark(&mut self, pos: BookmarkPos) {
        if self.page_sizes.is_empty() {
            return;
        }
        self.fit_mode = FitMode::Free;
        self.current_page = pos.page.min(self.page_sizes.len() - 1);
        self.dpi = pos.dpi.clamp(MIN_DPI, MAX_DPI);
        self.target_dpi = self.dpi;
        self.scroll_x = pos.scroll_x;
        self.target_scroll_x = pos.scroll_x;
        self.scroll_y = pos.scroll_y;
        self.target_scroll_y = pos.scroll_y;
        self.clamp_scroll();
    }

    /// Returns whether smooth scroll or zoom animation is currently in progress.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        (self.dpi - self.target_dpi).abs() > 0.05
            || (self.scroll_x - self.target_scroll_x).abs() > 0.25
            || (self.scroll_y - self.target_scroll_y).abs() > 0.25
    }

    /// Advances smooth zoom and scroll interpolation by `dt_secs` seconds.
    ///
    /// Returns `true` if any visible camera parameter changed.
    pub fn step_animation(&mut self, dt_secs: f32) -> bool {
        if !self.is_animating() {
            return false;
        }
        let dt = dt_secs.clamp(0.001, 0.1);
        // Critically damped exponential approach (~16 Hz stiffness -> settles smoothly in ~180 ms).
        let alpha = 1.0 - (-16.0 * dt).exp();
        self.dpi += (self.target_dpi - self.dpi) * alpha;
        self.scroll_x += (self.target_scroll_x - self.scroll_x) * alpha;
        self.scroll_y += (self.target_scroll_y - self.scroll_y) * alpha;

        if (self.dpi - self.target_dpi).abs() <= 0.05 {
            self.dpi = self.target_dpi;
        }
        if (self.scroll_x - self.target_scroll_x).abs() <= 0.25 {
            self.scroll_x = self.target_scroll_x;
        }
        if (self.scroll_y - self.target_scroll_y).abs() <= 0.25 {
            self.scroll_y = self.target_scroll_y;
        }
        self.clamp_scroll();
        self.sync_current_page_from_scroll();
        true
    }

    /// Immediately finishes any pending smooth animation (useful in headless tests or snap jumps).
    pub fn settle_animation(&mut self) {
        self.dpi = self.target_dpi;
        self.scroll_x = self.target_scroll_x;
        self.scroll_y = self.target_scroll_y;
        self.clamp_scroll();
        self.sync_current_page_from_scroll();
    }

    /// Smoothly zooms by multiplicative `factor` anchored around viewport pixel `anchor`.
    pub fn zoom_by_at(&mut self, factor: f32, anchor: Point) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        self.fit_mode = FitMode::Free;
        let old_dpi = self.target_dpi;
        let new_dpi = (old_dpi * factor).clamp(MIN_DPI, MAX_DPI);
        let ratio = new_dpi / old_dpi.max(1.0);
        self.target_dpi = new_dpi;
        // Keep the document point under `anchor` stationary as zoom scales.
        self.target_scroll_x = (self.target_scroll_x + anchor.x) * ratio - anchor.x;
        self.target_scroll_y = (self.target_scroll_y + anchor.y) * ratio - anchor.y;
        self.clamp_targets();
    }

    /// Zooms in around the viewport center.
    pub fn zoom_in(&mut self) {
        self.zoom_by_at(
            ZOOM_STEP_FACTOR,
            Point::new(self.viewport_width * 0.5, self.viewport_height * 0.5),
        );
    }

    /// Zooms out around the viewport center.
    pub fn zoom_out(&mut self) {
        self.zoom_by_at(
            1.0 / ZOOM_STEP_FACTOR,
            Point::new(self.viewport_width * 0.5, self.viewport_height * 0.5),
        );
    }

    /// Sets an exact target DPI (or resets to `default_dpi` when `dpi` is `None`).
    pub fn set_zoom_dpi(&mut self, dpi: Option<f32>) {
        self.fit_mode = FitMode::Free;
        let target = dpi.unwrap_or(self.default_dpi).clamp(MIN_DPI, MAX_DPI);
        let ratio = target / self.target_dpi.max(1.0);
        self.target_dpi = target;
        let cx = self.viewport_width * 0.5;
        let cy = self.viewport_height * 0.5;
        self.target_scroll_x = (self.target_scroll_x + cx) * ratio - cx;
        self.target_scroll_y = (self.target_scroll_y + cy) * ratio - cy;
        self.clamp_targets();
    }

    /// Smoothly scrolls by `(dx, dy)` canvas pixels.
    pub fn scroll_by(&mut self, dx: f32, dy: f32) {
        self.target_scroll_x += dx;
        self.target_scroll_y += dy;
        self.clamp_targets();
        self.sync_current_page_from_target();
    }

    /// Immediately pans by `(dx, dy)` pixels (for direct mouse drag without lag).
    pub fn pan_immediate(&mut self, dx: f32, dy: f32) {
        self.scroll_x += dx;
        self.scroll_y += dy;
        self.target_scroll_x = self.scroll_x;
        self.target_scroll_y = self.scroll_y;
        self.clamp_scroll();
        self.sync_current_page_from_scroll();
    }

    /// `mupdf-gl`-compatible left pan: pans left if wider than viewport, otherwise jumps to the
    /// previous page.
    pub fn pan_left_or_prev_page(&mut self) {
        let (content_w, _) = self.content_extent(self.target_dpi);
        if content_w > self.viewport_width + 1.0 {
            self.scroll_by(-self.viewport_width * 0.15, 0.0);
        } else {
            self.prev_page();
        }
    }

    /// `mupdf-gl`-compatible right pan: pans right if wider than viewport, otherwise jumps to the
    /// next page.
    pub fn pan_right_or_next_page(&mut self) {
        let (content_w, _) = self.content_extent(self.target_dpi);
        if content_w > self.viewport_width + 1.0 {
            self.scroll_by(self.viewport_width * 0.15, 0.0);
        } else {
            self.next_page();
        }
    }

    /// Scrolls down by ~85% of viewport height, advancing to the next page in single-page modes.
    pub fn scroll_page_down(&mut self) {
        match self.view_mode {
            ViewMode::Continuous => self.scroll_by(0.0, self.viewport_height * 0.85),
            ViewMode::Single | ViewMode::Facing | ViewMode::Book => {
                let (_, content_h) = self.content_extent(self.target_dpi);
                if self.target_scroll_y + self.viewport_height + 2.0 < content_h {
                    self.scroll_by(0.0, self.viewport_height * 0.85);
                } else {
                    self.next_page();
                }
            }
        }
    }

    /// Scrolls up by ~85% of viewport height, moving to the previous page in single-page modes.
    pub fn scroll_page_up(&mut self) {
        match self.view_mode {
            ViewMode::Continuous => self.scroll_by(0.0, -self.viewport_height * 0.85),
            ViewMode::Single | ViewMode::Facing | ViewMode::Book => {
                if self.target_scroll_y > 2.0 {
                    self.scroll_by(0.0, -self.viewport_height * 0.85);
                } else {
                    self.prev_page();
                }
            }
        }
    }

    /// Advances directly to the next page (or next spread in facing/book mode).
    pub fn next_page(&mut self) {
        if self.page_sizes.is_empty() {
            return;
        }
        let step = match self.view_mode {
            ViewMode::Facing => 2,
            ViewMode::Book if self.current_page > 0 => 2,
            _ => 1,
        };
        let next = (self.current_page + step).min(self.page_sizes.len() - 1);
        self.jump_to_page_immediate(next);
    }

    /// Moves directly to the previous page (or previous spread in facing/book mode).
    pub fn prev_page(&mut self) {
        if self.page_sizes.is_empty() {
            return;
        }
        let step = match self.view_mode {
            ViewMode::Facing => 2,
            ViewMode::Book if self.current_page > 1 => 2,
            _ => 1,
        };
        let prev = self.current_page.saturating_sub(step);
        self.jump_to_page_immediate(prev);
    }

    /// Jumps directly to 0-based page `index` (clamped safely if out of range).
    pub fn jump_to_page_immediate(&mut self, index: usize) {
        if self.page_sizes.is_empty() {
            self.current_page = 0;
            return;
        }
        let clamped = index.min(self.page_sizes.len() - 1);
        self.current_page = clamped;
        self.recompute_fit_immediate();
        let placements = self.placements_at_dpi(self.target_dpi);
        if let Some(found) = placements.iter().find(|p| p.page == clamped) {
            self.scroll_x = 0.0;
            self.target_scroll_x = 0.0;
            self.scroll_y = (found.canvas_rect.y0 - PAGE_GAP_PX * 0.5).max(0.0);
            self.target_scroll_y = self.scroll_y;
        }
        self.clamp_scroll();
    }

    /// Navigates to a PDF/document [`Destination`], pushing the current position onto history.
    pub fn goto_destination(&mut self, dest: Destination) {
        self.history.push(self.bookmark_pos());
        self.jump_to_page_immediate(dest.page);
        match dest.view {
            DestinationView::Fit => self.set_fit_mode(FitMode::FitPage),
            DestinationView::FitWidth(y) => {
                self.set_fit_mode(FitMode::FitWidth);
                self.settle_animation();
                if let Some(y_pt) = y {
                    self.scroll_to_page_point(dest.page, Point::new(0.0, y_pt));
                }
            }
            DestinationView::FitHeight(x) => {
                self.set_fit_mode(FitMode::FitHeight);
                self.settle_animation();
                if let Some(x_pt) = x {
                    self.scroll_to_page_point(dest.page, Point::new(x_pt, 0.0));
                }
            }
            DestinationView::Position { x, y, zoom } => {
                if let Some(z) = zoom
                    && z.is_finite()
                    && z > 0.0
                {
                    self.set_zoom_dpi(Some(z * DEFAULT_DPI));
                    self.settle_animation();
                }
                if x.is_some() || y.is_some() {
                    self.scroll_to_page_point(
                        dest.page,
                        Point::new(x.unwrap_or(0.0), y.unwrap_or(0.0)),
                    );
                }
            }
            DestinationView::FitArea(rect) if !rect.is_empty() => {
                let sx = self.viewport_width / rect.width().max(1.0);
                let sy = self.viewport_height / rect.height().max(1.0);
                self.set_zoom_dpi(Some((sx.min(sy) * DEFAULT_DPI).clamp(MIN_DPI, MAX_DPI)));
                self.settle_animation();
                self.scroll_to_page_point(dest.page, Point::new(rect.x0, rect.y0));
            }
            _ => {}
        }
    }

    /// Scrolls so that `page_pt` on `page` appears near the top-left of the viewport.
    pub fn scroll_to_page_point(&mut self, page: usize, page_pt: Point) {
        let placements = self.placements();
        if let Some(placed) = placements.iter().find(|p| p.page == page) {
            let canvas_pt = placed.page_to_canvas(page_pt);
            self.target_scroll_x = (canvas_pt.x - 24.0).max(0.0);
            self.target_scroll_y = (canvas_pt.y - 24.0).max(0.0);
            self.settle_animation();
        }
    }

    /// Computes the ideal desktop window size to tightly wrap the current rendered page (`w` key).
    #[must_use]
    pub fn shrinkwrap_size(&self, chrome_width: u32, chrome_height: u32) -> (u32, u32) {
        let (pw, ph) = self
            .page_sizes
            .get(self.current_page)
            .copied()
            .unwrap_or((612.0, 792.0));
        let (rw, rh) = self.rotation.rotated_size(pw, ph);
        let scale = self.target_dpi / DEFAULT_DPI;
        let width = (rw * scale).ceil().clamp(240.0, 3840.0) as u32 + chrome_width;
        let height = (rh * scale).ceil().clamp(240.0, 2160.0) as u32 + chrome_height;
        (width, height)
    }

    /// Returns the layout placements for all pages active in the current [`ViewMode`].
    #[must_use]
    pub fn placements(&self) -> Vec<PagePlacement> {
        self.placements_at_dpi(self.dpi)
    }

    /// Returns only the page placements intersecting the currently visible viewport rectangle.
    #[must_use]
    pub fn visible_placements(&self) -> Vec<PagePlacement> {
        let view_rect = Rect::new(
            self.scroll_x,
            self.scroll_y,
            self.scroll_x + self.viewport_width,
            self.scroll_y + self.viewport_height,
        );
        self.placements()
            .into_iter()
            .filter(|p| !p.canvas_rect.intersect(view_rect).is_empty())
            .collect()
    }

    /// Maps a point in canvas-viewport coordinates `(0..viewport_width, 0..viewport_height)` to
    /// `(page_index, page_space_point)`.
    #[must_use]
    pub fn viewport_to_page(&self, viewport_pt: Point) -> Option<(usize, Point)> {
        let canvas_pt = Point::new(viewport_pt.x + self.scroll_x, viewport_pt.y + self.scroll_y);
        for placed in self.visible_placements() {
            if let Some(page_pt) = placed.canvas_to_page(canvas_pt) {
                return Some((placed.page, page_pt));
            }
        }
        None
    }

    /// Maps `(page_index, page_space_point)` to canvas-viewport coordinates.
    #[must_use]
    pub fn page_to_viewport(&self, page: usize, page_pt: Point) -> Option<Point> {
        let placed = self.placements().into_iter().find(|p| p.page == page)?;
        let canvas_pt = placed.page_to_canvas(page_pt);
        Some(Point::new(
            canvas_pt.x - self.scroll_x,
            canvas_pt.y - self.scroll_y,
        ))
    }

    fn compute_fit_dpi(&self, mode: FitMode) -> Option<f32> {
        let (pw, ph) = self.page_sizes.get(self.current_page).copied()?;
        let (rw, rh) = self.rotation.rotated_size(pw, ph);
        let spread_multiplier = match self.view_mode {
            ViewMode::Facing => 2.0,
            ViewMode::Book if self.current_page > 0 => 2.0,
            _ => 1.0,
        };
        let avail_w = (self.viewport_width - PAGE_GAP_PX * (spread_multiplier + 1.0)).max(32.0);
        let avail_h = (self.viewport_height - PAGE_GAP_PX * 2.0).max(32.0);
        let fit_w = avail_w / (rw * spread_multiplier).max(1.0) * DEFAULT_DPI;
        let fit_h = avail_h / rh.max(1.0) * DEFAULT_DPI;
        match mode {
            FitMode::Free => None,
            FitMode::FitWidth => Some(fit_w),
            FitMode::FitHeight => Some(fit_h),
            FitMode::FitPage => Some(fit_w.min(fit_h)),
        }
    }

    fn recompute_fit_immediate(&mut self) {
        if let Some(fitted) = self.compute_fit_dpi(self.fit_mode) {
            let clamped = fitted.clamp(MIN_DPI, MAX_DPI);
            self.dpi = clamped;
            self.target_dpi = clamped;
        }
    }

    fn placements_at_dpi(&self, dpi: f32) -> Vec<PagePlacement> {
        let scale = dpi / DEFAULT_DPI;
        let total = self.page_sizes.len();
        if total == 0 {
            return Vec::new();
        }
        match self.view_mode {
            ViewMode::Continuous => {
                let mut out = Vec::with_capacity(total);
                let mut y = PAGE_GAP_PX;
                for (index, &(pw, ph)) in self.page_sizes.iter().enumerate() {
                    let (rw, rh) = self.rotation.rotated_size(pw, ph);
                    let w = rw * scale;
                    let h = rh * scale;
                    let x0 = ((self.viewport_width - w) * 0.5).max(PAGE_GAP_PX);
                    out.push(PagePlacement {
                        page: index,
                        page_bounds: Rect::new(0.0, 0.0, pw, ph),
                        canvas_rect: Rect::new(x0, y, x0 + w, y + h),
                        scale,
                        rotation: self.rotation,
                    });
                    y += h + PAGE_GAP_PX;
                }
                out
            }
            ViewMode::Single => {
                let page = self.current_page.min(total - 1);
                let (pw, ph) = self.page_sizes[page];
                let (rw, rh) = self.rotation.rotated_size(pw, ph);
                let w = rw * scale;
                let h = rh * scale;
                let x0 = ((self.viewport_width - w) * 0.5).max(PAGE_GAP_PX);
                let y0 = ((self.viewport_height - h) * 0.5).max(PAGE_GAP_PX);
                vec![PagePlacement {
                    page,
                    page_bounds: Rect::new(0.0, 0.0, pw, ph),
                    canvas_rect: Rect::new(x0, y0, x0 + w, y0 + h),
                    scale,
                    rotation: self.rotation,
                }]
            }
            ViewMode::Facing | ViewMode::Book => {
                let spread = self.active_spread_pages();
                let mut widths = Vec::with_capacity(spread.len());
                let mut max_h = 0.0_f32;
                for &idx in &spread {
                    let (pw, ph) = self.page_sizes[idx];
                    let (rw, rh) = self.rotation.rotated_size(pw, ph);
                    widths.push((idx, pw, ph, rw * scale, rh * scale));
                    max_h = max_h.max(rh * scale);
                }
                let total_w: f32 = widths.iter().map(|t| t.3).sum::<f32>()
                    + PAGE_GAP_PX * (widths.len().saturating_sub(1) as f32);
                let mut x = ((self.viewport_width - total_w) * 0.5).max(PAGE_GAP_PX);
                let y_base = ((self.viewport_height - max_h) * 0.5).max(PAGE_GAP_PX);
                let mut out = Vec::with_capacity(widths.len());
                for (idx, pw, ph, w, h) in widths {
                    let y0 = y_base + (max_h - h) * 0.5;
                    out.push(PagePlacement {
                        page: idx,
                        page_bounds: Rect::new(0.0, 0.0, pw, ph),
                        canvas_rect: Rect::new(x, y0, x + w, y0 + h),
                        scale,
                        rotation: self.rotation,
                    });
                    x += w + PAGE_GAP_PX;
                }
                out
            }
        }
    }

    fn active_spread_pages(&self) -> Vec<usize> {
        let total = self.page_sizes.len();
        if total == 0 {
            return Vec::new();
        }
        let cur = self.current_page.min(total - 1);
        match self.view_mode {
            ViewMode::Facing => {
                let left = cur - (cur % 2);
                if left + 1 < total {
                    vec![left, left + 1]
                } else {
                    vec![left]
                }
            }
            ViewMode::Book => {
                if cur == 0 {
                    vec![0]
                } else {
                    let left = if cur % 2 == 1 { cur } else { cur - 1 };
                    if left + 1 < total {
                        vec![left, left + 1]
                    } else {
                        vec![left]
                    }
                }
            }
            ViewMode::Continuous | ViewMode::Single => vec![cur],
        }
    }

    fn content_extent(&self, dpi: f32) -> (f32, f32) {
        let placements = self.placements_at_dpi(dpi);
        let max_x = placements
            .iter()
            .map(|p| p.canvas_rect.x1 + PAGE_GAP_PX)
            .fold(self.viewport_width, f32::max);
        let max_y = placements
            .iter()
            .map(|p| p.canvas_rect.y1 + PAGE_GAP_PX)
            .fold(self.viewport_height, f32::max);
        (max_x, max_y)
    }

    fn clamp_targets(&mut self) {
        let (max_w, max_h) = self.content_extent(self.target_dpi);
        let max_x = (max_w - self.viewport_width).max(0.0);
        let max_y = (max_h - self.viewport_height).max(0.0);
        self.target_scroll_x = self.target_scroll_x.clamp(0.0, max_x);
        self.target_scroll_y = self.target_scroll_y.clamp(0.0, max_y);
    }

    fn clamp_scroll(&mut self) {
        self.clamp_targets();
        let (max_w, max_h) = self.content_extent(self.dpi);
        let max_x = (max_w - self.viewport_width).max(0.0);
        let max_y = (max_h - self.viewport_height).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_x);
        self.scroll_y = self.scroll_y.clamp(0.0, max_y);
    }

    fn sync_current_page_from_scroll(&mut self) {
        if self.view_mode != ViewMode::Continuous {
            return;
        }
        let center_y = self.scroll_y + self.viewport_height * 0.5;
        let placements = self.placements();
        if let Some(best) = placements.iter().min_by(|a, b| {
            let da = ((a.canvas_rect.y0 + a.canvas_rect.y1) * 0.5 - center_y).abs();
            let db = ((b.canvas_rect.y0 + b.canvas_rect.y1) * 0.5 - center_y).abs();
            da.total_cmp(&db)
        }) {
            self.current_page = best.page;
        }
    }

    fn sync_current_page_from_target(&mut self) {
        if self.view_mode != ViewMode::Continuous {
            return;
        }
        let center_y = self.target_scroll_y + self.viewport_height * 0.5;
        let placements = self.placements_at_dpi(self.target_dpi);
        if let Some(best) = placements.iter().min_by(|a, b| {
            let da = ((a.canvas_rect.y0 + a.canvas_rect.y1) * 0.5 - center_y).abs();
            let db = ((b.canvas_rect.y0 + b.canvas_rect.y1) * 0.5 - center_y).abs();
            da.total_cmp(&db)
        }) {
            self.current_page = best.page;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_zoom_and_scroll_settle_cleanly() {
        let mut vp = Viewport::new(vec![(612.0, 792.0); 5], 800.0, 600.0, 72.0);
        vp.zoom_in();
        vp.scroll_by(0.0, 300.0);
        assert!(vp.is_animating());
        for _ in 0..80 {
            vp.step_animation(1.0 / 60.0);
        }
        assert!(!vp.is_animating());
        assert!((vp.dpi() - 72.0 * ZOOM_STEP_FACTOR).abs() < 0.2);
    }

    #[test]
    fn screen_page_coordinate_roundtrip_across_all_rotations() {
        let mut vp = Viewport::new(vec![(200.0, 300.0)], 800.0, 800.0, 144.0);
        vp.set_view_mode(ViewMode::Single);
        for _ in 0..4 {
            let p = Point::new(40.0, 80.0);
            let screen = vp.page_to_viewport(0, p).expect("on screen");
            let (page, back) = vp.viewport_to_page(screen).expect("hits page");
            assert_eq!(page, 0);
            assert!((back.x - p.x).abs() < 1e-3 && (back.y - p.y).abs() < 1e-3);
            vp.rotate_cw();
        }
    }

    #[test]
    fn book_and_facing_spreads_pair_correctly() {
        let mut vp = Viewport::new(vec![(400.0, 600.0); 5], 1200.0, 800.0, 72.0);
        vp.set_view_mode(ViewMode::Book);
        assert_eq!(vp.placements().len(), 1); // cover page 0 alone
        vp.next_page();
        let spread: Vec<usize> = vp.placements().iter().map(|p| p.page).collect();
        assert_eq!(spread, vec![1, 2]);

        vp.set_view_mode(ViewMode::Facing);
        vp.jump_to_page_immediate(0);
        let facing: Vec<usize> = vp.placements().iter().map(|p| p.page).collect();
        assert_eq!(facing, vec![0, 1]);
    }

    #[test]
    fn history_and_numbered_bookmarks_work() {
        let mut vp = Viewport::new(vec![(600.0, 800.0); 10], 800.0, 600.0, 72.0);
        let p0 = vp.bookmark_pos();
        vp.history.push(p0);
        vp.jump_to_page_immediate(4);
        vp.history.set_bookmark(3, vp.bookmark_pos());
        vp.jump_to_page_immediate(8);

        let back = vp.history.go_back(vp.bookmark_pos()).expect("back");
        vp.restore_bookmark(back);
        assert_eq!(vp.current_page(), 0);

        let fwd = vp.history.go_forward(vp.bookmark_pos()).expect("forward");
        vp.restore_bookmark(fwd);
        assert_eq!(vp.current_page(), 8);

        let mark = vp.history.bookmark(3).expect("slot 3");
        vp.restore_bookmark(mark);
        assert_eq!(vp.current_page(), 4);
    }
}
