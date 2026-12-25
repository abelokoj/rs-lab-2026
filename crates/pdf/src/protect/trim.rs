//! Trimming pages to a box and removing content that falls entirely outside it.

use std::collections::BTreeMap;

use rupdf_core::{CancelToken, Matrix, Path, Rect};
use rupdf_display::FillRule;
use rupdf_font::WritingMode;

use super::ProtectError;
use super::read;
use crate::content::{
    ContentError, ContentFilter, FilterContext, Operation, PathPainting, ResourceKind, Step,
    TextItem, TextState, rewrite_pages,
};
use crate::resource::Loader;
use crate::syntax::{Edit, File, Object, Page, PdfString};

/// Which PDF page box [`trim`] crops to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PageBox {
    /// `/MediaBox`
    Media,
    /// `/CropBox` (falls back to `/MediaBox`)
    #[default]
    Crop,
    /// `/BleedBox` (falls back to `/CropBox`)
    Bleed,
    /// `/TrimBox` (falls back to `/CropBox`)
    Trim,
    /// `/ArtBox` (falls back to `/CropBox`)
    Art,
}

/// Whether [`trim`] removes content streams / annotations outside the target box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TrimOutside {
    /// Remove glyphs, paths, images, and annotations completely outside the box.
    #[default]
    Remove,
    /// Only update the page box dictionaries without filtering content.
    KeepContent,
}

/// Options for [`trim`].
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct TrimOptions {
    /// Which box to trim to when [`Self::custom_box`] is `None`.
    pub box_kind: PageBox,
    /// Optional explicit box in **page space** (origin at top-left, y pointing down) overriding
    /// [`Self::box_kind`].
    pub custom_box: Option<Rect>,
    /// Pages to trim (zero-based), or `None` for all pages.
    pub pages: Option<Vec<usize>>,
    /// Whether to remove content completely outside the trimmed box.
    pub outside: TrimOutside,
    /// Whether to also remove annotations completely outside the trimmed box.
    pub trim_annotations: TrimOutside,
}

/// Summary of what [`trim`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TrimReport {
    /// Pages whose boxes were trimmed.
    pub pages_trimmed: usize,
    /// Glyphs removed outside the box.
    pub removed_glyphs: usize,
    /// Paths removed outside the box.
    pub removed_paths: usize,
    /// Images removed outside the box.
    pub removed_images: usize,
    /// Annotations removed outside the box.
    pub removed_annotations: usize,
}

/// Crops pages to a box, updating `/MediaBox` and `/CropBox` (and clipping `/BleedBox`,
/// `/TrimBox`, `/ArtBox`) and removing content completely outside the box.
///
/// # Errors
///
/// Fails if any page index is out of range, the resulting box has no area, rewriting fails, or
/// `cancel` is cancelled.
pub fn trim(
    file: &File,
    loader: &Loader,
    options: &TrimOptions,
    cancel: &CancelToken,
) -> Result<(File, TrimReport), ProtectError> {
    cancel.check()?;
    let pages = read::page_list(file, options.pages.as_deref())?;
    let mut edit = Edit::new(file);
    let mut report = TrimReport::default();

    for page_index in pages {
        cancel.check()?;
        let snapshot = edit.file().clone();
        let page = snapshot.page(page_index)?;
        let Some(page_id) = page.id() else {
            return Err(ProtectError::Unsupported(
                "trimming a page stored inline in the page tree",
            ));
        };
        let geometry = page.geometry(&snapshot);
        let to_page = geometry.to_page();
        let to_pdf = geometry.to_pdf();

        let (pdf_box, page_box) = match options.custom_box {
            Some(custom) => {
                if custom.is_empty() {
                    return Err(ProtectError::InvalidInput("trim box has no area"));
                }
                let pdf = to_pdf.transform_rect(custom);
                (pdf, custom)
            }
            None => {
                let pdf = resolve_page_box(&snapshot, &page, options.box_kind);
                let page_rect = to_page.transform_rect(pdf);
                (pdf, page_rect)
            }
        };

        if options.outside == TrimOutside::Remove {
            let mut filter = TrimFilter::new(page_box);
            rewrite_pages(&mut edit, loader, &[page_index], &mut filter, cancel)?;
            report.removed_glyphs += filter.removed_glyphs;
            report.removed_paths += filter.removed_paths;
            report.removed_images += filter.removed_images;
        }

        if options.trim_annotations == TrimOutside::Remove {
            let current = edit.file().clone();
            let cur_page = current.page(page_index)?;
            let annots = read::array(&current, cur_page.dict(), "Annots");
            if !annots.is_empty() {
                let before = annots.len();
                let kept: Vec<Object> = annots
                    .into_iter()
                    .filter(|item| {
                        let resolved = current.resolve(item);
                        let Some(dict) = resolved.as_dict() else {
                            return true;
                        };
                        match read::rect(&current, dict, "Rect") {
                            Some(annot_pdf) => !annot_pdf.intersect(pdf_box).is_empty(),
                            None => true,
                        }
                    })
                    .collect();
                let removed = before - kept.len();
                if removed > 0 {
                    report.removed_annotations += removed;
                    edit.update_dict(page_id, |dict| {
                        if kept.is_empty() {
                            dict.remove("Annots");
                        } else {
                            dict.set("Annots", kept);
                        }
                    })?;
                }
            }
        }

        // Update page box entries.
        let box_obj = read::rect_object(pdf_box);
        let current = edit.file().clone();
        edit.update_dict(page_id, |dict| {
            dict.set("MediaBox", box_obj.clone());
            dict.set("CropBox", box_obj.clone());
            for key in ["BleedBox", "TrimBox", "ArtBox"] {
                if let Some(existing) = read::rect(&current, dict, key) {
                    let clipped = existing.intersect(pdf_box);
                    if clipped.is_empty() {
                        dict.set(key, box_obj.clone());
                    } else {
                        dict.set(key, read::rect_object(clipped));
                    }
                }
            }
        })?;
        report.pages_trimmed += 1;
    }

    Ok((edit.commit(), report))
}

fn resolve_page_box(file: &File, page: &Page, kind: PageBox) -> Rect {
    let get_box = |key: &str| {
        page.attribute(key).and_then(|obj| {
            let resolved = file.resolve(obj);
            let items = resolved.as_array()?;
            let nums: Vec<f32> = items
                .iter()
                .filter_map(|item| read::real(&file.resolve(item)))
                .collect();
            let [x0, y0, x1, y1] = *nums.first_chunk::<4>()?;
            let r = Rect::new(x0, y0, x1, y1);
            (!r.is_empty()).then_some(r)
        })
    };
    let media = page.media_box(file);
    let crop = page.crop_box(file);
    match kind {
        PageBox::Media => media,
        PageBox::Crop => crop,
        PageBox::Bleed => get_box("BleedBox").unwrap_or(crop),
        PageBox::Trim => get_box("TrimBox").unwrap_or(crop),
        PageBox::Art => get_box("ArtBox").unwrap_or(crop),
    }
}

struct PendingPath {
    ops: Vec<Operation>,
    path: Path,
    clip: Option<FillRule>,
}

struct TrimFilter {
    keep_box: Rect,
    paths: BTreeMap<usize, PendingPath>,
    removed_glyphs: usize,
    removed_paths: usize,
    removed_images: usize,
}

impl TrimFilter {
    fn new(keep_box: Rect) -> Self {
        Self {
            keep_box,
            paths: BTreeMap::new(),
            removed_glyphs: 0,
            removed_paths: 0,
            removed_images: 0,
        }
    }

    fn is_outside(&self, rect: Rect) -> bool {
        rect.is_valid() && self.keep_box.intersect(rect).is_empty()
    }

    fn filter_text(&mut self, operation: &Operation, context: &FilterContext<'_>) -> Step {
        let state = context.state();
        let mut text = state.text.clone();
        let Some(font) = text.font.clone() else {
            return Step::Keep;
        };
        let ctm = state.ctm;
        let mode = font.writing_mode();

        let mut prefix_ops = Vec::new();
        let items: Vec<TextItem> = match operation {
            Operation::ShowText(s) => vec![TextItem::Text(s.clone())],
            Operation::ShowAdjusted(items) => items.to_vec(),
            Operation::NextLineShow(s) => {
                prefix_ops.push(Operation::NextLine);
                let moved = Matrix::translate(0.0, -text.leading).concat(text.line_matrix);
                if moved.is_finite() {
                    text.line_matrix = moved;
                    text.matrix = moved;
                }
                vec![TextItem::Text(s.clone())]
            }
            Operation::NextLineShowSpaced {
                word_spacing,
                char_spacing,
                text: s,
            } => {
                prefix_ops.push(Operation::WordSpacing(*word_spacing));
                prefix_ops.push(Operation::CharSpacing(*char_spacing));
                prefix_ops.push(Operation::NextLine);
                text.word_spacing = *word_spacing;
                text.char_spacing = *char_spacing;
                let moved = Matrix::translate(0.0, -text.leading).concat(text.line_matrix);
                if moved.is_finite() {
                    text.line_matrix = moved;
                    text.matrix = moved;
                }
                vec![TextItem::Text(s.clone())]
            }
            _ => return Step::Keep,
        };

        let mut any_removed = false;
        let mut out_items: Vec<TextItem> = Vec::new();
        let mut kept_bytes: Vec<u8> = Vec::new();
        let mut pending_skip = 0.0_f32;

        let flush_kept = |kept: &mut Vec<u8>, out: &mut Vec<TextItem>| {
            if !kept.is_empty() {
                out.push(TextItem::Text(PdfString::new(std::mem::take(kept))));
            }
        };
        let flush_skip = |skip: &mut f32, size: f32, out: &mut Vec<TextItem>| {
            if skip.abs() > 1e-6 && size.abs() > 1e-6 {
                let adj = -(*skip / size) * 1000.0;
                if let Some(TextItem::Adjust(prev)) = out.last_mut() {
                    *prev += adj;
                } else {
                    out.push(TextItem::Adjust(adj));
                }
            }
            *skip = 0.0;
        };

        for item in items {
            match item {
                TextItem::Adjust(by) => {
                    let dist = -by / 1000.0 * text.size;
                    step_text(&mut text, dist, mode);
                    if pending_skip.abs() > 1e-6 {
                        pending_skip += dist;
                    } else {
                        flush_kept(&mut kept_bytes, &mut out_items);
                        out_items.push(TextItem::Adjust(by));
                    }
                }
                TextItem::Text(s) => {
                    let raw = s.as_bytes();
                    let mut offset = 0;
                    for code in font.decode(raw) {
                        let step = code.len.max(1).min(raw.len().saturating_sub(offset));
                        let slice = raw.get(offset..offset + step).unwrap_or_default();
                        offset += step;

                        let mut gmat = Matrix::scale(code.scale_x, 1.0).concat(text.glyph_matrix());
                        let mut advance = code.width;
                        if let (WritingMode::Vertical, Some(v)) = (mode, &code.vertical) {
                            gmat = Matrix::scale(code.scale_x, 1.0)
                                .concat(Matrix::translate(-v.origin.x, -v.origin.y))
                                .concat(text.glyph_matrix());
                            advance = v.advance;
                        }
                        let em_box = font
                            .font()
                            .and_then(|f| code.glyph.map(|g| f.glyph_bounds(g)))
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| Rect::new(0.0, -0.22, code.width.max(0.25), 0.85));
                        let page_box = gmat.concat(ctm).transform_rect(em_box);

                        let mut dist = advance * text.size + text.char_spacing;
                        if code.is_space {
                            dist += text.word_spacing;
                        }
                        step_text(&mut text, dist, mode);

                        if self.is_outside(page_box) {
                            any_removed = true;
                            self.removed_glyphs += 1;
                            flush_kept(&mut kept_bytes, &mut out_items);
                            pending_skip += dist;
                        } else {
                            flush_skip(&mut pending_skip, text.size, &mut out_items);
                            kept_bytes.extend_from_slice(slice);
                        }
                    }
                }
            }
        }

        if !any_removed {
            return Step::Keep;
        }
        flush_kept(&mut kept_bytes, &mut out_items);
        flush_skip(&mut pending_skip, text.size, &mut out_items);

        let mut ops = prefix_ops;
        if !out_items.is_empty() {
            ops.push(Operation::ShowAdjusted(out_items.into()));
        }
        if ops.is_empty() {
            Step::Drop
        } else {
            Step::Replace(ops)
        }
    }
}

impl ContentFilter for TrimFilter {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        let depth = context.depth();
        if operation.builds_path() {
            let entry = self.paths.entry(depth).or_insert_with(|| PendingPath {
                ops: Vec::new(),
                path: Path::new(),
                clip: None,
            });
            entry.ops.push(operation.clone());
            match *operation {
                Operation::MoveTo(p) => {
                    entry.path.move_to(p);
                }
                Operation::LineTo(p) => {
                    entry.path.line_to(p);
                }
                Operation::CurveTo(a, b, c) => {
                    entry.path.curve_to(a, b, c);
                }
                Operation::CurveFromCurrent(b, c) => {
                    let a = entry.path.current_point().unwrap_or(b);
                    entry.path.curve_to(a, b, c);
                }
                Operation::CurveToFinal(a, c) => {
                    entry.path.curve_to(a, c, c);
                }
                Operation::ClosePath => {
                    entry.path.close();
                }
                Operation::Rectangle {
                    origin,
                    width,
                    height,
                } => {
                    entry.path.rect(Rect::new(
                        origin.x,
                        origin.y,
                        origin.x + width,
                        origin.y + height,
                    ));
                }
                _ => {}
            }
            return Ok(Step::Drop);
        }
        if let Operation::Clip(rule) = operation {
            let entry = self.paths.entry(depth).or_insert_with(|| PendingPath {
                ops: Vec::new(),
                path: Path::new(),
                clip: None,
            });
            entry.clip = Some(*rule);
            return Ok(Step::Drop);
        }
        if let Operation::PaintPath(painting) = operation {
            let Some(buf) = self.paths.remove(&depth) else {
                return Ok(Step::Keep);
            };
            let mut bounds = buf.path.transformed(context.state().ctm).bounds();
            if painting.strokes() && bounds.is_valid() {
                let half = (context.state().line.width * context.state().ctm.max_expansion()) * 0.5;
                bounds = bounds.inset(-half, -half);
            }
            if *painting != PathPainting::Discard && self.is_outside(bounds) {
                self.removed_paths += 1;
                if let Some(clip) = buf.clip {
                    let mut ops = buf.ops;
                    ops.push(Operation::Clip(clip));
                    ops.push(Operation::PaintPath(PathPainting::Discard));
                    return Ok(Step::Replace(ops));
                }
                return Ok(Step::Drop);
            }
            let mut ops = buf.ops;
            if let Some(clip) = buf.clip {
                ops.push(Operation::Clip(clip));
            }
            ops.push(Operation::PaintPath(*painting));
            return Ok(Step::Replace(ops));
        }

        if operation.shows_text() {
            return Ok(self.filter_text(operation, context));
        }

        match operation {
            Operation::XObject(name) => {
                if let Some(listed) = context.resource(ResourceKind::XObject, name) {
                    let file = context.loader().file();
                    if let Object::Stream(stream) = file.resolve(&listed)
                        && read::name(file, &stream.dict, "Subtype").as_deref() == Some("Image")
                    {
                        let bounds = context
                            .state()
                            .ctm
                            .transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
                        if self.is_outside(bounds) {
                            self.removed_images += 1;
                            return Ok(Step::Drop);
                        }
                    }
                }
            }
            Operation::InlineImage(_) => {
                let bounds = context
                    .state()
                    .ctm
                    .transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
                if self.is_outside(bounds) {
                    self.removed_images += 1;
                    return Ok(Step::Drop);
                }
            }
            _ => {}
        }

        Ok(Step::Keep)
    }

    fn needs_position(&self) -> bool {
        true
    }
}

fn step_text(text: &mut TextState, dist: f32, mode: WritingMode) {
    let step = match mode {
        WritingMode::Horizontal => Matrix::translate(dist * text.horizontal_scale, 0.0),
        WritingMode::Vertical => Matrix::translate(0.0, dist),
    };
    let moved = step.concat(text.matrix);
    if moved.is_finite() {
        text.matrix = moved;
    }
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
    fn trims_page_box_and_drops_outside_paths() {
        // Two rectangles: one at (10,10)-(30,30), one at (150,10)-(180,30) in PDF coords.
        let content = "10 10 20 20 re f 150 10 30 20 re f";
        let file = page_file("/CropBox[0 0 100 100]", content, "");
        let loader = Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        );
        let (trimmed, report) = trim(
            &file,
            &loader,
            &TrimOptions::default(),
            &CancelToken::default(),
        )
        .expect("trims");
        assert_eq!(report.pages_trimmed, 1);
        assert_eq!(report.removed_paths, 1);
        assert_eq!(
            trimmed.page(0).expect("page").media_box(&trimmed),
            Rect::new(0.0, 0.0, 100.0, 100.0)
        );
        let text = page_text(&trimmed, 0);
        assert!(text.contains("10 10 20 20 re"));
        assert!(!text.contains("150 10 30 20 re"));
    }
}
