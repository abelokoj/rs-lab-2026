//! Splitting pages into tiled poster grids (like `mutool poster`).

use std::collections::HashSet;

use rupdf_core::{CancelToken, Rect};

use super::ProtectError;
use super::read;
use crate::syntax::{Dict, Edit, File, Object};

/// Horizontal order in which poster tiles are emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HorizontalOrder {
    /// Left column first (standard for LTR documents).
    #[default]
    LeftToRight,
    /// Right column first (for RTL documents).
    RightToLeft,
}

/// Vertical order in which poster tiles are emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VerticalOrder {
    /// Top row first.
    #[default]
    TopToBottom,
    /// Bottom row first.
    BottomToTop,
}

/// Options for [`poster`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PosterOptions {
    /// Horizontal divisions (columns per page; must be at least 1).
    pub x_divisions: u32,
    /// Vertical divisions (rows per page; must be at least 1).
    pub y_divisions: u32,
    /// Optional overlap margin in points added along interior cut edges (default `0.0`).
    pub overlap: f32,
    /// Order across columns.
    pub horizontal: HorizontalOrder,
    /// Order across rows.
    pub vertical: VerticalOrder,
    /// Zero-based page indices to split, or `None` to split all pages. Unselected pages stay as
    /// single pages in their original positions.
    pub pages: Option<Vec<usize>>,
}

impl PosterOptions {
    /// Creates poster options dividing each page into `x_divisions` columns by `y_divisions` rows.
    #[must_use]
    pub const fn new(x_divisions: u32, y_divisions: u32) -> Self {
        Self {
            x_divisions,
            y_divisions,
            overlap: 0.0,
            horizontal: HorizontalOrder::LeftToRight,
            vertical: VerticalOrder::TopToBottom,
            pages: None,
        }
    }
}

impl Default for PosterOptions {
    fn default() -> Self {
        Self::new(1, 1)
    }
}

/// Splits selected pages of `file` into a grid of tiled pages.
///
/// Shared page content and resources are referenced rather than duplicated; annotations are
/// filtered to those overlapping each tile.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if either division is 0 or overlap is negative/non-finite,
/// [`ProtectError::LimitExceeded`] if the resulting page count would overflow limits, or
/// [`ProtectError::Syntax`] if a page index is out of range.
pub fn poster(
    file: &File,
    options: &PosterOptions,
    cancel: &CancelToken,
) -> Result<File, ProtectError> {
    const MAX_OUTPUT_PAGES: usize = 100_000;
    cancel.check()?;
    if options.x_divisions == 0 || options.y_divisions == 0 {
        return Err(ProtectError::InvalidInput(
            "poster divisions must be at least 1",
        ));
    }
    if !options.overlap.is_finite() || options.overlap < 0.0 {
        return Err(ProtectError::InvalidInput(
            "poster overlap must be a finite non-negative number",
        ));
    }
    let selected = read::page_list(file, options.pages.as_deref())?;
    let selected_set: HashSet<usize> = selected.into_iter().collect();

    let tiles_per_page = usize::try_from(options.x_divisions)
        .ok()
        .and_then(|x| usize::try_from(options.y_divisions).ok()?.checked_mul(x))
        .ok_or(ProtectError::LimitExceeded("poster tile count"))?;
    let estimated = file
        .page_count()
        .saturating_sub(selected_set.len())
        .saturating_add(selected_set.len().saturating_mul(tiles_per_page));
    if estimated > MAX_OUTPUT_PAGES {
        return Err(ProtectError::LimitExceeded("poster page count"));
    }

    if options.x_divisions == 1 && options.y_divisions == 1 {
        return Ok(file.clone());
    }

    let mut edit = Edit::new(file);
    let orig_count = file.page_count();
    let mut new_pages: Vec<Dict> = Vec::with_capacity(estimated);

    for page_index in 0..orig_count {
        cancel.check()?;
        let page = file.page(page_index)?;
        let standalone = page.to_standalone_dict();
        if !selected_set.contains(&page_index) {
            new_pages.push(standalone);
            continue;
        }

        let geometry = page.geometry(file);
        let bounds = geometry.bounds();
        let to_pdf = geometry.to_pdf();
        let tile_w = bounds.width() / options.x_divisions as f32;
        let tile_h = bounds.height() / options.y_divisions as f32;

        let cols: Vec<u32> = match options.horizontal {
            HorizontalOrder::LeftToRight => (0..options.x_divisions).collect(),
            HorizontalOrder::RightToLeft => (0..options.x_divisions).rev().collect(),
        };
        let rows: Vec<u32> = match options.vertical {
            VerticalOrder::TopToBottom => (0..options.y_divisions).collect(),
            VerticalOrder::BottomToTop => (0..options.y_divisions).rev().collect(),
        };

        let annots = read::array(file, &standalone, "Annots");

        for &row in &rows {
            for &col in &cols {
                let x0 = (bounds.x0 + col as f32 * tile_w
                    - if col > 0 { options.overlap } else { 0.0 })
                .max(bounds.x0);
                let x1 = (bounds.x0
                    + (col + 1) as f32 * tile_w
                    + if col + 1 < options.x_divisions {
                        options.overlap
                    } else {
                        0.0
                    })
                .min(bounds.x1);
                let y0 = (bounds.y0 + row as f32 * tile_h
                    - if row > 0 { options.overlap } else { 0.0 })
                .max(bounds.y0);
                let y1 = (bounds.y0
                    + (row + 1) as f32 * tile_h
                    + if row + 1 < options.y_divisions {
                        options.overlap
                    } else {
                        0.0
                    })
                .min(bounds.y1);

                let page_tile = Rect::new(x0, y0, x1, y1);
                let pdf_tile = to_pdf.transform_rect(page_tile);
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

    // Replace existing pages with tiled pages through syntax::Edit.
    let insert_at = orig_count;
    for (offset, dict) in new_pages.into_iter().enumerate() {
        edit.insert_page(insert_at + offset, dict)?;
    }
    let total = edit.file().page_count();
    let keep_order: Vec<usize> = (orig_count..total).collect();
    edit.rearrange_pages(&keep_order)?;

    Ok(edit.commit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file;

    #[test]
    fn splits_page_into_2x2_poster_tiles() {
        let file = page_file("", "BT ET", "");
        let tiled =
            poster(&file, &PosterOptions::new(2, 2), &CancelToken::default()).expect("posters");
        assert_eq!(tiled.page_count(), 4);
        // Page is 200x100; top-left tile in page space (0..100, 0..50) maps to PDF (0..100, 50..100).
        assert_eq!(
            tiled.page(0).expect("t0").media_box(&tiled),
            Rect::new(0.0, 50.0, 100.0, 100.0)
        );
        assert_eq!(
            tiled.page(1).expect("t1").media_box(&tiled),
            Rect::new(100.0, 50.0, 200.0, 100.0)
        );
        assert_eq!(
            tiled.page(2).expect("t2").media_box(&tiled),
            Rect::new(0.0, 0.0, 100.0, 50.0)
        );
        assert_eq!(
            tiled.page(3).expect("t3").media_box(&tiled),
            Rect::new(100.0, 0.0, 200.0, 50.0)
        );
    }

    #[test]
    fn rejects_zero_divisions() {
        let file = page_file("", "", "");
        assert!(matches!(
            poster(&file, &PosterOptions::new(0, 2), &CancelToken::default()),
            Err(ProtectError::InvalidInput(_))
        ));
    }
}
