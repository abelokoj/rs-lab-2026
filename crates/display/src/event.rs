//! Drawing events.

use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace, DefaultColorSpaces};
use rupdf_core::{Matrix, Path, Rect};

use crate::{
    BlendMode, ColorFunction, FillRule, Image, Paint, Shading, StrokeStyle, StructureRole, Text,
};

/// One step in drawing a page.
///
/// Every `transform` maps the coordinates of its event to page space. Page space has (0, 0) at the
/// top left and y pointing down.
///
/// Clips add up: each one narrows the area that later events can paint, until its
/// [`Event::PopClip`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Event {
    /// Fills a path.
    FillPath {
        /// Outline to fill.
        path: Arc<Path>,
        /// Which points are inside.
        rule: FillRule,
        /// Maps the path to page space.
        transform: Matrix,
        /// Color to fill with.
        paint: Paint,
    },
    /// Draws along a path.
    StrokePath {
        /// Center line.
        path: Arc<Path>,
        /// Width, caps, joins, and dashes, in path space.
        style: Arc<StrokeStyle>,
        /// Maps the path and its line width to page space.
        transform: Matrix,
        /// Color to draw with.
        paint: Paint,
    },
    /// Clips to the inside of a path.
    ClipPath {
        /// Outline to clip to.
        path: Arc<Path>,
        /// Which points are inside.
        rule: FillRule,
        /// Maps the path to page space.
        transform: Matrix,
    },
    /// Clips to what stroking a path would paint.
    ClipStrokePath {
        /// Center line.
        path: Arc<Path>,
        /// Width, caps, joins, and dashes, in path space.
        style: Arc<StrokeStyle>,
        /// Maps the path and its line width to page space.
        transform: Matrix,
    },
    /// Fills glyphs.
    FillText {
        /// Glyphs to fill.
        text: Arc<Text>,
        /// Maps text space to page space.
        transform: Matrix,
        /// Color to fill with.
        paint: Paint,
    },
    /// Draws along the outlines of glyphs.
    StrokeText {
        /// Glyphs to outline.
        text: Arc<Text>,
        /// Width, caps, joins, and dashes, in text space.
        style: Arc<StrokeStyle>,
        /// Maps text space to page space.
        transform: Matrix,
        /// Color to draw with.
        paint: Paint,
    },
    /// Clips to the inside of glyphs.
    ClipText {
        /// Glyphs to clip to.
        text: Arc<Text>,
        /// Maps text space to page space.
        transform: Matrix,
    },
    /// Clips to what stroking glyphs would paint.
    ClipStrokeText {
        /// Glyphs to clip to.
        text: Arc<Text>,
        /// Width, caps, joins, and dashes, in text space.
        style: Arc<StrokeStyle>,
        /// Maps text space to page space.
        transform: Matrix,
    },
    /// Invisible text, such as the text layer of a scanned page.
    IgnoreText {
        /// The invisible glyphs.
        text: Arc<Text>,
        /// Maps text space to page space.
        transform: Matrix,
    },
    /// Fills the current clip with a shading.
    FillShading {
        /// What to paint.
        shading: Arc<Shading>,
        /// Maps the target space of the shading's own matrix to page space.
        transform: Matrix,
        /// Opacity from 0 to 1.
        alpha: f32,
        /// Color conversion settings.
        params: ColorParams,
    },
    /// Draws an image that has its own colors.
    FillImage {
        /// What to draw.
        image: Image,
        /// Maps the unit square to page space.
        transform: Matrix,
        /// Opacity from 0 to 1.
        alpha: f32,
        /// Color conversion settings.
        params: ColorParams,
    },
    /// Paints a color through a stencil image.
    FillStencil {
        /// Coverage of each pixel.
        image: Image,
        /// Maps the unit square to page space.
        transform: Matrix,
        /// Color to paint.
        paint: Paint,
    },
    /// Clips to the coverage of an image.
    ClipStencil {
        /// Coverage of each pixel.
        image: Image,
        /// Maps the unit square to page space.
        transform: Matrix,
    },
    /// Ends the most recent clip or mask.
    PopClip,
    /// Starts drawing a soft mask instead of the page.
    BeginMask(Arc<Mask>),
    /// Ends the drawing of the mask, which now clips until its [`Event::PopClip`].
    EndMask,
    /// Starts a transparency group.
    BeginGroup(Arc<Group>),
    /// Blends the finished group onto what is below it.
    EndGroup,
    /// Starts drawing one cell of a repeated pattern.
    BeginTile(Arc<Tile>),
    /// Repeats the finished cell.
    EndTile,
    /// Changes how later events are rendered.
    SetHints(RenderHints),
    /// Replaces the device color spaces of the page.
    SetDefaultColorSpaces(Arc<DefaultColorSpaces>),
    /// Starts content that belongs to a named layer.
    BeginLayer(Arc<str>),
    /// Ends the most recent layer.
    EndLayer,
    /// Starts a tagged structure element.
    BeginStructure {
        /// Standard role, if the element has one.
        role: Option<StructureRole>,
        /// Structure type as written in the document.
        name: Arc<str>,
        /// Position of the element among its siblings.
        index: u32,
    },
    /// Ends the most recent structure element.
    EndStructure,
    /// Starts content described by a piece of text.
    BeginMetatext {
        /// What the text describes.
        kind: MetatextKind,
        /// The description.
        text: Arc<str>,
    },
    /// Ends the most recent metatext.
    EndMetatext,
}

/// A soft mask.
#[derive(Debug, Clone)]
pub struct Mask {
    /// Area of the mask, before `transform`.
    pub area: Rect,
    /// Maps `area` to page space.
    pub transform: Matrix,
    /// What the mask is computed from.
    pub kind: MaskKind,
    /// Changes the computed coverage, from one value to one value.
    pub transfer: Option<Arc<dyn ColorFunction>>,
}

/// What the coverage of a [`Mask`] is computed from.
#[derive(Debug, Clone)]
pub enum MaskKind {
    /// The opacity of the drawing.
    Alpha,
    /// The brightness of the drawing.
    Luminosity(Option<Backdrop>),
}

/// The color below a luminosity mask.
#[derive(Debug, Clone)]
pub struct Backdrop {
    /// Color space of the mask group.
    pub space: ColorSpace,
    /// One value per component of `space`.
    pub components: Arc<[f32]>,
}

/// A transparency group.
#[derive(Debug, Clone)]
pub struct Group {
    /// Area of the group, before `transform`.
    pub area: Rect,
    /// Maps `area` to page space.
    pub transform: Matrix,
    /// Space in which the group blends; `None` keeps the space of what is below.
    pub space: Option<ColorSpace>,
    /// Whether the group starts empty instead of on top of what is below it.
    pub isolated: bool,
    /// Whether each element replaces earlier ones instead of blending with them.
    pub knockout: bool,
    /// How the finished group is blended.
    pub blend_mode: BlendMode,
    /// Opacity of the finished group from 0 to 1.
    pub alpha: f32,
}

/// A repeated pattern cell.
#[derive(Debug, Clone)]
pub struct Tile {
    /// Area to cover with cells, in pattern space.
    pub area: Rect,
    /// Size and position of the first cell, in pattern space.
    pub cell: Rect,
    /// Horizontal distance between cells, in pattern space.
    pub x_step: f32,
    /// Vertical distance between cells, in pattern space.
    pub y_step: f32,
    /// Maps pattern space to page space.
    pub transform: Matrix,
    /// The same number for patterns that draw the same cell, or 0 if unknown.
    pub id: u64,
}

/// Settings for the events that follow [`Event::SetHints`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RenderHints {
    /// How image edges meet the pixel grid.
    pub image_fit: ImageFit,
}

/// How image edges meet the pixel grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ImageFit {
    /// An image fills every pixel it touches.
    #[default]
    Cover,
    /// Neighboring images meet without gaps or overlaps.
    Tiled,
}

/// What the text of [`Event::BeginMetatext`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetatextKind {
    /// The text to extract instead of the glyphs.
    ActualText,
    /// A description for readers who cannot see the content.
    Alternate,
    /// The full form of an abbreviation.
    Expansion,
    /// A title.
    Title,
}

impl Event {
    /// Returns this event with `matrix` applied after its own transform.
    #[must_use]
    pub fn transformed(&self, matrix: Matrix) -> Self {
        let mut event = self.clone();
        match &mut event {
            Self::FillPath { transform, .. }
            | Self::StrokePath { transform, .. }
            | Self::ClipPath { transform, .. }
            | Self::ClipStrokePath { transform, .. }
            | Self::FillText { transform, .. }
            | Self::StrokeText { transform, .. }
            | Self::ClipText { transform, .. }
            | Self::ClipStrokeText { transform, .. }
            | Self::IgnoreText { transform, .. }
            | Self::FillShading { transform, .. }
            | Self::FillImage { transform, .. }
            | Self::FillStencil { transform, .. }
            | Self::ClipStencil { transform, .. } => *transform = transform.concat(matrix),
            Self::BeginMask(mask) => {
                let mask = Arc::make_mut(mask);
                mask.transform = mask.transform.concat(matrix);
            }
            Self::BeginGroup(group) => {
                let group = Arc::make_mut(group);
                group.transform = group.transform.concat(matrix);
            }
            Self::BeginTile(tile) => {
                let tile = Arc::make_mut(tile);
                tile.transform = tile.transform.concat(matrix);
            }
            Self::PopClip
            | Self::EndMask
            | Self::EndGroup
            | Self::EndTile
            | Self::SetHints(_)
            | Self::SetDefaultColorSpaces(_)
            | Self::BeginLayer(_)
            | Self::EndLayer
            | Self::BeginStructure { .. }
            | Self::EndStructure
            | Self::BeginMetatext { .. }
            | Self::EndMetatext => {}
        }
        event
    }
}
