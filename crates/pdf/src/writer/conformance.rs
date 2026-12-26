//! PDF/A (ISO 19005-1..4) and PDF/UA (ISO 14289-1..2) conformance validation.
//!
//! [`check_conformance`] inspects any [`File`] and reports every violated rule in plain words with
//! its standard clause. [`PdfWriter`](super::PdfWriter) also tracks features while streaming pages
//! and refuses to claim any conformance level whose requirements are not met.

use std::collections::HashSet;
use std::fmt;

use rupdf_color::{IccProfile, IccSpace};
use rupdf_display::StructureRole;

use super::options::{Conformance, PdfALevel, PdfUaLevel};
use super::xmp::{XmpPacket, parse_xmp_date};
use crate::content::{Operation, OperationParser};
use crate::syntax::{Dict, File, ObjRef, Object, PdfDate, PdfVersion, Stream, read_name_tree};

/// Maximum objects walked in structure or resource graphs to guard against cycles.
const MAX_WALK: usize = 100_000;

/// One broken conformance rule with its exact standard and clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConformanceViolation {
    /// Standard name, such as `"PDF/A-1b"` or `"PDF/UA-1"`.
    pub standard: &'static str,
    /// Clause reference in that standard, such as `"ISO 19005-1, 6.4"`.
    pub clause: &'static str,
    /// Plain-language explanation of the problem.
    pub message: String,
    /// Indirect object involved, if a specific object caused the failure.
    pub object: Option<ObjRef>,
}

impl fmt::Display for ConformanceViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{} ({})] {}", self.standard, self.clause, self.message)?;
        if let Some(id) = self.object {
            write!(f, " (object {id})")?;
        }
        Ok(())
    }
}

/// Complete result of checking a PDF against a [`Conformance`] profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConformanceReport {
    /// The profile checked against.
    pub conformance: Conformance,
    /// Every violated rule found. Empty when the file satisfies all checked rules.
    pub violations: Vec<ConformanceViolation>,
}

impl ConformanceReport {
    /// Creates an empty report for `conformance`.
    #[must_use]
    pub const fn new(conformance: Conformance) -> Self {
        Self {
            conformance,
            violations: Vec::new(),
        }
    }

    /// Returns `true` when zero violations were found.
    #[must_use]
    pub fn is_conformant(&self) -> bool {
        self.violations.is_empty()
    }

    /// Appends a violation.
    pub(super) fn push(
        &mut self,
        standard: &'static str,
        clause: &'static str,
        message: impl Into<String>,
        object: Option<ObjRef>,
    ) {
        self.violations.push(ConformanceViolation {
            standard,
            clause,
            message: message.into(),
            object,
        });
    }
}

impl fmt::Display for ConformanceReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.violations.is_empty() {
            return write!(f, "{} check passed with no violations", self.conformance);
        }
        writeln!(
            f,
            "{} check found {} violation(s):",
            self.conformance,
            self.violations.len()
        )?;
        for (i, violation) in self.violations.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(f, "  - {violation}")?;
        }
        Ok(())
    }
}

/// Features tracked while [`PdfWriter`](super::PdfWriter) streams pages to disk so conformance
/// can be verified before emitting the catalog and XMP claim.
#[derive(Debug, Default)]
pub(super) struct WriterConformanceState {
    pub(super) uses_transparency: bool,
    pub(super) uses_jpx: bool,
    pub(super) uses_jbig2: bool,
    pub(super) uses_device_gray: bool,
    pub(super) uses_device_rgb: bool,
    pub(super) uses_device_cmyk: bool,
    pub(super) uses_icc_v4: bool,
    pub(super) unembedded_fonts: Vec<String>,
    pub(super) missing_unicode_glyphs: usize,
    pub(super) has_text: bool,
    pub(super) has_structure: bool,
    pub(super) has_untagged_content: bool,
    pub(super) figures_missing_alt: usize,
    pub(super) links_missing_alt: usize,
    pub(super) heading_skips: Vec<(u8, u8)>,
    pub(super) tables_without_headers: usize,
    pub(super) has_attachments: bool,
    pub(super) attachments_missing_af_rel: usize,
    pub(super) attachments_missing_mime: usize,
    pub(super) has_forbidden_actions: bool,
}

/// Document-level context needed to validate conformance when finalizing a PDF.
pub(super) struct ConformanceContext<'a> {
    pub(super) target: Conformance,
    pub(super) version: PdfVersion,
    pub(super) output_intent_space: Option<IccSpace>,
    pub(super) output_intent_v4: bool,
    pub(super) title: Option<&'a str>,
    pub(super) language: Option<&'a str>,
    pub(super) display_doc_title: bool,
}

impl WriterConformanceState {
    /// Checks all rules applicable to `ctx.target` given the document's metadata, output intent,
    /// and viewer preferences.
    pub(super) fn validate(&self, ctx: ConformanceContext<'_>) -> ConformanceReport {
        let ConformanceContext {
            target,
            version,
            output_intent_space,
            output_intent_v4,
            title,
            language,
            display_doc_title,
        } = ctx;
        let mut report = ConformanceReport::new(target);

        if target.required_version().is_none() {
            report.push(
                "PDF/A+UA",
                "ISO 19005 / ISO 14289",
                format!("{target} combines incompatible PDF version requirements"),
                None,
            );
            return report;
        }

        if let Some(pdf_a) = target.pdf_a {
            let std_name = pdf_a.label();
            let required_ver = pdf_a.pdf_version();
            if pdf_a == PdfALevel::A1b && version != PdfVersion::new(1, 4) {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.1.2",
                    format!("PDF/A-1b requires PDF version 1.4, found {version}"),
                    None,
                );
            } else if matches!(pdf_a, PdfALevel::A4 | PdfALevel::A4f)
                && version != PdfVersion::new(2, 0)
            {
                report.push(
                    std_name,
                    "ISO 19005-4, 6.1.2",
                    format!("{std_name} requires PDF version 2.0, found {version}"),
                    None,
                );
            } else if version > required_ver {
                report.push(
                    std_name,
                    "ISO 19005-2, 6.1.2",
                    format!("{std_name} requires PDF version <= {required_ver}, found {version}"),
                    None,
                );
            }

            if !pdf_a.allows_transparency() && self.uses_transparency {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.4",
                    "transparency (alpha < 1, non-normal blend modes, soft masks, or transparency groups) is forbidden in PDF/A-1b",
                    None,
                );
            }

            if !pdf_a.allows_jpeg2000() && (self.uses_jpx || self.uses_jbig2) {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.1.10",
                    "JPEG 2000 (JPXDecode) and JBIG2 (JBIG2Decode) image streams are forbidden in PDF/A-1b",
                    None,
                );
            }

            if pdf_a == PdfALevel::A1b && (self.uses_icc_v4 || output_intent_v4) {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.2.2",
                    "ICC v4 profiles are forbidden in PDF/A-1b; use ICC v2 profiles",
                    None,
                );
            }

            // Device color spaces require a matching PDF/A OutputIntent.
            check_device_colors(
                &mut report,
                std_name,
                pdf_a,
                self.uses_device_gray,
                self.uses_device_rgb,
                self.uses_device_cmyk,
                output_intent_space,
            );

            for font_name in &self.unembedded_fonts {
                report.push(
                    std_name,
                    match pdf_a {
                        PdfALevel::A1b => "ISO 19005-1, 6.3.5",
                        PdfALevel::A4 | PdfALevel::A4f => "ISO 19005-4, 6.2.10.4",
                        _ => "ISO 19005-2, 6.2.11.4",
                    },
                    format!("font '{font_name}' is not embedded"),
                    None,
                );
            }

            if pdf_a.requires_unicode() && self.missing_unicode_glyphs > 0 {
                report.push(
                    std_name,
                    if matches!(pdf_a, PdfALevel::A4 | PdfALevel::A4f) {
                        "ISO 19005-4, 6.2.10.7"
                    } else {
                        "ISO 19005-2, 6.2.11.7.2"
                    },
                    format!(
                        "{} glyph(s) lack a valid Unicode mapping in ToUnicode",
                        self.missing_unicode_glyphs
                    ),
                    None,
                );
            }

            if self.has_attachments {
                match pdf_a {
                    PdfALevel::A1b => report.push(
                        std_name,
                        "ISO 19005-1, 6.1.11",
                        "embedded file attachments are forbidden in PDF/A-1b",
                        None,
                    ),
                    PdfALevel::A2b | PdfALevel::A2u => report.push(
                        std_name,
                        "ISO 19005-2, 6.8",
                        "non-PDF/A embedded files are forbidden in PDF/A-2; use PDF/A-3b or PDF/A-4f for arbitrary attachments",
                        None,
                    ),
                    PdfALevel::A4 => report.push(
                        std_name,
                        "ISO 19005-4, 6.8",
                        "embedded files are forbidden in plain PDF/A-4; use PDF/A-4f or PDF/A-3b",
                        None,
                    ),
                    PdfALevel::A3b | PdfALevel::A4f => {
                        let clause = if pdf_a == PdfALevel::A4f {
                            "ISO 19005-4, 6.8"
                        } else {
                            "ISO 19005-3, 6.8"
                        };
                        if self.attachments_missing_af_rel > 0 {
                            report.push(
                                std_name,
                                clause,
                                "every embedded file must specify /AFRelationship",
                                None,
                            );
                        }
                        if self.attachments_missing_mime > 0 {
                            report.push(
                                std_name,
                                clause,
                                "every embedded file stream must specify a MIME /Subtype",
                                None,
                            );
                        }
                    }
                }
            }

            if self.has_forbidden_actions {
                report.push(
                    std_name,
                    match pdf_a {
                        PdfALevel::A1b => "ISO 19005-1, 6.6.1",
                        PdfALevel::A4 | PdfALevel::A4f => "ISO 19005-4, 6.6.1",
                        _ => "ISO 19005-2, 6.6.1",
                    },
                    "Launch, JavaScript, and other non-archival actions are forbidden in PDF/A",
                    None,
                );
            }
        }

        if let Some(pdf_ua) = target.pdf_ua {
            let std_name = pdf_ua.label();
            let base_clause = if pdf_ua == PdfUaLevel::Ua2 {
                "ISO 14289-2, 8.2"
            } else {
                "ISO 14289-1, 7.1"
            };
            if pdf_ua == PdfUaLevel::Ua2 && version < PdfVersion::new(2, 0) {
                report.push(
                    std_name,
                    "ISO 14289-2, 8.1",
                    format!("PDF/UA-2 requires PDF 2.0, found {version}"),
                    None,
                );
            }
            if !self.has_structure {
                report.push(
                    std_name,
                    base_clause,
                    "document must be a tagged PDF with a non-empty structure tree (/StructTreeRoot)",
                    None,
                );
            }
            if self.has_untagged_content {
                report.push(
                    std_name,
                    base_clause,
                    "all real page content must be enclosed in structure tags or marked as /Artifact",
                    None,
                );
            }
            if title.is_none_or(|t| t.trim().is_empty()) {
                report.push(
                    std_name,
                    base_clause,
                    "document must have a non-empty title in XMP (dc:title)",
                    None,
                );
            }
            if !display_doc_title {
                report.push(
                    std_name,
                    base_clause,
                    "ViewerPreferences must set /DisplayDocTitle true",
                    None,
                );
            }
            if language.is_none_or(|l| l.trim().is_empty()) {
                report.push(
                    std_name,
                    if pdf_ua == PdfUaLevel::Ua2 {
                        "ISO 14289-2, 8.2.1"
                    } else {
                        "ISO 14289-1, 7.2"
                    },
                    "document catalog must specify a natural language tag (/Lang)",
                    None,
                );
            }
            for font_name in &self.unembedded_fonts {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.21.4.1",
                    format!("font '{font_name}' must be embedded for PDF/UA"),
                    None,
                );
            }
            if self.has_text && self.missing_unicode_glyphs > 0 {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.21.7",
                    format!(
                        "{} glyph(s) cannot be mapped to Unicode",
                        self.missing_unicode_glyphs
                    ),
                    None,
                );
            }
            if self.figures_missing_alt > 0 {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.3",
                    format!(
                        "{} Figure element(s) lack alternate text (/Alt) or /ActualText",
                        self.figures_missing_alt
                    ),
                    None,
                );
            }
            if self.links_missing_alt > 0 {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.18.5",
                    format!(
                        "{} Link annotation(s) lack a /Contents description",
                        self.links_missing_alt
                    ),
                    None,
                );
            }
            for &(from, to) in &self.heading_skips {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.4.2",
                    format!("heading level skipped from H{from} directly to H{to}"),
                    None,
                );
            }
            if self.tables_without_headers > 0 {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.5",
                    format!(
                        "{} Table element(s) have no table header cells (TH)",
                        self.tables_without_headers
                    ),
                    None,
                );
            }
        }

        report
    }
}

/// Inspects `file` against `target` and returns a plain-language [`ConformanceReport`] listing
/// every violated clause.
#[must_use]
pub fn check_conformance(file: &File, target: Conformance) -> ConformanceReport {
    let mut report = ConformanceReport::new(target);

    if target.required_version().is_none() {
        report.push(
            "PDF/A+UA",
            "ISO 19005 / ISO 14289",
            format!("{target} combines incompatible PDF version requirements"),
            None,
        );
        return report;
    }

    let root = file.root();
    let version = file.version();
    let xmp_stream = match file.get(&root, "Metadata") {
        Object::Stream(stream) => Some(stream),
        _ => None,
    };
    let xmp_packet = xmp_stream
        .as_ref()
        .and_then(|s| XmpPacket::parse(&file.stream_bytes(s).data).ok());

    if let Some(pdf_a) = target.pdf_a {
        check_pdf_a_file(
            file,
            &root,
            version,
            pdf_a,
            xmp_stream.as_deref(),
            xmp_packet.as_ref(),
            &mut report,
        );
    }

    if let Some(pdf_ua) = target.pdf_ua {
        check_pdf_ua_file(
            file,
            &root,
            version,
            pdf_ua,
            xmp_packet.as_ref(),
            &mut report,
        );
    }

    report
}

fn check_pdf_a_file(
    file: &File,
    root: &Dict,
    version: PdfVersion,
    pdf_a: PdfALevel,
    xmp_stream: Option<&Stream>,
    xmp: Option<&XmpPacket>,
    report: &mut ConformanceReport,
) {
    let std_name = pdf_a.label();

    // Encryption forbidden in all PDF/A parts.
    if file.access().is_some() || file.trailer().contains_key("Encrypt") {
        report.push(
            std_name,
            match pdf_a {
                PdfALevel::A1b => "ISO 19005-1, 6.1.3",
                PdfALevel::A4 | PdfALevel::A4f => "ISO 19005-4, 6.1.3",
                _ => "ISO 19005-2, 6.1.3",
            },
            "encryption is forbidden in PDF/A files",
            None,
        );
    }

    // Version check.
    match pdf_a {
        PdfALevel::A1b if version != PdfVersion::new(1, 4) => report.push(
            std_name,
            "ISO 19005-1, 6.1.2",
            format!("PDF/A-1b requires PDF version 1.4, found {version}"),
            None,
        ),
        PdfALevel::A4 | PdfALevel::A4f if version != PdfVersion::new(2, 0) => report.push(
            std_name,
            "ISO 19005-4, 6.1.2",
            format!("{std_name} requires PDF version 2.0, found {version}"),
            None,
        ),
        PdfALevel::A2b | PdfALevel::A2u | PdfALevel::A3b if version > PdfVersion::new(1, 7) => {
            report.push(
                std_name,
                "ISO 19005-2, 6.1.2",
                format!("{std_name} requires PDF version 1.7 or earlier, found {version}"),
                None,
            );
        }
        _ => {}
    }

    // Trailer /ID required.
    let has_id = file
        .get(file.trailer(), "ID")
        .as_array()
        .is_some_and(|arr| arr.len() == 2);
    if !has_id {
        report.push(
            std_name,
            "ISO 19005-1, 6.1.3",
            "file trailer must contain a two-element /ID array",
            None,
        );
    }

    // OutputIntent validation.
    let mut output_intent_space: Option<IccSpace> = None;
    let mut output_intent_v4 = false;
    if let Object::Array(intents) = file.get(root, "OutputIntents") {
        for item in intents.iter() {
            let resolved = file.resolve(item);
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            let is_pdfa_oi = file
                .get(dict, "S")
                .as_name()
                .is_some_and(|n| *n == "GTS_PDFA1");
            if !is_pdfa_oi {
                continue;
            }
            if let Object::Stream(profile_stream) = file.get(dict, "DestOutputProfile") {
                let bytes = file.stream_bytes(&profile_stream).data;
                match IccProfile::parse(&bytes) {
                    Ok(profile) => {
                        output_intent_space = Some(profile.space());
                        if profile.version().0 >= 4 {
                            output_intent_v4 = true;
                        }
                    }
                    Err(_) => {
                        report.push(
                            std_name,
                            "ISO 19005-1, 6.2.2",
                            "OutputIntent /DestOutputProfile is not a valid ICC profile",
                            item.as_reference(),
                        );
                    }
                }
            }
        }
    }
    if pdf_a == PdfALevel::A1b && output_intent_v4 {
        report.push(
            std_name,
            "ISO 19005-1, 6.2.2",
            "PDF/A-1b OutputIntent must use an ICC v2 profile, not ICC v4",
            None,
        );
    }

    // Scan all indirect objects for forbidden filters, object streams, transparency, fonts,
    // external files, ICC v4 profiles, and actions.
    let mut uses_device_gray = false;
    let mut uses_device_rgb = false;
    let mut uses_device_cmyk = false;
    let mut found_transparency = false;
    let mut visited_substreams: HashSet<ObjRef> = HashSet::new();
    let mut af_referenced_nums: HashSet<u32> = HashSet::new();
    let mut has_inline_af = false;
    let mut collect_af = |dict: &Dict| {
        if let Some(af_obj) = dict.get("AF")
            && let Some(arr) = file.resolve(af_obj).as_array()
        {
            for entry in arr {
                if let Some(r) = entry.as_reference() {
                    af_referenced_nums.insert(r.number);
                } else if entry.as_dict().is_some() {
                    has_inline_af = true;
                }
            }
        }
    };
    collect_af(root);

    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        if let Object::Stream(stream) = &obj {
            let dict = &stream.dict;
            if pdf_a == PdfALevel::A1b && (dict.is_type("ObjStm") || dict.is_type("XRef")) {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.1.4",
                    "object streams and cross-reference streams are forbidden in PDF/A-1b",
                    Some(id),
                );
            }
            if dict.contains_key("F") || dict.contains_key("FFilter") {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.1.7",
                    "external stream files (/F) are forbidden in PDF/A",
                    Some(id),
                );
            }
            for filter in file.stream_filters(stream) {
                if filter.name == "LZWDecode" {
                    report.push(
                        std_name,
                        "ISO 19005-1, 6.1.10",
                        "LZWDecode filter is forbidden in PDF/A",
                        Some(id),
                    );
                }
                if pdf_a == PdfALevel::A1b
                    && (filter.name == "JPXDecode" || filter.name == "JBIG2Decode")
                {
                    report.push(
                        std_name,
                        "ISO 19005-1, 6.1.10",
                        format!("{} filter is forbidden in PDF/A-1b", filter.name),
                        Some(id),
                    );
                }
            }
            if dict
                .get("Subtype")
                .and_then(Object::as_name)
                .is_some_and(|n| *n == "Image")
            {
                if dict.contains_key("SMask") {
                    found_transparency = true;
                }
                note_color_space(
                    file,
                    &file.get(dict, "ColorSpace"),
                    &mut uses_device_gray,
                    &mut uses_device_rgb,
                    &mut uses_device_cmyk,
                );
            }
            if dict
                .get("Subtype")
                .and_then(Object::as_name)
                .is_some_and(|n| *n == "Form")
                && let Some(group) = file.get(dict, "Group").as_dict()
                && file
                    .get(group, "S")
                    .as_name()
                    .is_some_and(|n| *n == "Transparency")
            {
                found_transparency = true;
            }
            // ICC profile streams have /N in 1..=4 without /Subtype /Image.
            if pdf_a == PdfALevel::A1b
                && dict.contains_key("N")
                && !dict.contains_key("Subtype")
                && !dict.is_type("ObjStm")
            {
                let data = file.stream_bytes(stream).data;
                if let Ok(profile) = IccProfile::parse(&data)
                    && profile.version().0 >= 4
                {
                    report.push(
                        std_name,
                        "ISO 19005-1, 6.2.2",
                        "embedded ICC profile uses ICC v4, which is forbidden in PDF/A-1b",
                        Some(id),
                    );
                }
            }
        }

        let Some(dict) = obj.as_dict() else {
            continue;
        };
        collect_af(dict);

        // Check ExtGState transparency & forbidden keys.
        if dict.is_type("ExtGState")
            || dict.contains_key("ca")
            || dict.contains_key("CA")
            || dict.contains_key("BM")
        {
            if let Some(ca) = file.get(dict, "ca").as_f64()
                && ca < 1.0 - 1e-6
            {
                found_transparency = true;
            }
            if let Some(ca) = file.get(dict, "CA").as_f64()
                && ca < 1.0 - 1e-6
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
            if let Some(tr) = dict.get("TR") {
                let resolved = file.resolve(tr);
                if !resolved.is_null() && resolved.as_name().is_none_or(|n| *n != "Identity") {
                    report.push(
                        std_name,
                        "ISO 19005-1, 6.2.8",
                        "non-identity transfer function (/TR) is forbidden in PDF/A",
                        Some(id),
                    );
                }
            }
        }

        // Check pages for transparency group and device color spaces in content/resources,
        // recursively walking Form XObjects, annotation `/AP` streams, and tiling `/Pattern`s.
        if dict.is_type("Page") {
            if let Some(group) = file.get(dict, "Group").as_dict()
                && file
                    .get(group, "S")
                    .as_name()
                    .is_some_and(|n| *n == "Transparency")
            {
                found_transparency = true;
            }
            walk_page_and_nested_streams(
                file,
                dict,
                &mut visited_substreams,
                &mut uses_device_gray,
                &mut uses_device_rgb,
                &mut uses_device_cmyk,
                &mut found_transparency,
            );
        }

        // Check fonts: embedding, CIDToGIDMap, ToUnicode.
        if dict.is_type("Font") {
            check_font_dict(file, id, dict, pdf_a, std_name, report);
        }

        // Check actions.
        if let Some(action_type) = file.get(dict, "S").as_name()
            && matches!(
                action_type.as_bytes(),
                b"Launch"
                    | b"Sound"
                    | b"Movie"
                    | b"ResetForm"
                    | b"ImportData"
                    | b"JavaScript"
                    | b"SetState"
                    | b"NOP"
            )
        {
            report.push(
                std_name,
                match pdf_a {
                    PdfALevel::A1b => "ISO 19005-1, 6.6.1",
                    PdfALevel::A4 | PdfALevel::A4f => "ISO 19005-4, 6.6.1",
                    _ => "ISO 19005-2, 6.6.1",
                },
                format!(
                    "action type /{} is forbidden in PDF/A",
                    action_type.to_text()
                ),
                Some(id),
            );
        }
    }

    if !pdf_a.allows_transparency() && found_transparency {
        report.push(
            std_name,
            "ISO 19005-1, 6.4",
            "transparency (alpha < 1, non-normal blend modes, soft masks, or transparency groups) is forbidden in PDF/A-1b",
            None,
        );
    }

    check_device_colors(
        report,
        std_name,
        pdf_a,
        uses_device_gray,
        uses_device_rgb,
        uses_device_cmyk,
        output_intent_space,
    );

    // Check attachments in /Names /EmbeddedFiles.
    let attachments = file
        .get(root, "Names")
        .as_dict()
        .map(|names| read_name_tree(file, &file.get(names, "EmbeddedFiles")))
        .unwrap_or_default();
    if !attachments.is_empty() {
        match pdf_a {
            PdfALevel::A1b => report.push(
                std_name,
                "ISO 19005-1, 6.1.11",
                "embedded file attachments are forbidden in PDF/A-1b",
                None,
            ),
            PdfALevel::A2b | PdfALevel::A2u => report.push(
                std_name,
                "ISO 19005-2, 6.8",
                "arbitrary embedded files are forbidden in PDF/A-2 unless each attachment is PDF/A",
                None,
            ),
            PdfALevel::A4 => report.push(
                std_name,
                "ISO 19005-4, 6.8",
                "embedded files are forbidden in plain PDF/A-4; use PDF/A-4f or PDF/A-3b",
                None,
            ),
            PdfALevel::A3b | PdfALevel::A4f => {
                let clause = if pdf_a == PdfALevel::A4f {
                    "ISO 19005-4, 6.8"
                } else {
                    "ISO 19005-3, 6.8"
                };
                for (_, val) in &attachments {
                    let is_associated = match val.as_reference() {
                        Some(r) => af_referenced_nums.contains(&r.number),
                        None => has_inline_af,
                    };
                    if !is_associated {
                        report.push(
                            std_name,
                            clause,
                            "embedded file specification must be associated via an /AF array",
                            val.as_reference(),
                        );
                    }
                    let resolved = file.resolve(val);
                    if let Some(fs_dict) = resolved.as_dict() {
                        if !fs_dict.contains_key("AFRelationship") {
                            report.push(
                                std_name,
                                clause,
                                "embedded file specification must include /AFRelationship",
                                val.as_reference(),
                            );
                        }
                        if let Some(ef) = file.get(fs_dict, "EF").as_dict()
                            && let Object::Stream(ef_stream) = file.get(ef, "F")
                            && !ef_stream.dict.contains_key("Subtype")
                        {
                            report.push(
                                std_name,
                                clause,
                                "embedded file stream must specify a MIME /Subtype",
                                val.as_reference(),
                            );
                        }
                    }
                }
            }
        }
    }

    // Check XMP metadata stream.
    match xmp_stream {
        None => report.push(
            std_name,
            "ISO 19005-1, 6.7.2",
            "catalog must contain an XMP /Metadata stream",
            None,
        ),
        Some(stream) => {
            if !file.stream_filters(stream).is_empty() {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.7.2",
                    "catalog /Metadata XMP stream must not be compressed or filtered",
                    None,
                );
            }
            match xmp {
                None => report.push(
                    std_name,
                    "ISO 19005-1, 6.7.2",
                    "catalog /Metadata stream is not a valid XMP packet",
                    None,
                ),
                Some(packet) => {
                    let part_ok = packet.pdfa_part == Some(pdf_a.part());
                    let conf_ok = match pdf_a.conformance_letter() {
                        Some(expected) => packet
                            .pdfa_conformance
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case(expected)),
                        None => packet.pdfa_conformance.is_none(),
                    };
                    if !part_ok || !conf_ok {
                        report.push(
                            std_name,
                            "ISO 19005-1, 6.7.11",
                            format!(
                                "XMP pdfaid identification does not match {std_name} (found part={:?}, conformance={:?})",
                                packet.pdfa_part, packet.pdfa_conformance
                            ),
                            None,
                        );
                    }
                    check_info_xmp_sync(file, pdf_a, std_name, packet, report);
                }
            }
        }
    }
}

fn check_font_dict(
    file: &File,
    id: ObjRef,
    dict: &Dict,
    pdf_a: PdfALevel,
    std_name: &'static str,
    report: &mut ConformanceReport,
) {
    let subtype = file.get(dict, "Subtype");
    let Some(subtype) = subtype.as_name() else {
        return;
    };
    if *subtype == "Type3" {
        if pdf_a.requires_unicode() && !dict.contains_key("ToUnicode") {
            report.push(
                std_name,
                "ISO 19005-2, 6.2.11.7.2",
                "Type 3 font must include a /ToUnicode CMap",
                Some(id),
            );
        }
        return;
    }
    if *subtype == "Type0" {
        if pdf_a.requires_unicode() && !dict.contains_key("ToUnicode") {
            report.push(
                std_name,
                "ISO 19005-2, 6.2.11.7.2",
                "composite Type0 font must include a /ToUnicode CMap",
                Some(id),
            );
        }
        return;
    }
    // Simple fonts (Type1, TrueType, MMType1) and CIDFonts (CIDFontType0, CIDFontType2) must have
    // a FontDescriptor with an embedded FontFile/FontFile2/FontFile3 stream.
    let descriptor = file.get(dict, "FontDescriptor");
    let embedded = descriptor.as_dict().is_some_and(|fd| {
        fd.contains_key("FontFile") || fd.contains_key("FontFile2") || fd.contains_key("FontFile3")
    });
    if !embedded {
        let name = file
            .get(dict, "BaseFont")
            .as_name()
            .map_or_else(|| "unnamed".to_owned(), |n| n.to_text().into_owned());
        report.push(
            std_name,
            match pdf_a {
                PdfALevel::A1b => "ISO 19005-1, 6.3.5",
                PdfALevel::A4 | PdfALevel::A4f => "ISO 19005-4, 6.2.10.4",
                _ => "ISO 19005-2, 6.2.11.4",
            },
            format!("font '{name}' is not embedded"),
            Some(id),
        );
    }
    if *subtype == "CIDFontType2" && !dict.contains_key("CIDToGIDMap") {
        report.push(
            std_name,
            "ISO 19005-1, 6.3.3.2",
            "CIDFontType2 font must specify /CIDToGIDMap",
            Some(id),
        );
    }
    if pdf_a.requires_unicode()
        && matches!(subtype.as_bytes(), b"Type1" | b"TrueType" | b"MMType1")
        && !dict.contains_key("ToUnicode")
    {
        let has_standard_enc = file
            .get(dict, "Encoding")
            .as_name()
            .is_some_and(|n| matches!(n.as_bytes(), b"WinAnsiEncoding" | b"MacRomanEncoding"));
        if !has_standard_enc {
            report.push(
                std_name,
                "ISO 19005-2, 6.2.11.7.2",
                "simple font without WinAnsi/MacRoman encoding must include /ToUnicode",
                Some(id),
            );
        }
    }
}

fn check_device_colors(
    report: &mut ConformanceReport,
    std_name: &'static str,
    pdf_a: PdfALevel,
    uses_gray: bool,
    uses_rgb: bool,
    uses_cmyk: bool,
    oi_space: Option<IccSpace>,
) {
    let clause = match pdf_a {
        PdfALevel::A1b => "ISO 19005-1, 6.2.3",
        PdfALevel::A4 | PdfALevel::A4f => "ISO 19005-4, 6.2.4",
        _ => "ISO 19005-2, 6.2.4",
    };
    if uses_rgb && oi_space != Some(IccSpace::Rgb) {
        report.push(
            std_name,
            clause,
            "DeviceRGB is used without an RGB GTS_PDFA1 OutputIntent",
            None,
        );
    }
    if uses_cmyk && oi_space != Some(IccSpace::Cmyk) {
        report.push(
            std_name,
            clause,
            "DeviceCMYK is used without a CMYK GTS_PDFA1 OutputIntent",
            None,
        );
    }
    if uses_gray && oi_space.is_none() {
        report.push(
            std_name,
            clause,
            "DeviceGray is used without a GTS_PDFA1 OutputIntent",
            None,
        );
    }
}

fn check_info_xmp_sync(
    file: &File,
    pdf_a: PdfALevel,
    std_name: &'static str,
    xmp: &XmpPacket,
    report: &mut ConformanceReport,
) {
    let info = file.get(file.trailer(), "Info");
    let Some(info) = info.as_dict() else {
        return;
    };
    if matches!(pdf_a, PdfALevel::A4 | PdfALevel::A4f) {
        for (key, _) in info.iter() {
            if *key != "ModDate" && *key != "CreationDate" {
                report.push(
                    std_name,
                    "ISO 19005-4, 6.1.3",
                    format!(
                        "PDF/A-4 forbids /Info entry /{} (only /ModDate and /CreationDate are allowed)",
                        key.to_text()
                    ),
                    None,
                );
            }
        }
        return;
    }

    let info_text = |key: &str| {
        file.get(info, key)
            .as_string()
            .map(|s| s.to_text().trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let pairs: [(&str, Option<&str>); 4] = [
        ("Title", xmp.title.as_deref()),
        ("Subject", xmp.description.as_deref()),
        ("Creator", xmp.creator_tool.as_deref()),
        ("Producer", xmp.producer.as_deref()),
    ];
    for (info_key, xmp_val) in pairs {
        if let Some(info_val) = info_text(info_key)
            && xmp_val.map(str::trim) != Some(info_val.as_str())
        {
            report.push(
                std_name,
                "ISO 19005-1, 6.7.3",
                format!("/Info /{info_key} does not match the corresponding XMP metadata property"),
                None,
            );
        }
    }
    for (info_key, xmp_date) in [
        ("CreationDate", xmp.create_date.as_deref()),
        ("ModDate", xmp.modify_date.as_deref()),
    ] {
        if let Some(info_str) = info_text(info_key) {
            let info_parsed = PdfDate::parse(&info_str);
            let xmp_parsed = xmp_date.and_then(parse_xmp_date);
            if info_parsed.is_some()
                && info_parsed.map(|d| d.to_unix()) != xmp_parsed.map(|d| d.to_unix())
            {
                report.push(
                    std_name,
                    "ISO 19005-1, 6.7.3",
                    format!("/Info /{info_key} timestamp disagrees with XMP date"),
                    None,
                );
            }
        }
    }
}

fn check_pdf_ua_file(
    file: &File,
    root: &Dict,
    version: PdfVersion,
    pdf_ua: PdfUaLevel,
    xmp: Option<&XmpPacket>,
    report: &mut ConformanceReport,
) {
    let std_name = pdf_ua.label();
    let clause_main = if pdf_ua == PdfUaLevel::Ua2 {
        "ISO 14289-2, 8.2"
    } else {
        "ISO 14289-1, 7.1"
    };

    if pdf_ua == PdfUaLevel::Ua2 && version < PdfVersion::new(2, 0) {
        report.push(
            std_name,
            "ISO 14289-2, 8.1",
            format!("PDF/UA-2 requires PDF 2.0, found {version}"),
            None,
        );
    }

    // XMP pdfuaid claim & dc:title.
    match xmp {
        None => report.push(
            std_name,
            clause_main,
            "catalog must contain a valid XMP /Metadata stream with pdfuaid identification",
            None,
        ),
        Some(packet) => {
            if packet.pdfua_part != Some(pdf_ua.part()) {
                report.push(
                    std_name,
                    clause_main,
                    format!("XMP pdfuaid:part must be {} for {std_name}", pdf_ua.part()),
                    None,
                );
            }
            if packet.title.as_deref().is_none_or(|t| t.trim().is_empty()) {
                report.push(
                    std_name,
                    clause_main,
                    "XMP metadata must specify a non-empty dc:title",
                    None,
                );
            }
        }
    }

    // /MarkInfo << /Marked true >>.
    let marked = file
        .get(root, "MarkInfo")
        .as_dict()
        .and_then(|d| file.get(d, "Marked").as_bool())
        == Some(true);
    if !marked {
        report.push(
            std_name,
            clause_main,
            "catalog /MarkInfo must set /Marked true",
            None,
        );
    }

    // /ViewerPreferences << /DisplayDocTitle true >>.
    let display_title = file
        .get(root, "ViewerPreferences")
        .as_dict()
        .and_then(|d| file.get(d, "DisplayDocTitle").as_bool())
        == Some(true);
    if !display_title {
        report.push(
            std_name,
            clause_main,
            "catalog /ViewerPreferences must set /DisplayDocTitle true",
            None,
        );
    }

    // /Lang required.
    let has_lang = file
        .get(root, "Lang")
        .as_string()
        .is_some_and(|s| !s.to_text().trim().is_empty());
    if !has_lang {
        report.push(
            std_name,
            if pdf_ua == PdfUaLevel::Ua2 {
                "ISO 14289-2, 8.2.1"
            } else {
                "ISO 14289-1, 7.2"
            },
            "catalog must specify a primary natural language (/Lang)",
            None,
        );
    }

    // /StructTreeRoot inspection.
    let struct_root = file.get(root, "StructTreeRoot");
    match struct_root.as_dict() {
        None => report.push(
            std_name,
            clause_main,
            "catalog must contain a /StructTreeRoot structure tree",
            None,
        ),
        Some(sr) => {
            inspect_structure_tree(file, sr, std_name, report);
        }
    }

    // Font embedding & Unicode checks for PDF/UA.
    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        if dict.is_type("Font") {
            let subtype = file.get(dict, "Subtype");
            let Some(subtype) = subtype.as_name() else {
                continue;
            };
            if *subtype == "Type0" && !dict.contains_key("ToUnicode") {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.21.7",
                    "Type0 font must provide a /ToUnicode CMap for PDF/UA",
                    Some(id),
                );
            } else if matches!(
                subtype.as_bytes(),
                b"Type1" | b"TrueType" | b"MMType1" | b"CIDFontType0" | b"CIDFontType2"
            ) {
                let embedded = file
                    .get(dict, "FontDescriptor")
                    .as_dict()
                    .is_some_and(|fd| {
                        fd.contains_key("FontFile")
                            || fd.contains_key("FontFile2")
                            || fd.contains_key("FontFile3")
                    });
                if !embedded {
                    report.push(
                        std_name,
                        "ISO 14289-1, 7.21.4.1",
                        "all fonts must be embedded in PDF/UA",
                        Some(id),
                    );
                }
            }
        }
        // Check pages with annotations have /Tabs /S and link annotations have /Contents.
        if dict.is_type("Page")
            && let Object::Array(annots) = file.get(dict, "Annots")
            && !annots.is_empty()
        {
            let tabs_s = file.get(dict, "Tabs").as_name().is_some_and(|n| *n == "S");
            if !tabs_s {
                report.push(
                    std_name,
                    "ISO 14289-1, 7.18.3",
                    "pages with annotations must set /Tabs /S for structure tab order",
                    Some(id),
                );
            }
            for annot in annots.iter() {
                let resolved = file.resolve(annot);
                if let Some(ad) = resolved.as_dict()
                    && file
                        .get(ad, "Subtype")
                        .as_name()
                        .is_some_and(|n| *n == "Link")
                {
                    let has_contents = file
                        .get(ad, "Contents")
                        .as_string()
                        .is_some_and(|s| !s.to_text().trim().is_empty());
                    if !has_contents {
                        report.push(
                            std_name,
                            "ISO 14289-1, 7.18.5",
                            "Link annotation must have a /Contents alternate description",
                            annot.as_reference(),
                        );
                    }
                }
            }
        }
    }
}

fn inspect_structure_tree(
    file: &File,
    struct_root: &Dict,
    std_name: &'static str,
    report: &mut ConformanceReport,
) {
    let role_map = file.get(struct_root, "RoleMap");
    let role_map = role_map.as_dict();
    let Some(k) = struct_root.get("K") else {
        report.push(
            std_name,
            "ISO 14289-1, 7.1",
            "/StructTreeRoot has no child elements (/K)",
            None,
        );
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
        let resolved = file.resolve(&item);
        match resolved {
            Object::Array(kids) => {
                for kid in kids.iter().rev() {
                    stack.push(kid.clone());
                }
            }
            Object::Dict(dict) => {
                if let Some(s_name) = file.get(&dict, "S").as_name() {
                    let role = resolve_role(file, role_map, s_name.to_text().as_ref());
                    if role == Some(StructureRole::Figure) {
                        let has_alt = file
                            .get(&dict, "Alt")
                            .as_string()
                            .is_some_and(|s| !s.to_text().trim().is_empty())
                            || file
                                .get(&dict, "ActualText")
                                .as_string()
                                .is_some_and(|s| !s.to_text().trim().is_empty());
                        if !has_alt {
                            report.push(
                                std_name,
                                "ISO 14289-1, 7.3",
                                "Figure structure element must provide /Alt or /ActualText",
                                id,
                            );
                        }
                    }
                    if let Some(level) = heading_level(role) {
                        if let Some(prev) = last_heading
                            && level > prev + 1
                        {
                            report.push(
                                std_name,
                                "ISO 14289-1, 7.4.2",
                                format!("heading level skipped from H{prev} to H{level}"),
                                id,
                            );
                        }
                        last_heading = Some(level);
                    }
                    if role == Some(StructureRole::Table)
                        && !subtree_has_role(file, &dict, role_map, StructureRole::TableHeader)
                    {
                        report.push(
                            std_name,
                            "ISO 14289-1, 7.5",
                            "Table structure element must contain at least one header cell (TH)",
                            id,
                        );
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

fn resolve_role(file: &File, role_map: Option<&Dict>, name: &str) -> Option<StructureRole> {
    let mut current = name.to_owned();
    for _ in 0..16 {
        if let Some(role) = StructureRole::from_name(&current) {
            return Some(role);
        }
        let next = role_map.and_then(|map| {
            let val = file.get(map, &current);
            val.as_name().map(|n| n.to_text().into_owned())
        })?;
        current = next;
    }
    None
}

fn heading_level(role: Option<StructureRole>) -> Option<u8> {
    match role? {
        StructureRole::H1 => Some(1),
        StructureRole::H2 => Some(2),
        StructureRole::H3 => Some(3),
        StructureRole::H4 => Some(4),
        StructureRole::H5 => Some(5),
        StructureRole::H6 => Some(6),
        _ => None,
    }
}

fn subtree_has_role(
    file: &File,
    start: &Dict,
    role_map: Option<&Dict>,
    wanted: StructureRole,
) -> bool {
    let mut stack = Vec::new();
    if let Some(k) = start.get("K") {
        stack.push(k.clone());
    }
    let mut visited = HashSet::new();
    let mut steps = 0usize;
    while let Some(item) = stack.pop() {
        steps += 1;
        if steps > 4096 {
            break;
        }
        if let Some(id) = item.as_reference()
            && !visited.insert(id.number)
        {
            continue;
        }
        match file.resolve(&item) {
            Object::Array(kids) => {
                for kid in kids.iter() {
                    stack.push(kid.clone());
                }
            }
            Object::Dict(dict) => {
                if let Some(s) = file.get(&dict, "S").as_name()
                    && resolve_role(file, role_map, s.to_text().as_ref()) == Some(wanted)
                {
                    return true;
                }
                if let Some(k) = dict.get("K") {
                    stack.push(k.clone());
                }
            }
            _ => {}
        }
    }
    false
}

fn note_color_space(file: &File, obj: &Object, gray: &mut bool, rgb: &mut bool, cmyk: &mut bool) {
    let resolved = file.resolve(obj);
    let check_name = |name: &str, gray: &mut bool, rgb: &mut bool, cmyk: &mut bool| match name {
        "DeviceGray" | "G" => *gray = true,
        "DeviceRGB" | "RGB" => *rgb = true,
        "DeviceCMYK" | "CMYK" => *cmyk = true,
        _ => {}
    };
    match resolved {
        Object::Name(name) => check_name(&name.to_text(), gray, rgb, cmyk),
        Object::Array(arr) => {
            if let Some(first) = arr.first().and_then(|o| file.resolve(o).as_name().cloned()) {
                match first.as_bytes() {
                    b"DeviceGray" | b"G" => *gray = true,
                    b"DeviceRGB" | b"RGB" => *rgb = true,
                    b"DeviceCMYK" | b"CMYK" => *cmyk = true,
                    b"Indexed" | b"I" => {
                        if let Some(base) = arr.get(1) {
                            note_color_space(file, base, gray, rgb, cmyk);
                        }
                    }
                    b"Separation" | b"DeviceN" | b"NChannel" => {
                        if let Some(alt) = arr.get(2) {
                            note_color_space(file, alt, gray, rgb, cmyk);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn walk_page_and_nested_streams(
    file: &File,
    page: &Dict,
    visited: &mut HashSet<ObjRef>,
    gray: &mut bool,
    rgb: &mut bool,
    cmyk: &mut bool,
    transparency: &mut bool,
) {
    let page_res = file.get(page, "Resources").as_dict().cloned();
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
        scan_content_bytes(file, &bytes, page_res.as_deref(), gray, rgb, cmyk);
    }
    if let Some(res) = page_res.as_deref() {
        walk_resources_recursively(file, res, visited, gray, rgb, cmyk, transparency, 0);
    }

    // Walk annotation `/AP` appearance streams (`/N`, `/R`, `/D`).
    if let Object::Array(annots) = file.get(page, "Annots") {
        for annot_item in annots.iter() {
            let resolved = file.resolve(annot_item);
            let Some(adict) = resolved.as_dict() else {
                continue;
            };
            if let Some(ca) = file.get(adict, "CA").as_f64()
                && ca < 1.0 - 1e-6
            {
                *transparency = true;
            }
            if let Some(bm) = file.get(adict, "BM").as_name()
                && *bm != "Normal"
                && *bm != "Compatible"
            {
                *transparency = true;
            }
            let Some(ap) = file.get(adict, "AP").as_dict().cloned() else {
                continue;
            };
            for key in ["N", "R", "D"] {
                let Some(entry) = ap.get(key) else {
                    continue;
                };
                walk_appearance_entry(
                    file,
                    entry,
                    page_res.as_deref(),
                    visited,
                    gray,
                    rgb,
                    cmyk,
                    transparency,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_appearance_entry(
    file: &File,
    entry: &Object,
    fallback_res: Option<&Dict>,
    visited: &mut HashSet<ObjRef>,
    gray: &mut bool,
    rgb: &mut bool,
    cmyk: &mut bool,
    transparency: &mut bool,
) {
    if let Some(id) = entry.as_reference()
        && !visited.insert(id)
    {
        return;
    }
    match file.resolve(entry) {
        Object::Stream(stream) => {
            walk_form_or_pattern_stream(
                file,
                &stream,
                fallback_res,
                visited,
                gray,
                rgb,
                cmyk,
                transparency,
                0,
            );
        }
        Object::Dict(states) => {
            for (_, state_val) in states.iter() {
                if let Some(sid) = state_val.as_reference()
                    && !visited.insert(sid)
                {
                    continue;
                }
                if let Object::Stream(stream) = file.resolve(state_val) {
                    walk_form_or_pattern_stream(
                        file,
                        &stream,
                        fallback_res,
                        visited,
                        gray,
                        rgb,
                        cmyk,
                        transparency,
                        0,
                    );
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_form_or_pattern_stream(
    file: &File,
    stream: &Stream,
    fallback_res: Option<&Dict>,
    visited: &mut HashSet<ObjRef>,
    gray: &mut bool,
    rgb: &mut bool,
    cmyk: &mut bool,
    transparency: &mut bool,
    depth: usize,
) {
    if depth > 64 {
        return;
    }
    if let Some(group) = file.get(&stream.dict, "Group").as_dict() {
        if file
            .get(group, "S")
            .as_name()
            .is_some_and(|n| *n == "Transparency")
        {
            *transparency = true;
        }
        if let Some(cs) = group.get("CS") {
            note_color_space(file, cs, gray, rgb, cmyk);
        }
    }
    let own_res = file.get(&stream.dict, "Resources").as_dict().cloned();
    let active_res = own_res.as_deref().or(fallback_res);
    let bytes = file.stream_bytes(stream).data;
    scan_content_bytes(file, &bytes, active_res, gray, rgb, cmyk);
    if let Some(res) = own_res.as_deref() {
        walk_resources_recursively(file, res, visited, gray, rgb, cmyk, transparency, depth + 1);
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_resources_recursively(
    file: &File,
    res: &Dict,
    visited: &mut HashSet<ObjRef>,
    gray: &mut bool,
    rgb: &mut bool,
    cmyk: &mut bool,
    transparency: &mut bool,
    depth: usize,
) {
    if depth > 64 || visited.len() > MAX_WALK {
        return;
    }
    if let Some(cs_dict) = file.get(res, "ColorSpace").as_dict() {
        for (_, cs) in cs_dict.iter() {
            note_color_space(file, cs, gray, rgb, cmyk);
        }
    }
    if let Some(gs_dict) = file.get(res, "ExtGState").as_dict() {
        for (_, gs_val) in gs_dict.iter() {
            if let Some(gs) = file.resolve(gs_val).as_dict() {
                if file.get(gs, "ca").as_f64().is_some_and(|v| v < 1.0 - 1e-6)
                    || file.get(gs, "CA").as_f64().is_some_and(|v| v < 1.0 - 1e-6)
                {
                    *transparency = true;
                }
                if let Some(bm) = file.get(gs, "BM").as_name()
                    && *bm != "Normal"
                    && *bm != "Compatible"
                {
                    *transparency = true;
                }
                if let Some(sm) = gs.get("SMask") {
                    let sm_res = file.resolve(sm);
                    if !sm_res.is_null() && sm_res.as_name().is_none_or(|n| *n != "None") {
                        *transparency = true;
                        if let Some(sm_dict) = sm_res.as_dict()
                            && let Some(g) = sm_dict.get("G")
                        {
                            if let Some(gid) = g.as_reference()
                                && !visited.insert(gid)
                            {
                                continue;
                            }
                            if let Object::Stream(g_stream) = file.resolve(g) {
                                walk_form_or_pattern_stream(
                                    file,
                                    &g_stream,
                                    Some(res),
                                    visited,
                                    gray,
                                    rgb,
                                    cmyk,
                                    transparency,
                                    depth + 1,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(sh_dict) = file.get(res, "Shading").as_dict() {
        for (_, sh_val) in sh_dict.iter() {
            if let Some(sd) = file.resolve(sh_val).as_dict()
                && let Some(cs) = sd.get("ColorSpace")
            {
                note_color_space(file, cs, gray, rgb, cmyk);
            }
        }
    }
    if let Some(pat_dict) = file.get(res, "Pattern").as_dict() {
        for (_, pat_val) in pat_dict.iter() {
            if let Some(pid) = pat_val.as_reference()
                && !visited.insert(pid)
            {
                continue;
            }
            match file.resolve(pat_val) {
                Object::Stream(pat_stream) => {
                    walk_form_or_pattern_stream(
                        file,
                        &pat_stream,
                        Some(res),
                        visited,
                        gray,
                        rgb,
                        cmyk,
                        transparency,
                        depth + 1,
                    );
                }
                Object::Dict(pat_d) => {
                    if let Some(sh) = pat_d.get("Shading")
                        && let Some(sd) = file.resolve(sh).as_dict()
                        && let Some(cs) = sd.get("ColorSpace")
                    {
                        note_color_space(file, cs, gray, rgb, cmyk);
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(xobj_dict) = file.get(res, "XObject").as_dict() {
        for (_, xval) in xobj_dict.iter() {
            if let Some(xid) = xval.as_reference()
                && !visited.insert(xid)
            {
                continue;
            }
            if let Object::Stream(xstream) = file.resolve(xval) {
                match file.get(&xstream.dict, "Subtype").as_name() {
                    Some(n) if *n == "Form" => {
                        walk_form_or_pattern_stream(
                            file,
                            &xstream,
                            Some(res),
                            visited,
                            gray,
                            rgb,
                            cmyk,
                            transparency,
                            depth + 1,
                        );
                    }
                    Some(n) if *n == "Image" => {
                        if xstream.dict.contains_key("SMask") {
                            *transparency = true;
                        }
                        if let Some(cs) = xstream.dict.get("ColorSpace") {
                            note_color_space(file, cs, gray, rgb, cmyk);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn scan_content_bytes(
    file: &File,
    bytes: &[u8],
    res: Option<&Dict>,
    gray: &mut bool,
    rgb: &mut bool,
    cmyk: &mut bool,
) {
    let cs = res.map(|d| file.get(d, "ColorSpace"));
    let cs_dict = cs.as_ref().and_then(Object::as_dict);
    let has_def_gray = cs_dict.is_some_and(|d| d.contains_key("DefaultGray"));
    let has_def_rgb = cs_dict.is_some_and(|d| d.contains_key("DefaultRGB"));
    let has_def_cmyk = cs_dict.is_some_and(|d| d.contains_key("DefaultCMYK"));

    for op in OperationParser::new(bytes, 64) {
        match op {
            Operation::Gray(_, _) if !has_def_gray => *gray = true,
            Operation::Rgb(_, _) if !has_def_rgb => *rgb = true,
            Operation::Cmyk(_, _) if !has_def_cmyk => *cmyk = true,
            Operation::ColorSpace(_, name) => match name.as_bytes() {
                b"DeviceGray" if !has_def_gray => *gray = true,
                b"DeviceRGB" if !has_def_rgb => *rgb = true,
                b"DeviceCMYK" if !has_def_cmyk => *cmyk = true,
                _ => {}
            },
            _ => {}
        }
    }
}
