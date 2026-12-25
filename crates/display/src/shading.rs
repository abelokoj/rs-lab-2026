//! Smooth shadings.

use std::fmt;
use std::sync::Arc;

use rupdf_color::ColorSpace;
use rupdf_core::{Matrix, Point, Rect};

/// Computes color components, or transfer values, from one or two inputs.
pub trait ColorFunction: Send + Sync {
    /// Evaluates the function. Every element of `output` must be written.
    fn eval(&self, input: &[f32], output: &mut [f32]);
}

impl fmt::Debug for dyn ColorFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ColorFunction")
    }
}

/// A shading in its own coordinate space.
#[derive(Debug, Clone)]
pub struct Shading {
    /// Color space of every color in the shading.
    pub space: ColorSpace,
    /// Color painted where the shading itself is undefined.
    pub background: Option<Arc<[f32]>>,
    /// Extra clip in shading space.
    pub bbox: Option<Rect>,
    /// Maps shading space to the space of the drawing event.
    pub matrix: Matrix,
    /// Geometry and colors.
    pub kind: ShadingKind,
}

impl Shading {
    /// Returns the area painted, in the space of the drawing event.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        let own = match &self.kind {
            _ if self.background.is_some() => Rect::INFINITE,
            ShadingKind::Function { domain, matrix, .. } => matrix.transform_rect(*domain),
            ShadingKind::Axial { .. } | ShadingKind::Radial { .. } => Rect::INFINITE,
            ShadingKind::Mesh(mesh) => mesh.bounds(),
        };
        let clipped = self.bbox.map_or(own, |bbox| own.intersect(bbox));
        if clipped.is_infinite() {
            clipped
        } else {
            self.matrix.transform_rect(clipped)
        }
    }
}

/// The kinds of shading in PDF and XPS.
#[derive(Debug, Clone)]
pub enum ShadingKind {
    /// Type 1: a color for each point.
    Function {
        /// Input area of `color`.
        domain: Rect,
        /// Maps the input area to shading space.
        matrix: Matrix,
        /// Takes x and y.
        color: Arc<dyn ColorFunction>,
    },
    /// Type 2: colors change along a line.
    Axial {
        /// Point where the domain starts.
        start: Point,
        /// Point where the domain ends.
        end: Point,
        /// Function inputs at `start` and `end`.
        domain: [f32; 2],
        /// Whether the first color continues before `start`.
        extend_start: bool,
        /// Whether the last color continues after `end`.
        extend_end: bool,
        /// Takes one value from `domain`.
        color: Arc<dyn ColorFunction>,
    },
    /// Type 3: colors change between two circles.
    Radial {
        /// Center of the first circle.
        start: Point,
        /// Radius of the first circle.
        start_radius: f32,
        /// Center of the second circle.
        end: Point,
        /// Radius of the second circle.
        end_radius: f32,
        /// Function inputs at the two circles.
        domain: [f32; 2],
        /// Whether the first color continues past the first circle.
        extend_start: bool,
        /// Whether the last color continues past the second circle.
        extend_end: bool,
        /// Takes one value from `domain`.
        color: Arc<dyn ColorFunction>,
    },
    /// Types 4 to 7: triangles and curved patches.
    Mesh(Mesh),
}

/// Triangles and patches with colors at their corners.
#[derive(Debug, Clone, Default)]
pub struct Mesh {
    /// Parts in painting order.
    pub parts: Arc<[MeshPart]>,
    /// When present, corners hold one value that this function turns into a color.
    pub color: Option<Arc<dyn ColorFunction>>,
}

impl Mesh {
    /// Returns the area that contains every corner and control point.
    #[must_use]
    pub fn bounds(&self) -> Rect {
        let mut area = Rect::INVALID;
        for part in self.parts.iter() {
            match part {
                MeshPart::Triangle(corners) => {
                    for corner in corners {
                        area = area.enclose_point(corner.point);
                    }
                }
                MeshPart::Patch { points, .. } => {
                    for point in points.iter() {
                        area = area.enclose_point(*point);
                    }
                }
            }
        }
        area
    }
}

/// One piece of a [`Mesh`].
#[derive(Debug, Clone)]
pub enum MeshPart {
    /// A triangle with colors blended between its corners (types 4 and 5).
    Triangle([MeshVertex; 3]),
    /// A bicubic tensor-product patch (types 6 and 7).
    Patch {
        /// Control points, row by row: `points[row * 4 + column]`.
        points: Box<[Point; 16]>,
        /// Colors at rows and columns (0, 0), (0, 3), (3, 3), (3, 0).
        colors: Box<[Arc<[f32]>; 4]>,
    },
}

/// A corner of a mesh triangle.
#[derive(Debug, Clone)]
pub struct MeshVertex {
    /// Position in shading space.
    pub point: Point,
    /// Color components, or one function input.
    pub color: Arc<[f32]>,
}
