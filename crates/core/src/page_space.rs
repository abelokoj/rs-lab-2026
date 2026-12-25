//! Converting between PDF coordinates and page space.
//!
//! PDF puts (0, 0) wherever the page boxes say, with y pointing up. Page space puts it at the top
//! left of the visible page as shown to the reader, with y pointing down, after rotation and
//! scaling to points of 1/72 inch.

use crate::{Matrix, Rect};

/// US Letter, used when a page has no usable box.
const FALLBACK_PAGE: Rect = Rect {
    x0: 0.0,
    y0: 0.0,
    x1: 612.0,
    y1: 792.0,
};

/// Boxes with a side beyond this are damaged. It keeps every later product finite.
const MAX_COORDINATE: f32 = 1e15;

/// Units outside this range are damaged; the standard needs 1 and up.
const USER_UNITS: std::ops::RangeInclusive<f32> = 1e-6..=1e6;

/// The size and orientation of one PDF page.
///
/// # Examples
///
/// ```
/// use rupdf_core::page_space::PageGeometry;
/// use rupdf_core::{Point, Rect};
///
/// let media = Rect::new(0.0, 0.0, 612.0, 792.0);
/// let page = PageGeometry::new(media, media, 90, 1.0);
/// assert_eq!(page.size(), (792.0, 612.0));
/// // The bottom left corner of the content moves to the top left of the page.
/// assert_eq!(page.to_page().transform_point(Point::new(0.0, 0.0)), Point::new(0.0, 0.0));
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageGeometry {
    crop: Rect,
    rotation: Rotation,
    user_unit: f32,
}

/// Clockwise turn of the page when shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rotation {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl PageGeometry {
    /// Combines the page's `MediaBox`, `CropBox`, `Rotate`, and `UserUnit`.
    ///
    /// Without a crop box, pass the media box twice. Damaged values are repaired: the crop box is
    /// limited to the media box, or replaced by it if nothing is left; a page without a usable box
    /// becomes US Letter; `rotate` goes to the nearest multiple of 90; and an unusable `user_unit`
    /// becomes 1.
    #[must_use]
    pub fn new(media: Rect, crop: Rect, rotate: i32, user_unit: f32) -> Self {
        let crop = match (usable(media), usable(crop)) {
            (Some(media), Some(crop)) => usable(media.intersect(crop)).unwrap_or(media),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => FALLBACK_PAGE,
        };
        let rotation = match rotate.rem_euclid(360) {
            45..=134 => Rotation::Quarter,
            135..=224 => Rotation::Half,
            225..=314 => Rotation::ThreeQuarters,
            _ => Rotation::None,
        };
        let user_unit = if USER_UNITS.contains(&user_unit) {
            user_unit
        } else {
            1.0
        };
        Self {
            crop,
            rotation,
            user_unit,
        }
    }

    /// Returns the matrix from PDF coordinates to page space.
    #[must_use]
    pub fn to_page(&self) -> Matrix {
        let u = self.user_unit;
        let Rect { x0, y0, x1, y1 } = self.crop;
        match self.rotation {
            Rotation::None => Matrix::new(u, 0.0, 0.0, -u, -x0 * u, y1 * u),
            Rotation::Quarter => Matrix::new(0.0, u, u, 0.0, -y0 * u, -x0 * u),
            Rotation::Half => Matrix::new(-u, 0.0, 0.0, u, x1 * u, -y0 * u),
            Rotation::ThreeQuarters => Matrix::new(0.0, -u, -u, 0.0, y1 * u, x1 * u),
        }
    }

    /// Returns the matrix from page space to PDF coordinates.
    #[must_use]
    pub fn to_pdf(&self) -> Matrix {
        let u = 1.0 / self.user_unit;
        let Rect { x0, y0, x1, y1 } = self.crop;
        match self.rotation {
            Rotation::None => Matrix::new(u, 0.0, 0.0, -u, x0, y1),
            Rotation::Quarter => Matrix::new(0.0, u, u, 0.0, x0, y0),
            Rotation::Half => Matrix::new(-u, 0.0, 0.0, u, x1, y0),
            Rotation::ThreeQuarters => Matrix::new(0.0, -u, -u, 0.0, x1, y1),
        }
    }

    /// Returns the width and height of the page as shown, in points.
    #[must_use]
    pub fn size(&self) -> (f32, f32) {
        let width = self.crop.width() * self.user_unit;
        let height = self.crop.height() * self.user_unit;
        match self.rotation {
            Rotation::None | Rotation::Half => (width, height),
            Rotation::Quarter | Rotation::ThreeQuarters => (height, width),
        }
    }

    /// Returns the page in page space: (0, 0) to [`PageGeometry::size`].
    #[must_use]
    pub fn bounds(&self) -> Rect {
        let (width, height) = self.size();
        Rect::new(0.0, 0.0, width, height)
    }

    /// Returns the visible part of the page in PDF coordinates, after repairs.
    #[must_use]
    pub const fn crop_box(&self) -> Rect {
        self.crop
    }

    /// Returns the clockwise rotation in degrees: 0, 90, 180, or 270.
    #[must_use]
    pub const fn rotation(&self) -> i32 {
        match self.rotation {
            Rotation::None => 0,
            Rotation::Quarter => 90,
            Rotation::Half => 180,
            Rotation::ThreeQuarters => 270,
        }
    }

    /// Returns the size of one PDF unit in points.
    #[must_use]
    pub const fn user_unit(&self) -> f32 {
        self.user_unit
    }
}

/// Puts the corners in order and rejects boxes without area or with absurd sides.
fn usable(rect: Rect) -> Option<Rect> {
    let rect = Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
    let in_range = [rect.x0, rect.y0, rect.x1, rect.y1]
        .iter()
        .all(|side| side.abs() <= MAX_COORDINATE);
    (in_range && !rect.is_empty()).then_some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Point;

    const MEDIA: Rect = Rect {
        x0: 10.0,
        y0: 20.0,
        x1: 110.0,
        y1: 220.0,
    };

    #[test]
    fn every_rotation_puts_the_right_corner_at_the_origin() {
        let corners = [
            (0, Point::new(10.0, 220.0)),
            (90, Point::new(10.0, 20.0)),
            (180, Point::new(110.0, 20.0)),
            (270, Point::new(110.0, 220.0)),
        ];
        for (rotate, corner) in corners {
            let page = PageGeometry::new(MEDIA, MEDIA, rotate, 2.0);
            let origin = page.to_page().transform_point(corner);
            assert_eq!(origin, Point::new(0.0, 0.0), "rotate {rotate}");
            assert_eq!(page.to_page().transform_rect(MEDIA), page.bounds());
            assert_eq!(page.to_pdf().transform_rect(page.bounds()), MEDIA);
            assert_eq!(page.rotation(), rotate);
        }
    }

    #[test]
    fn rotation_is_clockwise() {
        // A mark near the top left of an unrotated page goes to the top right.
        let page = PageGeometry::new(MEDIA, MEDIA, 90, 1.0);
        let mark = page.to_page().transform_point(Point::new(10.0, 220.0));
        assert_eq!(mark, Point::new(200.0, 0.0));
        assert_eq!(page.size(), (200.0, 100.0));
        assert_eq!(PageGeometry::new(MEDIA, MEDIA, -90, 1.0).rotation(), 270);
        assert_eq!(PageGeometry::new(MEDIA, MEDIA, 91, 1.0).rotation(), 90);
    }

    #[test]
    fn damaged_boxes_are_repaired() {
        let geometry = |media, crop| PageGeometry::new(media, crop, 0, 1.0).crop_box();
        let nan = Rect {
            x0: f32::NAN,
            y0: f32::NAN,
            x1: f32::NAN,
            y1: f32::NAN,
        };
        let wide = Rect::new(0.0, 0.0, 50.0, 500.0);
        assert_eq!(geometry(MEDIA, wide), Rect::new(10.0, 20.0, 50.0, 220.0));
        assert_eq!(geometry(MEDIA, Rect::new(900.0, 0.0, 950.0, 9.0)), MEDIA);
        assert_eq!(geometry(MEDIA, Rect::INFINITE), MEDIA);
        assert_eq!(geometry(nan, MEDIA), MEDIA);
        assert_eq!(geometry(Rect::default(), nan), FALLBACK_PAGE);
        let upside_down = Rect {
            x0: 110.0,
            y0: 220.0,
            x1: 10.0,
            y1: 20.0,
        };
        assert_eq!(geometry(upside_down, upside_down), MEDIA);
    }

    #[test]
    fn damaged_units_count_as_one() {
        for unit in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(PageGeometry::new(MEDIA, MEDIA, 0, unit).user_unit(), 1.0);
        }
    }
}
