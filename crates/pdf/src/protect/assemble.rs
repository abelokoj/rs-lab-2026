//! Page assembly, imposition, booklets, removable stamps, headers/footers, Bates numbering,
//! resizing, splitting, collation, image pages, free-line cutting, and rotation flattening.
//!
//! Every operation takes an immutable [`File`], applies changes through [`Edit`] (compatible with
//! [`History`](crate::syntax::History)), and returns a new [`File`] (or a list of [`File`]s for
//! splitting operations).
//!
//! - **Page-as-Form primitive:** [`page_as_form`] turns any source page into a reusable Form
//!   `XObject` absorbing `/Rotate`, `/CropBox` origin, and `/UserUnit`, together with normalized
//!   clickable [`TransformedLink`] metadata.
//! - **Imposition & booklets:** [`nup`] places `cols x rows` source pages per sheet while
//!   preserving text and transformed links; [`booklet`] imposes 2-up, 4-up, or 8-up saddle-stitch
//!   signatures with blank padding and optional fold/crop guides.
//! - **Overlays & removable stamps:** [`overlay`] and [`underlay`] compose pages from one PDF onto
//!   another; [`apply_stamp`], [`list_stamps`], [`remove_stamps`], and [`apply_header_footer`]
//!   record `/Artifact` marked-content blocks and `/PieceInfo` `/RuPdfStamps` entries so stamps,
//!   headers, footers, and Bates numbers can be listed and removed cleanly without touching the
//!   original page content.
//! - **Page geometry & structure:** [`resize_pages`], [`split_every_n`], [`split_by_bookmarks`],
//!   [`split_by_max_bytes`], [`collate_interleave`], [`image_as_page`], [`cut_free_lines`],
//!   [`ndown`], [`flatten_rotation`], [`copy_page`], and [`collect_pages`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageData, ImageFormat, SampleModel, decode_image, detect,
    info as image_info,
};
use rupdf_core::number::format_real_f32;
use rupdf_core::page_space::PageGeometry;
use rupdf_core::{Matrix, Point, Quad, Rect};
use rupdf_display::{LinkTarget, OutlineItem, PagedDocument};
use rupdf_font::FontLibrary;
use rupdf_font::cmap::NoCMaps;

use super::ProtectError;
use super::metadata::read_metadata;
use super::poster::{HorizontalOrder, VerticalOrder};
use super::read;
use crate::PdfDocument;
use crate::content::{Operation, OperationParser, Properties, write_operations};
use crate::resource::LoaderOptions;
use crate::syntax::write::{Garbage, StreamMode, WriteOptions, write as write_pdf};
use crate::syntax::{
    Dict, Edit, File, Graft, Name, ObjRef, Object, Page, PdfString, Stream, SyntaxError,
};

/// Default Flate compression level for generated content and image streams.
const FLATE_LEVEL: u8 = 6;

/// Upper bound on generated output pages to prevent accidental memory exhaustion.
const MAX_OUTPUT_PAGES: usize = 100_000;

/// Maximum depth when walking content operations for marked-content stamp removal.
const MAX_OP_DEPTH: usize = 64;

/// `/PieceInfo` application key storing `RuPDF` removable stamp metadata.
const PIECE_INFO_APP: &str = "RuPdfStamps";

/// Inline `/Artifact` property key storing the stamp identifier.
const STAMP_ID_KEY: &str = "RuPdfStampId";

/// Inline `/Artifact` property key storing the graphics-state guard identifier.
const STAMP_GUARD_KEY: &str = "RuPdfStampGuard";

/// Standard Helvetica AFM advance widths (in 1/1000 em) for printable ASCII `0x20..=0x7E`.
const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667,
    611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500,
    222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

// =========================================================================
// Shared geometry and layout types
// =========================================================================

/// Standard or custom sheet dimensions in PDF points (1/72 inch).
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum PaperSize {
    /// ISO A3 (`841.89 x 1190.55` pt).
    A3,
    /// ISO A4 (`595.28 x 841.89` pt).
    A4,
    /// ISO A5 (`419.53 x 595.28` pt).
    A5,
    /// US Letter (`612.0 x 792.0` pt).
    Letter,
    /// US Legal (`612.0 x 1008.0` pt).
    Legal,
    /// US Tabloid (`792.0 x 1224.0` pt).
    Tabloid,
    /// Custom width and height in PDF points.
    Custom(f32, f32),
}

impl PaperSize {
    /// Returns the base `(width, height)` in PDF points.
    #[must_use]
    pub const fn dimensions(self) -> (f32, f32) {
        match self {
            Self::A3 => (841.89, 1190.55),
            Self::A4 => (595.28, 841.89),
            Self::A5 => (419.53, 595.28),
            Self::Letter => (612.0, 792.0),
            Self::Legal => (612.0, 1008.0),
            Self::Tabloid => (792.0, 1224.0),
            Self::Custom(w, h) => (w, h),
        }
    }

    /// Parses a paper size name (`a3`, `a4`, `a5`, `letter`, `legal`, `tabloid`) or `WxH` in pt.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let lower = name.trim().to_ascii_lowercase();
        match lower.as_str() {
            "a3" => Some(Self::A3),
            "a4" => Some(Self::A4),
            "a5" => Some(Self::A5),
            "letter" | "us-letter" => Some(Self::Letter),
            "legal" | "us-legal" => Some(Self::Legal),
            "tabloid" | "ledger" => Some(Self::Tabloid),
            _ => {
                let (w_str, h_str) = lower.split_once('x')?;
                let w: f32 = w_str.trim().parse().ok()?;
                let h: f32 = h_str.trim().parse().ok()?;
                (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some(Self::Custom(w, h))
            }
        }
    }

    /// Validates that dimensions are finite and strictly positive.
    fn validated_dimensions(self) -> Result<(f32, f32), ProtectError> {
        let (w, h) = self.dimensions();
        if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
            return Err(ProtectError::InvalidInput(
                "paper dimensions must be finite positive numbers",
            ));
        }
        Ok((w, h))
    }
}

/// Orientation applied to a target [`PaperSize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum SheetOrientation {
    /// Keep portrait orientation (`width <= height`).
    #[default]
    Portrait,
    /// Use landscape orientation (`width >= height`).
    Landscape,
    /// Pick portrait or landscape automatically to maximize content scale.
    Auto,
}

/// Nine-point anchor used to align placed content, overlays, and stamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Anchor {
    /// Top-left corner.
    TopLeft,
    /// Top edge, horizontally centered.
    TopCenter,
    /// Top-right corner.
    TopRight,
    /// Left edge, vertically centered.
    CenterLeft,
    /// Exact center of the target area.
    #[default]
    Center,
    /// Right edge, vertically centered.
    CenterRight,
    /// Bottom-left corner.
    BottomLeft,
    /// Bottom edge, horizontally centered.
    BottomCenter,
    /// Bottom-right corner.
    BottomRight,
}

/// How source content is scaled into a destination rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ScaleMode {
    /// Scale uniformly to fit entirely inside the target box without clipping.
    #[default]
    Fit,
    /// Scale uniformly to fill the target box completely.
    Fill,
    /// Keep native 1:1 dimensions without scaling.
    None,
    /// Stretch independently in X and Y to match the target box exactly.
    Stretch,
}

/// Optional border stroked around each placed cell on an imposed sheet.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub enum CellBorder {
    /// Draw no border around imposed cells.
    #[default]
    None,
    /// Draw a solid border with line width in points and RGB color in `0.0..=1.0`.
    Solid {
        /// Stroke line width in points.
        width: f32,
        /// RGB stroke color components in `0.0..=1.0`.
        color: [f32; 3],
    },
}

impl CellBorder {
    /// Creates a solid border with `width` in points and RGB `color` in `0.0..=1.0`.
    #[must_use]
    pub const fn solid(width: f32, color: [f32; 3]) -> Self {
        Self::Solid { width, color }
    }
}

// =========================================================================
// E-04: Page-as-Form primitive with transformed link annotations
// =========================================================================

/// Link annotation extracted from a source page in normalized upright form coordinates.
///
/// Coordinates lie in the form's upright PDF space `[0..width] x [0..height]` (origin at
/// bottom-left, y pointing up). Applying a sheet placement [`Matrix`] maps both `/Rect` and
/// `/QuadPoints` directly into destination PDF coordinates.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct TransformedLink {
    /// Link bounding rectangle in normalized form coordinates.
    pub rect: Rect,
    /// Optional quad areas in normalized form coordinates.
    pub quad_points: Vec<Quad>,
    /// Grafted `/Link` annotation dictionary template without `/Rect`, `/QuadPoints`, or `/P`.
    pub annotation: Dict,
    /// Zero-based destination page index within the source file when the link targets an internal
    /// page via `/Dest` or `/GoTo`, enabling callers to remap internal links to output sheets.
    pub internal_target_page: Option<usize>,
}

impl TransformedLink {
    /// Builds a ready-to-add `/Link` annotation dictionary positioned by `placement` on a
    /// destination page.
    ///
    /// When `target_page_map` maps [`Self::internal_target_page`] to a destination sheet object,
    /// internal destinations are rewritten to target that sheet.
    #[must_use]
    pub fn to_annotation_dict(
        &self,
        placement: Matrix,
        host_page: Option<ObjRef>,
        target_page_map: Option<&HashMap<usize, ObjRef>>,
    ) -> Dict {
        let mut dict = self.annotation.clone();
        dict.set("Type", Object::name("Annot"));
        dict.set("Subtype", Object::name("Link"));
        if let Some(page_ref) = host_page {
            dict.set("P", page_ref);
        }

        let placed_quads: Vec<Quad> = self
            .quad_points
            .iter()
            .map(|q| placement.transform_quad(*q))
            .collect();
        let placed_rect = if placed_quads.is_empty() {
            placement.transform_rect(self.rect)
        } else {
            placed_quads
                .iter()
                .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()))
        };
        dict.set("Rect", read::rect_object(placed_rect));
        if !placed_quads.is_empty() {
            let mut coords = Vec::with_capacity(placed_quads.len() * 8);
            for q in &placed_quads {
                coords.extend_from_slice(&[
                    q.ul.x, q.ul.y, q.ur.x, q.ur.y, q.ll.x, q.ll.y, q.lr.x, q.lr.y,
                ]);
            }
            dict.set("QuadPoints", read::number_array(coords));
        }

        if let Some(src_target) = self.internal_target_page
            && let Some(dst_ref) = target_page_map.and_then(|map| map.get(&src_target).copied())
        {
            let dest: Vec<Object> = vec![dst_ref.into(), Object::name("Fit")];
            dict.set("Dest", dest);
            dict.remove("A");
        }
        dict
    }
}

/// Reusable Form `XObject` created from a source PDF page by [`page_as_form`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PageFormObject {
    /// Indirect object reference of the Form `XObject` stream in the destination [`Edit`].
    pub object_ref: ObjRef,
    /// Upright visible width of the source page in points (after `/Rotate` and `/UserUnit`).
    pub width: f32,
    /// Upright visible height of the source page in points (after `/Rotate` and `/UserUnit`).
    pub height: f32,
    /// Source page `/CropBox` written to the form's `/BBox`.
    pub bbox: Rect,
    /// Form `/Matrix` mapping source PDF user space into `[0..width] x [0..height]`.
    pub matrix: Matrix,
    /// Clickable link annotations extracted from the source page in normalized form coordinates.
    pub links: Vec<TransformedLink>,
}

/// Converts a source PDF page into a reusable Form `XObject` inside `dst`, absorbing `/Rotate`,
/// `/CropBox` origin, and `/UserUnit` into `/Matrix`, grafting `/Resources`, concatenating
/// decoded `/Contents`, and returning transformed link annotation metadata.
///
/// # Errors
///
/// Returns [`ProtectError::Syntax`] if `page_index` is out of range, or
/// [`ProtectError::LimitExceeded`] if decoded page content exceeds configured stream limits.
pub fn page_as_form(
    src: &File,
    page_index: usize,
    dst: &mut Edit,
    graft: &mut Graft,
) -> Result<PageFormObject, ProtectError> {
    let page = src.page(page_index)?;
    let geometry = page.geometry(src);
    let (width, height) = geometry.size();
    let bbox = geometry.crop_box();
    let form_matrix = upright_matrix_for_geometry(&geometry);

    let content = read::page_content(src, &page)?;
    let src_resources = read::page_resources(src, &page);
    let grafted_resources = graft.object(dst, &Object::Dict(src_resources));

    let mut form_dict = Dict::new();
    form_dict.set("Type", Object::name("XObject"));
    form_dict.set("Subtype", Object::name("Form"));
    form_dict.set("FormType", 1);
    form_dict.set("BBox", read::rect_object(bbox));
    form_dict.set("Matrix", matrix_object(form_matrix));
    form_dict.set(
        "Resources",
        if grafted_resources.is_null() {
            Dict::new().into()
        } else {
            grafted_resources
        },
    );
    if let Some(group) = page.dict().get("Group") {
        let grafted_group = graft.object(dst, group);
        if !grafted_group.is_null() {
            form_dict.set("Group", grafted_group);
        }
    }

    let stream = if content.is_empty() {
        Stream::new(form_dict, Vec::new())
    } else {
        form_dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(form_dict, encode_flate(&content, FLATE_LEVEL))
    };
    let object_ref = dst.add(stream);

    let links = extract_transformed_links(src, &page, form_matrix, dst, graft);

    Ok(PageFormObject {
        object_ref,
        width,
        height,
        bbox,
        matrix: form_matrix,
        links,
    })
}

/// Computes the matrix mapping source PDF coordinates to upright `[0..vis_w] x [0..vis_h]` PDF
/// space (origin at bottom-left, y pointing up).
fn upright_matrix_for_geometry(geometry: &PageGeometry) -> Matrix {
    let (_, vis_h) = geometry.size();
    geometry
        .to_page()
        .concat(Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, vis_h))
}

/// Extracts all visible `/Link` annotations from `page` in normalized upright form space.
fn extract_transformed_links(
    src: &File,
    page: &Page,
    form_matrix: Matrix,
    dst: &mut Edit,
    graft: &mut Graft,
) -> Vec<TransformedLink> {
    let annots = read::array(src, page.dict(), "Annots");
    if annots.is_empty() {
        return Vec::new();
    }

    let page_num_to_idx: HashMap<u32, usize> = (0..src.page_count())
        .filter_map(|i| src.page(i).ok()?.id().map(|id| (id.number, i)))
        .collect();
    let doc = lightweight_document(src);

    let mut out = Vec::new();
    for item in annots {
        let resolved = src.resolve(&item);
        let Some(dict) = resolved.as_dict() else {
            continue;
        };
        if read::name(src, dict, "Subtype").as_deref() != Some("Link") {
            continue;
        }
        let Some(orig_rect) = read::rect(src, dict, "Rect") else {
            continue;
        };
        let norm_rect = form_matrix.transform_rect(orig_rect);

        let qp_nums = read::numbers(src, dict, "QuadPoints");
        let quad_points: Vec<Quad> = qp_nums
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| {
                let q = read_quad_coords(c);
                form_matrix.transform_quad(q)
            })
            .collect();

        let internal_target_page = resolve_internal_link_page(src, dict, &page_num_to_idx, &doc);

        let mut tmpl = Dict::new();
        for (key, value) in dict.iter() {
            let k = key.as_bytes();
            if matches!(
                k,
                b"Parent" | b"P" | b"StructParent" | b"Rect" | b"QuadPoints"
            ) {
                continue;
            }
            if internal_target_page.is_some() && matches!(k, b"Dest" | b"A") {
                continue;
            }
            let grafted = graft.object(dst, value);
            if !grafted.is_null() {
                tmpl.insert(key.clone(), grafted);
            }
        }
        tmpl.set("Type", Object::name("Annot"));
        tmpl.set("Subtype", Object::name("Link"));

        out.push(TransformedLink {
            rect: norm_rect,
            quad_points,
            annotation: tmpl,
            internal_target_page,
        });
    }
    out
}

fn read_quad_coords(c: &[f32; 8]) -> Quad {
    let [x1, y1, x2, y2, x3, y3, x4, y4] = *c;
    let same_dir = (x2 - x1) * (x4 - x3) + (y2 - y1) * (y4 - y3) >= 0.0;
    let p1 = Point::new(x1, y1);
    let p2 = Point::new(x2, y2);
    let p3 = Point::new(x3, y3);
    let p4 = Point::new(x4, y4);
    if same_dir {
        Quad {
            ul: p1,
            ur: p2,
            ll: p3,
            lr: p4,
        }
    } else {
        Quad {
            ul: p4,
            ur: p3,
            ll: p1,
            lr: p2,
        }
    }
}

fn resolve_internal_link_page(
    src: &File,
    dict: &Dict,
    page_num_to_idx: &HashMap<u32, usize>,
    doc: &PdfDocument,
) -> Option<usize> {
    if let Some(dest_obj) = dict.get("Dest") {
        return resolve_dest_obj_page(src, dest_obj, page_num_to_idx, doc);
    }
    let action_obj = dict.get("A")?;
    let resolved = src.resolve(action_obj);
    let action = resolved.as_dict()?;
    if read::name(src, action, "S").as_deref() == Some("GoTo")
        && let Some(d_obj) = action.get("D")
    {
        return resolve_dest_obj_page(src, d_obj, page_num_to_idx, doc);
    }
    None
}

fn resolve_dest_obj_page(
    src: &File,
    dest_obj: &Object,
    page_num_to_idx: &HashMap<u32, usize>,
    doc: &PdfDocument,
) -> Option<usize> {
    if let Some(dest) = doc.destination(dest_obj) {
        return Some(dest.page);
    }
    let resolved = src.resolve(dest_obj);
    if let Some(items) = resolved.as_array()
        && let Some(first) = items.first()
    {
        if let Some(r) = first.as_reference() {
            return page_num_to_idx.get(&r.number).copied();
        }
        if let Some(i) = src.resolve(first).as_int() {
            return usize::try_from(i).ok().filter(|&p| p < src.page_count());
        }
    }
    None
}

// =========================================================================
// E-01: N-up imposition
// =========================================================================

/// Reading order of cells across an N-up output sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum NupReadingOrder {
    /// Left to right across each row, top row to bottom row.
    #[default]
    LeftToRightTopToBottom,
    /// Right to left across each row, top row to bottom row.
    RightToLeftTopToBottom,
    /// Top to bottom down each column, left column to right column.
    TopToBottomLeftToRight,
    /// Top to bottom down each column, right column to left column.
    TopToBottomRightToLeft,
}

/// Options for [`nup`] (placing `cols x rows` source pages onto each output sheet).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NupOptions {
    /// Number of columns per sheet (at least 1).
    pub cols: u32,
    /// Number of rows per sheet (at least 1).
    pub rows: u32,
    /// Target output sheet dimensions.
    pub paper: PaperSize,
    /// Output sheet orientation.
    pub orientation: SheetOrientation,
    /// Outer margin around the grid in points (non-negative).
    pub margin: f32,
    /// Horizontal and vertical spacing between adjacent cells in points (non-negative).
    pub gutter: f32,
    /// Reading order of cells on each sheet.
    pub order: NupReadingOrder,
    /// Optional border drawn around each placed page.
    pub border: CellBorder,
    /// Zero-based source page indices to impose, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

impl NupOptions {
    /// Creates N-up options placing `cols` by `rows` source pages onto each A4 sheet.
    #[must_use]
    pub const fn new(cols: u32, rows: u32) -> Self {
        Self {
            cols,
            rows,
            paper: PaperSize::A4,
            orientation: SheetOrientation::Auto,
            margin: 18.0,
            gutter: 12.0,
            order: NupReadingOrder::LeftToRightTopToBottom,
            border: CellBorder::None,
            pages: None,
        }
    }
}

impl Default for NupOptions {
    fn default() -> Self {
        Self::new(2, 1)
    }
}

/// Imposes `cols x rows` source pages onto each output sheet, preserving selectable text and
/// clickable link annotations at their exact transformed coordinates.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if grid counts are zero, margins/gutters are invalid or
/// leave no printable area, or paper dimensions are invalid; or [`ProtectError::Syntax`] if a
/// requested page index is out of range.
pub fn nup(file: &File, options: &NupOptions) -> Result<File, ProtectError> {
    if options.cols == 0 || options.rows == 0 {
        return Err(ProtectError::InvalidInput(
            "nup columns and rows must be at least 1",
        ));
    }
    if !options.margin.is_finite() || options.margin < 0.0 {
        return Err(ProtectError::InvalidInput(
            "nup margin must be a finite non-negative number",
        ));
    }
    if !options.gutter.is_finite() || options.gutter < 0.0 {
        return Err(ProtectError::InvalidInput(
            "nup gutter must be a finite non-negative number",
        ));
    }
    let selected = read::page_list(file, options.pages.as_deref())?;
    if selected.is_empty() {
        return Ok(File::empty());
    }

    let per_sheet = usize::try_from(options.cols)
        .ok()
        .and_then(|c| usize::try_from(options.rows).ok()?.checked_mul(c))
        .ok_or(ProtectError::LimitExceeded("nup cells per sheet"))?;
    let sheet_count = selected.len().div_ceil(per_sheet);
    if sheet_count > MAX_OUTPUT_PAGES {
        return Err(ProtectError::LimitExceeded("nup sheet count"));
    }

    let first_size = file.page(selected[0])?.geometry(file).size();
    let (sheet_w, sheet_h) = resolve_sheet_size_for_grid(
        options.paper,
        options.orientation,
        options.cols,
        options.rows,
        options.margin,
        options.gutter,
        first_size,
    )?;

    let cell_w = (sheet_w - 2.0 * options.margin - (options.cols - 1) as f32 * options.gutter)
        / options.cols as f32;
    let cell_h = (sheet_h - 2.0 * options.margin - (options.rows - 1) as f32 * options.gutter)
        / options.rows as f32;
    if cell_w <= 0.0 || cell_h <= 0.0 {
        return Err(ProtectError::InvalidInput(
            "nup margins and gutter exceed sheet dimensions",
        ));
    }

    let cell_order = nup_cell_positions(options.cols, options.rows, options.order);

    let mut dst = Edit::new(&File::empty());
    let mut graft = Graft::new(file);

    // Pre-allocate destination sheet references so internal link annotations remap accurately.
    let sheet_refs: Vec<ObjRef> = (0..sheet_count).map(|_| dst.allocate()).collect();
    let mut target_page_map: HashMap<usize, ObjRef> = HashMap::with_capacity(selected.len());
    for (slot_idx, &src_page) in selected.iter().enumerate() {
        let sheet_idx = slot_idx / per_sheet;
        target_page_map
            .entry(src_page)
            .or_insert(sheet_refs[sheet_idx]);
    }

    let mut form_cache: HashMap<usize, PageFormObject> = HashMap::new();
    let mut pages_to_insert: Vec<(ObjRef, Dict)> = Vec::with_capacity(sheet_count);

    for (sheet_idx, chunk) in selected.chunks(per_sheet).enumerate() {
        let sheet_ref = sheet_refs[sheet_idx];
        let mut xobjects = Dict::new();
        let mut ops = String::new();
        let mut annots: Vec<Object> = Vec::new();
        let mut counter = 0_usize;

        for (cell_slot, &src_page) in chunk.iter().enumerate() {
            let (col, row) = cell_order[cell_slot];
            let form = cached_page_form(file, src_page, &mut dst, &mut graft, &mut form_cache)?;
            let cell_rect = grid_cell_rect(
                sheet_h,
                options.margin,
                options.gutter,
                cell_w,
                cell_h,
                col,
                row,
            );
            let placement = place_in_rect(
                form.width,
                form.height,
                cell_rect,
                ScaleMode::Fit,
                1.0,
                Anchor::Center,
                0.0,
                0.0,
            );

            let fm_name = fresh_name(&xobjects, "Fm", &mut counter);
            xobjects.insert(fm_name.clone(), form.object_ref.into());
            emit_do_form(&mut ops, &fm_name, placement, None);

            if let CellBorder::Solid { width, color } = options.border
                && width > 0.0
                && width.is_finite()
            {
                let placed_box =
                    placement.transform_rect(Rect::new(0.0, 0.0, form.width, form.height));
                emit_stroke_rect(&mut ops, placed_box, width, color);
            }

            for link in &form.links {
                let annot_dict =
                    link.to_annotation_dict(placement, Some(sheet_ref), Some(&target_page_map));
                let annot_ref = dst.add(annot_dict);
                annots.push(annot_ref.into());
            }
        }

        let page_dict = build_sheet_page(
            &mut dst,
            sheet_w,
            sheet_h,
            ops,
            xobjects,
            Dict::new(),
            annots,
        );
        pages_to_insert.push((sheet_ref, page_dict));
    }

    dst.insert_pages_as(0, pages_to_insert)?;
    Ok(dst.commit())
}

fn nup_cell_positions(cols: u32, rows: u32, order: NupReadingOrder) -> Vec<(u32, u32)> {
    let mut cells = Vec::with_capacity((cols * rows) as usize);
    match order {
        NupReadingOrder::LeftToRightTopToBottom => {
            for r in 0..rows {
                for c in 0..cols {
                    cells.push((c, r));
                }
            }
        }
        NupReadingOrder::RightToLeftTopToBottom => {
            for r in 0..rows {
                for c in (0..cols).rev() {
                    cells.push((c, r));
                }
            }
        }
        NupReadingOrder::TopToBottomLeftToRight => {
            for c in 0..cols {
                for r in 0..rows {
                    cells.push((c, r));
                }
            }
        }
        NupReadingOrder::TopToBottomRightToLeft => {
            for c in (0..cols).rev() {
                for r in 0..rows {
                    cells.push((c, r));
                }
            }
        }
    }
    cells
}

fn grid_cell_rect(
    sheet_h: f32,
    margin: f32,
    gutter: f32,
    cell_w: f32,
    cell_h: f32,
    col: u32,
    row: u32,
) -> Rect {
    let x0 = margin + col as f32 * (cell_w + gutter);
    let y1 = sheet_h - margin - row as f32 * (cell_h + gutter);
    let y0 = y1 - cell_h;
    Rect::new(x0, y0, x0 + cell_w, y1)
}

// =========================================================================
// E-02: Saddle-stitch and signature booklet imposition
// =========================================================================

/// Number of booklet pages placed on each side of a printed sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum BookletPagesPerSide {
    /// 2 pages per side (4 pages per physical sheet; standard saddle-stitch booklet).
    #[default]
    Two,
    /// 4 pages per side (8 pages per physical sheet; quarto fold signature).
    Four,
    /// 8 pages per side (16 pages per physical sheet; octavo fold signature).
    Eight,
}

impl BookletPagesPerSide {
    /// Pages placed per physical leaf (front + back).
    #[must_use]
    pub const fn pages_per_leaf(self) -> usize {
        match self {
            Self::Two => 4,
            Self::Four => 8,
            Self::Eight => 16,
        }
    }
}

/// Edge along which the folded booklet is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum BindingEdge {
    /// Spine on the left edge (standard left-to-right reading order).
    #[default]
    Left,
    /// Spine on the right edge (right-to-left reading order).
    Right,
    /// Spine on the top edge (top-fold / calendar layout).
    Top,
}

/// Optional printer guides drawn on imposed booklet sheets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum BookletMarks {
    /// Omit fold and crop guides.
    #[default]
    None,
    /// Draw dashed fold centerlines and corner trim crop marks.
    FoldAndCrop,
}

/// Options for [`booklet`] (saddle-stitch and multi-signature imposition).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BookletOptions {
    /// Pages imposed on each side of an output sheet (2-up, 4-up, or 8-up).
    pub pages_per_side: BookletPagesPerSide,
    /// Pages per signature (rounded up to a multiple of 4/8/16), or `None` for a single
    /// saddle-stitch signature covering the whole document.
    pub signature_size: Option<u32>,
    /// Binding edge of the finished booklet.
    pub binding: BindingEdge,
    /// Target physical sheet size.
    pub paper: PaperSize,
    /// Target sheet orientation (`Auto` picks landscape for Left/Right binding and portrait for
    /// Top binding in 2-up).
    pub orientation: SheetOrientation,
    /// Outer margin around the imposed grid in points (non-negative).
    pub margin: f32,
    /// Gutter spacing between booklet panels in points (non-negative).
    pub gutter: f32,
    /// Optional fold and trim crop guides.
    pub marks: BookletMarks,
    /// Zero-based source page indices to include, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

impl Default for BookletOptions {
    fn default() -> Self {
        Self {
            pages_per_side: BookletPagesPerSide::Two,
            signature_size: None,
            binding: BindingEdge::Left,
            paper: PaperSize::A4,
            orientation: SheetOrientation::Auto,
            margin: 12.0,
            gutter: 0.0,
            marks: BookletMarks::None,
            pages: None,
        }
    }
}

/// One placed slot on a booklet sheet side.
#[derive(Debug, Clone, Copy)]
struct BookletSlot {
    col: u32,
    row: u32,
    source_page: Option<usize>,
    rotate_180: bool,
}

/// Imposes source pages into a saddle-stitch or multi-signature printable booklet, padding with
/// trailing blank pages to a multiple of 4, 8, or 16 pages per signature.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] for invalid margins, gutters, signature size (`0`), or
/// paper size; or [`ProtectError::Syntax`] if a selected page index is out of range.
pub fn booklet(file: &File, options: &BookletOptions) -> Result<File, ProtectError> {
    if !options.margin.is_finite() || options.margin < 0.0 {
        return Err(ProtectError::InvalidInput(
            "booklet margin must be a finite non-negative number",
        ));
    }
    if !options.gutter.is_finite() || options.gutter < 0.0 {
        return Err(ProtectError::InvalidInput(
            "booklet gutter must be a finite non-negative number",
        ));
    }
    if options.signature_size == Some(0) {
        return Err(ProtectError::InvalidInput(
            "booklet signature size must be at least 1",
        ));
    }

    let selected = read::page_list(file, options.pages.as_deref())?;
    if selected.is_empty() {
        return Ok(File::empty());
    }

    let leaf_unit = options.pages_per_side.pages_per_leaf();
    let (cols, rows) = match (options.pages_per_side, options.binding) {
        (BookletPagesPerSide::Two, BindingEdge::Top) => (1_u32, 2_u32),
        (BookletPagesPerSide::Two, _) => (2_u32, 1_u32),
        (BookletPagesPerSide::Four, _) => (2_u32, 2_u32),
        (BookletPagesPerSide::Eight, _) => (4_u32, 2_u32),
    };

    let effective_orientation = match options.orientation {
        SheetOrientation::Auto => match (options.pages_per_side, options.binding) {
            (BookletPagesPerSide::Two, BindingEdge::Top) | (BookletPagesPerSide::Four, _) => {
                SheetOrientation::Portrait
            }
            _ => SheetOrientation::Landscape,
        },
        explicit => explicit,
    };
    let (base_w, base_h) = options.paper.validated_dimensions()?;
    let (sheet_w, sheet_h) = apply_orientation(base_w, base_h, effective_orientation);

    let cell_w =
        (sheet_w - 2.0 * options.margin - (cols - 1) as f32 * options.gutter) / cols as f32;
    let cell_h =
        (sheet_h - 2.0 * options.margin - (rows - 1) as f32 * options.gutter) / rows as f32;
    if cell_w <= 0.0 || cell_h <= 0.0 {
        return Err(ProtectError::InvalidInput(
            "booklet margins and gutter exceed sheet dimensions",
        ));
    }

    // Partition selected pages into signatures padded to a multiple of `leaf_unit`.
    let sig_len = match options.signature_size {
        Some(raw) => {
            let n = usize::try_from(raw)
                .map_err(|_| ProtectError::LimitExceeded("booklet signature size"))?;
            n.div_ceil(leaf_unit) * leaf_unit
        }
        None => selected.len().div_ceil(leaf_unit) * leaf_unit,
    };

    let mut sheet_sides: Vec<Vec<BookletSlot>> = Vec::new();
    for chunk in selected.chunks(sig_len) {
        let padded_len = chunk.len().div_ceil(leaf_unit) * leaf_unit;
        let padded: Vec<Option<usize>> = chunk
            .iter()
            .copied()
            .map(Some)
            .chain(std::iter::repeat_n(None, padded_len - chunk.len()))
            .collect();
        emit_signature_sides(
            &padded,
            options.pages_per_side,
            options.binding,
            &mut sheet_sides,
        );
    }

    if sheet_sides.len() > MAX_OUTPUT_PAGES {
        return Err(ProtectError::LimitExceeded("booklet output sheet count"));
    }

    let mut dst = Edit::new(&File::empty());
    let mut graft = Graft::new(file);
    let sheet_refs: Vec<ObjRef> = (0..sheet_sides.len()).map(|_| dst.allocate()).collect();

    let mut target_page_map: HashMap<usize, ObjRef> = HashMap::new();
    for (side_idx, slots) in sheet_sides.iter().enumerate() {
        for slot in slots {
            if let Some(src_page) = slot.source_page {
                target_page_map
                    .entry(src_page)
                    .or_insert(sheet_refs[side_idx]);
            }
        }
    }

    let mut form_cache: HashMap<usize, PageFormObject> = HashMap::new();
    let mut pages_to_insert: Vec<(ObjRef, Dict)> = Vec::with_capacity(sheet_sides.len());

    for (side_idx, slots) in sheet_sides.into_iter().enumerate() {
        let sheet_ref = sheet_refs[side_idx];
        let mut xobjects = Dict::new();
        let mut ops = String::new();
        let mut annots: Vec<Object> = Vec::new();
        let mut counter = 0_usize;

        for slot in slots {
            let Some(src_page) = slot.source_page else {
                continue;
            };
            let form = cached_page_form(file, src_page, &mut dst, &mut graft, &mut form_cache)?;
            let cell_rect = grid_cell_rect(
                sheet_h,
                options.margin,
                options.gutter,
                cell_w,
                cell_h,
                slot.col,
                slot.row,
            );
            let mut placement = place_in_rect(
                form.width,
                form.height,
                cell_rect,
                ScaleMode::Fit,
                1.0,
                Anchor::Center,
                0.0,
                0.0,
            );
            if slot.rotate_180 {
                let cx = (cell_rect.x0 + cell_rect.x1) * 0.5;
                let cy = (cell_rect.y0 + cell_rect.y1) * 0.5;
                placement = placement
                    .concat(Matrix::translate(-cx, -cy))
                    .concat(Matrix::rotate(180.0))
                    .concat(Matrix::translate(cx, cy));
            }

            let fm_name = fresh_name(&xobjects, "Fm", &mut counter);
            xobjects.insert(fm_name.clone(), form.object_ref.into());
            emit_do_form(&mut ops, &fm_name, placement, None);

            for link in &form.links {
                let annot_dict =
                    link.to_annotation_dict(placement, Some(sheet_ref), Some(&target_page_map));
                let annot_ref = dst.add(annot_dict);
                annots.push(annot_ref.into());
            }
        }

        if options.marks == BookletMarks::FoldAndCrop {
            emit_booklet_guides(&mut ops, sheet_w, sheet_h, options.margin, cols, rows);
        }

        let page_dict = build_sheet_page(
            &mut dst,
            sheet_w,
            sheet_h,
            ops,
            xobjects,
            Dict::new(),
            annots,
        );
        pages_to_insert.push((sheet_ref, page_dict));
    }

    dst.insert_pages_as(0, pages_to_insert)?;
    Ok(dst.commit())
}

fn emit_signature_sides(
    sig: &[Option<usize>],
    per_side: BookletPagesPerSide,
    binding: BindingEdge,
    out: &mut Vec<Vec<BookletSlot>>,
) {
    let s = sig.len();
    let rtl = binding == BindingEdge::Right;
    match per_side {
        BookletPagesPerSide::Two => {
            let leaves = s / 4;
            for k in 0..leaves {
                let a0 = sig[2 * k];
                let a1 = sig[2 * k + 1];
                let b0 = sig[s - 1 - 2 * k];
                let b1 = sig[s - 2 - 2 * k];

                match binding {
                    BindingEdge::Top => {
                        out.push(vec![
                            BookletSlot {
                                col: 0,
                                row: 0,
                                source_page: b0,
                                rotate_180: true,
                            },
                            BookletSlot {
                                col: 0,
                                row: 1,
                                source_page: a0,
                                rotate_180: false,
                            },
                        ]);
                        out.push(vec![
                            BookletSlot {
                                col: 0,
                                row: 0,
                                source_page: a1,
                                rotate_180: true,
                            },
                            BookletSlot {
                                col: 0,
                                row: 1,
                                source_page: b1,
                                rotate_180: false,
                            },
                        ]);
                    }
                    BindingEdge::Left => {
                        out.push(vec![
                            BookletSlot {
                                col: 0,
                                row: 0,
                                source_page: b0,
                                rotate_180: false,
                            },
                            BookletSlot {
                                col: 1,
                                row: 0,
                                source_page: a0,
                                rotate_180: false,
                            },
                        ]);
                        out.push(vec![
                            BookletSlot {
                                col: 0,
                                row: 0,
                                source_page: a1,
                                rotate_180: false,
                            },
                            BookletSlot {
                                col: 1,
                                row: 0,
                                source_page: b1,
                                rotate_180: false,
                            },
                        ]);
                    }
                    BindingEdge::Right => {
                        out.push(vec![
                            BookletSlot {
                                col: 0,
                                row: 0,
                                source_page: a0,
                                rotate_180: false,
                            },
                            BookletSlot {
                                col: 1,
                                row: 0,
                                source_page: b0,
                                rotate_180: false,
                            },
                        ]);
                        out.push(vec![
                            BookletSlot {
                                col: 0,
                                row: 0,
                                source_page: b1,
                                rotate_180: false,
                            },
                            BookletSlot {
                                col: 1,
                                row: 0,
                                source_page: a1,
                                rotate_180: false,
                            },
                        ]);
                    }
                }
            }
        }
        BookletPagesPerSide::Four => {
            let leaves = s / 8;
            for k in 0..leaves {
                let a0 = sig[4 * k];
                let a1 = sig[4 * k + 1];
                let a2 = sig[4 * k + 2];
                let a3 = sig[4 * k + 3];
                let b0 = sig[s - 1 - 4 * k];
                let b1 = sig[s - 2 - 4 * k];
                let b2 = sig[s - 3 - 4 * k];
                let b3 = sig[s - 4 - 4 * k];

                let map_col = |c: u32| if rtl { 1 - c } else { c };
                // Front side: top row rotated 180 deg [b3, a3], bottom row upright [b0, a0].
                out.push(vec![
                    BookletSlot {
                        col: map_col(0),
                        row: 0,
                        source_page: b3,
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 0,
                        source_page: a3,
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(0),
                        row: 1,
                        source_page: b0,
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 1,
                        source_page: a0,
                        rotate_180: false,
                    },
                ]);
                // Back side: top row rotated 180 deg [a2, b2], bottom row upright [a1, b1].
                out.push(vec![
                    BookletSlot {
                        col: map_col(0),
                        row: 0,
                        source_page: a2,
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 0,
                        source_page: b2,
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(0),
                        row: 1,
                        source_page: a1,
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 1,
                        source_page: b1,
                        rotate_180: false,
                    },
                ]);
            }
        }
        BookletPagesPerSide::Eight => {
            let leaves = s / 16;
            for k in 0..leaves {
                let a: [Option<usize>; 8] = std::array::from_fn(|i| sig[8 * k + i]);
                let b: [Option<usize>; 8] = std::array::from_fn(|i| sig[s - 1 - 8 * k - i]);

                let map_col = |c: u32| if rtl { 3 - c } else { c };
                // Commercial 16-page octavo outer forme (front):
                // Top (rot 180): [a4, b4, b7, a7]; Bottom (upright): [a3, b3, b0, a0].
                out.push(vec![
                    BookletSlot {
                        col: map_col(0),
                        row: 0,
                        source_page: a[4],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 0,
                        source_page: b[4],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(2),
                        row: 0,
                        source_page: b[7],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(3),
                        row: 0,
                        source_page: a[7],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(0),
                        row: 1,
                        source_page: a[3],
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 1,
                        source_page: b[3],
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(2),
                        row: 1,
                        source_page: b[0],
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(3),
                        row: 1,
                        source_page: a[0],
                        rotate_180: false,
                    },
                ]);
                // Commercial 16-page octavo inner forme (back):
                // Top (rot 180): [a6, b6, b5, a5]; Bottom (upright): [a1, b1, b2, a2].
                out.push(vec![
                    BookletSlot {
                        col: map_col(0),
                        row: 0,
                        source_page: a[6],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 0,
                        source_page: b[6],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(2),
                        row: 0,
                        source_page: b[5],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(3),
                        row: 0,
                        source_page: a[5],
                        rotate_180: true,
                    },
                    BookletSlot {
                        col: map_col(0),
                        row: 1,
                        source_page: a[1],
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(1),
                        row: 1,
                        source_page: b[1],
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(2),
                        row: 1,
                        source_page: b[2],
                        rotate_180: false,
                    },
                    BookletSlot {
                        col: map_col(3),
                        row: 1,
                        source_page: a[2],
                        rotate_180: false,
                    },
                ]);
            }
        }
    }
}

fn emit_booklet_guides(
    ops: &mut String,
    sheet_w: f32,
    sheet_h: f32,
    margin: f32,
    cols: u32,
    rows: u32,
) {
    let n = format_real_f32;
    let tick = margin.clamp(4.0, 10.0);
    ops.push_str("q\n0.4 w 0.4 0.4 0.4 RG\n");
    // Dashed fold lines between columns and rows.
    ops.push_str("[3 3] 0 d\n");
    for c in 1..cols {
        let x = margin + (sheet_w - 2.0 * margin) * (c as f32 / cols as f32);
        let _ = writeln!(ops, "{} 0 m {} {} l S", n(x), n(x), n(sheet_h));
    }
    for r in 1..rows {
        let y = margin + (sheet_h - 2.0 * margin) * (r as f32 / rows as f32);
        let _ = writeln!(ops, "0 {} m {} {} l S", n(y), n(sheet_w), n(y));
    }
    // Solid corner trim crop marks.
    ops.push_str("[] 0 d\n");
    let x0 = margin;
    let y0 = margin;
    let x1 = sheet_w - margin;
    let y1 = sheet_h - margin;
    let corners = [
        (x0, y0, -tick, 0.0, 0.0, -tick),
        (x1, y0, tick, 0.0, 0.0, -tick),
        (x0, y1, -tick, 0.0, 0.0, tick),
        (x1, y1, tick, 0.0, 0.0, tick),
    ];
    for (cx, cy, dx1, dy1, dx2, dy2) in corners {
        let _ = writeln!(
            ops,
            "{} {} m {} {} l {} {} m {} {} l S",
            n(cx),
            n(cy),
            n(cx + dx1),
            n(cy + dy1),
            n(cx),
            n(cy),
            n(cx + dx2),
            n(cy + dy2),
        );
    }
    ops.push_str("Q\n");
}

// =========================================================================
// E-03: Overlay and Underlay composition
// =========================================================================

/// How pages from the overlay/underlay document map onto pages of the base document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum OverlayMode {
    /// Repeat page 0 of `stamp_doc` across every selected base page.
    RepeatFirst,
    /// Repeat the last page of `stamp_doc` across every selected base page.
    RepeatLast,
    /// Cycle through all pages of `stamp_doc` (`idx % stamp_doc.page_count()`).
    #[default]
    Cycle,
    /// Pair pages 1:1 and repeat the last page of `stamp_doc` for any extra base pages.
    MatchOrLast,
    /// Pair pages 1:1 and leave extra base pages unmodified once `stamp_doc` runs out.
    MatchOnly,
}

/// Options for [`overlay`] and [`underlay`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct OverlayOptions {
    /// Page mapping mode between `base` and `stamp_doc`.
    pub mode: OverlayMode,
    /// How each `stamp_doc` page is scaled into the target base page.
    pub scale: ScaleMode,
    /// Additional uniform scale multiplier applied on top of [`Self::scale`] (default `1.0`).
    pub scale_factor: f32,
    /// Anchor position on the base page.
    pub anchor: Anchor,
    /// Horizontal offset from [`Self::anchor`] in points (default `0.0`).
    pub offset_x: f32,
    /// Vertical offset from [`Self::anchor`] in points (default `0.0`).
    pub offset_y: f32,
    /// Opacity in `0.0..=1.0` (default `1.0`).
    pub opacity: f32,
    /// Zero-based base page indices to modify, or `None` for all base pages.
    pub pages: Option<Vec<usize>>,
}

impl Default for OverlayOptions {
    fn default() -> Self {
        Self {
            mode: OverlayMode::Cycle,
            scale: ScaleMode::Fit,
            scale_factor: 1.0,
            anchor: Anchor::Center,
            offset_x: 0.0,
            offset_y: 0.0,
            opacity: 1.0,
            pages: None,
        }
    }
}

/// Overlays pages from `stamp_doc` on top of pages of `base` (foreground).
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `stamp_doc` has no pages or numeric options are
/// invalid, or [`ProtectError::Syntax`] if a selected base page index is out of range.
pub fn overlay(
    base: &File,
    stamp_doc: &File,
    options: &OverlayOptions,
) -> Result<File, ProtectError> {
    compose_overlay(base, stamp_doc, options, StampLayer::Foreground)
}

/// Underlays pages from `stamp_doc` behind pages of `base` (background).
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `stamp_doc` has no pages or numeric options are
/// invalid, or [`ProtectError::Syntax`] if a selected base page index is out of range.
pub fn underlay(
    base: &File,
    stamp_doc: &File,
    options: &OverlayOptions,
) -> Result<File, ProtectError> {
    compose_overlay(base, stamp_doc, options, StampLayer::Background)
}

fn compose_overlay(
    base: &File,
    stamp_doc: &File,
    options: &OverlayOptions,
    layer: StampLayer,
) -> Result<File, ProtectError> {
    let stamp_count = stamp_doc.page_count();
    if stamp_count == 0 {
        return Err(ProtectError::InvalidInput("overlay document has no pages"));
    }
    if !options.scale_factor.is_finite() || options.scale_factor <= 0.0 {
        return Err(ProtectError::InvalidInput(
            "overlay scale_factor must be a finite positive number",
        ));
    }
    if !options.opacity.is_finite() || !(0.0..=1.0).contains(&options.opacity) {
        return Err(ProtectError::InvalidInput(
            "overlay opacity must be in 0.0..=1.0",
        ));
    }
    if !options.offset_x.is_finite() || !options.offset_y.is_finite() {
        return Err(ProtectError::InvalidInput(
            "overlay offsets must be finite numbers",
        ));
    }

    let selected = read::page_list(base, options.pages.as_deref())?;
    if selected.is_empty() {
        return Ok(base.clone());
    }

    let mut edit = Edit::new(base);
    let mut graft = Graft::new(stamp_doc);
    let mut form_cache: HashMap<usize, PageFormObject> = HashMap::new();
    let gs_ref = (options.opacity < 1.0).then(|| add_opacity_gstate(&mut edit, options.opacity));

    for (seq_idx, &base_page_idx) in selected.iter().enumerate() {
        let Some(stamp_page_idx) = pick_overlay_page(seq_idx, stamp_count, options.mode) else {
            continue;
        };
        let form = cached_page_form(
            stamp_doc,
            stamp_page_idx,
            &mut edit,
            &mut graft,
            &mut form_cache,
        )?;
        if options.opacity < 1.0 {
            ensure_form_transparency_group(&mut edit, form.object_ref)?;
        }

        let snapshot = edit.file().clone();
        let page = snapshot.page(base_page_idx)?;
        let Some(page_id) = page.id() else {
            return Err(ProtectError::Unsupported(
                "overlaying onto a page stored inline in the page tree",
            ));
        };

        let base_geom = page.geometry(&snapshot);
        let (base_w, base_h) = base_geom.size();
        let base_upright = upright_matrix_for_geometry(&base_geom);
        let upright_to_pdf = base_upright.invert().unwrap_or(Matrix::IDENTITY);

        let upright_place = place_in_rect(
            form.width,
            form.height,
            Rect::new(0.0, 0.0, base_w, base_h),
            options.scale,
            options.scale_factor,
            options.anchor,
            options.offset_x,
            options.offset_y,
        );
        let pdf_place = upright_place.concat(upright_to_pdf);

        let mut resources = Dict::clone(&read::page_resources(&snapshot, &page));
        let mut xobjects = read::dict(&snapshot, &resources, "XObject");
        let mut ext_gstates = read::dict(&snapshot, &resources, "ExtGState");
        let mut counter = 0_usize;

        let fm_name = fresh_name(&xobjects, "RuOvl", &mut counter);
        xobjects.insert(fm_name.clone(), form.object_ref.into());

        let gs_name = gs_ref.map(|gref| {
            let name = fresh_name(&ext_gstates, "RuOvlGS", &mut counter);
            ext_gstates.insert(name.clone(), gref.into());
            name
        });

        let mut draw_ops = String::new();
        emit_do_form(&mut draw_ops, &fm_name, pdf_place, gs_name.as_ref());

        let existing = read::page_content(&snapshot, &page)?;
        let mut combined = Vec::with_capacity(existing.len() + draw_ops.len() + 12);
        match layer {
            StampLayer::Background => {
                combined.extend_from_slice(draw_ops.as_bytes());
                if !existing.is_empty() {
                    combined.extend_from_slice(b"q\n");
                    combined.extend_from_slice(&existing);
                    combined.extend_from_slice(b"\nQ\n");
                }
            }
            StampLayer::Foreground => {
                if !existing.is_empty() {
                    combined.extend_from_slice(b"q\n");
                    combined.extend_from_slice(&existing);
                    combined.extend_from_slice(b"\nQ\n");
                }
                combined.extend_from_slice(draw_ops.as_bytes());
            }
        }

        let mut cdict = Dict::new();
        cdict.set("Filter", Object::name("FlateDecode"));
        let new_contents = edit.add(Stream::new(cdict, encode_flate(&combined, FLATE_LEVEL)));

        resources.set("XObject", xobjects);
        if !ext_gstates.is_empty() {
            resources.set("ExtGState", ext_gstates);
        }

        let mut annots = read::array(&snapshot, page.dict(), "Annots");
        for link in &form.links {
            let annot_dict = link.to_annotation_dict(pdf_place, Some(page_id), None);
            let annot_ref = edit.add(annot_dict);
            annots.push(annot_ref.into());
        }

        edit.update_dict(page_id, |dict| {
            dict.set("Contents", new_contents);
            dict.set("Resources", resources);
            if !annots.is_empty() {
                dict.set("Annots", annots);
            }
        })?;
    }

    Ok(edit.commit())
}

fn pick_overlay_page(seq_idx: usize, stamp_count: usize, mode: OverlayMode) -> Option<usize> {
    if stamp_count == 0 {
        return None;
    }
    match mode {
        OverlayMode::RepeatFirst => Some(0),
        OverlayMode::RepeatLast => Some(stamp_count - 1),
        OverlayMode::Cycle => Some(seq_idx % stamp_count),
        OverlayMode::MatchOrLast => Some(seq_idx.min(stamp_count - 1)),
        OverlayMode::MatchOnly => (seq_idx < stamp_count).then_some(seq_idx),
    }
}

// =========================================================================
// E-05: Removable Stamps & Watermarks
// =========================================================================

/// Unique identifier for a removable stamp recorded in `/Artifact` and `/PieceInfo`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StampId(pub String);

impl StampId {
    /// Creates a new stamp identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StampId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Category of a removable stamp stored in `/PieceInfo` `/RuPdfStamps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum StampKind {
    /// General text, image, or PDF watermark/stamp.
    #[default]
    Stamp,
    /// Running header or footer added via [`apply_header_footer`].
    HeaderFooter,
    /// Sequential Bates numbering stamp.
    Bates,
}

impl StampKind {
    const fn pdf_name(self) -> &'static str {
        match self {
            Self::Stamp => "Stamp",
            Self::HeaderFooter => "HeaderFooter",
            Self::Bates => "Bates",
        }
    }

    fn from_pdf_name(name: &str) -> Self {
        match name {
            "HeaderFooter" => Self::HeaderFooter,
            "Bates" => Self::Bates,
            _ => Self::Stamp,
        }
    }

    const fn id_prefix(self) -> &'static str {
        match self {
            Self::Stamp => "stamp",
            Self::HeaderFooter => "header-footer",
            Self::Bates => "bates",
        }
    }
}

/// Visual content placed by [`apply_stamp`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum StampContent {
    /// Single- or multi-line text rendered in standard `Helvetica`.
    Text {
        /// Text string to draw (supports `\n` line breaks).
        text: String,
        /// Font size in points.
        font_size: f32,
        /// RGB fill color components in `0.0..=1.0`.
        color: [f32; 3],
        /// Counter-clockwise rotation angle in degrees.
        rotation_deg: f32,
    },
    /// Encoded raster image bytes (PNG, JPEG, TIFF, `WebP`, BMP, etc.) or raw 8-bit RGB/RGBA/Gray
    /// pixels when `width` and `height` are specified.
    Image {
        /// Encoded image file bytes or raw pixel bytes.
        data: Vec<u8>,
        /// Pixel width hint for raw pixel data (`0` auto-detects encoded image headers).
        width: u32,
        /// Pixel height hint for raw pixel data (`0` auto-detects encoded image headers).
        height: u32,
    },
    /// A single page imported from another PDF [`File`].
    PdfPage {
        /// Source PDF file.
        file: File,
        /// Zero-based page index within `file`.
        page: usize,
    },
}

impl StampContent {
    /// Creates a text stamp content specification.
    #[must_use]
    pub fn text(
        text: impl Into<String>,
        font_size: f32,
        color: [f32; 3],
        rotation_deg: f32,
    ) -> Self {
        Self::Text {
            text: text.into(),
            font_size,
            color,
            rotation_deg,
        }
    }

    /// Creates an encoded-image stamp content specification (PNG, JPEG, TIFF, `WebP`, etc.).
    #[must_use]
    pub fn encoded_image(data: Vec<u8>) -> Self {
        Self::Image {
            data,
            width: 0,
            height: 0,
        }
    }

    /// Creates a PDF-page stamp content specification.
    #[must_use]
    pub const fn pdf_page(file: File, page: usize) -> Self {
        Self::PdfPage { file, page }
    }
}

/// Whether a removable stamp is drawn in front of or behind original page content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum StampLayer {
    /// Drawn on top of existing page content.
    #[default]
    Foreground,
    /// Drawn behind existing page content.
    Background,
}

impl StampLayer {
    const fn pdf_name(self) -> &'static str {
        match self {
            Self::Foreground => "Foreground",
            Self::Background => "Background",
        }
    }

    fn from_pdf_name(name: &str) -> Self {
        match name {
            "Background" => Self::Background,
            _ => Self::Foreground,
        }
    }
}

/// Geometry, opacity, scale, and page selection for [`apply_stamp`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct StampPlacement {
    /// Anchor position on each target page.
    pub anchor: Anchor,
    /// Horizontal offset from [`Self::anchor`] in points.
    pub offset_x: f32,
    /// Vertical offset from [`Self::anchor`] in points.
    pub offset_y: f32,
    /// Opacity in `0.0..=1.0` (default `1.0`).
    pub opacity: f32,
    /// Uniform scale factor (default `1.0`).
    pub scale: f32,
    /// Zero-based page indices to stamp, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

impl Default for StampPlacement {
    fn default() -> Self {
        Self {
            anchor: Anchor::Center,
            offset_x: 0.0,
            offset_y: 0.0,
            opacity: 1.0,
            scale: 1.0,
            pages: None,
        }
    }
}

/// Complete options for [`apply_stamp`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StampOptions {
    /// Visual content of the stamp.
    pub content: StampContent,
    /// Whether to draw the stamp above or behind original page content.
    pub layer: StampLayer,
    /// Placement, opacity, scale, and page selection.
    pub placement: StampPlacement,
    /// Category recorded in `/PieceInfo` `/RuPdfStamps`.
    pub kind: StampKind,
    /// Optional explicit stamp identifier; assigned deterministically if `None`.
    pub id: Option<StampId>,
}

impl StampOptions {
    /// Creates foreground stamp options for `content` with default placement.
    #[must_use]
    pub fn new(content: StampContent) -> Self {
        Self {
            content,
            layer: StampLayer::Foreground,
            placement: StampPlacement::default(),
            kind: StampKind::Stamp,
            id: None,
        }
    }
}

/// Metadata describing a removable stamp present in a PDF document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StampInfo {
    /// Unique identifier of this stamp.
    pub id: StampId,
    /// Category of the stamp.
    pub kind: StampKind,
    /// Layer on which the stamp was drawn.
    pub layer: StampLayer,
    /// Zero-based page indices where this stamp appears.
    pub pages: Vec<usize>,
    /// Optional human-readable preview label.
    pub label: Option<String>,
}

/// Filter selecting which removable stamps [`remove_stamps`] strips from a document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StampFilter {
    /// Remove every `RuPDF`-managed stamp from the document.
    All,
    /// Remove only the stamp with this exact [`StampId`].
    ById(StampId),
    /// Remove all stamps of a given [`StampKind`].
    ByKind(StampKind),
}

/// Applies a removable stamp or watermark to `file` and returns `(new_file, stamp_id)`.
///
/// Each stamped page wraps its drawing operations inside an `/Artifact` marked-content block
/// carrying `/RuPdfStampId` and records an entry in page `/PieceInfo` `/RuPdfStamps`, leaving
/// original page content streams untouched so [`remove_stamps`] restores the exact original page
/// appearance.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] for invalid opacity, scale, font size, or image data,
/// [`ProtectError::Codec`] if an image fails to decode, or [`ProtectError::Syntax`] if a page
/// index is out of range.
pub fn apply_stamp(file: &File, options: &StampOptions) -> Result<(File, StampId), ProtectError> {
    validate_stamp_placement(&options.placement)?;
    let selected = read::page_list(file, options.placement.pages.as_deref())?;
    let stamp_id = resolve_stamp_id(file, options.id.as_ref(), options.kind)?;
    if selected.is_empty() {
        return Ok((file.clone(), stamp_id));
    }

    let mut edit = Edit::new(file);
    let (form_ref, form_w, form_h, rotation_deg, label) =
        build_stamp_content_form(&mut edit, &options.content)?;
    if options.placement.opacity < 1.0 {
        ensure_form_transparency_group(&mut edit, form_ref)?;
    }
    let gs_ref = (options.placement.opacity < 1.0)
        .then(|| add_opacity_gstate(&mut edit, options.placement.opacity));

    for &page_index in &selected {
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(ProtectError::Unsupported(
                "stamping a page stored inline in the page tree",
            ));
        };
        let geom = page.geometry(&snapshot);
        let (page_w, page_h) = geom.size();
        let upright_to_pdf = upright_matrix_for_geometry(&geom)
            .invert()
            .unwrap_or(Matrix::IDENTITY);

        let upright_place = place_rotated_in_page(
            form_w,
            form_h,
            page_w,
            page_h,
            options.placement.scale,
            rotation_deg,
            options.placement.anchor,
            options.placement.offset_x,
            options.placement.offset_y,
        );
        let pdf_place = upright_place.concat(upright_to_pdf);

        attach_removable_stamp_to_page(
            &mut edit,
            &snapshot,
            &page,
            page_id,
            &PageStampPayload {
                stamp_id: &stamp_id,
                kind: options.kind,
                layer: options.layer,
                form_ref,
                pdf_place,
                gs_ref,
                label: label.as_deref(),
            },
        )?;
    }

    Ok((edit.commit(), stamp_id))
}

/// Lists all removable `RuPDF` stamps recorded across the pages of `file`.
#[must_use]
pub fn list_stamps(file: &File) -> Vec<StampInfo> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, StampInfo> = HashMap::new();

    for page_idx in 0..file.page_count() {
        let Ok(page) = file.page(page_idx) else {
            continue;
        };
        let mut found_on_page: HashSet<String> = HashSet::new();

        // 1. Primary source: page `/PieceInfo /RuPdfStamps /Private /Stamps`.
        for entry in read_piece_info_stamps(file, page.dict()) {
            let Some(id_str) = read::text(file, &entry, "Id").filter(|s| !s.is_empty()) else {
                continue;
            };
            let kind = read::name(file, &entry, "Kind")
                .map_or(StampKind::Stamp, |n| StampKind::from_pdf_name(&n));
            let layer = read::name(file, &entry, "Layer")
                .map_or(StampLayer::Foreground, |n| StampLayer::from_pdf_name(&n));
            let label = read::text(file, &entry, "Label").filter(|s| !s.is_empty());

            found_on_page.insert(id_str.clone());
            let info = by_id.entry(id_str.clone()).or_insert_with(|| {
                order.push(id_str.clone());
                StampInfo {
                    id: StampId(id_str),
                    kind,
                    layer,
                    pages: Vec::new(),
                    label: label.clone(),
                }
            });
            if !info.pages.contains(&page_idx) {
                info.pages.push(page_idx);
            }
            if info.label.is_none() && label.is_some() {
                info.label = label;
            }
        }

        // 2. Fallback scan: `/Artifact << ... /RuPdfStampId (...) >> BDC` in content streams.
        if let Ok(content) = read::page_content(file, &page) {
            let resources = read::page_resources(file, &page);
            for op in OperationParser::new(&content, MAX_OP_DEPTH) {
                if let Operation::BeginMarked { tag, properties } = op
                    && let Some(id_str) =
                        extract_marker_id(file, &resources, &tag, properties.as_ref(), STAMP_ID_KEY)
                    && found_on_page.insert(id_str.clone())
                {
                    let info = by_id.entry(id_str.clone()).or_insert_with(|| {
                        order.push(id_str.clone());
                        StampInfo {
                            id: StampId(id_str),
                            kind: StampKind::Stamp,
                            layer: StampLayer::Foreground,
                            pages: Vec::new(),
                            label: None,
                        }
                    });
                    if !info.pages.contains(&page_idx) {
                        info.pages.push(page_idx);
                    }
                }
            }
        }
    }

    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect()
}

/// Removes matching removable stamps from `file`, stripping their marked-content blocks,
/// `/PieceInfo` `/RuPdfStamps` entries, and unreferenced stamp `XObject` / `ExtGState` resources.
///
/// Returns `(new_file, removed_count)`, where `removed_count` is the number of page-level stamp
/// instances removed. Original page content streams remain untouched so the rendered page matches
/// the unstamped original exactly.
///
/// # Errors
///
/// Returns [`ProtectError::Syntax`] or [`ProtectError::Unsupported`] if a modified page is stored
/// inline in the page tree.
pub fn remove_stamps(file: &File, filter: StampFilter) -> Result<(File, usize), ProtectError> {
    let all_info = list_stamps(file);
    let target_ids: HashSet<String> = all_info
        .iter()
        .filter(|info| stamp_matches_filter(info, &filter))
        .map(|info| info.id.0.clone())
        .collect();

    if target_ids.is_empty() {
        return Ok((file.clone(), 0));
    }

    let mut edit = Edit::new(file);
    let mut removed_instances = 0_usize;
    let mut candidate_orphan_objs: Vec<ObjRef> = Vec::new();

    for page_idx in 0..file.page_count() {
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_idx)?;
        let Some(page_id) = page.id() else {
            continue;
        };

        // 1. Inspect `/PieceInfo /RuPdfStamps` entries on this page.
        let piece_entries = read_piece_info_stamps(&snapshot, page.dict());
        let mut kept_piece: Vec<Dict> = Vec::with_capacity(piece_entries.len());
        let mut removed_xobj_names: HashSet<Name> = HashSet::new();
        let mut removed_gs_names: HashSet<Name> = HashSet::new();
        let mut page_removed_piece = 0_usize;

        for entry in piece_entries {
            let id_str = read::text(&snapshot, &entry, "Id").unwrap_or_default();
            if target_ids.contains(&id_str) {
                page_removed_piece += 1;
                if let Some(xn) = read::name(&snapshot, &entry, "XObject") {
                    removed_xobj_names.insert(Name::new(xn));
                }
                if let Some(gn) = read::name(&snapshot, &entry, "ExtGState") {
                    removed_gs_names.insert(Name::new(gn));
                }
            } else {
                kept_piece.push(entry);
            }
        }

        // 2. Strip matching stamp & guard streams/blocks from `/Contents`.
        let resources = read::page_resources(&snapshot, &page);
        let (contents_changed, new_contents, dropped_streams, stripped_from_content) =
            strip_stamp_contents(&snapshot, &mut edit, &page, &resources, &target_ids)?;

        if page_removed_piece == 0 && !contents_changed {
            continue;
        }
        removed_instances += page_removed_piece.max(stripped_from_content);
        candidate_orphan_objs.extend(dropped_streams);

        // 3. Remove unreferenced stamp `/XObject` and `/ExtGState` entries from page `/Resources`.
        let mut res_dict = Dict::clone(&resources);
        let mut resources_changed = false;
        if !removed_xobj_names.is_empty() {
            let mut xobjs = read::dict(&snapshot, &res_dict, "XObject");
            let mut changed = false;
            for name in &removed_xobj_names {
                if let Some(old_val) = xobjs.remove(&name.to_text()) {
                    changed = true;
                    if let Some(r) = old_val.as_reference() {
                        candidate_orphan_objs.push(r);
                    }
                }
            }
            if changed {
                resources_changed = true;
                if xobjs.is_empty() {
                    res_dict.remove("XObject");
                } else {
                    res_dict.set("XObject", xobjs);
                }
            }
        }
        if !removed_gs_names.is_empty() {
            let mut gstates = read::dict(&snapshot, &res_dict, "ExtGState");
            let mut changed = false;
            for name in &removed_gs_names {
                if let Some(old_val) = gstates.remove(&name.to_text()) {
                    changed = true;
                    if let Some(r) = old_val.as_reference() {
                        candidate_orphan_objs.push(r);
                    }
                }
            }
            if changed {
                resources_changed = true;
                if gstates.is_empty() {
                    res_dict.remove("ExtGState");
                } else {
                    res_dict.set("ExtGState", gstates);
                }
            }
        }

        // 4. Update `/PieceInfo`.
        let mut piece_info = read::dict(&snapshot, page.dict(), "PieceInfo");
        if kept_piece.is_empty() {
            piece_info.remove(PIECE_INFO_APP);
        } else {
            piece_info.set(PIECE_INFO_APP, build_piece_info_app_dict(kept_piece));
        }

        // 5. Commit updates onto the page dictionary.
        edit.update_dict(page_id, |dict| {
            if contents_changed {
                match new_contents {
                    None => {
                        dict.remove("Contents");
                    }
                    Some(obj) => {
                        dict.set("Contents", obj);
                    }
                }
            }
            if resources_changed {
                if res_dict.is_empty() {
                    dict.remove("Resources");
                } else {
                    dict.set("Resources", res_dict);
                }
            }
            if piece_info.is_empty() {
                dict.remove("PieceInfo");
            } else {
                dict.set("PieceInfo", piece_info);
            }
        })?;
    }

    // Delete stamp streams/XObjects/ExtGStates that are no longer referenced by any page.
    if !candidate_orphan_objs.is_empty() {
        let final_snapshot = edit.file().clone();
        let still_used = collect_page_referenced_ids(&final_snapshot);
        for id in candidate_orphan_objs {
            if !still_used.contains(&id.number) {
                edit.delete(id);
            }
        }
    }

    Ok((edit.commit(), removed_instances))
}

struct PageStampPayload<'a> {
    stamp_id: &'a StampId,
    kind: StampKind,
    layer: StampLayer,
    form_ref: ObjRef,
    pdf_place: Matrix,
    gs_ref: Option<ObjRef>,
    label: Option<&'a str>,
}

fn attach_removable_stamp_to_page(
    edit: &mut Edit,
    snapshot: &File,
    page: &Page,
    page_id: ObjRef,
    payload: &PageStampPayload<'_>,
) -> Result<(), ProtectError> {
    let mut resources = Dict::clone(&read::page_resources(snapshot, page));
    let mut xobjects = read::dict(snapshot, &resources, "XObject");
    let mut ext_gstates = read::dict(snapshot, &resources, "ExtGState");
    let mut counter = 0_usize;

    let xobj_name = fresh_name(&xobjects, "RuStamp", &mut counter);
    xobjects.insert(xobj_name.clone(), payload.form_ref.into());

    let gs_name = payload.gs_ref.map(|gref| {
        let name = fresh_name(&ext_gstates, "RuStampGS", &mut counter);
        ext_gstates.insert(name.clone(), gref.into());
        name
    });

    // Preserve original `/Contents` objects untouched so removing the stamp restores them verbatim.
    let existing_parts = page_content_entries(snapshot, page);
    let escaped_id = pdf_literal_string(payload.stamp_id.as_str());
    let (artifact_type, artifact_subtype) = match payload.kind {
        StampKind::Stamp => ("Background", "Watermark"),
        StampKind::HeaderFooter | StampKind::Bates => ("Pagination", "Header"),
    };

    let mut new_parts: Vec<Object> = Vec::with_capacity(existing_parts.len() + 2);
    match payload.layer {
        StampLayer::Background => {
            let mut body = format!(
                "/Artifact << /Type /{artifact_type} /Subtype /{artifact_subtype} \
                 /{STAMP_ID_KEY} ({escaped_id}) >> BDC\n"
            );
            emit_do_form(&mut body, &xobj_name, payload.pdf_place, gs_name.as_ref());
            body.push_str("EMC\n");
            let stamp_stream = add_flate_stream(edit, body.as_bytes());
            new_parts.push(stamp_stream.into());
            new_parts.extend(existing_parts);
        }
        StampLayer::Foreground => {
            let has_existing = !existing_parts.is_empty();
            if has_existing {
                let guard =
                    format!("/Artifact << /{STAMP_GUARD_KEY} ({escaped_id}) >> BDC\nq\nEMC\n");
                let guard_stream = add_flate_stream(edit, guard.as_bytes());
                new_parts.push(guard_stream.into());
                new_parts.extend(existing_parts);
            }
            let mut body = format!(
                "/Artifact << /Type /{artifact_type} /Subtype /{artifact_subtype} \
                 /{STAMP_ID_KEY} ({escaped_id}) >> BDC\n"
            );
            if has_existing {
                body.push_str("Q\n");
            }
            emit_do_form(&mut body, &xobj_name, payload.pdf_place, gs_name.as_ref());
            body.push_str("EMC\n");
            let stamp_stream = add_flate_stream(edit, body.as_bytes());
            new_parts.push(stamp_stream.into());
        }
    }

    resources.set("XObject", xobjects);
    if !ext_gstates.is_empty() {
        resources.set("ExtGState", ext_gstates);
    }

    let mut piece_entries = read_piece_info_stamps(snapshot, page.dict());
    let mut meta = Dict::new();
    meta.set("Id", PdfString::from_text(payload.stamp_id.as_str()));
    meta.set("Kind", Object::name(payload.kind.pdf_name()));
    meta.set("Layer", Object::name(payload.layer.pdf_name()));
    meta.set("XObject", Object::Name(xobj_name));
    if let Some(gs) = gs_name {
        meta.set("ExtGState", Object::Name(gs));
    }
    if let Some(lbl) = payload.label
        && !lbl.is_empty()
    {
        meta.set("Label", PdfString::from_text(lbl));
    }
    piece_entries.push(meta);

    let mut piece_info = read::dict(snapshot, page.dict(), "PieceInfo");
    piece_info.set(PIECE_INFO_APP, build_piece_info_app_dict(piece_entries));

    let contents_obj: Object = if new_parts.len() == 1 {
        new_parts.remove(0)
    } else {
        new_parts.into()
    };

    edit.update_dict(page_id, |dict| {
        dict.set("Contents", contents_obj);
        dict.set("Resources", resources);
        dict.set("PieceInfo", piece_info);
    })?;
    Ok(())
}

fn page_content_entries(file: &File, page: &Page) -> Vec<Object> {
    let Some(raw) = page.dict().get("Contents") else {
        return Vec::new();
    };
    match file.resolve(raw) {
        Object::Null => Vec::new(),
        Object::Array(items) => Vec::clone(&items),
        _ => vec![raw.clone()],
    }
}

type StripContentsResult = (bool, Option<Object>, Vec<ObjRef>, usize);

fn strip_stamp_contents(
    file: &File,
    edit: &mut Edit,
    page: &Page,
    resources: &Dict,
    target_ids: &HashSet<String>,
) -> Result<StripContentsResult, ProtectError> {
    let parts = page_content_entries(file, page);
    if parts.is_empty() {
        return Ok((false, None, Vec::new(), 0));
    }

    let mut changed = false;
    let mut kept_parts: Vec<Object> = Vec::with_capacity(parts.len());
    let mut dropped_streams: Vec<ObjRef> = Vec::new();
    let mut stripped_stamp_blocks = 0_usize;

    for part in parts {
        let Object::Stream(stream) = file.resolve(&part) else {
            kept_parts.push(part);
            continue;
        };
        let decoded = file.stream_bytes(&stream).data;
        let ops: Vec<Operation> = OperationParser::new(&decoded, MAX_OP_DEPTH).collect();

        let mut kept_ops: Vec<Operation> = Vec::with_capacity(ops.len());
        let mut skip_depth = 0_usize;
        let mut stripped_any = false;

        for op in ops {
            match &op {
                Operation::BeginMarked { tag, properties } => {
                    if skip_depth > 0 {
                        skip_depth += 1;
                    } else if let Some(id_str) =
                        extract_marker_id(file, resources, tag, properties.as_ref(), STAMP_ID_KEY)
                        && target_ids.contains(&id_str)
                    {
                        skip_depth = 1;
                        stripped_any = true;
                        stripped_stamp_blocks += 1;
                    } else if let Some(id_str) = extract_marker_id(
                        file,
                        resources,
                        tag,
                        properties.as_ref(),
                        STAMP_GUARD_KEY,
                    ) && target_ids.contains(&id_str)
                    {
                        skip_depth = 1;
                        stripped_any = true;
                    } else {
                        kept_ops.push(op);
                    }
                }
                Operation::EndMarked => {
                    if skip_depth > 0 {
                        skip_depth -= 1;
                    } else {
                        kept_ops.push(op);
                    }
                }
                _ => {
                    if skip_depth == 0 {
                        kept_ops.push(op);
                    }
                }
            }
        }

        if !stripped_any {
            kept_parts.push(part);
            continue;
        }
        changed = true;
        if let Some(r) = part.as_reference() {
            dropped_streams.push(r);
        }
        if !kept_ops.is_empty() {
            let rewritten = write_operations(&kept_ops);
            let new_ref = add_flate_stream(edit, &rewritten);
            kept_parts.push(new_ref.into());
        }
    }

    if !changed {
        return Ok((false, None, Vec::new(), 0));
    }

    let new_contents = match kept_parts.len() {
        0 => None,
        1 => Some(kept_parts.remove(0)),
        _ => Some(kept_parts.into()),
    };
    Ok((true, new_contents, dropped_streams, stripped_stamp_blocks))
}

fn extract_marker_id(
    file: &File,
    resources: &Dict,
    tag: &Name,
    properties: Option<&Properties>,
    key: &str,
) -> Option<String> {
    if *tag != "Artifact" {
        return None;
    }
    let props = properties?;
    match props {
        Properties::Inline(dict) => read::text(file, dict, key),
        Properties::Named(prop_name) => {
            let prop_res = read::dict(file, resources, "Properties");
            let entry = prop_res.get_bytes(prop_name.as_bytes())?;
            let resolved = file.resolve(entry);
            let dict = resolved.as_dict()?;
            read::text(file, dict, key)
        }
    }
}

fn read_piece_info_stamps(file: &File, page_dict: &Dict) -> Vec<Dict> {
    let piece = read::dict(file, page_dict, "PieceInfo");
    let app = read::dict(file, &piece, PIECE_INFO_APP);
    let private = read::dict(file, &app, "Private");
    read::array(file, &private, "Stamps")
        .into_iter()
        .filter_map(|item| file.resolve(&item).as_dict().cloned())
        .collect()
}

fn build_piece_info_app_dict(entries: Vec<Dict>) -> Object {
    let arr: Vec<Object> = entries.into_iter().map(Object::from).collect();
    let mut private = Dict::new();
    private.set("Stamps", arr);
    let mut app = Dict::new();
    app.set("LastModified", PdfString::from_text("D:20260101000000Z"));
    app.set("Private", private);
    app.into()
}

fn stamp_matches_filter(info: &StampInfo, filter: &StampFilter) -> bool {
    match filter {
        StampFilter::All => true,
        StampFilter::ById(id) => &info.id == id,
        StampFilter::ByKind(kind) => info.kind == *kind,
    }
}

fn collect_page_referenced_ids(file: &File) -> HashSet<u32> {
    let mut used = HashSet::new();
    for page_idx in 0..file.page_count() {
        let Ok(page) = file.page(page_idx) else {
            continue;
        };
        for item in page_content_entries(file, &page) {
            if let Some(r) = item.as_reference() {
                used.insert(r.number);
            }
        }
        let resources = read::page_resources(file, &page);
        for subkey in ["XObject", "ExtGState"] {
            let sub = read::dict(file, &resources, subkey);
            for (_, val) in sub.iter() {
                if let Some(r) = val.as_reference() {
                    used.insert(r.number);
                }
            }
        }
    }
    used
}

fn validate_stamp_placement(placement: &StampPlacement) -> Result<(), ProtectError> {
    if !placement.opacity.is_finite() || !(0.0..=1.0).contains(&placement.opacity) {
        return Err(ProtectError::InvalidInput(
            "stamp opacity must be in 0.0..=1.0",
        ));
    }
    if !placement.scale.is_finite() || placement.scale <= 0.0 {
        return Err(ProtectError::InvalidInput(
            "stamp scale must be a finite positive number",
        ));
    }
    if !placement.offset_x.is_finite() || !placement.offset_y.is_finite() {
        return Err(ProtectError::InvalidInput(
            "stamp offsets must be finite numbers",
        ));
    }
    Ok(())
}

fn resolve_stamp_id(
    file: &File,
    explicit: Option<&StampId>,
    kind: StampKind,
) -> Result<StampId, ProtectError> {
    if let Some(id) = explicit {
        if id.0.trim().is_empty() {
            return Err(ProtectError::InvalidInput(
                "stamp identifier cannot be empty",
            ));
        }
        return Ok(id.clone());
    }
    let existing: HashSet<String> = list_stamps(file).into_iter().map(|s| s.id.0).collect();
    let prefix = kind.id_prefix();
    let mut seq = 1_usize;
    loop {
        let candidate = format!("{prefix}-{seq}");
        if !existing.contains(&candidate) {
            return Ok(StampId(candidate));
        }
        seq += 1;
    }
}

fn build_stamp_content_form(
    edit: &mut Edit,
    content: &StampContent,
) -> Result<(ObjRef, f32, f32, f32, Option<String>), ProtectError> {
    match content {
        StampContent::Text {
            text,
            font_size,
            color,
            rotation_deg,
        } => {
            if !font_size.is_finite() || *font_size <= 0.0 {
                return Err(ProtectError::InvalidInput(
                    "stamp font_size must be a finite positive number",
                ));
            }
            if !rotation_deg.is_finite() {
                return Err(ProtectError::InvalidInput(
                    "stamp rotation_deg must be finite",
                ));
            }
            let lines: Vec<&str> = if text.is_empty() {
                vec![""]
            } else {
                text.lines().collect()
            };
            let leading = *font_size * 1.25;
            let max_w = lines
                .iter()
                .map(|line| helvetica_text_width(line, *font_size))
                .fold(1.0_f32, f32::max);
            let pad_x = (*font_size * 0.15).max(1.0);
            let pad_y = (*font_size * 0.25).max(1.0);
            let form_w = max_w + 2.0 * pad_x;
            let form_h = (lines.len() as f32) * leading + 2.0 * pad_y;

            let n = format_real_f32;
            let [r, g, b] = *color;
            let mut ops = format!(
                "q\n{} {} {} rg\nBT\n/F1 {} Tf\n",
                n(r.clamp(0.0, 1.0)),
                n(g.clamp(0.0, 1.0)),
                n(b.clamp(0.0, 1.0)),
                n(*font_size),
            );
            for (idx, line) in lines.iter().enumerate() {
                let line_w = helvetica_text_width(line, *font_size);
                let x = pad_x + (max_w - line_w) * 0.5;
                let y = form_h - pad_y - *font_size * 0.88 - (idx as f32) * leading;
                let _ = writeln!(
                    ops,
                    "1 0 0 1 {} {} Tm\n({}) Tj",
                    n(x),
                    n(y),
                    pdf_literal_win_ansi(line),
                );
            }
            ops.push_str("ET\nQ\n");

            let form_ref = build_helvetica_form(edit, form_w, form_h, ops.as_bytes());
            let label = Some(truncate_label(text, 64));
            Ok((form_ref, form_w, form_h, *rotation_deg, label))
        }
        StampContent::Image {
            data,
            width,
            height,
        } => {
            let (img_ref, img_w, img_h, dpi) = embed_stamp_image(edit, data, *width, *height)?;
            let (dpi_x, dpi_y) = valid_dpi(dpi);
            let pt_w = (img_w as f32 * 72.0 / dpi_x).max(1.0);
            let pt_h = (img_h as f32 * 72.0 / dpi_y).max(1.0);

            let n = format_real_f32;
            let ops = format!("q\n{} 0 0 {} 0 0 cm\n/Im1 Do\nQ\n", n(pt_w), n(pt_h));
            let mut xobjs = Dict::new();
            xobjs.set("Im1", img_ref);
            let mut resources = Dict::new();
            resources.set("XObject", xobjs);

            let mut form_dict = Dict::new();
            form_dict.set("Type", Object::name("XObject"));
            form_dict.set("Subtype", Object::name("Form"));
            form_dict.set("FormType", 1);
            form_dict.set("BBox", read::rect_object(Rect::new(0.0, 0.0, pt_w, pt_h)));
            form_dict.set("Resources", resources);
            form_dict.set("Filter", Object::name("FlateDecode"));
            let form_ref = edit.add(Stream::new(
                form_dict,
                encode_flate(ops.as_bytes(), FLATE_LEVEL),
            ));
            Ok((
                form_ref,
                pt_w,
                pt_h,
                0.0,
                Some(format!("image {img_w}x{img_h}")),
            ))
        }
        StampContent::PdfPage { file, page } => {
            let mut graft = Graft::new(file);
            let form = page_as_form(file, *page, edit, &mut graft)?;
            Ok((
                form.object_ref,
                form.width,
                form.height,
                0.0,
                Some(format!("pdf page {}", page + 1)),
            ))
        }
    }
}

// =========================================================================
// E-06: Headers, Footers, Page Numbers, and Bates Numbers
// =========================================================================

/// Three-column text templates for a header or footer band.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct HeaderFooterBand {
    /// Left-aligned template text.
    pub left: Option<String>,
    /// Center-aligned template text.
    pub center: Option<String>,
    /// Right-aligned template text.
    pub right: Option<String>,
}

impl HeaderFooterBand {
    /// Returns `true` when all three slots are empty or `None`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        [&self.left, &self.center, &self.right]
            .into_iter()
            .all(|slot| slot.as_deref().is_none_or(str::is_empty))
    }
}

/// Sequential Bates numbering configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BatesOptions {
    /// Prefix before the zero-padded sequence number (for example `"EXH-"`).
    pub prefix: String,
    /// Suffix after the sequence number.
    pub suffix: String,
    /// Minimum number of zero-padded digits (default `6`, e.g. `000001`).
    pub digits: u8,
    /// Starting sequence number (default `1`).
    pub start: u64,
}

impl Default for BatesOptions {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            suffix: String::new(),
            digits: 6,
            start: 1,
        }
    }
}

impl BatesOptions {
    /// Formats the Bates number at zero-based `offset` from [`Self::start`].
    #[must_use]
    pub fn format_number(&self, offset: u64) -> String {
        let value = self.start.saturating_add(offset);
        let width = usize::from(self.digits.max(1));
        format!("{}{:0width$}{}", self.prefix, value, self.suffix)
    }
}

/// Options for [`apply_header_footer`] (headers, footers, page numbers, and Bates numbers).
///
/// Template strings expand the placeholders `{page}`, `{pages}`, `{bates}`, `{title}`, and
/// `{date}`. Implemented on top of removable stamps ([`StampKind::HeaderFooter`] or
/// [`StampKind::Bates`]) so headers, footers, and Bates stamps can be listed and removed cleanly.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct HeaderFooterOptions {
    /// Top header band (`left`, `center`, `right`).
    pub header: HeaderFooterBand,
    /// Bottom footer band (`left`, `center`, `right`).
    pub footer: HeaderFooterBand,
    /// Left and right horizontal margin from the page edge in points (default `36.0`).
    pub margin_x: f32,
    /// Top and bottom vertical margin from the page edge in points (default `24.0`).
    pub margin_y: f32,
    /// Font size in points (default `9.0`).
    pub font_size: f32,
    /// RGB text color components in `0.0..=1.0` (default `[0.15, 0.15, 0.15]`).
    pub color: [f32; 3],
    /// Opacity in `0.0..=1.0` (default `1.0`).
    pub opacity: f32,
    /// Starting page number for `{page}` (default `1`).
    pub start_number: u64,
    /// Bates numbering settings used for `{bates}`.
    pub bates: BatesOptions,
    /// Optional explicit date text for `{date}` (falls back to document metadata date).
    pub date: Option<String>,
    /// Zero-based page indices to stamp, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
    /// Stamp category recorded in `/PieceInfo` `/RuPdfStamps`.
    pub kind: StampKind,
    /// Optional explicit stamp identifier.
    pub id: Option<StampId>,
}

impl Default for HeaderFooterOptions {
    fn default() -> Self {
        Self {
            header: HeaderFooterBand::default(),
            footer: HeaderFooterBand::default(),
            margin_x: 36.0,
            margin_y: 24.0,
            font_size: 9.0,
            color: [0.15, 0.15, 0.15],
            opacity: 1.0,
            start_number: 1,
            bates: BatesOptions::default(),
            date: None,
            pages: None,
            kind: StampKind::HeaderFooter,
            id: None,
        }
    }
}

impl HeaderFooterOptions {
    /// Builds options that stamp sequential Bates numbers at `anchor` using [`StampKind::Bates`].
    #[must_use]
    pub fn bates_only(bates: BatesOptions, anchor: Anchor) -> Self {
        let mut opts = Self {
            bates,
            kind: StampKind::Bates,
            ..Self::default()
        };
        let tmpl = Some("{bates}".to_owned());
        match anchor {
            Anchor::TopLeft => opts.header.left = tmpl,
            Anchor::TopCenter => opts.header.center = tmpl,
            Anchor::TopRight => opts.header.right = tmpl,
            Anchor::BottomLeft => opts.footer.left = tmpl,
            Anchor::BottomCenter | Anchor::Center | Anchor::CenterLeft | Anchor::CenterRight => {
                opts.footer.center = tmpl;
            }
            Anchor::BottomRight => opts.footer.right = tmpl,
        }
        opts
    }
}

/// Applies removable headers, footers, page numbers, and/or Bates numbers to `file` and returns
/// `(new_file, stamp_id)`.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if font size, margins, or opacity are invalid, or
/// [`ProtectError::Syntax`] if a selected page index is out of range.
pub fn apply_header_footer(
    file: &File,
    options: &HeaderFooterOptions,
) -> Result<(File, StampId), ProtectError> {
    if !options.font_size.is_finite() || options.font_size <= 0.0 {
        return Err(ProtectError::InvalidInput(
            "header/footer font_size must be a finite positive number",
        ));
    }
    if !options.margin_x.is_finite()
        || options.margin_x < 0.0
        || !options.margin_y.is_finite()
        || options.margin_y < 0.0
    {
        return Err(ProtectError::InvalidInput(
            "header/footer margins must be finite non-negative numbers",
        ));
    }
    if !options.opacity.is_finite() || !(0.0..=1.0).contains(&options.opacity) {
        return Err(ProtectError::InvalidInput(
            "header/footer opacity must be in 0.0..=1.0",
        ));
    }

    let selected = read::page_list(file, options.pages.as_deref())?;
    let stamp_id = resolve_stamp_id(file, options.id.as_ref(), options.kind)?;
    if selected.is_empty() || (options.header.is_empty() && options.footer.is_empty()) {
        return Ok((file.clone(), stamp_id));
    }

    let meta = read_metadata(file);
    let doc_title = meta.title.unwrap_or_default();
    let doc_date = options.date.clone().unwrap_or_else(|| {
        meta.modification_date
            .or(meta.creation_date)
            .map(|d| format!("{:04}-{:02}-{:02}", d.year, d.month, d.day))
            .unwrap_or_default()
    });
    let total_pages = file.page_count();

    let mut edit = Edit::new(file);
    let gs_ref = (options.opacity < 1.0).then(|| add_opacity_gstate(&mut edit, options.opacity));

    for (seq_idx, &page_index) in selected.iter().enumerate() {
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(ProtectError::Unsupported(
                "applying header/footer to a page stored inline in the page tree",
            ));
        };
        let geom = page.geometry(&snapshot);
        let (page_w, page_h) = geom.size();
        let upright_to_pdf = upright_matrix_for_geometry(&geom)
            .invert()
            .unwrap_or(Matrix::IDENTITY);

        let page_num = options.start_number.saturating_add(seq_idx as u64);
        let bates_str = options.bates.format_number(seq_idx as u64);
        let expand = |tmpl: &str| -> String {
            tmpl.replace("{page}", &page_num.to_string())
                .replace("{pages}", &total_pages.to_string())
                .replace("{bates}", &bates_str)
                .replace("{title}", &doc_title)
                .replace("{date}", &doc_date)
        };

        let n = format_real_f32;
        let [r, g, b] = options.color;
        let mut ops = format!(
            "q\n{} {} {} rg\nBT\n/F1 {} Tf\n",
            n(r.clamp(0.0, 1.0)),
            n(g.clamp(0.0, 1.0)),
            n(b.clamp(0.0, 1.0)),
            n(options.font_size),
        );

        let header_y = (page_h - options.margin_y - options.font_size * 0.85).max(0.0);
        let footer_y = options.margin_y.min(page_h);

        let mut preview_parts: Vec<String> = Vec::new();
        for (band, baseline_y) in [(&options.header, header_y), (&options.footer, footer_y)] {
            if let Some(left) = band.left.as_deref().filter(|s| !s.is_empty()) {
                let text = expand(left);
                let _ = writeln!(
                    ops,
                    "1 0 0 1 {} {} Tm\n({}) Tj",
                    n(options.margin_x),
                    n(baseline_y),
                    pdf_literal_win_ansi(&text),
                );
                preview_parts.push(text);
            }
            if let Some(center) = band.center.as_deref().filter(|s| !s.is_empty()) {
                let text = expand(center);
                let w = helvetica_text_width(&text, options.font_size);
                let x = ((page_w - w) * 0.5).max(0.0);
                let _ = writeln!(
                    ops,
                    "1 0 0 1 {} {} Tm\n({}) Tj",
                    n(x),
                    n(baseline_y),
                    pdf_literal_win_ansi(&text),
                );
                preview_parts.push(text);
            }
            if let Some(right) = band.right.as_deref().filter(|s| !s.is_empty()) {
                let text = expand(right);
                let w = helvetica_text_width(&text, options.font_size);
                let x = (page_w - options.margin_x - w).max(0.0);
                let _ = writeln!(
                    ops,
                    "1 0 0 1 {} {} Tm\n({}) Tj",
                    n(x),
                    n(baseline_y),
                    pdf_literal_win_ansi(&text),
                );
                preview_parts.push(text);
            }
        }
        ops.push_str("ET\nQ\n");

        let form_ref = build_helvetica_form(&mut edit, page_w, page_h, ops.as_bytes());
        if options.opacity < 1.0 {
            ensure_form_transparency_group(&mut edit, form_ref)?;
        }

        let label = if preview_parts.is_empty() {
            None
        } else {
            Some(truncate_label(&preview_parts.join(" | "), 64))
        };

        attach_removable_stamp_to_page(
            &mut edit,
            &snapshot,
            &page,
            page_id,
            &PageStampPayload {
                stamp_id: &stamp_id,
                kind: options.kind,
                layer: StampLayer::Foreground,
                form_ref,
                pdf_place: upright_to_pdf,
                gs_ref,
                label: label.as_deref(),
            },
        )?;
    }

    Ok((edit.commit(), stamp_id))
}

// =========================================================================
// E-07: Resize pages
// =========================================================================

/// Options for [`resize_pages`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ResizeOptions {
    /// Target sheet dimensions.
    pub paper: PaperSize,
    /// Target sheet orientation.
    pub orientation: SheetOrientation,
    /// How source content is scaled into the target page.
    pub scale: ScaleMode,
    /// Alignment of scaled source content inside the target page.
    pub anchor: Anchor,
    /// Margin inset around content in points (default `0.0`).
    pub margin: f32,
    /// Zero-based page indices to resize, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

impl ResizeOptions {
    /// Creates resize options targeting `paper` with uniform fit scaling and centered alignment.
    #[must_use]
    pub const fn new(paper: PaperSize) -> Self {
        Self {
            paper,
            orientation: SheetOrientation::Portrait,
            scale: ScaleMode::Fit,
            anchor: Anchor::Center,
            margin: 0.0,
            pages: None,
        }
    }
}

impl Default for ResizeOptions {
    fn default() -> Self {
        Self::new(PaperSize::A4)
    }
}

/// Resizes selected pages of `file` to a target paper size while preserving text and transformed
/// link annotation rectangles.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if paper dimensions or margins are invalid, or
/// [`ProtectError::Syntax`] if any page index is out of range.
pub fn resize_pages(file: &File, options: &ResizeOptions) -> Result<File, ProtectError> {
    let (base_w, base_h) = options.paper.validated_dimensions()?;
    if !options.margin.is_finite() || options.margin < 0.0 {
        return Err(ProtectError::InvalidInput(
            "resize margin must be a finite non-negative number",
        ));
    }
    let selected: HashSet<usize> = read::page_list(file, options.pages.as_deref())?
        .into_iter()
        .collect();
    let total = file.page_count();
    if total == 0 || selected.is_empty() {
        return Ok(file.clone());
    }

    let mut dst = Edit::new(&File::empty());
    let mut graft = Graft::new(file);
    let out_refs: Vec<ObjRef> = (0..total).map(|_| dst.allocate()).collect();
    let target_page_map: HashMap<usize, ObjRef> = out_refs.iter().copied().enumerate().collect();

    let mut pages_to_insert: Vec<(ObjRef, Dict)> = Vec::with_capacity(total);
    for (page_idx, &out_ref) in out_refs.iter().enumerate() {
        if !selected.contains(&page_idx) {
            let page = file.page(page_idx)?;
            let mut standalone = page.to_standalone_dict();
            for key in ["Parent", "StructParents", "Tabs", "B"] {
                standalone.remove(key);
            }
            let grafted = graft.object(&mut dst, &Object::from(standalone));
            let dict = grafted.as_dict().cloned().unwrap_or_default();
            pages_to_insert.push((out_ref, dict));
            continue;
        }

        let form = page_as_form(file, page_idx, &mut dst, &mut graft)?;
        let orient = match options.orientation {
            SheetOrientation::Auto => {
                if form.width > form.height {
                    SheetOrientation::Landscape
                } else {
                    SheetOrientation::Portrait
                }
            }
            explicit => explicit,
        };
        let (target_w, target_h) = apply_orientation(base_w, base_h, orient);
        let inner = Rect::new(
            options.margin,
            options.margin,
            target_w - options.margin,
            target_h - options.margin,
        );
        if inner.is_empty() {
            return Err(ProtectError::InvalidInput(
                "resize margin exceeds target paper dimensions",
            ));
        }

        let placement = place_in_rect(
            form.width,
            form.height,
            inner,
            options.scale,
            1.0,
            options.anchor,
            0.0,
            0.0,
        );
        let mut xobjects = Dict::new();
        let fm_name = Name::new("Fm1");
        xobjects.insert(fm_name.clone(), form.object_ref.into());
        let mut ops = String::new();
        emit_do_form(&mut ops, &fm_name, placement, None);

        let mut annots: Vec<Object> = Vec::with_capacity(form.links.len());
        for link in &form.links {
            let adict = link.to_annotation_dict(placement, Some(out_ref), Some(&target_page_map));
            annots.push(dst.add(adict).into());
        }

        let page_dict = build_sheet_page(
            &mut dst,
            target_w,
            target_h,
            ops,
            xobjects,
            Dict::new(),
            annots,
        );
        pages_to_insert.push((out_ref, page_dict));
    }

    dst.insert_pages_as(0, pages_to_insert)?;
    Ok(dst.commit())
}

// =========================================================================
// E-08: Splitting (every N pages, by bookmarks, by max byte size)
// =========================================================================

/// Splits `file` into standalone PDFs of at most `pages_per_chunk` pages each.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `pages_per_chunk == 0`, or [`ProtectError::Syntax`]
/// if grafting pages fails.
pub fn split_every_n(file: &File, pages_per_chunk: usize) -> Result<Vec<File>, ProtectError> {
    if pages_per_chunk == 0 {
        return Err(ProtectError::InvalidInput(
            "pages_per_chunk must be at least 1",
        ));
    }
    let total = file.page_count();
    if total == 0 {
        return Ok(Vec::new());
    }
    let mut parts = Vec::with_capacity(total.div_ceil(pages_per_chunk));
    let mut start = 0_usize;
    while start < total {
        let end = (start + pages_per_chunk).min(total);
        let slice: Vec<usize> = (start..end).collect();
        parts.push(extract_page_subset(file, &slice)?);
        start = end;
    }
    Ok(parts)
}

/// Splits `file` at document outline (bookmark) destinations up to nesting depth `max_depth`
/// (`1` = top-level bookmarks only).
///
/// Returns `(section_title, file)` pairs in document order. Leading pages before the first
/// bookmark (if any) are emitted with title `"frontmatter"`. If no internal bookmarks exist, a
/// single section containing the whole document is returned.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `max_depth == 0`, or [`ProtectError::Syntax`] if
/// extracting a section fails.
pub fn split_by_bookmarks(
    file: &File,
    max_depth: usize,
) -> Result<Vec<(String, File)>, ProtectError> {
    if max_depth == 0 {
        return Err(ProtectError::InvalidInput(
            "bookmark split max_depth must be at least 1",
        ));
    }
    let total = file.page_count();
    if total == 0 {
        return Ok(Vec::new());
    }

    let doc = lightweight_document(file);
    let outline = doc.outline();
    let mut raw_points: Vec<(usize, String)> = Vec::new();
    collect_bookmark_splits(&doc, &outline, 1, max_depth, total, &mut raw_points);

    // Deduplicate equal starting pages while keeping the earliest bookmark title per page.
    let mut by_page: BTreeMap<usize, String> = BTreeMap::new();
    for (page_idx, title) in raw_points {
        by_page.entry(page_idx).or_insert(title);
    }

    if by_page.is_empty() {
        let title = read_metadata(file)
            .title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "document".to_owned());
        let all: Vec<usize> = (0..total).collect();
        return Ok(vec![(title, extract_page_subset(file, &all)?)]);
    }

    let mut sections: Vec<(usize, String)> = by_page.into_iter().collect();
    if sections[0].0 > 0 {
        sections.insert(0, (0, "frontmatter".to_owned()));
    }

    let mut out = Vec::with_capacity(sections.len());
    for (idx, (start, title)) in sections.iter().enumerate() {
        let end = sections.get(idx + 1).map_or(total, |(p, _)| *p);
        if *start >= end {
            continue;
        }
        let slice: Vec<usize> = (*start..end).collect();
        let part = extract_page_subset(file, &slice)?;
        out.push((title.clone(), part));
    }
    Ok(out)
}

fn collect_bookmark_splits(
    doc: &PdfDocument,
    items: &[OutlineItem],
    depth: usize,
    max_depth: usize,
    page_count: usize,
    out: &mut Vec<(usize, String)>,
) {
    if depth > max_depth {
        return;
    }
    for item in items {
        let page_idx = match &item.target {
            Some(LinkTarget::Internal(dest)) => Some(dest.page),
            Some(LinkTarget::Named(name)) => doc.named_destination(name).map(|d| d.page),
            _ => None,
        };
        if let Some(p) = page_idx
            && p < page_count
        {
            let title = if item.title.trim().is_empty() {
                format!("section-{}", p + 1)
            } else {
                item.title.trim().to_owned()
            };
            out.push((p, title));
        }
        if depth < max_depth && !item.children.is_empty() {
            collect_bookmark_splits(doc, &item.children, depth + 1, max_depth, page_count, out);
        }
    }
}

/// Splits `file` into chunks whose serialized PDF byte size does not exceed `max_bytes`.
///
/// Every chunk always contains at least one page (even if a single page alone exceeds `max_bytes`)
/// so splitting always completes without dropping pages.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `max_bytes == 0`, or [`ProtectError::Syntax`] if
/// grafting or measuring serialized size fails.
pub fn split_by_max_bytes(file: &File, max_bytes: usize) -> Result<Vec<File>, ProtectError> {
    if max_bytes == 0 {
        return Err(ProtectError::InvalidInput(
            "max_bytes must be greater than 0",
        ));
    }
    let total = file.page_count();
    if total == 0 {
        return Ok(Vec::new());
    }

    let measure_opts = WriteOptions {
        garbage: Garbage::Unused,
        streams: StreamMode::Compress,
        ..WriteOptions::default()
    };
    let build_and_measure = |start: usize, len: usize| -> Result<(File, usize), ProtectError> {
        let slice: Vec<usize> = (start..start + len).collect();
        let chunk = extract_page_subset(file, &slice)?;
        let size = write_pdf(&chunk, &measure_opts)?.len();
        Ok((chunk, size))
    };

    let mut out = Vec::new();
    let mut start = 0_usize;

    while start < total {
        let remaining = total - start;
        let (first_file, first_size) = build_and_measure(start, 1)?;
        if remaining == 1 || first_size > max_bytes {
            out.push(first_file);
            start += 1;
            continue;
        }

        // Exponential search to bracket the largest prefix that fits within `max_bytes`.
        let mut lo = 1_usize;
        let mut best_file = first_file;
        let mut hi = remaining + 1;
        let mut probe = 2_usize;

        while probe <= remaining {
            let (cand_file, cand_size) = build_and_measure(start, probe)?;
            if cand_size <= max_bytes {
                lo = probe;
                best_file = cand_file;
                if probe == remaining {
                    hi = remaining + 1;
                    break;
                }
                probe = probe.saturating_mul(2).min(remaining);
            } else {
                hi = probe;
                break;
            }
        }

        // Binary search in `(lo, hi)` for the exact boundary.
        while lo + 1 < hi && hi <= remaining {
            let mid = lo + (hi - lo) / 2;
            let (cand_file, cand_size) = build_and_measure(start, mid)?;
            if cand_size <= max_bytes {
                lo = mid;
                best_file = cand_file;
            } else {
                hi = mid;
            }
        }

        out.push(best_file);
        start += lo;
    }

    Ok(out)
}

fn extract_page_subset(file: &File, pages: &[usize]) -> Result<File, ProtectError> {
    let mut edit = Edit::new(&File::empty());
    let mut graft = Graft::new(file);
    graft.merge_pages(&mut edit, pages, 0)?;
    Ok(edit.commit())
}

// =========================================================================
// E-09: Collate / Interleave
// =========================================================================

/// Ordering applied to input streams during [`collate_interleave`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum CollateOrder {
    /// Take pages from every input file in forward order (`0, 1, 2, ...`).
    #[default]
    Forward,
    /// Reverse the second input file (`files[1]`) to reassemble simplex duplex scans where even
    /// back-sides were scanned in reverse stack order.
    ReverseSecond,
    /// Reverse every odd-indexed input file (`files[1]`, `files[3]`, ...).
    ReverseEvenInputs,
}

/// Options for [`collate_interleave`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CollateOptions {
    /// Ordering applied to input page streams.
    pub order: CollateOrder,
    /// Consecutive pages taken from each input file per round (default `1`).
    pub group_size: usize,
}

impl Default for CollateOptions {
    fn default() -> Self {
        Self {
            order: CollateOrder::Forward,
            group_size: 1,
        }
    }
}

/// Interleaves pages from two or more PDF files in round-robin order.
///
/// Use [`CollateOrder::ReverseSecond`] to merge odd front-side scans and reversed even back-side
/// scans into a single properly ordered document.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `files` is empty or `options.group_size == 0`, or
/// [`ProtectError::Syntax`] if grafting pages fails.
pub fn collate_interleave(files: &[&File], options: &CollateOptions) -> Result<File, ProtectError> {
    if files.is_empty() {
        return Err(ProtectError::InvalidInput(
            "collate_interleave requires at least one input file",
        ));
    }
    if options.group_size == 0 {
        return Err(ProtectError::InvalidInput(
            "collate group_size must be at least 1",
        ));
    }

    let queues: Vec<Vec<usize>> = files
        .iter()
        .enumerate()
        .map(|(idx, f)| {
            let mut pages: Vec<usize> = (0..f.page_count()).collect();
            let should_reverse = match options.order {
                CollateOrder::Forward => false,
                CollateOrder::ReverseSecond => idx == 1,
                CollateOrder::ReverseEvenInputs => idx % 2 == 1,
            };
            if should_reverse {
                pages.reverse();
            }
            pages
        })
        .collect();

    let mut grafts: Vec<Graft> = files.iter().map(|f| Graft::new(f)).collect();
    let mut cursors: Vec<usize> = vec![0; files.len()];
    let mut edit = Edit::new(&File::empty());
    let mut inserted = 0_usize;

    loop {
        let mut progressed = false;
        for ((queue, graft), cursor) in queues.iter().zip(&mut grafts).zip(&mut cursors) {
            let start = *cursor;
            if start >= queue.len() {
                continue;
            }
            let end = (start + options.group_size).min(queue.len());
            let batch = &queue[start..end];
            graft.merge_pages(&mut edit, batch, inserted)?;
            inserted += batch.len();
            *cursor = end;
            progressed = true;
        }
        if !progressed {
            break;
        }
    }

    Ok(edit.commit())
}

// =========================================================================
// E-11: Image as PDF page
// =========================================================================

/// Sizing rule for a new page created from an image by [`image_as_page`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum ImagePageSize {
    /// Size the PDF page to match the image's physical dimensions at its embedded DPI (defaulting
    /// to `72.0` DPI when no resolution metadata is present).
    MatchImage,
    /// Fit or align the image inside a fixed paper size.
    Paper {
        /// Target paper size.
        paper: PaperSize,
        /// Target sheet orientation.
        orientation: SheetOrientation,
        /// Scaling mode inside the printable box.
        scale: ScaleMode,
        /// Alignment inside the printable box.
        anchor: Anchor,
        /// Outer margin around the image in points.
        margin: f32,
    },
}

impl ImagePageSize {
    /// Creates a fixed-paper sizing rule with `Fit` scaling and centered alignment.
    #[must_use]
    pub const fn paper(
        paper: PaperSize,
        orientation: SheetOrientation,
        scale: ScaleMode,
        anchor: Anchor,
        margin: f32,
    ) -> Self {
        Self::Paper {
            paper,
            orientation,
            scale,
            anchor,
            margin,
        }
    }
}

/// Options for [`image_as_page`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ImagePageOptions {
    /// How the new page dimensions are determined.
    pub sizing: ImagePageSize,
    /// Zero-based insertion index, or `None` to append after the last page.
    pub insert_at: Option<usize>,
    /// Optional explicit DPI overriding embedded image metadata in [`ImagePageSize::MatchImage`].
    pub dpi: Option<f32>,
}

impl Default for ImagePageOptions {
    fn default() -> Self {
        Self {
            sizing: ImagePageSize::MatchImage,
            insert_at: None,
            dpi: None,
        }
    }
}

/// Decodes an image (PNG, JPEG, TIFF, `WebP`, BMP, GIF, etc., with JPEG passthrough when
/// compatible) and inserts or appends a new PDF page into `file`.
///
/// # Errors
///
/// Returns [`ProtectError::Codec`] if `image_bytes` cannot be decoded,
/// [`ProtectError::InvalidInput`] for invalid DPI, margins, or paper size, or
/// [`ProtectError::Syntax`] if `insert_at` is out of range.
pub fn image_as_page(
    file: &File,
    image_bytes: &[u8],
    options: &ImagePageOptions,
) -> Result<File, ProtectError> {
    if let Some(dpi) = options.dpi
        && (!dpi.is_finite() || dpi <= 0.0)
    {
        return Err(ProtectError::InvalidInput(
            "image page DPI must be a finite positive number",
        ));
    }

    let insert_at = options.insert_at.unwrap_or_else(|| file.page_count());
    if insert_at > file.page_count() {
        return Err(SyntaxError::PageOutOfRange {
            index: insert_at,
            count: file.page_count(),
        }
        .into());
    }

    let mut edit = Edit::new(file);
    let (img_ref, img_w, img_h, embedded_dpi) = embed_encoded_image(&mut edit, image_bytes)?;
    let (dpi_x, dpi_y) = match options.dpi {
        Some(d) => (d, d),
        None => valid_dpi(embedded_dpi),
    };
    let nat_w = (img_w as f32 * 72.0 / dpi_x).max(1.0);
    let nat_h = (img_h as f32 * 72.0 / dpi_y).max(1.0);

    let (page_w, page_h, placement) = match options.sizing {
        ImagePageSize::MatchImage => (nat_w, nat_h, Matrix::scale(nat_w, nat_h)),
        ImagePageSize::Paper {
            paper,
            orientation,
            scale,
            anchor,
            margin,
        } => {
            if !margin.is_finite() || margin < 0.0 {
                return Err(ProtectError::InvalidInput(
                    "image page margin must be a finite non-negative number",
                ));
            }
            let (base_w, base_h) = paper.validated_dimensions()?;
            let eff_orient = match orientation {
                SheetOrientation::Auto => {
                    if nat_w > nat_h {
                        SheetOrientation::Landscape
                    } else {
                        SheetOrientation::Portrait
                    }
                }
                explicit => explicit,
            };
            let (pw, ph) = apply_orientation(base_w, base_h, eff_orient);
            let inner = Rect::new(margin, margin, pw - margin, ph - margin);
            if inner.is_empty() {
                return Err(ProtectError::InvalidInput(
                    "image page margin exceeds paper dimensions",
                ));
            }
            // Image `XObject` lives in unit square `[0..1] x [0..1]`.
            let fit = place_in_rect(nat_w, nat_h, inner, scale, 1.0, anchor, 0.0, 0.0);
            let unit_to_nat = Matrix::scale(nat_w, nat_h);
            (pw, ph, unit_to_nat.concat(fit))
        }
    };

    let n = format_real_f32;
    let ops = format!(
        "q\n{} {} {} {} {} {} cm\n/Im1 Do\nQ\n",
        n(placement.a),
        n(placement.b),
        n(placement.c),
        n(placement.d),
        n(placement.e),
        n(placement.f),
    );
    let mut xobjects = Dict::new();
    xobjects.set("Im1", img_ref);
    let page_dict = build_sheet_page(
        &mut edit,
        page_w,
        page_h,
        ops,
        xobjects,
        Dict::new(),
        Vec::new(),
    );

    edit.insert_page(insert_at, page_dict)?;
    Ok(edit.commit())
}

// =========================================================================
// E-12: Free-line cutting and N-down splitting
// =========================================================================

/// Options for [`cut_free_lines`], cutting pages along arbitrary normalized split lines.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CutOptions {
    /// Normalized vertical cut positions in `(0.0, 1.0)` measured from left (`0.0`) to right
    /// (`1.0`).
    pub x_cuts: Vec<f32>,
    /// Normalized horizontal cut positions in `(0.0, 1.0)` measured from top (`0.0`) to bottom
    /// (`1.0`).
    pub y_cuts: Vec<f32>,
    /// Horizontal emission order across columns.
    pub horizontal: HorizontalOrder,
    /// Vertical emission order across rows.
    pub vertical: VerticalOrder,
    /// Optional overlap in points added along interior cut edges (default `0.0`).
    pub overlap: f32,
    /// Zero-based page indices to cut, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

impl CutOptions {
    /// Creates cut options with normalized vertical `x_cuts` and horizontal `y_cuts`.
    #[must_use]
    pub const fn new(x_cuts: Vec<f32>, y_cuts: Vec<f32>) -> Self {
        Self {
            x_cuts,
            y_cuts,
            horizontal: HorizontalOrder::LeftToRight,
            vertical: VerticalOrder::TopToBottom,
            overlap: 0.0,
            pages: None,
        }
    }
}

impl Default for CutOptions {
    fn default() -> Self {
        Self::new(Vec::new(), Vec::new())
    }
}

/// Options for [`ndown`], splitting each selected page into `cols x rows` equal sub-sheets.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NdownOptions {
    /// Number of horizontal columns per page (at least 1).
    pub cols: u32,
    /// Number of vertical rows per page (at least 1).
    pub rows: u32,
    /// Horizontal emission order across columns.
    pub horizontal: HorizontalOrder,
    /// Vertical emission order across rows.
    pub vertical: VerticalOrder,
    /// Optional overlap in points added along interior split edges (default `0.0`).
    pub overlap: f32,
    /// Zero-based page indices to split, or `None` for all pages.
    pub pages: Option<Vec<usize>>,
}

impl NdownOptions {
    /// Creates N-down options dividing each page into `cols x rows` equal sub-sheets.
    #[must_use]
    pub const fn new(cols: u32, rows: u32) -> Self {
        Self {
            cols,
            rows,
            horizontal: HorizontalOrder::LeftToRight,
            vertical: VerticalOrder::TopToBottom,
            overlap: 0.0,
            pages: None,
        }
    }

    /// Creates N-down options splitting each page into `count` roughly balanced equal parts
    /// (for example `2 -> 2x1`, `4 -> 2x2`, `6 -> 3x2`).
    #[must_use]
    pub fn split_count(count: u32) -> Self {
        if count <= 1 {
            return Self::new(count, 1);
        }
        let root = (f64::from(count).sqrt().floor() as u32).max(1);
        let mut rows = 1_u32;
        for d in (1..=root).rev() {
            if count.is_multiple_of(d) {
                rows = d;
                break;
            }
        }
        let cols = count / rows;
        Self::new(cols, rows)
    }
}

impl Default for NdownOptions {
    fn default() -> Self {
        Self::new(2, 1)
    }
}

/// Cuts selected pages of `file` along arbitrary normalized vertical and horizontal lines in
/// `(0.0, 1.0)`.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if any cut coordinate is outside `(0.0, 1.0)` or
/// overlap is negative/non-finite, [`ProtectError::LimitExceeded`] if the output page count
/// exceeds limits, or [`ProtectError::Syntax`] if a page index is out of range.
pub fn cut_free_lines(file: &File, options: &CutOptions) -> Result<File, ProtectError> {
    if !options.overlap.is_finite() || options.overlap < 0.0 {
        return Err(ProtectError::InvalidInput(
            "cut overlap must be a finite non-negative number",
        ));
    }
    let x_spans = build_normalized_spans(&options.x_cuts)?;
    let y_spans = build_normalized_spans(&options.y_cuts)?;
    if x_spans.len() == 1 && y_spans.len() == 1 {
        return Ok(file.clone());
    }

    let selected = read::page_list(file, options.pages.as_deref())?;
    let selected_set: HashSet<usize> = selected.into_iter().collect();

    let tiles_per_page = x_spans
        .len()
        .checked_mul(y_spans.len())
        .ok_or(ProtectError::LimitExceeded("cut tile count"))?;
    let estimated = file
        .page_count()
        .saturating_sub(selected_set.len())
        .saturating_add(selected_set.len().saturating_mul(tiles_per_page));
    if estimated > MAX_OUTPUT_PAGES {
        return Err(ProtectError::LimitExceeded("cut output page count"));
    }

    let mut edit = Edit::new(file);
    let orig_count = file.page_count();
    let mut new_pages: Vec<Dict> = Vec::with_capacity(estimated);

    let col_indices: Vec<usize> = match options.horizontal {
        HorizontalOrder::LeftToRight => (0..x_spans.len()).collect(),
        HorizontalOrder::RightToLeft => (0..x_spans.len()).rev().collect(),
    };
    let row_indices: Vec<usize> = match options.vertical {
        VerticalOrder::TopToBottom => (0..y_spans.len()).collect(),
        VerticalOrder::BottomToTop => (0..y_spans.len()).rev().collect(),
    };

    for page_index in 0..orig_count {
        let page = file.page(page_index)?;
        let standalone = page.to_standalone_dict();
        if !selected_set.contains(&page_index) {
            new_pages.push(standalone);
            continue;
        }

        let geom = page.geometry(file);
        let bounds = geom.bounds();
        let to_pdf = geom.to_pdf();
        let annots = read::array(file, &standalone, "Annots");

        for &r_idx in &row_indices {
            let (v0, v1) = y_spans[r_idx];
            for &c_idx in &col_indices {
                let (u0, u1) = x_spans[c_idx];

                let x0 = (bounds.x0 + u0 * bounds.width()
                    - if c_idx > 0 { options.overlap } else { 0.0 })
                .max(bounds.x0);
                let x1 = (bounds.x0
                    + u1 * bounds.width()
                    + if c_idx + 1 < x_spans.len() {
                        options.overlap
                    } else {
                        0.0
                    })
                .min(bounds.x1);
                let y0 = (bounds.y0 + v0 * bounds.height()
                    - if r_idx > 0 { options.overlap } else { 0.0 })
                .max(bounds.y0);
                let y1 = (bounds.y0
                    + v1 * bounds.height()
                    + if r_idx + 1 < y_spans.len() {
                        options.overlap
                    } else {
                        0.0
                    })
                .min(bounds.y1);

                let pdf_tile = to_pdf.transform_rect(Rect::new(x0, y0, x1, y1));
                let box_obj = read::rect_object(pdf_tile);

                let mut tile_dict = standalone.clone();
                tile_dict.remove("Parent");
                tile_dict.set("MediaBox", box_obj.clone());
                tile_dict.set("CropBox", box_obj.clone());
                for key in ["BleedBox", "TrimBox", "ArtBox"] {
                    if tile_dict.contains_key(key) {
                        tile_dict.set(key, box_obj.clone());
                    }
                }
                if !annots.is_empty() {
                    let tile_annots: Vec<Object> = annots
                        .iter()
                        .filter(|item| {
                            let resolved = file.resolve(item);
                            let Some(dict) = resolved.as_dict() else {
                                return false;
                            };
                            read::rect(file, dict, "Rect")
                                .is_some_and(|r| !r.intersect(pdf_tile).is_empty())
                        })
                        .cloned()
                        .collect();
                    if tile_annots.is_empty() {
                        tile_dict.remove("Annots");
                    } else {
                        tile_dict.set("Annots", tile_annots);
                    }
                }
                new_pages.push(tile_dict);
            }
        }
    }

    let insert_at = orig_count;
    for (offset, dict) in new_pages.into_iter().enumerate() {
        edit.insert_page(insert_at + offset, dict)?;
    }
    let total = edit.file().page_count();
    let keep_order: Vec<usize> = (orig_count..total).collect();
    edit.rearrange_pages(&keep_order)?;
    Ok(edit.commit())
}

/// Splits each selected page of `file` into `cols x rows` equal sub-sheets.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `cols == 0`, `rows == 0`, or overlap is invalid,
/// [`ProtectError::LimitExceeded`] if the output page count exceeds limits, or
/// [`ProtectError::Syntax`] if a page index is out of range.
pub fn ndown(file: &File, options: &NdownOptions) -> Result<File, ProtectError> {
    if options.cols == 0 || options.rows == 0 {
        return Err(ProtectError::InvalidInput(
            "ndown cols and rows must be at least 1",
        ));
    }
    let x_cuts: Vec<f32> = (1..options.cols)
        .map(|i| i as f32 / options.cols as f32)
        .collect();
    let y_cuts: Vec<f32> = (1..options.rows)
        .map(|i| i as f32 / options.rows as f32)
        .collect();
    let cut_opts = CutOptions {
        x_cuts,
        y_cuts,
        horizontal: options.horizontal,
        vertical: options.vertical,
        overlap: options.overlap,
        pages: options.pages.clone(),
    };
    cut_free_lines(file, &cut_opts)
}

fn build_normalized_spans(cuts: &[f32]) -> Result<Vec<(f32, f32)>, ProtectError> {
    let mut clean: Vec<f32> = Vec::with_capacity(cuts.len());
    for &c in cuts {
        if !c.is_finite() || c <= 0.0 || c >= 1.0 {
            return Err(ProtectError::InvalidInput(
                "cut positions must be finite numbers strictly inside (0.0, 1.0)",
            ));
        }
        clean.push(c);
    }
    clean.sort_by(f32::total_cmp);
    clean.dedup_by(|a, b| (*a - *b).abs() <= 1e-6);

    let mut spans = Vec::with_capacity(clean.len() + 1);
    let mut prev = 0.0_f32;
    for c in clean {
        spans.push((prev, c));
        prev = c;
    }
    spans.push((prev, 1.0));
    Ok(spans)
}

// =========================================================================
// E-13: Flatten page rotation
// =========================================================================

/// Bakes page `/Rotate` (`90`, `180`, `270`) into the page content transformation matrix, page
/// boxes (`/MediaBox`, `/CropBox`, `/BleedBox`, `/TrimBox`, `/ArtBox`), and annotation geometry
/// (`/Rect`, `/QuadPoints`, `/Vertices`, `/L`, `/CL`, `/InkList`, and `/AP` matrices), resetting
/// `/Rotate` to `0`.
///
/// # Errors
///
/// Returns [`ProtectError::Syntax`] if a requested page index is out of range, or
/// [`ProtectError::Unsupported`] if a selected page is stored inline in the page tree.
pub fn flatten_rotation(file: &File, pages: Option<&[usize]>) -> Result<File, ProtectError> {
    let selected = read::page_list(file, pages)?;
    if selected.is_empty() {
        return Ok(file.clone());
    }

    let mut edit = Edit::new(file);
    let mut any_changed = false;

    for page_index in selected {
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(ProtectError::Unsupported(
                "flattening rotation on a page stored inline in the page tree",
            ));
        };
        let geom = page.geometry(&snapshot);
        let rot = geom.rotation();
        if rot == 0 {
            if page
                .attribute("Rotate")
                .and_then(Object::as_int)
                .unwrap_or(0)
                != 0
            {
                any_changed = true;
                edit.update_dict(page_id, |dict| dict.set("Rotate", 0))?;
            }
            continue;
        }
        any_changed = true;

        // Compute pure rotation + translation in raw PDF units (independent of `/UserUnit`).
        let media = page.media_box(&snapshot);
        let crop = geom.crop_box();
        let plain_geom = PageGeometry::new(media, crop, rot, 1.0);
        let rot_matrix = upright_matrix_for_geometry(&plain_geom);
        let rot_linear = Matrix::new(
            rot_matrix.a,
            rot_matrix.b,
            rot_matrix.c,
            rot_matrix.d,
            0.0,
            0.0,
        );

        let new_media = rot_matrix.transform_rect(media);
        let new_crop = rot_matrix.transform_rect(crop);

        // Prepend `q <rot_matrix> cm` around existing content stream.
        let existing_content = read::page_content(&snapshot, &page)?;
        let n = format_real_f32;
        let prefix = format!(
            "q\n{} {} {} {} {} {} cm\n",
            n(rot_matrix.a),
            n(rot_matrix.b),
            n(rot_matrix.c),
            n(rot_matrix.d),
            n(rot_matrix.e),
            n(rot_matrix.f),
        );
        let mut combined = Vec::with_capacity(prefix.len() + existing_content.len() + 4);
        combined.extend_from_slice(prefix.as_bytes());
        combined.extend_from_slice(&existing_content);
        combined.extend_from_slice(b"\nQ\n");
        let new_contents = add_flate_stream(&mut edit, &combined);

        // Transform all annotations on this page.
        let orig_annots = read::array(&snapshot, page.dict(), "Annots");
        let mut new_annots: Vec<Object> = Vec::with_capacity(orig_annots.len());
        for item in orig_annots {
            let resolved = snapshot.resolve(&item);
            let Some(adict) = resolved.as_dict() else {
                new_annots.push(item);
                continue;
            };
            let transformed =
                transform_annotation_dict(&snapshot, &mut edit, adict, rot_matrix, rot_linear);
            let new_ref = edit.add(transformed);
            new_annots.push(new_ref.into());
        }

        // Preserve and transform optional auxiliary page boxes.
        let mut extra_boxes: Vec<(&'static str, Object)> = Vec::new();
        for key in ["BleedBox", "TrimBox", "ArtBox"] {
            if let Some(r) = read::rect(&snapshot, page.dict(), key) {
                extra_boxes.push((key, read::rect_object(rot_matrix.transform_rect(r))));
            }
        }

        edit.update_dict(page_id, |dict| {
            dict.set("Rotate", 0);
            dict.set("MediaBox", read::rect_object(new_media));
            if dict.contains_key("CropBox") || new_crop != new_media {
                dict.set("CropBox", read::rect_object(new_crop));
            }
            for (key, val) in extra_boxes {
                dict.set(key, val);
            }
            dict.set("Contents", new_contents);
            if !new_annots.is_empty() {
                dict.set("Annots", new_annots);
            }
        })?;
    }

    if !any_changed {
        return Ok(file.clone());
    }
    Ok(edit.commit())
}

fn transform_annotation_dict(
    file: &File,
    edit: &mut Edit,
    adict: &Dict,
    rot_matrix: Matrix,
    rot_linear: Matrix,
) -> Dict {
    const FLAG_NO_ROTATE: i64 = 1 << 4;

    let mut out = adict.clone();
    if let Some(r) = read::rect(file, adict, "Rect") {
        out.set("Rect", read::rect_object(rot_matrix.transform_rect(r)));
    }
    for key in ["QuadPoints", "Vertices", "L", "CL"] {
        let nums = read::numbers(file, adict, key);
        if nums.len() >= 2 && nums.len().is_multiple_of(2) {
            let mut moved = Vec::with_capacity(nums.len());
            for pair in nums.as_chunks::<2>().0 {
                let p = rot_matrix.transform_point(Point::new(pair[0], pair[1]));
                moved.push(p.x);
                moved.push(p.y);
            }
            out.set(key, read::number_array(moved));
        }
    }
    if let Object::Array(strokes) = file.get(adict, "InkList") {
        let mut new_strokes = Vec::with_capacity(strokes.len());
        for stroke in strokes.iter() {
            let resolved = file.resolve(stroke);
            if let Some(pts) = resolved.as_array() {
                let vals: Vec<f32> = pts
                    .iter()
                    .filter_map(|v| read::real(&file.resolve(v)))
                    .collect();
                let mut moved = Vec::with_capacity(vals.len());
                for pair in vals.as_chunks::<2>().0 {
                    let p = rot_matrix.transform_point(Point::new(pair[0], pair[1]));
                    moved.push(p.x);
                    moved.push(p.y);
                }
                new_strokes.push(read::number_array(moved));
            }
        }
        if !new_strokes.is_empty() {
            out.set("InkList", new_strokes);
        }
    }

    let flags = read::int(file, adict, "F").unwrap_or(0);
    if flags & FLAG_NO_ROTATE == 0
        && let Object::Dict(ap_dict) = file.get(adict, "AP")
    {
        let mut new_ap = Dict::clone(&ap_dict);
        for key in ["N", "R", "D"] {
            if let Some(entry) = ap_dict.get(key) {
                let rotated = rotate_appearance_entry(file, edit, entry, rot_linear);
                new_ap.set(key, rotated);
            }
        }
        out.set("AP", new_ap);
    }
    out
}

fn rotate_appearance_entry(
    file: &File,
    edit: &mut Edit,
    entry: &Object,
    rot_linear: Matrix,
) -> Object {
    match file.resolve(entry) {
        Object::Stream(stream) => {
            let mut copy = Stream::clone(&stream);
            let old_m = read::matrix(file, &copy.dict, "Matrix");
            copy.dict
                .set("Matrix", matrix_object(old_m.concat(rot_linear)));
            edit.add(copy).into()
        }
        Object::Dict(states) => {
            let mut new_states = Dict::new();
            for (k, v) in states.iter() {
                new_states.insert(
                    k.clone(),
                    rotate_appearance_entry(file, edit, v, rot_linear),
                );
            }
            new_states.into()
        }
        _ => entry.clone(),
    }
}

// =========================================================================
// E-14: Copy page and collect / reorder pages
// =========================================================================

/// Duplicates `source_page` (zero-based) and inserts the independent copy at `insert_at`
/// (`0..=file.page_count()`).
///
/// # Errors
///
/// Returns [`ProtectError::Syntax`] if `source_page` or `insert_at` is out of range.
pub fn copy_page(file: &File, source_page: usize, insert_at: usize) -> Result<File, ProtectError> {
    let count = file.page_count();
    if source_page >= count {
        return Err(SyntaxError::PageOutOfRange {
            index: source_page,
            count,
        }
        .into());
    }
    if insert_at > count {
        return Err(SyntaxError::PageOutOfRange {
            index: insert_at,
            count,
        }
        .into());
    }

    let page = file.page(source_page)?;
    let mut standalone = page.to_standalone_dict();
    for key in ["Parent", "StructParents", "Tabs", "B"] {
        standalone.remove(key);
    }

    let mut edit = Edit::new(file);
    let new_page_ref = edit.allocate();

    // Clone page annotations as independent indirect objects pointing to the copied page.
    let orig_annots = read::array(file, &standalone, "Annots");
    if !orig_annots.is_empty() {
        let mut cloned_annots = Vec::with_capacity(orig_annots.len());
        for item in orig_annots {
            let resolved = file.resolve(&item);
            if let Some(adict) = resolved.as_dict() {
                let mut copy = adict.clone();
                copy.remove("Parent");
                copy.remove("StructParent");
                copy.set("P", new_page_ref);
                cloned_annots.push(edit.add(copy).into());
            }
        }
        if cloned_annots.is_empty() {
            standalone.remove("Annots");
        } else {
            standalone.set("Annots", cloned_annots);
        }
    }

    edit.insert_pages_as(insert_at, vec![(new_page_ref, standalone)])?;
    Ok(edit.commit())
}

/// Builds a new document containing the pages listed in `order` (zero-based), allowing subsets,
/// arbitrary permutations, reversals, and repeated pages.
///
/// # Errors
///
/// Returns [`ProtectError::Syntax`] if any index in `order` is out of range.
pub fn collect_pages(file: &File, order: &[usize]) -> Result<File, ProtectError> {
    let count = file.page_count();
    if let Some(&bad) = order.iter().find(|&&idx| idx >= count) {
        return Err(SyntaxError::PageOutOfRange { index: bad, count }.into());
    }
    if order.is_empty() {
        return Ok(File::empty());
    }
    let mut edit = Edit::new(file);
    edit.rearrange_pages(order)?;
    Ok(edit.commit())
}

// =========================================================================
// Internal helpers
// =========================================================================

fn lightweight_document(file: &File) -> PdfDocument {
    PdfDocument::new(
        file.clone(),
        LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            cmaps: Arc::new(NoCMaps),
        },
    )
}

fn cached_page_form(
    src: &File,
    page_index: usize,
    dst: &mut Edit,
    graft: &mut Graft,
    cache: &mut HashMap<usize, PageFormObject>,
) -> Result<PageFormObject, ProtectError> {
    if let Some(existing) = cache.get(&page_index) {
        return Ok(existing.clone());
    }
    let built = page_as_form(src, page_index, dst, graft)?;
    cache.insert(page_index, built.clone());
    Ok(built)
}

fn apply_orientation(w: f32, h: f32, orientation: SheetOrientation) -> (f32, f32) {
    let (short, long) = if w <= h { (w, h) } else { (h, w) };
    match orientation {
        SheetOrientation::Portrait => (short, long),
        SheetOrientation::Landscape => (long, short),
        SheetOrientation::Auto => (w, h),
    }
}

fn resolve_sheet_size_for_grid(
    paper: PaperSize,
    orientation: SheetOrientation,
    cols: u32,
    rows: u32,
    margin: f32,
    gutter: f32,
    sample_page: (f32, f32),
) -> Result<(f32, f32), ProtectError> {
    let (base_w, base_h) = paper.validated_dimensions()?;
    match orientation {
        SheetOrientation::Portrait | SheetOrientation::Landscape => {
            Ok(apply_orientation(base_w, base_h, orientation))
        }
        SheetOrientation::Auto => {
            let (pw, ph) = apply_orientation(base_w, base_h, SheetOrientation::Portrait);
            let (lw, lh) = apply_orientation(base_w, base_h, SheetOrientation::Landscape);
            let scale_for = |sw: f32, sh: f32| -> f32 {
                let cw = (sw - 2.0 * margin - (cols - 1) as f32 * gutter) / cols as f32;
                let ch = (sh - 2.0 * margin - (rows - 1) as f32 * gutter) / rows as f32;
                if cw <= 0.0 || ch <= 0.0 {
                    return 0.0;
                }
                (cw / sample_page.0.max(1.0)).min(ch / sample_page.1.max(1.0))
            };
            if scale_for(lw, lh) > scale_for(pw, ph) {
                Ok((lw, lh))
            } else {
                Ok((pw, ph))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn place_in_rect(
    src_w: f32,
    src_h: f32,
    target: Rect,
    scale_mode: ScaleMode,
    scale_factor: f32,
    anchor: Anchor,
    offset_x: f32,
    offset_y: f32,
) -> Matrix {
    let sw = src_w.max(1e-3);
    let sh = src_h.max(1e-3);
    let tw = target.width().max(1e-3);
    let th = target.height().max(1e-3);

    let (sx, sy) = match scale_mode {
        ScaleMode::Fit => {
            let s = (tw / sw).min(th / sh) * scale_factor;
            (s, s)
        }
        ScaleMode::Fill => {
            let s = (tw / sw).max(th / sh) * scale_factor;
            (s, s)
        }
        ScaleMode::None => (scale_factor, scale_factor),
        ScaleMode::Stretch => ((tw / sw) * scale_factor, (th / sh) * scale_factor),
    };

    let drawn_w = sw * sx;
    let drawn_h = sh * sy;
    let (ax, ay) = anchor_origin(target, drawn_w, drawn_h, anchor);
    Matrix::scale(sx, sy).concat(Matrix::translate(ax + offset_x, ay + offset_y))
}

#[allow(clippy::too_many_arguments)]
fn place_rotated_in_page(
    form_w: f32,
    form_h: f32,
    page_w: f32,
    page_h: f32,
    scale: f32,
    rotation_deg: f32,
    anchor: Anchor,
    offset_x: f32,
    offset_y: f32,
) -> Matrix {
    let centered = Matrix::translate(-form_w * 0.5, -form_h * 0.5)
        .concat(Matrix::scale(scale, scale))
        .concat(Matrix::rotate(rotation_deg));
    let rot_box = centered.transform_rect(Rect::new(0.0, 0.0, form_w, form_h));
    let (tx0, ty0) = anchor_origin(
        Rect::new(0.0, 0.0, page_w, page_h),
        rot_box.width(),
        rot_box.height(),
        anchor,
    );
    let dx = tx0 + offset_x - rot_box.x0;
    let dy = ty0 + offset_y - rot_box.y0;
    centered.concat(Matrix::translate(dx, dy))
}

fn anchor_origin(target: Rect, item_w: f32, item_h: f32, anchor: Anchor) -> (f32, f32) {
    let x = match anchor {
        Anchor::TopLeft | Anchor::CenterLeft | Anchor::BottomLeft => target.x0,
        Anchor::TopCenter | Anchor::Center | Anchor::BottomCenter => {
            target.x0 + (target.width() - item_w) * 0.5
        }
        Anchor::TopRight | Anchor::CenterRight | Anchor::BottomRight => target.x1 - item_w,
    };
    let y = match anchor {
        Anchor::BottomLeft | Anchor::BottomCenter | Anchor::BottomRight => target.y0,
        Anchor::CenterLeft | Anchor::Center | Anchor::CenterRight => {
            target.y0 + (target.height() - item_h) * 0.5
        }
        Anchor::TopLeft | Anchor::TopCenter | Anchor::TopRight => target.y1 - item_h,
    };
    (x, y)
}

fn matrix_object(m: Matrix) -> Object {
    read::number_array([m.a, m.b, m.c, m.d, m.e, m.f])
}

fn emit_do_form(ops: &mut String, fm_name: &Name, placement: Matrix, gs_name: Option<&Name>) {
    let n = format_real_f32;
    ops.push_str("q\n");
    if let Some(gs) = gs_name {
        let _ = writeln!(ops, "/{} gs", gs.to_text());
    }
    let _ = writeln!(
        ops,
        "{} {} {} {} {} {} cm\n/{} Do\nQ",
        n(placement.a),
        n(placement.b),
        n(placement.c),
        n(placement.d),
        n(placement.e),
        n(placement.f),
        fm_name.to_text(),
    );
}

fn emit_stroke_rect(ops: &mut String, rect: Rect, width: f32, color: [f32; 3]) {
    let n = format_real_f32;
    let [r, g, b] = color;
    let _ = writeln!(
        ops,
        "q\n{} w {} {} {} RG\n{} {} {} {} re S\nQ",
        n(width),
        n(r.clamp(0.0, 1.0)),
        n(g.clamp(0.0, 1.0)),
        n(b.clamp(0.0, 1.0)),
        n(rect.x0),
        n(rect.y0),
        n(rect.width()),
        n(rect.height()),
    );
}

fn build_sheet_page(
    edit: &mut Edit,
    width: f32,
    height: f32,
    ops: String,
    xobjects: Dict,
    ext_gstates: Dict,
    annots: Vec<Object>,
) -> Dict {
    let mut resources = Dict::new();
    if !xobjects.is_empty() {
        resources.set("XObject", xobjects);
    }
    if !ext_gstates.is_empty() {
        resources.set("ExtGState", ext_gstates);
    }
    let content_ref = add_flate_stream(edit, ops.as_bytes());
    let box_obj = read::rect_object(Rect::new(0.0, 0.0, width, height));

    let mut page = Dict::new();
    page.set("Type", Object::name("Page"));
    page.set("MediaBox", box_obj.clone());
    page.set("CropBox", box_obj);
    page.set("Rotate", 0);
    page.set("Resources", resources);
    page.set("Contents", content_ref);
    if !annots.is_empty() {
        page.set("Annots", annots);
    }
    page
}

fn add_flate_stream(edit: &mut Edit, data: &[u8]) -> ObjRef {
    let mut dict = Dict::new();
    dict.set("Filter", Object::name("FlateDecode"));
    edit.add(Stream::new(dict, encode_flate(data, FLATE_LEVEL)))
}

fn add_opacity_gstate(edit: &mut Edit, opacity: f32) -> ObjRef {
    let clamped = opacity.clamp(0.0, 1.0);
    let mut gs = Dict::new();
    gs.set("Type", Object::name("ExtGState"));
    gs.set("CA", read::number(clamped));
    gs.set("ca", read::number(clamped));
    edit.add(gs)
}

fn ensure_form_transparency_group(edit: &mut Edit, form_ref: ObjRef) -> Result<(), ProtectError> {
    let needs_group = edit
        .file()
        .object(form_ref)
        .as_dict()
        .is_some_and(|d| !d.contains_key("Group"));
    if needs_group {
        let mut group = Dict::new();
        group.set("Type", Object::name("Group"));
        group.set("S", Object::name("Transparency"));
        group.set("I", true);
        edit.update_dict(form_ref, |dict| dict.set("Group", group))?;
    }
    Ok(())
}

fn build_helvetica_form(edit: &mut Edit, width: f32, height: f32, content: &[u8]) -> ObjRef {
    let mut font = Dict::new();
    font.set("Type", Object::name("Font"));
    font.set("Subtype", Object::name("Type1"));
    font.set("BaseFont", Object::name("Helvetica"));
    font.set("Encoding", Object::name("WinAnsiEncoding"));

    let mut fonts = Dict::new();
    fonts.set("F1", font);

    let mut resources = Dict::new();
    resources.set("Font", fonts);

    let mut form_dict = Dict::new();
    form_dict.set("Type", Object::name("XObject"));
    form_dict.set("Subtype", Object::name("Form"));
    form_dict.set("FormType", 1);
    form_dict.set(
        "BBox",
        read::rect_object(Rect::new(0.0, 0.0, width.max(1.0), height.max(1.0))),
    );
    form_dict.set("Resources", resources);
    form_dict.set("Filter", Object::name("FlateDecode"));
    edit.add(Stream::new(form_dict, encode_flate(content, FLATE_LEVEL)))
}

fn fresh_name(dict: &Dict, prefix: &str, counter: &mut usize) -> Name {
    loop {
        *counter += 1;
        let candidate = Name::new(format!("{prefix}{}", *counter));
        if dict.get_bytes(candidate.as_bytes()).is_none() {
            return candidate;
        }
    }
}

fn helvetica_text_width(text: &str, font_size: f32) -> f32 {
    let units: u32 = text
        .chars()
        .map(|ch| {
            let code = ch as u32;
            if (0x20..=0x7E).contains(&code) {
                u32::from(HELVETICA_WIDTHS[(code - 0x20) as usize])
            } else {
                556
            }
        })
        .sum();
    (units as f32 / 1000.0) * font_size
}

fn pdf_literal_win_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let byte = match ch {
            ' '..='~' => ch as u8,
            '\u{00A0}'..='\u{00FF}' => ch as u8,
            '\u{20AC}' => 0x80,
            '\u{2013}' => 0x96,
            '\u{2018}' => 0x91,
            '\u{2019}' => 0x92,
            '\u{201C}' => 0x93,
            '\u{201D}' => 0x94,
            '\u{2022}' => 0x95,
            _ => b'?',
        };
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(byte));
            }
            0x20..=0x7E => out.push(char::from(byte)),
            other => {
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out
}

fn pdf_literal_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match *byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(*byte));
            }
            0x20..=0x7E => out.push(char::from(*byte)),
            other => {
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect();
    single_line.trim().to_owned()
}

fn valid_dpi(dpi: Option<(f32, f32)>) -> (f32, f32) {
    match dpi {
        Some((dx, dy)) if dx.is_finite() && dy.is_finite() && dx > 0.0 && dy > 0.0 => (dx, dy),
        _ => (72.0, 72.0),
    }
}

type EmbeddedImageResult = (ObjRef, u32, u32, Option<(f32, f32)>);

fn embed_stamp_image(
    edit: &mut Edit,
    data: &[u8],
    width: u32,
    height: u32,
) -> Result<EmbeddedImageResult, ProtectError> {
    if detect(data).is_some() {
        return embed_encoded_image(edit, data);
    }
    if width == 0 || height == 0 {
        return Err(ProtectError::InvalidInput(
            "image stamp data is not a recognized image format and width/height are zero",
        ));
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or(ProtectError::LimitExceeded("image stamp dimensions"))?;
    let (model, alpha) = if data.len() == pixels * 3 {
        (SampleModel::Rgb, AlphaMode::None)
    } else if data.len() == pixels * 4 {
        (SampleModel::Rgb, AlphaMode::Straight)
    } else if data.len() == pixels {
        (SampleModel::Gray, AlphaMode::None)
    } else {
        return Err(ProtectError::InvalidInput(
            "raw image stamp buffer length does not match width x height (Gray, RGB, or RGBA)",
        ));
    };
    let stride = (width as usize) * (model.components() + usize::from(alpha != AlphaMode::None));
    let img = ImageData {
        width,
        height,
        bits_per_component: 8,
        model,
        alpha,
        stride,
        data: data.to_vec(),
        icc: None,
        dpi: None,
        orientation: 1,
    };
    let obj_ref = image_data_to_pdf_xobject(edit, &img)?;
    Ok((obj_ref, width, height, None))
}

fn embed_encoded_image(
    edit: &mut Edit,
    image_bytes: &[u8],
) -> Result<EmbeddedImageResult, ProtectError> {
    // Fast lossless passthrough for standard 8-bit Gray/RGB JPEG streams.
    if detect(image_bytes) == Some(ImageFormat::Jpeg) {
        let meta = image_info(image_bytes)?;
        if meta.bits_per_component == 8
            && matches!(meta.model, SampleModel::Gray | SampleModel::Rgb)
        {
            let cs = match meta.model {
                SampleModel::Gray => "DeviceGray",
                _ => "DeviceRGB",
            };
            let mut dict = Dict::new();
            dict.set("Type", Object::name("XObject"));
            dict.set("Subtype", Object::name("Image"));
            dict.set("Width", meta.width);
            dict.set("Height", meta.height);
            dict.set("BitsPerComponent", 8);
            dict.set("ColorSpace", Object::name(cs));
            dict.set("Filter", Object::name("DCTDecode"));
            let obj_ref = edit.add(Stream::new(dict, image_bytes.to_vec()));
            return Ok((obj_ref, meta.width, meta.height, meta.dpi));
        }
    }

    let decoded = decode_image(image_bytes, &DecodeOptions::default())?;
    let dpi = decoded.dpi;
    let w = decoded.width;
    let h = decoded.height;
    let obj_ref = image_data_to_pdf_xobject(edit, &decoded)?;
    Ok((obj_ref, w, h, dpi))
}

fn image_data_to_pdf_xobject(edit: &mut Edit, img: &ImageData) -> Result<ObjRef, ProtectError> {
    let w = img.width as usize;
    let h = img.height as usize;
    if w == 0 || h == 0 {
        return Err(ProtectError::InvalidInput("image has zero pixels"));
    }

    // Fast path: 1-bit opaque grayscale.
    if img.bits_per_component == 1 && img.model == SampleModel::Gray && img.alpha == AlphaMode::None
    {
        let row_len = w.div_ceil(8);
        let mut packed = Vec::with_capacity(row_len.saturating_mul(h));
        for y in 0..img.height {
            let row = img.row(y).unwrap_or_default();
            packed.extend_from_slice(&row[..row_len.min(row.len())]);
            if row.len() < row_len {
                packed.resize(packed.len() + (row_len - row.len()), 0);
            }
        }
        let mut dict = Dict::new();
        dict.set("Type", Object::name("XObject"));
        dict.set("Subtype", Object::name("Image"));
        dict.set("Width", img.width);
        dict.set("Height", img.height);
        dict.set("BitsPerComponent", 1);
        dict.set("ColorSpace", Object::name("DeviceGray"));
        dict.set("Filter", Object::name("FlateDecode"));
        return Ok(edit.add(Stream::new(dict, encode_flate(&packed, FLATE_LEVEL))));
    }

    let (cs_name, out_ch) = match &img.model {
        SampleModel::Gray => ("DeviceGray", 1_usize),
        SampleModel::Cmyk => ("DeviceCMYK", 4_usize),
        _ => ("DeviceRGB", 3_usize),
    };
    let has_alpha = img.alpha != AlphaMode::None;
    let pixel_count = w
        .checked_mul(h)
        .ok_or(ProtectError::LimitExceeded("image pixel count"))?;
    let mut color_buf = Vec::with_capacity(pixel_count.saturating_mul(out_ch));
    let mut alpha_buf = has_alpha.then(|| Vec::with_capacity(pixel_count));

    let src_color_ch = img.model.components();
    let src_spp = img.samples_per_pixel();
    let sample_at = |row: &[u8], idx: usize| -> u8 {
        match img.bits_per_component {
            1 => {
                let byte = row.get(idx / 8).copied().unwrap_or(0);
                if byte & (0x80 >> (idx % 8)) != 0 {
                    255
                } else {
                    0
                }
            }
            16 => {
                let off = idx * 2;
                row.get(off).copied().unwrap_or(0)
            }
            _ => row.get(idx).copied().unwrap_or(0),
        }
    };

    for y in 0..img.height {
        let row = img.row(y).unwrap_or_default();
        match &img.model {
            SampleModel::Indexed { palette } => {
                let step = 1 + usize::from(has_alpha);
                for x in 0..w {
                    let pal_idx = usize::from(row.get(x * step).copied().unwrap_or(0)) * 3;
                    let rgb = palette.get(pal_idx..pal_idx + 3).unwrap_or(&[0, 0, 0]);
                    color_buf.extend_from_slice(rgb);
                    if let Some(abuf) = &mut alpha_buf {
                        abuf.push(row.get(x * step + 1).copied().unwrap_or(255));
                    }
                }
            }
            _ => {
                for x in 0..w {
                    let base = x * src_spp;
                    let alpha = if has_alpha {
                        sample_at(row, base + src_color_ch)
                    } else {
                        255
                    };
                    let unpremul = |c: u8| -> u8 {
                        if img.alpha == AlphaMode::Premultiplied && alpha > 0 && alpha < 255 {
                            ((u32::from(c) * 255 + u32::from(alpha) / 2) / u32::from(alpha))
                                .min(255) as u8
                        } else {
                            c
                        }
                    };
                    for ch in 0..out_ch {
                        let raw = if ch < src_color_ch {
                            sample_at(row, base + ch)
                        } else if src_color_ch > 0 {
                            sample_at(row, base)
                        } else {
                            0
                        };
                        color_buf.push(unpremul(raw));
                    }
                    if let Some(abuf) = &mut alpha_buf {
                        abuf.push(alpha);
                    }
                }
            }
        }
    }

    let smask_ref = alpha_buf
        .filter(|abuf| abuf.iter().any(|&a| a < 255))
        .map(|abuf| {
            let mut mdict = Dict::new();
            mdict.set("Type", Object::name("XObject"));
            mdict.set("Subtype", Object::name("Image"));
            mdict.set("Width", img.width);
            mdict.set("Height", img.height);
            mdict.set("BitsPerComponent", 8);
            mdict.set("ColorSpace", Object::name("DeviceGray"));
            mdict.set("Filter", Object::name("FlateDecode"));
            edit.add(Stream::new(mdict, encode_flate(&abuf, FLATE_LEVEL)))
        });

    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", img.width);
    dict.set("Height", img.height);
    dict.set("BitsPerComponent", 8);
    dict.set("ColorSpace", Object::name(cs_name));
    dict.set("Filter", Object::name("FlateDecode"));
    if let Some(sm) = smask_ref {
        dict.set("SMask", sm);
    }
    Ok(edit.add(Stream::new(dict, encode_flate(&color_buf, FLATE_LEVEL))))
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}

    assert_shared::<Anchor>();
    assert_shared::<BatesOptions>();
    assert_shared::<BindingEdge>();
    assert_shared::<BookletMarks>();
    assert_shared::<BookletOptions>();
    assert_shared::<BookletPagesPerSide>();
    assert_shared::<CellBorder>();
    assert_shared::<CollateOptions>();
    assert_shared::<CollateOrder>();
    assert_shared::<CutOptions>();
    assert_shared::<HeaderFooterBand>();
    assert_shared::<HeaderFooterOptions>();
    assert_shared::<ImagePageOptions>();
    assert_shared::<ImagePageSize>();
    assert_shared::<NdownOptions>();
    assert_shared::<NupOptions>();
    assert_shared::<NupReadingOrder>();
    assert_shared::<OverlayMode>();
    assert_shared::<OverlayOptions>();
    assert_shared::<PageFormObject>();
    assert_shared::<PaperSize>();
    assert_shared::<ResizeOptions>();
    assert_shared::<ScaleMode>();
    assert_shared::<SheetOrientation>();
    assert_shared::<StampContent>();
    assert_shared::<StampFilter>();
    assert_shared::<StampId>();
    assert_shared::<StampInfo>();
    assert_shared::<StampKind>();
    assert_shared::<StampLayer>();
    assert_shared::<StampOptions>();
    assert_shared::<StampPlacement>();
    assert_shared::<TransformedLink>();
};

#[cfg(test)]
mod tests {
    use rupdf_codec::image::encode::{jpeg as encode_jpeg, png as encode_png};
    use rupdf_display::{
        Destination, DestinationView, Device, Event, PageOptions, ReplayOptions, TraceDevice,
    };

    use super::*;
    use crate::protect::navigation::set_outline;
    use crate::protect::testing::{open_text, page_file, stream};
    use crate::syntax::OpenOptions;

    fn reopen(file: &File) -> File {
        let bytes = write_pdf(file, &WriteOptions::default()).expect("writes valid PDF");
        File::open(Arc::from(bytes), &OpenOptions::default()).expect("reopens written PDF")
    }

    fn extract_page_text(file: &File, page_idx: usize) -> String {
        let doc = PdfDocument::from(file.clone());
        let list = doc
            .display_list(page_idx, &PageOptions::default())
            .expect("builds display list");
        let mut out = String::new();
        for ev in list.events() {
            if let Event::FillText { text, .. } = ev {
                for span in &text.spans {
                    out.push_str(span.text());
                }
            }
        }
        out
    }

    fn trace_page(file: &File, page_idx: usize) -> String {
        let doc = PdfDocument::from(file.clone());
        let list = doc
            .display_list(page_idx, &PageOptions::default())
            .expect("builds display list");
        let mut device = TraceDevice::new(Vec::new());
        list.replay(&mut device, &ReplayOptions::default())
            .expect("replays trace");
        device.finish().expect("finishes trace");
        String::from_utf8(device.into_inner()).expect("UTF-8 trace")
    }

    fn multi_page_text_and_links(count: usize) -> File {
        let mut objs = String::new();
        let mut kids = String::new();
        let font_id = 10_u32;
        objs.push_str(
            "10 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>endobj\n",
        );
        let mut next = 11_u32;
        for i in 0..count {
            let page_id = next;
            let content_id = next + 1;
            let link_id = next + 2;
            next += 3;
            let _ = write!(kids, "{page_id} 0 R ");
            let label = format!("Page-{} Hello", i + 1);
            let content =
                format!("0.1 0.2 0.3 rg 10 10 30 20 re f BT /F1 12 Tf 20 60 Td ({label}) Tj ET");
            let uri = format!("https://example.org/p{}", i + 1);
            let _ = writeln!(
                objs,
                "{page_id} 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]\
                 /Resources<</Font<</F1 {font_id} 0 R>>>>\
                 /Contents {content_id} 0 R/Annots[{link_id} 0 R]>>endobj"
            );
            let _ = writeln!(objs, "{content_id} 0 obj{}endobj", stream("", &content));
            let _ = writeln!(
                objs,
                "{link_id} 0 obj<</Type/Annot/Subtype/Link/Rect[20 20 80 40]\
                 /A<</S/URI/URI({uri})>>>>endobj"
            );
        }
        open_text(&format!(
            "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
             2 0 obj<</Type/Pages/Kids[{kids}]/Count {count}>>endobj\n{objs}"
        ))
    }

    #[test]
    fn nup_preserves_text_and_transformed_link_coordinates() {
        let src = multi_page_text_and_links(2);
        let mut opts = NupOptions::new(2, 1);
        opts.paper = PaperSize::Custom(400.0, 100.0);
        opts.orientation = SheetOrientation::Landscape;
        opts.margin = 0.0;
        opts.gutter = 0.0;
        opts.border = CellBorder::solid(0.5, [0.0, 0.0, 0.0]);

        let imposed = reopen(&nup(&src, &opts).expect("imposes 2-up"));
        assert_eq!(imposed.page_count(), 1);
        assert_eq!(
            imposed.page(0).expect("sheet").media_box(&imposed),
            Rect::new(0.0, 0.0, 400.0, 100.0)
        );

        let text = extract_page_text(&imposed, 0);
        assert!(
            text.contains("Page-1 Hello"),
            "missing page 1 text: {text:?}"
        );
        assert!(
            text.contains("Page-2 Hello"),
            "missing page 2 text: {text:?}"
        );

        let doc = PdfDocument::from(imposed);
        let links = doc.links(0).expect("reads links");
        assert_eq!(links.len(), 2);

        // Cell 0 is `[0..200]`, cell 1 is `[200..400]`; source PDF link `[20 20 80 40]` maps
        // to page-space `[20, 60, 80, 80]` on left and `[220, 60, 280, 80]` on right.
        let mut by_x: Vec<(Rect, LinkTarget)> = links
            .into_iter()
            .map(|l| (l.areas[0].bounds(), l.target))
            .collect();
        by_x.sort_by(|a, b| a.0.x0.total_cmp(&b.0.x0));

        assert_eq!(by_x[0].1, LinkTarget::Uri("https://example.org/p1".into()));
        assert!((by_x[0].0.x0 - 20.0).abs() < 1e-2);
        assert!((by_x[0].0.x1 - 80.0).abs() < 1e-2);
        assert!((by_x[0].0.y0 - 60.0).abs() < 1e-2);
        assert!((by_x[0].0.y1 - 80.0).abs() < 1e-2);

        assert_eq!(by_x[1].1, LinkTarget::Uri("https://example.org/p2".into()));
        assert!((by_x[1].0.x0 - 220.0).abs() < 1e-2);
        assert!((by_x[1].0.x1 - 280.0).abs() < 1e-2);
        assert!((by_x[1].0.y0 - 60.0).abs() < 1e-2);
        assert!((by_x[1].0.y1 - 80.0).abs() < 1e-2);
    }

    #[test]
    fn stamp_apply_differs_and_remove_restores_exact_original() {
        let base = multi_page_text_and_links(2);
        let orig_trace_0 = trace_page(&base, 0);
        let orig_trace_1 = trace_page(&base, 1);

        let mut opts = StampOptions::new(StampContent::text(
            "CONFIDENTIAL",
            28.0,
            [0.9, 0.1, 0.1],
            30.0,
        ));
        opts.placement.opacity = 0.5;
        let (stamped, id) = apply_stamp(&base, &opts).expect("applies stamp");
        let stamped = reopen(&stamped);

        let listed = list_stamps(&stamped);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].pages, vec![0, 1]);

        // Stamped output must visibly differ from the original page trace.
        assert_ne!(trace_page(&stamped, 0), orig_trace_0);
        assert!(extract_page_text(&stamped, 0).contains("CONFIDENTIAL"));

        // Removing the stamp restores the exact original page picture.
        let (restored, removed) =
            remove_stamps(&stamped, StampFilter::ById(id)).expect("removes stamp");
        let restored = reopen(&restored);
        assert_eq!(removed, 2);
        assert!(list_stamps(&restored).is_empty());
        assert_eq!(trace_page(&restored, 0), orig_trace_0);
        assert_eq!(trace_page(&restored, 1), orig_trace_1);
    }

    #[test]
    fn headers_footers_and_bates_are_searchable_and_removable() {
        let base = multi_page_text_and_links(3);
        let orig_trace = trace_page(&base, 0);

        let hf = HeaderFooterOptions {
            header: HeaderFooterBand {
                center: Some("Doc Page {page} of {pages}".into()),
                ..HeaderFooterBand::default()
            },
            footer: HeaderFooterBand {
                right: Some("{bates}".into()),
                ..HeaderFooterBand::default()
            },
            bates: BatesOptions {
                prefix: "EXH-".into(),
                suffix: "-A".into(),
                digits: 4,
                start: 10,
            },
            kind: StampKind::Bates,
            ..HeaderFooterOptions::default()
        };

        let (stamped, id) = apply_header_footer(&base, &hf).expect("applies bates/header");
        let stamped = reopen(&stamped);
        let p0 = extract_page_text(&stamped, 0);
        let p2 = extract_page_text(&stamped, 2);
        assert!(p0.contains("Doc Page 1 of 3"), "got {p0:?}");
        assert!(p0.contains("EXH-0010-A"), "got {p0:?}");
        assert!(p2.contains("EXH-0012-A"), "got {p2:?}");

        let (cleaned, removed) =
            remove_stamps(&stamped, StampFilter::ByKind(StampKind::Bates)).expect("removes bates");
        assert_eq!(removed, 3);
        assert!(list_stamps(&cleaned).is_empty());
        assert_eq!(trace_page(&cleaned, 0), orig_trace);
        assert!(!id.as_str().is_empty());
    }

    #[test]
    fn booklet_supports_2up_4up_8up_and_blank_padding() {
        let doc5 = multi_page_text_and_links(5);

        // 5 pages padded to 8 -> 2 physical sheets -> 4 output sides.
        let opts2 = BookletOptions {
            marks: BookletMarks::FoldAndCrop,
            ..BookletOptions::default()
        };
        let b2 = reopen(&booklet(&doc5, &opts2).expect("2-up booklet"));
        assert_eq!(b2.page_count(), 4);
        // Front of outer sheet has Page-1 (right) and blank (left, since padded to 8).
        let side0 = extract_page_text(&b2, 0);
        assert!(side0.contains("Page-1 Hello"), "side0: {side0:?}");

        // 4-up quarto: 5 pages padded to 8 -> 1 physical leaf -> 2 output sides.
        let opts4 = BookletOptions {
            pages_per_side: BookletPagesPerSide::Four,
            ..BookletOptions::default()
        };
        let b4 = reopen(&booklet(&doc5, &opts4).expect("4-up booklet"));
        assert_eq!(b4.page_count(), 2);

        // 8-up octavo: 5 pages padded to 16 -> 1 physical leaf -> 2 output sides.
        let opts8 = BookletOptions {
            pages_per_side: BookletPagesPerSide::Eight,
            binding: BindingEdge::Right,
            ..BookletOptions::default()
        };
        let b8 = reopen(&booklet(&doc5, &opts8).expect("8-up booklet"));
        assert_eq!(b8.page_count(), 2);
    }

    #[test]
    fn overlay_underlay_and_resize_pages_produce_valid_pdfs() {
        let base = multi_page_text_and_links(2);
        let stamp_doc = multi_page_text_and_links(1);

        let ov_opts = OverlayOptions {
            opacity: 0.6,
            mode: OverlayMode::RepeatFirst,
            ..OverlayOptions::default()
        };
        let ov = reopen(&overlay(&base, &stamp_doc, &ov_opts).expect("overlays"));
        assert_eq!(ov.page_count(), 2);
        assert!(extract_page_text(&ov, 1).contains("Page-2 Hello"));
        assert!(extract_page_text(&ov, 1).contains("Page-1 Hello"));

        let ul = reopen(&underlay(&base, &stamp_doc, &ov_opts).expect("underlays"));
        assert_eq!(ul.page_count(), 2);

        let mut r_opts = ResizeOptions::new(PaperSize::Letter);
        r_opts.margin = 18.0;
        let resized = reopen(&resize_pages(&base, &r_opts).expect("resizes"));
        assert_eq!(resized.page_count(), 2);
        let mb = resized.page(0).expect("p0").media_box(&resized);
        assert!((mb.width() - 612.0).abs() < 0.1 && (mb.height() - 792.0).abs() < 0.1);
        let doc = PdfDocument::from(resized);
        assert_eq!(doc.links(0).expect("links").len(), 1);
    }

    #[test]
    fn split_every_n_bookmarks_and_max_bytes() {
        let base = multi_page_text_and_links(5);

        let chunks = split_every_n(&base, 2).expect("split every 2");
        assert_eq!(chunks.len(), 3);
        assert_eq!(reopen(&chunks[0]).page_count(), 2);
        assert_eq!(reopen(&chunks[1]).page_count(), 2);
        assert_eq!(reopen(&chunks[2]).page_count(), 1);

        // Add bookmarks at page 0 and page 3.
        let outline = vec![
            OutlineItem {
                title: "Chapter 1".into(),
                target: Some(LinkTarget::Internal(Destination {
                    page: 0,
                    view: DestinationView::Fit,
                })),
                open: true,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            },
            OutlineItem {
                title: "Chapter 2".into(),
                target: Some(LinkTarget::Internal(Destination {
                    page: 3,
                    view: DestinationView::Fit,
                })),
                open: true,
                bold: false,
                italic: false,
                color: None,
                children: Vec::new(),
            },
        ];
        let with_bm = set_outline(&base, &outline).expect("sets outline");
        let bm_parts = split_by_bookmarks(&with_bm, 1).expect("splits by bookmarks");
        assert_eq!(bm_parts.len(), 2);
        assert_eq!(bm_parts[0].0, "Chapter 1");
        assert_eq!(reopen(&bm_parts[0].1).page_count(), 3);
        assert_eq!(bm_parts[1].0, "Chapter 2");
        assert_eq!(reopen(&bm_parts[1].1).page_count(), 2);

        // Split by a tight byte budget so multiple parts are emitted, preserving all 5 pages.
        let full_bytes = write_pdf(&base, &WriteOptions::default())
            .expect("writes")
            .len();
        let max_b = (full_bytes / 2).max(256);
        let byte_parts = split_by_max_bytes(&base, max_b).expect("splits by bytes");
        assert!(byte_parts.len() >= 2);
        let total_pages: usize = byte_parts.iter().map(|p| reopen(p).page_count()).sum();
        assert_eq!(total_pages, 5);
    }

    #[test]
    fn collate_interleave_and_reverse_second() {
        let odds = multi_page_text_and_links(3);
        let evens = multi_page_text_and_links(3);

        let opts = CollateOptions {
            order: CollateOrder::ReverseSecond,
            ..CollateOptions::default()
        };
        let collated = reopen(&collate_interleave(&[&odds, &evens], &opts).expect("collates"));
        assert_eq!(collated.page_count(), 6);
        // Page order: odd[0] (Page-1), even[2] (Page-3), odd[1] (Page-2), even[1] (Page-2), ...
        assert!(extract_page_text(&collated, 0).contains("Page-1"));
        assert!(extract_page_text(&collated, 1).contains("Page-3"));
        assert!(extract_page_text(&collated, 2).contains("Page-2"));
        assert!(extract_page_text(&collated, 5).contains("Page-1"));
    }

    #[test]
    fn image_as_page_supports_png_rgba_and_jpeg_passthrough() {
        let mut rgba =
            ImageData::new(4, 4, 8, SampleModel::Rgb, AlphaMode::Straight, 1024).expect("image");
        for chunk in rgba.data.chunks_exact_mut(4) {
            chunk.copy_from_slice(&[200, 100, 50, 180]);
        }
        let png_bytes = encode_png(&rgba).expect("encodes png");

        let with_png = reopen(
            &image_as_page(&File::empty(), &png_bytes, &ImagePageOptions::default())
                .expect("png page"),
        );
        assert_eq!(with_png.page_count(), 1);
        assert_eq!(
            with_png.page(0).expect("p0").media_box(&with_png),
            Rect::new(0.0, 0.0, 4.0, 4.0)
        );

        let mut rgb =
            ImageData::new(8, 8, 8, SampleModel::Rgb, AlphaMode::None, 1024).expect("rgb image");
        rgb.data.fill(128);
        let jpg_bytes = encode_jpeg(&rgb, 85).expect("encodes jpeg");
        let opts = ImagePageOptions {
            sizing: ImagePageSize::paper(
                PaperSize::A4,
                SheetOrientation::Portrait,
                ScaleMode::Fit,
                Anchor::Center,
                36.0,
            ),
            ..ImagePageOptions::default()
        };
        let with_both = reopen(&image_as_page(&with_png, &jpg_bytes, &opts).expect("jpeg page"));
        assert_eq!(with_both.page_count(), 2);
    }

    #[test]
    fn cut_free_lines_ndown_flatten_rotation_copy_and_collect() {
        let base = page_file("", "10 10 20 20 re f", "");

        let cut = reopen(
            &cut_free_lines(&base, &CutOptions::new(vec![0.25, 0.75], vec![0.5]))
                .expect("cuts free lines"),
        );
        assert_eq!(cut.page_count(), 6);

        let down = reopen(&ndown(&base, &NdownOptions::new(2, 2)).expect("ndown 2x2"));
        assert_eq!(down.page_count(), 4);

        // Rotated page with a link annotation -> flatten_rotation preserves visual geometry and
        // link page-space position while setting `/Rotate 0`.
        let rot_file = open_text(&format!(
            "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
             2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
             3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 200]/Rotate 90\
             /Contents 4 0 R/Annots[5 0 R]>>endobj\n\
             4 0 obj{}endobj\n\
             5 0 obj<</Type/Annot/Subtype/Link/Rect[10 160 30 190]\
             /A<</S/URI/URI(https://example.org/rot)>>>>endobj\n",
            stream("", "10 160 20 30 re f")
        ));
        let before_trace = trace_page(&rot_file, 0);
        let before_links = PdfDocument::from(rot_file.clone())
            .links(0)
            .expect("before links");

        let flat = reopen(&flatten_rotation(&rot_file, None).expect("flattens rotation"));
        let p0 = flat.page(0).expect("page 0");
        assert_eq!(p0.geometry(&flat).rotation(), 0);
        assert_eq!(p0.geometry(&flat).size(), (200.0, 100.0));
        assert_eq!(trace_page(&flat, 0), before_trace);
        let after_links = PdfDocument::from(flat).links(0).expect("after links");
        assert_eq!(after_links.len(), 1);
        assert_eq!(
            after_links[0].areas[0].bounds(),
            before_links[0].areas[0].bounds()
        );

        // Copy page and collect pages.
        let two = multi_page_text_and_links(2);
        let copied = reopen(&copy_page(&two, 0, 2).expect("copies page 0 to end"));
        assert_eq!(copied.page_count(), 3);
        assert!(extract_page_text(&copied, 2).contains("Page-1 Hello"));

        let collected = reopen(&collect_pages(&two, &[1, 0, 1]).expect("collects pages"));
        assert_eq!(collected.page_count(), 3);
        assert!(extract_page_text(&collected, 0).contains("Page-2 Hello"));
        assert!(extract_page_text(&collected, 1).contains("Page-1 Hello"));
        assert!(extract_page_text(&collected, 2).contains("Page-2 Hello"));
    }
}
