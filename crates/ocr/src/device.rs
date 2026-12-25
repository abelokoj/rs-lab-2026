//! [`OcrDevice`]: a [`rupdf_display::Device`] that runs selective OCR and emits aligned
//! invisible [`Event::IgnoreText`] layers onto any downstream device.

use std::sync::Arc;
use std::{fmt, mem};

use rupdf_color::ColorSpace;
use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{
    Device, DeviceError, DisplayList, DisplayListBuilder, Event, GlyphDrawing, GlyphProgram,
    ReplayOptions, Text, TextFont, TextSpan,
};
use rupdf_font::{Font, GlyphId, WritingMode};
use rupdf_pdf::writer::{OcrLayerOptions, emit_ocr_events};
use rupdf_render::{RenderOptions, Renderer};

use crate::OcrError;
use crate::engine::{OcrEngine, OcrOptions, OcrResult};
use crate::selective::{PageOcrDecision, analyze_display_list};

/// Minimal glyphless [`GlyphProgram`] used to emit aligned invisible `Event::IgnoreText` spans
/// when the caller does not provide an external [`Font`].
///
/// Every character uses a uniform `0.5 em` horizontal advance (`0.8 em` ascent, `-0.2 em` descent)
/// scaled horizontally to match each recognized word's exact bounding box width.
#[derive(Debug, Default)]
struct OcrGlyphProgram;

impl GlyphProgram for OcrGlyphProgram {
    fn name(&self) -> &str {
        "RuPdfOcrGlyphless"
    }

    fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
        Rect::new(0.0, -0.2, 0.5, 0.8)
    }

    fn glyph(&self, _glyph: GlyphId) -> Option<GlyphDrawing> {
        None
    }
}

/// Emits an [`OcrResult`] as aligned invisible [`Event::IgnoreText`] spans into `device`.
///
/// When `font` is `Some`, uses `rupdf_pdf::writer::emit_ocr_events` to shape each word accurately
/// against the supplied [`Font`]. When `font` is `None`, emits aligned spans using a lightweight
/// built-in glyphless [`GlyphProgram`] so downstream `rupdf-stext` extraction and `TraceDevice`
/// work with zero external font files.
///
/// # Errors
///
/// Returns [`OcrError::WritePdf`] or [`OcrError::Device`] if emitting events fails.
pub fn emit_ocr_result(
    device: &mut dyn Device,
    result: &OcrResult,
    font: Option<&Font>,
) -> Result<(), OcrError> {
    if let Some(font) = font {
        let pdf_page = result.to_pdf_ocr_page();
        let mut layer_opts = OcrLayerOptions::new();
        layer_opts.font = Some(font.clone());
        emit_ocr_events(device, &pdf_page, &layer_opts)?;
        return Ok(());
    }

    let program: Arc<dyn GlyphProgram> = Arc::new(OcrGlyphProgram);
    let mut text = Text::default();

    for block in &result.blocks {
        for line in &block.lines {
            let lang: Option<Arc<str>> = line
                .language
                .as_deref()
                .or(result.language.as_deref())
                .map(Arc::from);
            for (word_idx, word) in line.words.iter().enumerate() {
                if word.text.is_empty() || word.bounds.is_empty() {
                    continue;
                }
                let word_text = if word_idx + 1 < line.words.len() {
                    format!("{} ", word.text)
                } else {
                    word.text.clone()
                };
                let b = word.bounds;
                let font_size = b.height().max(1.0);
                let baseline_y = word.baseline.unwrap_or(line.baseline);
                let char_count = word_text.chars().count().max(1) as f32;
                let natural_width = char_count * 0.5 * font_size;
                let scale_x = (b.width() / natural_width.max(0.01)).clamp(0.05, 20.0);

                let matrix = match line.writing_mode {
                    WritingMode::Horizontal => {
                        Matrix::new(font_size * scale_x, 0.0, 0.0, -font_size, 0.0, 0.0)
                    }
                    WritingMode::Vertical => {
                        let col_size = b.width().max(1.0);
                        Matrix::new(col_size, 0.0, 0.0, -col_size, 0.0, 0.0)
                    }
                };
                let mut span = TextSpan::new(
                    TextFont::Program(Arc::clone(&program)),
                    matrix,
                    line.writing_mode,
                );
                span.language = lang.clone();

                let mut x = b.x0;
                let mut y = baseline_y;
                let mut utf8_buf = [0_u8; 4];
                let step_x = 0.5 * font_size * scale_x;
                let step_y = b.height() / char_count;

                for ch in word_text.chars() {
                    let s = ch.encode_utf8(&mut utf8_buf);
                    let code = u32::from(ch);
                    span.push(Some(GlyphId(code)), Point::new(x, y), 0.5, code, s);
                    match line.writing_mode {
                        WritingMode::Horizontal => x += step_x,
                        WritingMode::Vertical => y += step_y,
                    }
                }
                if !span.glyphs.is_empty() {
                    text.spans.push(span);
                }
            }
        }
    }

    if !text.is_empty() {
        device.event(&Event::IgnoreText {
            text: Arc::new(text),
            transform: Matrix::IDENTITY,
        })?;
    }
    Ok(())
}

/// A [`Device`] wrapper that records one page, replays original events untouched into `inner`,
/// runs selective OCR on textless pages or image regions, and appends aligned [`Event::IgnoreText`]
/// spans.
pub struct OcrDevice<D: Device> {
    inner: D,
    bounds: Rect,
    recorder: DisplayListBuilder,
    engine: Arc<dyn OcrEngine>,
    options: OcrOptions,
    layer_font: Option<Font>,
    last_result: Option<OcrResult>,
    last_decision: Option<PageOcrDecision>,
}

impl<D: Device + fmt::Debug> fmt::Debug for OcrDevice<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrDevice")
            .field("inner", &self.inner)
            .field("bounds", &self.bounds)
            .field("engine", &self.engine.name())
            .field("last_decision", &self.last_decision)
            .finish_non_exhaustive()
    }
}

impl<D: Device> OcrDevice<D> {
    /// Creates a new `OcrDevice` wrapping `inner` for a page with `bounds`.
    #[must_use]
    pub fn new(inner: D, bounds: Rect, engine: Arc<dyn OcrEngine>, options: OcrOptions) -> Self {
        Self {
            inner,
            bounds,
            recorder: DisplayList::builder(bounds),
            engine,
            options,
            layer_font: None,
            last_result: None,
            last_decision: None,
        }
    }

    /// Supplies an optional [`Font`] used when emitting aligned invisible `Event::IgnoreText`
    /// spans.
    #[must_use]
    pub fn with_layer_font(mut self, font: Option<Font>) -> Self {
        self.layer_font = font;
        self
    }

    /// Returns the OCR result produced during [`Device::finish`], or `None` if skipped or not
    /// yet finished.
    #[must_use]
    pub const fn last_result(&self) -> Option<&OcrResult> {
        self.last_result.as_ref()
    }

    /// Returns the selective OCR decision recorded during [`Device::finish`].
    #[must_use]
    pub const fn last_decision(&self) -> Option<&PageOcrDecision> {
        self.last_decision.as_ref()
    }

    /// Consumes this device and returns the wrapped downstream device.
    #[must_use]
    pub fn into_inner(self) -> D {
        self.inner
    }
}

impl<D: Device> Device for OcrDevice<D> {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.recorder.push(event.clone());
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        let builder = mem::replace(&mut self.recorder, DisplayList::builder(self.bounds));
        let list = builder.finish();

        // 1. Always preserve the original visual events unchanged.
        let replay = ReplayOptions {
            cancel: self.options.cancel.clone(),
            ..ReplayOptions::default()
        };
        list.replay(&mut self.inner, &replay)?;

        // 2. Decide whether the page or specific regions need OCR.
        let analysis = analyze_display_list(&list, &self.options.selective, &self.options.cancel)
            .map_err(DeviceError::from)?;
        self.last_decision = Some(analysis.decision.clone());

        // 3. Render and recognize only what is needed, then emit aligned invisible text.
        let result = run_ocr_for_decision(
            &list,
            &analysis.decision,
            self.engine.as_ref(),
            &self.options,
        )
        .map_err(DeviceError::from)?;

        if let Some(ref res) = result {
            emit_ocr_result(&mut self.inner, res, self.layer_font.as_ref())
                .map_err(DeviceError::from)?;
        }
        self.last_result = result;

        self.inner.finish()
    }
}

/// Renders and recognizes a [`DisplayList`] according to a [`PageOcrDecision`].
pub(crate) fn run_ocr_for_decision(
    list: &DisplayList,
    decision: &PageOcrDecision,
    engine: &dyn OcrEngine,
    options: &OcrOptions,
) -> Result<Option<OcrResult>, OcrError> {
    match decision {
        PageOcrDecision::Skip => Ok(None),
        PageOcrDecision::WholePage => {
            let mut ropts = RenderOptions::for_resolution(options.dpi);
            ropts.space = ColorSpace::device_gray();
            ropts.limits = options.limits;
            ropts.cancel = options.cancel.clone();
            ropts.diagnostics = options.diagnostics.clone();
            let pixmap = Renderer::new(ropts).render(list)?;
            let res = engine.recognize_pixmap(&pixmap, options)?;
            Ok(Some(res))
        }
        PageOcrDecision::Regions(regions) => {
            let scale = options.dpi / 72.0;
            let mut combined = OcrResult::empty(
                list.bounds(),
                (options.dpi, options.dpi),
                Some(options.language.primary().bcp47().to_owned()),
            );
            for &region in regions {
                options.cancel.check()?;
                let pixel_area = Rect::new(
                    region.x0 * scale,
                    region.y0 * scale,
                    region.x1 * scale,
                    region.y1 * scale,
                )
                .round_out();
                if pixel_area.is_empty() {
                    continue;
                }
                let mut ropts = RenderOptions::for_resolution(options.dpi);
                ropts.space = ColorSpace::device_gray();
                ropts.area = Some(pixel_area);
                ropts.limits = options.limits;
                ropts.cancel = options.cancel.clone();
                ropts.diagnostics = options.diagnostics.clone();
                let pixmap = Renderer::new(ropts).render(list)?;
                let part = engine.recognize_pixmap(&pixmap, options)?;
                combined.merge_from(part);
            }
            Ok(Some(combined))
        }
    }
}
