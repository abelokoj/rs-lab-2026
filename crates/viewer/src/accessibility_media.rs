//! Accessibility Read Aloud (`E-73`), in-viewer page/region `OCR` (`E-76`), and opt-in
//! `RichMedia`/`Sound`/`Movie`/`Screen` media inspector (`E-77`).

use std::collections::HashMap;
use std::sync::Mutex;

use rupdf::{Document, RenderConfig};
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, IntRect, Matrix, Quad, Rect};
use rupdf_display::{PageParts, Usage};
use rupdf_pdf::interactive::{AnnotationKind, annotations};
use rupdf_pdf::syntax::{File as PdfFile, FileSpec, ObjRef};
use rupdf_render::{AlphaChannel, Background, Depth, Pixmap};
use rupdf_stext::{BlockContent, TextPage};

use crate::error::ViewerError;

/// Minimum allowed Read Aloud speech rate multiplier.
pub const MIN_SPEECH_RATE: f32 = 0.5;

/// Maximum allowed Read Aloud speech rate multiplier.
pub const MAX_SPEECH_RATE: f32 = 3.0;

/// Default resolution in DPI used for in-viewer `OCR` rendering.
pub const DEFAULT_OCR_DPI: f32 = 300.0;

// =========================================================================
// 1. Read Aloud Controller (E-73)
// =========================================================================

/// Playback state of [`ReadAloudController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ReadAloudState {
    /// Speech playback is idle/stopped.
    #[default]
    Stopped,
    /// Actively speaking the current sentence.
    Speaking,
    /// Paused mid-utterance and resumable.
    Paused,
}

/// One reading-order sentence extracted from a page with its highlight quadrilaterals.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadAloudSentence {
    /// 0-based page index containing this sentence.
    pub page: usize,
    /// 0-based sentence index within the loaded page.
    pub index: usize,
    /// Plain Unicode text spoken by the [`SpeechBackend`].
    pub text: String,
    /// Page-space highlight quads covering this sentence's characters.
    pub quads: Vec<Quad>,
}

/// Pluggable thread-safe text-to-speech synthesis backend (`E-73`).
pub trait SpeechBackend: Send + Sync {
    /// Speaks `text` at speech rate multiplier `rate` (`0.5..=3.0`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if speech synthesis fails to start.
    fn speak(&self, text: &str, rate: f32) -> Result<(), ViewerError>;

    /// Pauses ongoing playback.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the backend fails to pause.
    fn pause(&self) -> Result<(), ViewerError>;

    /// Resumes paused playback.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the backend fails to resume.
    fn resume(&self) -> Result<(), ViewerError>;

    /// Stops playback immediately and clears any queued utterances.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the backend fails to stop.
    fn stop(&self) -> Result<(), ViewerError>;
}

#[derive(Debug, Default)]
struct MockSpeechState {
    state: ReadAloudState,
    utterances: Vec<(String, f32)>,
    pause_count: usize,
    resume_count: usize,
    stop_count: usize,
}

/// Deterministic headless [`SpeechBackend`] recording every utterance and state transition.
#[derive(Debug, Default)]
pub struct MockSpeechBackend {
    inner: Mutex<MockSpeechState>,
}

impl MockSpeechBackend {
    /// Creates a new empty mock speech backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns every `(text, rate)` pair passed to [`SpeechBackend::speak`].
    #[must_use]
    pub fn spoken_utterances(&self) -> Vec<(String, f32)> {
        self.inner
            .lock()
            .map(|guard| guard.utterances.clone())
            .unwrap_or_default()
    }

    /// Returns the mock backend's current playback state.
    #[must_use]
    pub fn state(&self) -> ReadAloudState {
        self.inner
            .lock()
            .map_or(ReadAloudState::Stopped, |guard| guard.state)
    }

    /// Returns `(pause_count, resume_count, stop_count)` recorded by this backend.
    #[must_use]
    pub fn transition_counts(&self) -> (usize, usize, usize) {
        self.inner.lock().map_or((0, 0, 0), |guard| {
            (guard.pause_count, guard.resume_count, guard.stop_count)
        })
    }

    /// Clears recorded utterances and resets playback state to [`ReadAloudState::Stopped`].
    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.utterances.clear();
            guard.state = ReadAloudState::Stopped;
            guard.pause_count = 0;
            guard.resume_count = 0;
            guard.stop_count = 0;
        }
    }
}

impl SpeechBackend for MockSpeechBackend {
    fn speak(&self, text: &str, rate: f32) -> Result<(), ViewerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ViewerError::InvalidState("mock speech lock poisoned".to_owned()))?;
        guard.utterances.push((text.to_owned(), rate));
        guard.state = ReadAloudState::Speaking;
        Ok(())
    }

    fn pause(&self) -> Result<(), ViewerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ViewerError::InvalidState("mock speech lock poisoned".to_owned()))?;
        guard.pause_count += 1;
        guard.state = ReadAloudState::Paused;
        Ok(())
    }

    fn resume(&self) -> Result<(), ViewerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ViewerError::InvalidState("mock speech lock poisoned".to_owned()))?;
        guard.resume_count += 1;
        guard.state = ReadAloudState::Speaking;
        Ok(())
    }

    fn stop(&self) -> Result<(), ViewerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ViewerError::InvalidState("mock speech lock poisoned".to_owned()))?;
        guard.stop_count += 1;
        guard.state = ReadAloudState::Stopped;
        Ok(())
    }
}

/// Sentence-stepping Read Aloud controller (`E-73`) with bounding-quad synchronization and speed
/// control (`0.5..=3.0`).
#[derive(Debug, Clone)]
pub struct ReadAloudController {
    sentences: Vec<ReadAloudSentence>,
    current_index: usize,
    state: ReadAloudState,
    rate: f32,
}

impl Default for ReadAloudController {
    fn default() -> Self {
        Self {
            sentences: Vec::new(),
            current_index: 0,
            state: ReadAloudState::Stopped,
            rate: 1.0,
        }
    }
}

impl ReadAloudController {
    /// Creates an idle Read Aloud controller at `1.0x` playback speed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads `text_page` for 0-based `page`, splitting reading-order text blocks into sentences
    /// paired with their page-space bounding quadrilaterals.
    pub fn load_text_page(&mut self, page: usize, text_page: &TextPage) -> usize {
        self.sentences = split_text_page_into_sentences(page, text_page);
        self.current_index = 0;
        self.state = ReadAloudState::Stopped;
        self.sentences.len()
    }

    /// Returns the active [`ReadAloudState`].
    #[must_use]
    pub const fn state(&self) -> ReadAloudState {
        self.state
    }

    /// Returns the current speech rate multiplier (`0.5..=3.0`).
    #[must_use]
    pub const fn rate(&self) -> f32 {
        self.rate
    }

    /// Updates the speech rate multiplier, clamping finite values into `0.5..=3.0`.
    pub fn set_rate(&mut self, rate: f32) {
        if rate.is_finite() {
            self.rate = rate.clamp(MIN_SPEECH_RATE, MAX_SPEECH_RATE);
        }
    }

    /// Returns all sentences loaded for the active page.
    #[must_use]
    pub fn sentences(&self) -> &[ReadAloudSentence] {
        &self.sentences
    }

    /// Returns the 0-based index of the active sentence.
    #[must_use]
    pub const fn current_index(&self) -> usize {
        self.current_index
    }

    /// Returns the active [`ReadAloudSentence`], if any sentences are loaded.
    #[must_use]
    pub fn current_sentence(&self) -> Option<&ReadAloudSentence> {
        self.sentences.get(self.current_index)
    }

    /// Starts speaking the active sentence, or resumes if currently [`ReadAloudState::Paused`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `backend` fails.
    pub fn play(
        &mut self,
        backend: &dyn SpeechBackend,
    ) -> Result<Option<&ReadAloudSentence>, ViewerError> {
        if self.sentences.is_empty() {
            self.state = ReadAloudState::Stopped;
            return Ok(None);
        }
        if self.state == ReadAloudState::Paused {
            backend.resume()?;
            self.state = ReadAloudState::Speaking;
            return Ok(self.sentences.get(self.current_index));
        }
        let text = self.sentences[self.current_index].text.clone();
        backend.speak(&text, self.rate)?;
        self.state = ReadAloudState::Speaking;
        Ok(self.sentences.get(self.current_index))
    }

    /// Pauses ongoing speech playback.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `backend` fails.
    pub fn pause(&mut self, backend: &dyn SpeechBackend) -> Result<(), ViewerError> {
        if self.state == ReadAloudState::Speaking {
            backend.pause()?;
            self.state = ReadAloudState::Paused;
        }
        Ok(())
    }

    /// Stops playback and resets state to [`ReadAloudState::Stopped`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `backend` fails.
    pub fn stop(&mut self, backend: &dyn SpeechBackend) -> Result<(), ViewerError> {
        backend.stop()?;
        self.state = ReadAloudState::Stopped;
        Ok(())
    }

    /// Advances to the next sentence; speaks it immediately if playback was active.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `backend` fails.
    pub fn next_sentence(
        &mut self,
        backend: &dyn SpeechBackend,
    ) -> Result<Option<&ReadAloudSentence>, ViewerError> {
        if self.current_index + 1 >= self.sentences.len() {
            return Ok(None);
        }
        self.current_index += 1;
        if self.state == ReadAloudState::Speaking {
            let text = self.sentences[self.current_index].text.clone();
            backend.speak(&text, self.rate)?;
        }
        Ok(self.sentences.get(self.current_index))
    }

    /// Steps back to the previous sentence; speaks it immediately if playback was active.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if `backend` fails.
    pub fn prev_sentence(
        &mut self,
        backend: &dyn SpeechBackend,
    ) -> Result<Option<&ReadAloudSentence>, ViewerError> {
        if self.current_index == 0 || self.sentences.is_empty() {
            return Ok(self.sentences.first());
        }
        self.current_index -= 1;
        if self.state == ReadAloudState::Speaking {
            let text = self.sentences[self.current_index].text.clone();
            backend.speak(&text, self.rate)?;
        }
        Ok(self.sentences.get(self.current_index))
    }
}

fn split_text_page_into_sentences(page: usize, text_page: &TextPage) -> Vec<ReadAloudSentence> {
    let mut sentences = Vec::new();
    let mut cur_text = String::new();
    let mut cur_quads: Vec<Quad> = Vec::new();
    let mut cur_line_rect = Rect::INVALID;

    let flush_line_quad = |line_rect: &mut Rect, quads: &mut Vec<Quad>| {
        if line_rect.is_valid() && !line_rect.is_empty() {
            quads.push(Quad::from_rect(*line_rect));
        }
        *line_rect = Rect::INVALID;
    };

    let flush_sentence = |text: &mut String,
                          quads: &mut Vec<Quad>,
                          line_rect: &mut Rect,
                          out: &mut Vec<ReadAloudSentence>| {
        flush_line_quad(line_rect, quads);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let index = out.len();
            out.push(ReadAloudSentence {
                page,
                index,
                text: trimmed.to_owned(),
                quads: std::mem::take(quads),
            });
        } else {
            quads.clear();
        }
        text.clear();
    };

    for block in text_page.all_blocks() {
        let BlockContent::Text(tb) = &block.content else {
            continue;
        };
        for line in text_page.block_lines(tb) {
            let chars = text_page.line_chars(line);
            if !cur_text.is_empty() && !cur_text.ends_with(' ') {
                cur_text.push(' ');
            }
            for (i, ch) in chars.iter().enumerate() {
                cur_text.push(ch.c);
                cur_line_rect = cur_line_rect.enclose(ch.quad.bounds());

                let is_terminator = matches!(ch.c, '.' | '!' | '?');
                let next_is_boundary = chars
                    .get(i + 1)
                    .is_none_or(|next| next.c.is_whitespace() || matches!(next.c, '"' | ')' | ']'));
                if is_terminator && next_is_boundary {
                    flush_sentence(
                        &mut cur_text,
                        &mut cur_quads,
                        &mut cur_line_rect,
                        &mut sentences,
                    );
                }
            }
            flush_line_quad(&mut cur_line_rect, &mut cur_quads);
        }
        flush_sentence(
            &mut cur_text,
            &mut cur_quads,
            &mut cur_line_rect,
            &mut sentences,
        );
    }

    sentences
}

// =========================================================================
// 2. In-Viewer Page / Region OCR Controller (E-76)
// =========================================================================

/// Target page or user-dragged page-space sub-region for on-demand `OCR`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewerOcrRegion {
    /// 0-based page index.
    pub page: usize,
    /// Optional page-space sub-rectangle (`None` runs `OCR` over the whole page).
    pub rect: Option<Rect>,
    /// Rasterization DPI passed to the renderer before `OCR` recognition.
    pub dpi: f32,
}

impl ViewerOcrRegion {
    /// Targets the entire 0-based `page` at `dpi`.
    #[must_use]
    pub const fn full_page(page: usize, dpi: f32) -> Self {
        Self {
            page,
            rect: None,
            dpi,
        }
    }

    /// Targets a page-space rectangle `rect` on 0-based `page` at `dpi`.
    #[must_use]
    pub const fn sub_region(page: usize, rect: Rect, dpi: f32) -> Self {
        Self {
            page,
            rect: Some(rect),
            dpi,
        }
    }
}

/// One recognized text span returned by a [`ViewerOcrBackend`].
#[derive(Debug, Clone, PartialEq)]
pub struct ViewerOcrSpan {
    /// Recognized UTF-8 text.
    pub text: String,
    /// Bounding rectangle in page space.
    pub bbox: Rect,
    /// Recognition confidence in `0.0..=1.0`.
    pub confidence: f32,
}

/// Completed `OCR` recognition output cached by [`ViewerOcrController`].
#[derive(Debug, Clone, PartialEq)]
pub struct ViewerOcrResult {
    /// 0-based page index recognized.
    pub page: usize,
    /// Optional sub-region requested (`None` = full page).
    pub region: Option<Rect>,
    /// Rasterization DPI used.
    pub dpi: f32,
    /// Combined recognized text.
    pub text: String,
    /// Word or line spans with bounding boxes and confidence scores.
    pub spans: Vec<ViewerOcrSpan>,
}

/// Pluggable thread-safe `OCR` recognition engine consumed by [`ViewerOcrController`].
pub trait ViewerOcrBackend: Send + Sync {
    /// Recognizes text from a rasterized page or region `pixmap`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if recognition fails or is cancelled.
    fn recognize(
        &self,
        pixmap: &Pixmap,
        page: usize,
        region: Option<Rect>,
        dpi: f32,
        cancel: &CancelToken,
    ) -> Result<ViewerOcrResult, ViewerError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct OcrCacheKey {
    page: usize,
    rect_decipoints: Option<[i32; 4]>,
    dpi_millis: u32,
}

impl OcrCacheKey {
    fn from_region(region: ViewerOcrRegion) -> Self {
        let dpi = if region.dpi.is_finite() && region.dpi > 0.0 {
            region.dpi.clamp(72.0, 600.0)
        } else {
            DEFAULT_OCR_DPI
        };
        let rect_decipoints = region.rect.map(|r| {
            [
                (r.x0 * 10.0).round() as i32,
                (r.y0 * 10.0).round() as i32,
                (r.x1 * 10.0).round() as i32,
                (r.y1 * 10.0).round() as i32,
            ]
        });
        Self {
            page: region.page,
            rect_decipoints,
            dpi_millis: (dpi * 1000.0).round() as u32,
        }
    }
}

/// In-viewer page and region `OCR` coordinator with per-page/region result caching (`E-76`).
#[derive(Debug, Clone)]
pub struct ViewerOcrController {
    default_dpi: f32,
    cache: HashMap<OcrCacheKey, ViewerOcrResult>,
    last_result: Option<ViewerOcrResult>,
}

impl Default for ViewerOcrController {
    fn default() -> Self {
        Self {
            default_dpi: DEFAULT_OCR_DPI,
            cache: HashMap::new(),
            last_result: None,
        }
    }
}

impl ViewerOcrController {
    /// Creates an `OCR` controller with default `300` DPI rasterization and an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the default rasterization DPI used when creating new regions.
    #[must_use]
    pub const fn default_dpi(&self) -> f32 {
        self.default_dpi
    }

    /// Sets the default rasterization DPI, clamped to `72.0..=600.0`.
    pub fn set_default_dpi(&mut self, dpi: f32) {
        if dpi.is_finite() && dpi > 0.0 {
            self.default_dpi = dpi.clamp(72.0, 600.0);
        }
    }

    /// Returns the most recently produced `OCR` result, if any.
    #[must_use]
    pub const fn last_result(&self) -> Option<&ViewerOcrResult> {
        self.last_result.as_ref()
    }

    /// Looks up a previously cached `OCR` result for `region`.
    #[must_use]
    pub fn cached_result(&self, region: &ViewerOcrRegion) -> Option<&ViewerOcrResult> {
        let key = OcrCacheKey::from_region(*region);
        self.cache.get(&key)
    }

    /// Number of cached `(page, region, dpi)` `OCR` entries.
    #[must_use]
    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// Returns `true` when the `OCR` result cache is empty.
    #[must_use]
    pub fn is_cache_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Evicts cached `OCR` results belonging to `page` (e.g. after editing `page`).
    pub fn invalidate_page(&mut self, page: usize) {
        self.cache.retain(|key, _| key.page != page);
    }

    /// Clears all cached `OCR` results.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.last_result = None;
    }

    /// Renders `region` of `doc` (or returns a cached result when already computed) and invokes
    /// `backend` to recognize text.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if rendering fails, `cancel` is triggered, or `backend` returns an
    /// error.
    pub fn recognize_region(
        &mut self,
        doc: &Document,
        region: ViewerOcrRegion,
        backend: &dyn ViewerOcrBackend,
        cancel: &CancelToken,
    ) -> Result<ViewerOcrResult, ViewerError> {
        cancel.check()?;
        let key = OcrCacheKey::from_region(region);
        if let Some(cached) = self.cache.get(&key) {
            self.last_result = Some(cached.clone());
            return Ok(cached.clone());
        }

        let dpi = if region.dpi.is_finite() && region.dpi > 0.0 {
            region.dpi.clamp(72.0, 600.0)
        } else {
            self.default_dpi
        };
        let scale = dpi / 72.0;
        let page = doc.page(region.page)?;
        let render_cfg = RenderConfig::for_dpi(dpi)
            .with_transform(Matrix::scale(scale, scale))
            .with_color_space(ColorSpace::device_rgb())
            .with_alpha(AlphaChannel::None)
            .with_background(Background::Paper)
            .with_depth(Depth::Eight)
            .with_parts(PageParts::All)
            .with_usage(Usage::View)
            .with_cancel(cancel.clone());

        let pixmap = if let Some(sub_rect) = region.rect {
            let bounds = page.bounds();
            let clipped = sub_rect.intersect(bounds);
            if clipped.is_empty() {
                return Err(ViewerError::InvalidState(
                    "OCR region does not overlap the page bounds".to_owned(),
                ));
            }
            let pixel_area = IntRect::new(
                (clipped.x0 * scale).floor() as i32,
                (clipped.y0 * scale).floor() as i32,
                (clipped.x1 * scale).ceil().max(1.0) as i32,
                (clipped.y1 * scale).ceil().max(1.0) as i32,
            );
            page.render_area(&render_cfg, pixel_area)?
        } else {
            page.render(&render_cfg)?
        };

        let result = backend.recognize(&pixmap, region.page, region.rect, dpi, cancel)?;
        self.cache.insert(key, result.clone());
        self.last_result = Some(result.clone());
        Ok(result)
    }
}

// =========================================================================
// 3. Opt-In RichMedia / Sound / Movie / Screen Media Inspector (E-77)
// =========================================================================

/// Category of an interactive multimedia PDF annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MediaKind {
    /// PDF `/Sound` annotation.
    Sound,
    /// PDF `/Movie` annotation.
    Movie,
    /// PDF `/Screen` rendition annotation.
    Screen,
    /// PDF 2.0 `/RichMedia` annotation.
    RichMedia,
}

impl MediaKind {
    /// Human-readable label for sidebar display.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sound => "Sound",
            Self::Movie => "Movie",
            Self::Screen => "Screen",
            Self::RichMedia => "RichMedia",
        }
    }
}

/// Explicit user playback consent state for a discovered media annotation.
///
/// Media items ALWAYS start in [`Self::Pending`] and NEVER auto-play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum MediaConsent {
    /// No consent decision yet; playback and payload extraction are blocked.
    #[default]
    Pending,
    /// Explicitly permitted once by the user for the next extraction/playback action.
    AllowedOnce,
    /// Explicitly denied by the user; playback and payload extraction are blocked.
    Denied,
}

/// Metadata summary of one media annotation on a page (no payload bytes decoded before consent).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaAttachmentItem {
    /// 0-based page index containing the annotation.
    pub page: usize,
    /// Index inside the page's `/Annots` array.
    pub annot_index: usize,
    /// Indirect annotation object reference, if indirect.
    pub annot_id: Option<ObjRef>,
    /// Media annotation category.
    pub kind: MediaKind,
    /// Display title (`/Contents`, asset name, or annotation subtype).
    pub title: String,
    /// Declared MIME type if present in embedded file metadata.
    pub mime_type: Option<String>,
    /// Declared asset or file specification name if present.
    pub asset_name: Option<String>,
    /// Declared byte size hint, if present.
    pub byte_size_hint: Option<u64>,
    /// Annotation bounding rectangle in PDF default user space.
    pub pdf_rect: Rect,
    /// Current user playback consent state (always starts [`MediaConsent::Pending`]).
    pub consent: MediaConsent,
}

/// Extracted playable media bytes released ONLY after explicit [`MediaConsent::AllowedOnce`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPayload {
    /// Category of the source media annotation.
    pub kind: MediaKind,
    /// Declared MIME type or audio encoding label.
    pub mime_type: Option<String>,
    /// Asset or stream name.
    pub name: String,
    /// Decoded raw media bytes.
    pub bytes: Vec<u8>,
    /// Sample rate in Hz when extracted from a PDF `/Sound` stream.
    pub sample_rate_hz: Option<u32>,
    /// Channel count when extracted from a PDF `/Sound` stream.
    pub channels: Option<u32>,
    /// Bits per sample when extracted from a PDF `/Sound` stream.
    pub bits_per_sample: Option<u32>,
}

/// Opt-in media inspector panel (`E-77`).
///
/// Enumerates `Sound`, `Movie`, `Screen`, and `RichMedia` annotations on a page without ever
/// auto-playing or decoding embedded media streams until the user explicitly calls
/// [`Self::allow_playback`].
#[derive(Debug, Clone, Default)]
pub struct MediaPanel {
    /// Media annotations discovered on the active page.
    pub items: Vec<MediaAttachmentItem>,
    /// Currently selected index in [`Self::items`].
    pub selected: Option<usize>,
    /// Last status or refusal message.
    pub status_message: Option<String>,
}

impl MediaPanel {
    /// Creates an empty opt-in media inspector panel.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enumerates media annotations (`Sound`, `Movie`, `Screen`, `RichMedia`) on `page` of `file`.
    ///
    /// Never auto-plays and never decodes media payload streams; every item starts in
    /// [`MediaConsent::Pending`].
    pub fn refresh(&mut self, file: &PdfFile, page: usize) {
        self.items.clear();
        let Ok(list) = annotations(file, page) else {
            return;
        };
        for annot in list {
            let Some(kind) = annot.kind().and_then(annotation_kind_to_media) else {
                continue;
            };
            let (asset_name, mime_type, byte_size_hint) =
                inspect_media_metadata(file, &annot, kind);
            let contents = annot.contents();
            let title = if !contents.is_empty() {
                contents
            } else if let Some(name) = &asset_name {
                name.clone()
            } else {
                format!("{} annotation #{}", kind.label(), annot.index() + 1)
            };
            self.items.push(MediaAttachmentItem {
                page: annot.page(),
                annot_index: annot.index(),
                annot_id: annot.id(),
                kind,
                title,
                mime_type,
                asset_name,
                byte_size_hint,
                pdf_rect: annot.rect(),
                consent: MediaConsent::Pending,
            });
        }
        if let Some(sel) = self.selected
            && sel >= self.items.len()
        {
            self.selected = self.items.len().checked_sub(1);
        }
        self.status_message = if self.items.is_empty() {
            None
        } else {
            Some(format!(
                "{} media item(s) on page {} (playback blocked until approved)",
                self.items.len(),
                page + 1
            ))
        };
    }

    /// Grants one-time explicit user playback consent for item `index`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] if `index` is out of bounds.
    pub fn allow_playback(&mut self, index: usize) -> Result<(), ViewerError> {
        let item = self.items.get_mut(index).ok_or_else(|| {
            ViewerError::InvalidState(format!("media item index {index} out of range"))
        })?;
        item.consent = MediaConsent::AllowedOnce;
        self.status_message = Some(format!("Allowed playback once for `{}`", item.title));
        Ok(())
    }

    /// Explicitly denies playback for item `index`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] if `index` is out of bounds.
    pub fn deny_playback(&mut self, index: usize) -> Result<(), ViewerError> {
        let item = self.items.get_mut(index).ok_or_else(|| {
            ViewerError::InvalidState(format!("media item index {index} out of range"))
        })?;
        item.consent = MediaConsent::Denied;
        self.status_message = Some(format!("Denied playback for `{}`", item.title));
        Ok(())
    }

    /// Resets consent for every item back to [`MediaConsent::Pending`].
    pub fn revoke_all(&mut self) {
        for item in &mut self.items {
            item.consent = MediaConsent::Pending;
        }
        self.status_message = Some("Revoked all media playback consents".to_owned());
    }

    /// Extracts playable bytes for item `index` from `file` ONLY when its consent is
    /// [`MediaConsent::AllowedOnce`], consuming the one-shot permission back to
    /// [`MediaConsent::Pending`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] if consent is not [`MediaConsent::AllowedOnce`], if
    /// `index` is out of range, or if the annotation has no embedded playable payload.
    pub fn extract_playable_payload(
        &mut self,
        file: &PdfFile,
        index: usize,
    ) -> Result<MediaPayload, ViewerError> {
        let item = self.items.get_mut(index).ok_or_else(|| {
            ViewerError::InvalidState(format!("media item index {index} out of range"))
        })?;
        match item.consent {
            MediaConsent::AllowedOnce => {}
            MediaConsent::Pending => {
                return Err(ViewerError::InvalidState(
                    "media playback requires explicit user consent via allow_playback()".to_owned(),
                ));
            }
            MediaConsent::Denied => {
                return Err(ViewerError::InvalidState(
                    "media playback was denied by the user".to_owned(),
                ));
            }
        }
        // Consume one-shot consent before returning payload bytes.
        item.consent = MediaConsent::Pending;
        let page = item.page;
        let annot_index = item.annot_index;
        let kind = item.kind;
        let fallback_name = item.title.clone();

        let list = annotations(file, page)?;
        let annot = list
            .into_iter()
            .find(|a| a.index() == annot_index)
            .ok_or_else(|| {
                ViewerError::InvalidState("media annotation no longer exists".to_owned())
            })?;

        match kind {
            MediaKind::Sound => {
                if let Some(sound) = annot.sound() {
                    return Ok(MediaPayload {
                        kind,
                        mime_type: Some(format!(
                            "audio/x-pdf-{}",
                            sound.encoding.to_ascii_lowercase()
                        )),
                        name: fallback_name,
                        bytes: sound.data,
                        sample_rate_hz: Some(sound.rate.round().max(1.0) as u32),
                        channels: Some(sound.channels),
                        bits_per_sample: Some(sound.bits),
                    });
                }
                extract_from_file_spec(file, annot.attachment(), kind, &fallback_name)
            }
            MediaKind::Movie => {
                extract_from_file_spec(file, annot.attachment(), kind, &fallback_name)
            }
            MediaKind::RichMedia => {
                let assets = annot.media_assets();
                for (asset_name, spec) in assets {
                    if let Some(decoded) = spec.data(file) {
                        return Ok(MediaPayload {
                            kind,
                            mime_type: spec.mime_type,
                            name: if asset_name.is_empty() {
                                spec.name
                            } else {
                                asset_name
                            },
                            bytes: decoded.data,
                            sample_rate_hz: None,
                            channels: None,
                            bits_per_sample: None,
                        });
                    }
                }
                Err(ViewerError::InvalidState(
                    "RichMedia annotation contains no embedded playable asset".to_owned(),
                ))
            }
            MediaKind::Screen => {
                let spec =
                    screen_rendition_file_spec(file, annot.dict()).or_else(|| annot.attachment());
                extract_from_file_spec(file, spec, kind, &fallback_name)
            }
        }
    }
}

const fn annotation_kind_to_media(kind: AnnotationKind) -> Option<MediaKind> {
    match kind {
        AnnotationKind::Sound => Some(MediaKind::Sound),
        AnnotationKind::Movie => Some(MediaKind::Movie),
        AnnotationKind::Screen => Some(MediaKind::Screen),
        AnnotationKind::RichMedia => Some(MediaKind::RichMedia),
        _ => None,
    }
}

fn inspect_media_metadata(
    file: &PdfFile,
    annot: &rupdf_pdf::interactive::Annotation,
    kind: MediaKind,
) -> (Option<String>, Option<String>, Option<u64>) {
    match kind {
        MediaKind::RichMedia => {
            if let Some((name, spec)) = annot.media_assets().into_iter().next() {
                let asset = if !name.is_empty() {
                    Some(name)
                } else if !spec.name.is_empty() {
                    Some(spec.name)
                } else {
                    None
                };
                return (asset, spec.mime_type, spec.size);
            }
            (None, None, None)
        }
        MediaKind::Sound => {
            let sound_obj = file.get(annot.dict(), "Sound");
            if let Some(stream) = sound_obj.as_stream() {
                let enc = file
                    .get(&stream.dict, "E")
                    .as_name()
                    .map(|n| n.to_text().into_owned())
                    .unwrap_or_else(|| "Raw".to_owned());
                return (
                    Some("Embedded Sound".to_owned()),
                    Some(format!("audio/x-pdf-{}", enc.to_ascii_lowercase())),
                    Some(stream.data.len() as u64),
                );
            }
            spec_metadata(annot.attachment())
        }
        MediaKind::Movie => spec_metadata(annot.attachment()),
        MediaKind::Screen => {
            let spec =
                screen_rendition_file_spec(file, annot.dict()).or_else(|| annot.attachment());
            spec_metadata(spec)
        }
    }
}

fn spec_metadata(spec: Option<FileSpec>) -> (Option<String>, Option<String>, Option<u64>) {
    let Some(spec) = spec else {
        return (None, None, None);
    };
    let name = (!spec.name.is_empty()).then_some(spec.name);
    (name, spec.mime_type, spec.size)
}

fn screen_rendition_file_spec(
    file: &PdfFile,
    annot_dict: &rupdf_pdf::syntax::Dict,
) -> Option<FileSpec> {
    // ISO 32000-2: Screen annotation `/A << /S /Rendition /R << /C << /D <FileSpec> >> >> >>`.
    let action = file.get(annot_dict, "A");
    let action_dict = action.as_dict()?;
    let rendition = file.get(action_dict, "R");
    let rendition_dict = rendition.as_dict()?;
    let clip = file.get(rendition_dict, "C");
    let clip_dict = clip.as_dict()?;
    let data = clip_dict.get("D")?;
    FileSpec::read(file, data)
}

fn extract_from_file_spec(
    file: &PdfFile,
    spec: Option<FileSpec>,
    kind: MediaKind,
    fallback_name: &str,
) -> Result<MediaPayload, ViewerError> {
    let spec = spec.ok_or_else(|| {
        ViewerError::InvalidState(format!(
            "{} annotation has no embedded file specification",
            kind.label()
        ))
    })?;
    let decoded = spec.data(file).ok_or_else(|| {
        ViewerError::InvalidState(format!(
            "{} annotation references an external non-embedded media file",
            kind.label()
        ))
    })?;
    Ok(MediaPayload {
        kind,
        mime_type: spec.mime_type,
        name: if spec.name.is_empty() {
            fallback_name.to_owned()
        } else {
            spec.name
        },
        bytes: decoded.data,
        sample_rate_hz: None,
        channels: None,
        bits_per_sample: None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rupdf::OpenOptions;
    use rupdf_pdf::interactive::{AnnotationEdit, Appearances, Sound};
    use rupdf_pdf::resource::LoaderOptions;
    use rupdf_pdf::syntax::{Dict, Edit, Object, PdfString, Stream};
    use rupdf_stext::StextOptions;

    use super::*;

    fn text_pdf() -> Document {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut font = Dict::new();
        font.set("Type", Object::name("Font"));
        font.set("Subtype", Object::name("Type1"));
        font.set("BaseFont", Object::name("Helvetica"));
        let font_ref = edit.add(font);
        let mut fonts = Dict::new();
        fonts.set("F1", font_ref);
        let mut res = Dict::new();
        res.set("Font", fonts);

        let stream = edit.add(Stream::new(
            Dict::new(),
            b"BT /F1 14 Tf 40 700 Td (First sentence. Second sentence! Third question?) Tj ET"
                .as_slice(),
        ));
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(500),
                Object::Int(800),
            ],
        );
        page.set("Resources", res);
        page.set("Contents", stream);
        edit.insert_page(0, page).expect("insert page");
        Document::from_pdf_file(edit.commit(), &OpenOptions::default())
    }

    #[test]
    fn read_aloud_splits_sentences_and_steps_with_mock_backend() {
        let doc = text_pdf();
        let text_page = doc
            .page(0)
            .expect("page 0")
            .text(&StextOptions::semantic())
            .expect("extract text");

        let mut ctrl = ReadAloudController::new();
        ctrl.set_rate(1.5);
        assert!((ctrl.rate() - 1.5).abs() < 1e-6);

        let count = ctrl.load_text_page(0, &text_page);
        assert_eq!(count, 3);
        assert!(!ctrl.sentences()[0].quads.is_empty());

        let backend = MockSpeechBackend::new();
        ctrl.play(&backend).expect("play");
        assert_eq!(ctrl.state(), ReadAloudState::Speaking);
        assert_eq!(backend.spoken_utterances().len(), 1);
        assert!(backend.spoken_utterances()[0].0.contains("First sentence."));

        ctrl.next_sentence(&backend).expect("next");
        assert_eq!(ctrl.current_index(), 1);
        assert!(
            backend.spoken_utterances()[1]
                .0
                .contains("Second sentence!")
        );

        ctrl.pause(&backend).expect("pause");
        assert_eq!(ctrl.state(), ReadAloudState::Paused);
        ctrl.play(&backend).expect("resume");
        assert_eq!(ctrl.state(), ReadAloudState::Speaking);

        ctrl.prev_sentence(&backend).expect("prev");
        assert_eq!(ctrl.current_index(), 0);
        ctrl.stop(&backend).expect("stop");
        assert_eq!(ctrl.state(), ReadAloudState::Stopped);
    }

    #[test]
    fn ocr_controller_caches_page_and_region_results() {
        struct CountingOcr {
            calls: AtomicUsize,
        }
        impl ViewerOcrBackend for CountingOcr {
            fn recognize(
                &self,
                pixmap: &Pixmap,
                page: usize,
                region: Option<Rect>,
                dpi: f32,
                _cancel: &CancelToken,
            ) -> Result<ViewerOcrResult, ViewerError> {
                let n = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(ViewerOcrResult {
                    page,
                    region,
                    dpi,
                    text: format!("OCR pass {n} ({}x{})", pixmap.width(), pixmap.height()),
                    spans: vec![ViewerOcrSpan {
                        text: "Detected".to_owned(),
                        bbox: region.unwrap_or_else(|| Rect::new(0.0, 0.0, 100.0, 20.0)),
                        confidence: 0.98,
                    }],
                })
            }
        }

        let doc = text_pdf();
        let backend = CountingOcr {
            calls: AtomicUsize::new(0),
        };
        let mut ocr = ViewerOcrController::new();
        let region = ViewerOcrRegion::sub_region(0, Rect::new(30.0, 60.0, 300.0, 130.0), 144.0);
        let cancel = CancelToken::new();

        let first = ocr
            .recognize_region(&doc, region, &backend, &cancel)
            .expect("first ocr");
        let second = ocr
            .recognize_region(&doc, region, &backend, &cancel)
            .expect("cached ocr");
        assert_eq!(first, second);
        assert_eq!(backend.calls.load(Ordering::Relaxed), 1);

        ocr.invalidate_page(0);
        let third = ocr
            .recognize_region(&doc, region, &backend, &cancel)
            .expect("recomputed ocr");
        assert_ne!(first.text, third.text);
        assert_eq!(backend.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn media_panel_enforces_explicit_opt_in_before_extracting_payload() {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(400),
                Object::Int(400),
            ],
        );
        edit.insert_page(0, page).expect("insert page");

        let mut looks = Appearances::new(LoaderOptions::default());
        let mut annot = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::Sound,
            Rect::new(20.0, 20.0, 50.0, 50.0),
        )
        .expect("create sound");
        annot.set_contents("Voice Memo");
        annot.set_sound(&Sound {
            rate: 8000.0,
            channels: 1,
            bits: 8,
            encoding: "Raw".to_owned(),
            data: vec![0x11, 0x22, 0x33, 0x44],
        });
        annot.finish(&mut looks).expect("finish sound");

        // Also add a RichMedia annotation with an embedded asset.
        let spec = FileSpec {
            name: "clip.mp4".to_owned(),
            mime_type: Some("video/mp4".to_owned()),
            ..FileSpec::default()
        };
        let fs_ref = edit.embed_file(&spec, b"MP4-TEST-BYTES");
        let mut assets = Dict::new();
        assets.set(
            "Names",
            vec![
                Object::String(PdfString::from_text("clip.mp4")),
                Object::Reference(fs_ref),
            ],
        );
        let mut rm_content = Dict::new();
        rm_content.set("Assets", assets);
        let mut rm_annot = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::RichMedia,
            Rect::new(60.0, 20.0, 200.0, 120.0),
        )
        .expect("create richmedia");
        rm_annot.set_entry("RichMediaContent", Some(Object::from(rm_content)));
        rm_annot.finish(&mut looks).expect("finish richmedia");
        looks.finish(&mut edit).expect("finish looks");

        let file = edit.commit();
        let mut panel = MediaPanel::new();
        panel.refresh(&file, 0);
        assert_eq!(panel.items.len(), 2);
        assert_eq!(panel.items[0].kind, MediaKind::Sound);
        assert_eq!(panel.items[0].consent, MediaConsent::Pending);
        assert_eq!(panel.items[1].kind, MediaKind::RichMedia);
        assert_eq!(panel.items[1].consent, MediaConsent::Pending);

        // Must refuse payload extraction without explicit user consent.
        assert!(panel.extract_playable_payload(&file, 0).is_err());
        assert!(panel.extract_playable_payload(&file, 1).is_err());

        // Deny item 0 -> remains refused.
        panel.deny_playback(0).expect("deny");
        assert!(panel.extract_playable_payload(&file, 0).is_err());

        // Explicitly allow item 1 -> extraction succeeds once and resets to Pending.
        panel.allow_playback(1).expect("allow");
        let payload = panel
            .extract_playable_payload(&file, 1)
            .expect("extract after consent");
        assert_eq!(payload.bytes, b"MP4-TEST-BYTES");
        assert_eq!(panel.items[1].consent, MediaConsent::Pending);
        assert!(panel.extract_playable_payload(&file, 1).is_err());
    }
}
