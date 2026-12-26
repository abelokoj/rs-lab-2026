//! Pluggable [`OcrEngine`] trait, [`NeuralOcrEngine`], and built-in [`TemplateOcrEngine`].

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use rupdf_codec::image::ImageData;
use rupdf_color::ColorSpace;
use rupdf_core::options::Options;
use rupdf_core::{CancelToken, Diagnostics, IntRect, Limits, Matrix, Point, Rect};
use rupdf_display::{DisplayList, Event, Paint, Text, TextFont, TextSpan};
use rupdf_font::{Font, WritingMode};
use rupdf_pdf::writer::{OcrLine as PdfOcrLine, OcrPage as PdfOcrPage, OcrWord as PdfOcrWord};
use rupdf_render::{AntiAliasing, Pixmap, RenderOptions, Renderer, Splitting};

use crate::OcrError;
use crate::lang::{LanguageCode, LanguageSpec, Script, WritingDirection, detect_script};
use crate::layout::{
    Connectivity, Orientation, detect_orientation, find_connected_components,
    segment_page_with_direction, sort_line_boxes_reading_order,
};
use crate::model::{LoadedModelBundle, ModelPartManifest, ModelStore, SafetensorsFile};
use crate::nn::{
    CtcDecodeMode, Tensor, bilinear_resize, ctc_beam_search_decode, ctc_greedy_decode,
    run_manifest_graph,
};
use crate::preprocess::{
    BinarizeMethod, BinaryImage, GrayBuffer, binarize, estimate_skew, otsu_threshold,
};
use crate::selective::{InvisibleTextPolicy, OcrScope, SelectiveOptions};

/// Side length of normalized character template bitmaps in [`TemplateOcrEngine`].
const TEMPLATE_SIDE: usize = 24;
/// Number of zone grid rows/columns (`4x4 = 16` zones).
const ZONE_GRID: usize = 4;
/// Number of bins in horizontal and vertical projection histograms.
const PROJ_BINS: usize = 8;

/// Whether automatic skew estimation and correction runs before recognition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DeskewMode {
    /// Detect and straighten small page skew angles up to 15 degrees.
    #[default]
    Auto,
    /// Leave the image geometry unchanged.
    Off,
}

/// Whether 90/180/270 degree page rotation detection runs before recognition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OrientationMode {
    /// Automatically detect 0/90/180/270 degree page orientation and map coordinates back.
    #[default]
    Auto,
    /// Assume the image is already upright (`0` degrees).
    Keep,
}

/// Selection policy for which OCR engine backend to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OcrEngineKind {
    /// Automatically select an installed real neural model (`ocrs` `.rten` files or `Safetensors`
    /// manifest bundle). Never silently falls back to [`TemplateOcrEngine`].
    #[default]
    Auto,
    /// Pure-Rust `ocrs` + `rten` engine loading `.rten` detection and recognition models.
    Ocrs,
    /// Pure-Rust `Safetensors` manifest neural engine ([`NeuralOcrEngine`]).
    Neural,
    /// Built-in font/bitmap template matcher ([`TemplateOcrEngine`]) for synthetic offline tests.
    Template,
}

impl OcrEngineKind {
    /// Returns the canonical option token for this engine kind.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ocrs => "ocrs",
            Self::Neural => "neural",
            Self::Template => "template",
        }
    }

    /// Parses an engine kind token (`"auto"`, `"ocrs"`, `"neural"`, or `"template"`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidOptions`] for unrecognized engine names.
    pub fn parse(value: &str) -> Result<Self, OcrError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ocrs" | "rten" => Ok(Self::Ocrs),
            "neural" | "safetensors" => Ok(Self::Neural),
            "template" | "builtin" => Ok(Self::Template),
            other => Err(OcrError::InvalidOptions(format!(
                "unknown OCR engine {other:?}; expected auto, ocrs, neural, or template"
            ))),
        }
    }
}

impl fmt::Display for OcrEngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for OcrEngineKind {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Configuration for running OCR on a pixmap, page, or document.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OcrOptions {
    /// Requested OCR engine backend (`auto` by default; never silently falls back to template).
    pub engine: OcrEngineKind,
    /// Target language(s) in priority order (default `"eng"`).
    pub language: LanguageSpec,
    /// Rasterization resolution in DPI when rendering vector pages for OCR (default `300.0`).
    pub dpi: f32,
    /// Thresholding algorithm for classical layout analysis and template recognition.
    pub binarize: BinarizeMethod,
    /// Whether skew detection and deskewing are enabled.
    pub deskew: DeskewMode,
    /// Whether 0°/90°/180°/270° orientation correction is enabled.
    pub orientation: OrientationMode,
    /// `CTC` decoding strategy used by [`NeuralOcrEngine`].
    pub ctc_decode: CtcDecodeMode,
    /// Minimum confidence in `[0.0, 1.0]` below which recognized words are dropped.
    pub min_confidence: f32,
    /// Selective OCR policy for pages and hybrid image regions.
    pub selective: SelectiveOptions,
    /// Memory and size limits.
    pub limits: Limits,
    /// Cooperative cancellation token.
    pub cancel: CancelToken,
    /// Non-fatal warnings collector.
    pub diagnostics: Diagnostics,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            engine: OcrEngineKind::Auto,
            language: LanguageSpec::default(),
            dpi: 300.0,
            binarize: BinarizeMethod::Auto,
            deskew: DeskewMode::Auto,
            orientation: OrientationMode::Auto,
            ctc_decode: CtcDecodeMode::Greedy,
            min_confidence: 0.0,
            selective: SelectiveOptions::default(),
            limits: Limits::default(),
            cancel: CancelToken::new(),
            diagnostics: Diagnostics::new(),
        }
    }
}

impl OcrOptions {
    /// Creates default OCR options for `language` (such as `"eng"` or `"eng+deu"`).
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidLanguage`] if `language` cannot be parsed.
    pub fn for_language(language: &str) -> Result<Self, OcrError> {
        Ok(Self {
            language: LanguageSpec::parse(language)?,
            ..Self::default()
        })
    }

    /// Parses a `MuPDF`-compatible OCR option string (comma-separated, query string, or JSON).
    ///
    /// Supported keys: `engine` (or `ocr-engine`: `auto`, `ocrs`, `neural`, `template`),
    /// `language` (or `ocr-language`), `dpi` (or `resolution`), `deskew`, `orientation`,
    /// `binarize` (`auto`, `otsu`, `sauvola`, `niblack`), `ctc-beam`, `min-confidence`,
    /// `scope` (`all`, `textless-pages`, `textless-regions`), `ignore-invisible`, and
    /// `min-existing-chars`.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidOptions`] or [`OcrError::InvalidLanguage`] on invalid values.
    pub fn parse(text: &str) -> Result<(Self, Vec<String>), OcrError> {
        let mut opts = Options::parse(text)?;
        let mut out = Self::default();

        if let Some(engine) = opts
            .take_string("engine")
            .or_else(|| opts.take_string("ocr-engine"))
        {
            out.engine = OcrEngineKind::parse(&engine)?;
        }
        if let Some(lang) = opts
            .take_string("language")
            .or_else(|| opts.take_string("ocr-language"))
        {
            out.language = LanguageSpec::parse(&lang)?;
        }
        if let Some(dpi) = opts.take_number("dpi")?.or(opts.take_number("resolution")?) {
            if !(18.0..=2400.0).contains(&dpi) {
                return Err(OcrError::InvalidOptions(format!(
                    "dpi {dpi} must be between 18 and 2400"
                )));
            }
            out.dpi = dpi as f32;
        }
        if let Some(deskew) = opts.take_bool("deskew")? {
            out.deskew = if deskew {
                DeskewMode::Auto
            } else {
                DeskewMode::Off
            };
        }
        if let Some(orient) = opts.take_bool("orientation")? {
            out.orientation = if orient {
                OrientationMode::Auto
            } else {
                OrientationMode::Keep
            };
        }
        if let Some(bin) = opts.take_string("binarize") {
            out.binarize = match bin.trim().to_ascii_lowercase().as_str() {
                "auto" => BinarizeMethod::Auto,
                "otsu" => BinarizeMethod::Otsu,
                "sauvola" => BinarizeMethod::Sauvola {
                    window_size: 25,
                    k: 0.28,
                    r: 128.0,
                },
                "niblack" => BinarizeMethod::Niblack {
                    window_size: 25,
                    k: -0.2,
                },
                other => {
                    return Err(OcrError::InvalidOptions(format!(
                        "unknown binarize mode {other:?}"
                    )));
                }
            };
        }
        if let Some(beam) = opts.take_number("ctc-beam")? {
            let width = beam.round() as isize;
            if !(1..=64).contains(&width) {
                return Err(OcrError::InvalidOptions(format!(
                    "ctc-beam {beam} must be in 1..=64"
                )));
            }
            out.ctc_decode = if width == 1 {
                CtcDecodeMode::Greedy
            } else {
                CtcDecodeMode::BeamSearch {
                    beam_width: width as usize,
                }
            };
        }
        if let Some(conf) = opts.take_number("min-confidence")? {
            if !(0.0..=1.0).contains(&conf) {
                return Err(OcrError::InvalidOptions(format!(
                    "min-confidence {conf} must be in 0.0..=1.0"
                )));
            }
            out.min_confidence = conf as f32;
        }
        if let Some(scope) = opts.take_string("scope") {
            out.selective.scope = OcrScope::parse(&scope)?;
        }
        if let Some(ignore_inv) = opts.take_bool("ignore-invisible")? {
            out.selective.invisible_text = if ignore_inv {
                InvisibleTextPolicy::IgnoreInvisible
            } else {
                InvisibleTextPolicy::CountAsExisting
            };
        }
        if let Some(min_chars) = opts.take_number("min-existing-chars")? {
            if min_chars < 0.0 {
                return Err(OcrError::InvalidOptions(
                    "min-existing-chars must be non-negative".into(),
                ));
            }
            out.selective.min_existing_chars = min_chars.round() as usize;
        }

        let warnings = opts.finish();
        Ok((out, warnings))
    }
}

/// One recognized character in page-space points (origin top-left, y down).
#[derive(Debug, Clone, PartialEq)]
pub struct OcrChar {
    /// Recognized Unicode character.
    pub ch: char,
    /// Tight character bounding box in page-space points.
    pub bounds: Rect,
    /// Confidence score in `[0.0, 1.0]`.
    pub confidence: f32,
}

/// One recognized word in page-space points (origin top-left, y down).
#[derive(Debug, Clone, PartialEq)]
pub struct OcrWord {
    /// Recognized UTF-8 word text.
    pub text: String,
    /// Tight word bounding box in page-space points.
    pub bounds: Rect,
    /// Optional baseline y coordinate in page-space points.
    pub baseline: Option<f32>,
    /// Mean confidence score in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Per-character boxes and confidences.
    pub chars: Vec<OcrChar>,
}

/// One recognized text line in page-space points.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    /// Words in reading order.
    pub words: Vec<OcrWord>,
    /// Line bounding box in page-space points.
    pub bounds: Rect,
    /// Estimated baseline y coordinate in page-space points.
    pub baseline: f32,
    /// Mean confidence score in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Optional BCP 47 language tag.
    pub language: Option<String>,
    /// Dominant script detected for this line.
    pub script: Script,
    /// Writing mode (`Horizontal` or `Vertical`).
    pub writing_mode: WritingMode,
}

impl OcrLine {
    /// Joins all words in this line separated by single spaces.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (i, w) in self.words.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&w.text);
        }
        out
    }
}

/// One recognized block (paragraph or column) in page-space points.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrBlock {
    /// Lines in top-to-bottom reading order.
    pub lines: Vec<OcrLine>,
    /// Block bounding box in page-space points.
    pub bounds: Rect,
    /// Dominant script detected for this block.
    pub script: Script,
}

/// Structured OCR output for one page or image region.
///
/// All coordinates (`page_bounds`, `blocks`, `lines`, `words`, `chars`) are expressed in
/// **page-space points** (`72 pt = 1 inch`, top-left origin, y pointing down) computed from the
/// input [`Pixmap`]'s resolution and pixel origin.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrResult {
    /// Recognized text blocks in reading order.
    pub blocks: Vec<OcrBlock>,
    /// Recognized region/page bounds in page-space points.
    pub page_bounds: Rect,
    /// Input raster resolution `(dpi_x, dpi_y)`.
    pub dpi: (f32, f32),
    /// Detected page orientation relative to upright.
    pub orientation: Orientation,
    /// Detected clockwise skew angle in degrees.
    pub skew_degrees: f32,
    /// Dominant script detected across the page.
    pub detected_script: Script,
    /// Primary BCP 47 language tag.
    pub language: Option<String>,
    /// Non-fatal warnings recorded during recognition.
    pub warnings: Vec<String>,
}

impl OcrResult {
    /// Creates an empty [`OcrResult`] for `page_bounds`.
    #[must_use]
    pub fn empty(page_bounds: Rect, dpi: (f32, f32), language: Option<String>) -> Self {
        Self {
            blocks: Vec::new(),
            page_bounds,
            dpi,
            orientation: Orientation::Deg0,
            skew_degrees: 0.0,
            detected_script: Script::Unknown,
            language,
            warnings: Vec::new(),
        }
    }

    /// Concatenates all recognized lines into plain UTF-8 text.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for (bi, block) in self.blocks.iter().enumerate() {
            if bi > 0 && !out.is_empty() {
                out.push('\n');
            }
            for (li, line) in block.lines.iter().enumerate() {
                if li > 0 {
                    out.push('\n');
                }
                out.push_str(&line.text());
            }
        }
        out
    }

    /// Returns the mean word confidence across the entire result, or `0.0` if empty.
    #[must_use]
    pub fn mean_confidence(&self) -> f32 {
        let mut sum = 0.0_f32;
        let mut count = 0_usize;
        for block in &self.blocks {
            for line in &block.lines {
                for word in &line.words {
                    sum += word.confidence;
                    count += 1;
                }
            }
        }
        if count == 0 { 0.0 } else { sum / count as f32 }
    }

    /// Converts this result directly into a [`rupdf_pdf::writer::OcrPage`] for `ocr.pdf` emission.
    #[must_use]
    pub fn to_pdf_ocr_page(&self) -> PdfOcrPage {
        let mut lines = Vec::new();
        for block in &self.blocks {
            for line in &block.lines {
                let words = line
                    .words
                    .iter()
                    .map(|w| PdfOcrWord {
                        text: w.text.clone(),
                        bounds: w.bounds,
                        baseline: w.baseline.or(Some(line.baseline)),
                        confidence: Some(w.confidence),
                    })
                    .collect();
                lines.push(PdfOcrLine {
                    words,
                    bounds: line.bounds,
                    language: line.language.clone().or_else(|| self.language.clone()),
                    writing_mode: line.writing_mode,
                });
            }
        }
        PdfOcrPage {
            lines,
            bounds: self.page_bounds,
            language: self.language.clone(),
        }
    }

    /// Merges another region's [`OcrResult`] into `self`, preserving reading order.
    pub fn merge_from(&mut self, mut other: Self) {
        self.blocks.append(&mut other.blocks);
        self.warnings.append(&mut other.warnings);
        self.blocks.sort_by(|a, b| {
            a.bounds
                .y0
                .total_cmp(&b.bounds.y0)
                .then(a.bounds.x0.total_cmp(&b.bounds.x0))
        });
        if self.detected_script == Script::Unknown {
            self.detected_script = other.detected_script;
        }
    }
}

/// Pluggable, thread-safe OCR recognition engine.
pub trait OcrEngine: Send + Sync {
    /// Returns a human-readable engine identifier.
    fn name(&self) -> &str;

    /// Recognizes text from a rendered [`Pixmap`].
    ///
    /// # Errors
    ///
    /// Returns [`OcrError`] on model unavailability, cancellation, limit exceeded, or invalid input.
    fn recognize_pixmap(
        &self,
        pixmap: &Pixmap,
        options: &OcrOptions,
    ) -> Result<OcrResult, OcrError>;

    /// Recognizes text from a decoded [`ImageData`] by converting it to a grayscale [`Pixmap`].
    ///
    /// # Errors
    ///
    /// Returns [`OcrError`] if conversion or recognition fails.
    fn recognize_image_data(
        &self,
        image: &ImageData,
        options: &OcrOptions,
    ) -> Result<OcrResult, OcrError> {
        let gray = GrayBuffer::from_image_data(image, &options.limits)?;
        let pixmap = gray.to_pixmap()?;
        self.recognize_pixmap(&pixmap, options)
    }
}

type CachedBundles = Vec<(LanguageCode, Arc<LoadedModelBundle>)>;

/// Pure-Rust neural OCR engine running `DBNet`-style detection and `CRNN`/`SVTR`/`ViT-CTC`
/// recognition models loaded from a local [`ModelStore`].
#[derive(Debug)]
pub struct NeuralOcrEngine {
    store: ModelStore,
    cache: Mutex<BTreeMap<String, CachedBundles>>,
}

impl NeuralOcrEngine {
    /// Creates a neural engine backed by `store`.
    #[must_use]
    pub fn new(store: ModelStore) -> Self {
        Self {
            store,
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Creates a neural engine searching the default local model directories.
    #[must_use]
    pub fn with_default_store() -> Self {
        Self::new(ModelStore::with_default_paths())
    }

    /// Returns a reference to the underlying local [`ModelStore`].
    #[must_use]
    pub const fn store(&self) -> &ModelStore {
        &self.store
    }

    fn load_bundles_cached(
        &self,
        language: &LanguageSpec,
        limits: &Limits,
    ) -> Result<CachedBundles, OcrError> {
        let key = language.canonical_string();
        if let Some(found) = self
            .cache
            .lock()
            .expect("neural OCR model cache lock poisoned")
            .get(&key)
            .cloned()
        {
            return Ok(found);
        }
        let raw = self.store.load_bundles(language, limits)?;
        let mut deduped: CachedBundles = Vec::with_capacity(raw.len());
        for (code, bundle) in raw {
            if let Some((_, existing)) = deduped.iter().find(|(_, b)| {
                b.manifest.name == bundle.manifest.name
                    && b.manifest.recognizer.weights_file == bundle.manifest.recognizer.weights_file
                    && b.manifest.recognizer.sha256 == bundle.manifest.recognizer.sha256
                    && b.manifest.recognizer.alphabet == bundle.manifest.recognizer.alphabet
            }) {
                // Identical shared recognizer weights; avoid running the same graph twice.
                let _ = existing;
                continue;
            }
            deduped.push((code, Arc::new(bundle)));
        }
        self.cache
            .lock()
            .expect("neural OCR model cache lock poisoned")
            .insert(key, deduped.clone());
        Ok(deduped)
    }
}

impl OcrEngine for NeuralOcrEngine {
    fn name(&self) -> &str {
        "rupdf-neural-ocr"
    }

    fn recognize_pixmap(
        &self,
        pixmap: &Pixmap,
        options: &OcrOptions,
    ) -> Result<OcrResult, OcrError> {
        options.cancel.check()?;
        let bundles = self.load_bundles_cached(&options.language, &options.limits)?;
        let primary_bundle = &bundles
            .first()
            .expect("load_bundles returns at least one bundle")
            .1;
        let primary_direction = options.language.primary().direction();
        let writing_mode = primary_direction.writing_mode();

        let raw_gray = GrayBuffer::from_pixmap(pixmap, &options.limits)?;
        let (orig_w, orig_h) = (raw_gray.width() as f32, raw_gray.height() as f32);
        let dpi = raw_gray.dpi();
        let origin = raw_gray.origin();

        let (deskewed, skew_degrees) = match options.deskew {
            DeskewMode::Auto => {
                let deg = estimate_skew(&raw_gray);
                (raw_gray.deskew_by_degrees(deg), deg)
            }
            DeskewMode::Off => (raw_gray, 0.0),
        };

        let mut bin = binarize(&deskewed, options.binarize);
        bin.normalize_polarity();

        let orientation = match options.orientation {
            OrientationMode::Auto if writing_mode != WritingMode::Vertical => {
                detect_orientation(&bin).0
            }
            OrientationMode::Auto | OrientationMode::Keep => Orientation::Deg0,
        };
        let upright_gray = orientation.straighten_gray(&deskewed);
        let upright_bin = orientation.straighten_binary(&bin);

        let detector_pair =
            bundles
                .iter()
                .find_map(|(_, b)| match (&b.manifest.detector, &b.detector_weights) {
                    (Some(spec), Some(weights)) => Some((spec, weights)),
                    _ => None,
                });
        let line_boxes: Vec<IntRect> = match detector_pair {
            Some((det_spec, det_weights)) => detect_lines_neural(
                &upright_gray,
                det_spec,
                det_weights,
                primary_direction,
                &options.limits,
                &options.cancel,
            )?,
            None => {
                let _ = primary_bundle;
                let layout =
                    segment_page_with_direction(&upright_bin, primary_direction, &options.cancel)?;
                layout
                    .blocks
                    .into_iter()
                    .flat_map(|b| b.lines.into_iter().map(|l| l.bounds))
                    .collect()
            }
        };

        let default_bcp47 = options.language.primary().bcp47().to_owned();
        let mut ocr_lines = Vec::new();
        let mut full_text = String::new();

        let map_upright_to_points = |upright_rect: Rect| -> Rect {
            let deskewed_px = orientation.map_rect_to_original(upright_rect, orig_w, orig_h);
            let orig_px = map_deskewed_rect_to_original(deskewed_px, skew_degrees, orig_w, orig_h);
            pixel_rect_to_points(orig_px, origin, dpi)
        };

        for line_box in line_boxes {
            options.cancel.check()?;
            let raw_crop = match upright_gray.crop(line_box) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let transpose_vertical =
                writing_mode == WritingMode::Vertical && raw_crop.height() > raw_crop.width();
            let crop = if transpose_vertical {
                raw_crop.rotate_270_cw()
            } else {
                raw_crop
            };
            let upright_rect = Rect::from(line_box);
            let proj_rect = if transpose_vertical {
                Rect::new(
                    upright_rect.y0,
                    upright_rect.x0,
                    upright_rect.y1,
                    upright_rect.x1,
                )
            } else {
                upright_rect
            };

            let mut best_candidate: Option<(LanguageCode, crate::nn::CtcDecodedLine)> = None;
            for (lang_code, bundle) in &bundles {
                let rec_spec = &bundle.manifest.recognizer;
                let rec_weights = &bundle.recognizer_weights;
                let input_tensor = prepare_part_tensor(&crop, rec_spec, &options.limits)?;
                let logits = run_manifest_graph(
                    input_tensor,
                    rec_spec,
                    rec_weights,
                    &options.limits,
                    &options.cancel,
                )?;
                let decoded = match options.ctc_decode {
                    CtcDecodeMode::Greedy => ctc_greedy_decode(
                        &logits,
                        &rec_spec.alphabet,
                        rec_spec.blank_index,
                        proj_rect,
                    )?,
                    CtcDecodeMode::BeamSearch { beam_width } => ctc_beam_search_decode(
                        &logits,
                        &rec_spec.alphabet,
                        rec_spec.blank_index,
                        beam_width,
                        proj_rect,
                    )?,
                };
                let replace = match &best_candidate {
                    None => true,
                    Some((_, prev)) => {
                        (prev.text.is_empty() && !decoded.text.is_empty())
                            || (!decoded.text.is_empty() && decoded.confidence > prev.confidence)
                    }
                };
                if replace {
                    best_candidate = Some((lang_code.clone(), decoded));
                }
            }

            let Some((winning_lang, decoded)) = best_candidate else {
                continue;
            };
            let unproject = |r: Rect| -> Rect {
                if transpose_vertical {
                    Rect::new(r.y0, r.x0, r.y1, r.x1)
                } else {
                    r
                }
            };

            let mut words = Vec::new();
            for dw in decoded.words {
                if dw.confidence < options.min_confidence || dw.text.is_empty() {
                    continue;
                }
                let chars: Vec<OcrChar> = dw
                    .chars
                    .into_iter()
                    .filter_map(|dc| {
                        let ch = dc.text.chars().next()?;
                        let ch_pt = map_upright_to_points(unproject(dc.bounds));
                        Some(OcrChar {
                            ch,
                            bounds: ch_pt,
                            confidence: dc.confidence,
                        })
                    })
                    .collect();
                let word_pt = if chars.is_empty() {
                    map_upright_to_points(unproject(dw.bounds))
                } else {
                    chars
                        .iter()
                        .fold(Rect::INVALID, |acc, c| acc.enclose(c.bounds))
                };
                words.push(OcrWord {
                    text: dw.text,
                    bounds: word_pt,
                    baseline: Some(word_pt.y0 + word_pt.height() * 0.82),
                    confidence: dw.confidence,
                    chars,
                });
            }
            if !words.is_empty() {
                let line_text_probe: String = words.iter().map(|w| w.text.as_str()).collect();
                let line_script = detect_script(&line_text_probe);
                if writing_mode == WritingMode::Horizontal
                    && (primary_direction == WritingDirection::RightToLeft
                        || winning_lang.direction() == WritingDirection::RightToLeft
                        || line_script.direction() == WritingDirection::RightToLeft)
                {
                    words.sort_by(|a, b| b.bounds.x1.total_cmp(&a.bounds.x1));
                }
                for w in &words {
                    if !full_text.is_empty() {
                        full_text.push(' ');
                    }
                    full_text.push_str(&w.text);
                }
                let line_bounds = words
                    .iter()
                    .fold(Rect::INVALID, |acc, w| acc.enclose(w.bounds));
                let baseline = line_bounds.y0 + line_bounds.height() * 0.82;
                ocr_lines.push(OcrLine {
                    words,
                    bounds: line_bounds,
                    baseline,
                    confidence: decoded.confidence,
                    language: Some(winning_lang.bcp47().to_owned()),
                    script: line_script,
                    writing_mode,
                });
            }
        }

        let detected_script = detect_script(&full_text);
        let page_bounds = pixel_rect_to_points(Rect::new(0.0, 0.0, orig_w, orig_h), origin, dpi);
        let blocks = if ocr_lines.is_empty() {
            Vec::new()
        } else {
            let bounds = ocr_lines
                .iter()
                .fold(Rect::INVALID, |acc, l| acc.enclose(l.bounds));
            vec![OcrBlock {
                lines: ocr_lines,
                bounds,
                script: detected_script,
            }]
        };

        Ok(OcrResult {
            blocks,
            page_bounds,
            dpi,
            orientation,
            skew_degrees,
            detected_script,
            language: Some(default_bcp47),
            warnings: Vec::new(),
        })
    }
}

fn detect_lines_neural(
    gray: &GrayBuffer,
    det_spec: &ModelPartManifest,
    det_weights: &SafetensorsFile,
    direction: WritingDirection,
    limits: &Limits,
    cancel: &CancelToken,
) -> Result<Vec<IntRect>, OcrError> {
    let input = prepare_part_tensor(gray, det_spec, limits)?;
    let out = run_manifest_graph(input, det_spec, det_weights, limits, cancel)?;
    let [_, _, out_h, out_w] = match *out.shape() {
        [n, c, h, w] if n >= 1 && c >= 1 => [n, c, h, w],
        _ => {
            return Err(OcrError::TensorShape(format!(
                "DBNet detector output must be 4D [N, C, H, W], got {:?}",
                out.shape()
            )));
        }
    };
    let slice = out.as_slice();
    let plane = &slice[..out_h * out_w];
    let mask: Vec<u8> = plane
        .iter()
        .map(|&p| u8::from(p >= det_spec.det_threshold))
        .collect();
    let prob_bin = BinaryImage::from_mask(out_w as u32, out_h as u32, mask)?;
    let comps = find_connected_components(&prob_bin, Connectivity::Eight, cancel)?;

    let sx = gray.width() as f32 / out_w.max(1) as f32;
    let sy = gray.height() as f32 / out_h.max(1) as f32;
    let expand = (det_spec.det_unclip_ratio - 1.0).max(0.0) * 0.25;
    let full = IntRect::new(0, 0, gray.width() as i32, gray.height() as i32);

    let mut boxes: Vec<IntRect> = comps
        .into_iter()
        .filter(|c| c.area >= 4)
        .filter_map(|c| {
            let x0 = c.bounds.x0 as f32 * sx;
            let y0 = c.bounds.y0 as f32 * sy;
            let x1 = c.bounds.x1 as f32 * sx;
            let y1 = c.bounds.y1 as f32 * sy;
            let min_dim = (x1 - x0).min(y1 - y0);
            let pad_y = min_dim * expand;
            let pad_x = min_dim * expand;
            let expanded = Rect::new(x0 - pad_x, y0 - pad_y, x1 + pad_x, y1 + pad_y).round_out();
            let clipped = full.intersect(expanded);
            (!clipped.is_empty()).then_some(clipped)
        })
        .collect();
    sort_line_boxes_reading_order(&mut boxes, direction);
    Ok(boxes)
}

fn prepare_part_tensor(
    gray: &GrayBuffer,
    part: &ModelPartManifest,
    limits: &Limits,
) -> Result<Tensor, OcrError> {
    let target_h = part.input_height.max(1) as usize;
    let target_w = match part.input_width {
        Some(w) => w.max(1) as usize,
        None => {
            let ratio = gray.width() as f32 / gray.height().max(1) as f32;
            ((target_h as f32 * ratio).round() as usize).clamp(4, 4096)
        }
    };
    let channels = part.input_channels;
    let max_elems = (limits.max_bitmap / size_of::<f32>()).max(1024 * 1024);

    // Build normalized [1, 1, H, W] from grayscale, then resize to target size and expand channels.
    let src_data: Vec<f32> = gray
        .pixels()
        .iter()
        .map(|&p| f32::from(p) / 255.0)
        .collect();
    let src = Tensor::from_vec(
        vec![1, 1, gray.height() as usize, gray.width() as usize],
        src_data,
    )?;
    let resized = bilinear_resize(&src, target_h, target_w, max_elems)?;
    let hw = target_h * target_w;
    let mut out = Vec::with_capacity(channels * hw);
    for ch in 0..channels {
        let mean = part.mean[ch.min(2)];
        let std = part.std[ch.min(2)].max(1e-6);
        for &v in resized.as_slice() {
            out.push((v - mean) / std);
        }
    }
    Tensor::from_vec(vec![1, channels, target_h, target_w], out)
}

/// Extracted geometric and appearance descriptors for one normalized character glyph.
#[derive(Debug, Clone)]
struct GlyphFeatures {
    /// Zero-mean unit-norm flattened `24 x 24` bitmap for fast NCC matching.
    bitmap_norm: Vec<f32>,
    /// `4 x 4` spatial ink density zoning vector (`16` floats).
    zones: [f32; ZONE_GRID * ZONE_GRID],
    /// Horizontal (`8`) + vertical (`8`) projection densities (`16` floats).
    projections: [f32; PROJ_BINS * 2],
    /// Log-signed Hu invariant moments (`7` floats).
    hu_moments: [f32; 7],
    /// Aspect ratio `width / height` of the tight ink box.
    aspect_ratio: f32,
    /// Relative top position within the line box `[0.0, 1.0]`.
    rel_top: f32,
    /// Relative bottom position within the line box `[0.0, 1.0]`.
    rel_bottom: f32,
    /// Relative height compared to full line height.
    rel_height: f32,
}

#[derive(Debug, Clone)]
struct GlyphTemplate {
    ch: char,
    features: GlyphFeatures,
}

/// Self-contained classical template-matching OCR engine for clean printed Latin/ASCII text.
///
/// Synthesizes normalized bitmap, zoning, projection, vertical-metric, and Hu-moment templates
/// directly from any [`rupdf_font::Font`] (or from a built-in geometric stroke alphabet), requiring
/// zero external model files or downloads.
#[derive(Debug, Clone)]
pub struct TemplateOcrEngine {
    templates: Vec<GlyphTemplate>,
    label: String,
}

/// Default printable ASCII character set synthesized by [`TemplateOcrEngine::from_font`].
pub const DEFAULT_LATIN_CHARSET: &str =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.,:;!?-+/()[]$%&'\"=#@";

impl TemplateOcrEngine {
    /// Builds a template recognizer by rasterizing every character in `charset` from `font` via
    /// `rupdf-render`, ensuring exact metric and outline fidelity to rendered PDF text.
    ///
    /// # Errors
    ///
    /// Returns [`OcrError::InvalidInput`] if `font` provides no renderable glyphs from `charset`.
    pub fn from_font(font: &Font, charset: &str) -> Result<Self, OcrError> {
        let mut templates = Vec::new();
        let mut seen = Vec::new();
        let em_size = 48.0_f32;
        let canvas_w = 96.0_f32;
        let canvas_h = 96.0_f32;
        let baseline_y = 68.0_f32;

        // Measure reference cap/ascender/descender vertical band from this font so vertical
        // position features match multi-character text lines rendered with the same font.
        let (ref_top, ref_bottom) = measure_font_line_band(font, em_size, baseline_y);

        let mut render_opts = RenderOptions::for_resolution(72.0);
        render_opts.splitting = Splitting::Whole;
        render_opts.space = ColorSpace::device_gray();
        render_opts.anti_aliasing = AntiAliasing::Full;
        render_opts.text_anti_aliasing = AntiAliasing::Full;
        let renderer = Renderer::new(render_opts);
        let limits = Limits::default();

        for ch in charset.chars() {
            if ch.is_whitespace() || seen.contains(&ch) {
                continue;
            }
            seen.push(ch);
            let Some(gid) = font.glyph_for_char(ch) else {
                continue;
            };
            let mut span = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::new(em_size, 0.0, 0.0, -em_size, 0.0, 0.0),
                WritingMode::Horizontal,
            );
            let mut buf = [0_u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let adv = font.advance(gid, WritingMode::Horizontal).max(0.2);
            span.push(Some(gid), Point::new(16.0, baseline_y), adv, gid.0, s);

            let mut dl = DisplayList::builder(Rect::new(0.0, 0.0, canvas_w, canvas_h));
            dl.push(Event::FillText {
                text: Arc::new(Text { spans: vec![span] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
            let pixmap = renderer.render(&dl.finish())?;
            let gray = GrayBuffer::from_pixmap(&pixmap, &limits)?;
            let thresh = otsu_threshold(&gray).max(160);
            let bin = binarize(&gray, BinarizeMethod::Fixed(thresh));
            let Some(tight) = tight_binary_bounds(&bin) else {
                continue;
            };
            let features = extract_glyph_features(&bin, tight, ref_top, ref_bottom);
            templates.push(GlyphTemplate { ch, features });
        }

        if templates.is_empty() {
            return Err(OcrError::InvalidInput(
                "font contains no renderable glyphs from requested charset",
            ));
        }

        Ok(Self {
            templates,
            label: format!("rupdf-template-ocr({})", font.name()),
        })
    }

    /// Builds a zero-dependency geometric sans-serif Latin/digit template recognizer without
    /// requiring an external [`Font`].
    #[must_use]
    pub fn builtin_latin() -> Self {
        let mut templates = Vec::new();
        for &(ch, rows) in BUILTIN_BITMAPS {
            let mut mask = vec![0_u8; 7 * 9];
            for (y, &bits) in rows.iter().enumerate() {
                for x in 0..7 {
                    if (bits >> (6 - x)) & 1 != 0 {
                        mask[y * 7 + x] = 1;
                    }
                }
            }
            if let Ok(bin) = BinaryImage::from_mask(7, 9, mask)
                && let Some(tight) = tight_binary_bounds(&bin)
            {
                let features = extract_glyph_features(&bin, tight, 0.0, 9.0);
                templates.push(GlyphTemplate { ch, features });
            }
        }
        Self {
            templates,
            label: "rupdf-template-ocr(builtin-latin)".to_owned(),
        }
    }

    /// Returns the number of reference glyph templates loaded in this engine.
    #[must_use]
    pub fn template_count(&self) -> usize {
        self.templates.len()
    }

    fn classify_glyph(&self, query: &GlyphFeatures) -> Option<(char, f32)> {
        let mut best: Option<(char, f32)> = None;
        for tpl in &self.templates {
            let score = similarity_score(query, &tpl.features);
            if best.is_none_or(|(_, b)| score > b) {
                best = Some((tpl.ch, score));
            }
        }
        best.map(|(ch, raw)| (ch, raw.clamp(0.0, 1.0)))
    }
}

impl OcrEngine for TemplateOcrEngine {
    fn name(&self) -> &str {
        &self.label
    }

    fn recognize_pixmap(
        &self,
        pixmap: &Pixmap,
        options: &OcrOptions,
    ) -> Result<OcrResult, OcrError> {
        options.cancel.check()?;
        let raw_gray = GrayBuffer::from_pixmap(pixmap, &options.limits)?;
        let (orig_w, orig_h) = (raw_gray.width() as f32, raw_gray.height() as f32);
        let dpi = raw_gray.dpi();
        let origin = raw_gray.origin();

        let (deskewed, skew_degrees) = match options.deskew {
            DeskewMode::Auto => {
                let deg = estimate_skew(&raw_gray);
                (raw_gray.deskew_by_degrees(deg), deg)
            }
            DeskewMode::Off => (raw_gray, 0.0),
        };

        let mut bin = binarize(&deskewed, options.binarize);
        bin.normalize_polarity();
        if dpi.0 >= 150.0 {
            bin = bin.despeckle(2);
        }

        let primary_direction = options.language.primary().direction();
        let writing_mode = primary_direction.writing_mode();
        let orientation = match options.orientation {
            OrientationMode::Auto if writing_mode != WritingMode::Vertical => {
                detect_orientation(&bin).0
            }
            OrientationMode::Auto | OrientationMode::Keep => Orientation::Deg0,
        };
        let upright_bin = orientation.straighten_binary(&bin);
        let layout = segment_page_with_direction(&upright_bin, primary_direction, &options.cancel)?;

        let bcp47 = options.language.primary().bcp47().to_owned();
        let mut blocks = Vec::new();
        let mut all_text = String::new();

        let map_upright_to_points = |upright_rect: Rect| -> Rect {
            let deskewed_px = orientation.map_rect_to_original(upright_rect, orig_w, orig_h);
            let orig_px = map_deskewed_rect_to_original(deskewed_px, skew_degrees, orig_w, orig_h);
            pixel_rect_to_points(orig_px, origin, dpi)
        };

        for block in layout.blocks {
            options.cancel.check()?;
            let mut ocr_lines = Vec::new();
            for line in block.lines {
                let line_top = line.bounds.y0 as f32;
                let line_bot = line.bounds.y1 as f32;
                let mut ocr_words = Vec::new();

                for word in line.words {
                    let mut word_str = String::new();
                    let mut chars = Vec::new();
                    let mut conf_sum = 0.0_f32;

                    for &cbox in &word.char_boxes {
                        let (feat_top, feat_bot) = if writing_mode == WritingMode::Vertical {
                            (cbox.y0 as f32, cbox.y1 as f32)
                        } else {
                            (line_top, line_bot)
                        };
                        let feat = extract_glyph_features(&upright_bin, cbox, feat_top, feat_bot);
                        if let Some((ch, conf)) = self.classify_glyph(&feat) {
                            let pt_rect = map_upright_to_points(Rect::from(cbox));
                            word_str.push(ch);
                            conf_sum += conf;
                            chars.push(OcrChar {
                                ch,
                                bounds: pt_rect,
                                confidence: conf,
                            });
                        }
                    }

                    if word_str.is_empty() {
                        continue;
                    }
                    let word_conf = conf_sum / chars.len() as f32;
                    if word_conf < options.min_confidence {
                        continue;
                    }
                    let word_pt = if chars.is_empty() {
                        map_upright_to_points(Rect::from(word.bounds))
                    } else {
                        chars
                            .iter()
                            .fold(Rect::INVALID, |acc, c| acc.enclose(c.bounds))
                    };
                    let word_mid_x = (word.bounds.x0 + word.bounds.x1) as f32 * 0.5;
                    let base_pt = map_upright_to_points(Rect::new(
                        word_mid_x,
                        line.baseline_y,
                        word_mid_x + 1.0,
                        line.baseline_y + 1.0,
                    ))
                    .y0;
                    if !all_text.is_empty() {
                        all_text.push(' ');
                    }
                    all_text.push_str(&word_str);
                    ocr_words.push(OcrWord {
                        text: word_str,
                        bounds: word_pt,
                        baseline: Some(base_pt),
                        confidence: word_conf,
                        chars,
                    });
                }

                if !ocr_words.is_empty() {
                    let line_bounds = ocr_words
                        .iter()
                        .fold(Rect::INVALID, |acc, w| acc.enclose(w.bounds));
                    let line_conf = ocr_words.iter().map(|w| w.confidence).sum::<f32>()
                        / ocr_words.len() as f32;
                    let line_str: String = ocr_words.iter().map(|w| w.text.as_str()).collect();
                    let script = detect_script(&line_str);
                    let baseline = ocr_words
                        .first()
                        .and_then(|w| w.baseline)
                        .unwrap_or(line_bounds.y0 + line_bounds.height() * 0.82);
                    ocr_lines.push(OcrLine {
                        words: ocr_words,
                        bounds: line_bounds,
                        baseline,
                        confidence: line_conf,
                        language: Some(bcp47.clone()),
                        script: if script == Script::Unknown {
                            block.script_hint
                        } else {
                            script
                        },
                        writing_mode,
                    });
                }
            }
            if !ocr_lines.is_empty() {
                let block_bounds = ocr_lines
                    .iter()
                    .fold(Rect::INVALID, |acc, l| acc.enclose(l.bounds));
                let script = ocr_lines.first().map_or(block.script_hint, |l| l.script);
                blocks.push(OcrBlock {
                    lines: ocr_lines,
                    bounds: block_bounds,
                    script,
                });
            }
        }

        let detected_script = detect_script(&all_text);
        let page_bounds = pixel_rect_to_points(Rect::new(0.0, 0.0, orig_w, orig_h), origin, dpi);

        Ok(OcrResult {
            blocks,
            page_bounds,
            dpi,
            orientation,
            skew_degrees,
            detected_script,
            language: Some(bcp47),
            warnings: Vec::new(),
        })
    }
}

fn measure_font_line_band(font: &Font, em_size: f32, baseline_y: f32) -> (f32, f32) {
    let mut y_min_em = f32::INFINITY;
    let mut y_max_em = f32::NEG_INFINITY;
    for ch in "Hbdgpqy0A".chars() {
        if let Some(gid) = font.glyph_for_char(ch) {
            let b = font.glyph_bounds(gid);
            if b.is_valid() && !b.is_empty() {
                y_min_em = y_min_em.min(b.y0);
                y_max_em = y_max_em.max(b.y1);
            }
        }
    }
    if !y_min_em.is_finite() || !y_max_em.is_finite() || y_max_em <= y_min_em {
        let asc = font.ascent().max(0.7);
        let desc = font.descent().min(-0.2);
        return (baseline_y - asc * em_size, baseline_y - desc * em_size);
    }
    (
        baseline_y - y_max_em * em_size,
        baseline_y - y_min_em * em_size,
    )
}

fn tight_binary_bounds(bin: &BinaryImage) -> Option<IntRect> {
    let (w, h) = (bin.width() as usize, bin.height() as usize);
    let mask = bin.as_slice();
    let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            if mask[row + x] != 0 {
                x0 = x0.min(x as i32);
                y0 = y0.min(y as i32);
                x1 = x1.max(x as i32 + 1);
                y1 = y1.max(y as i32 + 1);
            }
        }
    }
    (x0 < x1 && y0 < y1).then(|| IntRect::new(x0, y0, x1, y1))
}

fn extract_glyph_features(
    bin: &BinaryImage,
    bounds: IntRect,
    line_top: f32,
    line_bottom: f32,
) -> GlyphFeatures {
    let bw = bounds.width().max(1) as f32;
    let bh = bounds.height().max(1) as f32;
    let aspect_ratio = bw / bh;
    let line_h = (line_bottom - line_top).max(1.0);
    let rel_top = ((bounds.y0 as f32 - line_top) / line_h).clamp(-0.5, 1.5);
    let rel_bottom = ((bounds.y1 as f32 - line_top) / line_h).clamp(-0.5, 1.5);
    let rel_height = (bh / line_h).clamp(0.05, 2.0);

    // Resample cropped glyph tightly into a TEMPLATE_SIDE x TEMPLATE_SIDE float bitmap.
    let mut grid = vec![0.0_f32; TEMPLATE_SIDE * TEMPLATE_SIDE];
    let stride = bin.width() as usize;
    let mask = bin.as_slice();
    for dy in 0..TEMPLATE_SIDE {
        let sy0 = bounds.y0 as f32 + (dy as f32 / TEMPLATE_SIDE as f32) * bh;
        let sy1 = bounds.y0 as f32 + ((dy + 1) as f32 / TEMPLATE_SIDE as f32) * bh;
        let iy0 = (sy0.floor() as i32).clamp(bounds.y0, bounds.y1 - 1);
        let iy1 = (sy1.ceil() as i32).clamp(iy0 + 1, bounds.y1);
        for dx in 0..TEMPLATE_SIDE {
            let sx0 = bounds.x0 as f32 + (dx as f32 / TEMPLATE_SIDE as f32) * bw;
            let sx1 = bounds.x0 as f32 + ((dx + 1) as f32 / TEMPLATE_SIDE as f32) * bw;
            let ix0 = (sx0.floor() as i32).clamp(bounds.x0, bounds.x1 - 1);
            let ix1 = (sx1.ceil() as i32).clamp(ix0 + 1, bounds.x1);
            let mut sum = 0_u32;
            let mut cnt = 0_u32;
            for iy in iy0..iy1 {
                let row = iy as usize * stride;
                for ix in ix0..ix1 {
                    sum += u32::from(mask[row + ix as usize]);
                    cnt += 1;
                }
            }
            grid[dy * TEMPLATE_SIDE + dx] = sum as f32 / cnt.max(1) as f32;
        }
    }

    // 4x4 spatial zoning features.
    let mut zones = [0.0_f32; ZONE_GRID * ZONE_GRID];
    let cell = TEMPLATE_SIDE / ZONE_GRID;
    for zy in 0..ZONE_GRID {
        for zx in 0..ZONE_GRID {
            let mut acc = 0.0_f32;
            for y in zy * cell..(zy + 1) * cell {
                for x in zx * cell..(zx + 1) * cell {
                    acc += grid[y * TEMPLATE_SIDE + x];
                }
            }
            zones[zy * ZONE_GRID + zx] = acc / (cell * cell) as f32;
        }
    }

    // 8 horizontal + 8 vertical projection bins.
    let mut projections = [0.0_f32; PROJ_BINS * 2];
    let bin_span = TEMPLATE_SIDE / PROJ_BINS;
    for b in 0..PROJ_BINS {
        let mut h_acc = 0.0_f32;
        let mut v_acc = 0.0_f32;
        for s in b * bin_span..(b + 1) * bin_span {
            for t in 0..TEMPLATE_SIDE {
                h_acc += grid[s * TEMPLATE_SIDE + t];
                v_acc += grid[t * TEMPLATE_SIDE + s];
            }
        }
        let denom = (bin_span * TEMPLATE_SIDE) as f32;
        projections[b] = h_acc / denom;
        projections[PROJ_BINS + b] = v_acc / denom;
    }

    let hu_moments = compute_hu_moments(&grid, TEMPLATE_SIDE);

    // Normalize bitmap to zero mean and unit L2 norm for NCC.
    let mean = grid.iter().sum::<f32>() / grid.len() as f32;
    let mut bitmap_norm: Vec<f32> = grid.iter().map(|&v| v - mean).collect();
    let norm = bitmap_norm.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if norm > 1e-6 {
        for v in &mut bitmap_norm {
            *v /= norm;
        }
    }

    GlyphFeatures {
        bitmap_norm,
        zones,
        projections,
        hu_moments,
        aspect_ratio,
        rel_top,
        rel_bottom,
        rel_height,
    }
}

/// Computes the seven Hu (1962) scale/translation/rotation-invariant moments (log-compressed).
fn compute_hu_moments(grid: &[f32], side: usize) -> [f32; 7] {
    let mut m00 = 0.0_f64;
    let mut m10 = 0.0_f64;
    let mut m01 = 0.0_f64;
    for y in 0..side {
        for x in 0..side {
            let v = f64::from(grid[y * side + x]);
            m00 += v;
            m10 += x as f64 * v;
            m01 += y as f64 * v;
        }
    }
    if m00 < 1e-6 {
        return [0.0; 7];
    }
    let cx = m10 / m00;
    let cy = m01 / m00;
    let (mut mu20, mut mu02, mut mu11) = (0.0_f64, 0.0_f64, 0.0_f64);
    let (mut mu30, mut mu03, mut mu21, mut mu12) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    for y in 0..side {
        let dy = y as f64 - cy;
        for x in 0..side {
            let v = f64::from(grid[y * side + x]);
            if v == 0.0 {
                continue;
            }
            let dx = x as f64 - cx;
            let dx2 = dx * dx;
            let dy2 = dy * dy;
            mu20 += dx2 * v;
            mu02 += dy2 * v;
            mu11 += dx * dy * v;
            mu30 += dx2 * dx * v;
            mu03 += dy2 * dy * v;
            mu21 += dx2 * dy * v;
            mu12 += dx * dy2 * v;
        }
    }
    let n2 = m00 * m00;
    let n25 = m00.powf(2.5);
    let (nu20, nu02, nu11) = (mu20 / n2, mu02 / n2, mu11 / n2);
    let (nu30, nu03, nu21, nu12) = (mu30 / n25, mu03 / n25, mu21 / n25, mu12 / n25);

    let a = nu30 + nu12;
    let b = nu21 + nu03;
    let c = nu30 - 3.0 * nu12;
    let d = 3.0 * nu21 - nu03;

    let raw = [
        nu20 + nu02,
        (nu20 - nu02).powi(2) + 4.0 * nu11 * nu11,
        c * c + d * d,
        a * a + b * b,
        c * a * (a * a - 3.0 * b * b) + d * b * (3.0 * a * a - b * b),
        (nu20 - nu02) * (a * a - b * b) + 4.0 * nu11 * a * b,
        d * a * (a * a - 3.0 * b * b) - c * b * (3.0 * a * a - b * b),
    ];
    let mut out = [0.0_f32; 7];
    for (slot, val) in out.iter_mut().zip(raw) {
        *slot = if val.abs() > 1e-12 {
            (-val.signum() * val.abs().log10()) as f32
        } else {
            0.0
        };
    }
    out
}

fn similarity_score(a: &GlyphFeatures, b: &GlyphFeatures) -> f32 {
    let ncc: f32 = a
        .bitmap_norm
        .iter()
        .zip(&b.bitmap_norm)
        .map(|(&x, &y)| x * y)
        .sum();
    let ncc_unit = (ncc * 0.5 + 0.5).clamp(0.0, 1.0);
    let zone_sim = cosine_similarity(&a.zones, &b.zones);
    let proj_sim = cosine_similarity(&a.projections, &b.projections);

    let hu_l1: f32 = a
        .hu_moments
        .iter()
        .zip(&b.hu_moments)
        .map(|(&x, &y)| (x - y).abs().min(5.0))
        .sum::<f32>()
        / 35.0;
    let hu_sim = (1.0 - hu_l1).clamp(0.0, 1.0);

    let aspect_ratio_rel = (a.aspect_ratio / b.aspect_ratio.max(0.05)).ln().abs();
    let aspect_penalty = (aspect_ratio_rel * 0.32).min(0.45);
    let pos_diff = (a.rel_top - b.rel_top).abs()
        + (a.rel_bottom - b.rel_bottom).abs()
        + (a.rel_height - b.rel_height).abs();
    let pos_penalty = (pos_diff * 0.14).min(0.35);

    (0.58 * ncc_unit + 0.20 * zone_sim + 0.14 * proj_sim + 0.08 * hu_sim
        - aspect_penalty
        - pos_penalty)
        .clamp(0.0, 1.0)
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0_f32;
    let mut na = 0.0_f32;
    let mut nb = 0.0_f32;
    for (&x, &y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom > 1e-6 {
        (dot / denom).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

pub(crate) fn pixel_rect_to_points(rect: Rect, origin: (i32, i32), dpi: (f32, f32)) -> Rect {
    let sx = 72.0 / dpi.0.max(1.0);
    let sy = 72.0 / dpi.1.max(1.0);
    let ox = origin.0 as f32;
    let oy = origin.1 as f32;
    Rect::new(
        (ox + rect.x0) * sx,
        (oy + rect.y0) * sy,
        (ox + rect.x1) * sx,
        (oy + rect.y1) * sy,
    )
}

/// Maps a bounding rectangle from a deskewed image (rotated counter-clockwise by `skew_degrees`
/// around `(orig_width / 2, orig_height / 2)`) back into the original un-deskewed pixel grid.
pub(crate) fn map_deskewed_rect_to_original(
    rect: Rect,
    skew_degrees: f32,
    orig_width: f32,
    orig_height: f32,
) -> Rect {
    if !rect.is_valid() || !skew_degrees.is_finite() || skew_degrees.abs() < 0.08 {
        return rect;
    }
    let (sin, cos) = f64::from(skew_degrees).to_radians().sin_cos();
    let cx = f64::from(orig_width) * 0.5;
    let cy = f64::from(orig_height) * 0.5;
    let corners = [
        (rect.x0, rect.y0),
        (rect.x1, rect.y0),
        (rect.x1, rect.y1),
        (rect.x0, rect.y1),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (px, py) in corners {
        let dx = f64::from(px) - cx;
        let dy = f64::from(py) - cy;
        let ox = ((cx + dx * cos - dy * sin) as f32).clamp(0.0, orig_width);
        let oy = ((cy + dx * sin + dy * cos) as f32).clamp(0.0, orig_height);
        min_x = min_x.min(ox);
        min_y = min_y.min(oy);
        max_x = max_x.max(ox);
        max_y = max_y.max(oy);
    }
    Rect::new(min_x, min_y, max_x, max_y)
}

/// Built-in 7x9 geometric sans-serif bitmaps (row bit 6 = left, bit 0 = right) for zero-font
/// fallback template recognition.
const BUILTIN_BITMAPS: &[(char, [u8; 9])] = &[
    ('0', [0x3E, 0x63, 0x67, 0x6F, 0x7B, 0x73, 0x63, 0x3E, 0x00]),
    ('1', [0x0C, 0x1C, 0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3F, 0x00]),
    ('2', [0x3E, 0x63, 0x03, 0x06, 0x1C, 0x30, 0x60, 0x7F, 0x00]),
    ('3', [0x3E, 0x63, 0x03, 0x1E, 0x03, 0x03, 0x63, 0x3E, 0x00]),
    ('4', [0x06, 0x0E, 0x1E, 0x36, 0x66, 0x7F, 0x06, 0x06, 0x00]),
    ('5', [0x7F, 0x60, 0x7E, 0x03, 0x03, 0x03, 0x63, 0x3E, 0x00]),
    ('6', [0x1E, 0x30, 0x60, 0x7E, 0x63, 0x63, 0x63, 0x3E, 0x00]),
    ('7', [0x7F, 0x03, 0x06, 0x0C, 0x18, 0x18, 0x18, 0x18, 0x00]),
    ('8', [0x3E, 0x63, 0x63, 0x3E, 0x63, 0x63, 0x63, 0x3E, 0x00]),
    ('9', [0x3E, 0x63, 0x63, 0x3F, 0x03, 0x06, 0x0C, 0x38, 0x00]),
    ('A', [0x1C, 0x36, 0x63, 0x63, 0x7F, 0x63, 0x63, 0x63, 0x00]),
    ('B', [0x7E, 0x63, 0x63, 0x7E, 0x63, 0x63, 0x63, 0x7E, 0x00]),
    ('C', [0x3E, 0x63, 0x60, 0x60, 0x60, 0x60, 0x63, 0x3E, 0x00]),
    ('D', [0x7C, 0x66, 0x63, 0x63, 0x63, 0x63, 0x66, 0x7C, 0x00]),
    ('E', [0x7F, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x7F, 0x00]),
    ('F', [0x7F, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x60, 0x00]),
    ('G', [0x3E, 0x63, 0x60, 0x60, 0x6F, 0x63, 0x63, 0x3F, 0x00]),
    ('H', [0x63, 0x63, 0x63, 0x7F, 0x63, 0x63, 0x63, 0x63, 0x00]),
    ('I', [0x3E, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3E, 0x00]),
    ('J', [0x1F, 0x06, 0x06, 0x06, 0x06, 0x66, 0x66, 0x3C, 0x00]),
    ('K', [0x63, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0x63, 0x63, 0x00]),
    ('L', [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7F, 0x00]),
    ('M', [0x63, 0x77, 0x7F, 0x6B, 0x63, 0x63, 0x63, 0x63, 0x00]),
    ('N', [0x63, 0x73, 0x7B, 0x6F, 0x67, 0x63, 0x63, 0x63, 0x00]),
    ('O', [0x3E, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x3E, 0x00]),
    ('P', [0x7E, 0x63, 0x63, 0x7E, 0x60, 0x60, 0x60, 0x60, 0x00]),
    ('Q', [0x3E, 0x63, 0x63, 0x63, 0x63, 0x6B, 0x66, 0x3D, 0x00]),
    ('R', [0x7E, 0x63, 0x63, 0x7E, 0x6C, 0x66, 0x63, 0x63, 0x00]),
    ('S', [0x3E, 0x63, 0x60, 0x3E, 0x03, 0x03, 0x63, 0x3E, 0x00]),
    ('T', [0x7F, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x00]),
    ('U', [0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x3E, 0x00]),
    ('V', [0x63, 0x63, 0x63, 0x63, 0x36, 0x36, 0x1C, 0x08, 0x00]),
    ('W', [0x63, 0x63, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00]),
    ('X', [0x63, 0x36, 0x1C, 0x08, 0x1C, 0x36, 0x63, 0x63, 0x00]),
    ('Y', [0x63, 0x36, 0x1C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x00]),
    ('Z', [0x7F, 0x03, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x7F, 0x00]),
    ('-', [0x00, 0x00, 0x00, 0x3E, 0x00, 0x00, 0x00, 0x00, 0x00]),
    ('.', [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00]),
    (':', [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00]),
    ('/', [0x03, 0x06, 0x0C, 0x0C, 0x18, 0x30, 0x60, 0x60, 0x00]),
];

/// Converts a single `GrayBuffer` rendered from a known pixel grid directly to a `Pixmap` helper
/// for unit tests.
#[cfg(test)]
pub(crate) fn test_render_builtin_line(text: &str, scale: usize) -> Pixmap {
    let char_w = 7 * scale;
    let char_h = 9 * scale;
    let space_w = 6 * scale;
    let pad = 10 * scale;
    let mut total_w = pad * 2;
    for ch in text.chars() {
        total_w += if ch == ' ' {
            space_w
        } else {
            char_w + 2 * scale
        };
    }
    let total_h = char_h + pad * 2;
    let mut pixels = vec![255_u8; total_w * total_h];
    let mut cursor = pad;
    for ch in text.chars() {
        if ch == ' ' {
            cursor += space_w;
            continue;
        }
        if let Some((_, rows)) = BUILTIN_BITMAPS.iter().find(|&&(c, _)| c == ch) {
            for (y, &bits) in rows.iter().enumerate() {
                for x in 0..7 {
                    if (bits >> (6 - x)) & 1 != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                let py = pad + y * scale + sy;
                                let px = cursor + x * scale + sx;
                                pixels[py * total_w + px] = 0;
                            }
                        }
                    }
                }
            }
        }
        cursor += char_w + 2 * scale;
    }
    let mut pixmap = Pixmap::from_samples(
        IntRect::new(0, 0, total_w as i32, total_h as i32),
        rupdf_render::PixelFormat::new(ColorSpace::device_gray()),
        total_w,
        rupdf_render::Samples::Eight(pixels),
    )
    .expect("valid test pixmap");
    pixmap.set_resolution((144.0, 144.0));
    pixmap
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        MemoryModelSource, SafetensorsEntry, TensorDType, serialize_safetensors, sha256_hex,
    };

    #[test]
    fn options_parse_mupdf_style_strings() {
        let (opts, warns) = OcrOptions::parse(
            "engine=ocrs,language=eng+deu,dpi=200,deskew=no,orientation=no,binarize=sauvola,ctc-beam=4,\
             min-confidence=0.25,scope=textless-regions,ignore-invisible=yes,min-existing-chars=8",
        )
        .expect("parses options");
        assert!(warns.is_empty());
        assert_eq!(opts.engine, OcrEngineKind::Ocrs);
        assert_eq!(opts.language.canonical_string(), "eng+deu");
        assert_eq!(opts.dpi, 200.0);
        assert_eq!(opts.deskew, DeskewMode::Off);
        assert_eq!(opts.orientation, OrientationMode::Keep);
        assert_eq!(opts.ctc_decode, CtcDecodeMode::BeamSearch { beam_width: 4 });
        assert_eq!(opts.selective.scope, OcrScope::TextlessRegions);
        assert_eq!(
            opts.selective.invisible_text,
            InvisibleTextPolicy::IgnoreInvisible
        );
        assert_eq!(opts.selective.min_existing_chars, 8);

        let (tpl_opts, tpl_warns) =
            OcrOptions::parse("engine=template").expect("parses engine=template");
        assert!(tpl_warns.is_empty());
        assert_eq!(tpl_opts.engine, OcrEngineKind::Template);

        assert!(OcrOptions::parse("engine=nonexistent").is_err());
    }

    #[test]
    fn builtin_template_engine_recognizes_printed_text() {
        let engine = TemplateOcrEngine::builtin_latin();
        let pixmap = test_render_builtin_line("HELLO 2026", 3);
        let opts = OcrOptions {
            deskew: DeskewMode::Off,
            orientation: OrientationMode::Keep,
            ..OcrOptions::default()
        };
        let result = engine.recognize_pixmap(&pixmap, &opts).expect("ocr runs");
        assert_eq!(result.plain_text(), "HELLO 2026");
        assert!(result.mean_confidence() > 0.75);
        assert_eq!(result.detected_script, Script::Latin);
    }

    #[test]
    fn neural_engine_executes_synthetic_crnn_manifest_and_ctc() {
        // Synthetic recognizer: [1, 1, 4, W] -> Conv2d(1->2, k=1) -> AdaptiveAvgPool2d(1, 4)
        // -> FlattenToSequence -> Linear(2->3) where biases drive timesteps to emit "A".
        let conv_w: [f32; 2] = [0.0, 0.0];
        let conv_b: [f32; 2] = [1.0, 0.0];
        let fc_w: [f32; 6] = [
            0.0, 0.0, // class 0 (blank)
            5.0, 0.0, // class 1 ('A')
            -5.0, 0.0, // class 2 ('B')
        ];
        let to_le = |s: &[f32]| -> Vec<u8> { s.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let conv_w_b = to_le(&conv_w);
        let conv_b_b = to_le(&conv_b);
        let fc_w_b = to_le(&fc_w);

        let weights = serialize_safetensors(
            &[
                SafetensorsEntry {
                    name: "c.w",
                    dtype: TensorDType::F32,
                    shape: &[2, 1, 1, 1],
                    bytes: &conv_w_b,
                },
                SafetensorsEntry {
                    name: "c.b",
                    dtype: TensorDType::F32,
                    shape: &[2],
                    bytes: &conv_b_b,
                },
                SafetensorsEntry {
                    name: "fc.w",
                    dtype: TensorDType::F32,
                    shape: &[3, 2],
                    bytes: &fc_w_b,
                },
            ],
            &BTreeMap::new(),
        )
        .expect("safetensors");
        let digest = sha256_hex(&weights);
        let manifest = format!(
            r#"{{
                "schema_version": 1,
                "name": "synthetic-crnn",
                "license": "Apache-2.0",
                "languages": ["eng"],
                "recognizer": {{
                    "weights_file": "rec.safetensors",
                    "sha256": "{digest}",
                    "input_height": 4,
                    "input_width": 8,
                    "input_channels": 1,
                    "alphabet": ["", "A", "B"],
                    "blank_index": 0,
                    "layers": [
                        {{"type": "conv2d", "weight": "c.w", "bias": "c.b"}},
                        {{"type": "relu"}},
                        {{"type": "adaptive_avg_pool_2d", "output_size": [1, 4]}},
                        {{"type": "flatten_to_sequence"}},
                        {{"type": "linear", "weight": "fc.w"}}
                    ]
                }}
            }}"#
        );

        let mut mem = MemoryModelSource::new("synth");
        mem.insert("eng/manifest.json", manifest.into_bytes());
        mem.insert("eng/rec.safetensors", weights);
        let mut store = ModelStore::new();
        store.add_source(Arc::new(mem));
        let engine = NeuralOcrEngine::new(store);

        let pixmap = test_render_builtin_line("A", 3);
        let opts = OcrOptions {
            deskew: DeskewMode::Off,
            orientation: OrientationMode::Keep,
            ..OcrOptions::default()
        };
        let res = engine.recognize_pixmap(&pixmap, &opts).expect("neural ocr");
        assert_eq!(res.plain_text(), "A");
        assert!(res.mean_confidence() > 0.9);
    }

    #[test]
    fn skewed_three_degree_scan_maps_boxes_back_within_two_points() {
        let engine = TemplateOcrEngine::builtin_latin();
        let text = "HELLO 2026";
        let scale = 4_usize;
        let char_w = 7 * scale;
        let space_w = 6 * scale;
        let canvas_w = 480_usize;
        let canvas_h = 200_usize;
        let start_x = 48_usize;
        let start_y = 82_usize;

        let mut pixels = vec![255_u8; canvas_w * canvas_h];
        let mut pen_x = start_x;
        let mut unskewed_char_rects: Vec<(char, Rect)> = Vec::new();
        for ch in text.chars() {
            if ch == ' ' {
                pen_x += space_w;
                continue;
            }
            if let Some((_, rows)) = BUILTIN_BITMAPS.iter().find(|&&(c, _)| c == ch) {
                for (y, &bits) in rows.iter().enumerate() {
                    for x in 0..7 {
                        if (bits >> (6 - x)) & 1 != 0 {
                            for sy in 0..scale {
                                for sx in 0..scale {
                                    let py = start_y + y * scale + sy;
                                    let px = pen_x + x * scale + sx;
                                    pixels[py * canvas_w + px] = 0;
                                }
                            }
                        }
                    }
                }
                // BUILTIN_BITMAPS glyphs occupy rows 0..8 (row 8 is 0x00) and cols 0..7.
                unskewed_char_rects.push((
                    ch,
                    Rect::new(
                        pen_x as f32,
                        start_y as f32,
                        (pen_x + char_w) as f32,
                        (start_y + 8 * scale) as f32,
                    ),
                ));
            }
            pen_x += char_w + 2 * scale;
        }

        let mut unskewed_pm = Pixmap::from_samples(
            IntRect::new(0, 0, canvas_w as i32, canvas_h as i32),
            rupdf_render::PixelFormat::new(ColorSpace::device_gray()),
            canvas_w,
            rupdf_render::Samples::Eight(pixels),
        )
        .expect("unskewed pixmap");
        let dpi = (144.0_f32, 144.0_f32);
        unskewed_pm.set_resolution(dpi);

        // Rotate the scan clockwise by +3.0 degrees (`deskew_by_degrees(-3.0)` applies +3 deg CW).
        let unskewed_gray =
            GrayBuffer::from_pixmap(&unskewed_pm, &Limits::default()).expect("gray");
        let skewed_gray = unskewed_gray.deskew_by_degrees(-3.0);
        let mut skewed_pm = skewed_gray.to_pixmap().expect("skewed pixmap");
        skewed_pm.set_resolution(dpi);

        let opts = OcrOptions {
            deskew: DeskewMode::Auto,
            orientation: OrientationMode::Keep,
            ..OcrOptions::default()
        };
        let result = engine
            .recognize_pixmap(&skewed_pm, &opts)
            .expect("skewed ocr");
        assert_eq!(result.plain_text(), text);
        assert!(
            (result.skew_degrees - 3.0).abs() < 0.75,
            "detected skew={} deg",
            result.skew_degrees
        );

        let recognized_chars: Vec<&OcrChar> = result
            .blocks
            .iter()
            .flat_map(|b| &b.lines)
            .flat_map(|l| &l.words)
            .flat_map(|w| &w.chars)
            .collect();
        assert_eq!(recognized_chars.len(), unskewed_char_rects.len());

        for (got, &(expected_ch, unskewed_px)) in recognized_chars.iter().zip(&unskewed_char_rects)
        {
            assert_eq!(got.ch, expected_ch);
            let true_skewed_px =
                map_deskewed_rect_to_original(unskewed_px, 3.0, canvas_w as f32, canvas_h as f32);
            let true_pt = pixel_rect_to_points(true_skewed_px, (0, 0), dpi);
            let dx0 = (got.bounds.x0 - true_pt.x0).abs();
            let dy0 = (got.bounds.y0 - true_pt.y0).abs();
            let dx1 = (got.bounds.x1 - true_pt.x1).abs();
            let dy1 = (got.bounds.y1 - true_pt.y1).abs();
            assert!(
                dx0 < 2.0 && dy0 < 2.0 && dx1 < 2.0 && dy1 < 2.0,
                "char {:?} box {:?} differed from true {:?} by ({dx0:.2}, {dy0:.2}, {dx1:.2}, {dy1:.2}) pt",
                expected_ch,
                got.bounds,
                true_pt
            );
        }
    }
}
