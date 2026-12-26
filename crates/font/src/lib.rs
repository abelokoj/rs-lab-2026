//! Font loading, encodings, shaping, and subsetting.
//!
//! [`Font`] reads a font file and gives access to its glyphs, [`shape()`] turns text into positioned
//! glyphs, and [`FontLibrary`] finds fonts for text that brings none.

mod bundled;
mod charmap;
pub mod cmap;
mod color;
mod embedding;
pub mod encoding;
mod error;
mod fingerprint;
mod font;
mod library;
mod outline_cache;
mod sfnt;
mod shape;
pub mod subset;
mod synthetic;
mod system;
#[cfg(test)]
mod testing;
pub mod type1;
mod types;
mod variation;

pub use bundled::BundledAssets;
pub use charmap::CmapTable;
pub use color::{
    BitmapPixels, ColorGlyph, CompositeMode, GlyphBitmap, GlyphColor, GradientExtend, GradientStop,
    PaintBrush, PaintNode,
};
pub use embedding::{EmbeddingLicense, EmbeddingRights};
pub use error::FontError;
pub use fingerprint::{GlyphMatch, GlyphMatcher};
pub use font::{Font, FontFormat, FontMetrics, Stroke};
pub use library::{AssetSource, FallbackQuery, FontLibrary, standard_font_name};
pub use outline_cache::OutlineCache;
pub use shape::{
    Caps, FeatureSetting, ShapeDirection, ShapeOptions, ShapedGlyph, ShapedRun, shape,
    shape_with_fallback,
};
pub use synthetic::SyntheticStyle;
pub use types::{GlyphId, WritingMode};
pub use variation::{NamedInstance, VariationAxis};

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BundledAssets>();
    assert_send_sync::<cmap::BundledCMaps>();
    assert_send_sync::<Font>();
    assert_send_sync::<FontError>();
    assert_send_sync::<FontLibrary>();
    assert_send_sync::<GlyphMatcher>();
    assert_send_sync::<OutlineCache>();
};
