//! Asynchronous page tile & thumbnail rendering with bounded LRU memory and cancellation.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::ops::Range;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use rayon::prelude::*;
use rupdf::Document;
use rupdf_core::{CancelToken, IntRect, Rect};
use rupdf_display::{DisplayList, PageOptions, PageParts, PagedDocument, Usage};
use rupdf_pdf::content::{LayerState, PageChange};
use rupdf_render::{AlphaChannel, Background, Depth, RenderOptions, Renderer, Splitting};

use crate::color_mode::{DisplayColorSettings, detect_photo_regions, postprocess_pixmap_to_rgba8};
use crate::error::ViewerError;
use crate::transitions::RgbaFrame;
use crate::viewport::{PagePlacement, Rotation, Viewport};

/// Default square tile dimension in physical pixels.
pub const TILE_SIZE: i32 = 256;

/// Default maximum memory budget for rendered high-resolution page tiles (128 MiB).
pub const DEFAULT_TILE_CACHE_BYTES: usize = 128 * 1024 * 1024;

/// Default maximum memory budget for progressive low-resolution page previews (16 MiB).
pub const DEFAULT_PREVIEW_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum memory budget for sidebar page thumbnails (32 MiB).
pub const DEFAULT_THUMBNAIL_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Resolution in DPI used for fast low-res page previews shown while crisp tiles render.
pub const LOW_RES_PREVIEW_DPI: f32 = 36.0;

/// Maximum width or height in pixels of generated sidebar thumbnails.
pub const THUMBNAIL_MAX_SIDE_PX: f32 = 160.0;

/// Unique cache key identifying one rendered page tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    /// Owning document tab identifier (`0` for standalone renders outside a tab).
    pub tab_id: u64,
    /// Document snapshot / layer generation counter.
    pub doc_generation: u64,
    /// 0-based page index.
    pub page: usize,
    /// Render resolution rounded to milli-DPI (`(dpi * 1000.0).round() as u32`).
    pub dpi_millis: u32,
    /// Clockwise rotation quadrant (`0..=3`).
    pub rotation_quadrants: u8,
    /// Hash fingerprint of [`DisplayColorSettings`] (filter mode, ICC, overprint, AA, spots).
    pub color_fingerprint: u64,
    /// Horizontal tile grid index (`pixel_x / TILE_SIZE`).
    pub tile_x: i32,
    /// Vertical tile grid index (`pixel_y / TILE_SIZE`).
    pub tile_y: i32,
}

impl TileKey {
    /// Converts floating-point `dpi` into a deterministic milli-DPI cache key bucket.
    #[must_use]
    pub fn quantize_dpi(dpi: f32) -> u32 {
        let clamped = if dpi.is_finite() && dpi > 0.0 {
            dpi.clamp(1.0, 2400.0)
        } else {
            72.0
        };
        (clamped * 1000.0).round() as u32
    }
}

/// Unique cache key for a low-resolution progressive preview bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreviewKey {
    /// Owning document tab identifier (`0` for standalone renders outside a tab).
    pub tab_id: u64,
    /// Document snapshot / layer generation counter.
    pub doc_generation: u64,
    /// 0-based page index.
    pub page: usize,
    /// Clockwise rotation quadrant (`0..=3`).
    pub rotation_quadrants: u8,
    /// Hash fingerprint of [`DisplayColorSettings`].
    pub color_fingerprint: u64,
}

/// Unique cache key for a sidebar page thumbnail bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThumbnailKey {
    /// Owning document tab identifier (`0` for standalone renders outside a tab).
    pub tab_id: u64,
    /// Document snapshot / layer generation counter.
    pub doc_generation: u64,
    /// 0-based page index.
    pub page: usize,
    /// Hash fingerprint of [`DisplayColorSettings`].
    pub color_fingerprint: u64,
}

/// Tightly packed RGBA8 raster bitmap for a single tile, preview, or thumbnail.
#[derive(Debug, Clone)]
pub struct TileBitmap {
    /// Pixel coordinates covered inside the rendered page coordinate space.
    pub area: IntRect,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Tightly packed RGBA8 samples (`width * height * 4` bytes).
    pub pixels: Arc<[u8]>,
}

impl TileBitmap {
    /// Creates a new [`TileBitmap`] from RGBA8 bytes.
    #[must_use]
    pub fn new(area: IntRect, width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            area,
            width,
            height,
            pixels: Arc::from(pixels),
        }
    }

    /// Memory footprint of the RGBA8 pixel buffer in bytes.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.pixels.len()
    }
}

#[derive(Debug, Clone)]
struct LruEntry {
    bitmap: TileBitmap,
    last_used: u64,
}

/// Generic byte-bounded LRU bitmap store.
#[derive(Debug, Clone)]
struct BoundedBitmapLru<K: Eq + Hash + Copy> {
    entries: HashMap<K, LruEntry>,
    total_bytes: usize,
    max_bytes: usize,
    clock: u64,
}

impl<K: Eq + Hash + Copy> BoundedBitmapLru<K> {
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_bytes: max_bytes.max(1),
            clock: 0,
        }
    }

    fn get(&mut self, key: K) -> Option<&TileBitmap> {
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        let entry = self.entries.get_mut(&key)?;
        entry.last_used = stamp;
        Some(&entry.bitmap)
    }

    fn peek(&self, key: K) -> Option<&TileBitmap> {
        self.entries.get(&key).map(|entry| &entry.bitmap)
    }

    fn insert(&mut self, key: K, bitmap: TileBitmap) {
        let new_bytes = bitmap.byte_len();
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bitmap.byte_len());
        }
        // Evict least-recently-used entries until the budget can accommodate `new_bytes`.
        while self.total_bytes.saturating_add(new_bytes) > self.max_bytes
            && !self.entries.is_empty()
        {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k);
            let Some(victim) = oldest else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bitmap.byte_len());
            }
        }
        // If a single oversized tile exceeds `max_bytes`, keep it only if it fits or the cache is
        // completely empty so callers can always display at least the active tile.
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
        self.entries.insert(
            key,
            LruEntry {
                bitmap,
                last_used: self.clock,
            },
        );
    }

    fn retain(&mut self, mut predicate: impl FnMut(&K, &TileBitmap) -> bool) {
        let mut removed_bytes = 0_usize;
        self.entries.retain(|k, entry| {
            let keep = predicate(k, &entry.bitmap);
            if !keep {
                removed_bytes = removed_bytes.saturating_add(entry.bitmap.byte_len());
            }
            keep
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Bounded LRU cache holding rendered high-resolution tiles, low-resolution previews, and page
/// thumbnails for a document tab.
#[derive(Debug, Clone)]
pub struct TileCache {
    tiles: BoundedBitmapLru<TileKey>,
    previews: BoundedBitmapLru<PreviewKey>,
    thumbnails: BoundedBitmapLru<ThumbnailKey>,
    tab_id: u64,
    generation: u64,
}

impl Default for TileCache {
    fn default() -> Self {
        Self::new(
            DEFAULT_TILE_CACHE_BYTES,
            DEFAULT_PREVIEW_CACHE_BYTES,
            DEFAULT_THUMBNAIL_CACHE_BYTES,
        )
    }
}

impl TileCache {
    /// Creates a tile cache with explicit byte budgets for tiles, previews, and thumbnails.
    #[must_use]
    pub fn new(tile_bytes: usize, preview_bytes: usize, thumbnail_bytes: usize) -> Self {
        Self {
            tiles: BoundedBitmapLru::new(tile_bytes),
            previews: BoundedBitmapLru::new(preview_bytes),
            thumbnails: BoundedBitmapLru::new(thumbnail_bytes),
            tab_id: 0,
            generation: 1,
        }
    }

    /// Binds this cache exclusively to `tab_id`, rejecting foreign-tab keys on insertion.
    #[must_use]
    pub const fn with_tab_id(mut self, tab_id: u64) -> Self {
        self.tab_id = tab_id;
        self
    }

    /// Returns the owning tab identifier (`0` when unbound).
    #[must_use]
    pub const fn tab_id(&self) -> u64 {
        self.tab_id
    }

    /// Updates the owning tab identifier.
    pub fn set_tab_id(&mut self, tab_id: u64) {
        self.tab_id = tab_id;
    }

    /// Returns the current document/layer generation counter.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Advances the generation counter, logically invalidating stale tiles across the document.
    pub fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation
    }

    /// Looks up a high-resolution tile and refreshes its LRU timestamp.
    pub fn get_tile(&mut self, key: TileKey) -> Option<&TileBitmap> {
        self.tiles.get(key)
    }

    /// Looks up a high-resolution tile without mutating LRU order.
    #[must_use]
    pub fn peek_tile(&self, key: TileKey) -> Option<&TileBitmap> {
        self.tiles.peek(key)
    }

    /// Inserts a rendered high-resolution tile, evicting oldest entries if needed.
    ///
    /// When this cache is bound to a non-zero `tab_id`, keys belonging to a different tab are
    /// ignored so cross-tab render results can never corrupt this tab's pages.
    pub fn insert_tile(&mut self, key: TileKey, bitmap: TileBitmap) {
        if self.tab_id != 0 && key.tab_id != self.tab_id {
            return;
        }
        self.tiles.insert(key, bitmap);
    }

    /// Looks up a low-resolution progressive preview bitmap and refreshes its LRU timestamp.
    pub fn get_preview(&mut self, key: PreviewKey) -> Option<&TileBitmap> {
        self.previews.get(key)
    }

    /// Looks up a low-resolution preview without mutating LRU order.
    #[must_use]
    pub fn peek_preview(&self, key: PreviewKey) -> Option<&TileBitmap> {
        self.previews.peek(key)
    }

    /// Inserts a low-resolution preview bitmap.
    pub fn insert_preview(&mut self, key: PreviewKey, bitmap: TileBitmap) {
        if self.tab_id != 0 && key.tab_id != self.tab_id {
            return;
        }
        self.previews.insert(key, bitmap);
    }

    /// Looks up a sidebar thumbnail bitmap and refreshes its LRU timestamp.
    pub fn get_thumbnail(&mut self, key: ThumbnailKey) -> Option<&TileBitmap> {
        self.thumbnails.get(key)
    }

    /// Looks up a sidebar thumbnail without mutating LRU order.
    #[must_use]
    pub fn peek_thumbnail(&self, key: ThumbnailKey) -> Option<&TileBitmap> {
        self.thumbnails.peek(key)
    }

    /// Inserts a sidebar thumbnail bitmap.
    pub fn insert_thumbnail(&mut self, key: ThumbnailKey, bitmap: TileBitmap) {
        if self.tab_id != 0 && key.tab_id != self.tab_id {
            return;
        }
        self.thumbnails.insert(key, bitmap);
    }

    /// Drops all cached tiles, previews, and thumbnails for `page`.
    pub fn invalidate_page(&mut self, page: usize) {
        self.tiles.retain(|key, _| key.page != page);
        self.previews.retain(|key, _| key.page != page);
        self.thumbnails.retain(|key, _| key.page != page);
    }

    /// Selectively invalidates only the tiles overlapping `dirty_pixel_rects` on `page` (plus the
    /// page's preview & thumbnail), leaving unaffected tiles intact.
    pub fn invalidate_page_pixel_rects(
        &mut self,
        page: usize,
        dpi_millis: u32,
        rotation_quadrants: u8,
        dirty_pixel_rects: &[IntRect],
    ) {
        if dirty_pixel_rects.is_empty() {
            return;
        }
        self.tiles.retain(|key, bitmap| {
            if key.page != page {
                return true;
            }
            if key.dpi_millis != dpi_millis || key.rotation_quadrants != rotation_quadrants {
                return false;
            }
            !dirty_pixel_rects
                .iter()
                .any(|dirty| int_rects_intersect(bitmap.area, *dirty))
        });
        self.previews.retain(|key, _| key.page != page);
        self.thumbnails.retain(|key, _| key.page != page);
    }

    /// Invalidates tiles changed between `earlier` and `current` using
    /// [`Document::page_change_since`], updating only affected areas on unchanged pages.
    pub fn invalidate_diff(
        &mut self,
        earlier: &Document,
        current: &Document,
        visible_pages: &[usize],
        dpi: f32,
        rotation: Rotation,
        cancel: &CancelToken,
    ) {
        let dpi_millis = TileKey::quantize_dpi(dpi);
        let rot_q = rotation.quadrants();
        let scale = dpi / 72.0;
        let mut opts = PageOptions::default();
        opts.cancel = cancel.clone();

        let earlier_count = earlier.page_count();
        let current_count = current.page_count();
        if earlier_count != current_count {
            self.clear();
            self.bump_generation();
            return;
        }

        for &page in visible_pages {
            match current.page_change_since(earlier, page, &opts) {
                Ok(PageChange::None) => {}
                Ok(PageChange::Areas(areas)) => {
                    let bounds = current
                        .page_bounds(page)
                        .unwrap_or_else(|_| Rect::new(0.0, 0.0, 612.0, 792.0));
                    let mat = rotation.page_to_pixel_matrix(bounds, scale);
                    let dirty: Vec<IntRect> = areas
                        .into_iter()
                        .map(|r| {
                            let px = mat.transform_rect(r);
                            // Expand by 1 px per `PageChange::Areas` guidance.
                            IntRect::new(
                                px.x0.floor() as i32 - 1,
                                px.y0.floor() as i32 - 1,
                                px.x1.ceil() as i32 + 1,
                                px.y1.ceil() as i32 + 1,
                            )
                        })
                        .collect();
                    self.invalidate_page_pixel_rects(page, dpi_millis, rot_q, &dirty);
                }
                Ok(PageChange::Everything) | Err(_) => {
                    self.invalidate_page(page);
                }
            }
        }
        // Drop non-visible pages conservatively so stale edits on offscreen pages never linger.
        self.tiles
            .retain(|key, _| visible_pages.contains(&key.page));
        self.previews
            .retain(|key, _| visible_pages.contains(&key.page));
        self.thumbnails
            .retain(|key, _| visible_pages.contains(&key.page));
    }

    /// Clears all cached bitmaps.
    pub fn clear(&mut self) {
        self.tiles.clear();
        self.previews.clear();
        self.thumbnails.clear();
    }

    /// Total bytes currently used by high-resolution tiles.
    #[must_use]
    pub const fn tile_bytes(&self) -> usize {
        self.tiles.total_bytes()
    }

    /// Maximum byte budget for high-resolution tiles.
    #[must_use]
    pub const fn max_tile_bytes(&self) -> usize {
        self.tiles.max_bytes()
    }

    /// Number of high-resolution tiles currently cached.
    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    /// Returns `true` when no high-resolution tiles are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    /// Total bytes currently used across tiles, previews, and thumbnails.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.tiles
            .total_bytes()
            .saturating_add(self.previews.total_bytes())
            .saturating_add(self.thumbnails.total_bytes())
    }
}

/// Computes which tile keys & pixel rectangles are needed to cover the currently visible portion
/// of `placement` inside `viewport`.
#[must_use]
pub fn visible_tile_specs(
    placement: &PagePlacement,
    viewport: &Viewport,
    tab_id: u64,
    doc_generation: u64,
    color_fingerprint: u64,
) -> Vec<(TileKey, IntRect)> {
    let view = viewport.visible_canvas_rect();
    let vis_x0 = view.x0.max(placement.canvas_rect.x0) - placement.canvas_rect.x0;
    let vis_y0 = view.y0.max(placement.canvas_rect.y0) - placement.canvas_rect.y0;
    let vis_x1 = view.x1.min(placement.canvas_rect.x1) - placement.canvas_rect.x0;
    let vis_y1 = view.y1.min(placement.canvas_rect.y1) - placement.canvas_rect.y0;
    if vis_x1 <= vis_x0 || vis_y1 <= vis_y0 {
        return Vec::new();
    }

    let page_w = placement.canvas_rect.width().ceil().max(1.0) as i32;
    let page_h = placement.canvas_rect.height().ceil().max(1.0) as i32;

    let tx0 = (vis_x0.floor() as i32 / TILE_SIZE).max(0);
    let ty0 = (vis_y0.floor() as i32 / TILE_SIZE).max(0);
    let tx1 = ((vis_x1.ceil() as i32 - 1).max(0) / TILE_SIZE).max(tx0);
    let ty1 = ((vis_y1.ceil() as i32 - 1).max(0) / TILE_SIZE).max(ty0);

    let dpi_millis = TileKey::quantize_dpi(viewport.dpi());
    let rot_q = viewport.rotation().quadrants();
    let mut specs = Vec::new();
    for ty in ty0..=ty1 {
        let y0 = ty.saturating_mul(TILE_SIZE);
        let y1 = y0.saturating_add(TILE_SIZE).min(page_h);
        if y1 <= y0 {
            continue;
        }
        for tx in tx0..=tx1 {
            let x0 = tx.saturating_mul(TILE_SIZE);
            let x1 = x0.saturating_add(TILE_SIZE).min(page_w);
            if x1 <= x0 {
                continue;
            }
            let key = TileKey {
                tab_id,
                doc_generation,
                page: placement.page,
                dpi_millis,
                rotation_quadrants: rot_q,
                color_fingerprint,
                tile_x: tx,
                tile_y: ty,
            };
            specs.push((key, IntRect::new(x0, y0, x1, y1)));
        }
    }
    specs
}

/// Builds a page's [`DisplayList`], applying optional custom PDF [`LayerState`] overrides.
///
/// # Errors
///
/// Returns [`ViewerError`] if reading or interpreting the page fails or is cancelled.
pub fn build_page_display_list(
    document: &Document,
    page_index: usize,
    layers: Option<&LayerState>,
    cancel: &CancelToken,
) -> Result<(Arc<DisplayList>, Rect), ViewerError> {
    cancel.check()?;
    let mut page_opts = PageOptions::default();
    page_opts.usage = Usage::View;
    page_opts.parts = PageParts::All;
    page_opts.cancel = cancel.clone();

    if let (Some(pdf), Some(layer_state)) = (document.as_pdf(), layers) {
        let layered_pdf = pdf.with_layers(layer_state.clone());
        let list = layered_pdf
            .display_list(page_index, &page_opts)
            .map_err(|err| ViewerError::from(rupdf::Error::from(err)))?;
        let bounds = list.bounds();
        return Ok((list, bounds));
    }

    let page = document.page(page_index)?;
    let bounds = page.bounds();
    let list = page.display_list_with(&page_opts)?;
    Ok((list, bounds))
}

/// Renders a single pixel rectangle `area` from a pre-built [`DisplayList`] into a post-processed
/// RGBA8 [`TileBitmap`].
///
/// # Errors
///
/// Returns [`ViewerError`] if rasterization fails or `cancel` is triggered.
#[allow(clippy::too_many_arguments)]
pub fn render_display_list_area(
    document: &Document,
    list: &DisplayList,
    page_bounds: Rect,
    dpi: f32,
    rotation: Rotation,
    area: IntRect,
    color: &DisplayColorSettings,
    photo_regions: &[Rect],
    cancel: &CancelToken,
) -> Result<TileBitmap, ViewerError> {
    cancel.check()?;
    let scale = dpi / 72.0;
    let transform = rotation.page_to_pixel_matrix(page_bounds, scale);
    let mut opts = RenderOptions::default();
    opts.transform = transform;
    opts.area = Some(area);
    opts.space = color.target_color_space();
    opts.proof_space = color.proof_space();
    opts.separations = color.separations.clone();
    opts.overprint = color.overprint_mode();
    opts.depth = Depth::Eight;
    opts.alpha = AlphaChannel::None;
    opts.background = Background::Paper;
    opts.anti_aliasing = color.anti_aliasing;
    opts.text_anti_aliasing = color.anti_aliasing;
    opts.splitting = Splitting::Whole;
    opts.resolution = (dpi, dpi);
    opts.limits = document.limits();
    opts.cancel = cancel.clone();
    opts.diagnostics = document.diagnostics().clone();

    let pixmap = Renderer::new(opts)
        .render(list)
        .map_err(|err| ViewerError::Document(err.into()))?;
    let rgba = postprocess_pixmap_to_rgba8(&pixmap, color, photo_regions, transform);
    Ok(TileBitmap::new(
        pixmap.area(),
        pixmap.width(),
        pixmap.height(),
        rgba,
    ))
}

/// Renders all missing visible high-resolution tiles for `viewport` in parallel using `rayon`,
/// populating `cache`.
///
/// # Errors
///
/// Returns [`ViewerError`] if building a display list or rendering fails (or is cancelled).
pub fn render_visible_tiles_sync(
    document: &Document,
    viewport: &Viewport,
    color: &DisplayColorSettings,
    layers: Option<&LayerState>,
    cache: &mut TileCache,
    cancel: &CancelToken,
) -> Result<usize, ViewerError> {
    let tab_id = cache.tab_id();
    let doc_gen = cache.generation();
    let fp = color.cache_fingerprint();
    let dpi = viewport.dpi();
    let rotation = viewport.rotation();
    let mut rendered = 0_usize;

    let placements = viewport.visible_placements();
    for placement in placements {
        cancel.check()?;
        let missing: Vec<(TileKey, IntRect)> =
            visible_tile_specs(&placement, viewport, tab_id, doc_gen, fp)
                .into_iter()
                .filter(|(key, _)| cache.peek_tile(*key).is_none())
                .collect();
        if missing.is_empty() {
            continue;
        }
        let (list, bounds) = build_page_display_list(document, placement.page, layers, cancel)?;
        let photos = if color.filter_mode == crate::cli::ColorFilterMode::DarkPhotoPreserving {
            detect_photo_regions(&list)
        } else {
            Vec::new()
        };

        let results: Vec<Result<(TileKey, TileBitmap), ViewerError>> = missing
            .into_par_iter()
            .map(|(key, area)| {
                let bmp = render_display_list_area(
                    document, &list, bounds, dpi, rotation, area, color, &photos, cancel,
                )?;
                Ok((key, bmp))
            })
            .collect();

        for item in results {
            let (key, bmp) = item?;
            cache.insert_tile(key, bmp);
            rendered += 1;
        }
    }
    Ok(rendered)
}

/// Renders a single full-page [`RgbaFrame`] at `(width, height)` fitted for page transitions.
///
/// # Errors
///
/// Returns [`ViewerError`] if rendering fails or is cancelled.
#[allow(clippy::too_many_arguments)]
pub fn render_page_transition_frame(
    document: &Document,
    page_index: usize,
    canvas_width: u32,
    canvas_height: u32,
    rotation: Rotation,
    color: &DisplayColorSettings,
    layers: Option<&LayerState>,
    cancel: &CancelToken,
) -> Result<RgbaFrame, ViewerError> {
    let width = canvas_width.max(1);
    let height = canvas_height.max(1);
    let (list, bounds) = build_page_display_list(document, page_index, layers, cancel)?;
    let (rw, rh) = rotation.rotated_size(bounds.width().max(1.0), bounds.height().max(1.0));
    let scale = (width as f32 / rw)
        .min(height as f32 / rh)
        .clamp(0.05, 16.0);
    let dpi = scale * 72.0;
    let page_w = (rw * scale).ceil().max(1.0) as i32;
    let page_h = (rh * scale).ceil().max(1.0) as i32;
    let photos = if color.filter_mode == crate::cli::ColorFilterMode::DarkPhotoPreserving {
        detect_photo_regions(&list)
    } else {
        Vec::new()
    };
    let bmp = render_display_list_area(
        document,
        &list,
        bounds,
        dpi,
        rotation,
        IntRect::new(0, 0, page_w, page_h),
        color,
        &photos,
        cancel,
    )?;

    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for _ in 0..(width as usize * height as usize) {
        pixels.extend_from_slice(&[28, 30, 36, 255]);
    }
    let ox = width.saturating_sub(bmp.width) / 2;
    let oy = height.saturating_sub(bmp.height) / 2;
    for y in 0..bmp.height {
        let dy = oy + y;
        if dy >= height {
            break;
        }
        let copy_w = bmp.width.min(width.saturating_sub(ox)) as usize;
        let src_start = (y as usize) * (bmp.width as usize) * 4;
        let dst_start = ((dy as usize) * (width as usize) + (ox as usize)) * 4;
        pixels[dst_start..dst_start + copy_w * 4]
            .copy_from_slice(&bmp.pixels[src_start..src_start + copy_w * 4]);
    }
    let frame = RgbaFrame::new(width, height, pixels)
        .unwrap_or_else(|| RgbaFrame::solid(width, height, [28, 30, 36, 255]));
    Ok(frame)
}

/// Renders a sidebar thumbnail for `page_index` fitting within [`THUMBNAIL_MAX_SIDE_PX`].
///
/// # Errors
///
/// Returns [`ViewerError`] if rendering fails or is cancelled.
pub fn render_thumbnail(
    document: &Document,
    page_index: usize,
    color: &DisplayColorSettings,
    layers: Option<&LayerState>,
    cancel: &CancelToken,
) -> Result<TileBitmap, ViewerError> {
    let (list, bounds) = build_page_display_list(document, page_index, layers, cancel)?;
    let max_dim = bounds.width().max(bounds.height()).max(1.0);
    let scale = (THUMBNAIL_MAX_SIDE_PX / max_dim).clamp(0.02, 2.0);
    let dpi = scale * 72.0;
    let w = (bounds.width() * scale).ceil().max(1.0) as i32;
    let h = (bounds.height() * scale).ceil().max(1.0) as i32;
    let photos = if color.filter_mode == crate::cli::ColorFilterMode::DarkPhotoPreserving {
        detect_photo_regions(&list)
    } else {
        Vec::new()
    };
    render_display_list_area(
        document,
        &list,
        bounds,
        dpi,
        Rotation::Deg0,
        IntRect::new(0, 0, w, h),
        color,
        &photos,
        cancel,
    )
}

/// Renders a low-resolution progressive preview bitmap for `page_index` at [`LOW_RES_PREVIEW_DPI`].
///
/// # Errors
///
/// Returns [`ViewerError`] if rendering fails or is cancelled.
pub fn render_preview(
    document: &Document,
    page_index: usize,
    rotation: Rotation,
    color: &DisplayColorSettings,
    layers: Option<&LayerState>,
    cancel: &CancelToken,
) -> Result<TileBitmap, ViewerError> {
    let (list, bounds) = build_page_display_list(document, page_index, layers, cancel)?;
    let scale = LOW_RES_PREVIEW_DPI / 72.0;
    let (rw, rh) = rotation.rotated_size(bounds.width().max(1.0), bounds.height().max(1.0));
    let w = (rw * scale).ceil().max(1.0) as i32;
    let h = (rh * scale).ceil().max(1.0) as i32;
    let photos = if color.filter_mode == crate::cli::ColorFilterMode::DarkPhotoPreserving {
        detect_photo_regions(&list)
    } else {
        Vec::new()
    };
    render_display_list_area(
        document,
        &list,
        bounds,
        LOW_RES_PREVIEW_DPI,
        rotation,
        IntRect::new(0, 0, w, h),
        color,
        &photos,
        cancel,
    )
}

/// Completed render artifact produced asynchronously by [`AsyncTileWorker`].
#[derive(Debug, Clone)]
pub enum RenderOutput {
    /// A finished high-resolution tile.
    Tile {
        /// Cache key for insertion.
        key: TileKey,
        /// Rendered RGBA8 bitmap.
        bitmap: TileBitmap,
    },
    /// A finished low-resolution preview.
    Preview {
        /// Preview cache key.
        key: PreviewKey,
        /// Rendered RGBA8 bitmap.
        bitmap: TileBitmap,
    },
    /// A finished sidebar thumbnail.
    Thumbnail {
        /// Thumbnail cache key.
        key: ThumbnailKey,
        /// Rendered RGBA8 bitmap.
        bitmap: TileBitmap,
    },
    /// A page requires missing progressive HTTP byte ranges before it can render.
    MissingData {
        /// Owning tab identifier.
        tab_id: u64,
        /// Page that hit missing data.
        page: usize,
        /// Byte range needed from the progressive loader.
        range: Range<u64>,
    },
}

struct RenderBatchJob {
    tab_id: u64,
    document: Document,
    color: DisplayColorSettings,
    layers: Option<LayerState>,
    dpi: f32,
    rotation: Rotation,
    tiles: Vec<(TileKey, IntRect)>,
    previews: Vec<PreviewKey>,
    thumbnails: Vec<ThumbnailKey>,
    cancel: CancelToken,
}

enum WorkerMessage {
    RenderBatch(Box<RenderBatchJob>),
    Shutdown,
}

/// Background multi-threaded tile, preview, and thumbnail renderer with instant cancellation on
/// rapid scroll or zoom.
pub struct AsyncTileWorker {
    tx: Mutex<mpsc::Sender<WorkerMessage>>,
    rx: Mutex<mpsc::Receiver<RenderOutput>>,
    active_cancel: Mutex<CancelToken>,
    handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl fmt::Debug for AsyncTileWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncTileWorker").finish_non_exhaustive()
    }
}

impl AsyncTileWorker {
    /// Spawns a background dispatcher thread that runs tile batches on the global `rayon` pool.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Io`] if the OS refuses thread creation.
    pub fn spawn(on_ready: Option<Arc<dyn Fn() + Send + Sync>>) -> Result<Self, ViewerError> {
        let (job_tx, job_rx) = mpsc::channel::<WorkerMessage>();
        let (out_tx, out_rx) = mpsc::channel::<RenderOutput>();
        let handle = thread::Builder::new()
            .name("rupdf-viewer-tiles".to_owned())
            .spawn(move || {
                while let Ok(msg) = job_rx.recv() {
                    match msg {
                        WorkerMessage::Shutdown => break,
                        WorkerMessage::RenderBatch(job) => {
                            execute_worker_batch(
                                job.tab_id,
                                &job.document,
                                &job.color,
                                job.layers.as_ref(),
                                job.dpi,
                                job.rotation,
                                &job.tiles,
                                &job.previews,
                                &job.thumbnails,
                                &job.cancel,
                                &out_tx,
                            );
                            if let Some(notify) = &on_ready {
                                notify();
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            tx: Mutex::new(job_tx),
            rx: Mutex::new(out_rx),
            active_cancel: Mutex::new(CancelToken::new()),
            handle: Mutex::new(Some(handle)),
        })
    }

    /// Cancels any currently running render batch immediately (e.g. when the user scrolls or zooms).
    pub fn cancel_inflight(&self) {
        if let Ok(mut guard) = self.active_cancel.lock() {
            guard.cancel();
            *guard = CancelToken::new();
        }
    }

    /// Cancels any stale batch and submits a new set of tiles, previews, and thumbnails to render.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &self,
        tab_id: u64,
        document: Document,
        color: DisplayColorSettings,
        layers: Option<LayerState>,
        dpi: f32,
        rotation: Rotation,
        tiles: Vec<(TileKey, IntRect)>,
        previews: Vec<PreviewKey>,
        thumbnails: Vec<ThumbnailKey>,
    ) {
        if tiles.is_empty() && previews.is_empty() && thumbnails.is_empty() {
            return;
        }
        let cancel = {
            let Ok(mut guard) = self.active_cancel.lock() else {
                return;
            };
            guard.cancel();
            let fresh = CancelToken::new();
            *guard = fresh.clone();
            fresh
        };
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(WorkerMessage::RenderBatch(Box::new(RenderBatchJob {
                tab_id,
                document,
                color,
                layers,
                dpi,
                rotation,
                tiles,
                previews,
                thumbnails,
                cancel,
            })));
        }
    }

    /// Non-blockingly drains every finished [`RenderOutput`] ready since the last poll.
    #[must_use]
    pub fn drain_completed(&self) -> Vec<RenderOutput> {
        let mut results = Vec::new();
        if let Ok(rx) = self.rx.lock() {
            while let Ok(item) = rx.try_recv() {
                results.push(item);
            }
        }
        results
    }
}

impl Drop for AsyncTileWorker {
    fn drop(&mut self) {
        self.cancel_inflight();
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(WorkerMessage::Shutdown);
        }
        if let Ok(mut guard) = self.handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_worker_batch(
    tab_id: u64,
    document: &Document,
    color: &DisplayColorSettings,
    layers: Option<&LayerState>,
    dpi: f32,
    rotation: Rotation,
    tiles: &[(TileKey, IntRect)],
    previews: &[PreviewKey],
    thumbnails: &[ThumbnailKey],
    cancel: &CancelToken,
    out_tx: &mpsc::Sender<RenderOutput>,
) {
    // 1. Progressive previews first so fast scrolling always displays readable pages quickly.
    for &key in previews {
        if cancel.is_cancelled() {
            return;
        }
        match render_preview(document, key.page, rotation, color, layers, cancel) {
            Ok(bitmap) => {
                let _ = out_tx.send(RenderOutput::Preview { key, bitmap });
            }
            Err(ViewerError::MissingData(range)) => {
                let _ = out_tx.send(RenderOutput::MissingData {
                    tab_id: key.tab_id,
                    page: key.page,
                    range,
                });
            }
            Err(_) => {}
        }
    }

    // 2. Group high-resolution tiles by page so each page's DisplayList is interpreted once.
    let mut by_page: HashMap<usize, Vec<(TileKey, IntRect)>> = HashMap::new();
    for &(key, area) in tiles {
        by_page.entry(key.page).or_default().push((key, area));
    }

    for (page, page_tiles) in by_page {
        if cancel.is_cancelled() {
            return;
        }
        let page_tab_id = page_tiles.first().map_or(tab_id, |(k, _)| k.tab_id);
        let (list, bounds) = match build_page_display_list(document, page, layers, cancel) {
            Ok(pair) => pair,
            Err(ViewerError::MissingData(range)) => {
                let _ = out_tx.send(RenderOutput::MissingData {
                    tab_id: page_tab_id,
                    page,
                    range,
                });
                continue;
            }
            Err(_) => continue,
        };
        let photos = if color.filter_mode == crate::cli::ColorFilterMode::DarkPhotoPreserving {
            detect_photo_regions(&list)
        } else {
            Vec::new()
        };

        page_tiles.into_par_iter().for_each(|(key, area)| {
            if cancel.is_cancelled() {
                return;
            }
            if let Ok(bitmap) = render_display_list_area(
                document, &list, bounds, dpi, rotation, area, color, &photos, cancel,
            ) {
                let _ = out_tx.send(RenderOutput::Tile { key, bitmap });
            }
        });
    }

    // 3. Sidebar thumbnails in parallel.
    thumbnails.par_iter().for_each(|&key| {
        if cancel.is_cancelled() {
            return;
        }
        if let Ok(bitmap) = render_thumbnail(document, key.page, color, layers, cancel) {
            let _ = out_tx.send(RenderOutput::Thumbnail { key, bitmap });
        }
    });
}

const fn int_rects_intersect(a: IntRect, b: IntRect) -> bool {
    a.x0 < b.x1 && a.x1 > b.x0 && a.y0 < b.y1 && a.y1 > b.y0
}

#[cfg(test)]
mod tests {
    use rupdf::OpenOptions;
    use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, Object};

    use super::*;

    fn sample_pdf_document() -> Document {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(300),
                Object::Int(400),
            ],
        );
        edit.insert_page(0, page).expect("insert page");
        let file = edit.commit();
        Document::from_pdf_file(file, &OpenOptions::default())
    }

    #[test]
    fn tile_cache_enforces_lru_memory_bound() {
        // Each 16x16 RGBA tile = 1024 bytes; budget holds at most 2 tiles (2048 bytes).
        let mut cache = TileCache::new(2048, 1024, 1024).with_tab_id(1);
        let mk_key = |tx: i32| TileKey {
            tab_id: 1,
            doc_generation: 1,
            page: 0,
            dpi_millis: 72_000,
            rotation_quadrants: 0,
            color_fingerprint: 0,
            tile_x: tx,
            tile_y: 0,
        };
        let mk_bmp = || TileBitmap::new(IntRect::new(0, 0, 16, 16), 16, 16, vec![255; 1024]);

        cache.insert_tile(mk_key(0), mk_bmp());
        cache.insert_tile(mk_key(1), mk_bmp());
        // Foreign tab tile must be rejected by a tab-bound cache.
        let mut foreign = mk_key(9);
        foreign.tab_id = 2;
        cache.insert_tile(foreign, mk_bmp());
        assert!(cache.peek_tile(foreign).is_none());

        // Touch tile 0 so tile 1 becomes least recently used.
        assert!(cache.get_tile(mk_key(0)).is_some());
        cache.insert_tile(mk_key(2), mk_bmp());

        assert!(cache.tile_bytes() <= 2048);
        assert!(cache.peek_tile(mk_key(0)).is_some());
        assert!(cache.peek_tile(mk_key(1)).is_none());
        assert!(cache.peek_tile(mk_key(2)).is_some());
    }

    #[test]
    fn sync_tile_and_thumbnail_rendering_works_and_respects_cancel() {
        let doc = sample_pdf_document();
        let vp = Viewport::new(vec![(300.0, 400.0)], 400.0, 500.0, 72.0);
        let color = DisplayColorSettings::default();
        let mut cache = TileCache::default();
        let cancel = CancelToken::new();

        let count = render_visible_tiles_sync(&doc, &vp, &color, None, &mut cache, &cancel)
            .expect("render tiles");
        assert!(count >= 1);
        assert!(!cache.is_empty());

        let thumb = render_thumbnail(&doc, 0, &color, None, &cancel).expect("thumb");
        assert!(thumb.width > 0 && thumb.height > 0);
        assert!(thumb.width <= 160 && thumb.height <= 160);

        let cancelled = CancelToken::new();
        cancelled.cancel();
        let err = render_thumbnail(&doc, 0, &color, None, &cancelled);
        assert!(err.is_err());
    }
}
