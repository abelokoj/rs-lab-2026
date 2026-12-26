//! Object-level editing of a `PDF` page's top-level content stream.
//!
//! [`PageEditor`] parses a page's decoded content stream into [`PageObject`] entries with stable,
//! 1-based monotonic [`PageObjectId`] values and exact byte spans (`Range<usize>`) into the raw
//! stream. Operations such as [`PageEditor::transform_object`], [`PageEditor::recolor_object`],
//! [`PageEditor::delete_object`], [`PageEditor::replace_image`], and
//! [`PageEditor::find_and_replace_text`] splice only the modified spans back during
//! [`PageEditor::commit`], leaving every untouched object's raw content-stream bytes preserved
//! bit-for-bit.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageFormat, SampleModel, decode_image, detect, info,
};
use rupdf_core::page_space::PageGeometry;
use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};
use rupdf_display::FillRule;
use rupdf_font::WritingMode;

use super::document::{page_content, page_resources};
use super::error::ContentError;
use super::operation::{
    Operation, OperationParser, PaintTarget, PathPainting, TextMode, read_operation,
    write_operations,
};
use super::read::{self, lookup};
use super::state::{ColorAccess, Env, GraphicsState, StateStack};
use crate::resource::{Loader, LoaderOptions, PdfFont};
use crate::syntax::{
    ContentItem, ContentParser, Dict, Edit, File, Name, ObjRef, Object, PdfString, Stream,
    is_whitespace,
};
use crate::writer::StandardFont;

const FLATE_LEVEL: u8 = 6;
const IDENTITY_EPSILON: f32 = 1e-5;
const MAX_JOINED: usize = 8;
const MAX_OPERATOR: usize = 3;

const OPERATORS: [&[u8]; 73] = [
    b"b", b"B", b"b*", b"B*", b"BDC", b"BI", b"BMC", b"BT", b"BX", b"c", b"cm", b"CS", b"cs", b"d",
    b"d0", b"d1", b"Do", b"DP", b"EI", b"EMC", b"ET", b"EX", b"f", b"F", b"f*", b"G", b"g", b"gs",
    b"h", b"i", b"ID", b"j", b"J", b"K", b"k", b"l", b"m", b"M", b"MP", b"n", b"q", b"Q", b"re",
    b"RG", b"rg", b"ri", b"s", b"S", b"SC", b"sc", b"SCN", b"scn", b"sh", b"T*", b"Tc", b"Td",
    b"TD", b"Tf", b"Tj", b"TJ", b"TL", b"Tm", b"Tr", b"Ts", b"Tw", b"Tz", b"v", b"w", b"W", b"W*",
    b"y", b"'", b"\"",
];

/// Stable 1-based identifier assigned to a painted object in stream order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageObjectId(pub u32);

/// Category of a top-level painted [`PageObject`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PageObjectKind {
    /// A `BT ... ET` text object.
    Text,
    /// A painted vector path (`S`, `s`, `f`, `F`, `f*`, `B`, `B*`, `b`, `b*`).
    Path,
    /// An image `XObject` (`Do`) or inline image (`BI ... ID ... EI`).
    Image,
    /// A form `XObject` (`Do`).
    Form,
    /// A shading fill (`sh`).
    Shading,
}

/// Device color used when recoloring or inserting page objects.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum PageObjectColor {
    /// `DeviceGray` component in `0.0..=1.0`.
    Gray(f32),
    /// `DeviceRGB` components in `0.0..=1.0`.
    Rgb(f32, f32, f32),
    /// `DeviceCMYK` components in `0.0..=1.0`.
    Cmyk(f32, f32, f32, f32),
}

impl PageObjectColor {
    fn fill_op(self) -> Operation {
        match self {
            Self::Gray(g) => Operation::Gray(PaintTarget::Fill, g.clamp(0.0, 1.0)),
            Self::Rgb(r, g, b) => Operation::Rgb(
                PaintTarget::Fill,
                [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)],
            ),
            Self::Cmyk(c, m, y, k) => Operation::Cmyk(
                PaintTarget::Fill,
                [
                    c.clamp(0.0, 1.0),
                    m.clamp(0.0, 1.0),
                    y.clamp(0.0, 1.0),
                    k.clamp(0.0, 1.0),
                ],
            ),
        }
    }

    fn stroke_op(self) -> Operation {
        match self {
            Self::Gray(g) => Operation::Gray(PaintTarget::Stroke, g.clamp(0.0, 1.0)),
            Self::Rgb(r, g, b) => Operation::Rgb(
                PaintTarget::Stroke,
                [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)],
            ),
            Self::Cmyk(c, m, y, k) => Operation::Cmyk(
                PaintTarget::Stroke,
                [
                    c.clamp(0.0, 1.0),
                    m.clamp(0.0, 1.0),
                    y.clamp(0.0, 1.0),
                    k.clamp(0.0, 1.0),
                ],
            ),
        }
    }
}

/// One painted top-level object discovered in a `PDF` page's content stream.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PageObject {
    /// Stable 1-based identifier in stream order.
    pub id: PageObjectId,
    /// Kind of painted object.
    pub kind: PageObjectKind,
    /// Bounding rectangle in page space (origin top-left, y down).
    pub bounds: Rect,
    /// Current transformation matrix mapping the object's local space to page space.
    pub ctm: Matrix,
    /// Decoded text string for [`PageObjectKind::Text`] objects.
    pub text: Option<String>,
    /// Resource dictionary key name for fonts, `XObject`s, or shadings, when named.
    pub resource_name: Option<String>,
    /// Exact byte span into the decoded original page content stream.
    ///
    /// Newly inserted objects that did not originate from the original stream carry an empty
    /// span at the end of the original stream.
    pub byte_span: Range<usize>,
}

/// Specification for inserting a new text object with [`PageEditor::insert_text_object`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct InsertTextSpec {
    /// Text to draw (explicit `\n` starts a new line).
    pub text: String,
    /// Baseline origin of the first line in page space (origin top-left, y down).
    pub origin: Point,
    /// Font size in points.
    pub font_size: f32,
    /// Standard 14 font name (e.g. `"Helvetica"`, `"Times-Roman"`, `"Courier"`).
    pub font_name: String,
    /// Fill color for the text.
    pub color: PageObjectColor,
    /// Optional maximum line width in points for automatic word wrapping.
    pub max_width: Option<f32>,
    /// Optional explicit line leading in points (defaults to `font_size * 1.2`).
    pub line_height: Option<f32>,
}

impl InsertTextSpec {
    /// Creates a black `Helvetica` text specification at `origin`.
    #[must_use]
    pub fn new(text: impl Into<String>, origin: Point, font_size: f32) -> Self {
        Self {
            text: text.into(),
            origin,
            font_size,
            font_name: "Helvetica".to_owned(),
            color: PageObjectColor::Gray(0.0),
            max_width: None,
            line_height: None,
        }
    }

    /// Sets the standard font name (e.g. `"Helvetica-Bold"`, `"Times-Roman"`, `"Courier"`).
    #[must_use]
    pub fn with_font_name(mut self, name: impl Into<String>) -> Self {
        self.font_name = name.into();
        self
    }

    /// Sets the fill color of the inserted text.
    #[must_use]
    pub const fn with_color(mut self, color: PageObjectColor) -> Self {
        self.color = color;
        self
    }

    /// Enables word wrapping at `max_width` points.
    #[must_use]
    pub const fn with_max_width(mut self, max_width: f32) -> Self {
        self.max_width = Some(max_width);
        self
    }

    /// Sets explicit line leading in points.
    #[must_use]
    pub const fn with_line_height(mut self, line_height: f32) -> Self {
        self.line_height = Some(line_height);
        self
    }
}

/// How an inserted vector path is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PathPaintMode {
    /// Fill only, using the given winding rule.
    Fill(FillRule),
    /// Stroke only.
    #[default]
    Stroke,
    /// Both fill and stroke, using the given winding rule.
    FillStroke(FillRule),
}

/// Styling specification for [`PageEditor::insert_path_object`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct InsertPathSpec {
    /// Whether to fill, stroke, or both.
    pub paint: PathPaintMode,
    /// Optional fill color.
    pub fill_color: Option<PageObjectColor>,
    /// Optional stroke color.
    pub stroke_color: Option<PageObjectColor>,
    /// Stroke line width in points.
    pub line_width: f32,
}

impl Default for InsertPathSpec {
    fn default() -> Self {
        Self::stroke(PageObjectColor::Gray(0.0), 1.0)
    }
}

impl InsertPathSpec {
    /// Creates a stroke-only path style.
    #[must_use]
    pub const fn stroke(color: PageObjectColor, line_width: f32) -> Self {
        Self {
            paint: PathPaintMode::Stroke,
            fill_color: None,
            stroke_color: Some(color),
            line_width,
        }
    }

    /// Creates a non-zero fill-only path style.
    #[must_use]
    pub const fn fill(color: PageObjectColor) -> Self {
        Self {
            paint: PathPaintMode::Fill(FillRule::NonZero),
            fill_color: Some(color),
            stroke_color: None,
            line_width: 0.0,
        }
    }

    /// Creates a combined non-zero fill and stroke path style.
    #[must_use]
    pub const fn fill_and_stroke(
        fill_color: PageObjectColor,
        stroke_color: PageObjectColor,
        line_width: f32,
    ) -> Self {
        Self {
            paint: PathPaintMode::FillStroke(FillRule::NonZero),
            fill_color: Some(fill_color),
            stroke_color: Some(stroke_color),
            line_width,
        }
    }
}

/// Case-matching policy for [`PageEditor::find_and_replace_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum CaseSensitivity {
    /// Match exact character case.
    #[default]
    Sensitive,
    /// Match ignoring ASCII and Unicode case differences.
    Insensitive,
}

/// Line-reflow policy for [`PageEditor::find_and_replace_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TextReflowMode {
    /// Reflow text lines within the original line/column width using glyph widths.
    #[default]
    WrapToColumn,
    /// Replace text inline without wrapping onto additional lines.
    SingleLine,
}

/// Options controlling [`PageEditor::find_and_replace_text`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TextReplaceOptions {
    /// Case sensitivity for substring search.
    pub case: CaseSensitivity,
    /// How replaced text reflows when length changes.
    pub reflow: TextReflowMode,
    /// Optional cap on total occurrences replaced across the page.
    pub max_replacements: Option<usize>,
}

impl TextReplaceOptions {
    /// Creates default text replacement options (case-sensitive, column reflow, unlimited).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            case: CaseSensitivity::Sensitive,
            reflow: TextReflowMode::WrapToColumn,
            max_replacements: None,
        }
    }
}

/// Summary returned by [`PageEditor::find_and_replace_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TextReplaceReport {
    /// Number of substring occurrences replaced.
    pub occurrences_replaced: usize,
    /// Number of text objects modified.
    pub objects_modified: usize,
    /// Number of text objects whose line layout reflowed.
    pub lines_reflowed: usize,
}

/// Encoded `PDF` image ready to emit during [`PageEditor::commit`].
#[derive(Debug, Clone)]
struct BuiltImage {
    dict: Dict,
    data: Vec<u8>,
    smask: Option<(Dict, Vec<u8>)>,
}

/// Metadata retained for text objects to support width-aware reflow and re-encoding.
#[derive(Debug, Clone)]
struct TextMeta {
    font_name: Option<Name>,
    font: Option<Arc<PdfFont>>,
    font_size: f32,
    char_spacing: f32,
    word_spacing: f32,
    horizontal_scale: f32,
    leading: f32,
    rise: f32,
    mode: TextMode,
    start_matrix: Matrix,
    orig_line_count: usize,
    orig_max_line_width: f32,
    has_own_font_op: bool,
    inner_color_ops: Vec<Operation>,
    inner_state_tail: Vec<Operation>,
}

#[derive(Debug, Clone)]
enum ObjectSource {
    Original(Range<usize>),
    Appended(Vec<u8>),
}

#[derive(Debug, Clone)]
struct ObjectMeta {
    source: ObjectSource,
    orig_ctm: Matrix,
    orig_bounds: Rect,
    local_bounds: Rect,
    transform: Matrix,
    recolor: Option<PageObjectColor>,
    replaced_bytes: Option<Vec<u8>>,
    /// When a painted path also applied a clip (`W`/`W*`), keep its clip-only ops on deletion.
    clip_fallback: Option<Vec<u8>>,
    text_meta: Option<TextMeta>,
}

#[derive(Debug, Clone)]
struct DeletedOriginal {
    span: Range<usize>,
    clip_fallback: Option<Vec<u8>>,
    state_tail: Vec<Operation>,
}

/// Span-preserving editor for a single `PDF` page's top-level content stream.
#[derive(Debug, Clone)]
pub struct PageEditor {
    file: File,
    page_id: ObjRef,
    geometry: PageGeometry,
    original_content: Vec<u8>,
    resources: Arc<Dict>,
    objects: Vec<PageObject>,
    meta: Vec<ObjectMeta>,
    deleted_originals: Vec<DeletedOriginal>,
    added_fonts: BTreeMap<Name, StandardFont>,
    added_xobjects: BTreeMap<Name, BuiltImage>,
    replaced_xobjects: BTreeMap<Name, BuiltImage>,
    next_id: u32,
    next_resource_seq: usize,
    end_ctm_is_initial: bool,
}

impl PageEditor {
    /// Opens 0-based `page_index` of `file` for object-level content editing using default
    /// bundled fonts and `CMap` resources.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] if `page_index` is out of range, the page is stored inline in the
    /// page tree, or decoding the page content exceeds limits.
    pub fn open(file: &File, page_index: usize) -> Result<Self, ContentError> {
        let loader = Loader::new(file.clone(), LoaderOptions::default());
        Self::open_with_loader(file, page_index, &loader)
    }

    /// Opens 0-based `page_index` of `file` using an existing resource [`Loader`].
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] if `page_index` is out of range, the page is stored inline in the
    /// page tree, or decoding the page content exceeds limits.
    pub fn open_with_loader(
        file: &File,
        page_index: usize,
        loader: &Loader,
    ) -> Result<Self, ContentError> {
        let page = file.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(ContentError::Unsupported(
                "editing a page stored inline in the page tree",
            ));
        };
        let geometry = page.geometry(file);
        let resources = page_resources(file, &page)?;
        let original_content = page_content(file, &page)?;
        let loader = loader.with_file(file.clone());

        let parsed =
            parse_top_level_objects(file, &loader, &original_content, &resources, geometry);
        let next_id = (parsed.objects.len() as u32).saturating_add(1);

        Ok(Self {
            file: file.clone(),
            page_id,
            geometry,
            original_content,
            resources,
            objects: parsed.objects,
            meta: parsed.meta,
            deleted_originals: Vec::new(),
            added_fonts: BTreeMap::new(),
            added_xobjects: BTreeMap::new(),
            replaced_xobjects: BTreeMap::new(),
            next_id,
            next_resource_seq: 1,
            end_ctm_is_initial: parsed.end_ctm_is_initial,
        })
    }

    /// Returns the page bounds in page space.
    #[must_use]
    pub fn page_bounds(&self) -> Rect {
        self.geometry.bounds()
    }

    /// Returns all active top-level painted objects on the page.
    #[must_use]
    pub fn objects(&self) -> &[PageObject] {
        &self.objects
    }

    /// Looks up an active object by its [`PageObjectId`].
    #[must_use]
    pub fn object(&self, id: PageObjectId) -> Option<&PageObject> {
        self.objects.iter().find(|obj| obj.id == id)
    }

    /// Applies an incremental affine `delta` matrix to the object identified by `id`.
    ///
    /// Only that object's span is wrapped in `q <delta> cm ... Q` on commit. If consecutive
    /// transforms compose back to identity, the wrapper is eliminated completely so untouched
    /// bytes stay bit-for-bit identical.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Unsupported`] if `id` does not exist or `delta` is non-finite.
    pub fn transform_object(
        &mut self,
        id: PageObjectId,
        delta: Matrix,
    ) -> Result<(), ContentError> {
        if !delta.is_finite() {
            return Err(ContentError::Unsupported("non-finite transform matrix"));
        }
        let idx = self.find_index(id)?;
        let meta = &mut self.meta[idx];
        let combined = meta.transform.concat(delta);
        if !combined.is_finite() {
            return Err(ContentError::Unsupported("transform overflow"));
        }
        if is_near_identity(combined) {
            meta.transform = Matrix::IDENTITY;
            self.objects[idx].ctm = meta.orig_ctm;
            self.objects[idx].bounds = meta.orig_bounds;
        } else {
            meta.transform = combined;
            let new_ctm = combined.concat(meta.orig_ctm);
            self.objects[idx].ctm = new_ctm;
            if meta.local_bounds.is_valid() {
                self.objects[idx].bounds = new_ctm.transform_rect(meta.local_bounds);
            }
        }
        Ok(())
    }

    /// Recolors the object identified by `id` without leaking state into sibling objects.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Unsupported`] if `id` does not exist.
    pub fn recolor_object(
        &mut self,
        id: PageObjectId,
        color: PageObjectColor,
    ) -> Result<(), ContentError> {
        let idx = self.find_index(id)?;
        self.meta[idx].recolor = Some(color);
        Ok(())
    }

    /// Deletes the object identified by `id` from the page.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Unsupported`] if `id` does not exist.
    pub fn delete_object(&mut self, id: PageObjectId) -> Result<(), ContentError> {
        let idx = self.find_index(id)?;
        let removed_meta = self.meta.remove(idx);
        let _removed_obj = self.objects.remove(idx);
        if let ObjectSource::Original(span) = removed_meta.source {
            let state_tail = removed_meta
                .text_meta
                .map(|tm| tm.inner_state_tail)
                .unwrap_or_default();
            self.deleted_originals.push(DeletedOriginal {
                span,
                clip_fallback: removed_meta.clip_fallback,
                state_tail,
            });
        }
        Ok(())
    }

    /// Inserts a new text object onto the page and returns its assigned [`PageObjectId`].
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Unsupported`] if `spec.font_size` is not positive and finite.
    pub fn insert_text_object(
        &mut self,
        spec: &InsertTextSpec,
    ) -> Result<PageObjectId, ContentError> {
        if !spec.font_size.is_finite() || spec.font_size <= 0.0 {
            return Err(ContentError::Unsupported("font size must be positive"));
        }
        let std_font = resolve_standard_font(&spec.font_name);
        let font_res_name = self.ensure_standard_font(std_font);
        let leading = spec
            .line_height
            .filter(|h| h.is_finite() && *h > 0.0)
            .unwrap_or(spec.font_size * 1.2);
        let lines = wrap_text_standard(&spec.text, std_font, spec.font_size, spec.max_width);

        let to_pdf = self.geometry.to_pdf();
        let origin_pdf = to_pdf.transform_point(spec.origin);
        let x_axis = to_pdf.transform_vector(Point::new(1.0, 0.0));
        let y_axis = to_pdf.transform_vector(Point::new(0.0, -1.0));
        let tm = Matrix::new(
            x_axis.x,
            x_axis.y,
            y_axis.x,
            y_axis.y,
            origin_pdf.x,
            origin_pdf.y,
        );

        let mut ops = Vec::with_capacity(lines.len() * 2 + 8);
        ops.push(Operation::BeginText);
        ops.push(spec.color.fill_op());
        ops.push(Operation::Font {
            name: font_res_name.clone(),
            size: spec.font_size,
        });
        ops.push(Operation::Leading(leading));
        ops.push(Operation::TextMatrix(tm));
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                ops.push(Operation::NextLine);
            }
            ops.push(Operation::ShowText(PdfString::new(encode_win_ansi(line))));
        }
        ops.push(Operation::EndText);
        let raw_bytes = write_operations(&ops);

        let max_width = lines
            .iter()
            .map(|l| measure_standard_width(l, std_font, spec.font_size))
            .fold(0.0_f32, f32::max);
        let local_min_y =
            -(leading * (lines.len().saturating_sub(1) as f32)) - spec.font_size * 0.25;
        let local_max_y = spec.font_size * 0.85;
        let local_bounds =
            tm.transform_rect(Rect::new(0.0, local_min_y, max_width.max(1.0), local_max_y));
        let to_page = self.geometry.to_page();
        let bounds = to_page.transform_rect(local_bounds);

        let id = self.alloc_id();
        let end = self.original_content.len();
        self.objects.push(PageObject {
            id,
            kind: PageObjectKind::Text,
            bounds,
            ctm: to_page,
            text: Some(lines.join("\n")),
            resource_name: Some(font_res_name.to_text().into_owned()),
            byte_span: end..end,
        });
        self.meta.push(ObjectMeta {
            source: ObjectSource::Appended(raw_bytes),
            orig_ctm: to_page,
            orig_bounds: bounds,
            local_bounds,
            transform: Matrix::IDENTITY,
            recolor: None,
            replaced_bytes: None,
            clip_fallback: None,
            text_meta: Some(TextMeta {
                font_name: Some(font_res_name),
                font: None,
                font_size: spec.font_size,
                char_spacing: 0.0,
                word_spacing: 0.0,
                horizontal_scale: 1.0,
                leading,
                rise: 0.0,
                mode: TextMode::default(),
                start_matrix: tm,
                orig_line_count: lines.len().max(1),
                orig_max_line_width: max_width.max(spec.font_size),
                has_own_font_op: true,
                inner_color_ops: vec![spec.color.fill_op()],
                inner_state_tail: Vec::new(),
            }),
        });
        Ok(id)
    }

    /// Inserts a new vector path (in page space) onto the page and returns its [`PageObjectId`].
    ///
    /// # Errors
    ///
    /// Returns [`ContentError::Unsupported`] if `path` is empty.
    pub fn insert_path_object(
        &mut self,
        path: &Path,
        style: &InsertPathSpec,
    ) -> Result<PageObjectId, ContentError> {
        if path.is_empty() {
            return Err(ContentError::Unsupported("path has no segments"));
        }
        let to_pdf = self.geometry.to_pdf();
        let pdf_path = path.transformed(to_pdf);
        let mut ops = Vec::with_capacity(pdf_path.segments().len() + 6);
        if let Some(fill_color) = style.fill_color {
            ops.push(fill_color.fill_op());
        }
        if let Some(stroke_color) = style.stroke_color {
            ops.push(stroke_color.stroke_op());
        }
        if matches!(
            style.paint,
            PathPaintMode::Stroke | PathPaintMode::FillStroke(_)
        ) {
            ops.push(Operation::LineWidth(style.line_width.max(0.0)));
        }
        for segment in pdf_path.segments() {
            match *segment {
                PathSegment::MoveTo(p) => ops.push(Operation::MoveTo(p)),
                PathSegment::LineTo(p) => ops.push(Operation::LineTo(p)),
                PathSegment::CurveTo(a, b, c) => ops.push(Operation::CurveTo(a, b, c)),
                PathSegment::Close => ops.push(Operation::ClosePath),
            }
        }
        let painting = match style.paint {
            PathPaintMode::Fill(rule) => PathPainting::Fill(rule),
            PathPaintMode::Stroke => PathPainting::Stroke,
            PathPaintMode::FillStroke(rule) => PathPainting::FillStroke(rule),
        };
        ops.push(Operation::PaintPath(painting));
        let raw_bytes = write_operations(&ops);

        let local_bounds = pdf_path.bounds();
        let to_page = self.geometry.to_page();
        let mut bounds = if local_bounds.is_valid() {
            to_page.transform_rect(local_bounds)
        } else {
            path.bounds()
        };
        if painting.strokes() && style.line_width > 0.0 {
            let half = style.line_width * 0.5;
            bounds = bounds.inset(-half, -half);
        }

        let id = self.alloc_id();
        let end = self.original_content.len();
        self.objects.push(PageObject {
            id,
            kind: PageObjectKind::Path,
            bounds,
            ctm: to_page,
            text: None,
            resource_name: None,
            byte_span: end..end,
        });
        self.meta.push(ObjectMeta {
            source: ObjectSource::Appended(raw_bytes),
            orig_ctm: to_page,
            orig_bounds: bounds,
            local_bounds,
            transform: Matrix::IDENTITY,
            recolor: None,
            replaced_bytes: None,
            clip_fallback: None,
            text_meta: None,
        });
        Ok(id)
    }

    /// Inserts an image (encoded as `PNG`, `JPEG`, `BMP`, `TIFF`, `WebP`, etc.) into `rect` (page
    /// space) and returns its assigned [`PageObjectId`].
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] if `rect` is empty or invalid, or if `image_bytes` cannot be
    /// decoded.
    pub fn insert_image_object(
        &mut self,
        image_bytes: &[u8],
        rect: Rect,
    ) -> Result<PageObjectId, ContentError> {
        if !rect.is_valid() || rect.is_empty() {
            return Err(ContentError::Unsupported(
                "image rectangle must be non-empty",
            ));
        }
        let built = build_pdf_image(image_bytes, self.file.limits().max_bitmap)?;
        let res_name = self.fresh_resource_name("XObject", "ImEdit");
        self.added_xobjects.insert(res_name.clone(), built);

        let to_pdf = self.geometry.to_pdf();
        let origin_pdf = to_pdf.transform_point(Point::new(rect.x0, rect.y1));
        let x_axis = to_pdf.transform_vector(Point::new(rect.width(), 0.0));
        let y_axis = to_pdf.transform_vector(Point::new(0.0, -rect.height()));
        let place = Matrix::new(
            x_axis.x,
            x_axis.y,
            y_axis.x,
            y_axis.y,
            origin_pdf.x,
            origin_pdf.y,
        );

        let ops = [
            Operation::Save,
            Operation::Concat(place),
            Operation::XObject(res_name.clone()),
            Operation::Restore,
        ];
        let raw_bytes = write_operations(&ops);
        let to_page = self.geometry.to_page();
        let local_bounds = place.transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        let bounds = to_page.transform_rect(local_bounds);

        let id = self.alloc_id();
        let end = self.original_content.len();
        self.objects.push(PageObject {
            id,
            kind: PageObjectKind::Image,
            bounds,
            ctm: to_page,
            text: None,
            resource_name: Some(res_name.to_text().into_owned()),
            byte_span: end..end,
        });
        self.meta.push(ObjectMeta {
            source: ObjectSource::Appended(raw_bytes),
            orig_ctm: to_page,
            orig_bounds: bounds,
            local_bounds,
            transform: Matrix::IDENTITY,
            recolor: None,
            replaced_bytes: None,
            clip_fallback: None,
            text_meta: None,
        });
        Ok(id)
    }

    /// Replaces the image data of an existing [`PageObjectKind::Image`] in place while preserving
    /// its exact placement matrix and bounding rectangle.
    ///
    /// For named image `XObject`s, only this page's `/Resources /XObject` mapping is updated to a
    /// newly added image stream so shared objects on other pages stay untouched and the page
    /// content stream bytes do not change. Inline images are promoted to an `XObject` using the
    /// identical active `CTM`.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] if `id` is not an image object or `new_image_bytes` cannot be
    /// decoded.
    pub fn replace_image(
        &mut self,
        id: PageObjectId,
        new_image_bytes: &[u8],
    ) -> Result<(), ContentError> {
        let idx = self.find_index(id)?;
        if self.objects[idx].kind != PageObjectKind::Image {
            return Err(ContentError::Unsupported("target object is not an image"));
        }
        let built = build_pdf_image(new_image_bytes, self.file.limits().max_bitmap)?;
        if let Some(name_str) = self.objects[idx].resource_name.clone() {
            let name = Name::new(name_str);
            if let Some(existing) = self.added_xobjects.get_mut(&name) {
                *existing = built;
            } else {
                self.replaced_xobjects.insert(name, built);
            }
        } else {
            // Inline image: replace only its BI..EI span with `/<name> Do`, keeping exact CTM.
            let fresh = self.fresh_resource_name("XObject", "ImRepl");
            self.added_xobjects.insert(fresh.clone(), built);
            let op_bytes = write_operations(&[Operation::XObject(fresh.clone())]);
            self.meta[idx].replaced_bytes = Some(op_bytes);
            self.objects[idx].resource_name = Some(fresh.to_text().into_owned());
        }
        Ok(())
    }

    /// Finds occurrences of `find` in text objects on this page, rewrites only matching text
    /// objects with glyph-width measurement and line reflow within the original line/column width,
    /// and leaves non-matching objects untouched byte-for-byte.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] if rewriting fails.
    pub fn find_and_replace_text(
        &mut self,
        find: &str,
        replace: &str,
        options: &TextReplaceOptions,
    ) -> Result<TextReplaceReport, ContentError> {
        let mut report = TextReplaceReport::default();
        if find.is_empty() {
            return Ok(report);
        }
        let mut remaining = options.max_replacements.unwrap_or(usize::MAX);
        let page_width = self.geometry.bounds().width();

        for idx in 0..self.objects.len() {
            if remaining == 0 {
                break;
            }
            if self.objects[idx].kind != PageObjectKind::Text {
                continue;
            }
            let Some(current_text) = self.objects[idx].text.clone() else {
                continue;
            };
            let (updated, count) =
                replace_substring(&current_text, find, replace, options.case, remaining);
            if count == 0 {
                continue;
            }
            remaining = remaining.saturating_sub(count);

            let Some(tm) = self.meta[idx].text_meta.clone() else {
                continue;
            };

            let column_width = if tm.orig_line_count > 1 {
                tm.orig_max_line_width.max(tm.font_size * 2.0)
            } else {
                let start_page = self.meta[idx]
                    .orig_ctm
                    .transform_point(Point::new(tm.start_matrix.e, tm.start_matrix.f));
                let avail_to_margin =
                    (page_width - start_page.x - 18.0).max(tm.orig_max_line_width);
                avail_to_margin.max(tm.font_size * 4.0)
            };

            let lines = match options.reflow {
                TextReflowMode::SingleLine => updated.split('\n').map(str::to_owned).collect(),
                TextReflowMode::WrapToColumn => wrap_text_with_meta(&updated, &tm, column_width),
            };

            // Encode using original font if all glyphs are supported, else fall back to Helvetica.
            let (chosen_font_name, encoded_lines) = self.encode_lines_for_text(&tm, &lines);

            let leading = if tm.leading.is_finite() && tm.leading.abs() > 1e-3 {
                tm.leading.abs()
            } else {
                tm.font_size * 1.2
            };

            let mut ops = Vec::with_capacity(encoded_lines.len() * 2 + 12);
            ops.push(Operation::BeginText);
            for color_op in &tm.inner_color_ops {
                ops.push(color_op.clone());
            }
            ops.push(Operation::Font {
                name: chosen_font_name.clone(),
                size: tm.font_size,
            });
            if tm.char_spacing != 0.0 {
                ops.push(Operation::CharSpacing(tm.char_spacing));
            }
            if tm.word_spacing != 0.0 {
                ops.push(Operation::WordSpacing(tm.word_spacing));
            }
            if (tm.horizontal_scale - 1.0).abs() > 1e-4 {
                ops.push(Operation::HorizontalScale(tm.horizontal_scale * 100.0));
            }
            if tm.rise != 0.0 {
                ops.push(Operation::Rise(tm.rise));
            }
            if tm.mode != TextMode::default() {
                ops.push(Operation::TextMode(tm.mode));
            }
            ops.push(Operation::Leading(leading));
            ops.push(Operation::TextMatrix(tm.start_matrix));
            for (line_idx, encoded) in encoded_lines.into_iter().enumerate() {
                if line_idx > 0 {
                    ops.push(Operation::NextLine);
                }
                ops.push(Operation::ShowText(encoded));
            }
            ops.push(Operation::EndText);

            let rewritten = write_operations(&ops);
            self.meta[idx].replaced_bytes = Some(rewritten);
            self.objects[idx].text = Some(lines.join("\n"));
            self.objects[idx].resource_name = Some(chosen_font_name.to_text().into_owned());

            // Update bounds from measured line widths.
            let new_max_w = lines
                .iter()
                .map(|line| measure_line_width_meta(line, &tm))
                .fold(0.0_f32, f32::max);
            let local_min_y =
                -(leading * (lines.len().saturating_sub(1) as f32)) - tm.font_size * 0.25;
            let local_max_y = tm.font_size * 0.85;
            let local_rect = tm.start_matrix.transform_rect(Rect::new(
                0.0,
                local_min_y,
                new_max_w.max(1.0),
                local_max_y,
            ));
            self.meta[idx].local_bounds = local_rect;
            self.meta[idx].orig_bounds = self.meta[idx].orig_ctm.transform_rect(local_rect);
            self.objects[idx].bounds = self.objects[idx].ctm.transform_rect(local_rect);

            if lines.len() != tm.orig_line_count || lines.len() > 1 {
                report.lines_reflowed += 1;
            }
            report.occurrences_replaced += count;
            report.objects_modified += 1;
        }

        Ok(report)
    }

    /// Commits all pending edits into a new immutable [`File`] snapshot.
    ///
    /// Only modified object spans are spliced into the content stream; every untouched object
    /// preserves its exact original content-stream bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ContentError`] if committing the page fails.
    pub fn commit(&self) -> Result<File, ContentError> {
        let mut splices: Vec<(Range<usize>, Vec<u8>)> = Vec::new();
        let mut appended_chunks: Vec<Vec<u8>> = Vec::new();

        // Determine if any later text object omits its own `Tf` and therefore depends on font
        // state set inside an earlier modified or deleted text block.
        let later_text_without_font = |after_byte: usize| -> bool {
            self.objects.iter().zip(&self.meta).any(|(obj, meta)| {
                obj.kind == PageObjectKind::Text
                    && matches!(&meta.source, ObjectSource::Original(span) if span.start >= after_byte)
                    && meta.text_meta.as_ref().is_some_and(|tm| !tm.has_own_font_op)
            })
        };

        for meta in &self.meta {
            match &meta.source {
                ObjectSource::Original(span) => {
                    let is_modified = meta.replaced_bytes.is_some()
                        || meta.recolor.is_some()
                        || !is_near_identity(meta.transform);
                    if is_modified {
                        let base_bytes = meta
                            .replaced_bytes
                            .as_deref()
                            .unwrap_or(&self.original_content[span.start..span.end]);
                        let mut spliced = render_modified_object(
                            base_bytes,
                            meta.transform,
                            meta.recolor,
                            self.file.limits().max_depth,
                        );
                        if later_text_without_font(span.end)
                            && let Some(tm) = &meta.text_meta
                            && !tm.inner_state_tail.is_empty()
                        {
                            if !spliced.ends_with(b"\n") {
                                spliced.push(b'\n');
                            }
                            spliced.extend_from_slice(&write_operations(&tm.inner_state_tail));
                        }
                        splices.push((span.clone(), spliced));
                    }
                }
                ObjectSource::Appended(raw) => {
                    let base_bytes = meta.replaced_bytes.as_deref().unwrap_or(raw.as_slice());
                    let chunk = if meta.recolor.is_some() || !is_near_identity(meta.transform) {
                        render_modified_object(
                            base_bytes,
                            meta.transform,
                            meta.recolor,
                            self.file.limits().max_depth,
                        )
                    } else {
                        let mut wrapped = Vec::with_capacity(base_bytes.len() + 6);
                        wrapped.extend_from_slice(b"q\n");
                        wrapped.extend_from_slice(base_bytes);
                        if !wrapped.ends_with(b"\n") {
                            wrapped.push(b'\n');
                        }
                        wrapped.extend_from_slice(b"Q\n");
                        wrapped
                    };
                    appended_chunks.push(chunk);
                }
            }
        }

        for deleted in &self.deleted_originals {
            let mut replacement = deleted.clip_fallback.clone().unwrap_or_default();
            if later_text_without_font(deleted.span.end) && !deleted.state_tail.is_empty() {
                if !replacement.is_empty() && !replacement.ends_with(b"\n") {
                    replacement.push(b'\n');
                }
                replacement.extend_from_slice(&write_operations(&deleted.state_tail));
            }
            splices.push((deleted.span.clone(), replacement));
        }

        let resources_changed = !self.added_fonts.is_empty()
            || !self.added_xobjects.is_empty()
            || !self.replaced_xobjects.is_empty();
        let stream_changed = !splices.is_empty() || !appended_chunks.is_empty();

        if !stream_changed && !resources_changed {
            return Ok(self.file.clone());
        }

        let mut edit = Edit::new(&self.file);
        let page_obj = self.file.object(self.page_id);
        let mut page_dict = page_obj.as_dict().cloned().unwrap_or_default();

        if stream_changed {
            splices.sort_by_key(|(span, _)| span.start);
            let mut out = Vec::with_capacity(self.original_content.len() + 128);
            let mut cursor = 0_usize;
            for (span, replacement) in splices {
                if span.start > cursor && span.start <= self.original_content.len() {
                    out.extend_from_slice(&self.original_content[cursor..span.start]);
                }
                out.extend_from_slice(&replacement);
                cursor = span.end.max(cursor).min(self.original_content.len());
            }
            if cursor < self.original_content.len() {
                out.extend_from_slice(&self.original_content[cursor..]);
            }

            if !appended_chunks.is_empty() {
                if !self.end_ctm_is_initial && !out.is_empty() {
                    let mut isolated = Vec::with_capacity(out.len() + 8);
                    isolated.extend_from_slice(b"q\n");
                    isolated.extend_from_slice(&out);
                    if !isolated.ends_with(b"\n") {
                        isolated.push(b'\n');
                    }
                    isolated.extend_from_slice(b"Q\n");
                    out = isolated;
                } else if !out.is_empty() && !out.ends_with(b"\n") {
                    out.push(b'\n');
                }
                for chunk in appended_chunks {
                    out.extend_from_slice(&chunk);
                }
            }

            let stream = pack_stream(Dict::new(), out);
            let content_ref = edit.add(stream);
            page_dict.set("Contents", content_ref);
        }

        if resources_changed {
            let mut res_dict = Dict::clone(&self.resources);
            if !self.added_fonts.is_empty() {
                let mut font_dict = self
                    .file
                    .get(&res_dict, "Font")
                    .as_dict()
                    .cloned()
                    .unwrap_or_default();
                for (name, std_font) in &self.added_fonts {
                    let mut fdict = Dict::new();
                    fdict.set("Type", Object::name("Font"));
                    fdict.set("Subtype", Object::name("Type1"));
                    fdict.set("BaseFont", Object::name(std_font.pdf_name()));
                    if !std_font.is_symbolic() {
                        fdict.set("Encoding", Object::name("WinAnsiEncoding"));
                    }
                    let fref = edit.add(fdict);
                    font_dict.insert(name.clone(), fref.into());
                }
                res_dict.set("Font", font_dict);
            }
            if !self.added_xobjects.is_empty() || !self.replaced_xobjects.is_empty() {
                let mut xobj_dict = self
                    .file
                    .get(&res_dict, "XObject")
                    .as_dict()
                    .cloned()
                    .unwrap_or_default();
                for (name, built) in self
                    .added_xobjects
                    .iter()
                    .chain(self.replaced_xobjects.iter())
                {
                    let img_ref = emit_built_image(&mut edit, built);
                    xobj_dict.insert(name.clone(), img_ref.into());
                }
                res_dict.set("XObject", xobj_dict);
            }
            page_dict.set("Resources", res_dict);
        }

        edit.set(self.page_id, page_dict);
        Ok(edit.commit())
    }

    fn alloc_id(&mut self) -> PageObjectId {
        let id = PageObjectId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn find_index(&self, id: PageObjectId) -> Result<usize, ContentError> {
        self.objects
            .iter()
            .position(|obj| obj.id == id)
            .ok_or(ContentError::Unsupported("page object id not found"))
    }

    fn fresh_resource_name(&mut self, category: &str, prefix: &str) -> Name {
        loop {
            let candidate = Name::new(format!("{prefix}{}", self.next_resource_seq));
            self.next_resource_seq += 1;
            let exists_in_orig =
                lookup(&self.file, &self.resources, category, &candidate).is_some();
            let exists_in_added = match category {
                "Font" => self.added_fonts.contains_key(&candidate),
                "XObject" => {
                    self.added_xobjects.contains_key(&candidate)
                        || self.replaced_xobjects.contains_key(&candidate)
                }
                _ => false,
            };
            if !exists_in_orig && !exists_in_added {
                return candidate;
            }
        }
    }

    fn ensure_standard_font(&mut self, std_font: StandardFont) -> Name {
        if let Some((name, _)) = self.added_fonts.iter().find(|(_, f)| **f == std_font) {
            return name.clone();
        }
        let name = self.fresh_resource_name("Font", "RuF");
        self.added_fonts.insert(name.clone(), std_font);
        name
    }

    fn encode_lines_for_text(&mut self, tm: &TextMeta, lines: &[String]) -> (Name, Vec<PdfString>) {
        if let (Some(font_name), Some(pdf_font)) = (&tm.font_name, &tm.font)
            && let Some(encoded) = try_encode_with_simple_pdf_font(pdf_font, lines)
        {
            return (font_name.clone(), encoded);
        }
        if let Some(font_name) = &tm.font_name
            && self.added_fonts.contains_key(font_name)
        {
            let encoded = lines
                .iter()
                .map(|line| PdfString::new(encode_win_ansi(line)))
                .collect();
            return (font_name.clone(), encoded);
        }
        let fallback_name = self.ensure_standard_font(StandardFont::Helvetica);
        let encoded = lines
            .iter()
            .map(|line| PdfString::new(encode_win_ansi(line)))
            .collect();
        (fallback_name, encoded)
    }
}

struct ParsedPage {
    objects: Vec<PageObject>,
    meta: Vec<ObjectMeta>,
    end_ctm_is_initial: bool,
}

struct SpannedOp {
    op: Operation,
    span: Range<usize>,
}

fn parse_spanned_ops(data: &[u8], max_depth: usize) -> Vec<SpannedOp> {
    let mut parser = ContentParser::new(data, max_depth);
    let mut ops = Vec::new();
    loop {
        let op_start = skip_ws_and_comments(data, parser.position());
        let Some(item) = parser.next() else {
            break;
        };
        let op_end = parser.position().min(data.len());
        let span = op_start.min(op_end)..op_end;
        match item {
            ContentItem::InlineImage {
                dict,
                data: img_data,
            } => {
                ops.push(SpannedOp {
                    op: Operation::InlineImage(Arc::new(Stream::new(dict, img_data))),
                    span,
                });
            }
            ContentItem::Operation { operands, operator } => {
                if let Some(op) = read_operation(operator, &operands) {
                    ops.push(SpannedOp { op, span });
                } else if !OPERATORS.contains(&operator)
                    && let Some(parts) = split_joined_operators(operator)
                    && let Some((first, rest)) = parts.split_first()
                    && let Some(first_op) = read_operation(first, &operands)
                {
                    let word_start = op_end.saturating_sub(operator.len());
                    let mut pos = word_start + first.len();
                    ops.push(SpannedOp {
                        op: first_op,
                        span: op_start.min(pos)..pos,
                    });
                    for part in rest {
                        let next_pos = (pos + part.len()).min(op_end);
                        if let Some(op) = read_operation(part, &[]) {
                            ops.push(SpannedOp {
                                op,
                                span: pos..next_pos,
                            });
                        }
                        pos = next_pos;
                    }
                } else {
                    ops.push(SpannedOp {
                        op: Operation::Other {
                            operator: Name::new(operator),
                            operands,
                        },
                        span,
                    });
                }
            }
        }
    }
    ops
}

fn split_joined_operators(word: &[u8]) -> Option<Vec<&[u8]>> {
    let mut parts = Vec::new();
    let mut rest = word;
    while !rest.is_empty() {
        let len = (1..=MAX_OPERATOR.min(rest.len()))
            .rev()
            .find(|&n| OPERATORS.contains(&&rest[..n]))?;
        let (part, after) = rest.split_at(len);
        if parts.len() == MAX_JOINED || (!parts.is_empty() && read_operation(part, &[]).is_none()) {
            return None;
        }
        parts.push(part);
        rest = after;
    }
    Some(parts)
}

fn skip_ws_and_comments(data: &[u8], mut pos: usize) -> usize {
    while let Some(&byte) = data.get(pos) {
        if byte == b'%' {
            while data.get(pos).is_some_and(|&b| b != b'\n' && b != b'\r') {
                pos += 1;
            }
        } else if is_whitespace(byte) {
            pos += 1;
        } else {
            break;
        }
    }
    pos
}

struct ActiveText {
    start_byte: usize,
    ctm: Matrix,
    text: String,
    font_name: Option<Name>,
    font: Option<Arc<PdfFont>>,
    font_size: f32,
    char_spacing: f32,
    word_spacing: f32,
    horizontal_scale: f32,
    leading: f32,
    rise: f32,
    mode: TextMode,
    start_matrix: Option<Matrix>,
    local_bounds: Rect,
    current_line_start_x: Option<f32>,
    current_line_y: Option<f32>,
    max_line_width: f32,
    line_count: usize,
    has_shown: bool,
    has_own_font_op: bool,
    inner_color_ops: Vec<Operation>,
    inner_state_ops: Vec<Operation>,
}

fn parse_top_level_objects(
    file: &File,
    loader: &Loader,
    content: &[u8],
    resources: &Arc<Dict>,
    geometry: PageGeometry,
) -> ParsedPage {
    let to_page = geometry.to_page();
    let mut states = StateStack::new(GraphicsState::new(to_page));
    let spanned = parse_spanned_ops(content, file.limits().max_depth);

    let mut objects = Vec::new();
    let mut meta = Vec::new();
    let mut next_id = 1_u32;

    let mut active_font_name: Option<Name> = None;
    let mut saved_font_names: Vec<Option<Name>> = Vec::new();
    let mut active_text: Option<ActiveText> = None;

    let mut path = Path::new();
    let mut path_ctm = states.current.ctm;
    let mut path_start: Option<usize> = None;
    let mut path_ops: Vec<Operation> = Vec::new();
    let mut clip_rule: Option<FillRule> = None;

    for SpannedOp { op, span } in spanned {
        match &op {
            Operation::Save => {
                states.save();
                saved_font_names.push(active_font_name.clone());
            }
            Operation::Restore => {
                states.restore();
                if let Some(prev) = saved_font_names.pop() {
                    active_font_name = prev;
                }
            }
            Operation::BeginText => {
                let env = Env {
                    loader,
                    resources,
                    colors: ColorAccess::Free,
                    base: to_page,
                };
                states.current.apply(&op, &env);
                active_text = Some(ActiveText {
                    start_byte: span.start,
                    ctm: states.current.ctm,
                    text: String::new(),
                    font_name: active_font_name.clone(),
                    font: states.current.text.font.clone(),
                    font_size: if states.current.text.size > 0.0 {
                        states.current.text.size
                    } else {
                        12.0
                    },
                    char_spacing: states.current.text.char_spacing,
                    word_spacing: states.current.text.word_spacing,
                    horizontal_scale: states.current.text.horizontal_scale,
                    leading: states.current.text.leading,
                    rise: states.current.text.rise,
                    mode: states.current.text.mode,
                    start_matrix: None,
                    local_bounds: Rect::INVALID,
                    current_line_start_x: None,
                    current_line_y: None,
                    max_line_width: 0.0,
                    line_count: 0,
                    has_shown: false,
                    has_own_font_op: false,
                    inner_color_ops: Vec::new(),
                    inner_state_ops: Vec::new(),
                });
            }
            Operation::EndText => {
                if let Some(at) = active_text.take()
                    && at.has_shown
                {
                    let obj_span = at.start_byte..span.end;
                    let local_bounds = if at.local_bounds.is_valid() {
                        at.local_bounds
                    } else {
                        let m = at.start_matrix.unwrap_or(Matrix::IDENTITY);
                        m.transform_rect(Rect::new(0.0, 0.0, at.font_size, at.font_size))
                    };
                    let bounds = at.ctm.transform_rect(local_bounds);
                    let id = PageObjectId(next_id);
                    next_id = next_id.saturating_add(1);
                    let res_name = at.font_name.as_ref().map(|n| n.to_text().into_owned());
                    objects.push(PageObject {
                        id,
                        kind: PageObjectKind::Text,
                        bounds,
                        ctm: at.ctm,
                        text: Some(at.text),
                        resource_name: res_name,
                        byte_span: obj_span.clone(),
                    });
                    meta.push(ObjectMeta {
                        source: ObjectSource::Original(obj_span),
                        orig_ctm: at.ctm,
                        orig_bounds: bounds,
                        local_bounds,
                        transform: Matrix::IDENTITY,
                        recolor: None,
                        replaced_bytes: None,
                        clip_fallback: None,
                        text_meta: Some(TextMeta {
                            font_name: at.font_name,
                            font: at.font,
                            font_size: at.font_size,
                            char_spacing: at.char_spacing,
                            word_spacing: at.word_spacing,
                            horizontal_scale: at.horizontal_scale,
                            leading: at.leading,
                            rise: at.rise,
                            mode: at.mode,
                            start_matrix: at.start_matrix.unwrap_or(Matrix::IDENTITY),
                            orig_line_count: at.line_count.max(1),
                            orig_max_line_width: at.max_line_width.max(at.font_size),
                            has_own_font_op: at.has_own_font_op,
                            inner_color_ops: at.inner_color_ops,
                            inner_state_tail: at.inner_state_ops,
                        }),
                    });
                }
            }
            Operation::Clip(rule) => {
                clip_rule = Some(*rule);
                path_ops.push(Operation::Clip(*rule));
            }
            _ if op.builds_path() => {
                if path_start.is_none() {
                    path_start = Some(span.start);
                    path_ctm = states.current.ctm;
                } else if path_ctm != states.current.ctm
                    && !path.is_empty()
                    && let Some(inv) = states.current.ctm.invert()
                {
                    path = path.transformed(path_ctm.concat(inv));
                    path_ctm = states.current.ctm;
                }
                extend_path(&mut path, &op);
                path_ops.push(op.clone());
            }
            Operation::PaintPath(painting) => {
                let start = path_start.take();
                let clipped = clip_rule.take();
                let built_path = std::mem::take(&mut path);
                let saved_ops = std::mem::take(&mut path_ops);
                if *painting != PathPainting::Discard
                    && !built_path.is_empty()
                    && let Some(start_byte) = start
                {
                    let mut final_path = built_path;
                    if painting.closes() {
                        final_path.close();
                    }
                    let local_bounds = final_path.bounds();
                    let ctm = states.current.ctm;
                    let mut bounds = if local_bounds.is_valid() {
                        ctm.transform_rect(local_bounds)
                    } else {
                        Rect::default()
                    };
                    if painting.strokes() {
                        let half = states.current.line.width * ctm.max_expansion() * 0.5;
                        if half > 0.0 && bounds.is_valid() {
                            bounds = bounds.inset(-half, -half);
                        }
                    }
                    let clip_fallback = clipped.map(|_| {
                        let mut fallback_ops = saved_ops;
                        fallback_ops.push(Operation::PaintPath(PathPainting::Discard));
                        write_operations(&fallback_ops)
                    });
                    let obj_span = start_byte..span.end;
                    let id = PageObjectId(next_id);
                    next_id = next_id.saturating_add(1);
                    objects.push(PageObject {
                        id,
                        kind: PageObjectKind::Path,
                        bounds,
                        ctm,
                        text: None,
                        resource_name: None,
                        byte_span: obj_span.clone(),
                    });
                    meta.push(ObjectMeta {
                        source: ObjectSource::Original(obj_span),
                        orig_ctm: ctm,
                        orig_bounds: bounds,
                        local_bounds,
                        transform: Matrix::IDENTITY,
                        recolor: None,
                        replaced_bytes: None,
                        clip_fallback,
                        text_meta: None,
                    });
                }
            }
            Operation::XObject(name) => {
                let ctm = states.current.ctm;
                let listed = lookup(file, resources, "XObject", name);
                let resolved = listed.map(|obj| file.resolve(&obj));
                if let Some(Object::Stream(stream)) = resolved {
                    let subtype = read::name(file, &stream.dict, "Subtype");
                    let (kind, local_bounds) = match subtype.as_ref().map(Name::as_bytes) {
                        Some(b"Image") => (PageObjectKind::Image, Rect::new(0.0, 0.0, 1.0, 1.0)),
                        Some(b"PS") => continue,
                        _ => {
                            let form_mat = read::matrix(file, &stream.dict, "Matrix")
                                .unwrap_or(Matrix::IDENTITY);
                            let form_bbox = read::rect(file, &stream.dict, "BBox")
                                .unwrap_or_else(|| Rect::new(0.0, 0.0, 1.0, 1.0));
                            (PageObjectKind::Form, form_mat.transform_rect(form_bbox))
                        }
                    };
                    let bounds = ctm.transform_rect(local_bounds);
                    let id = PageObjectId(next_id);
                    next_id = next_id.saturating_add(1);
                    objects.push(PageObject {
                        id,
                        kind,
                        bounds,
                        ctm,
                        text: None,
                        resource_name: Some(name.to_text().into_owned()),
                        byte_span: span.clone(),
                    });
                    meta.push(ObjectMeta {
                        source: ObjectSource::Original(span),
                        orig_ctm: ctm,
                        orig_bounds: bounds,
                        local_bounds,
                        transform: Matrix::IDENTITY,
                        recolor: None,
                        replaced_bytes: None,
                        clip_fallback: None,
                        text_meta: None,
                    });
                }
            }
            Operation::InlineImage(_) => {
                let ctm = states.current.ctm;
                let local_bounds = Rect::new(0.0, 0.0, 1.0, 1.0);
                let bounds = ctm.transform_rect(local_bounds);
                let id = PageObjectId(next_id);
                next_id = next_id.saturating_add(1);
                objects.push(PageObject {
                    id,
                    kind: PageObjectKind::Image,
                    bounds,
                    ctm,
                    text: None,
                    resource_name: None,
                    byte_span: span.clone(),
                });
                meta.push(ObjectMeta {
                    source: ObjectSource::Original(span),
                    orig_ctm: ctm,
                    orig_bounds: bounds,
                    local_bounds,
                    transform: Matrix::IDENTITY,
                    recolor: None,
                    replaced_bytes: None,
                    clip_fallback: None,
                    text_meta: None,
                });
            }
            Operation::Shading(name) => {
                let ctm = states.current.ctm;
                let local_bounds = lookup(file, resources, "Shading", name)
                    .map(|obj| file.resolve(&obj))
                    .and_then(|obj| read::rect(file, obj.as_dict()?, "BBox"))
                    .unwrap_or_else(|| geometry.crop_box());
                let bounds = ctm.transform_rect(local_bounds);
                let id = PageObjectId(next_id);
                next_id = next_id.saturating_add(1);
                objects.push(PageObject {
                    id,
                    kind: PageObjectKind::Shading,
                    bounds,
                    ctm,
                    text: None,
                    resource_name: Some(name.to_text().into_owned()),
                    byte_span: span.clone(),
                });
                meta.push(ObjectMeta {
                    source: ObjectSource::Original(span),
                    orig_ctm: ctm,
                    orig_bounds: bounds,
                    local_bounds,
                    transform: Matrix::IDENTITY,
                    recolor: None,
                    replaced_bytes: None,
                    clip_fallback: None,
                    text_meta: None,
                });
            }
            _ => {
                if let Operation::Font { name, size } = &op {
                    active_font_name = Some(name.clone());
                    if let Some(at) = &mut active_text {
                        at.has_own_font_op = true;
                        at.inner_state_ops.push(op.clone());
                        if !at.has_shown {
                            at.font_name = Some(name.clone());
                            at.font_size = size.abs();
                        }
                    }
                } else if let Some(at) = &mut active_text {
                    if op.color_target().is_some() && !at.has_shown {
                        at.inner_color_ops.push(op.clone());
                    }
                    if matches!(
                        op,
                        Operation::CharSpacing(_)
                            | Operation::WordSpacing(_)
                            | Operation::HorizontalScale(_)
                            | Operation::Leading(_)
                            | Operation::TextMode(_)
                            | Operation::Rise(_)
                    ) {
                        at.inner_state_ops.push(op.clone());
                    }
                }

                if op.shows_text() {
                    if let Some(at) = &mut active_text {
                        let before_matrix = states.current.text.matrix;
                        if !at.has_shown {
                            at.start_matrix = Some(before_matrix);
                            at.font = states.current.text.font.clone();
                            at.font_size = states.current.text.size.abs().max(1.0);
                            at.char_spacing = states.current.text.char_spacing;
                            at.word_spacing = states.current.text.word_spacing;
                            at.horizontal_scale = states.current.text.horizontal_scale;
                            at.leading = states.current.text.leading;
                            at.rise = states.current.text.rise;
                            at.mode = states.current.text.mode;
                        }
                        if matches!(
                            op,
                            Operation::NextLineShow(_) | Operation::NextLineShowSpaced { .. }
                        ) && !at.text.is_empty()
                            && !at.text.ends_with('\n')
                        {
                            at.text.push('\n');
                        }
                        let line_y = states.current.text.matrix.f;
                        if let Some(prev_y) = at.current_line_y
                            && (line_y - prev_y).abs() > at.font_size * 0.35
                        {
                            if !at.text.is_empty() && !at.text.ends_with('\n') {
                                at.text.push('\n');
                            }
                            if at.leading == 0.0 {
                                at.leading = (prev_y - line_y).abs();
                            }
                            at.line_count += 1;
                            at.current_line_y = Some(line_y);
                            at.current_line_start_x = Some(states.current.text.matrix.e);
                        } else if at.current_line_y.is_none() {
                            at.line_count = 1;
                            at.current_line_y = Some(line_y);
                            at.current_line_start_x = Some(states.current.text.matrix.e);
                        }

                        states.current.text.show(&op, |code, glyph_mat| {
                            at.has_shown = true;
                            if !code.text.as_str().is_empty() {
                                at.text.push_str(code.text.as_str());
                            } else if let Some(ch) = char::from_u32(code.code)
                                && !ch.is_control()
                            {
                                at.text.push(ch);
                            }
                            let gbox = Rect::new(0.0, -0.25, code.width.max(0.0), 0.85);
                            at.local_bounds =
                                at.local_bounds.enclose(glyph_mat.transform_rect(gbox));
                        });
                        if let Some(start_x) = at.current_line_start_x {
                            let width = (states.current.text.matrix.e - start_x).abs();
                            at.max_line_width = at.max_line_width.max(width);
                        }
                    } else {
                        let env = Env {
                            loader,
                            resources,
                            colors: ColorAccess::Free,
                            base: to_page,
                        };
                        states.current.apply(&op, &env);
                    }
                } else {
                    if let Some(at) = &mut active_text
                        && let Operation::MoveTextSetLeading(pt) = &op
                        && pt.y != 0.0
                    {
                        at.leading = -pt.y;
                    }
                    let env = Env {
                        loader,
                        resources,
                        colors: ColorAccess::Free,
                        base: to_page,
                    };
                    states.current.apply(&op, &env);
                }
            }
        }
    }

    let end_ctm_is_initial = states.current.ctm == to_page;
    ParsedPage {
        objects,
        meta,
        end_ctm_is_initial,
    }
}

fn extend_path(path: &mut Path, operation: &Operation) {
    match *operation {
        Operation::MoveTo(p) => {
            path.move_to(p);
        }
        Operation::LineTo(p) => {
            path.line_to(p);
        }
        Operation::CurveTo(a, b, c) => {
            path.curve_to(a, b, c);
        }
        Operation::CurveFromCurrent(b, c) => {
            let a = path.current_point().unwrap_or(b);
            path.curve_to(a, b, c);
        }
        Operation::CurveToFinal(a, c) => {
            path.curve_to(a, c, c);
        }
        Operation::ClosePath => {
            path.close();
        }
        Operation::Rectangle {
            origin,
            width,
            height,
        } => {
            path.rect(Rect::new(
                origin.x,
                origin.y,
                origin.x + width,
                origin.y + height,
            ));
        }
        _ => {}
    }
}

fn is_near_identity(m: Matrix) -> bool {
    (m.a - 1.0).abs() <= IDENTITY_EPSILON
        && m.b.abs() <= IDENTITY_EPSILON
        && m.c.abs() <= IDENTITY_EPSILON
        && (m.d - 1.0).abs() <= IDENTITY_EPSILON
        && m.e.abs() <= IDENTITY_EPSILON
        && m.f.abs() <= IDENTITY_EPSILON
}

fn render_modified_object(
    body_bytes: &[u8],
    transform: Matrix,
    recolor: Option<PageObjectColor>,
    max_depth: usize,
) -> Vec<u8> {
    let has_transform = !is_near_identity(transform);
    let needs_wrapper = has_transform || recolor.is_some();
    if !needs_wrapper {
        return body_bytes.to_vec();
    }
    let mut out = Vec::with_capacity(body_bytes.len() + 48);
    out.extend_from_slice(b"q\n");
    if has_transform {
        Operation::Concat(transform).write(&mut out);
    }
    let filtered_body;
    let emitted_body = if let Some(color) = recolor {
        color.fill_op().write(&mut out);
        color.stroke_op().write(&mut out);
        let parsed: Vec<Operation> = OperationParser::new(body_bytes, max_depth).collect();
        if parsed.iter().any(|op| op.color_target().is_some()) {
            let kept: Vec<Operation> = parsed
                .into_iter()
                .filter(|op| op.color_target().is_none())
                .collect();
            filtered_body = write_operations(&kept);
            filtered_body.as_slice()
        } else {
            body_bytes
        }
    } else {
        body_bytes
    };
    out.extend_from_slice(emitted_body);
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(b"Q\n");
    out
}

fn pack_stream(mut dict: Dict, data: Vec<u8>) -> Stream {
    let packed = encode_flate(&data, FLATE_LEVEL);
    if packed.len() + 20 < data.len() {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, packed)
    } else {
        Stream::new(dict, data)
    }
}

fn emit_built_image(edit: &mut Edit, built: &BuiltImage) -> ObjRef {
    let mut dict = built.dict.clone();
    if let Some((sm_dict, sm_bytes)) = &built.smask {
        let sm_ref = edit.add(Stream::new(sm_dict.clone(), sm_bytes.clone()));
        dict.set("SMask", sm_ref);
    }
    edit.add(Stream::new(dict, built.data.clone()))
}

fn build_pdf_image(bytes: &[u8], limit: usize) -> Result<BuiltImage, ContentError> {
    let format = detect(bytes).ok_or(ContentError::Unsupported("unrecognized image format"))?;
    let meta = info(bytes).map_err(|_| ContentError::Unsupported("unreadable image headers"))?;

    if format == ImageFormat::Jpeg
        && meta.bits_per_component == 8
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
        return Ok(BuiltImage {
            dict,
            data: bytes.to_vec(),
            smask: None,
        });
    }

    let decoded = decode_image(
        bytes,
        &DecodeOptions {
            limit,
            ..DecodeOptions::default()
        },
    )
    .map_err(|_| ContentError::Unsupported("cannot decode image bytes"))?;

    let width = decoded.width;
    let height = decoded.height;
    let has_alpha = decoded.alpha != AlphaMode::None;
    let (cs_name, out_channels): (&str, usize) = match &decoded.model {
        SampleModel::Gray => ("DeviceGray", 1),
        SampleModel::Cmyk => ("DeviceCMYK", 4),
        _ => ("DeviceRGB", 3),
    };

    let pixels = (width as usize).saturating_mul(height as usize);
    let mut color = Vec::with_capacity(pixels * out_channels);
    let mut alpha = has_alpha.then(|| Vec::with_capacity(pixels));

    let src_samples = decoded.samples_per_pixel();
    let src_colors = decoded.model.components();
    for y in 0..height {
        let row = decoded.row(y).unwrap_or_default();
        match (&decoded.model, decoded.bits_per_component) {
            (SampleModel::Indexed { palette }, _) => {
                for px in row.chunks_exact(src_samples) {
                    let entry = usize::from(px[0]) * 3;
                    if let Some(rgb) = palette.get(entry..entry + 3) {
                        color.extend_from_slice(rgb);
                    } else {
                        color.extend_from_slice(&[0, 0, 0]);
                    }
                    if let Some(a) = &mut alpha {
                        a.push(px.get(1).copied().unwrap_or(255));
                    }
                }
            }
            (_, 1) => {
                for x in 0..width as usize {
                    let byte = row.get(x / 8).copied().unwrap_or(0);
                    let bit = (byte >> (7 - (x % 8))) & 1;
                    color.push(if bit == 0 { 0 } else { 255 });
                }
            }
            (_, 16) => {
                for px in row.chunks_exact(src_samples * 2) {
                    for ch in 0..out_channels.min(src_colors) {
                        color.push(px[ch * 2]);
                    }
                    if out_channels > src_colors {
                        color.resize(color.len() + (out_channels - src_colors), 0);
                    }
                    if let Some(a) = &mut alpha {
                        a.push(px[src_colors * 2]);
                    }
                }
            }
            _ => {
                for px in row.chunks_exact(src_samples) {
                    color.extend_from_slice(&px[..out_channels.min(src_colors)]);
                    if out_channels > src_colors {
                        color.resize(color.len() + (out_channels - src_colors), 0);
                    }
                    if let Some(a) = &mut alpha {
                        a.push(px[src_colors]);
                    }
                }
            }
        }
    }

    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", width);
    dict.set("Height", height);
    dict.set("BitsPerComponent", 8);
    dict.set("ColorSpace", Object::name(cs_name));
    dict.set("Filter", Object::name("FlateDecode"));

    let smask = alpha.map(|alpha_bytes| {
        let mut mdict = Dict::new();
        mdict.set("Type", Object::name("XObject"));
        mdict.set("Subtype", Object::name("Image"));
        mdict.set("Width", width);
        mdict.set("Height", height);
        mdict.set("BitsPerComponent", 8);
        mdict.set("ColorSpace", Object::name("DeviceGray"));
        mdict.set("Filter", Object::name("FlateDecode"));
        (mdict, encode_flate(&alpha_bytes, FLATE_LEVEL))
    });

    Ok(BuiltImage {
        dict,
        data: encode_flate(&color, FLATE_LEVEL),
        smask,
    })
}

fn resolve_standard_font(name: &str) -> StandardFont {
    let lower = name.to_ascii_lowercase();
    if lower.contains("courier") || lower.contains("mono") {
        match (
            lower.contains("bold"),
            lower.contains("italic") || lower.contains("oblique"),
        ) {
            (true, true) => StandardFont::CourierBoldOblique,
            (true, false) => StandardFont::CourierBold,
            (false, true) => StandardFont::CourierOblique,
            (false, false) => StandardFont::Courier,
        }
    } else if lower.contains("times") || lower.contains("serif") {
        match (
            lower.contains("bold"),
            lower.contains("italic") || lower.contains("oblique"),
        ) {
            (true, true) => StandardFont::TimesBoldItalic,
            (true, false) => StandardFont::TimesBold,
            (false, true) => StandardFont::TimesItalic,
            (false, false) => StandardFont::TimesRoman,
        }
    } else if lower == "symbol" {
        StandardFont::Symbol
    } else if lower.contains("zapf") || lower.contains("dingbat") {
        StandardFont::ZapfDingbats
    } else {
        match (
            lower.contains("bold"),
            lower.contains("italic") || lower.contains("oblique"),
        ) {
            (true, true) => StandardFont::HelveticaBoldOblique,
            (true, false) => StandardFont::HelveticaBold,
            (false, true) => StandardFont::HelveticaOblique,
            (false, false) => StandardFont::Helvetica,
        }
    }
}

fn encode_win_ansi(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| match c {
            '\u{20AC}' => 0x80,
            '\u{2013}' => 0x96,
            '\u{2014}' => 0x97,
            '\u{2018}' => 0x91,
            '\u{2019}' => 0x92,
            '\u{201C}' => 0x93,
            '\u{201D}' => 0x94,
            '\u{2022}' => 0x95,
            '\u{2026}' => 0x85,
            '\u{0020}'..='\u{00FF}' => c as u8,
            _ => b'?',
        })
        .collect()
}

fn try_encode_with_simple_pdf_font(pdf_font: &PdfFont, lines: &[String]) -> Option<Vec<PdfString>> {
    if pdf_font.is_type3() {
        return None;
    }
    if let Some(probe) = pdf_font.decode(&[0x00, 0x41]).next()
        && probe.len != 1
    {
        return None;
    }
    let mut reverse: HashMap<char, u8> = HashMap::new();
    for code in 0..=u8::MAX {
        let code_buf = [code];
        let mut iter = pdf_font.decode(&code_buf);
        let Some(ch) = iter.next() else {
            continue;
        };
        if ch.len != 1 {
            return None;
        }
        let mut chars = ch.text.as_str().chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            reverse.entry(c).or_insert(code);
        }
    }
    if reverse.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let mut bytes = Vec::with_capacity(line.len());
        for c in line.chars() {
            let &byte = reverse.get(&c)?;
            bytes.push(byte);
        }
        out.push(PdfString::new(bytes));
    }
    Some(out)
}

fn measure_standard_width(text: &str, font: StandardFont, size: f32) -> f32 {
    text.chars().map(|ch| font.approx_advance(ch) * size).sum()
}

fn wrap_text_standard(
    text: &str,
    font: StandardFont,
    size: f32,
    max_width: Option<f32>,
) -> Vec<String> {
    let measure = |s: &str| measure_standard_width(s, font, size);
    wrap_text_with(text, max_width, measure)
}

fn measure_line_width_meta(line: &str, tm: &TextMeta) -> f32 {
    let scale = tm.horizontal_scale.abs().max(0.01);
    let mut width = 0.0_f32;
    for ch in line.chars() {
        let adv_em = tm
            .font
            .as_ref()
            .and_then(|pf| pf.font())
            .and_then(|f| {
                let gid = f.glyph_for_char(ch)?;
                Some(f.advance(gid, WritingMode::Horizontal))
            })
            .unwrap_or_else(|| StandardFont::Helvetica.approx_advance(ch));
        let mut step = adv_em * tm.font_size + tm.char_spacing;
        if ch == ' ' {
            step += tm.word_spacing;
        }
        width += step * scale;
    }
    width
}

fn wrap_text_with_meta(text: &str, tm: &TextMeta, max_width: f32) -> Vec<String> {
    wrap_text_with(text, Some(max_width), |s| measure_line_width_meta(s, tm))
}

fn wrap_text_with(
    text: &str,
    max_width: Option<f32>,
    measure: impl Fn(&str) -> f32,
) -> Vec<String> {
    let Some(limit) = max_width.filter(|w| w.is_finite() && *w > 0.0) else {
        return text.split('\n').map(str::to_owned).collect();
    };
    let mut lines = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in para.split_whitespace() {
            if current.is_empty() {
                current.push_str(word);
            } else {
                let candidate = format!("{current} {word}");
                if measure(&candidate) <= limit {
                    current = candidate;
                } else {
                    lines.push(current);
                    current = word.to_owned();
                }
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn replace_substring(
    haystack: &str,
    find: &str,
    replace: &str,
    case: CaseSensitivity,
    max_replacements: usize,
) -> (String, usize) {
    if find.is_empty() || max_replacements == 0 {
        return (haystack.to_owned(), 0);
    }
    match case {
        CaseSensitivity::Sensitive => {
            let mut out = String::with_capacity(haystack.len());
            let mut rest = haystack;
            let mut count = 0_usize;
            while count < max_replacements {
                let Some(pos) = rest.find(find) else {
                    break;
                };
                out.push_str(&rest[..pos]);
                out.push_str(replace);
                rest = &rest[pos + find.len()..];
                count += 1;
            }
            out.push_str(rest);
            (out, count)
        }
        CaseSensitivity::Insensitive => {
            let needle_chars: Vec<char> = find.chars().flat_map(char::to_lowercase).collect();
            if needle_chars.is_empty() {
                return (haystack.to_owned(), 0);
            }
            let hay_chars: Vec<(usize, char)> = haystack.char_indices().collect();
            let mut out = String::with_capacity(haystack.len());
            let mut idx = 0_usize;
            let mut count = 0_usize;
            while idx < hay_chars.len() {
                let mut matched = false;
                if count < max_replacements {
                    let mut h = idx;
                    let mut n = 0_usize;
                    while h < hay_chars.len() && n < needle_chars.len() {
                        let lower: Vec<char> = hay_chars[h].1.to_lowercase().collect();
                        if n + lower.len() <= needle_chars.len()
                            && needle_chars[n..n + lower.len()] == lower[..]
                        {
                            n += lower.len();
                            h += 1;
                        } else {
                            break;
                        }
                    }
                    if n == needle_chars.len() {
                        out.push_str(replace);
                        idx = h;
                        count += 1;
                        matched = true;
                    }
                }
                if !matched {
                    out.push(hay_chars[idx].1);
                    idx += 1;
                }
            }
            (out, count)
        }
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<PageObjectId>();
    assert_shared::<PageObjectKind>();
    assert_shared::<PageObjectColor>();
    assert_shared::<PageObject>();
    assert_shared::<InsertTextSpec>();
    assert_shared::<PathPaintMode>();
    assert_shared::<InsertPathSpec>();
    assert_shared::<CaseSensitivity>();
    assert_shared::<TextReflowMode>();
    assert_shared::<TextReplaceOptions>();
    assert_shared::<TextReplaceReport>();
    assert_shared::<PageEditor>();
};

#[cfg(test)]
mod tests {
    use rupdf_codec::image::encode::jpeg as encode_jpeg;
    use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};

    use super::*;
    use crate::content::testing::{page_file, trace};

    fn font_resources() -> (&'static str, [(u32, &'static str); 1]) {
        (
            "/Resources << /Font << /F1 10 0 R >> >>",
            [(
                10,
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
            )],
        )
    }

    fn make_jpeg(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut data = Vec::with_capacity((width * height * 3) as usize);
        for _ in 0..(width * height) {
            data.extend_from_slice(&[r, g, b]);
        }
        let img = ImageData {
            width,
            height,
            bits_per_component: 8,
            model: SampleModel::Rgb,
            alpha: AlphaMode::None,
            stride: (width * 3) as usize,
            data,
            icc: None,
            dpi: None,
            orientation: 1,
        };
        encode_jpeg(&img, 90).expect("encodes jpeg")
    }

    #[test]
    fn gate17_move_object_and_move_back_renders_identical_picture() {
        let (res, objs) = font_resources();
        let stream = "0 0 0 rg\n10 20 40 30 re f\nBT /F1 12 Tf 10 120 Td (Stable) Tj ET\n";
        let file = page_file(stream, res, &objs);
        let original_trace = trace(&file);

        // Single-session move + inverse cancels to exact original bytes and identical render.
        let mut editor = PageEditor::open(&file, 0).expect("opens editor");
        assert_eq!(editor.objects().len(), 2);
        let rect_id = editor.objects()[0].id;
        assert_eq!(rect_id, PageObjectId(1));
        assert_eq!(editor.objects()[0].kind, PageObjectKind::Path);

        editor
            .transform_object(rect_id, Matrix::translate(15.0, -25.0))
            .expect("moves forward");
        let moved_file = editor.commit().expect("commits moved");
        assert_ne!(trace(&moved_file), original_trace);

        editor
            .transform_object(rect_id, Matrix::translate(-15.0, 25.0))
            .expect("moves back");
        let round_trip = editor.commit().expect("commits round-trip");
        assert_eq!(trace(&round_trip), original_trace);
        let page = round_trip.page(0).expect("page 0");
        assert_eq!(
            page_content(&round_trip, &page).expect("content"),
            stream.as_bytes()
        );

        // Two-session move -> commit -> re-open -> inverse move -> commit also renders identically.
        let mut editor2 = PageEditor::open(&moved_file, 0).expect("reopens moved");
        let moved_rect_id = editor2.objects()[0].id;
        editor2
            .transform_object(moved_rect_id, Matrix::translate(-15.0, 25.0))
            .expect("moves back across sessions");
        let back_file = editor2.commit().expect("commits back");
        assert_eq!(trace(&back_file), original_trace);
    }

    #[test]
    fn gate17_untouched_sibling_bytes_preserved_byte_for_byte() {
        let (res, objs) = font_resources();
        let sibling_text = "BT /F1 12 Tf 10 150 Td (Untouched Sibling) Tj ET";
        let sibling_path = "60 60 20 20 re f";
        let stream = format!("0 0 0 rg\n10 10 30 30 re f\n{sibling_text}\n{sibling_path}\n");
        let file = page_file(&stream, res, &objs);

        // Delete object 1 and recolor object 3; object 2's raw bytes must stay verbatim.
        let mut editor = PageEditor::open(&file, 0).expect("opens");
        assert_eq!(editor.objects().len(), 3);
        let id1 = editor.objects()[0].id;
        let id2 = editor.objects()[1].id;
        let id3 = editor.objects()[2].id;
        assert_eq!(
            &stream.as_bytes()[editor.objects()[1].byte_span.clone()],
            sibling_text.as_bytes()
        );

        editor.delete_object(id1).expect("deletes object 1");
        editor
            .recolor_object(id3, PageObjectColor::Rgb(0.8, 0.1, 0.2))
            .expect("recolors object 3");
        let out = editor.commit().expect("commits");
        let out_bytes = page_content(&out, &out.page(0).expect("page")).expect("content");
        let out_str = String::from_utf8_lossy(&out_bytes);
        assert!(
            out_str.contains(sibling_text),
            "untouched text bytes must be preserved verbatim, got: {out_str}"
        );
        assert!(!out_str.contains("10 10 30 30 re f"));
        assert!(out_str.contains("0.8 0.1 0.2 rg"));

        // Moving object 2 preserves object 3's raw bytes verbatim in a fresh session.
        let mut ed2 = PageEditor::open(&file, 0).expect("opens");
        ed2.transform_object(id2, Matrix::translate(5.0, 5.0))
            .expect("moves object 2");
        let out2 = ed2.commit().expect("commits");
        let out2_bytes = page_content(&out2, &out2.page(0).expect("page")).expect("content");
        let out2_str = String::from_utf8_lossy(&out2_bytes);
        assert!(out2_str.contains(sibling_path));
        assert!(out2_str.contains("10 10 30 30 re f"));
    }

    #[test]
    fn gate17_replace_image_keeps_exact_bounds_and_insert_objects_work() {
        let (res, objs) = font_resources();
        let file = page_file("", res, &objs);
        let red_jpeg = make_jpeg(4, 4, 220, 20, 20);
        let blue_jpeg = make_jpeg(8, 8, 20, 40, 220);

        let mut editor = PageEditor::open(&file, 0).expect("opens");
        let target_rect = Rect::new(10.0, 20.0, 70.0, 80.0);
        let img_id = editor
            .insert_image_object(&red_jpeg, target_rect)
            .expect("inserts image");
        let inserted_bounds = editor.object(img_id).expect("image").bounds;
        assert!((inserted_bounds.x0 - 10.0).abs() < 1e-3);
        assert!((inserted_bounds.y0 - 20.0).abs() < 1e-3);
        assert!((inserted_bounds.x1 - 70.0).abs() < 1e-3);
        assert!((inserted_bounds.y1 - 80.0).abs() < 1e-3);

        let with_img = editor.commit().expect("commits inserted image");

        let mut editor2 = PageEditor::open(&with_img, 0).expect("reopens with image");
        assert_eq!(editor2.objects().len(), 1);
        let existing_img = editor2.objects()[0].clone();
        assert_eq!(existing_img.kind, PageObjectKind::Image);
        let before_content =
            page_content(&with_img, &with_img.page(0).expect("page")).expect("content");

        editor2
            .replace_image(existing_img.id, &blue_jpeg)
            .expect("replaces image");
        let replaced = editor2.commit().expect("commits replacement");
        let after_content =
            page_content(&replaced, &replaced.page(0).expect("page")).expect("content");
        // Named XObject replacement leaves the content stream completely untouched!
        assert_eq!(before_content, after_content);

        let reopened = PageEditor::open(&replaced, 0).expect("reopens replaced");
        assert_eq!(reopened.objects().len(), 1);
        assert_eq!(reopened.objects()[0].bounds, existing_img.bounds);
        // Verify the underlying image stream now has width 8 (from blue_jpeg).
        let page = replaced.page(0).expect("page");
        let resources = page_resources(&replaced, &page).expect("resources");
        let xobjs = replaced.get(&resources, "XObject");
        let xname = existing_img.resource_name.as_deref().expect("xobject name");
        let img_stream = replaced.resolve(
            xobjs
                .as_dict()
                .expect("xobj dict")
                .get(xname)
                .expect("entry"),
        );
        assert_eq!(
            replaced
                .get(img_stream.as_dict().expect("stream dict"), "Width")
                .as_int(),
            Some(8)
        );
    }

    #[test]
    fn gate17_find_and_replace_text_updates_and_reflows_cleanly() {
        let (res, objs) = font_resources();
        let untouched = "10 10 30 15 re f";
        let stream = format!("BT /F1 12 Tf 10 150 Td (Hello World) Tj ET\n{untouched}\n");
        let file = page_file(&stream, res, &objs);

        let mut editor = PageEditor::open(&file, 0).expect("opens");
        let report = editor
            .find_and_replace_text("World", "Rust PDF Engine", &TextReplaceOptions::new())
            .expect("replaces text");
        assert_eq!(report.occurrences_replaced, 1);
        assert_eq!(report.objects_modified, 1);

        let out = editor.commit().expect("commits");
        let out_bytes = page_content(&out, &out.page(0).expect("page")).expect("content");
        let out_str = String::from_utf8_lossy(&out_bytes);
        assert!(
            out_str.contains(untouched),
            "sibling path preserved verbatim"
        );

        let reopened = PageEditor::open(&out, 0).expect("reopens");
        let text_obj = reopened
            .objects()
            .iter()
            .find(|o| o.kind == PageObjectKind::Text)
            .expect("text object");
        let text = text_obj.text.as_deref().unwrap_or("");
        assert!(
            text.contains("Hello") && text.contains("Rust") && text.contains("PDF"),
            "unexpected replaced text: {text:?}"
        );
        assert_eq!(report.lines_reflowed, 1);
    }

    #[test]
    fn insert_text_and_path_objects_commit_and_reopen() {
        let file = page_file("", "", &[]);
        let mut editor = PageEditor::open(&file, 0).expect("opens empty page");
        let tid = editor
            .insert_text_object(
                &InsertTextSpec::new("Inserted heading", Point::new(10.0, 30.0), 14.0)
                    .with_color(PageObjectColor::Rgb(0.1, 0.2, 0.7)),
            )
            .expect("inserts text");
        let mut path = Path::new();
        path.rect(Rect::new(10.0, 50.0, 90.0, 80.0));
        let pid = editor
            .insert_path_object(
                &path,
                &InsertPathSpec::fill_and_stroke(
                    PageObjectColor::Rgb(0.9, 0.9, 0.2),
                    PageObjectColor::Gray(0.0),
                    1.5,
                ),
            )
            .expect("inserts path");
        assert_eq!(editor.objects().len(), 2);
        assert_eq!(editor.object(tid).expect("text").kind, PageObjectKind::Text);
        assert_eq!(editor.object(pid).expect("path").kind, PageObjectKind::Path);

        let committed = editor.commit().expect("commits");
        let reopened = PageEditor::open(&committed, 0).expect("reopens");
        assert_eq!(reopened.objects().len(), 2);
        assert_eq!(
            reopened.objects()[0].text.as_deref(),
            Some("Inserted heading")
        );
    }
}
