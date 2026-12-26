//! Extended `PDF/A`, `WTPDF`, and `PDF/X` conformance validation and `PDF/X` preparation
//! (ISO 19005-1..4, ISO 15930-1/6/7, `WTPDF` 1.0 / ISO 32000-2).
//!
//! - [`ExtendedProfile`] and [`check_extended_conformance`] validate `PDF/A` level `a`/`u`/`e`/`f`
//!   profiles, Well-Tagged PDF (`WTPDF` 1.0 Accessibility and Reuse), and `PDF/X-1a`, `PDF/X-3`,
//!   and `PDF/X-4`.
//! - [`PdfXLevel`], [`PdfXOptions`], and [`prepare_pdfx`] prepare an existing [`File`] for
//!   `PDF/X-1a`, `PDF/X-3`, or `PDF/X-4` output by embedding `GTS_PDFX` `/OutputIntents`,
//!   `/Trapped`, `/TrimBox`, and `pdfxid:GTS_PDFXVersion` `XMP` metadata, then validating color
//!   spaces and transparency rules.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_codec::encode_flate;
use rupdf_color::{IccProfile, IccSpace, IccVersion, ProfileModel, ProfileSpec, write_profile};
use rupdf_display::StructureRole;

use super::conformance::{ConformanceReport, ConformanceViolation, check_conformance};
use super::error::WritePdfError;
use super::options::{Conformance, PdfALevel, Trapped};
use super::xmp::XmpPacket;
use crate::content::{Operation, OperationParser};
use crate::syntax::write::{WriteMode, WriteOptions, write as write_pdf_bytes};
use crate::syntax::{
    Dict, Edit, File, ObjRef, Object, OpenOptions, PdfString, PdfVersion, Stream, read_name_tree,
};

/// Maximum indirect objects walked while validating extended conformance rules.
const MAX_WALK: usize = 100_000;

/// Compression level for newly embedded `ICC` profile streams.
const FLATE_LEVEL: u8 = 6;

/// `XMP` namespace URI for `PDF/X` identification (`pdfxid`).
const NS_PDFX_ID: &str = "http://www.npes.org/pdfx/ns/id/";

/// `XMP` namespace URI for legacy `PDF/X` properties (`pdfx`).
const NS_PDFX: &str = "http://ns.adobe.com/pdfx/1.3/";

/// Extended archival, accessibility, reuse, and prepress conformance profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ExtendedProfile {
    /// `PDF/A-1a` (ISO 19005-1 level A: archival PDF 1.4 with full tagging and Unicode).
    PdfA1a,
    /// `PDF/A-2a` (ISO 19005-2 level A: archival PDF 1.7 with full tagging and Unicode).
    PdfA2a,
    /// `PDF/A-3a` (ISO 19005-3 level A: archival PDF 1.7 with associated files, tagging, Unicode).
    PdfA3a,
    /// `PDF/A-3u` (ISO 19005-3 level U: archival PDF 1.7 with associated files and Unicode).
    PdfA3u,
    /// `PDF/A-4e` (ISO 19005-4 engineering profile: PDF 2.0 with 3D / `RichMedia` support).
    PdfA4e,
    /// `PDF/A-4f` (ISO 19005-4 embedded files profile: PDF 2.0 with `/AF` attachments).
    PdfA4f,
    /// Well-Tagged PDF 1.0 (`WTPDF`) Accessibility profile (ISO 32000-2 / PDF 2.0).
    WtpdfAccessibility,
    /// Well-Tagged PDF 1.0 (`WTPDF`) Reuse profile (ISO 32000-2 / PDF 2.0).
    WtpdfReuse,
    /// `PDF/X-1a:2001` (ISO 15930-1: `CMYK`/spot only, no transparency).
    PdfX1a,
    /// `PDF/X-3:2002` (ISO 15930-6: color-managed `RGB`/`Lab`/`CMYK`, no transparency).
    PdfX3,
    /// `PDF/X-4` (ISO 15930-7: color-managed with transparency and layers allowed).
    PdfX4,
}

impl ExtendedProfile {
    /// Returns the human-readable standard identifier for this profile.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::PdfA1a => "PDF/A-1a",
            Self::PdfA2a => "PDF/A-2a",
            Self::PdfA3a => "PDF/A-3a",
            Self::PdfA3u => "PDF/A-3u",
            Self::PdfA4e => "PDF/A-4e",
            Self::PdfA4f => "PDF/A-4f",
            Self::WtpdfAccessibility => "WTPDF-1.0-Accessibility",
            Self::WtpdfReuse => "WTPDF-1.0-Reuse",
            Self::PdfX1a => "PDF/X-1a",
            Self::PdfX3 => "PDF/X-3",
            Self::PdfX4 => "PDF/X-4",
        }
    }
}

impl fmt::Display for ExtendedProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Target `PDF/X` prepress conformance level (ISO 15930).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PdfXLevel {
    /// `PDF/X-1a:2001` (`CMYK`/gray/spot only, no transparency, PDF 1.3/1.4).
    X1a,
    /// `PDF/X-3:2002` (calibrated color allowed, no uncalibrated `DeviceRGB`, no transparency).
    X3,
    /// `PDF/X-4` (calibrated color and transparency allowed, PDF 1.6+).
    #[default]
    X4,
}

impl PdfXLevel {
    /// Returns the canonical `GTS_PDFXVersion` string for `/Info` and `XMP`.
    #[must_use]
    pub const fn pdfx_version_string(self) -> &'static str {
        match self {
            Self::X1a => "PDF/X-1:2001",
            Self::X3 => "PDF/X-3:2002",
            Self::X4 => "PDF/X-4",
        }
    }

    /// Returns the optional `GTS_PDFXConformance` string used by `PDF/X-1a` and `PDF/X-3`.
    #[must_use]
    pub const fn pdfx_conformance_string(self) -> Option<&'static str> {
        match self {
            Self::X1a => Some("PDF/X-1a:2001"),
            Self::X3 => Some("PDF/X-3:2002"),
            Self::X4 => None,
        }
    }

    /// Returns the corresponding [`ExtendedProfile`].
    #[must_use]
    pub const fn extended_profile(self) -> ExtendedProfile {
        match self {
            Self::X1a => ExtendedProfile::PdfX1a,
            Self::X3 => ExtendedProfile::PdfX3,
            Self::X4 => ExtendedProfile::PdfX4,
        }
    }

    /// Returns the short standard label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        self.extended_profile().label()
    }
}

impl fmt::Display for PdfXLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Configuration for preparing a document for `PDF/X` output via [`prepare_pdfx`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PdfXOptions {
    /// Target `PDF/X` standard (`X1a`, `X3`, or `X4`).
    pub level: PdfXLevel,
    /// Output condition identifier written to `/OutputConditionIdentifier` (for example
    /// `"CGATS TR 001"` or `"FOGRA39"`).
    pub output_condition_identifier: String,
    /// Characterized printing condition registry URI (for example `"http://www.color.org"`).
    pub registry_name: String,
    /// Optional raw `ICC` profile bytes for `/DestOutputProfile`. When `None`, a built-in `CMYK`
    /// `ICC` profile is generated automatically.
    pub icc_profile: Option<Vec<u8>>,
    /// Trapping flag written to `/Info /Trapped` and `XMP` `pdf:Trapped`. Must be
    /// [`Trapped::True`] or [`Trapped::False`].
    pub trapped: Trapped,
    /// Optional human-readable `/OutputCondition` text.
    pub output_condition: Option<String>,
    /// Optional `/Info` description inside the `/OutputIntents` dictionary.
    pub info: Option<String>,
}

impl PdfXOptions {
    /// Creates default `PDF/X` preparation options for `level`.
    #[must_use]
    pub fn new(level: PdfXLevel) -> Self {
        Self {
            level,
            output_condition_identifier: "CGATS TR 001".to_owned(),
            registry_name: "http://www.color.org".to_owned(),
            icc_profile: None,
            trapped: Trapped::False,
            output_condition: Some("SWOP (Coated) CMYK".to_owned()),
            info: Some("CGATS TR 001 (SWOP)".to_owned()),
        }
    }
}

impl Default for PdfXOptions {
    fn default() -> Self {
        Self::new(PdfXLevel::X4)
    }
}

/// Inspects `file` against an [`ExtendedProfile`] and returns a detailed [`ConformanceReport`].
#[must_use]
pub fn check_extended_conformance(file: &File, profile: ExtendedProfile) -> ConformanceReport {
    match profile {
        ExtendedProfile::PdfA1a => {
            check_pdfa_extended(file, profile, PdfALevel::A1b, 1, "A", true, true)
        }
        ExtendedProfile::PdfA2a => {
            check_pdfa_extended(file, profile, PdfALevel::A2u, 2, "A", true, true)
        }
        ExtendedProfile::PdfA3a => {
            check_pdfa_extended(file, profile, PdfALevel::A3b, 3, "A", true, true)
        }
        ExtendedProfile::PdfA3u => {
            check_pdfa_extended(file, profile, PdfALevel::A3b, 3, "U", false, true)
        }
        ExtendedProfile::PdfA4e => check_pdfa4e(file),
        ExtendedProfile::PdfA4f => check_conformance(file, Conformance::pdf_a(PdfALevel::A4f)),
        ExtendedProfile::WtpdfAccessibility => check_wtpdf(file, profile, WtpdfGoal::Accessibility),
        ExtendedProfile::WtpdfReuse => check_wtpdf(file, profile, WtpdfGoal::Reuse),
        ExtendedProfile::PdfX1a => check_pdfx_file(file, PdfXLevel::X1a),
        ExtendedProfile::PdfX3 => check_pdfx_file(file, PdfXLevel::X3),
        ExtendedProfile::PdfX4 => check_pdfx_file(file, PdfXLevel::X4),
    }
}

/// Prepares `file` for `PDF/X-1a`, `PDF/X-3`, or `PDF/X-4` output and validates color spaces,
/// transparency, boxes, trapping, and output intent rules.
///
/// Writes:
/// - `GTS_PDFX` `/OutputIntents` with an embedded `/DestOutputProfile` `ICC` stream,
/// - `/Info` `/GTS_PDFXVersion` (and `/GTS_PDFXConformance` for `X1a`/`X3`), `/Trapped`, and `/Title`,
/// - `/TrimBox` on every page lacking both `/TrimBox` and `/ArtBox`,
/// - trailer `/ID` when absent,
/// - uncompressed `XMP` `/Metadata` stream carrying `pdfxid:GTS_PDFXVersion` and `pdf:Trapped`.
///
/// # Errors
///
/// Returns [`WritePdfError::InvalidOption`] if `options.trapped` is [`Trapped::Unknown`] or
/// `options.output_condition_identifier` is empty, [`WritePdfError::Color`] if a caller-supplied
/// `ICC` profile is invalid, [`WritePdfError::InvalidInput`] if `X1a` is given a non-`CMYK`
/// profile, or [`WritePdfError::Conformance`] if the document violates `PDF/X` color space,
/// transparency, encryption, or font-embedding rules.
pub fn prepare_pdfx(file: &File, options: &PdfXOptions) -> Result<File, WritePdfError> {
    if options.trapped == Trapped::Unknown {
        return Err(WritePdfError::InvalidOption(
            "PDF/X requires /Trapped to be True or False, not Unknown",
        ));
    }
    if options.output_condition_identifier.trim().is_empty() {
        return Err(WritePdfError::InvalidOption(
            "PDF/X requires a non-empty OutputConditionIdentifier",
        ));
    }

    let icc_version = match options.level {
        PdfXLevel::X1a | PdfXLevel::X3 => IccVersion::V2,
        PdfXLevel::X4 => IccVersion::V4,
    };
    let icc_bytes = match &options.icc_profile {
        Some(bytes) => bytes.clone(),
        None => write_profile(&ProfileSpec {
            version: icc_version,
            description: &options.output_condition_identifier,
            model: ProfileModel::Cmyk,
        }),
    };
    let parsed_icc = IccProfile::parse(&icc_bytes)?;
    if options.level == PdfXLevel::X1a && parsed_icc.space() != IccSpace::Cmyk {
        return Err(WritePdfError::InvalidInput(
            "PDF/X-1a requires a CMYK DestOutputProfile ICC profile",
        ));
    }
    if matches!(options.level, PdfXLevel::X1a | PdfXLevel::X3) && parsed_icc.version().0 >= 4 {
        return Err(WritePdfError::InvalidInput(
            "PDF/X-1a and PDF/X-3 require an ICC v2 DestOutputProfile",
        ));
    }

    let mut edit = Edit::new(file);

    // 1. Embed ICC DestOutputProfile stream and write GTS_PDFX /OutputIntents.
    let mut icc_dict = Dict::new();
    icc_dict.set("N", parsed_icc.components() as i64);
    icc_dict.set("Filter", Object::name("FlateDecode"));
    let icc_stream = Stream::new(icc_dict, encode_flate(&icc_bytes, FLATE_LEVEL));
    let icc_ref = edit.add(icc_stream);

    let mut oi = Dict::new();
    oi.set("Type", Object::name("OutputIntent"));
    oi.set("S", Object::name("GTS_PDFX"));
    oi.set(
        "OutputConditionIdentifier",
        PdfString::from_text(&options.output_condition_identifier),
    );
    if !options.registry_name.trim().is_empty() {
        oi.set("RegistryName", PdfString::from_text(&options.registry_name));
    }
    if let Some(cond) = &options.output_condition {
        oi.set("OutputCondition", PdfString::from_text(cond));
    }
    oi.set(
        "Info",
        PdfString::from_text(
            options
                .info
                .as_deref()
                .unwrap_or(&options.output_condition_identifier),
        ),
    );
    oi.set("DestOutputProfile", icc_ref);
    let oi_ref = edit.add(oi);
    edit.update_root(|root| {
        root.set("OutputIntents", vec![Object::Reference(oi_ref)]);
    });

    // 2. Ensure every page has /TrimBox (or /ArtBox, never both simultaneously).
    let page_count = edit.file().page_count();
    for idx in 0..page_count {
        let page = edit.file().page(idx)?;
        let Some(page_id) = page.id() else {
            continue;
        };
        let has_trim = page.dict().contains_key("TrimBox");
        let has_art = page.dict().contains_key("ArtBox");
        if has_trim && has_art {
            edit.update_dict(page_id, |dict| {
                dict.remove("ArtBox");
            })?;
        } else if !has_trim && !has_art {
            let box_rect = page.crop_box(edit.file());
            let trim_arr = vec![
                Object::from(f64::from(box_rect.x0)),
                Object::from(f64::from(box_rect.y0)),
                Object::from(f64::from(box_rect.x1)),
                Object::from(f64::from(box_rect.y1)),
            ];
            edit.update_dict(page_id, |dict| {
                dict.set("TrimBox", trim_arr);
            })?;
        }
    }

    // 3. Update /Info with GTS_PDFXVersion, optional GTS_PDFXConformance, /Trapped, and /Title.
    let mut info = match edit.file().get(edit.file().trailer(), "Info") {
        Object::Dict(dict) => Dict::clone(&dict),
        _ => Dict::new(),
    };
    info.set(
        "GTS_PDFXVersion",
        PdfString::from_text(options.level.pdfx_version_string()),
    );
    if let Some(conf) = options.level.pdfx_conformance_string() {
        info.set("GTS_PDFXConformance", PdfString::from_text(conf));
    } else {
        info.remove("GTS_PDFXConformance");
    }
    info.set("Trapped", Object::name(options.trapped.pdf_name()));
    if !info.contains_key("Title") {
        info.set("Title", PdfString::from_text("Untitled"));
    }
    let title_for_xmp = edit
        .file()
        .get(&info, "Title")
        .as_string()
        .map_or_else(|| "Untitled".to_owned(), PdfString::to_text);
    let info_ref = edit.add(info);
    edit.set_trailer_entry("Info", Some(info_ref.into()));

    // 4. Ensure trailer /ID is a two-element array.
    let has_id = edit
        .file()
        .get(edit.file().trailer(), "ID")
        .as_array()
        .is_some_and(|arr| arr.len() == 2);
    if !has_id {
        let digest = sha256(&icc_bytes);
        let id_bytes = PdfString::new_hex(&digest[..16]);
        edit.set_trailer_entry(
            "ID",
            Some(vec![Object::from(id_bytes.clone()), Object::from(id_bytes)].into()),
        );
    }

    // 5. Write uncompressed XMP packet with pdfxid:GTS_PDFXVersion.
    let mut xmp = XmpPacket::from_file(edit.file()).unwrap_or_default();
    if xmp.title.as_deref().is_none_or(|t| t.trim().is_empty()) {
        xmp.title = Some(title_for_xmp);
    }
    xmp.trapped = Some(options.trapped);
    xmp.format = Some("application/pdf".to_owned());
    xmp.custom.insert(
        (
            NS_PDFX_ID.to_owned(),
            "pdfxid".to_owned(),
            "GTS_PDFXVersion".to_owned(),
        ),
        options.level.pdfx_version_string().to_owned(),
    );
    if let Some(conf) = options.level.pdfx_conformance_string() {
        xmp.custom.insert(
            (
                NS_PDFX.to_owned(),
                "pdfx".to_owned(),
                "GTS_PDFXConformance".to_owned(),
            ),
            conf.to_owned(),
        );
    }
    xmp.write_to_edit(&mut edit);

    let mut prepared = edit.commit();

    // Downgrade PDF header to 1.4 without object streams when preparing X-1a / X-3 from a
    // newer PDF version.
    if matches!(options.level, PdfXLevel::X1a | PdfXLevel::X3)
        && prepared.version() > PdfVersion::new(1, 4)
    {
        let mut ver_edit = Edit::new(&prepared);
        ver_edit.update_root(|root| {
            root.remove("Version");
        });
        let committed = ver_edit.commit();
        let mut raw = write_pdf_bytes(
            &committed,
            &WriteOptions {
                mode: WriteMode::Rewrite,
                object_streams: false,
                ..WriteOptions::default()
            },
        )?;
        if raw.starts_with(b"%PDF-") && raw.len() >= 8 {
            raw[5..8].copy_from_slice(b"1.4");
        }
        prepared = File::open(Arc::from(raw), &OpenOptions::default())?;
    }

    // 6. Validate resulting file against the target PDF/X profile.
    let report = check_pdfx_file(&prepared, options.level);
    if !report.is_conformant() {
        return Err(WritePdfError::Conformance(report));
    }

    Ok(prepared)
}

// =========================================================================
// Extended PDF/A validators (E-47)
// =========================================================================

fn push_violation(
    report: &mut ConformanceReport,
    standard: &'static str,
    clause: &'static str,
    message: impl Into<String>,
    object: Option<ObjRef>,
) {
    report.violations.push(ConformanceViolation {
        standard,
        clause,
        message: message.into(),
        object,
    });
}

fn check_pdfa_extended(
    file: &File,
    profile: ExtendedProfile,
    base_level: PdfALevel,
    expected_part: u8,
    expected_conf: &'static str,
    require_tagged: bool,
    require_unicode: bool,
) -> ConformanceReport {
    let std_name = profile.label();
    let mut report = check_conformance(file, Conformance::pdf_a(base_level));

    // Re-tag base violations with the extended standard label and replace the base XMP pdfaid
    // mismatch with the exact extended conformance letter check.
    report.violations.retain(|v| {
        !(v.clause == "ISO 19005-1, 6.7.11" && v.message.contains("XMP pdfaid identification"))
    });
    for v in &mut report.violations {
        v.standard = std_name;
    }

    // Verify exact XMP pdfaid:part and pdfaid:conformance.
    if let Some(packet) = XmpPacket::from_file(file) {
        let part_ok = packet.pdfa_part == Some(expected_part);
        let conf_ok = packet
            .pdfa_conformance
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(expected_conf));
        if !part_ok || !conf_ok {
            push_violation(
                &mut report,
                std_name,
                match expected_part {
                    1 => "ISO 19005-1, 6.7.11",
                    2 => "ISO 19005-2, 6.6.4",
                    _ => "ISO 19005-3, 6.6.4",
                },
                format!(
                    "XMP pdfaid identification must specify part={expected_part}, conformance={expected_conf} (found part={:?}, conformance={:?})",
                    packet.pdfa_part, packet.pdfa_conformance
                ),
                None,
            );
        }
    }

    if require_unicode && !base_level.requires_unicode() {
        check_unicode_mappings(
            file,
            std_name,
            match expected_part {
                1 => "ISO 19005-1, 6.3.8",
                2 => "ISO 19005-2, 6.2.11.7.2",
                _ => "ISO 19005-3, 6.2.11.7.2",
            },
            &mut report,
        );
    }

    if require_tagged {
        let root = file.root();
        let marked = file
            .get(&root, "MarkInfo")
            .as_dict()
            .and_then(|d| file.get(d, "Marked").as_bool())
            == Some(true);
        if !marked {
            push_violation(
                &mut report,
                std_name,
                match expected_part {
                    1 => "ISO 19005-1, 6.8.2",
                    2 => "ISO 19005-2, 6.7.2",
                    _ => "ISO 19005-3, 6.7.2",
                },
                "Level A requires catalog /MarkInfo << /Marked true >>",
                None,
            );
        }

        let has_struct_tree = file
            .get(&root, "StructTreeRoot")
            .as_dict()
            .is_some_and(|sr| sr.contains_key("K"));
        if !has_struct_tree {
            push_violation(
                &mut report,
                std_name,
                match expected_part {
                    1 => "ISO 19005-1, 6.8.3",
                    2 => "ISO 19005-2, 6.7.3",
                    _ => "ISO 19005-3, 6.7.3",
                },
                "Level A requires a non-empty /StructTreeRoot logical structure tree",
                None,
            );
        }

        let has_lang = file
            .get(&root, "Lang")
            .as_string()
            .is_some_and(|s| !s.to_text().trim().is_empty());
        if !has_lang {
            push_violation(
                &mut report,
                std_name,
                match expected_part {
                    1 => "ISO 19005-1, 6.8.5",
                    2 => "ISO 19005-2, 6.7.5",
                    _ => "ISO 19005-3, 6.7.5",
                },
                "Level A requires primary natural language /Lang in the catalog",
                None,
            );
        }
    }

    report
}

fn check_pdfa4e(file: &File) -> ConformanceReport {
    let std_name = ExtendedProfile::PdfA4e.label();
    // Start from PDF/A-4f base because PDF/A-4e permits embedded files via /AF as well as
    // engineering 3D / RichMedia annotations (ISO 19005-4, 6.9).
    let mut report = check_conformance(file, Conformance::pdf_a(PdfALevel::A4f));
    report.violations.retain(|v| {
        !(v.clause == "ISO 19005-1, 6.7.11" && v.message.contains("XMP pdfaid identification"))
    });
    for v in &mut report.violations {
        v.standard = std_name;
    }

    if let Some(packet) = XmpPacket::from_file(file) {
        let part_ok = packet.pdfa_part == Some(4);
        let conf_ok = packet
            .pdfa_conformance
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("E"));
        if !part_ok || !conf_ok {
            push_violation(
                &mut report,
                std_name,
                "ISO 19005-4, 6.7.3",
                format!(
                    "XMP pdfaid identification must specify part=4, conformance=E for PDF/A-4e (found part={:?}, conformance={:?})",
                    packet.pdfa_part, packet.pdfa_conformance
                ),
                None,
            );
        }
    }

    // Validate engineering 3D and RichMedia annotations (ISO 19005-4, 6.9.2).
    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        let subtype_obj = file.get(dict, "Subtype");
        let Some(subtype) = subtype_obj.as_name() else {
            continue;
        };
        if *subtype == "3D" {
            let stream_ok = match file.get(dict, "3DD") {
                Object::Stream(stream) => file
                    .get(&stream.dict, "Subtype")
                    .as_name()
                    .is_some_and(|s| matches!(s.as_bytes(), b"U3D" | b"PRC")),
                _ => false,
            };
            if !stream_ok {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 19005-4, 6.9.2",
                    "3D annotation /3DD stream must specify /Subtype /U3D or /PRC in PDF/A-4e",
                    Some(id),
                );
            }
        } else if *subtype == "RichMedia" && !dict.contains_key("RichMediaContent") {
            push_violation(
                &mut report,
                std_name,
                "ISO 19005-4, 6.9.3",
                "RichMedia annotation must contain a /RichMediaContent dictionary in PDF/A-4e",
                Some(id),
            );
        }
    }

    report
}

// =========================================================================
// WTPDF 1.0 validator (E-47)
// =========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WtpdfGoal {
    Accessibility,
    Reuse,
}

fn check_wtpdf(file: &File, profile: ExtendedProfile, goal: WtpdfGoal) -> ConformanceReport {
    let std_name = profile.label();
    let mut report = ConformanceReport::new(Conformance::default());
    let root = file.root();

    // WTPDF 1.0 requires PDF 2.0 (ISO 32000-2).
    if file.version() < PdfVersion::new(2, 0) {
        push_violation(
            &mut report,
            std_name,
            "WTPDF 1.0, 5.1",
            format!(
                "WTPDF 1.0 requires PDF 2.0 (ISO 32000-2), found {}",
                file.version()
            ),
            None,
        );
    }

    // /MarkInfo << /Marked true >>
    let marked = file
        .get(&root, "MarkInfo")
        .as_dict()
        .and_then(|d| file.get(d, "Marked").as_bool())
        == Some(true);
    if !marked {
        push_violation(
            &mut report,
            std_name,
            "WTPDF 1.0, 8.2.1",
            "catalog /MarkInfo must set /Marked true",
            None,
        );
    }

    // /Lang required.
    let has_lang = file
        .get(&root, "Lang")
        .as_string()
        .is_some_and(|s| !s.to_text().trim().is_empty());
    if !has_lang {
        push_violation(
            &mut report,
            std_name,
            "WTPDF 1.0, 8.2.2",
            "catalog must specify a natural language tag (/Lang)",
            None,
        );
    }

    // XMP metadata & dc:title.
    let xmp = XmpPacket::from_file(file);
    match &xmp {
        None => push_violation(
            &mut report,
            std_name,
            "WTPDF 1.0, 8.2.3",
            "catalog must contain a valid XMP /Metadata stream",
            None,
        ),
        Some(packet) => {
            if goal == WtpdfGoal::Accessibility
                && packet.title.as_deref().is_none_or(|t| t.trim().is_empty())
            {
                push_violation(
                    &mut report,
                    std_name,
                    "WTPDF 1.0, 8.2.3",
                    "WTPDF Accessibility requires a non-empty dc:title in XMP metadata",
                    None,
                );
            }
        }
    }

    if goal == WtpdfGoal::Accessibility {
        let display_title = file
            .get(&root, "ViewerPreferences")
            .as_dict()
            .and_then(|d| file.get(d, "DisplayDocTitle").as_bool())
            == Some(true);
        if !display_title {
            push_violation(
                &mut report,
                std_name,
                "WTPDF 1.0, 8.2.4",
                "WTPDF Accessibility requires /ViewerPreferences << /DisplayDocTitle true >>",
                None,
            );
        }
    }

    // /StructTreeRoot checks.
    match file.get(&root, "StructTreeRoot").as_dict() {
        None => push_violation(
            &mut report,
            std_name,
            "WTPDF 1.0, 8.2.5",
            "catalog must contain a /StructTreeRoot structure tree",
            None,
        ),
        Some(sr) => {
            if !sr.contains_key("K") {
                push_violation(
                    &mut report,
                    std_name,
                    "WTPDF 1.0, 8.2.5",
                    "/StructTreeRoot must contain at least one child structure element (/K)",
                    None,
                );
            }
            if !sr.contains_key("ParentTree") {
                push_violation(
                    &mut report,
                    std_name,
                    "WTPDF 1.0, 8.2.5",
                    "/StructTreeRoot must provide a /ParentTree mapping content items to tags",
                    None,
                );
            }
            inspect_wtpdf_structure(file, sr, std_name, goal, &mut report);
        }
    }

    // Embedded fonts and Unicode mappings.
    check_fonts_embedded(file, std_name, "WTPDF 1.0, 8.4.5", &mut report);
    check_unicode_mappings(file, std_name, "WTPDF 1.0, 8.4.5.8", &mut report);

    report
}

fn inspect_wtpdf_structure(
    file: &File,
    struct_root: &Dict,
    std_name: &'static str,
    goal: WtpdfGoal,
    report: &mut ConformanceReport,
) {
    let role_map_obj = file.get(struct_root, "RoleMap");
    let role_map = role_map_obj.as_dict();
    let Some(k) = struct_root.get("K") else {
        return;
    };
    let mut stack = vec![k.clone()];
    let mut visited = HashSet::new();
    let mut last_heading: Option<u8> = None;
    let mut steps = 0usize;

    while let Some(item) = stack.pop() {
        steps += 1;
        if steps > MAX_WALK {
            break;
        }
        let id = item.as_reference();
        if let Some(obj_id) = id
            && !visited.insert(obj_id.number)
        {
            continue;
        }
        match file.resolve(&item) {
            Object::Array(kids) => {
                for kid in kids.iter().rev() {
                    stack.push(kid.clone());
                }
            }
            Object::Dict(dict) => {
                if let Some(s_name) = file.get(&dict, "S").as_name() {
                    let role = resolve_struct_role(file, role_map, s_name.to_text().as_ref());
                    if role.is_none() && !dict.contains_key("NS") {
                        push_violation(
                            report,
                            std_name,
                            "WTPDF 1.0, 8.2.5.7",
                            format!(
                                "custom structure type /{} is neither role-mapped nor assigned a PDF 2.0 /NS namespace",
                                s_name.to_text()
                            ),
                            id,
                        );
                    }
                    if matches!(role, Some(StructureRole::Figure | StructureRole::Formula)) {
                        let has_alt = file
                            .get(&dict, "Alt")
                            .as_string()
                            .is_some_and(|s| !s.to_text().trim().is_empty())
                            || file
                                .get(&dict, "ActualText")
                                .as_string()
                                .is_some_and(|s| !s.to_text().trim().is_empty());
                        if !has_alt {
                            push_violation(
                                report,
                                std_name,
                                "WTPDF 1.0, 8.2.5.28",
                                format!(
                                    "{} structure element must provide /Alt or /ActualText",
                                    s_name.to_text()
                                ),
                                id,
                            );
                        }
                    }
                    if goal == WtpdfGoal::Accessibility
                        && let Some(level) = heading_level_of(role)
                    {
                        if let Some(prev) = last_heading
                            && level > prev + 1
                        {
                            push_violation(
                                report,
                                std_name,
                                "WTPDF 1.0, 8.2.5.12",
                                format!("heading level skipped from H{prev} to H{level}"),
                                id,
                            );
                        }
                        last_heading = Some(level);
                    }
                }
                if let Some(kids) = dict.get("K") {
                    stack.push(kids.clone());
                }
            }
            _ => {}
        }
    }
}

fn resolve_struct_role(file: &File, role_map: Option<&Dict>, name: &str) -> Option<StructureRole> {
    let mut current = name.to_owned();
    for _ in 0..16 {
        if let Some(role) = StructureRole::from_name(&current) {
            return Some(role);
        }
        let next = role_map.and_then(|map| {
            file.get(map, &current)
                .as_name()
                .map(|n| n.to_text().into_owned())
        })?;
        current = next;
    }
    None
}

const fn heading_level_of(role: Option<StructureRole>) -> Option<u8> {
    match role {
        Some(StructureRole::H1) => Some(1),
        Some(StructureRole::H2) => Some(2),
        Some(StructureRole::H3) => Some(3),
        Some(StructureRole::H4) => Some(4),
        Some(StructureRole::H5) => Some(5),
        Some(StructureRole::H6) => Some(6),
        _ => None,
    }
}

// =========================================================================
// PDF/X-1a, PDF/X-3, PDF/X-4 validator (E-47 & E-49)
// =========================================================================

fn check_pdfx_file(file: &File, level: PdfXLevel) -> ConformanceReport {
    let std_name = level.label();
    let mut report = ConformanceReport::new(Conformance::default());
    let root = file.root();
    let version = file.version();

    // 1. Encryption is forbidden in all PDF/X standards.
    if file.is_encrypted() || file.trailer().contains_key("Encrypt") {
        push_violation(
            &mut report,
            std_name,
            "ISO 15930, 6.1",
            "encryption is forbidden in PDF/X files",
            None,
        );
    }

    // 2. Version check.
    match level {
        PdfXLevel::X1a if version > PdfVersion::new(1, 4) => push_violation(
            &mut report,
            std_name,
            "ISO 15930-1, 6.1",
            format!("PDF/X-1a requires PDF 1.3 or 1.4, found {version}"),
            None,
        ),
        PdfXLevel::X3 if version > PdfVersion::new(1, 4) => push_violation(
            &mut report,
            std_name,
            "ISO 15930-6, 6.1",
            format!("PDF/X-3 requires PDF 1.3 or 1.4, found {version}"),
            None,
        ),
        PdfXLevel::X4 if version > PdfVersion::new(1, 7) => push_violation(
            &mut report,
            std_name,
            "ISO 15930-7, 6.1",
            format!("PDF/X-4 requires PDF 1.6 or 1.7, found {version}"),
            None,
        ),
        _ => {}
    }

    // 3. Trailer /ID required.
    let has_id = file
        .get(file.trailer(), "ID")
        .as_array()
        .is_some_and(|arr| arr.len() == 2);
    if !has_id {
        push_violation(
            &mut report,
            std_name,
            "ISO 15930, 6.11",
            "file trailer must contain a two-element /ID array",
            None,
        );
    }

    // 4. /Info dictionary: GTS_PDFXVersion, /Trapped (True/False), /Title.
    let info_obj = file.get(file.trailer(), "Info");
    let info_dict = info_obj.as_dict();
    let xmp = XmpPacket::from_file(file);
    let info_version = info_dict.and_then(|d| {
        file.get(d, "GTS_PDFXVersion")
            .as_string()
            .map(PdfString::to_text)
    });
    let xmp_version = xmp.as_ref().and_then(|p| {
        p.custom
            .get(&(
                NS_PDFX_ID.to_owned(),
                "pdfxid".to_owned(),
                "GTS_PDFXVersion".to_owned(),
            ))
            .cloned()
    });
    let expected_ver = level.pdfx_version_string();
    let version_claimed = info_version
        .as_deref()
        .is_some_and(|v| v.starts_with(expected_ver) || v == level.label())
        || xmp_version
            .as_deref()
            .is_some_and(|v| v.starts_with(expected_ver) || v == level.label());
    if !version_claimed {
        push_violation(
            &mut report,
            std_name,
            "ISO 15930, 6.7",
            format!(
                "missing or mismatched GTS_PDFXVersion (expected {expected_ver} in /Info or XMP pdfxid:GTS_PDFXVersion)"
            ),
            None,
        );
    }

    let trapped_ok = info_dict
        .and_then(|d| file.get(d, "Trapped").as_name().cloned())
        .is_some_and(|n| matches!(n.as_bytes(), b"True" | b"False"))
        || xmp
            .as_ref()
            .and_then(|p| p.trapped)
            .is_some_and(|t| matches!(t, Trapped::True | Trapped::False));
    if !trapped_ok {
        push_violation(
            &mut report,
            std_name,
            "ISO 15930, 6.7.2",
            "PDF/X requires /Trapped to be /True or /False",
            None,
        );
    }

    // 5. GTS_PDFX OutputIntent required.
    let mut oi_space: Option<IccSpace> = None;
    let mut found_pdfx_oi = false;
    if let Object::Array(intents) = file.get(&root, "OutputIntents") {
        for item in intents.iter() {
            let resolved = file.resolve(item);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if file
                .get(dict, "S")
                .as_name()
                .is_none_or(|s| *s != "GTS_PDFX")
            {
                continue;
            }
            found_pdfx_oi = true;
            let has_cond_id = file
                .get(dict, "OutputConditionIdentifier")
                .as_string()
                .is_some_and(|s| !s.to_text().trim().is_empty());
            if !has_cond_id {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 15930, 6.2.2",
                    "GTS_PDFX OutputIntent must specify /OutputConditionIdentifier",
                    item.as_reference(),
                );
            }
            if let Object::Stream(profile_stream) = file.get(dict, "DestOutputProfile") {
                let bytes = file.stream_bytes(&profile_stream).data;
                match IccProfile::parse(&bytes) {
                    Ok(profile) => {
                        oi_space = Some(profile.space());
                        if level == PdfXLevel::X1a && profile.space() != IccSpace::Cmyk {
                            push_violation(
                                &mut report,
                                std_name,
                                "ISO 15930-1, 6.2.2",
                                "PDF/X-1a GTS_PDFX OutputIntent must use a CMYK ICC profile",
                                item.as_reference(),
                            );
                        }
                        if matches!(level, PdfXLevel::X1a | PdfXLevel::X3)
                            && profile.version().0 >= 4
                        {
                            push_violation(
                                &mut report,
                                std_name,
                                "ISO 15930, 6.2.2",
                                "PDF/X-1a and PDF/X-3 require an ICC v2 DestOutputProfile",
                                item.as_reference(),
                            );
                        }
                    }
                    Err(_) => {
                        push_violation(
                            &mut report,
                            std_name,
                            "ISO 15930, 6.2.2",
                            "GTS_PDFX OutputIntent /DestOutputProfile is not a valid ICC profile",
                            item.as_reference(),
                        );
                    }
                }
            }
        }
    }
    if !found_pdfx_oi {
        push_violation(
            &mut report,
            std_name,
            "ISO 15930, 6.2.2",
            "catalog /OutputIntents must contain a /S /GTS_PDFX output intent",
            None,
        );
    }

    // 6. Every page must define /TrimBox or /ArtBox (and not both).
    for page_idx in 0..file.page_count() {
        if let Ok(page) = file.page(page_idx) {
            let has_trim = page.dict().contains_key("TrimBox");
            let has_art = page.dict().contains_key("ArtBox");
            if !has_trim && !has_art {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 15930, 6.3",
                    format!(
                        "page {} must define either /TrimBox or /ArtBox",
                        page_idx + 1
                    ),
                    page.id(),
                );
            } else if has_trim && has_art {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 15930, 6.3",
                    format!(
                        "page {} must not define both /TrimBox and /ArtBox simultaneously",
                        page_idx + 1
                    ),
                    page.id(),
                );
            }
        }
    }

    // 7. Scan objects for color spaces, transparency, fonts, forbidden actions, and filters.
    let mut color_usage = PdfXColorUsage::default();
    let mut found_transparency = false;

    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        if let Object::Stream(stream) = &obj {
            let dict = &stream.dict;
            if matches!(level, PdfXLevel::X1a | PdfXLevel::X3)
                && (dict.is_type("ObjStm") || dict.is_type("XRef"))
            {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 15930, 6.1",
                    "object streams and cross-reference streams are forbidden in PDF/X-1a and PDF/X-3",
                    Some(id),
                );
            }
            if dict.contains_key("F") || dict.contains_key("FFilter") {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 15930, 6.1",
                    "external stream files (/F) are forbidden in PDF/X",
                    Some(id),
                );
            }
            for filter in file.stream_filters(stream) {
                if filter.name == "LZWDecode" {
                    push_violation(
                        &mut report,
                        std_name,
                        "ISO 15930, 6.1",
                        "LZWDecode filter is forbidden in PDF/X",
                        Some(id),
                    );
                }
            }
            if file
                .get(dict, "Subtype")
                .as_name()
                .is_some_and(|n| *n == "Image")
            {
                if dict.contains_key("SMask") {
                    found_transparency = true;
                }
                record_pdfx_colorspace(file, &file.get(dict, "ColorSpace"), &mut color_usage);
            }
            if file
                .get(dict, "Subtype")
                .as_name()
                .is_some_and(|n| *n == "Form")
                && let Some(group) = file.get(dict, "Group").as_dict()
                && file
                    .get(group, "S")
                    .as_name()
                    .is_some_and(|n| *n == "Transparency")
            {
                found_transparency = true;
            }
        }

        let Some(dict) = obj.as_dict() else {
            continue;
        };

        if dict.is_type("ExtGState")
            || dict.contains_key("ca")
            || dict.contains_key("CA")
            || dict.contains_key("BM")
        {
            if file
                .get(dict, "ca")
                .as_f64()
                .is_some_and(|v| v < 1.0 - 1e-6)
                || file
                    .get(dict, "CA")
                    .as_f64()
                    .is_some_and(|v| v < 1.0 - 1e-6)
            {
                found_transparency = true;
            }
            if let Some(bm) = file.get(dict, "BM").as_name()
                && *bm != "Normal"
                && *bm != "Compatible"
            {
                found_transparency = true;
            }
            if let Some(smask) = dict.get("SMask") {
                let resolved = file.resolve(smask);
                if !resolved.is_null() && resolved.as_name().is_none_or(|n| *n != "None") {
                    found_transparency = true;
                }
            }
        }

        if dict.is_type("Page") {
            if let Some(group) = file.get(dict, "Group").as_dict()
                && file
                    .get(group, "S")
                    .as_name()
                    .is_some_and(|n| *n == "Transparency")
            {
                found_transparency = true;
            }
            scan_page_pdfx_colors(file, dict, &mut color_usage);
        }

        if let Some(action_type) = file.get(dict, "S").as_name()
            && matches!(
                action_type.as_bytes(),
                b"JavaScript" | b"Launch" | b"Sound" | b"Movie"
            )
        {
            push_violation(
                &mut report,
                std_name,
                "ISO 15930, 6.8",
                format!("action /{} is forbidden in PDF/X", action_type.to_text()),
                Some(id),
            );
        }
    }

    // Color space enforcement per PDF/X level.
    match level {
        PdfXLevel::X1a => {
            if color_usage.uncalibrated_rgb || color_usage.calibrated_non_cmyk {
                push_violation(
                    &mut report,
                    std_name,
                    "ISO 15930-1, 6.2.3",
                    "PDF/X-1a allows only CMYK, DeviceGray, and Spot/Separation color spaces; RGB, Lab, and ICC-based non-CMYK colors are forbidden",
                    None,
                );
            }
        }
        PdfXLevel::X3 | PdfXLevel::X4 => {
            if color_usage.uncalibrated_rgb && oi_space != Some(IccSpace::Rgb) {
                push_violation(
                    &mut report,
                    std_name,
                    if level == PdfXLevel::X3 {
                        "ISO 15930-6, 6.2.3"
                    } else {
                        "ISO 15930-7, 6.2.4"
                    },
                    "uncalibrated DeviceRGB is forbidden in PDF/X-3 and PDF/X-4 without a DefaultRGB calibrated space or RGB OutputIntent",
                    None,
                );
            }
        }
    }

    // Transparency enforcement: forbidden in X-1a and X-3, allowed in X-4.
    if matches!(level, PdfXLevel::X1a | PdfXLevel::X3) && found_transparency {
        push_violation(
            &mut report,
            std_name,
            if level == PdfXLevel::X1a {
                "ISO 15930-1, 6.4"
            } else {
                "ISO 15930-6, 6.4"
            },
            "transparency (alpha < 1, blend modes, soft masks, or transparency groups) is forbidden in PDF/X-1a and PDF/X-3",
            None,
        );
    }

    // All fonts must be embedded in PDF/X.
    check_fonts_embedded(file, std_name, "ISO 15930, 6.3.5", &mut report);

    // Embedded files are forbidden in PDF/X-1a and X-3.
    if matches!(level, PdfXLevel::X1a | PdfXLevel::X3) {
        let attachments = file
            .get(&root, "Names")
            .as_dict()
            .map(|names| read_name_tree(file, &file.get(names, "EmbeddedFiles")))
            .unwrap_or_default();
        if !attachments.is_empty() {
            push_violation(
                &mut report,
                std_name,
                "ISO 15930, 6.9",
                "embedded file attachments are forbidden in PDF/X-1a and PDF/X-3",
                None,
            );
        }
    }

    report
}

#[derive(Debug, Default)]
struct PdfXColorUsage {
    uncalibrated_rgb: bool,
    calibrated_non_cmyk: bool,
}

fn record_pdfx_colorspace(file: &File, obj: &Object, usage: &mut PdfXColorUsage) {
    let resolved = file.resolve(obj);
    match resolved {
        Object::Name(name) => {
            if matches!(name.as_bytes(), b"DeviceRGB" | b"RGB") {
                usage.uncalibrated_rgb = true;
            }
        }
        Object::Array(arr) => {
            let Some(first) = arr.first().and_then(|o| file.resolve(o).as_name().cloned()) else {
                return;
            };
            match first.as_bytes() {
                b"DeviceRGB" | b"RGB" => usage.uncalibrated_rgb = true,
                b"CalRGB" | b"CalGray" | b"Lab" => usage.calibrated_non_cmyk = true,
                b"ICCBased" => {
                    if let Some(stream_obj) = arr.get(1)
                        && let Object::Stream(stream) = file.resolve(stream_obj)
                    {
                        let n = file.get(&stream.dict, "N").as_int().unwrap_or(0);
                        if n != 4 {
                            usage.calibrated_non_cmyk = true;
                        }
                    }
                }
                b"Indexed" | b"I" => {
                    if let Some(base) = arr.get(1) {
                        record_pdfx_colorspace(file, base, usage);
                    }
                }
                b"Separation" | b"DeviceN" | b"NChannel" => {
                    if let Some(alt) = arr.get(2) {
                        record_pdfx_colorspace(file, alt, usage);
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn scan_page_pdfx_colors(file: &File, page: &Dict, usage: &mut PdfXColorUsage) {
    let res_obj = file.get(page, "Resources");
    let res = res_obj.as_dict();
    let cs_obj = res.map(|r| file.get(r, "ColorSpace"));
    let cs_dict = cs_obj.as_ref().and_then(Object::as_dict);
    let has_def_rgb = cs_dict.is_some_and(|d| d.contains_key("DefaultRGB"));

    if let Some(cs_map) = cs_dict {
        for (_, val) in cs_map.iter() {
            record_pdfx_colorspace(file, val, usage);
        }
    }

    let contents = file.get(page, "Contents");
    let streams: Vec<_> = match contents {
        Object::Stream(s) => vec![s],
        Object::Array(arr) => arr
            .iter()
            .filter_map(|o| match file.resolve(o) {
                Object::Stream(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    for stream in &streams {
        let bytes = file.stream_bytes(stream).data;
        for op in OperationParser::new(&bytes, 64) {
            match op {
                Operation::Rgb(_, _) => {
                    if has_def_rgb {
                        usage.calibrated_non_cmyk = true;
                    } else {
                        usage.uncalibrated_rgb = true;
                    }
                }
                Operation::ColorSpace(_, name) if name == "DeviceRGB" => {
                    if has_def_rgb {
                        usage.calibrated_non_cmyk = true;
                    } else {
                        usage.uncalibrated_rgb = true;
                    }
                }
                _ => {}
            }
        }
    }
}

fn check_fonts_embedded(
    file: &File,
    std_name: &'static str,
    clause: &'static str,
    report: &mut ConformanceReport,
) {
    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        if !dict.is_type("Font") {
            continue;
        }
        let subtype_obj = file.get(dict, "Subtype");
        let Some(subtype) = subtype_obj.as_name() else {
            continue;
        };
        if matches!(subtype.as_bytes(), b"Type0" | b"Type3") {
            continue;
        }
        let embedded = file
            .get(dict, "FontDescriptor")
            .as_dict()
            .is_some_and(|fd| {
                fd.contains_key("FontFile")
                    || fd.contains_key("FontFile2")
                    || fd.contains_key("FontFile3")
            });
        if !embedded {
            let name = file
                .get(dict, "BaseFont")
                .as_name()
                .map_or_else(|| "unnamed".to_owned(), |n| n.to_text().into_owned());
            push_violation(
                report,
                std_name,
                clause,
                format!("font '{name}' is not embedded"),
                Some(id),
            );
        }
    }
}

fn check_unicode_mappings(
    file: &File,
    std_name: &'static str,
    clause: &'static str,
    report: &mut ConformanceReport,
) {
    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        if !dict.is_type("Font") {
            continue;
        }
        let subtype_obj = file.get(dict, "Subtype");
        let Some(subtype) = subtype_obj.as_name() else {
            continue;
        };
        if matches!(subtype.as_bytes(), b"Type0" | b"Type3") && !dict.contains_key("ToUnicode") {
            push_violation(
                report,
                std_name,
                clause,
                format!("{} font must include a /ToUnicode CMap", subtype.to_text()),
                Some(id),
            );
        } else if matches!(subtype.as_bytes(), b"Type1" | b"TrueType" | b"MMType1")
            && !dict.contains_key("ToUnicode")
        {
            let has_std_enc = file
                .get(dict, "Encoding")
                .as_name()
                .is_some_and(|n| matches!(n.as_bytes(), b"WinAnsiEncoding" | b"MacRomanEncoding"));
            if !has_std_enc {
                push_violation(
                    report,
                    std_name,
                    clause,
                    "simple font without WinAnsiEncoding/MacRomanEncoding must include /ToUnicode",
                    Some(id),
                );
            }
        }
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<ExtendedProfile>();
    assert_shared::<PdfXLevel>();
    assert_shared::<PdfXOptions>();
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::syntax::OpenOptions;

    fn make_cmyk_page(version: &str, content: &str, extra_page: &str) -> File {
        let raw = format!(
            "%PDF-{version}\n\
             1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >> endobj\n\
             3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R {extra_page} >> endobj\n\
             4 0 obj << /Length {} >>\nstream\n{content}\nendstream\nendobj\n\
             trailer << /Root 1 0 R >>\nstartxref\n0\n%%EOF\n",
            content.len()
        );
        File::open(Arc::from(raw.into_bytes()), &OpenOptions::default()).expect("opens")
    }

    #[test]
    fn prepare_pdfx_x1a_and_x4_round_trip_and_validate() {
        let cmyk_file = make_cmyk_page("1.4", "0 1 1 0 k 10 10 50 50 re f", "");
        let x1a = prepare_pdfx(&cmyk_file, &PdfXOptions::new(PdfXLevel::X1a))
            .expect("CMYK file prepares cleanly for PDF/X-1a");
        let report = check_extended_conformance(&x1a, ExtendedProfile::PdfX1a);
        assert!(report.is_conformant(), "violations: {report}");

        let xmp = XmpPacket::from_file(&x1a).expect("XMP written");
        assert_eq!(
            xmp.custom
                .get(&(
                    NS_PDFX_ID.to_owned(),
                    "pdfxid".to_owned(),
                    "GTS_PDFXVersion".to_owned()
                ))
                .map(String::as_str),
            Some("PDF/X-1:2001")
        );

        let x4_base = make_cmyk_page("1.6", "0.2 0.3 0.4 0.1 k 0 0 100 100 re f", "");
        let x4 = prepare_pdfx(&x4_base, &PdfXOptions::new(PdfXLevel::X4))
            .expect("CMYK file prepares cleanly for PDF/X-4");
        assert!(check_extended_conformance(&x4, ExtendedProfile::PdfX4).is_conformant());
    }

    #[test]
    fn pdfx_rejects_rgb_in_x1a_and_transparency_in_x3_but_allows_transparency_in_x4() {
        let rgb_file = make_cmyk_page("1.4", "1 0 0 rg 10 10 20 20 re f", "");
        let err = prepare_pdfx(&rgb_file, &PdfXOptions::new(PdfXLevel::X1a))
            .expect_err("DeviceRGB must fail PDF/X-1a");
        assert!(matches!(err, WritePdfError::Conformance(_)));

        let trans_file = make_cmyk_page(
            "1.4",
            "0 0 0 1 k 10 10 20 20 re f",
            "/Group << /Type /Group /S /Transparency /CS /DeviceCMYK >>",
        );
        assert!(prepare_pdfx(&trans_file, &PdfXOptions::new(PdfXLevel::X3)).is_err());

        let trans_x4 = make_cmyk_page(
            "1.6",
            "0 0 0 1 k 10 10 20 20 re f",
            "/Group << /Type /Group /S /Transparency /CS /DeviceCMYK >>",
        );
        assert!(prepare_pdfx(&trans_x4, &PdfXOptions::new(PdfXLevel::X4)).is_ok());
    }

    #[test]
    fn extended_wtpdf_and_level_a_validators_detect_missing_structure() {
        let untagged = make_cmyk_page("2.0", "0 0 0 1 k 10 10 20 20 re f", "");
        let wtpdf = check_extended_conformance(&untagged, ExtendedProfile::WtpdfAccessibility);
        assert!(!wtpdf.is_conformant());
        assert!(
            wtpdf
                .violations
                .iter()
                .any(|v| v.message.contains("StructTreeRoot"))
        );

        let a2a = check_extended_conformance(&untagged, ExtendedProfile::PdfA2a);
        assert!(!a2a.is_conformant());
        assert!(
            a2a.violations
                .iter()
                .any(|v| v.message.contains("MarkInfo"))
        );
    }
}
