//! Draws display lists into pixmaps: whole, in bands, or in tiles on several threads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rupdf_color::ColorParams;
use rupdf_core::{IntRect, Rect};
use rupdf_display::{Device, DisplayList};

use crate::device::{RasterDevice, Shared};
use crate::geom::pixel_bounds;
use crate::inks::Inks;
use crate::layer::Layer;
use crate::options::{Progress, RenderOptions, Splitting};
use crate::{PixelFormat, Pixmap, PixmapError, RenderError};

/// Tiles of this size are large enough that few objects touch many of them.
const TILE_SIDE: u32 = 512;
/// Smaller tiles would cost more to manage than to draw.
const MIN_TILE_SIDE: u32 = 16;

/// Draws pages with fixed options.
///
/// Glyphs, images, and patterns are kept for later pages, so use one renderer for all pages of a
/// document that are drawn at the same size, and a new one for another document. Threads can share
/// it.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
///
/// use rupdf_core::{Matrix, Path, Rect};
/// use rupdf_display::{DisplayList, Event, FillRule, Paint};
/// use rupdf_render::{RenderOptions, Renderer};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// let mut page = DisplayList::builder(Rect::new(0.0, 0.0, 72.0, 36.0));
/// let mut path = Path::new();
/// path.rect(Rect::new(0.0, 0.0, 36.0, 36.0));
/// page.push(Event::FillPath {
///     path: Arc::new(path),
///     rule: FillRule::NonZero,
///     transform: Matrix::IDENTITY,
///     paint: Paint::rgb(1.0, 0.0, 0.0),
/// });
/// let renderer = Renderer::new(RenderOptions::for_resolution(144.0));
/// let pixmap = renderer.render(&page.finish())?;
/// assert_eq!((pixmap.width(), pixmap.height()), (144, 72));
/// assert_eq!(pixmap.pixel(71, 0), Some(vec![1.0, 0.0, 0.0]));
/// assert_eq!(pixmap.pixel(72, 0), Some(vec![1.0, 1.0, 1.0]));
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Renderer {
    shared: Arc<Shared>,
}

/// Counts finished tiles.
struct Counter {
    done: AtomicUsize,
    total: usize,
}

impl Renderer {
    /// Creates a renderer.
    #[must_use]
    pub fn new(options: RenderOptions) -> Self {
        Self {
            shared: Arc::new(Shared::new(options)),
        }
    }

    /// Returns the options.
    #[must_use]
    pub fn options(&self) -> &RenderOptions {
        &self.shared.options
    }

    /// Returns the pixels that [`Renderer::render`] draws for a page.
    #[must_use]
    pub fn area(&self, page: &DisplayList) -> IntRect {
        let options = self.options();
        options
            .area
            .unwrap_or_else(|| pixel_bounds(page.bounds(), options.transform, IntRect::INFINITE))
    }

    /// Draws a page.
    ///
    /// # Errors
    ///
    /// Fails before drawing anything if the result would not fit `limits.max_bitmap`. Also fails
    /// if the color settings do not go together, if the work is cancelled, or if the page needs
    /// more memory than the limits allow. Content that cannot be read is left out and reported to
    /// `diagnostics` instead.
    pub fn render(&self, page: &DisplayList) -> Result<Pixmap, RenderError> {
        let area = self.area(page);
        self.draw(
            page,
            area,
            &self.counter(tile_count(area, self.tile_side())),
        )
    }

    /// Draws a page in bands of `height` rows from top to bottom, and passes each to `receive`.
    ///
    /// Only one band is in memory at a time, so pages of any height can be drawn. The rows are the
    /// same as those of [`Renderer::render`].
    ///
    /// # Errors
    ///
    /// Fails like [`Renderer::render`], or with the first error of `receive`.
    pub fn render_bands(
        &self,
        page: &DisplayList,
        height: u32,
        mut receive: impl FnMut(Pixmap) -> Result<(), RenderError>,
    ) -> Result<(), RenderError> {
        let area = self.area(page);
        if area.is_empty() {
            return Err(PixmapError::InvalidArea.into());
        }
        let height = height.clamp(1, area.height());
        let side = self.tile_side();
        let band = |y0: i32| IntRect {
            y0,
            y1: y0.saturating_add_unsigned(height).min(area.y1),
            ..area
        };
        let (full, rest) = (area.height() / height, area.height() % height);
        let mut total = tile_count(band(area.y0), side).saturating_mul(full as usize);
        if rest > 0 {
            let last = IntRect {
                y0: area.y1.saturating_sub_unsigned(rest),
                ..area
            };
            total = total.saturating_add(tile_count(last, side));
        }
        let counter = self.counter(total);
        let mut y = area.y0;
        while y < area.y1 {
            let part = band(y);
            receive(self.draw(page, part, &counter)?)?;
            y = part.y1;
        }
        Ok(())
    }

    fn counter(&self, total: usize) -> Counter {
        Counter {
            done: AtomicUsize::new(0),
            total,
        }
    }

    fn tile_side(&self) -> Option<u32> {
        match self.options().splitting {
            Splitting::Whole => None,
            Splitting::Tiles(side) => Some(side.max(MIN_TILE_SIDE)),
            Splitting::Automatic => Some(TILE_SIDE),
        }
    }

    /// Draws part of a page, in tiles if it is large.
    fn draw(
        &self,
        page: &DisplayList,
        area: IntRect,
        counter: &Counter,
    ) -> Result<Pixmap, RenderError> {
        let options = self.options();
        options.cancel.check()?;
        let inks = Inks::new(&options.drawing_space(), options.separations.clone())?;
        let inks = Arc::new(inks);
        let side = self.tile_side();
        if tile_count(area, side) <= 1 {
            let mut pixmap = self.draw_tile(page, area, &inks)?;
            pixmap.set_resolution(options.resolution);
            self.advance(counter);
            return Ok(pixmap);
        }
        // This is where pages that are too large fail, before any work is done.
        let format = self.output_format(&inks);
        let mut out = Pixmap::new(area, format, options.limits.max_bitmap)?;
        out.set_resolution(options.resolution);
        let out = Mutex::new(out);
        let tiles = tiles(area, side.unwrap_or(TILE_SIDE));
        tiles.par_iter().try_for_each(|tile| {
            let part = self.draw_tile(page, *tile, &inks)?;
            out.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .copy_from(&part)?;
            self.advance(counter);
            Ok::<(), RenderError>(())
        })?;
        Ok(out.into_inner().unwrap_or_else(PoisonError::into_inner))
    }

    fn advance(&self, counter: &Counter) {
        let done = counter.done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(listener) = &self.options().progress {
            listener.report(Progress {
                done,
                total: counter.total,
            });
        }
    }

    /// Whether spot colors are flattened and process colors converted after drawing.
    fn is_converted(&self, inks: &Inks) -> bool {
        self.options().proof_space.is_some() || inks.space != self.options().space
    }

    fn output_format(&self, inks: &Inks) -> PixelFormat {
        let options = self.options();
        if self.is_converted(inks) {
            PixelFormat::new(options.space.clone())
                .with_alpha(options.alpha)
                .with_depth(options.depth)
        } else {
            inks.format(options.alpha, options.depth)
        }
    }

    /// Draws some pixels on the calling thread and converts them to the output format.
    fn draw_tile(
        &self,
        page: &DisplayList,
        area: IntRect,
        inks: &Arc<Inks>,
    ) -> Result<Pixmap, RenderError> {
        let options = self.options();
        let format = inks.format(options.alpha, options.depth);
        let mut pixmap = Pixmap::new(area, format, options.limits.max_bitmap)?;
        pixmap.clear(options.background);
        let layer = Layer::page(pixmap, Arc::clone(inks));
        let mut device = RasterDevice::with_layer(Arc::clone(&self.shared), layer);
        // Thin lines and images can reach a little past the bounds of their events.
        let margin = 2.0 + options.min_line_width.max(0.0);
        let near = Rect::from(area).inset(-margin, -margin);
        device.replay(page, options.transform, Some(near))?;
        device.finish()?;
        let pixmap = device.into_pixmap();
        if self.is_converted(inks) {
            let flat = pixmap.flatten_spots(&options.separations)?;
            if *flat.color_space() == options.space {
                return Ok(flat);
            }
            return Ok(flat.convert(&options.space, ColorParams::default())?);
        }
        Ok(pixmap)
    }
}

fn tile_count(area: IntRect, side: Option<u32>) -> usize {
    side.map_or(1, |side| {
        let (columns, rows) = (area.width().div_ceil(side), area.height().div_ceil(side));
        (columns as usize).saturating_mul(rows as usize)
    })
}

/// Splits an area into squares, with smaller parts at the right and bottom.
fn tiles(area: IntRect, side: u32) -> Vec<IntRect> {
    let mut tiles = Vec::with_capacity(tile_count(area, Some(side)));
    let mut y0 = area.y0;
    while y0 < area.y1 {
        let y1 = y0.saturating_add_unsigned(side).min(area.y1);
        let mut x0 = area.x0;
        while x0 < area.x1 {
            let x1 = x0.saturating_add_unsigned(side).min(area.x1);
            tiles.push(IntRect { x0, y0, x1, y1 });
            x0 = x1;
        }
        y0 = y1;
    }
    tiles
}

#[cfg(test)]
mod tests {
    use rupdf_color::ColorSpace;
    use rupdf_core::{Matrix, Path, Point};
    use rupdf_display::{
        BlendMode, ColorFunction, Event, FillRule, Group, Mask, MaskKind, Paint, Shading,
        ShadingKind, StrokeStyle, Tile,
    };

    use super::*;
    use crate::{AlphaChannel, Background, Depth, ProgressListener};

    struct Ramp;

    impl ColorFunction for Ramp {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            output.fill(input[0]);
        }
    }

    fn blob(x: f32, y: f32, size: f32) -> Arc<Path> {
        let p = |a: f32, b: f32| Point::new(x + a * size, y + b * size);
        let mut path = Path::new();
        path.move_to(p(0.5, 0.0))
            .curve_to(p(1.3, 0.1), p(0.9, 1.2), p(0.4, 0.9))
            .line_to(p(0.0, 0.3))
            .close();
        Arc::new(path)
    }

    fn fill(path: Arc<Path>, paint: Paint) -> Event {
        Event::FillPath {
            path,
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint,
        }
    }

    /// A page of 90 by 70 with something of everything.
    fn page() -> DisplayList {
        let area = Rect::new(0.0, 0.0, 90.0, 70.0);
        let mut page = DisplayList::builder(area);
        let group = |blend_mode, isolated, knockout| {
            Event::BeginGroup(Arc::new(Group {
                area,
                transform: Matrix::IDENTITY,
                space: None,
                isolated,
                knockout,
                blend_mode,
                alpha: 0.8,
            }))
        };
        let shading = Arc::new(Shading {
            space: ColorSpace::device_gray(),
            background: None,
            bbox: None,
            matrix: Matrix::IDENTITY,
            kind: ShadingKind::Radial {
                start: Point::new(30.0, 20.0),
                start_radius: 2.0,
                end: Point::new(45.0, 35.0),
                end_radius: 40.0,
                domain: [0.0, 1.0],
                extend_start: true,
                extend_end: false,
                color: Arc::new(Ramp),
            },
        });
        let shade = |alpha| Event::FillShading {
            shading: Arc::clone(&shading),
            transform: Matrix::IDENTITY,
            alpha,
            params: ColorParams::default(),
        };
        let tile = |step, transform| {
            Event::BeginTile(Arc::new(Tile {
                area,
                cell: Rect::new(0.0, 0.0, 12.0, 12.0),
                x_step: step,
                y_step: step,
                transform,
                id: 3,
            }))
        };
        for event in [
            shade(1.0),
            tile(10.3, Matrix::rotate(20.0)),
            fill(blob(1.0, 1.0, 9.0), Paint::rgb(0.2, 0.4, 0.9)),
            Event::EndTile,
            tile(16.7, Matrix::scale(4.1, 4.3)),
            fill(
                blob(3.0, 2.0, 7.0),
                Paint::rgb(0.0, 0.7, 0.1).with_alpha(0.4),
            ),
            Event::EndTile,
            group(BlendMode::Multiply, false, true),
            fill(blob(10.0, 5.0, 50.0), Paint::rgb(0.9, 0.3, 0.1)),
            fill(
                blob(20.0, 15.0, 50.0),
                Paint::rgb(0.1, 0.3, 0.8).with_alpha(0.5),
            ),
            Event::EndGroup,
            Event::BeginMask(Arc::new(Mask {
                area: Rect::new(5.0, 5.0, 80.0, 60.0),
                transform: Matrix::IDENTITY,
                kind: MaskKind::Luminosity(None),
                transfer: None,
            })),
            shade(1.0),
            Event::EndMask,
            group(BlendMode::Luminosity, true, false),
            Event::StrokePath {
                path: blob(8.0, 8.0, 55.0),
                style: Arc::new(StrokeStyle {
                    width: 3.3,
                    dashes: Arc::new([7.0, 2.5]),
                    ..StrokeStyle::default()
                }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.1),
            },
            Event::EndGroup,
            Event::PopClip,
            Event::ClipPath {
                path: blob(30.0, 20.0, 45.0),
                rule: FillRule::EvenOdd,
                transform: Matrix::IDENTITY,
            },
            shade(0.6),
        ] {
            page.push(event);
        }
        page.finish()
    }

    fn options() -> RenderOptions {
        RenderOptions {
            splitting: Splitting::Whole,
            ..RenderOptions::for_resolution(100.0)
        }
    }

    #[test]
    fn splitting_does_not_change_a_pixel() {
        let page = page();
        for depth in [Depth::Eight, Depth::Sixteen] {
            let options = RenderOptions {
                depth,
                alpha: AlphaChannel::Premultiplied,
                background: Background::Transparent,
                ..options()
            };
            let whole = Renderer::new(options.clone()).render(&page).expect("small");
            assert_eq!((whole.width(), whole.height()), (125, 98));
            let first = whole.pixel(60, 45);
            assert!((0..98).any(|y| whole.pixel(60, y) != first), "blank page");
            for splitting in [Splitting::Tiles(16), Splitting::Tiles(37)] {
                let renderer = Renderer::new(RenderOptions {
                    splitting,
                    ..options.clone()
                });
                let tiled = renderer.render(&page).expect("small");
                assert!(tiled == whole, "{splitting:?} {depth:?}");
                let mut rows = 0;
                renderer
                    .render_bands(&page, 23, |band| {
                        rows += band.height();
                        assert!(whole.crop(band.area())? == band, "{:?}", band.area());
                        Ok(())
                    })
                    .expect("small");
                assert_eq!(rows, 98);
            }
        }
    }

    #[test]
    fn huge_pages_fail_at_once() {
        let page = DisplayList::builder(Rect::new(0.0, 0.0, 100_000.0, 100_000.0)).finish();
        for splitting in [Splitting::Whole, Splitting::Automatic] {
            let renderer = Renderer::new(RenderOptions {
                splitting,
                ..RenderOptions::for_resolution(600.0)
            });
            assert!(matches!(
                renderer.render(&page),
                Err(RenderError::Pixmap(PixmapError::LimitExceeded))
            ));
        }
        let endless = DisplayList::builder(Rect::INFINITE).finish();
        assert!(Renderer::new(options()).render(&endless).is_err());
        assert!(
            Renderer::new(options())
                .render_bands(&endless, 10, |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn work_can_be_watched_and_stopped() {
        let most = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&most);
        let options = RenderOptions {
            splitting: Splitting::Tiles(50),
            progress: Some(ProgressListener::new(move |progress| {
                assert_eq!(progress.total, 6);
                seen.fetch_max(progress.done, Ordering::Relaxed);
            })),
            ..options()
        };
        let renderer = Renderer::new(options.clone());
        renderer.render(&page()).expect("small");
        assert_eq!(most.load(Ordering::Relaxed), 6);
        options.cancel.cancel();
        assert!(matches!(
            renderer.render(&page()),
            Err(RenderError::Cancelled)
        ));
    }

    #[test]
    fn proofs_are_converted_to_the_output_space() {
        let mut page = DisplayList::builder(Rect::new(0.0, 0.0, 2.0, 1.0));
        let mut half = Path::new();
        half.rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        page.push(fill(Arc::new(half), Paint::gray(0.0)));
        let options = RenderOptions {
            proof_space: Some(ColorSpace::device_cmyk()),
            space: ColorSpace::device_gray(),
            ..RenderOptions::default()
        };
        let pixmap = Renderer::new(options)
            .render(&page.finish())
            .expect("small");
        let row = pixmap.row_8(0).expect("one row");
        assert!(row[0] < 60 && row[1] == 255, "{row:?}");
    }
}
