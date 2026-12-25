//! PDF shadings (ISO 32000-2, 8.7.4.5).

use std::sync::Arc;

use rupdf_color::ColorSpace;
use rupdf_core::{BitReader, Matrix, Point, Rect};
use rupdf_display::{ColorFunction, Mesh, MeshPart, MeshVertex, Shading, ShadingKind};

use super::color::{self, PaintSpace};
use super::loader::{Cached, Kind, Loaded, Scope, WRONG_KIND};
use super::{ResourceError, function};
use crate::syntax::{Dict, Object};

/// Roughly the bytes that one triangle or patch takes, with its colors.
const PART_COST: usize = 256;

/// Where the points of a patch go in a grid of 4 rows, in the order they are stored: around the
/// edge first, then the inner ones.
const PATCH_ORDER: [usize; 16] = [0, 1, 2, 3, 7, 11, 15, 14, 13, 12, 8, 4, 5, 6, 10, 9];

/// Loads a shading, or takes it from the cache.
pub(super) fn load(
    scope: &Scope<'_>,
    object: &Object,
    resources: &Dict,
) -> Result<Arc<Shading>, ResourceError> {
    let loaded = scope.cached(Kind::Shading, object, |scope, resolved| {
        build(scope, resolved, resources)
    })?;
    match loaded {
        Cached::Shading(shading) => Ok(shading),
        _ => Err(WRONG_KIND),
    }
}

fn build(scope: &Scope<'_>, object: &Object, resources: &Dict) -> Result<Loaded, ResourceError> {
    let dict = object.as_dict().ok_or(ResourceError::Missing("shading"))?;
    let space = dict
        .get("ColorSpace")
        .or_else(|| dict.get("CS"))
        .ok_or(ResourceError::Missing("color space of a shading"))?;
    let space = match color::load(scope, space, resources)? {
        PaintSpace::Color(space) => space,
        PaintSpace::Pattern(_) => return Err(ResourceError::Invalid("color space of a shading")),
    };
    let color: Option<Arc<dyn ColorFunction>> = match dict.get("Function") {
        Some(function) => Some(function::load(scope, function)?),
        None => None,
    };
    let color_or_error = || color.clone().ok_or(ResourceError::Missing("Function"));
    let kind = match scope.int(dict, "ShadingType") {
        Some(1) => {
            let [x0, x1, y0, y1] = scope.array(dict, "Domain").unwrap_or([0.0, 1.0, 0.0, 1.0]);
            ShadingKind::Function {
                domain: Rect::new(x0, y0, x1, y1),
                matrix: scope.matrix(dict, "Matrix").unwrap_or(Matrix::IDENTITY),
                color: color_or_error()?,
            }
        }
        Some(2) => {
            let [x0, y0, x1, y1] = scope
                .array(dict, "Coords")
                .ok_or(ResourceError::Missing("Coords"))?;
            let (extend_start, extend_end) = extend(scope, dict);
            ShadingKind::Axial {
                start: Point::new(x0, y0),
                end: Point::new(x1, y1),
                domain: scope.array(dict, "Domain").unwrap_or([0.0, 1.0]),
                extend_start,
                extend_end,
                color: color_or_error()?,
            }
        }
        Some(3) => {
            let [x0, y0, r0, x1, y1, r1] = scope
                .array(dict, "Coords")
                .ok_or(ResourceError::Missing("Coords"))?;
            let (extend_start, extend_end) = extend(scope, dict);
            ShadingKind::Radial {
                start: Point::new(x0, y0),
                start_radius: r0.max(0.0),
                end: Point::new(x1, y1),
                end_radius: r1.max(0.0),
                domain: scope.array(dict, "Domain").unwrap_or([0.0, 1.0]),
                extend_start,
                extend_end,
                color: color_or_error()?,
            }
        }
        Some(kind @ 4..=7) => {
            let stream = object
                .as_stream()
                .ok_or(ResourceError::Missing("data of a mesh"))?;
            let data = scope.stream_bytes(stream);
            let mut reader = MeshReader::new(scope, dict, &data, color.is_some(), &space)?;
            match kind {
                4 => reader.read_triangles(),
                5 => reader.read_lattice(scope.int(dict, "VerticesPerRow"))?,
                6 => reader.read_patches(12),
                _ => reader.read_patches(16),
            }
            if reader.is_full() {
                scope.warn("a mesh has too many parts; the rest is left out");
            } else if reader.parts.is_empty() {
                scope.warn("a mesh has no parts");
            }
            ShadingKind::Mesh(Mesh {
                parts: reader.parts.into(),
                color: color.clone(),
            })
        }
        Some(_) => return Err(ResourceError::Unsupported("shading type")),
        None => return Err(ResourceError::Missing("ShadingType")),
    };
    let background = scope.numbers(dict, "Background");
    let cost = match &kind {
        ShadingKind::Mesh(mesh) => mesh.parts.len() * PART_COST,
        _ => 0,
    };
    let shading = Shading {
        background: background
            .filter(|color| color.len() == space.components())
            .map(Arc::from),
        bbox: scope
            .array(dict, "BBox")
            .map(|[x0, y0, x1, y1]| Rect::new(x0, y0, x1, y1)),
        matrix: Matrix::IDENTITY,
        space,
        kind,
    };
    Ok((
        Cached::Shading(Arc::new(shading)),
        cost + size_of::<Shading>(),
    ))
}

fn extend(scope: &Scope<'_>, dict: &Dict) -> (bool, bool) {
    let flags = scope.get(dict, "Extend");
    let flag = |index: usize| {
        flags
            .as_array()
            .and_then(|flags| scope.resolve(flags.get(index)?).as_bool())
            .unwrap_or(false)
    };
    (flag(0), flag(1))
}

/// Reads the bit stream of a mesh. Every vertex or patch starts at a whole byte.
struct MeshReader<'a> {
    bits: BitReader<'a>,
    bits_per_flag: u32,
    bits_per_coordinate: u32,
    bits_per_component: u32,
    x: [f32; 2],
    y: [f32; 2],
    components: Vec<[f32; 2]>,
    parts: Vec<MeshPart>,
    max_parts: usize,
}

impl<'a> MeshReader<'a> {
    fn new(
        scope: &Scope<'_>,
        dict: &Dict,
        data: &'a [u8],
        has_function: bool,
        space: &ColorSpace,
    ) -> Result<Self, ResourceError> {
        const DECODE: ResourceError = ResourceError::Missing("Decode");
        let bits = |key: &'static str, max: u32| {
            scope
                .int(dict, key)
                .and_then(|bits| u32::try_from(bits).ok())
                .filter(|bits| (1..=max).contains(bits))
                .ok_or(ResourceError::Invalid(key))
        };
        let has_flags = scope.int(dict, "ShadingType") != Some(5);
        let decode = scope.numbers(dict, "Decode").ok_or(DECODE)?;
        let (decode, _) = decode.as_chunks::<2>();
        let [x, y, colors @ ..] = decode else {
            return Err(DECODE);
        };
        let count = if has_function { 1 } else { space.components() };
        let components = (0..count)
            .map(|component| {
                colors.get(component).copied().unwrap_or_else(|| {
                    let (low, high) = space.component_range(component);
                    [low, high]
                })
            })
            .collect();
        Ok(Self {
            bits: BitReader::new(data),
            bits_per_flag: if has_flags {
                bits("BitsPerFlag", 32)?
            } else {
                0
            },
            bits_per_coordinate: bits("BitsPerCoordinate", 32)?,
            bits_per_component: bits("BitsPerComponent", 32)?,
            x: *x,
            y: *y,
            components,
            parts: Vec::new(),
            max_parts: scope.limits().max_bitmap / PART_COST,
        })
    }

    fn is_full(&self) -> bool {
        self.parts.len() >= self.max_parts
    }

    /// Reads an edge flag. Only its two lowest bits mean something.
    fn flag(&mut self) -> Option<u32> {
        Some(self.bits.read_bits(self.bits_per_flag)? & 3)
    }

    fn point(&mut self) -> Option<Point> {
        let x = read_value(&mut self.bits, self.bits_per_coordinate, self.x)?;
        let y = read_value(&mut self.bits, self.bits_per_coordinate, self.y)?;
        Some(Point::new(x, y))
    }

    fn color(&mut self) -> Option<Arc<[f32]>> {
        let (bits, count) = (&mut self.bits, self.bits_per_component);
        self.components
            .iter()
            .map(|range| read_value(bits, count, *range))
            .collect()
    }

    /// Reads the rest of a vertex after its flag.
    fn vertex(&mut self) -> Option<MeshVertex> {
        let vertex = MeshVertex {
            point: self.point()?,
            color: self.color()?,
        };
        self.bits.align_to_byte();
        Some(vertex)
    }

    fn flagged_vertex(&mut self) -> Option<(u32, MeshVertex)> {
        Some((self.flag()?, self.vertex()?))
    }

    /// Reads triangles that may share an edge with the one before (type 4).
    fn read_triangles(&mut self) {
        let mut last: Option<[MeshVertex; 3]> = None;
        while !self.is_full()
            && let Some((flag, vertex)) = self.flagged_vertex()
        {
            let corners = match (flag, last) {
                (1, Some([_, b, c])) => [b, c, vertex],
                (2, Some([a, _, c])) => [a, c, vertex],
                _ => {
                    // The flags of the other two corners mean nothing.
                    let Some((_, second)) = self.flagged_vertex() else {
                        return;
                    };
                    let Some((_, third)) = self.flagged_vertex() else {
                        return;
                    };
                    [vertex, second, third]
                }
            };
            self.parts.push(MeshPart::Triangle(corners.clone()));
            last = Some(corners);
        }
    }

    /// Reads rows of vertices with two triangles between each four neighbors (type 5).
    fn read_lattice(&mut self, per_row: Option<i64>) -> Result<(), ResourceError> {
        const INVALID: ResourceError = ResourceError::Invalid("VerticesPerRow");
        let per_row = per_row
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| (2..=self.max_parts).contains(count))
            .ok_or(INVALID)?;
        let mut above: Vec<MeshVertex> = Vec::new();
        while !self.is_full() {
            // Grows with the data, because the length of a row can be a lie.
            let mut row = Vec::new();
            while row.len() < per_row {
                let Some(vertex) = self.vertex() else {
                    return Ok(());
                };
                row.push(vertex);
            }
            for (upper, lower) in above.windows(2).zip(row.windows(2)) {
                if let ([a, b], [c, d]) = (upper, lower) {
                    let first = [a.clone(), b.clone(), c.clone()];
                    let second = [b.clone(), c.clone(), d.clone()];
                    self.parts.push(MeshPart::Triangle(first));
                    self.parts.push(MeshPart::Triangle(second));
                }
            }
            above = row;
        }
        Ok(())
    }

    /// Reads patches with 12 points (Coons, type 6) or 16 (tensor product, type 7).
    fn read_patches(&mut self, count: usize) {
        /// The points in stored order, and the colors of the corners.
        type Patch = ([Point; 16], [Arc<[f32]>; 4]);

        let mut last: Option<Patch> = None;
        while !self.is_full()
            && let Some(flag) = self.flag()
        {
            let mut points = [Point::new(0.0, 0.0); 16];
            let mut known = 0;
            let mut shared = None;
            if let Some((before, colors)) = last.as_ref().filter(|_| flag > 0) {
                // The first edge is edge 1, 2, or 3 of the patch before.
                let edge = flag as usize;
                known = 4;
                for (index, point) in points.iter_mut().take(known).enumerate() {
                    *point = before[(edge * 3 + index) % 12];
                }
                shared = Some([
                    Arc::clone(&colors[edge]),
                    Arc::clone(&colors[(edge + 1) % 4]),
                ]);
            }
            for point in &mut points[known..count] {
                let Some(read) = self.point() else {
                    return;
                };
                *point = read;
            }
            let [first, second] = match shared {
                Some(colors) => colors.map(Some),
                None => [self.color(), self.color()],
            };
            let (Some(first), Some(second), Some(third), Some(fourth)) =
                (first, second, self.color(), self.color())
            else {
                return;
            };
            self.bits.align_to_byte();
            let colors = [first, second, third, fourth];

            let mut grid = [Point::new(0.0, 0.0); 16];
            for (position, point) in PATCH_ORDER.iter().zip(points) {
                grid[*position] = point;
            }
            if count == 12 {
                add_inner_points(&mut grid);
            }
            self.parts.push(MeshPart::Patch {
                points: Box::new(grid),
                colors: Box::new(colors.clone()),
            });
            last = Some((points, colors));
        }
    }
}

/// Reads one number and maps it to a range.
fn read_value(bits: &mut BitReader<'_>, count: u32, [low, high]: [f32; 2]) -> Option<f32> {
    let max = u32::MAX >> 32_u32.saturating_sub(count);
    let part = f64::from(bits.read_bits(count)?) / f64::from(max);
    let (low, high) = (f64::from(low), f64::from(high));
    Some((low + part * (high - low)) as f32)
}

/// Computes the four inner points that make a tensor-product patch equal to the Coons patch with
/// the same edges (ISO 32000-2, 8.7.4.5.8).
fn add_inner_points(grid: &mut [Point; 16]) {
    for (row, column) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
        // The nearest corner, and the opposite one.
        let near = |index: usize| if index == 1 { 0 } else { 3 };
        let (top, left) = (near(row), near(column));
        let (bottom, right) = (3 - top, 3 - left);
        let blend = |axis: fn(Point) -> f32| {
            let at = |row: usize, column: usize| axis(grid[row * 4 + column]);
            (-4.0 * at(top, left) + 6.0 * (at(top, column) + at(row, left))
                - 2.0 * (at(top, right) + at(bottom, left))
                + 3.0 * (at(bottom, column) + at(row, right))
                - at(bottom, right))
                / 9.0
        };
        let point = Point::new(blend(|point| point.x), blend(|point| point.y));
        grid[row * 4 + column] = point;
    }
}

#[cfg(test)]
mod tests {
    use super::super::loader::testing::{loader, object, stream};
    use super::*;

    const RAMP: &str = "/Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >>";

    fn shading(object: &Object) -> Shading {
        let shading = loader().shading(object, &Dict::new());
        Shading::clone(&shading.expect("a shading"))
    }

    fn mesh(entries: &str, data: &[u8]) -> Mesh {
        let dict = format!(
            "<< /ColorSpace /DeviceGray /BitsPerCoordinate 8 /BitsPerComponent 8 /BitsPerFlag 8 \
             /Decode [0 255 0 255 0 1] {entries} >>"
        );
        match shading(&Object::Stream(stream(&dict, data))).kind {
            ShadingKind::Mesh(mesh) => mesh,
            other => panic!("not a mesh: {other:?}"),
        }
    }

    fn corners(part: &MeshPart) -> [(f32, f32); 3] {
        match part {
            MeshPart::Triangle(corners) => corners
                .each_ref()
                .map(|corner| (corner.point.x, corner.point.y)),
            MeshPart::Patch { .. } => panic!("not a triangle"),
        }
    }

    #[test]
    fn axial_and_radial() {
        let axial = shading(&object(&format!(
            "<< /ShadingType 2 /ColorSpace /DeviceGray /Coords [1 2 3 4] /Extend [true false] \
             /BBox [9 9 0 0] /Background [0.5] {RAMP} >>"
        )));
        assert_eq!(axial.bbox, Some(Rect::new(0.0, 0.0, 9.0, 9.0)));
        assert_eq!(axial.background.as_deref(), Some(&[0.5][..]));
        let ShadingKind::Axial {
            start,
            extend_start,
            extend_end,
            color,
            ..
        } = &axial.kind
        else {
            panic!("not axial");
        };
        assert_eq!(*start, Point::new(1.0, 2.0));
        assert!(*extend_start && !*extend_end);
        let mut out = [0.0];
        color.eval(&[0.25], &mut out);
        assert_eq!(out, [0.25]);

        let radial = shading(&object(&format!(
            "<< /ShadingType 3 /ColorSpace /DeviceGray /Coords [0 0 -1 5 5 2] {RAMP} >>"
        )));
        assert!(matches!(
            radial.kind,
            ShadingKind::Radial { start_radius, end_radius, .. }
                if start_radius == 0.0 && end_radius == 2.0
        ));
    }

    #[test]
    fn missing_parts_are_errors() {
        let loader = loader();
        for source in [
            "<< /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 1 1] >>".to_owned(),
            format!("<< /ShadingType 2 /ColorSpace /DeviceGray {RAMP} >>"),
            format!("<< /ShadingType 2 /Coords [0 0 1 1] {RAMP} >>"),
            format!("<< /ShadingType 2 /ColorSpace /Pattern /Coords [0 0 1 1] {RAMP} >>"),
            "<< /ShadingType 4 /ColorSpace /DeviceGray >>".to_owned(),
        ] {
            assert!(
                loader.shading(&object(&source), &Dict::new()).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn triangles_share_edges() {
        let data = [
            [0, 0, 0, 0],
            [0, 10, 0, 51],
            [0, 0, 10, 102],
            [1, 10, 10, 153],
            [2, 20, 20, 255],
        ]
        .concat();
        let mesh = mesh("/ShadingType 4", &data);
        assert_eq!(mesh.parts.len(), 3);
        assert_eq!(
            corners(&mesh.parts[0]),
            [(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)]
        );
        assert_eq!(
            corners(&mesh.parts[1]),
            [(10.0, 0.0), (0.0, 10.0), (10.0, 10.0)]
        );
        assert_eq!(
            corners(&mesh.parts[2]),
            [(10.0, 0.0), (10.0, 10.0), (20.0, 20.0)]
        );
        let MeshPart::Triangle([first, second, _]) = &mesh.parts[0] else {
            panic!("not a triangle");
        };
        assert_eq!((first.color[0], second.color[0]), (0.0, 0.2));
    }

    #[test]
    fn lattices_have_two_triangles_per_cell() {
        let vertices: Vec<u8> = (0..3_u8)
            .flat_map(|y| (0..3_u8).flat_map(move |x| [x, y, 0]))
            .collect();
        let mesh = mesh("/ShadingType 5 /VerticesPerRow 3", &vertices);
        assert_eq!(mesh.parts.len(), 8);
        assert_eq!(
            corners(&mesh.parts[1]),
            [(1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
        );
    }

    /// The edge of a square with sides of 90, from its first corner.
    const SQUARE: [[u8; 2]; 12] = [
        [0, 0],
        [0, 30],
        [0, 60],
        [0, 90],
        [30, 90],
        [60, 90],
        [90, 90],
        [90, 60],
        [90, 30],
        [90, 0],
        [60, 0],
        [30, 0],
    ];

    #[test]
    fn coons_patches_become_tensor_patches() {
        let mut data = vec![0_u8];
        data.extend(SQUARE.as_flattened());
        data.extend([0, 51, 102, 153]);
        // Continues at the edge from (90, 90) to (90, 0).
        data.push(2);
        data.extend([[120, 0]; 8].as_flattened());
        data.extend([204, 255]);
        let mesh = mesh("/ShadingType 6", &data);
        let [
            MeshPart::Patch { points, .. },
            MeshPart::Patch {
                points: next,
                colors,
            },
        ] = &*mesh.parts
        else {
            panic!("not two patches");
        };
        for (index, point) in points.iter().enumerate() {
            let want = ((index / 4) as f32 * 30.0, (index % 4) as f32 * 30.0);
            assert!((point.x - want.0).abs() < 1e-3 && (point.y - want.1).abs() < 1e-3);
        }
        assert_eq!(next[0], Point::new(90.0, 90.0));
        assert_eq!(next[3], Point::new(90.0, 0.0));
        let colors = colors.each_ref().map(|color| color[0]);
        assert_eq!(colors, [0.4, 0.6, 0.8, 1.0]);
    }

    #[test]
    fn tensor_patches_and_truncated_data() {
        let mut data = vec![0_u8];
        data.extend(SQUARE.as_flattened());
        data.extend([[1, 1], [2, 2], [3, 3], [4, 4]].as_flattened());
        data.extend([0; 4]);
        data.extend([0, 1, 2, 3]);
        let mesh = mesh(&format!("/ShadingType 7 {RAMP}"), &data);
        assert!(mesh.color.is_some());
        let [MeshPart::Patch { points, .. }] = &*mesh.parts else {
            panic!("not one patch");
        };
        assert_eq!(points[5], Point::new(1.0, 1.0));
        assert_eq!(points[6], Point::new(2.0, 2.0));
        assert_eq!(points[10], Point::new(3.0, 3.0));
        assert_eq!(points[9], Point::new(4.0, 4.0));
    }
}
