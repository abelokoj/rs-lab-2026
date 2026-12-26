//! Options, metadata, conformance profiles, output intents, and viewer preferences.

use std::collections::BTreeMap;
use std::fmt;

use rupdf_color::{IccVersion, ProfileModel, ProfileSpec, write_profile};
use rupdf_core::{CancelToken, Diagnostics, Limits};

use crate::syntax::{PdfDate, PdfVersion};

/// A PDF/A conformance level (ISO 19005).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PdfALevel {
    /// PDF/A-1b (ISO 19005-1, PDF 1.4, no transparency, no object streams, ICC v2).
    A1b,
    /// PDF/A-2b (ISO 19005-2, PDF 1.7, transparency and JPEG 2000 allowed).
    A2b,
    /// PDF/A-2u (ISO 19005-2, PDF 1.7, every character mapped to Unicode).
    A2u,
    /// PDF/A-3b (ISO 19005-3, PDF 1.7, arbitrary associated files allowed).
    A3b,
    /// PDF/A-4 (ISO 19005-4, PDF 2.0, Unicode mapping required for text, no embedded files).
    A4,
    /// PDF/A-4f (ISO 19005-4, PDF 2.0, allows embedded files associated via `/AF`).
    A4f,
}

impl PdfALevel {
    /// Returns the numeric part of ISO 19005 (`1`, `2`, `3`, or `4`).
    #[must_use]
    pub const fn part(self) -> u8 {
        match self {
            Self::A1b => 1,
            Self::A2b | Self::A2u => 2,
            Self::A3b => 3,
            Self::A4 | Self::A4f => 4,
        }
    }

    /// Returns the PDF/A conformance letter (`"B"`, `"U"`, or `"F"`), or `None` for plain PDF/A-4.
    #[must_use]
    pub const fn conformance_letter(self) -> Option<&'static str> {
        match self {
            Self::A1b | Self::A2b | Self::A3b => Some("B"),
            Self::A2u => Some("U"),
            Self::A4 => None,
            Self::A4f => Some("F"),
        }
    }

    /// Returns the PDF/A revision year for XMP (`"2020"` for PDF/A-4/4f, `None` for earlier parts).
    #[must_use]
    pub const fn revision(self) -> Option<&'static str> {
        match self {
            Self::A4 | Self::A4f => Some("2020"),
            Self::A1b | Self::A2b | Self::A2u | Self::A3b => None,
        }
    }

    /// Returns the short standard name, such as `"PDF/A-2u"`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::A1b => "PDF/A-1b",
            Self::A2b => "PDF/A-2b",
            Self::A2u => "PDF/A-2u",
            Self::A3b => "PDF/A-3b",
            Self::A4 => "PDF/A-4",
            Self::A4f => "PDF/A-4f",
        }
    }

    /// Returns the PDF version required by this level.
    #[must_use]
    pub const fn pdf_version(self) -> PdfVersion {
        match self {
            Self::A1b => PdfVersion::new(1, 4),
            Self::A2b | Self::A2u | Self::A3b => PdfVersion::new(1, 7),
            Self::A4 | Self::A4f => PdfVersion::new(2, 0),
        }
    }

    /// Returns whether transparency (soft masks, blend modes, alpha < 1) is permitted.
    #[must_use]
    pub const fn allows_transparency(self) -> bool {
        !matches!(self, Self::A1b)
    }

    /// Returns whether every font must provide a Unicode mapping for every glyph.
    #[must_use]
    pub const fn requires_unicode(self) -> bool {
        matches!(self, Self::A2u | Self::A4 | Self::A4f)
    }

    /// Returns whether JPEG 2000 and JBIG2 streams are permitted.
    #[must_use]
    pub const fn allows_jpeg2000(self) -> bool {
        !matches!(self, Self::A1b)
    }

    /// Returns whether object streams and cross-reference streams are permitted.
    #[must_use]
    pub const fn allows_object_streams(self) -> bool {
        !matches!(self, Self::A1b)
    }

    /// Returns the preferred ICC profile version for embedded profiles.
    #[must_use]
    pub const fn icc_version(self) -> IccVersion {
        match self {
            Self::A1b => IccVersion::V2,
            Self::A2b | Self::A2u | Self::A3b | Self::A4 | Self::A4f => IccVersion::V4,
        }
    }
}

impl fmt::Display for PdfALevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A PDF/UA accessibility conformance level (ISO 14289).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PdfUaLevel {
    /// PDF/UA-1 (ISO 14289-1, based on PDF 1.7).
    Ua1,
    /// PDF/UA-2 (ISO 14289-2, based on PDF 2.0).
    Ua2,
}

impl PdfUaLevel {
    /// Returns the numeric part of ISO 14289 (`1` or `2`).
    #[must_use]
    pub const fn part(self) -> u8 {
        match self {
            Self::Ua1 => 1,
            Self::Ua2 => 2,
        }
    }

    /// Returns the PDF/UA revision year for XMP (`"2024"` for PDF/UA-2, `None` for PDF/UA-1).
    #[must_use]
    pub const fn revision(self) -> Option<&'static str> {
        match self {
            Self::Ua1 => None,
            Self::Ua2 => Some("2024"),
        }
    }

    /// Returns the short standard name, such as `"PDF/UA-1"`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ua1 => "PDF/UA-1",
            Self::Ua2 => "PDF/UA-2",
        }
    }

    /// Returns the PDF version required by this level.
    #[must_use]
    pub const fn pdf_version(self) -> PdfVersion {
        match self {
            Self::Ua1 => PdfVersion::new(1, 7),
            Self::Ua2 => PdfVersion::new(2, 0),
        }
    }
}

impl fmt::Display for PdfUaLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Target PDF/A and/or PDF/UA conformance standards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Conformance {
    /// Archival conformance level, if any.
    pub pdf_a: Option<PdfALevel>,
    /// Accessibility conformance level, if any.
    pub pdf_ua: Option<PdfUaLevel>,
}

impl Conformance {
    /// Targets a single PDF/A level.
    #[must_use]
    pub const fn pdf_a(level: PdfALevel) -> Self {
        Self {
            pdf_a: Some(level),
            pdf_ua: None,
        }
    }

    /// Targets a single PDF/UA level.
    #[must_use]
    pub const fn pdf_ua(level: PdfUaLevel) -> Self {
        Self {
            pdf_a: None,
            pdf_ua: Some(level),
        }
    }

    /// Targets both a PDF/A level and a PDF/UA level together.
    #[must_use]
    pub const fn both(pdf_a: PdfALevel, pdf_ua: PdfUaLevel) -> Self {
        Self {
            pdf_a: Some(pdf_a),
            pdf_ua: Some(pdf_ua),
        }
    }

    /// Returns `true` when neither PDF/A nor PDF/UA is requested.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.pdf_a.is_none() && self.pdf_ua.is_none()
    }

    /// Returns the PDF version required by the requested profile, or `None` if incompatible.
    #[must_use]
    pub const fn required_version(self) -> Option<PdfVersion> {
        match (self.pdf_a, self.pdf_ua) {
            (None, None) => Some(PdfVersion::new(1, 7)),
            (Some(a), None) => Some(a.pdf_version()),
            (None, Some(ua)) => Some(ua.pdf_version()),
            (Some(PdfALevel::A1b), Some(PdfUaLevel::Ua1)) => None,
            (Some(PdfALevel::A1b), Some(PdfUaLevel::Ua2)) => None,
            (Some(PdfALevel::A4 | PdfALevel::A4f), Some(PdfUaLevel::Ua1)) => None,
            (Some(PdfALevel::A2b | PdfALevel::A2u | PdfALevel::A3b), Some(PdfUaLevel::Ua2)) => None,
            (Some(a), Some(_)) => Some(a.pdf_version()),
        }
    }

    /// Returns whether transparency is permitted under this conformance target.
    #[must_use]
    pub const fn allows_transparency(self) -> bool {
        match self.pdf_a {
            Some(level) => level.allows_transparency(),
            None => true,
        }
    }

    /// Returns whether every font must provide a complete Unicode mapping.
    #[must_use]
    pub const fn requires_unicode(self) -> bool {
        self.pdf_ua.is_some() || matches!(self.pdf_a, Some(a) if a.requires_unicode())
    }

    /// Returns whether tagged PDF structure is required.
    #[must_use]
    pub const fn requires_structure(self) -> bool {
        self.pdf_ua.is_some()
    }

    /// Returns whether JPEG 2000 and JBIG2 image streams are permitted.
    #[must_use]
    pub const fn allows_jpeg2000(self) -> bool {
        match self.pdf_a {
            Some(level) => level.allows_jpeg2000(),
            None => true,
        }
    }

    /// Returns whether object streams and cross-reference streams are permitted.
    #[must_use]
    pub const fn allows_object_streams(self) -> bool {
        match self.pdf_a {
            Some(level) => level.allows_object_streams(),
            None => true,
        }
    }

    /// Returns the preferred ICC profile version.
    #[must_use]
    pub const fn icc_version(self) -> IccVersion {
        match self.pdf_a {
            Some(level) => level.icc_version(),
            None => IccVersion::V4,
        }
    }
}

impl fmt::Display for Conformance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.pdf_a, self.pdf_ua) {
            (Some(a), Some(ua)) => write!(f, "{a} + {ua}"),
            (Some(a), None) => write!(f, "{a}"),
            (None, Some(ua)) => write!(f, "{ua}"),
            (None, None) => f.write_str("PDF"),
        }
    }
}

/// How [`PdfWriter`](super::PdfWriter) responds when content breaks a requested conformance rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ConformanceMode {
    /// Fail with [`WritePdfError::Conformance`](super::WritePdfError::Conformance) rather than
    /// writing a non-conformant file.
    #[default]
    Strict,
    /// Write the file without claiming the broken conformance standard in XMP, and record every
    /// broken rule in [`PdfWriteOptions::diagnostics`].
    OmitClaimOnFailure,
}

/// How newly encoded color and gray raster images are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ImageCompression {
    /// Lossless `FlateDecode` with PNG predictor when smaller (and CCITT Group 4 for 1-bit).
    #[default]
    Lossless,
    /// Lossy `DCTDecode` (JPEG) for 8-bit gray, RGB, and CMYK images at the given quality (1..=100).
    Jpeg {
        /// JPEG quality from 1 (smallest) to 100 (best).
        quality: u8,
    },
    /// Automatically choose JPEG for larger continuous-tone photos and lossless Flate otherwise.
    Auto {
        /// JPEG quality from 1 to 100 when JPEG is chosen.
        quality: u8,
    },
}

/// An output intent profile embedded in the catalog `/OutputIntents` array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputIntentSpec {
    /// Raw ICC profile bytes.
    pub profile: Vec<u8>,
    /// Output condition identifier, such as `"sRGB IEC61966-2.1"`.
    pub identifier: String,
    /// Optional human-readable description (`/Info`).
    pub info: Option<String>,
    /// Optional registry name (`/RegistryName`), such as `"http://www.color.org"`.
    pub registry: Option<String>,
    /// Output intent subtype (`/S`), typically `"GTS_PDFA1"` or `"GTS_PDFX"`.
    pub subtype: String,
}

impl OutputIntentSpec {
    /// Builds a standard sRGB PDF/A output intent using a generated ICC profile.
    #[must_use]
    pub fn srgb(version: IccVersion) -> Self {
        let profile = write_profile(&ProfileSpec {
            version,
            description: "sRGB IEC61966-2.1",
            model: ProfileModel::srgb(),
        });
        Self {
            profile,
            identifier: "sRGB IEC61966-2.1".to_owned(),
            info: Some("sRGB IEC61966-2.1".to_owned()),
            registry: Some("http://www.color.org".to_owned()),
            subtype: "GTS_PDFA1".to_owned(),
        }
    }
}

/// Whether the document has been trapped for printing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trapped {
    /// Trapping has been applied.
    True,
    /// Trapping has not been applied.
    False,
    /// Trapping status is unknown.
    Unknown,
}

impl Trapped {
    /// Returns the PDF name used in the `/Info` dictionary.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::True => "True",
            Self::False => "False",
            Self::Unknown => "Unknown",
        }
    }

    /// Returns the XMP boolean string, if known.
    #[must_use]
    pub const fn xmp_value(self) -> Option<&'static str> {
        match self {
            Self::True => Some("True"),
            Self::False => Some("False"),
            Self::Unknown => None,
        }
    }
}

/// Document-level metadata written to `/Info`, `/Lang`, and the XMP `/Metadata` stream.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DocumentMetadata {
    /// Document title (`dc:title` / `/Title`).
    pub title: Option<String>,
    /// Document authors (`dc:creator` / `/Author`).
    pub author: Option<String>,
    /// Subject or description (`dc:description` / `/Subject`).
    pub subject: Option<String>,
    /// Comma- or semicolon-separated keywords (`pdf:Keywords` / `/Keywords`).
    pub keywords: Option<String>,
    /// Application that created the original document (`xmp:CreatorTool` / `/Creator`).
    pub creator: Option<String>,
    /// Software that produced the PDF (`pdf:Producer` / `/Producer`).
    pub producer: Option<String>,
    /// Creation timestamp (`xmp:CreateDate` / `/CreationDate`).
    pub created: Option<PdfDate>,
    /// Modification timestamp (`xmp:ModifyDate` / `/ModDate`).
    pub modified: Option<PdfDate>,
    /// Primary natural language as a BCP 47 tag, such as `"en-US"`.
    pub language: Option<String>,
    /// Trapping status.
    pub trapped: Option<Trapped>,
    /// Additional XMP properties keyed by `(namespace_uri, prefix, local_name)`.
    pub custom_xmp: BTreeMap<(String, String, String), String>,
}

/// How pages are arranged in a viewer (`/PageLayout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageLayout {
    /// One page at a time.
    SinglePage,
    /// Continuous single column.
    OneColumn,
    /// Two columns, odd pages on the left.
    TwoColumnLeft,
    /// Two columns, odd pages on the right.
    TwoColumnRight,
    /// Two pages at a time, odd pages on the left.
    TwoPageLeft,
    /// Two pages at a time, odd pages on the right.
    TwoPageRight,
}

impl PageLayout {
    /// Returns the PDF name for `/PageLayout`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::SinglePage => "SinglePage",
            Self::OneColumn => "OneColumn",
            Self::TwoColumnLeft => "TwoColumnLeft",
            Self::TwoColumnRight => "TwoColumnRight",
            Self::TwoPageLeft => "TwoPageLeft",
            Self::TwoPageRight => "TwoPageRight",
        }
    }
}

/// Which panel a viewer opens alongside the document (`/PageMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageMode {
    /// Neither outline nor thumbnails visible.
    UseNone,
    /// Document outline visible.
    UseOutlines,
    /// Thumbnail images visible.
    UseThumbs,
    /// Full-screen mode without window chrome.
    FullScreen,
    /// Optional content group panel visible.
    UseOc,
    /// Attachments panel visible.
    UseAttachments,
}

impl PageMode {
    /// Returns the PDF name for `/PageMode`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::UseNone => "UseNone",
            Self::UseOutlines => "UseOutlines",
            Self::UseThumbs => "UseThumbs",
            Self::FullScreen => "FullScreen",
            Self::UseOc => "UseOC",
            Self::UseAttachments => "UseAttachments",
        }
    }
}

/// Reading order for pages (`/Direction` in `/ViewerPreferences`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadingDirection {
    /// Left to right.
    LeftToRight,
    /// Right to left.
    RightToLeft,
}

impl ReadingDirection {
    /// Returns the PDF name for `/Direction`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::LeftToRight => "L2R",
            Self::RightToLeft => "R2L",
        }
    }
}

/// Print dialog page scaling preference (`/PrintScaling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrintScaling {
    /// Do not scale pages when printing.
    None,
    /// Use the viewer application default.
    AppDefault,
}

impl PrintScaling {
    /// Returns the PDF name for `/PrintScaling`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::AppDefault => "AppDefault",
        }
    }
}

/// Duplex printing preference (`/Duplex`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Duplex {
    /// Single-sided printing.
    Simplex,
    /// Double-sided, flipping on the short edge.
    FlipShortEdge,
    /// Double-sided, flipping on the long edge.
    FlipLongEdge,
}

impl Duplex {
    /// Returns the PDF name for `/Duplex`.
    #[must_use]
    pub const fn pdf_name(self) -> &'static str {
        match self {
            Self::Simplex => "Simplex",
            Self::FlipShortEdge => "DuplexFlipShortEdge",
            Self::FlipLongEdge => "DuplexFlipLongEdge",
        }
    }
}

/// Viewer display and printing preferences (ISO 32000-2, 12.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ViewerPreferences {
    /// Hide the viewer's toolbars when active.
    pub hide_toolbar: bool,
    /// Hide the viewer's menu bar when active.
    pub hide_menubar: bool,
    /// Hide scrollbars and navigation controls.
    pub hide_window_ui: bool,
    /// Resize the viewer window to fit the first page.
    pub fit_window: bool,
    /// Center the viewer window on screen.
    pub center_window: bool,
    /// Show the document title instead of the file name in the title bar.
    pub display_doc_title: bool,
    /// Page mode after exiting full screen.
    pub non_full_screen_page_mode: Option<PageMode>,
    /// Reading direction.
    pub direction: Option<ReadingDirection>,
    /// Print scaling preference.
    pub print_scaling: Option<PrintScaling>,
    /// Duplex handling preference.
    pub duplex: Option<Duplex>,
    /// Initial page layout (`/PageLayout` in the catalog).
    pub page_layout: Option<PageLayout>,
    /// Initial side panel mode (`/PageMode` in the catalog).
    pub page_mode: Option<PageMode>,
}

impl ViewerPreferences {
    /// Returns `true` if no `/ViewerPreferences` dictionary entries are set.
    #[must_use]
    pub const fn is_empty_dict(&self) -> bool {
        !self.hide_toolbar
            && !self.hide_menubar
            && !self.hide_window_ui
            && !self.fit_window
            && !self.center_window
            && !self.display_doc_title
            && self.non_full_screen_page_mode.is_none()
            && self.direction.is_none()
            && self.print_scaling.is_none()
            && self.duplex.is_none()
    }
}

/// Settings controlling how [`PdfWriter`](super::PdfWriter) builds a PDF document.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PdfWriteOptions {
    /// Target PDF version (default 1.7; overridden by [`Self::conformance`] when needed).
    pub version: PdfVersion,
    /// Optional PDF/A and/or PDF/UA conformance target.
    pub conformance: Option<Conformance>,
    /// Behavior when content cannot satisfy [`Self::conformance`].
    pub conformance_mode: ConformanceMode,
    /// Compression policy for newly encoded raster images.
    pub image_compression: ImageCompression,
    /// Store `Image::encoded()` unchanged when compatible with PDF and the conformance target.
    pub pass_through_images: bool,
    /// Subset embedded fonts to only the glyphs actually used in the document.
    pub subset_fonts: bool,
    /// Pack small non-stream objects into object streams when PDF >= 1.5 and allowed.
    pub object_streams: bool,
    /// Guarantee byte-for-byte identical output for identical input.
    pub deterministic: bool,
    /// Embed an XMP `/Metadata` stream even when no conformance profile requires one.
    pub write_xmp: bool,
    /// Output intent profile to embed; auto-populated with sRGB when PDF/A requires one.
    pub output_intent: Option<OutputIntentSpec>,
    /// Document metadata.
    pub metadata: DocumentMetadata,
    /// Viewer preferences.
    pub viewer_preferences: ViewerPreferences,
    /// Memory and complexity limits.
    pub limits: Limits,
    /// Cancellation token.
    pub cancel: CancelToken,
    /// Warnings collected while writing.
    pub diagnostics: Diagnostics,
}

impl Default for PdfWriteOptions {
    fn default() -> Self {
        Self {
            version: PdfVersion::new(1, 7),
            conformance: None,
            conformance_mode: ConformanceMode::Strict,
            image_compression: ImageCompression::Lossless,
            pass_through_images: true,
            subset_fonts: true,
            object_streams: true,
            deterministic: false,
            write_xmp: true,
            output_intent: None,
            metadata: DocumentMetadata::default(),
            viewer_preferences: ViewerPreferences::default(),
            limits: Limits::default(),
            cancel: CancelToken::new(),
            diagnostics: Diagnostics::new(),
        }
    }
}

impl PdfWriteOptions {
    /// Resolves the effective PDF version after applying any conformance requirement.
    ///
    /// Returns `None` if `conformance` combines incompatible standards (such as PDF/A-1b + PDF/UA-2).
    #[must_use]
    pub const fn effective_version(&self) -> Option<PdfVersion> {
        match self.conformance {
            Some(conformance) if !conformance.is_none() => conformance.required_version(),
            _ => Some(self.version),
        }
    }

    /// Returns whether object streams may be used for this write.
    #[must_use]
    pub fn effective_object_streams(&self) -> bool {
        let Some(version) = self.effective_version() else {
            return false;
        };
        let allowed = self
            .conformance
            .is_none_or(Conformance::allows_object_streams);
        self.object_streams && allowed && version >= PdfVersion::new(1, 5)
    }

    /// Returns the ICC profile version to use when synthesizing profiles.
    #[must_use]
    pub fn effective_icc_version(&self) -> IccVersion {
        self.conformance
            .map_or(IccVersion::V4, Conformance::icc_version)
    }
}
