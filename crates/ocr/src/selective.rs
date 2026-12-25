//! Selective OCR analysis: skips already-searchable pages or targets only textless image regions.
//!
//! Goes beyond `MuPDF`'s unconditional full-page OCR by inspecting each page's [`DisplayList`]
//! through [`rupdf_stext::TextPage`] before rasterizing or invoking an OCR engine.

use rupdf_core::{CancelToken, Rect};
use rupdf_display::{DisplayList, Event};
use rupdf_stext::{BlockContent, StextOptions, Style, TextPage};

use crate::OcrError;

/// Which pages or sub-regions should undergo OCR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum OcrScope {
    /// OCR every page unconditionally (matches `MuPDF`'s default behavior).
    #[default]
    AllPages,
    /// OCR only pages that lack usable existing text.
    TextlessPages,
    /// Preserve existing searchable text and OCR only textless pages or uncovered raster image
    /// regions (such as scanned figures or embedded tables on a hybrid page).
    TextlessRegions,
}

impl OcrScope {
    /// Parses a scope name (`"all"`, `"textless-pages"`, or `"textless-regions"`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidOptions`] for unrecognized names.
    pub fn parse(value: &str) -> Result<Self, OcrError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" | "all-pages" | "always" => Ok(Self::AllPages),
            "textless" | "textless-pages" | "pages" => Ok(Self::TextlessPages),
            "regions" | "textless-regions" | "selective" | "hybrid" => Ok(Self::TextlessRegions),
            other => Err(OcrError::InvalidOptions(format!(
                "unknown OCR scope {other:?}; expected all, textless-pages, or textless-regions"
            ))),
        }
    }
}

/// How existing invisible text (such as a previous OCR layer with `3 Tr`) is counted during
/// selective analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InvisibleTextPolicy {
    /// Treat existing invisible text as usable searchable text (avoid re-OCRing).
    #[default]
    CountAsExisting,
    /// Ignore existing invisible text so a page or region can be freshly `OCRed`.
    IgnoreInvisible,
}

/// Thresholds governing selective OCR decisions.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct SelectiveOptions {
    /// High-level selective mode.
    pub scope: OcrScope,
    /// Minimum count of non-whitespace usable characters needed for a page to count as searchable.
    pub min_existing_chars: usize,
    /// Minimum width and height (in points) for a raster image region to be considered for OCR.
    pub min_image_points: f32,
    /// Fraction of an image's area covered by existing text boxes above which the image is skipped.
    pub max_text_coverage_ratio: f32,
    /// Whether existing invisible (`3 Tr`) text counts as already-searchable text.
    pub invisible_text: InvisibleTextPolicy,
}

impl Default for SelectiveOptions {
    fn default() -> Self {
        Self {
            scope: OcrScope::AllPages,
            min_existing_chars: 16,
            min_image_points: 36.0,
            max_text_coverage_ratio: 0.15,
            invisible_text: InvisibleTextPolicy::CountAsExisting,
        }
    }
}

/// Outcome of selective OCR analysis for one page.
#[derive(Debug, Clone, PartialEq)]
pub enum PageOcrDecision {
    /// Page already has sufficient searchable text (and no uncovered textless image regions).
    Skip,
    /// Run OCR on the entire page.
    WholePage,
    /// Run OCR only on the listed page-space rectangles (leaving existing text untouched).
    Regions(Vec<Rect>),
}

/// Detailed diagnostic result returned by [`analyze_display_list`].
#[derive(Debug, Clone, PartialEq)]
pub struct SelectiveAnalysis {
    /// Action to take for this page.
    pub decision: PageOcrDecision,
    /// Number of usable non-whitespace characters found in the existing display list.
    pub existing_char_count: usize,
    /// Number of candidate raster images observed on the page.
    pub image_count: usize,
}

/// Inspects `list` to decide whether the page should be skipped, `OCRed` whole, or `OCRed` in
/// specific textless image regions.
///
/// # Errors
///
/// Returns [`OcrError::Cancelled`] if `cancel` is triggered.
pub fn analyze_display_list(
    list: &DisplayList,
    options: &SelectiveOptions,
    cancel: &CancelToken,
) -> Result<SelectiveAnalysis, OcrError> {
    cancel.check()?;
    if options.scope == OcrScope::AllPages {
        return Ok(SelectiveAnalysis {
            decision: PageOcrDecision::WholePage,
            existing_char_count: 0,
            image_count: 0,
        });
    }

    let stext_opts = StextOptions {
        preserve_images: true,
        clip: true,
        ..StextOptions::default()
    };
    let text_page = TextPage::from_display_list(list, &stext_opts, cancel)?;

    let usable_chars: Vec<Rect> = text_page
        .chars()
        .iter()
        .filter(|ch| {
            !ch.c.is_whitespace()
                && ch.c != '\u{FFFD}'
                && (options.invisible_text == InvisibleTextPolicy::CountAsExisting
                    || !ch.style.contains(Style::INVISIBLE))
        })
        .map(|ch| ch.quad.bounds())
        .filter(|r| r.is_valid() && !r.is_empty())
        .collect();

    let existing_char_count = usable_chars.len();
    let page_bounds = list.bounds();

    let mut image_rects: Vec<Rect> = Vec::new();
    for block in text_page.all_blocks() {
        if let BlockContent::Image(_) = block.content {
            let clipped = if page_bounds.is_valid() && !page_bounds.is_infinite() {
                block.bbox.intersect(page_bounds)
            } else {
                block.bbox
            };
            if clipped.width() >= options.min_image_points
                && clipped.height() >= options.min_image_points
            {
                image_rects.push(clipped);
            }
        }
    }
    let image_count = image_rects.len();

    let has_drawable_non_text = image_count > 0
        || list.events().any(|ev| {
            matches!(
                ev,
                Event::FillPath { .. }
                    | Event::StrokePath { .. }
                    | Event::FillImage { .. }
                    | Event::FillStencil { .. }
            )
        });

    match options.scope {
        OcrScope::AllPages => unreachable!("handled above"),
        OcrScope::TextlessPages => {
            let decision = if existing_char_count >= options.min_existing_chars {
                PageOcrDecision::Skip
            } else if has_drawable_non_text {
                PageOcrDecision::WholePage
            } else {
                PageOcrDecision::Skip
            };
            Ok(SelectiveAnalysis {
                decision,
                existing_char_count,
                image_count,
            })
        }
        OcrScope::TextlessRegions => {
            if existing_char_count < options.min_existing_chars {
                let decision = if has_drawable_non_text {
                    PageOcrDecision::WholePage
                } else {
                    PageOcrDecision::Skip
                };
                return Ok(SelectiveAnalysis {
                    decision,
                    existing_char_count,
                    image_count,
                });
            }

            // Page already has usable native text: find only raster image regions without
            // meaningful text overlay.
            let mut regions: Vec<Rect> = Vec::new();
            for img_rect in image_rects {
                let img_area = (img_rect.width() * img_rect.height()).max(1.0);
                let mut inside_chars = 0_usize;
                let mut covered_area = 0.0_f32;
                for &ch_box in &usable_chars {
                    let inter = img_rect.intersect(ch_box);
                    if !inter.is_empty() {
                        inside_chars += 1;
                        covered_area += inter.width() * inter.height();
                    }
                }
                let coverage = (covered_area / img_area).clamp(0.0, 1.0);
                if inside_chars < 4 && coverage <= options.max_text_coverage_ratio {
                    regions.push(img_rect);
                }
            }
            let merged = merge_overlapping_rects(regions);
            let decision = if merged.is_empty() {
                PageOcrDecision::Skip
            } else {
                PageOcrDecision::Regions(merged)
            };
            Ok(SelectiveAnalysis {
                decision,
                existing_char_count,
                image_count,
            })
        }
    }
}

/// Merges overlapping or nearly touching candidate image regions so each scanned figure is `OCRed`
/// once.
fn merge_overlapping_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    if rects.len() <= 1 {
        return rects;
    }
    rects.sort_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
    let mut merged: Vec<Rect> = Vec::new();
    for r in rects {
        let mut combined = false;
        for existing in &mut merged {
            if !existing.inset(-2.0, -2.0).intersect(r).is_empty() {
                *existing = existing.union(r);
                combined = true;
                break;
            }
        }
        if !combined {
            merged.push(r);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_color::{ColorParams, ColorSpace};
    use rupdf_core::{Matrix, Point};
    use rupdf_display::{
        GlyphDrawing, GlyphProgram, Image, ImageKind, ImageRequest, ImageSource, ImageSourceError,
        Paint, Raster, RasterSamples, Text, TextFont, TextSpan,
    };
    use rupdf_font::{GlyphId, WritingMode};

    use super::*;

    struct DummyImage;
    impl ImageSource for DummyImage {
        fn decode(
            &self,
            _request: ImageRequest,
            _cancel: &CancelToken,
        ) -> Result<Arc<Raster>, ImageSourceError> {
            Ok(Arc::new(Raster {
                width: 4,
                height: 4,
                components: 1,
                has_alpha: false,
                samples: RasterSamples::Eight(vec![200; 16]),
            }))
        }
    }

    struct DummyFont;
    impl GlyphProgram for DummyFont {
        fn name(&self) -> &str {
            "Dummy"
        }

        fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
            Rect::new(0.0, 0.0, 0.5, 0.8)
        }

        fn glyph(&self, _glyph: GlyphId) -> Option<GlyphDrawing> {
            None
        }
    }

    fn text_event(content: &str, x: f32, y: f32, invisible: bool) -> Event {
        let mut span = TextSpan::new(
            TextFont::Program(Arc::new(DummyFont)),
            Matrix::new(12.0, 0.0, 0.0, -12.0, 0.0, 0.0),
            WritingMode::Horizontal,
        );
        for (i, ch) in content.chars().enumerate() {
            let mut buf = [0_u8; 4];
            let s = ch.encode_utf8(&mut buf);
            span.push(
                Some(GlyphId(u32::from(ch))),
                Point::new(x + i as f32 * 6.0, y),
                0.5,
                u32::from(ch),
                s,
            );
        }
        let text = Arc::new(Text { spans: vec![span] });
        if invisible {
            Event::IgnoreText {
                text,
                transform: Matrix::IDENTITY,
            }
        } else {
            Event::FillText {
                text,
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            }
        }
    }

    fn image_event(rect: Rect) -> Event {
        let image = Image::new(
            (100, 80),
            8,
            ImageKind::Color(ColorSpace::device_gray()),
            Arc::new(DummyImage),
        );
        let transform = Matrix::new(rect.width(), 0.0, 0.0, -rect.height(), rect.x0, rect.y1);
        Event::FillImage {
            image,
            transform,
            alpha: 1.0,
            params: ColorParams::default(),
        }
    }

    #[test]
    fn selective_skips_text_pages_and_targets_only_uncovered_figures() {
        let cancel = CancelToken::new();
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 500.0, 700.0));
        b.push(text_event(
            "This page already contains native searchable text.",
            30.0,
            60.0,
            false,
        ));
        // Uncovered scanned figure lower down on the page.
        let fig = Rect::new(40.0, 200.0, 340.0, 420.0);
        b.push(image_event(fig));
        let hybrid = b.finish();

        let opts_pages = SelectiveOptions {
            scope: OcrScope::TextlessPages,
            ..SelectiveOptions::default()
        };
        let res_pages = analyze_display_list(&hybrid, &opts_pages, &cancel).expect("pages");
        assert_eq!(res_pages.decision, PageOcrDecision::Skip);

        let opts_regions = SelectiveOptions {
            scope: OcrScope::TextlessRegions,
            ..SelectiveOptions::default()
        };
        let res_regions = analyze_display_list(&hybrid, &opts_regions, &cancel).expect("regions");
        match res_regions.decision {
            PageOcrDecision::Regions(regs) => {
                assert_eq!(regs.len(), 1);
                assert!((regs[0].x0 - 40.0).abs() < 1.0 && (regs[0].y0 - 200.0).abs() < 1.0);
            }
            other => panic!("expected Regions, got {other:?}"),
        }

        // Scanned-only page (only an image, no text) triggers WholePage.
        let mut scan_b = DisplayList::builder(Rect::new(0.0, 0.0, 500.0, 700.0));
        scan_b.push(image_event(Rect::new(0.0, 0.0, 500.0, 700.0)));
        let scan = scan_b.finish();
        let res_scan = analyze_display_list(&scan, &opts_regions, &cancel).expect("scan");
        assert_eq!(res_scan.decision, PageOcrDecision::WholePage);
    }

    #[test]
    fn ignore_invisible_policy_allows_re_ocring_pages() {
        let cancel = CancelToken::new();
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 400.0));
        b.push(image_event(Rect::new(0.0, 0.0, 400.0, 400.0)));
        b.push(text_event(
            "Previously generated invisible OCR text layer.",
            20.0,
            80.0,
            true,
        ));
        let list = b.finish();

        let keep = SelectiveOptions {
            scope: OcrScope::TextlessPages,
            invisible_text: InvisibleTextPolicy::CountAsExisting,
            ..SelectiveOptions::default()
        };
        assert_eq!(
            analyze_display_list(&list, &keep, &cancel)
                .expect("keep")
                .decision,
            PageOcrDecision::Skip
        );

        let redo = SelectiveOptions {
            scope: OcrScope::TextlessPages,
            invisible_text: InvisibleTextPolicy::IgnoreInvisible,
            ..SelectiveOptions::default()
        };
        assert_eq!(
            analyze_display_list(&list, &redo, &cancel)
                .expect("redo")
                .decision,
            PageOcrDecision::WholePage
        );
    }
}
