//! Whole-document recoloring built on [`crate::content::Recolorer`].

use rupdf_core::CancelToken;

use super::ProtectError;
use super::read;
use crate::content::{Recolorer, TargetColors, rewrite_pages};
use crate::resource::Loader;
use crate::syntax::{Edit, File};

/// Options for [`recolor`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecolorOptions {
    /// Target device color space (`Gray`, `Rgb`, or `Cmyk`).
    pub target: TargetColors,
    /// Zero-based page indices to convert, or `None` for every page.
    pub pages: Option<Vec<usize>>,
    /// Remove catalog `/OutputIntents` when recoloring the whole document.
    pub strip_output_intents: bool,
}

impl RecolorOptions {
    /// Creates options converting the entire document to `target`.
    #[must_use]
    pub const fn new(target: TargetColors) -> Self {
        Self {
            target,
            pages: None,
            strip_output_intents: false,
        }
    }
}

/// Converts colors, images, shadings, patterns, and transparency groups across the selected pages
/// to `options.target`.
///
/// # Errors
///
/// Fails if any page index is out of range, rewriting fails, or `cancel` is cancelled.
pub fn recolor(
    file: &File,
    loader: &Loader,
    options: &RecolorOptions,
    cancel: &CancelToken,
) -> Result<File, ProtectError> {
    cancel.check()?;
    let pages = read::page_list(file, options.pages.as_deref())?;
    let mut edit = Edit::new(file);
    let mut filter = Recolorer::new(options.target);
    rewrite_pages(&mut edit, loader, &pages, &mut filter, cancel)?;
    if options.strip_output_intents && options.pages.is_none() {
        edit.update_root(|root| {
            root.remove("OutputIntents");
        });
    }
    Ok(edit.commit())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::*;
    use crate::protect::testing::{page_file, page_text};
    use crate::resource::LoaderOptions;

    #[test]
    fn recolors_whole_document_to_gray() {
        let file = page_file("", "1 0 0 rg 0 0 10 10 re f", "");
        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );
        let gray = recolor(
            &file,
            &loader,
            &RecolorOptions::new(TargetColors::Gray),
            &CancelToken::default(),
        )
        .expect("recolors");
        let text = page_text(&gray, 0);
        assert!(text.contains(" g\n") || text.contains(" g"), "got: {text}");
        assert!(!text.contains(" rg"));
    }
}
