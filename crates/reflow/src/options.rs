//! Settings shared by every reader.

use std::fmt;
use std::sync::Arc;

use rupdf_core::archive::Archive;
use rupdf_core::{Diagnostics, Limits};
use rupdf_display::Layout;
use rupdf_font::FontLibrary;

use crate::fixed::svg::Rasterizer;

/// How a document is opened.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Limits on memory and nesting.
    pub limits: Limits,
    /// Fonts for text whose own font is missing.
    pub fonts: Arc<FontLibrary>,
    /// Files that a document without an archive of its own may refer to.
    ///
    /// Without it, such references are left out. Nothing is ever loaded from the network.
    pub resources: Option<Arc<dyn Archive>>,
    /// First layout of reflowable documents.
    pub layout: Layout,
    /// Collects warnings about damaged content.
    pub diagnostics: Diagnostics,
    /// Draws the inputs of SVG filters that compute with pixels, such as blurs.
    ///
    /// Without it, such filters are approximated and reported.
    pub rasterizer: Option<Arc<dyn Rasterizer>>,
}

impl fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenOptions")
            .field("limits", &self.limits)
            .field("has_resources", &self.resources.is_some())
            .field("layout", &self.layout)
            .field("has_rasterizer", &self.rasterizer.is_some())
            .finish_non_exhaustive()
    }
}
