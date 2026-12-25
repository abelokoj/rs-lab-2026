//! Clips, and painting through them.

use std::sync::Arc;

use rupdf_core::IntRect;

use crate::Depth;
use crate::coverage::{Cover, Coverage};
use crate::inks::Solid;
use crate::layer::{Colors, Layer, Mixing, RowBuffer, RowSource, Run};

/// The pixels that may be painted.
#[derive(Debug, Clone)]
pub(crate) struct Clip {
    pub(crate) area: IntRect,
    /// Product of all clips that are not whole pixels.
    shape: Option<Arc<Coverage>>,
    /// Product of all soft masks.
    opacity: Option<Arc<Coverage>>,
}

impl Clip {
    pub(crate) const fn new(area: IntRect) -> Self {
        Self {
            area,
            shape: None,
            opacity: None,
        }
    }

    pub(crate) fn intersect_area(&mut self, area: IntRect) {
        self.area = self.area.intersect(area);
    }

    pub(crate) fn intersect_shape(&mut self, coverage: Coverage) {
        self.intersect_area(coverage.area());
        self.shape = Some(product(self.shape.as_deref(), coverage));
    }

    pub(crate) fn intersect_opacity(&mut self, coverage: Coverage) {
        self.intersect_area(coverage.area());
        self.opacity = Some(product(self.opacity.as_deref(), coverage));
    }
}

fn product(old: Option<&Coverage>, new: Coverage) -> Arc<Coverage> {
    Arc::new(match old {
        Some(old) => old.intersect(&new),
        None => new,
    })
}

/// Coverage moved by whole pixels.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placed<'a> {
    pub(crate) coverage: &'a Coverage,
    pub(crate) dx: i32,
    pub(crate) dy: i32,
}

impl<'a> Placed<'a> {
    pub(crate) const fn new(coverage: &'a Coverage) -> Self {
        Self {
            coverage,
            dx: 0,
            dy: 0,
        }
    }

    fn area(&self) -> IntRect {
        self.coverage.area().translate(self.dx, self.dy)
    }

    fn spans_within(
        &self,
        y: i32,
        (x0, x1): (i32, i32),
        mut each: impl FnMut(i32, i32, Cover<'_>),
    ) {
        let range = (x0 - self.dx, x1 - self.dx);
        self.coverage
            .spans_within(y - self.dy, range, |from, to, cover| {
                each(from + self.dx, to + self.dx, cover);
            });
    }
}

/// Where colors come from.
pub(crate) enum Source<'a> {
    Solid(&'a Solid),
    Rows(&'a mut dyn RowSource),
}

/// Paints on a layer, through a clip and a mask of the object itself.
#[derive(Debug)]
pub(crate) struct Brush {
    buffer: RowBuffer,
    shape: Vec<u8>,
    opacity: Vec<u8>,
}

impl Brush {
    pub(crate) fn new() -> Self {
        Self {
            buffer: RowBuffer::new(Depth::Eight),
            shape: Vec::new(),
            opacity: Vec::new(),
        }
    }

    /// Paints the pixels of `area` that `clip` and `object` let through.
    pub(crate) fn paint(
        &mut self,
        layer: &mut Layer,
        clip: &Clip,
        object: Option<Placed<'_>>,
        area: IntRect,
        source: &mut Source<'_>,
        mixing: Mixing,
    ) {
        if self.buffer.samples.depth() != layer.depth() {
            self.buffer = RowBuffer::new(layer.depth());
        }
        let mut area = area.intersect(clip.area).intersect(layer.area());
        if let Some(object) = &object {
            area = area.intersect(object.area());
        }
        let shape = clip.shape.as_deref().map(Placed::new);
        let opacity = clip.opacity.as_deref().map(Placed::new);
        let range = (area.x0, area.x1);
        let is_split = layer.tracks_shape() && opacity.is_some();
        for y in area.y0..area.y1 {
            let mut run = |x0: i32, x1: i32, shape: Cover<'_>, opacity: Cover<'_>| {
                let run = Run {
                    y,
                    x0,
                    x1,
                    shape,
                    opacity,
                };
                paint_run(layer, &mut self.buffer, &run, source, mixing);
            };
            let masks = [object, shape, opacity];
            let mut present = masks.iter().flatten();
            match (present.next(), present.next()) {
                (None, _) => run(area.x0, area.x1, Cover::FULL, Cover::FULL),
                (Some(only), None) if !is_split => {
                    only.spans_within(y, range, |x0, x1, cover| {
                        run(x0, x1, cover, Cover::FULL);
                    });
                }
                _ => {
                    let width = area.width() as usize;
                    self.shape.clear();
                    self.shape.resize(width, 255);
                    self.opacity.clear();
                    self.opacity.resize(width, 255);
                    for mask in [object, shape].iter().flatten() {
                        multiply(mask, y, area.x0, &mut self.shape);
                    }
                    if let Some(mask) = &opacity {
                        let target = if is_split {
                            &mut self.opacity
                        } else {
                            &mut self.shape
                        };
                        multiply(mask, y, area.x0, target);
                    }
                    let mut x = area.x0;
                    for part in self.shape.chunk_by(|a, b| (*a == 0) == (*b == 0)) {
                        let start = x.abs_diff(area.x0) as usize;
                        let end = x + part.len() as i32;
                        if part[0] != 0 {
                            let opacity = &self.opacity[start..start + part.len()];
                            run(x, end, Cover::Values(part), Cover::Values(opacity));
                        }
                        x = end;
                    }
                }
            }
        }
    }
}

fn multiply(mask: &Placed<'_>, y: i32, x0: i32, out: &mut [u8]) {
    mask.coverage.multiply_row(y - mask.dy, x0 - mask.dx, out);
}

fn paint_run(
    layer: &mut Layer,
    buffer: &mut RowBuffer,
    run: &Run<'_>,
    source: &mut Source<'_>,
    mixing: Mixing,
) {
    match source {
        Source::Solid(solid) => layer.composite(run, Colors::Solid(solid), mixing),
        Source::Rows(rows) => {
            let pixels = run.x1.abs_diff(run.x0) as usize;
            buffer.samples.reset(pixels * (layer.inks.colorants() + 1));
            buffer.shape.clear();
            rows.fill(run.y, run.x0, run.x1, buffer);
            if layer.tracks_shape() && buffer.shape.is_empty() {
                buffer.shape_from_alpha(layer.inks.colorants());
            }
            layer.composite(run, Colors::Pixels(buffer), mixing);
        }
    }
}

#[cfg(test)]
mod tests {
    use rupdf_color::{ColorSpace, ComponentMask, Separations};
    use rupdf_display::BlendMode;

    use super::*;
    use crate::coverage::CoverageBuilder;
    use crate::inks::Inks;
    use crate::{AlphaChannel, Pixmap};

    fn mask(x0: i32, values: &[u8]) -> Coverage {
        let mut builder = CoverageBuilder::new(0);
        builder.dense(x0, values);
        builder.end_row();
        builder.finish()
    }

    fn paint(clip: &Clip, object: Option<Placed<'_>>) -> Vec<u8> {
        let inks = Inks::new(&ColorSpace::device_gray(), Separations::new()).expect("gray");
        let format = inks.format(AlphaChannel::None, Depth::Eight);
        let area = IntRect::new(0, 0, 6, 1);
        let pixmap = Pixmap::new(area, format, 1 << 10).expect("small");
        let mut layer = Layer::page(pixmap, Arc::new(inks));
        let white = Solid::new(vec![1.0], 1.0, ComponentMask::first(1), Depth::Eight);
        let mixing = Mixing {
            mode: BlendMode::Normal,
            written: ComponentMask::first(1),
        };
        let mut source = Source::Solid(&white);
        Brush::new().paint(&mut layer, clip, object, area, &mut source, mixing);
        layer.pixmap.row_8(0).expect("one row").to_vec()
    }

    #[test]
    fn clips_multiply() {
        let mut clip = Clip::new(IntRect::new(1, 0, 6, 1));
        assert_eq!(paint(&clip, None), [0, 255, 255, 255, 255, 255]);
        clip.intersect_shape(mask(0, &[255, 128, 255, 255, 0, 0]));
        assert_eq!(paint(&clip, None), [0, 128, 255, 255, 0, 0]);
        clip.intersect_opacity(mask(0, &[255, 255, 128, 0, 255, 255]));
        assert_eq!(paint(&clip, None), [0, 128, 128, 0, 0, 0]);
    }

    #[test]
    fn objects_can_be_moved() {
        let clip = Clip::new(IntRect::new(0, 0, 6, 1));
        let object = mask(-1, &[7, 8, 9]);
        let placed = Placed {
            coverage: &object,
            dx: 4,
            dy: 0,
        };
        assert_eq!(paint(&clip, Some(placed)), [0, 0, 0, 7, 8, 9]);
    }
}
