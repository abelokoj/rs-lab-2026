//! Print job pipeline (`E-64`): page range resolution, scaling, duplex, orientation, raster
//! spooling, and headless test/system spooler backends.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rupdf::{Document, RenderConfig};
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, Matrix};
use rupdf_display::{PageParts, Usage};
use rupdf_render::{AlphaChannel, Background, Depth, Pixmap, Samples};

use crate::error::ViewerError;

/// Default print resolution in DPI (`150` balances crispness and spool size; callers may raise to
/// `300` or `600` DPI).
pub const DEFAULT_PRINT_DPI: f32 = 150.0;

/// Default US Letter media width in PDF points (`8.5 in`).
pub const LETTER_WIDTH_PT: f32 = 612.0;

/// Default US Letter media height in PDF points (`11.0 in`).
pub const LETTER_HEIGHT_PT: f32 = 792.0;

/// PWG Raster v2 file sync word (`RaS2`, PWG 5102.4).
const PWG_SYNC_WORD: &[u8; 4] = b"RaS2";

/// Size in bytes of one PWG Raster v2 page header (`PageHeader2`, PWG 5102.4 section 4.3).
const PWG_PAGE_HEADER_BYTES: usize = 1796;

/// Subset of document pages to include in a print job.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum PrintPageRange {
    /// Print every page in the document in order (`0..page_count`).
    #[default]
    All,
    /// Print only a single 0-based page index.
    Current(usize),
    /// Print an explicit ordered list of 0-based page indices.
    Range(Vec<usize>),
}

impl PrintPageRange {
    /// Parses a 1-based user page range specification such as `"1-3, 5, 8-10"` into a
    /// [`PrintPageRange::Range`].
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] if the specification is empty, malformed, or refers
    /// to pages outside `1..=page_count`.
    pub fn parse_spec(spec: &str, page_count: usize) -> Result<Self, ViewerError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            return Ok(Self::All);
        }
        let mut pages = Vec::new();
        for part in trimmed.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            if let Some((start_s, end_s)) = token.split_once('-') {
                let start: usize = start_s.trim().parse().map_err(|_| {
                    ViewerError::InvalidState(format!("invalid page number `{start_s}`"))
                })?;
                let end: usize = end_s.trim().parse().map_err(|_| {
                    ViewerError::InvalidState(format!("invalid page number `{end_s}`"))
                })?;
                if start == 0 || end == 0 || start > end || end > page_count {
                    return Err(ViewerError::InvalidState(format!(
                        "page range {start}-{end} out of bounds for {page_count} pages"
                    )));
                }
                for p1 in start..=end {
                    pages.push(p1 - 1);
                }
            } else {
                let p1: usize = token.parse().map_err(|_| {
                    ViewerError::InvalidState(format!("invalid page number `{token}`"))
                })?;
                if p1 == 0 || p1 > page_count {
                    return Err(ViewerError::InvalidState(format!(
                        "page {p1} out of bounds for {page_count} pages"
                    )));
                }
                pages.push(p1 - 1);
            }
        }
        if pages.is_empty() {
            return Err(ViewerError::InvalidState(
                "page range produced no pages".to_owned(),
            ));
        }
        Ok(Self::Range(pages))
    }

    /// Resolves the ordered 0-based page indices for a document with `page_count` pages.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::InvalidState`] when the document has zero pages or any requested
    /// page index is out of range.
    pub fn resolve(&self, page_count: usize) -> Result<Vec<usize>, ViewerError> {
        if page_count == 0 {
            return Err(ViewerError::InvalidState(
                "cannot print an empty document".to_owned(),
            ));
        }
        match self {
            Self::All => Ok((0..page_count).collect()),
            Self::Current(page) => {
                if *page >= page_count {
                    return Err(ViewerError::InvalidState(format!(
                        "current page {} out of range (count {page_count})",
                        page + 1
                    )));
                }
                Ok(vec![*page])
            }
            Self::Range(pages) => {
                if pages.is_empty() {
                    return Err(ViewerError::InvalidState(
                        "print page range is empty".to_owned(),
                    ));
                }
                for &page in pages {
                    if page >= page_count {
                        return Err(ViewerError::InvalidState(format!(
                            "page {} out of range (count {page_count})",
                            page + 1
                        )));
                    }
                }
                Ok(pages.clone())
            }
        }
    }
}

/// How each page is scaled onto the target print media sheet.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub enum PrintScalingMode {
    /// Uniformly scale up or down to fit inside the target sheet.
    #[default]
    Fit,
    /// Scale down only when the page exceeds the target sheet; smaller pages keep actual size.
    ShrinkToFit,
    /// Print at 100% (`1:1`) physical size.
    ActualSize,
    /// Scale by an explicit percentage (e.g. `50.0` = 50%, `125.0` = 125%).
    CustomPercent(f32),
}

/// Duplex (double-sided) binding edge setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PrintDuplex {
    /// Single-sided printing.
    #[default]
    Simplex,
    /// Double-sided, flipping along the long edge (standard book/report).
    LongEdge,
    /// Double-sided, flipping along the short edge (calendar/notepad).
    ShortEdge,
}

/// Target sheet orientation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PrintOrientation {
    /// Automatically rotate wide pages onto landscape sheets to minimize clipping.
    #[default]
    Auto,
    /// Force portrait sheet orientation.
    Portrait,
    /// Force landscape sheet orientation.
    Landscape,
}

/// Output color policy for printed sheets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PrintColorMode {
    /// Full `sRGB` color output.
    #[default]
    Color,
    /// Device grayscale output.
    Grayscale,
}

/// Multi-copy page ordering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum CollationMode {
    /// Complete copies in sequence (`1, 2, 3, 1, 2, 3`).
    #[default]
    Collated,
    /// Repeat each page before moving to the next (`1, 1, 2, 2, 3, 3`).
    Uncollated,
}

/// Complete configuration for executing a document print job (`E-64`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PrintJobConfig {
    /// Human-readable job title sent to the print spooler.
    pub job_name: String,
    /// Optional OS printer queue name (`None` selects the default printer).
    pub printer_name: Option<String>,
    /// Selected page subset.
    pub page_range: PrintPageRange,
    /// Page-to-sheet scaling policy.
    pub scaling: PrintScalingMode,
    /// Duplex binding mode.
    pub duplex: PrintDuplex,
    /// Sheet orientation policy.
    pub orientation: PrintOrientation,
    /// Color or grayscale rendering.
    pub color_mode: PrintColorMode,
    /// Number of copies (`>= 1`).
    pub copies: u16,
    /// Copy ordering policy.
    pub collation: CollationMode,
    /// Target rasterization resolution in DPI.
    pub dpi: f32,
    /// Portrait sheet width in PDF points (default Letter `612.0`).
    pub media_width_pt: f32,
    /// Portrait sheet height in PDF points (default Letter `792.0`).
    pub media_height_pt: f32,
}

impl Default for PrintJobConfig {
    fn default() -> Self {
        Self {
            job_name: "RuPDF Document".to_owned(),
            printer_name: None,
            page_range: PrintPageRange::All,
            scaling: PrintScalingMode::Fit,
            duplex: PrintDuplex::Simplex,
            orientation: PrintOrientation::Auto,
            color_mode: PrintColorMode::Color,
            copies: 1,
            collation: CollationMode::Collated,
            dpi: DEFAULT_PRINT_DPI,
            media_width_pt: LETTER_WIDTH_PT,
            media_height_pt: LETTER_HEIGHT_PT,
        }
    }
}

impl PrintJobConfig {
    /// Creates a print configuration with standard Letter defaults.
    #[must_use]
    pub fn new(job_name: impl Into<String>) -> Self {
        Self {
            job_name: job_name.into(),
            ..Self::default()
        }
    }
}

/// One rasterized page delivered to a [`PrintSpooler`].
#[derive(Debug, Clone)]
pub struct PrintPageRaster {
    /// 0-based page index in the source document.
    pub page_index: usize,
    /// 0-based copy index (`0..copies`).
    pub copy_index: u16,
    /// Width of [`Self::pixels_rgba8`] in pixels.
    pub width: u32,
    /// Height of [`Self::pixels_rgba8`] in pixels.
    pub height: u32,
    /// Effective print DPI.
    pub dpi: f32,
    /// Effective scale factor applied relative to 100% document points.
    pub scale_factor: f32,
    /// Whether the sheet was oriented landscape.
    pub landscape: bool,
    /// Tightly packed RGBA8 pixel buffer (`width * height * 4` bytes).
    pub pixels_rgba8: Vec<u8>,
}

impl PrintPageRaster {
    /// Encodes this page into a PWG Raster v2 page header (1796 bytes) followed by `PackBits`-free
    /// uncompressed 24-bit `sRGB` scanline packets suitable for streaming to `CUPS` / IPP
    /// Everywhere printers.
    #[must_use]
    pub fn encode_pwg_page(&self, duplex: PrintDuplex) -> Vec<u8> {
        let mut header = [0_u8; PWG_PAGE_HEADER_BYTES];
        let pwg_tag = b"PwgRaster";
        header[0..pwg_tag.len()].copy_from_slice(pwg_tag);
        // Duplex flag at offset 272 (4 bytes big-endian) and tumble at offset 368.
        let duplex_u32: u32 = u32::from(duplex != PrintDuplex::Simplex);
        header[272..276].copy_from_slice(&duplex_u32.to_be_bytes());
        let tumble_u32: u32 = u32::from(duplex == PrintDuplex::ShortEdge);
        header[368..372].copy_from_slice(&tumble_u32.to_be_bytes());
        // HWResolution X/Y at offsets 276..284 (DPI).
        let dpi_u32 = self.dpi.round().clamp(72.0, 2400.0) as u32;
        header[276..280].copy_from_slice(&dpi_u32.to_be_bytes());
        header[280..284].copy_from_slice(&dpi_u32.to_be_bytes());
        // Width / Height / BitsPerColor / BitsPerPixel / BytesPerLine / ColorOrder / ColorSpace.
        let bpl = self.width.saturating_mul(3);
        header[372..376].copy_from_slice(&self.width.to_be_bytes());
        header[376..380].copy_from_slice(&self.height.to_be_bytes());
        header[384..388].copy_from_slice(&8_u32.to_be_bytes()); // BitsPerColor = 8
        header[388..392].copy_from_slice(&24_u32.to_be_bytes()); // BitsPerPixel = 24
        header[392..396].copy_from_slice(&bpl.to_be_bytes());
        header[396..400].copy_from_slice(&0_u32.to_be_bytes()); // Chunky RGB
        header[400..404].copy_from_slice(&19_u32.to_be_bytes()); // PWG sRGB = 19
        header[420..424].copy_from_slice(&3_u32.to_be_bytes()); // NumColors = 3

        let mut out = Vec::with_capacity(
            PWG_PAGE_HEADER_BYTES + (self.width as usize) * (self.height as usize) * 3,
        );
        out.extend_from_slice(&header);
        // Emit RGB24 rows (stripping alpha channel).
        for px in self.pixels_rgba8.as_chunks::<4>().0 {
            out.push(px[0]);
            out.push(px[1]);
            out.push(px[2]);
        }
        out
    }
}

/// Summary returned upon completing [`execute_print_job`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintJobSummary {
    /// Spooler-assigned job identifier.
    pub job_id: String,
    /// Human-readable job title.
    pub job_name: String,
    /// Total rendered page impressions submitted (pages * copies).
    pub pages_printed: usize,
    /// Number of copies requested.
    pub copies: u16,
    /// Effective duplex setting.
    pub duplex: PrintDuplex,
    /// Total bytes accepted by the spooler.
    pub bytes_spooled: usize,
}

/// Pluggable thread-safe backend that receives rasterized print pages (`E-64`).
pub trait PrintSpooler: Send + Sync {
    /// Starts a new print job and returns its spooler job identifier.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the spooler cannot initialize the job.
    fn begin_job(&self, config: &PrintJobConfig, total_pages: usize)
    -> Result<String, ViewerError>;

    /// Submits one rasterized page to `job_id`, returning the number of spooled bytes written.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if the job is unknown or spooling fails.
    fn submit_page(&self, job_id: &str, page: &PrintPageRaster) -> Result<usize, ViewerError>;

    /// Completes `job_id` and returns the total spooled byte count.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError`] if finalizing or flushing the job fails.
    fn finish_job(&self, job_id: &str) -> Result<usize, ViewerError>;

    /// Aborts an in-flight print job (for example after cooperative cancellation).
    fn cancel_job(&self, job_id: &str);
}

/// One job recorded inside [`MemorySpooler`] for headless testing and inspection.
#[derive(Debug, Clone)]
pub struct RecordedPrintJob {
    /// Assigned job identifier.
    pub job_id: String,
    /// Job configuration passed to [`PrintSpooler::begin_job`].
    pub config: PrintJobConfig,
    /// Every rasterized page submitted to this job in submission order.
    pub pages: Vec<PrintPageRaster>,
    /// Whether [`PrintSpooler::finish_job`] completed cleanly.
    pub finished: bool,
    /// Whether [`PrintSpooler::cancel_job`] was called.
    pub cancelled: bool,
    /// Total raster bytes received.
    pub total_bytes: usize,
}

/// Headless in-memory [`PrintSpooler`] recording every rendered page for automated tests.
#[derive(Debug, Default)]
pub struct MemorySpooler {
    next_id: AtomicU64,
    jobs: Mutex<Vec<RecordedPrintJob>>,
}

impl MemorySpooler {
    /// Creates an empty in-memory print spooler.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of every recorded print job.
    #[must_use]
    pub fn jobs(&self) -> Vec<RecordedPrintJob> {
        self.jobs
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Returns the total number of pages recorded across all jobs.
    #[must_use]
    pub fn total_pages(&self) -> usize {
        self.jobs
            .lock()
            .map_or(0, |guard| guard.iter().map(|j| j.pages.len()).sum())
    }

    /// Clears all recorded jobs.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.jobs.lock() {
            guard.clear();
        }
    }
}

impl PrintSpooler for MemorySpooler {
    fn begin_job(
        &self,
        config: &PrintJobConfig,
        _total_pages: usize,
    ) -> Result<String, ViewerError> {
        let id = format!(
            "mem-job-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| ViewerError::InvalidState("memory spooler lock poisoned".to_owned()))?;
        guard.push(RecordedPrintJob {
            job_id: id.clone(),
            config: config.clone(),
            pages: Vec::new(),
            finished: false,
            cancelled: false,
            total_bytes: 0,
        });
        Ok(id)
    }

    fn submit_page(&self, job_id: &str, page: &PrintPageRaster) -> Result<usize, ViewerError> {
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| ViewerError::InvalidState("memory spooler lock poisoned".to_owned()))?;
        let job = guard
            .iter_mut()
            .find(|j| j.job_id == job_id)
            .ok_or_else(|| ViewerError::InvalidState(format!("unknown print job `{job_id}`")))?;
        let bytes = page.pixels_rgba8.len();
        job.total_bytes = job.total_bytes.saturating_add(bytes);
        job.pages.push(page.clone());
        Ok(bytes)
    }

    fn finish_job(&self, job_id: &str) -> Result<usize, ViewerError> {
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| ViewerError::InvalidState("memory spooler lock poisoned".to_owned()))?;
        let job = guard
            .iter_mut()
            .find(|j| j.job_id == job_id)
            .ok_or_else(|| ViewerError::InvalidState(format!("unknown print job `{job_id}`")))?;
        job.finished = true;
        Ok(job.total_bytes)
    }

    fn cancel_job(&self, job_id: &str) {
        if let Ok(mut guard) = self.jobs.lock()
            && let Some(job) = guard.iter_mut().find(|j| j.job_id == job_id)
        {
            job.cancelled = true;
        }
    }
}

#[derive(Debug, Clone)]
struct SpoolJobBuffer {
    config: PrintJobConfig,
    pwg_bytes: Vec<u8>,
}

type CompletedSpoolJob = (String, Vec<u8>, Option<PathBuf>);

/// Non-blocking OS print spooler preparing PWG Raster (`RaS2`) spool files and `CUPS`/`lp`
/// command arguments without stalling the UI thread.
#[derive(Debug)]
pub struct SystemCommandSpooler {
    next_id: AtomicU64,
    spool_dir: Option<PathBuf>,
    in_flight: Mutex<HashMap<String, SpoolJobBuffer>>,
    last_completed: Mutex<Option<CompletedSpoolJob>>,
}

impl Default for SystemCommandSpooler {
    fn default() -> Self {
        Self::in_memory_staging()
    }
}

impl SystemCommandSpooler {
    /// Creates a spooler that prepares PWG Raster spool bytes in memory (no filesystem writes).
    #[must_use]
    pub fn in_memory_staging() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            spool_dir: None,
            in_flight: Mutex::new(HashMap::new()),
            last_completed: Mutex::new(None),
        }
    }

    /// Creates a spooler that writes finished PWG Raster spool files into `spool_dir`.
    #[must_use]
    pub fn with_spool_dir(spool_dir: impl Into<PathBuf>) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            spool_dir: Some(spool_dir.into()),
            in_flight: Mutex::new(HashMap::new()),
            last_completed: Mutex::new(None),
        }
    }

    /// Returns the raw PWG Raster bytes produced by the most recently finished job, if any.
    #[must_use]
    pub fn last_spooled_bytes(&self) -> Option<Vec<u8>> {
        self.last_completed
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|(_, bytes, _)| bytes.clone()))
    }

    /// Returns the written spool file path of the most recently finished job, if a spool directory
    /// was configured.
    #[must_use]
    pub fn last_spool_path(&self) -> Option<PathBuf> {
        self.last_completed
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|(_, _, path)| path.clone()))
    }

    /// Builds sanitized `CUPS` `lp` command arguments for dispatching a staged PWG/PDF spool file
    /// to an OS print queue.
    #[must_use]
    pub fn build_cups_args(config: &PrintJobConfig, spool_path: &Path) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(printer) = &config.printer_name
            && !printer.trim().is_empty()
        {
            args.push("-d".to_owned());
            args.push(printer.trim().to_owned());
        }
        args.push("-t".to_owned());
        args.push(config.job_name.clone());
        args.push("-n".to_owned());
        args.push(config.copies.max(1).to_string());
        let sides = match config.duplex {
            PrintDuplex::Simplex => "one-sided",
            PrintDuplex::LongEdge => "two-sided-long-edge",
            PrintDuplex::ShortEdge => "two-sided-short-edge",
        };
        args.push("-o".to_owned());
        args.push(format!("sides={sides}"));
        args.push("-o".to_owned());
        args.push("document-format=image/pwg-raster".to_owned());
        args.push("--".to_owned());
        args.push(spool_path.display().to_string());
        args
    }
}

impl PrintSpooler for SystemCommandSpooler {
    fn begin_job(
        &self,
        config: &PrintJobConfig,
        _total_pages: usize,
    ) -> Result<String, ViewerError> {
        let id = format!(
            "sys-job-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let mut pwg_bytes = Vec::with_capacity(PWG_SYNC_WORD.len());
        pwg_bytes.extend_from_slice(PWG_SYNC_WORD);
        let mut guard = self
            .in_flight
            .lock()
            .map_err(|_| ViewerError::InvalidState("system spooler lock poisoned".to_owned()))?;
        guard.insert(
            id.clone(),
            SpoolJobBuffer {
                config: config.clone(),
                pwg_bytes,
            },
        );
        Ok(id)
    }

    fn submit_page(&self, job_id: &str, page: &PrintPageRaster) -> Result<usize, ViewerError> {
        let mut guard = self
            .in_flight
            .lock()
            .map_err(|_| ViewerError::InvalidState("system spooler lock poisoned".to_owned()))?;
        let job = guard
            .get_mut(job_id)
            .ok_or_else(|| ViewerError::InvalidState(format!("unknown print job `{job_id}`")))?;
        let encoded = page.encode_pwg_page(job.config.duplex);
        let len = encoded.len();
        job.pwg_bytes.extend_from_slice(&encoded);
        Ok(len)
    }

    fn finish_job(&self, job_id: &str) -> Result<usize, ViewerError> {
        let job = {
            let mut guard = self.in_flight.lock().map_err(|_| {
                ViewerError::InvalidState("system spooler lock poisoned".to_owned())
            })?;
            guard
                .remove(job_id)
                .ok_or_else(|| ViewerError::InvalidState(format!("unknown print job `{job_id}`")))?
        };
        let total = job.pwg_bytes.len();
        let written_path = if let Some(dir) = &self.spool_dir {
            fs::create_dir_all(dir)?;
            let path = dir.join(format!("{job_id}.pwg"));
            fs::write(&path, &job.pwg_bytes)?;
            Some(path)
        } else {
            None
        };
        if let Ok(mut done) = self.last_completed.lock() {
            *done = Some((job_id.to_owned(), job.pwg_bytes, written_path));
        }
        Ok(total)
    }

    fn cancel_job(&self, job_id: &str) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(job_id);
        }
    }
}

/// Renders selected pages of `doc` according to `config` and streams them into `spooler`,
/// honoring cooperative cancellation via `cancel`.
///
/// # Errors
///
/// Returns [`ViewerError`] if `config` is invalid, rendering fails, `cancel` is triggered, or the
/// spooler rejects the job.
pub fn execute_print_job(
    doc: &Document,
    config: &PrintJobConfig,
    spooler: &dyn PrintSpooler,
    cancel: &CancelToken,
) -> Result<PrintJobSummary, ViewerError> {
    cancel.check()?;
    if !config.dpi.is_finite() || config.dpi <= 0.0 {
        return Err(ViewerError::InvalidState(
            "print DPI must be a positive finite value".to_owned(),
        ));
    }
    if config.copies == 0 {
        return Err(ViewerError::InvalidState(
            "print copy count must be at least 1".to_owned(),
        ));
    }
    let pages = config.page_range.resolve(doc.page_count())?;
    let total_impressions = pages.len().saturating_mul(usize::from(config.copies));
    let job_id = spooler.begin_job(config, total_impressions)?;

    // Build impression schedule respecting collation mode.
    let mut schedule: Vec<(usize, u16)> = Vec::with_capacity(total_impressions);
    match config.collation {
        CollationMode::Collated => {
            for copy_idx in 0..config.copies {
                for &page_idx in &pages {
                    schedule.push((page_idx, copy_idx));
                }
            }
        }
        CollationMode::Uncollated => {
            for &page_idx in &pages {
                for copy_idx in 0..config.copies {
                    schedule.push((page_idx, copy_idx));
                }
            }
        }
    }

    let mut pages_printed = 0_usize;
    let mut rendered_cache: HashMap<usize, PrintPageRaster> = HashMap::new();

    for (page_idx, copy_idx) in schedule {
        if cancel.is_cancelled() {
            spooler.cancel_job(&job_id);
            return Err(ViewerError::Cancelled);
        }
        let base_raster = if let Some(cached) = rendered_cache.get(&page_idx) {
            cached.clone()
        } else {
            let raster = match render_print_page(doc, page_idx, config, cancel) {
                Ok(r) => r,
                Err(err) => {
                    spooler.cancel_job(&job_id);
                    return Err(err);
                }
            };
            rendered_cache.insert(page_idx, raster.clone());
            raster
        };
        let mut impression = base_raster;
        impression.copy_index = copy_idx;
        if let Err(err) = spooler.submit_page(&job_id, &impression) {
            spooler.cancel_job(&job_id);
            return Err(err);
        }
        pages_printed += 1;
    }

    let bytes_spooled = spooler.finish_job(&job_id)?;
    Ok(PrintJobSummary {
        job_id,
        job_name: config.job_name.clone(),
        pages_printed,
        copies: config.copies,
        duplex: config.duplex,
        bytes_spooled,
    })
}

fn render_print_page(
    doc: &Document,
    page_index: usize,
    config: &PrintJobConfig,
    cancel: &CancelToken,
) -> Result<PrintPageRaster, ViewerError> {
    let page = doc.page(page_index)?;
    let bounds = page.bounds();
    let page_w = bounds.width().max(1.0);
    let page_h = bounds.height().max(1.0);

    let landscape = match config.orientation {
        PrintOrientation::Auto => page_w > page_h,
        PrintOrientation::Portrait => false,
        PrintOrientation::Landscape => true,
    };

    let (sheet_w, sheet_h) = if landscape {
        (
            config.media_width_pt.max(config.media_height_pt).max(1.0),
            config.media_width_pt.min(config.media_height_pt).max(1.0),
        )
    } else {
        (
            config.media_width_pt.min(config.media_height_pt).max(1.0),
            config.media_width_pt.max(config.media_height_pt).max(1.0),
        )
    };

    let scale_factor = match config.scaling {
        PrintScalingMode::Fit => (sheet_w / page_w).min(sheet_h / page_h),
        PrintScalingMode::ShrinkToFit => (sheet_w / page_w).min(sheet_h / page_h).min(1.0),
        PrintScalingMode::ActualSize => 1.0,
        PrintScalingMode::CustomPercent(pct) => {
            if pct.is_finite() && pct > 0.0 {
                (pct / 100.0).clamp(0.05, 10.0)
            } else {
                1.0
            }
        }
    };

    let effective_dpi = (config.dpi * scale_factor).clamp(18.0, 1200.0);
    let px_scale = effective_dpi / 72.0;
    let transform = Matrix::scale(px_scale, px_scale);
    let color_space = match config.color_mode {
        PrintColorMode::Color => ColorSpace::device_rgb(),
        PrintColorMode::Grayscale => ColorSpace::device_gray(),
    };

    let render_cfg = RenderConfig::for_dpi(effective_dpi)
        .with_transform(transform)
        .with_color_space(color_space)
        .with_alpha(AlphaChannel::None)
        .with_background(Background::Paper)
        .with_depth(Depth::Eight)
        .with_parts(PageParts::All)
        .with_usage(Usage::Print)
        .with_cancel(cancel.clone());

    let pixmap = page.render(&render_cfg)?;
    let pixels_rgba8 = pixmap_to_rgba8(&pixmap);

    Ok(PrintPageRaster {
        page_index,
        copy_index: 0,
        width: pixmap.width(),
        height: pixmap.height(),
        dpi: config.dpi,
        scale_factor,
        landscape,
        pixels_rgba8,
    })
}

fn pixmap_to_rgba8(pixmap: &Pixmap) -> Vec<u8> {
    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    let area = pixmap.area();
    let channels = pixmap.channels();
    let has_alpha = pixmap.has_alpha();
    let mut out = vec![255_u8; width.saturating_mul(height).saturating_mul(4)];
    let Samples::Eight(_) = pixmap.samples() else {
        return out;
    };
    for row_idx in 0..height {
        let y = area.y0 + row_idx as i32;
        let Some(src_row) = pixmap.row_8(y) else {
            continue;
        };
        let dst_row = &mut out[row_idx * width * 4..(row_idx + 1) * width * 4];
        for (x, dst_px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let base = x * channels;
            let (r, g, b, a) = match (channels, has_alpha) {
                (1, false) => {
                    let g = src_row.get(base).copied().unwrap_or(255);
                    (g, g, g, 255)
                }
                (2, true) => {
                    let g = src_row.get(base).copied().unwrap_or(255);
                    let a = src_row.get(base + 1).copied().unwrap_or(255);
                    (g, g, g, a)
                }
                (3, false) => (
                    src_row.get(base).copied().unwrap_or(255),
                    src_row.get(base + 1).copied().unwrap_or(255),
                    src_row.get(base + 2).copied().unwrap_or(255),
                    255,
                ),
                (c, true) if c >= 4 => (
                    src_row.get(base).copied().unwrap_or(255),
                    src_row.get(base + 1).copied().unwrap_or(255),
                    src_row.get(base + 2).copied().unwrap_or(255),
                    src_row.get(base + c - 1).copied().unwrap_or(255),
                ),
                _ => (
                    src_row.get(base).copied().unwrap_or(255),
                    src_row.get(base + 1).copied().unwrap_or(255),
                    src_row.get(base + 2).copied().unwrap_or(255),
                    255,
                ),
            };
            dst_px[0] = r;
            dst_px[1] = g;
            dst_px[2] = b;
            dst_px[3] = a;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use rupdf::OpenOptions;
    use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, Object};

    use super::*;

    fn sample_doc(pages: usize) -> Document {
        let mut edit = Edit::new(&PdfFile::empty());
        for idx in 0..pages {
            let mut page = Dict::new();
            page.set(
                "MediaBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(200),
                    Object::Int(300),
                ],
            );
            edit.insert_page(idx, page).expect("insert page");
        }
        Document::from_pdf_file(edit.commit(), &OpenOptions::default())
    }

    #[test]
    fn page_range_spec_parsing_and_print_execution_work() {
        let range = PrintPageRange::parse_spec("1-2, 4", 5).expect("parse range");
        assert_eq!(range.resolve(5).expect("resolve"), vec![0, 1, 3]);
        assert!(PrintPageRange::parse_spec("6", 5).is_err());

        let doc = sample_doc(3);
        let spooler = MemorySpooler::new();
        let mut cfg = PrintJobConfig::new("Unit Test Job");
        cfg.page_range = PrintPageRange::Range(vec![0, 2]);
        cfg.duplex = PrintDuplex::LongEdge;
        cfg.copies = 2;
        cfg.dpi = 72.0;

        let summary =
            execute_print_job(&doc, &cfg, &spooler, &CancelToken::new()).expect("execute print");
        assert_eq!(summary.pages_printed, 4);
        assert_eq!(summary.duplex, PrintDuplex::LongEdge);
        assert_eq!(spooler.total_pages(), 4);
        let jobs = spooler.jobs();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].finished);
        assert!(!jobs[0].cancelled);
    }

    #[test]
    fn system_command_spooler_emits_pwg_raster_header_and_cups_args() {
        let doc = sample_doc(1);
        let spooler = SystemCommandSpooler::in_memory_staging();
        let mut cfg = PrintJobConfig::new("Report");
        cfg.printer_name = Some("OfficeLaser".to_owned());
        cfg.duplex = PrintDuplex::ShortEdge;
        cfg.dpi = 72.0;
        let summary = execute_print_job(&doc, &cfg, &spooler, &CancelToken::new()).expect("print");
        assert_eq!(summary.pages_printed, 1);

        let bytes = spooler.last_spooled_bytes().expect("pwg bytes");
        assert!(bytes.starts_with(b"RaS2PwgRaster"));
        assert!(bytes.len() > PWG_PAGE_HEADER_BYTES + 4);

        let args = SystemCommandSpooler::build_cups_args(&cfg, Path::new("job.pwg"));
        assert!(args.contains(&"OfficeLaser".to_owned()));
        assert!(args.contains(&"sides=two-sided-short-edge".to_owned()));
    }
}
