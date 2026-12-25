//! Outlines kept ready for drawing the same glyph again.

use std::sync::Arc;

use rupdf_core::{Cache, Path, PathSegment};

use crate::{Font, GlyphId};

/// Keeps the outlines of recently drawn glyphs, up to a number of bytes.
///
/// Any number of fonts and threads may share one cache.
pub struct OutlineCache {
    paths: Cache<(u64, GlyphId), Path>,
}

impl OutlineCache {
    /// Creates a cache that holds about `max_bytes` of outlines; 0 turns it off.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            paths: Cache::new(max_bytes),
        }
    }

    /// Returns the outline of a glyph like [`Font::outline`], reading it only the first time.
    #[must_use]
    pub fn outline(&self, font: &Font, glyph: GlyphId) -> Option<Arc<Path>> {
        let key = (font.id(), glyph);
        if let Some(path) = self.paths.get(&key) {
            return Some(path);
        }
        let path = font.outline(glyph)?;
        let cost = size_of::<Path>() + size_of_val::<[PathSegment]>(path.segments());
        Some(self.paths.insert(key, Arc::new(path), cost))
    }

    /// Drops every outline.
    pub fn clear(&self) {
        self.paths.clear();
    }
}

impl std::fmt::Debug for OutlineCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutlineCache")
            .field("bytes", &self.paths.bytes())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SyntheticStyle;
    use crate::testing::TestFont;

    #[test]
    fn outlines_are_shared_but_not_between_styles() {
        let cache = OutlineCache::new(1 << 20);
        let font = TestFont::squares("Test", "a").font();
        let first = cache.outline(&font, GlyphId(1)).expect("a square");
        let again = cache.outline(&font.clone(), GlyphId(1)).expect("a square");
        assert!(Arc::ptr_eq(&first, &again));
        let bold = font.with_synthetic(SyntheticStyle {
            embolden: SyntheticStyle::BOLD_STRENGTH,
            slant: 0.0,
        });
        assert_ne!(cache.outline(&bold, GlyphId(1)).as_deref(), Some(&*first));
        assert!(cache.outline(&font, GlyphId(9)).is_none());
    }
}
