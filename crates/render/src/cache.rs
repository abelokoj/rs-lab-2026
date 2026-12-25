//! Results kept for reuse while drawing.

use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace, DefaultColorSpaces};
use rupdf_core::Cache;
use rupdf_display::{GlyphProgram, Image, ImageFit};

use crate::coverage::Coverage;
use crate::image::Prepared;
use crate::raster::AntiAliasing;
use crate::{Depth, Pixmap};

/// Where a glyph comes from. Both numbers are unique while the entry exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FontKey {
    Font(u64),
    /// Address of a glyph program, which the entry keeps alive.
    Program(usize),
}

/// A glyph at a size and a position between pixels.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GlyphKey {
    pub(crate) font: FontKey,
    pub(crate) glyph: u32,
    /// Bits of the scaling part of the matrix.
    pub(crate) matrix: [u32; 4],
    pub(crate) phase: (u8, u8),
    pub(crate) mode: AntiAliasing,
    /// Glyph programs around this one, which decide how deep it may nest further ones.
    pub(crate) nesting: usize,
}

pub(crate) struct GlyphMask {
    pub(crate) coverage: Coverage,
    /// Keeps the address in the key from being used again.
    pub(crate) _owner: Option<Arc<dyn GlyphProgram>>,
}

/// An image, resized and converted for one use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ImageKey {
    pub(crate) id: usize,
    pub(crate) size: (u32, u32),
    /// Colors wanted, or `None` for coverage.
    pub(crate) colors: Option<(ColorSpace, ColorSpace, ColorParams)>,
    pub(crate) depth: Depth,
}

/// One period of a pattern as a bitmap.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CellKey {
    pub(crate) id: u64,
    /// Bits of the matrix, the cell, and the steps.
    pub(crate) geometry: [u32; 12],
    /// Pixels of the bitmap.
    pub(crate) size: (u32, u32),
    pub(crate) space: ColorSpace,
    pub(crate) colorants: usize,
    pub(crate) depth: Depth,
    pub(crate) fit: ImageFit,
    /// Patterns around this one, which decide how deep it may nest further ones.
    pub(crate) nesting: usize,
    /// Address of the default color spaces, which the entry keeps alive; 0 for none.
    pub(crate) defaults: usize,
}

pub(crate) struct Cell {
    pub(crate) pixmap: Pixmap,
    /// Keeps the address in the key from being used again.
    pub(crate) _defaults: Option<Arc<DefaultColorSpaces>>,
}

/// Caches shared by all threads that draw with the same options.
#[derive(Debug)]
pub(crate) struct RenderCache {
    pub(crate) glyphs: Cache<GlyphKey, GlyphMask>,
    pub(crate) images: Cache<ImageKey, Prepared>,
    pub(crate) cells: Cache<CellKey, Cell>,
    /// Bitmap glyphs as images, so that `images` recognizes them.
    pub(crate) glyph_images: Cache<(u64, u32), Image>,
}

impl RenderCache {
    /// Splits `max_bytes` between the caches; images are by far the largest.
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            glyphs: Cache::new(max_bytes / 8),
            images: Cache::new(max_bytes / 2),
            cells: Cache::new(max_bytes / 4),
            glyph_images: Cache::new(max_bytes / 8),
        }
    }
}
