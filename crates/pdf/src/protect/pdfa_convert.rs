//! Archival `PDF/A` conversion, declarative compliance policy checking, and `/Info` to `XMP`
//! metadata synchronization repair (ISO 19005-1..4; ISO 16684-1).
//!
//! - [`convert_to_pdfa`] transforms an existing [`File`] toward a target [`ExtendedPdfAProfile`]
//!   (`1b`, `1a`, `2b`, `2u`, `2a`, `3b`, `3u`, `3a`, `4`, `4e`, `4f`), recording every
//!   [`ConversionAction`] taken and any remaining [`ConformanceViolation`] or [`ConversionBlocker`].
//! - [`check_policy`] evaluates declarative [`PolicyRule`] constraints and returns a [`PolicyReport`].
//! - [`fix_metadata_sync`] repairs `/Info` to `XMP` discrepancies and normalizes malformed `XMP` dates.

use std::fmt;
use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_codec::encode_flate;
use rupdf_color::{IccProfile, IccSpace, IccVersion, ProfileModel, ProfileSpec, write_profile};
use rupdf_font::{FallbackQuery, FontFormat, FontLibrary};

use super::ProtectError;
use super::metadata::{Trapped as ProtectTrapped, read_metadata};
use super::read;
use crate::content::{Operation, OperationParser};
use crate::syntax::write::{EncryptionChange, WriteMode, WriteOptions, write as write_pdf_bytes};
use crate::syntax::{
    Dict, Edit, File, Name, ObjRef, Object, OpenOptions, PdfDate, PdfString, PdfVersion, Stream,
    read_name_tree,
};
use crate::writer::{
    Conformance, ConformanceViolation, ExtendedProfile, PdfALevel, Trapped as WriterTrapped,
    XmpPacket, check_conformance, check_extended_conformance,
};

/// Maximum indirect objects walked while scanning or converting a document.
const MAX_WALK: usize = 100_000;

/// Compression level for newly embedded `ICC` and font streams.
const FLATE_LEVEL: u8 = 6;

/// Target `PDF/A` conformance level for [`convert_to_pdfa`] and [`PolicyRule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ExtendedPdfAProfile {
    /// `PDF/A-1b` (ISO 19005-1 level B, PDF 1.4).
    A1b,
    /// `PDF/A-1a` (ISO 19005-1 level A, PDF 1.4, tagged + Unicode).
    A1a,
    /// `PDF/A-2b` (ISO 19005-2 level B, PDF 1.7).
    #[default]
    A2b,
    /// `PDF/A-2u` (ISO 19005-2 level U, PDF 1.7, Unicode).
    A2u,
    /// `PDF/A-2a` (ISO 19005-2 level A, PDF 1.7, tagged + Unicode).
    A2a,
    /// `PDF/A-3b` (ISO 19005-3 level B, PDF 1.7, associated files).
    A3b,
    /// `PDF/A-3u` (ISO 19005-3 level U, PDF 1.7, associated files + Unicode).
    A3u,
    /// `PDF/A-3a` (ISO 19005-3 level A, PDF 1.7, associated files + tagged + Unicode).
    A3a,
    /// `PDF/A-4` (ISO 19005-4, PDF 2.0).
    A4,
    /// `PDF/A-4e` (ISO 19005-4 engineering profile, PDF 2.0).
    A4e,
    /// `PDF/A-4f` (ISO 19005-4 embedded files profile, PDF 2.0).
    A4f,
}

impl ExtendedPdfAProfile {
    /// Returns the canonical profile label such as `"PDF/A-2u"`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::A1b => "PDF/A-1b",
            Self::A1a => "PDF/A-1a",
            Self::A2b => "PDF/A-2b",
            Self::A2u => "PDF/A-2u",
            Self::A2a => "PDF/A-2a",
            Self::A3b => "PDF/A-3b",
            Self::A3u => "PDF/A-3u",
            Self::A3a => "PDF/A-3a",
            Self::A4 => "PDF/A-4",
            Self::A4e => "PDF/A-4e",
            Self::A4f => "PDF/A-4f",
        }
    }

    /// Returns the ISO 19005 part number (`1`, `2`, `3`, or `4`).
    #[must_use]
    pub const fn part(self) -> u8 {
        match self {
            Self::A1b | Self::A1a => 1,
            Self::A2b | Self::A2u | Self::A2a => 2,
            Self::A3b | Self::A3u | Self::A3a => 3,
            Self::A4 | Self::A4e | Self::A4f => 4,
        }
    }

    /// Returns the `pdfaid:conformance` letter, or `None` for plain `PDF/A-4`.
    #[must_use]
    pub const fn conformance_letter(self) -> Option<&'static str> {
        match self {
            Self::A1b | Self::A2b | Self::A3b => Some("B"),
            Self::A2u | Self::A3u => Some("U"),
            Self::A1a | Self::A2a | Self::A3a => Some("A"),
            Self::A4 => None,
            Self::A4e => Some("E"),
            Self::A4f => Some("F"),
        }
    }

    /// Returns the `pdfaid:rev` year string for `PDF/A-4` variants.
    #[must_use]
    pub const fn revision(self) -> Option<&'static str> {
        match self {
            Self::A4 | Self::A4e | Self::A4f => Some("2020"),
            _ => None,
        }
    }

    /// Returns the required PDF version for this profile.
    #[must_use]
    pub const fn pdf_version(self) -> PdfVersion {
        match self {
            Self::A1b | Self::A1a => PdfVersion::new(1, 4),
            Self::A2b | Self::A2u | Self::A2a | Self::A3b | Self::A3u | Self::A3a => {
                PdfVersion::new(1, 7)
            }
            Self::A4 | Self::A4e | Self::A4f => PdfVersion::new(2, 0),
        }
    }

    /// Returns the preferred `ICC` profile version for output intents.
    #[must_use]
    pub const fn icc_version(self) -> IccVersion {
        match self {
            Self::A1b | Self::A1a => IccVersion::V2,
            _ => IccVersion::V4,
        }
    }

    /// Returns whether this profile permits arbitrary associated embedded files (`/AF`).
    #[must_use]
    pub const fn allows_arbitrary_attachments(self) -> bool {
        matches!(
            self,
            Self::A3b | Self::A3u | Self::A3a | Self::A4e | Self::A4f
        )
    }

    /// Parses a short profile string (`"1b"`, `"2b"`, `"2u"`, `"2a"`, `"3b"`, `"3u"`, `"3a"`,
    /// `"4"`, `"4e"`, `"4f"`, or full `"PDF/A-..."`).
    #[must_use]
    pub fn parse_label(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "1b" | "a1b" | "a-1b" | "pdf/a-1b" | "pdfa-1b" => Some(Self::A1b),
            "1a" | "a1a" | "a-1a" | "pdf/a-1a" | "pdfa-1a" => Some(Self::A1a),
            "2b" | "a2b" | "a-2b" | "pdf/a-2b" | "pdfa-2b" => Some(Self::A2b),
            "2u" | "a2u" | "a-2u" | "pdf/a-2u" | "pdfa-2u" => Some(Self::A2u),
            "2a" | "a2a" | "a-2a" | "pdf/a-2a" | "pdfa-2a" => Some(Self::A2a),
            "3b" | "a3b" | "a-3b" | "pdf/a-3b" | "pdfa-3b" => Some(Self::A3b),
            "3u" | "a3u" | "a-3u" | "pdf/a-3u" | "pdfa-3u" => Some(Self::A3u),
            "3a" | "a3a" | "a-3a" | "pdf/a-3a" | "pdfa-3a" => Some(Self::A3a),
            "4" | "a4" | "a-4" | "pdf/a-4" | "pdfa-4" => Some(Self::A4),
            "4e" | "a4e" | "a-4e" | "pdf/a-4e" | "pdfa-4e" => Some(Self::A4e),
            "4f" | "a4f" | "a-4f" | "pdf/a-4f" | "pdfa-4f" => Some(Self::A4f),
            _ => None,
        }
    }

    fn validate(self, file: &File) -> Vec<ConformanceViolation> {
        match self {
            Self::A1b => check_conformance(file, Conformance::pdf_a(PdfALevel::A1b)).violations,
            Self::A2b => check_conformance(file, Conformance::pdf_a(PdfALevel::A2b)).violations,
            Self::A2u => check_conformance(file, Conformance::pdf_a(PdfALevel::A2u)).violations,
            Self::A3b => check_conformance(file, Conformance::pdf_a(PdfALevel::A3b)).violations,
            Self::A4 => check_conformance(file, Conformance::pdf_a(PdfALevel::A4)).violations,
            Self::A4f => check_conformance(file, Conformance::pdf_a(PdfALevel::A4f)).violations,
            Self::A1a => check_extended_conformance(file, ExtendedProfile::PdfA1a).violations,
            Self::A2a => check_extended_conformance(file, ExtendedProfile::PdfA2a).violations,
            Self::A3a => check_extended_conformance(file, ExtendedProfile::PdfA3a).violations,
            Self::A3u => check_extended_conformance(file, ExtendedProfile::PdfA3u).violations,
            Self::A4e => check_extended_conformance(file, ExtendedProfile::PdfA4e).violations,
        }
    }
}

impl fmt::Display for ExtendedPdfAProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Policy for non-archival PDF actions (`/JavaScript`, `/Launch`, `/Sound`, `/Movie`, etc.)
/// during [`convert_to_pdfa`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum ActionPolicy {
    /// Remove forbidden actions from catalog, pages, annotations, and indirect objects.
    #[default]
    StripForbidden,
    /// Keep actions untouched and report any forbidden action as a conversion blocker.
    KeepForbidden,
}

/// Configuration for [`convert_to_pdfa`].
#[derive(Clone)]
#[non_exhaustive]
pub struct PdfAConvertOptions {
    /// Target `PDF/A` conformance level.
    pub target: ExtendedPdfAProfile,
    /// Optional raw `ICC` profile bytes for the `GTS_PDFA1` `/OutputIntents` stream.
    /// When `None`, an `sRGB` or `CMYK` profile matching the document's device color usage is
    /// generated automatically.
    pub output_intent_icc: Option<Vec<u8>>,
    /// Optional document title written to `/Info /Title` (when allowed) and `XMP` `dc:title`.
    pub title: Option<String>,
    /// Optional `BCP 47` language tag written to `/Catalog /Lang` and `XMP` `dc:language`.
    pub language: Option<String>,
    /// Whether to strip forbidden interactive/multimedia actions during conversion.
    pub strip_forbidden_actions: ActionPolicy,
    /// Optional [`FontLibrary`] used to locate and embed missing font programs when available.
    pub font_library: Option<Arc<FontLibrary>>,
}

impl PdfAConvertOptions {
    /// Creates default conversion options for `target`.
    #[must_use]
    pub const fn new(target: ExtendedPdfAProfile) -> Self {
        Self {
            target,
            output_intent_icc: None,
            title: None,
            language: None,
            strip_forbidden_actions: ActionPolicy::StripForbidden,
            font_library: None,
        }
    }
}

impl Default for PdfAConvertOptions {
    fn default() -> Self {
        Self::new(ExtendedPdfAProfile::A2b)
    }
}

impl fmt::Debug for PdfAConvertOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PdfAConvertOptions")
            .field("target", &self.target)
            .field("has_output_intent_icc", &self.output_intent_icc.is_some())
            .field("title", &self.title)
            .field("language", &self.language)
            .field("strip_forbidden_actions", &self.strip_forbidden_actions)
            .field("has_font_library", &self.font_library.is_some())
            .finish()
    }
}

/// One modification performed by [`convert_to_pdfa`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConversionAction {
    /// Adjusted the PDF version to match the target profile.
    UpdatedPdfVersion {
        /// Version before conversion.
        from: PdfVersion,
        /// Version after conversion.
        to: PdfVersion,
    },
    /// Embedded or replaced a `GTS_PDFA1` `/OutputIntents` entry.
    AddedOutputIntent {
        /// Color space of the embedded `ICC` profile.
        space: String,
        /// Output condition identifier written into `/OutputConditionIdentifier`.
        identifier: String,
    },
    /// Stripped a forbidden PDF action dictionary or trigger entry.
    StrippedForbiddenAction {
        /// Action subtype or trigger key removed.
        action_type: String,
        /// Indirect object affected, if applicable.
        object: Option<ObjRef>,
    },
    /// Added a two-element `/ID` array to the file trailer.
    AddedFileId,
    /// Synchronized `/Info` and catalog `/Metadata` `XMP` packet with `pdfaid` identification.
    SynchronizedXmpAndInfo,
    /// Added missing `/AFRelationship` (and default MIME `/Subtype` if needed) to an embedded file.
    AddedAfRelationship {
        /// Embedded file name.
        filename: String,
        /// Relationship name assigned.
        relationship: String,
    },
    /// Associated embedded files in the catalog `/AF` array.
    AssociatedEmbeddedFiles {
        /// Number of file specifications added to `/AF`.
        count: usize,
    },
    /// Removed `/Info` entries forbidden by `PDF/A-4` (retaining only `/CreationDate` and `/ModDate`).
    CleanedInfoForPdfA4 {
        /// Keys removed from `/Info`.
        removed_keys: Vec<String>,
    },
    /// Embedded a missing font program from the supplied [`FontLibrary`].
    EmbeddedFontFromLibrary {
        /// `PostScript` / base font name.
        font_name: String,
        /// Indirect font dictionary object.
        object: ObjRef,
    },
    /// Set `/Catalog /Lang`.
    SetCatalogLanguage {
        /// `BCP 47` language tag written.
        language: String,
    },
    /// Removed encryption so the archival output is unencrypted.
    RemovedEncryption,
}

/// One unresolved issue that prevented full `PDF/A` conformance.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConversionBlocker {
    /// Standard clause reference.
    pub clause: &'static str,
    /// Plain-language explanation of the blocker.
    pub reason: String,
    /// Indirect object associated with the blocker, if any.
    pub object: Option<ObjRef>,
}

/// Detailed report returned by [`convert_to_pdfa`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConversionReport {
    /// Target `PDF/A` profile requested.
    pub target: ExtendedPdfAProfile,
    /// `true` when post-conversion validation found zero violations.
    pub converted: bool,
    /// All automated remediation actions performed during conversion.
    pub actions_taken: Vec<ConversionAction>,
    /// Any remaining conformance violations reported after conversion.
    pub remaining_violations: Vec<ConformanceViolation>,
    /// Unresolvable blockers extracted from `remaining_violations`.
    pub blockers: Vec<ConversionBlocker>,
}

/// Converts an existing [`File`] toward `options.target` (`PDF/A`), validates the result, and
/// returns the updated [`File`] together with a complete [`ConversionReport`].
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if caller-supplied `ICC` bytes are invalid, or
/// [`ProtectError::Syntax`] if rewriting the file fails.
pub fn convert_to_pdfa(
    file: &File,
    options: &PdfAConvertOptions,
) -> Result<(File, ConversionReport), ProtectError> {
    let target = options.target;
    let target_ver = target.pdf_version();
    let mut actions_taken: Vec<ConversionAction> = Vec::new();
    let mut needs_rewrite = false;
    let orig_ver = file.version();

    let mut edit = Edit::new(file);

    // 1. Track encryption removal (handled during clean rewrite).
    let was_encrypted = file.is_encrypted() || file.trailer().contains_key("Encrypt");
    if was_encrypted {
        edit.set_trailer_entry("Encrypt", None);
        actions_taken.push(ConversionAction::RemovedEncryption);
        needs_rewrite = true;
    }

    // 2. Version compatibility.
    if orig_ver != target_ver {
        if target_ver > orig_ver {
            edit.update_root(|root| {
                root.set("Version", Object::name(target_ver.to_string()));
            });
        } else {
            // Downgrading (for example 1.7 -> 1.4 for PDF/A-1b) requires rewriting the header.
            edit.update_root(|root| {
                root.remove("Version");
            });
            needs_rewrite = true;
        }
        actions_taken.push(ConversionAction::UpdatedPdfVersion {
            from: orig_ver,
            to: target_ver,
        });
    }
    if target.part() == 1 {
        // PDF/A-1 forbids object streams and cross-reference streams.
        let has_obj_or_xref_stm = edit
            .file()
            .object_ids()
            .into_iter()
            .take(MAX_WALK)
            .any(|id| {
                matches!(
                    edit.file().object(id),
                    Object::Stream(s) if s.dict.is_type("ObjStm") || s.dict.is_type("XRef")
                )
            });
        if has_obj_or_xref_stm {
            needs_rewrite = true;
        }
    }

    // 3. Add or validate GTS_PDFA1 /OutputIntents.
    let device_usage = detect_device_colors(edit.file());
    let (icc_bytes, icc_space, icc_id) = choose_output_intent(
        options.output_intent_icc.as_deref(),
        target.icc_version(),
        &device_usage,
    )?;
    if !has_compatible_pdfa_output_intent(edit.file(), target.part() == 1, icc_space) {
        let mut icc_dict = Dict::new();
        icc_dict.set("N", icc_space.components() as i64);
        icc_dict.set("Filter", Object::name("FlateDecode"));
        let icc_ref = edit.add(Stream::new(icc_dict, encode_flate(&icc_bytes, FLATE_LEVEL)));

        let mut oi = Dict::new();
        oi.set("Type", Object::name("OutputIntent"));
        oi.set("S", Object::name("GTS_PDFA1"));
        oi.set("OutputConditionIdentifier", PdfString::from_text(&icc_id));
        oi.set("Info", PdfString::from_text(&icc_id));
        oi.set("RegistryName", PdfString::from_text("http://www.color.org"));
        oi.set("DestOutputProfile", icc_ref);
        let oi_ref = edit.add(oi);
        edit.update_root(|root| {
            root.set("OutputIntents", vec![Object::Reference(oi_ref)]);
        });
        actions_taken.push(ConversionAction::AddedOutputIntent {
            space: format!("{icc_space:?}"),
            identifier: icc_id,
        });
    }

    // 4. Strip forbidden actions when ActionPolicy::StripForbidden is active.
    if options.strip_forbidden_actions == ActionPolicy::StripForbidden {
        strip_forbidden_actions(&mut edit, &mut actions_taken);
    }

    // 5. Try to embed unembedded fonts when a FontLibrary is provided.
    if let Some(lib) = &options.font_library {
        embed_missing_fonts(&mut edit, lib, &mut actions_taken);
    }

    // 6. Ensure /AFRelationship, MIME /Subtype, and catalog /AF for PDF/A-3 / PDF/A-4e / PDF/A-4f.
    if target.allows_arbitrary_attachments() {
        fix_associated_files(&mut edit, &mut actions_taken);
    }

    // 7. Ensure two-element trailer /ID.
    let has_id = edit
        .file()
        .get(edit.file().trailer(), "ID")
        .as_array()
        .is_some_and(|arr| arr.len() == 2);
    if !has_id {
        let digest = sha256(&icc_bytes);
        let id_str = PdfString::new_hex(&digest[..16]);
        edit.set_trailer_entry(
            "ID",
            Some(vec![Object::from(id_str.clone()), Object::from(id_str)].into()),
        );
        actions_taken.push(ConversionAction::AddedFileId);
    }

    // 8. Language tag if requested.
    if let Some(lang) = &options.language
        && !lang.trim().is_empty()
    {
        edit.update_root(|root| {
            root.set("Lang", PdfString::from_text(lang.trim()));
        });
        actions_taken.push(ConversionAction::SetCatalogLanguage {
            language: lang.trim().to_owned(),
        });
    }

    // 9. Synchronize /Info and XMP /Metadata with pdfaid:part / conformance / rev.
    sync_info_and_xmp_for_pdfa(&mut edit, target, options, &mut actions_taken);

    let mut converted_file = edit.commit();

    // 10. Clean rewrite if encryption was removed, PDF/A-1 requires 1.4 without ObjStm, or
    // header version needs exact update.
    if needs_rewrite || (target.part() == 4 && converted_file.version() != PdfVersion::new(2, 0)) {
        let mut raw = write_pdf_bytes(
            &converted_file,
            &WriteOptions {
                mode: WriteMode::Rewrite,
                encryption: EncryptionChange::Remove,
                object_streams: false,
                ..WriteOptions::default()
            },
        )?;
        if raw.starts_with(b"%PDF-") && raw.len() >= 8 {
            let ver_bytes = format!("{}.{}", target_ver.major, target_ver.minor);
            raw[5..8].copy_from_slice(&ver_bytes.as_bytes()[..3]);
        }
        converted_file = File::open(Arc::from(raw), &OpenOptions::default())?;
    }

    let remaining_violations = target.validate(&converted_file);
    let blockers: Vec<ConversionBlocker> = remaining_violations
        .iter()
        .map(|v| ConversionBlocker {
            clause: v.clause,
            reason: v.message.clone(),
            object: v.object,
        })
        .collect();
    let converted = remaining_violations.is_empty();

    Ok((
        converted_file,
        ConversionReport {
            target,
            converted,
            actions_taken,
            remaining_violations,
            blockers,
        },
    ))
}

// =========================================================================
// Declarative Compliance Policy Checker & Metadata Fixer (E-48)
// =========================================================================

/// A single declarative compliance rule evaluated by [`check_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PolicyRule {
    /// Require the document to declare a valid `PDF/A` level in `XMP` and satisfy its checks.
    RequirePdfA,
    /// Require the document to pass a specific [`ExtendedPdfAProfile`].
    RequirePdfAProfile(ExtendedPdfAProfile),
    /// Forbid document encryption.
    ForbidEncryption,
    /// Forbid `JavaScript` actions and `/Names /JavaScript` entries.
    ForbidJavaScript,
    /// Require the document to have at most the specified number of pages.
    MaxPageCount(usize),
    /// Require a non-empty metadata field (`"title"`, `"author"`, `"subject"`, `"keywords"`,
    /// `"creator"`, `"producer"`, `"language"`, or a custom `/Info` key name).
    RequireMetadataField(String),
    /// Require a tagged PDF (`/MarkInfo << /Marked true >>` and `/StructTreeRoot`).
    RequireTagged,
    /// Forbid unembedded fonts.
    ForbidUnembeddedFonts,
    /// Require `/Info /<key>` (or matching `XMP` field) to contain `expected_substring`.
    CustomInfoMatch {
        /// `/Info` dictionary key name.
        key: String,
        /// Required substring.
        expected_substring: String,
    },
}

/// Evaluation result for a single [`PolicyRule`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PolicyFinding {
    /// The rule that was evaluated.
    pub rule: PolicyRule,
    /// `true` if the document satisfied the rule.
    pub passed: bool,
    /// Plain-language outcome summary.
    pub message: String,
}

/// Complete report produced by [`check_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PolicyReport {
    /// `true` when every evaluated rule passed.
    pub passed: bool,
    /// Individual results in rule order.
    pub findings: Vec<PolicyFinding>,
}

/// Evaluates `file` against a slice of declarative [`PolicyRule`] constraints.
#[must_use]
pub fn check_policy(file: &File, rules: &[PolicyRule]) -> PolicyReport {
    let mut findings = Vec::with_capacity(rules.len());
    for rule in rules {
        findings.push(evaluate_policy_rule(file, rule));
    }
    let passed = findings.iter().all(|f| f.passed);
    PolicyReport { passed, findings }
}

fn evaluate_policy_rule(file: &File, rule: &PolicyRule) -> PolicyFinding {
    match rule {
        PolicyRule::RequirePdfA => {
            let Some(packet) = XmpPacket::from_file(file) else {
                return PolicyFinding {
                    rule: rule.clone(),
                    passed: false,
                    message: "no valid XMP /Metadata packet with PDF/A identification found".into(),
                };
            };
            let claimed = match (
                packet.pdfa_part,
                packet
                    .pdfa_conformance
                    .as_deref()
                    .map(str::to_ascii_uppercase)
                    .as_deref(),
            ) {
                (Some(1), Some("A")) => Some(ExtendedPdfAProfile::A1a),
                (Some(1), Some("B")) => Some(ExtendedPdfAProfile::A1b),
                (Some(2), Some("A")) => Some(ExtendedPdfAProfile::A2a),
                (Some(2), Some("U")) => Some(ExtendedPdfAProfile::A2u),
                (Some(2), Some("B")) => Some(ExtendedPdfAProfile::A2b),
                (Some(3), Some("A")) => Some(ExtendedPdfAProfile::A3a),
                (Some(3), Some("U")) => Some(ExtendedPdfAProfile::A3u),
                (Some(3), Some("B")) => Some(ExtendedPdfAProfile::A3b),
                (Some(4), Some("E")) => Some(ExtendedPdfAProfile::A4e),
                (Some(4), Some("F")) => Some(ExtendedPdfAProfile::A4f),
                (Some(4), None) => Some(ExtendedPdfAProfile::A4),
                _ => None,
            };
            match claimed {
                None => PolicyFinding {
                    rule: rule.clone(),
                    passed: false,
                    message: "XMP packet does not declare a recognized PDF/A profile".into(),
                },
                Some(profile) => {
                    let violations = profile.validate(file);
                    if violations.is_empty() {
                        PolicyFinding {
                            rule: rule.clone(),
                            passed: true,
                            message: format!("document satisfies claimed {profile}"),
                        }
                    } else {
                        PolicyFinding {
                            rule: rule.clone(),
                            passed: false,
                            message: format!(
                                "claimed {profile} failed with {} violation(s): {}",
                                violations.len(),
                                violations[0].message
                            ),
                        }
                    }
                }
            }
        }
        PolicyRule::RequirePdfAProfile(profile) => {
            let violations = profile.validate(file);
            if violations.is_empty() {
                PolicyFinding {
                    rule: rule.clone(),
                    passed: true,
                    message: format!("document conforms to {profile}"),
                }
            } else {
                PolicyFinding {
                    rule: rule.clone(),
                    passed: false,
                    message: format!(
                        "{profile} check failed with {} violation(s): {}",
                        violations.len(),
                        violations[0].message
                    ),
                }
            }
        }
        PolicyRule::ForbidEncryption => {
            let encrypted = file.is_encrypted() || file.trailer().contains_key("Encrypt");
            PolicyFinding {
                rule: rule.clone(),
                passed: !encrypted,
                message: if encrypted {
                    "document is encrypted".into()
                } else {
                    "document is not encrypted".into()
                },
            }
        }
        PolicyRule::ForbidJavaScript => {
            let has_js = document_has_javascript(file);
            PolicyFinding {
                rule: rule.clone(),
                passed: !has_js,
                message: if has_js {
                    "document contains JavaScript actions or scripts".into()
                } else {
                    "no JavaScript found".into()
                },
            }
        }
        PolicyRule::MaxPageCount(limit) => {
            let count = file.page_count();
            PolicyFinding {
                rule: rule.clone(),
                passed: count <= *limit,
                message: format!("page count {count} (limit {limit})"),
            }
        }
        PolicyRule::RequireMetadataField(field) => {
            let meta = read_metadata(file);
            let value = match field.trim().to_ascii_lowercase().as_str() {
                "title" => meta.title,
                "author" => meta.author,
                "subject" => meta.subject,
                "keywords" => meta.keywords,
                "creator" => meta.creator,
                "producer" => meta.producer,
                "language" | "lang" => meta.language,
                _ => meta.custom.get(field).cloned().or_else(|| {
                    file.get(file.trailer(), "Info")
                        .as_dict()
                        .and_then(|info| read::text(file, info, field))
                }),
            };
            let ok = value.as_deref().is_some_and(|v| !v.trim().is_empty());
            PolicyFinding {
                rule: rule.clone(),
                passed: ok,
                message: if ok {
                    format!("metadata field '{field}' is present")
                } else {
                    format!("required metadata field '{field}' is missing or empty")
                },
            }
        }
        PolicyRule::RequireTagged => {
            let root = file.root();
            let marked = file
                .get(&root, "MarkInfo")
                .as_dict()
                .and_then(|d| file.get(d, "Marked").as_bool())
                == Some(true);
            let has_tree = file
                .get(&root, "StructTreeRoot")
                .as_dict()
                .is_some_and(|d| d.contains_key("K"));
            let ok = marked && has_tree;
            PolicyFinding {
                rule: rule.clone(),
                passed: ok,
                message: if ok {
                    "document is a tagged PDF".into()
                } else {
                    "document lacks /MarkInfo /Marked true or /StructTreeRoot".into()
                },
            }
        }
        PolicyRule::ForbidUnembeddedFonts => {
            let unembedded = find_unembedded_fonts(file);
            PolicyFinding {
                rule: rule.clone(),
                passed: unembedded.is_empty(),
                message: if unembedded.is_empty() {
                    "all fonts are embedded".into()
                } else {
                    let names: Vec<&str> =
                        unembedded.iter().map(|(_, n)| n.as_str()).take(5).collect();
                    format!(
                        "{} unembedded font(s): {}",
                        unembedded.len(),
                        names.join(", ")
                    )
                },
            }
        }
        PolicyRule::CustomInfoMatch {
            key,
            expected_substring,
        } => {
            let found = file
                .get(file.trailer(), "Info")
                .as_dict()
                .and_then(|info| read::text(file, info, key));
            let ok = found
                .as_deref()
                .is_some_and(|v| v.contains(expected_substring.as_str()));
            PolicyFinding {
                rule: rule.clone(),
                passed: ok,
                message: match found {
                    Some(_) if ok => format!("/Info /{key} matches expected substring"),
                    Some(v) => {
                        format!("/Info /{key} value {v:?} does not contain {expected_substring:?}")
                    }
                    None => format!("/Info /{key} is not present"),
                },
            }
        }
    }
}

/// Repairs `/Info` to `XMP` metadata mismatches and normalizes malformed `XMP` dates.
///
/// Returns the updated [`File`] along with a list of human-readable descriptions of every repair
/// performed. Extension schemas (such as `pdfaid`, `pdfuaid`, and `pdfxid`) already present in
/// the `XMP` packet are preserved.
#[must_use]
pub fn fix_metadata_sync(file: &File) -> (File, Vec<String>) {
    let mut fixes = Vec::new();
    let info_dict = file
        .get(file.trailer(), "Info")
        .as_dict()
        .cloned()
        .unwrap_or_default();
    let info_text = |key: &str| {
        read::text(file, &info_dict, key)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };

    let existing_xmp = XmpPacket::from_file(file);
    let mut xmp = match existing_xmp {
        Some(packet) => packet,
        None => {
            if !file.get(&file.root(), "Metadata").is_null() {
                fixes.push("replaced malformed catalog /Metadata XMP stream".to_owned());
            } else {
                fixes.push("created missing catalog /Metadata XMP stream".to_owned());
            }
            XmpPacket::new()
        }
    };

    let mut new_info = info_dict.clone();

    // Sync scalar text fields between /Info and XMP.
    sync_text_field(
        "Title",
        "dc:title",
        info_text("Title"),
        &mut xmp.title,
        &mut new_info,
        &mut fixes,
    );
    sync_text_field(
        "Subject",
        "dc:description",
        info_text("Subject"),
        &mut xmp.description,
        &mut new_info,
        &mut fixes,
    );
    sync_text_field(
        "Keywords",
        "pdf:Keywords",
        info_text("Keywords"),
        &mut xmp.keywords,
        &mut new_info,
        &mut fixes,
    );
    sync_text_field(
        "Creator",
        "xmp:CreatorTool",
        info_text("Creator"),
        &mut xmp.creator_tool,
        &mut new_info,
        &mut fixes,
    );
    sync_text_field(
        "Producer",
        "pdf:Producer",
        info_text("Producer"),
        &mut xmp.producer,
        &mut new_info,
        &mut fixes,
    );

    // Sync Author <-> dc:creator.
    let info_author = info_text("Author");
    let xmp_author = if xmp.creators.is_empty() {
        None
    } else {
        Some(xmp.creators.join("; "))
    };
    match (info_author, xmp_author) {
        (Some(ia), Some(xa)) if ia != xa => {
            xmp.creators = ia
                .split([';', ','])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            fixes.push("synchronized XMP dc:creator from /Info /Author".to_owned());
        }
        (Some(ia), None) => {
            xmp.creators = ia
                .split([';', ','])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            fixes.push("populated XMP dc:creator from /Info /Author".to_owned());
        }
        (None, Some(xa)) => {
            new_info.set("Author", PdfString::from_text(&xa));
            fixes.push("populated /Info /Author from XMP dc:creator".to_owned());
        }
        _ => {}
    }

    // Sync and normalize CreationDate / xmp:CreateDate and ModDate / xmp:ModifyDate.
    sync_date_field(
        "CreationDate",
        "xmp:CreateDate",
        info_text("CreationDate"),
        &mut xmp.create_date,
        &mut new_info,
        &mut fixes,
    );
    sync_date_field(
        "ModDate",
        "xmp:ModifyDate",
        info_text("ModDate"),
        &mut xmp.modify_date,
        &mut new_info,
        &mut fixes,
    );

    // Normalize xmp:MetadataDate if malformed.
    if let Some(raw_md) = xmp.metadata_date.clone()
        && let Some(parsed) = parse_lenient_date(&raw_md)
    {
        let canonical = format_iso8601(parsed);
        if canonical != raw_md {
            xmp.metadata_date = Some(canonical);
            fixes.push("normalized malformed xmp:MetadataDate to ISO 8601".to_owned());
        }
    }

    // Ensure uncompressed XMP stream if currently filtered.
    if let Object::Stream(stream) = file.get(&file.root(), "Metadata")
        && !file.stream_filters(&stream).is_empty()
    {
        fixes.push("removed compression filter from catalog /Metadata XMP stream".to_owned());
    }

    if fixes.is_empty() {
        return (file.clone(), fixes);
    }

    xmp.format = Some("application/pdf".to_owned());
    let mut edit = Edit::new(file);
    if !new_info.is_empty() {
        let info_ref = edit.add(new_info);
        edit.set_trailer_entry("Info", Some(info_ref.into()));
    }
    xmp.write_to_edit(&mut edit);
    (edit.commit(), fixes)
}

// =========================================================================
// Internal helpers
// =========================================================================

#[derive(Debug, Default)]
struct DeviceColorUsage {
    gray: bool,
    rgb: bool,
    cmyk: bool,
}

fn detect_device_colors(file: &File) -> DeviceColorUsage {
    let mut usage = DeviceColorUsage::default();
    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        if let Object::Stream(stream) = &obj
            && file
                .get(&stream.dict, "Subtype")
                .as_name()
                .is_some_and(|n| *n == "Image")
            && let Some(cs) = file.get(&stream.dict, "ColorSpace").as_name()
        {
            match cs.as_bytes() {
                b"DeviceGray" | b"G" => usage.gray = true,
                b"DeviceRGB" | b"RGB" => usage.rgb = true,
                b"DeviceCMYK" | b"CMYK" => usage.cmyk = true,
                _ => {}
            }
        }
        if let Some(dict) = obj.as_dict()
            && dict.is_type("Page")
        {
            let contents = file.get(dict, "Contents");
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
            for stream in streams {
                let bytes = file.stream_bytes(&stream).data;
                for op in OperationParser::new(&bytes, 64) {
                    match op {
                        Operation::Gray(_, _) => usage.gray = true,
                        Operation::Rgb(_, _) => usage.rgb = true,
                        Operation::Cmyk(_, _) => usage.cmyk = true,
                        Operation::ColorSpace(_, name) => match name.as_bytes() {
                            b"DeviceGray" => usage.gray = true,
                            b"DeviceRGB" => usage.rgb = true,
                            b"DeviceCMYK" => usage.cmyk = true,
                            _ => {}
                        },
                        _ => {}
                    }
                }
            }
        }
    }
    usage
}

fn choose_output_intent(
    custom_icc: Option<&[u8]>,
    icc_version: IccVersion,
    usage: &DeviceColorUsage,
) -> Result<(Vec<u8>, IccSpace, String), ProtectError> {
    if let Some(bytes) = custom_icc {
        let profile = IccProfile::parse(bytes).map_err(|_| {
            ProtectError::InvalidInput("output_intent_icc is not a valid ICC profile")
        })?;
        if icc_version == IccVersion::V2 && profile.version().0 >= 4 {
            return Err(ProtectError::InvalidInput(
                "PDF/A-1 requires an ICC v2 output intent profile",
            ));
        }
        let id = match profile.space() {
            IccSpace::Cmyk => "Custom CMYK".to_owned(),
            IccSpace::Gray => "Custom Gray".to_owned(),
            _ => "Custom RGB".to_owned(),
        };
        return Ok((bytes.to_vec(), profile.space(), id));
    }

    if usage.cmyk && !usage.rgb {
        let bytes = write_profile(&ProfileSpec {
            version: icc_version,
            description: "FOGRA39 CMYK",
            model: ProfileModel::Cmyk,
        });
        Ok((bytes, IccSpace::Cmyk, "FOGRA39".to_owned()))
    } else {
        let bytes = write_profile(&ProfileSpec {
            version: icc_version,
            description: "sRGB IEC61966-2.1",
            model: ProfileModel::srgb(),
        });
        Ok((bytes, IccSpace::Rgb, "sRGB IEC61966-2.1".to_owned()))
    }
}

fn has_compatible_pdfa_output_intent(
    file: &File,
    require_v2: bool,
    wanted_space: IccSpace,
) -> bool {
    let Object::Array(intents) = file.get(&file.root(), "OutputIntents") else {
        return false;
    };
    for item in intents.iter() {
        let resolved = file.resolve(item);
        let Some(dict) = resolved.as_dict() else {
            continue;
        };
        if file
            .get(dict, "S")
            .as_name()
            .is_none_or(|n| *n != "GTS_PDFA1")
        {
            continue;
        }
        if let Object::Stream(stream) = file.get(dict, "DestOutputProfile")
            && let Ok(profile) = IccProfile::parse(&file.stream_bytes(&stream).data)
        {
            let version_ok = !require_v2 || profile.version().0 < 4;
            if version_ok && profile.space() == wanted_space {
                return true;
            }
        }
    }
    false
}

fn is_forbidden_pdfa_action(name: &Name) -> bool {
    matches!(
        name.as_bytes(),
        b"Launch"
            | b"Sound"
            | b"Movie"
            | b"ResetForm"
            | b"ImportData"
            | b"JavaScript"
            | b"SetState"
            | b"NOP"
    )
}

fn strip_forbidden_actions(edit: &mut Edit, actions_taken: &mut Vec<ConversionAction>) {
    let snap = edit.file().clone();
    let root = snap.root();

    // Strip catalog /OpenAction if forbidden and /AA.
    if let Some(oa) = root.get("OpenAction")
        && let Some(oa_dict) = snap.resolve(oa).as_dict()
        && let Some(s) = snap.get(oa_dict, "S").as_name()
        && is_forbidden_pdfa_action(s)
    {
        edit.update_root(|r| {
            r.remove("OpenAction");
        });
        actions_taken.push(ConversionAction::StrippedForbiddenAction {
            action_type: s.to_text().into_owned(),
            object: oa.as_reference(),
        });
    }
    if root.contains_key("AA") {
        edit.update_root(|r| {
            r.remove("AA");
        });
        actions_taken.push(ConversionAction::StrippedForbiddenAction {
            action_type: "Catalog/AA".to_owned(),
            object: None,
        });
    }

    // Strip /Names /JavaScript name tree.
    if let Some(names_obj) = root.get("Names") {
        let names_ref = names_obj.as_reference();
        if let Some(mut names_dict) = snap.resolve(names_obj).as_dict().cloned()
            && names_dict.remove("JavaScript").is_some()
        {
            match names_ref {
                Some(id) => edit.set(id, names_dict),
                None => edit.update_root(|r| r.set("Names", names_dict)),
            }
            actions_taken.push(ConversionAction::StrippedForbiddenAction {
                action_type: "Names/JavaScript".to_owned(),
                object: names_ref,
            });
        }
    }

    // Scan indirect objects: clear /AA, strip forbidden /A links, and delete standalone forbidden
    // action objects.
    let ids = edit.file().object_ids();
    for id in ids.into_iter().take(MAX_WALK) {
        let snap_now = edit.file().clone();
        let obj = snap_now.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        if let Some(s) = snap_now.get(dict, "S").as_name()
            && is_forbidden_pdfa_action(s)
        {
            edit.delete(id);
            actions_taken.push(ConversionAction::StrippedForbiddenAction {
                action_type: s.to_text().into_owned(),
                object: Some(id),
            });
            continue;
        }
        let mut modified = false;
        let mut updated = dict.clone();
        if updated.remove("AA").is_some() {
            modified = true;
            actions_taken.push(ConversionAction::StrippedForbiddenAction {
                action_type: "AA".to_owned(),
                object: Some(id),
            });
        }
        if let Some(a_obj) = updated.get("A").cloned()
            && let Some(a_dict) = snap_now.resolve(&a_obj).as_dict()
            && let Some(s) = snap_now.get(a_dict, "S").as_name()
            && is_forbidden_pdfa_action(s)
        {
            updated.remove("A");
            modified = true;
            actions_taken.push(ConversionAction::StrippedForbiddenAction {
                action_type: s.to_text().into_owned(),
                object: Some(id),
            });
        }
        if modified {
            if let Object::Stream(stream) = obj {
                let mut new_stream = Stream::clone(&stream);
                new_stream.dict = updated;
                edit.set(id, new_stream);
            } else {
                edit.set(id, updated);
            }
        }
    }
}

fn embed_missing_fonts(
    edit: &mut Edit,
    font_library: &FontLibrary,
    actions_taken: &mut Vec<ConversionAction>,
) {
    let unembedded = find_unembedded_fonts(edit.file());
    for (font_id, base_name) in unembedded {
        let Some(found) = font_library.find(&base_name, &FallbackQuery::default()) else {
            continue;
        };
        let Some(font_bytes) = found.to_bytes() else {
            continue;
        };
        let (stream_key, subtype_name) = match found.format() {
            FontFormat::TrueType => ("FontFile2", None),
            FontFormat::OpenTypeCff => ("FontFile3", Some("OpenType")),
            FontFormat::Cff => ("FontFile3", Some("Type1C")),
            _ => continue,
        };

        let mut fstream_dict = Dict::new();
        fstream_dict.set("Length1", font_bytes.len() as i64);
        if let Some(st) = subtype_name {
            fstream_dict.set("Subtype", Object::name(st));
        }
        fstream_dict.set("Filter", Object::name("FlateDecode"));
        let fstream_ref = edit.add(Stream::new(
            fstream_dict,
            encode_flate(&font_bytes, FLATE_LEVEL),
        ));

        let snap = edit.file().clone();
        let Some(mut font_dict) = snap.object(font_id).as_dict().cloned() else {
            continue;
        };
        let existing_fd_ref = font_dict
            .get("FontDescriptor")
            .and_then(Object::as_reference);
        let mut fd = snap
            .get(&font_dict, "FontDescriptor")
            .as_dict()
            .cloned()
            .unwrap_or_else(|| {
                let mut d = Dict::new();
                d.set("Type", Object::name("FontDescriptor"));
                d.set("FontName", Object::name(&base_name));
                d.set("Flags", 32_i64);
                d.set(
                    "FontBBox",
                    vec![
                        Object::Int(-200),
                        Object::Int(-250),
                        Object::Int(1000),
                        Object::Int(950),
                    ],
                );
                d.set("ItalicAngle", 0_i64);
                d.set("Ascent", 750_i64);
                d.set("Descent", -250_i64);
                d.set("CapHeight", 700_i64);
                d.set("StemV", 80_i64);
                d
            });
        fd.set(stream_key, fstream_ref);
        match existing_fd_ref {
            Some(fd_id) => edit.set(fd_id, fd),
            None => {
                let fd_id = edit.add(fd);
                font_dict.set("FontDescriptor", fd_id);
                edit.set(font_id, font_dict);
            }
        }
        actions_taken.push(ConversionAction::EmbeddedFontFromLibrary {
            font_name: base_name,
            object: font_id,
        });
    }
}

fn find_unembedded_fonts(file: &File) -> Vec<(ObjRef, String)> {
    let mut out = Vec::new();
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
            out.push((id, name));
        }
    }
    out
}

fn fix_associated_files(edit: &mut Edit, actions_taken: &mut Vec<ConversionAction>) {
    let snap = edit.file().clone();
    let root = snap.root();
    let attachments = snap
        .get(&root, "Names")
        .as_dict()
        .map(|names| read_name_tree(&snap, &snap.get(names, "EmbeddedFiles")))
        .unwrap_or_default();
    if attachments.is_empty() {
        return;
    }

    let mut af_array: Vec<Object> = match snap.get(&root, "AF") {
        Object::Array(arr) => Vec::clone(&arr),
        _ => Vec::new(),
    };
    let mut added_to_af = 0usize;

    for (name_str, val) in attachments {
        let filename = name_str.to_text();
        let Some(fs_id) = val.as_reference() else {
            continue;
        };
        let Some(mut fs_dict) = snap.object(fs_id).as_dict().cloned() else {
            continue;
        };
        let mut fs_changed = false;
        if !fs_dict.contains_key("AFRelationship") {
            fs_dict.set("AFRelationship", Object::name("Unspecified"));
            fs_changed = true;
            actions_taken.push(ConversionAction::AddedAfRelationship {
                filename: filename.clone(),
                relationship: "Unspecified".to_owned(),
            });
        }
        if let Some(ef) = snap.get(&fs_dict, "EF").as_dict()
            && let Some(f_ref) = ef.get("F").and_then(Object::as_reference)
            && let Object::Stream(ef_stream) = snap.object(f_ref)
            && !ef_stream.dict.contains_key("Subtype")
        {
            let mut updated_stream = Stream::clone(&ef_stream);
            updated_stream
                .dict
                .set("Subtype", Object::name("application/octet-stream"));
            edit.set(f_ref, updated_stream);
        }
        if fs_changed {
            edit.set(fs_id, fs_dict);
        }
        let already_in_af = af_array.iter().any(|item| {
            item.as_reference()
                .is_some_and(|r| r.number == fs_id.number)
        });
        if !already_in_af {
            af_array.push(Object::Reference(fs_id));
            added_to_af += 1;
        }
    }

    if added_to_af > 0 {
        edit.update_root(|r| {
            r.set("AF", af_array);
        });
        actions_taken.push(ConversionAction::AssociatedEmbeddedFiles { count: added_to_af });
    }
}

fn sync_info_and_xmp_for_pdfa(
    edit: &mut Edit,
    target: ExtendedPdfAProfile,
    options: &PdfAConvertOptions,
    actions_taken: &mut Vec<ConversionAction>,
) {
    let snap = edit.file().clone();
    let meta = read_metadata(&snap);
    let mut xmp = XmpPacket::from_file(&snap).unwrap_or_default();

    let title = options
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(meta.title)
        .or_else(|| xmp.title.clone());
    xmp.title = title.clone();
    if let Some(author) = &meta.author {
        xmp.creators = author
            .split([';', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if let Some(subject) = &meta.subject {
        xmp.description = Some(subject.clone());
    }
    if let Some(keywords) = &meta.keywords {
        xmp.keywords = Some(keywords.clone());
    }
    if let Some(creator) = &meta.creator {
        xmp.creator_tool = Some(creator.clone());
    }
    xmp.producer = Some(meta.producer.clone().unwrap_or_else(|| "RuPDF".to_owned()));
    if let Some(created) = meta.creation_date {
        xmp.create_date = Some(format_iso8601(created));
    }
    if let Some(modified) = meta.modification_date {
        xmp.modify_date = Some(format_iso8601(modified));
    }
    if let Some(trapped) = meta.trapped {
        xmp.trapped = Some(match trapped {
            ProtectTrapped::True => WriterTrapped::True,
            ProtectTrapped::False => WriterTrapped::False,
            ProtectTrapped::Unknown => WriterTrapped::Unknown,
        });
    }
    if let Some(lang) = options
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(meta.language.as_deref())
    {
        xmp.languages = vec![lang.to_owned()];
    }
    xmp.format = Some("application/pdf".to_owned());
    xmp.pdf_version = Some(target.pdf_version().to_string());
    xmp.pdfa_part = Some(target.part());
    xmp.pdfa_conformance = target.conformance_letter().map(str::to_owned);
    xmp.pdfa_rev = target.revision().map(str::to_owned);

    // Update or clean /Info depending on PDF/A part.
    if target.part() == 4 {
        let mut clean_info = Dict::new();
        let mut removed_keys = Vec::new();
        if let Object::Dict(existing_info) = snap.get(snap.trailer(), "Info") {
            for (k, v) in existing_info.iter() {
                if *k == "CreationDate" || *k == "ModDate" {
                    clean_info.insert(k.clone(), v.clone());
                } else {
                    removed_keys.push(k.to_text().into_owned());
                }
            }
        }
        if !removed_keys.is_empty() {
            actions_taken.push(ConversionAction::CleanedInfoForPdfA4 { removed_keys });
        }
        if clean_info.is_empty() {
            edit.set_trailer_entry("Info", None);
        } else {
            let info_ref = edit.add(clean_info);
            edit.set_trailer_entry("Info", Some(info_ref.into()));
        }
    } else {
        let mut info = match snap.get(snap.trailer(), "Info") {
            Object::Dict(existing) => Dict::clone(&existing),
            _ => Dict::new(),
        };
        if let Some(t) = &title {
            info.set("Title", PdfString::from_text(t));
        }
        if let Some(s) = &xmp.description {
            info.set("Subject", PdfString::from_text(s));
        }
        if let Some(c) = &xmp.creator_tool {
            info.set("Creator", PdfString::from_text(c));
        }
        if let Some(p) = &xmp.producer {
            info.set("Producer", PdfString::from_text(p));
        }
        if let Some(d) = meta.creation_date {
            info.set("CreationDate", d.to_pdf_string());
        }
        if let Some(d) = meta.modification_date {
            info.set("ModDate", d.to_pdf_string());
        }
        if !info.is_empty() {
            let info_ref = edit.add(info);
            edit.set_trailer_entry("Info", Some(info_ref.into()));
        }
    }

    xmp.write_to_edit(edit);
    actions_taken.push(ConversionAction::SynchronizedXmpAndInfo);
}

fn document_has_javascript(file: &File) -> bool {
    let root = file.root();
    if let Some(names) = file.get(&root, "Names").as_dict()
        && !read_name_tree(file, &file.get(names, "JavaScript")).is_empty()
    {
        return true;
    }
    for id in file.object_ids().into_iter().take(MAX_WALK) {
        let obj = file.object(id);
        let Some(dict) = obj.as_dict() else {
            continue;
        };
        if file
            .get(dict, "S")
            .as_name()
            .is_some_and(|n| *n == "JavaScript")
            || dict.contains_key("JS")
        {
            return true;
        }
    }
    false
}

fn sync_text_field(
    info_key: &str,
    xmp_label: &str,
    info_val: Option<String>,
    xmp_slot: &mut Option<String>,
    new_info: &mut Dict,
    fixes: &mut Vec<String>,
) {
    let xmp_trimmed = xmp_slot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match (info_val, xmp_trimmed) {
        (Some(iv), Some(xv)) if iv != xv => {
            *xmp_slot = Some(iv);
            fixes.push(format!(
                "synchronized XMP {xmp_label} to match /Info /{info_key}"
            ));
        }
        (Some(iv), None) => {
            *xmp_slot = Some(iv);
            fixes.push(format!("populated XMP {xmp_label} from /Info /{info_key}"));
        }
        (None, Some(xv)) => {
            new_info.set(info_key, PdfString::from_text(&xv));
            fixes.push(format!("populated /Info /{info_key} from XMP {xmp_label}"));
        }
        _ => {}
    }
}

fn sync_date_field(
    info_key: &str,
    xmp_label: &str,
    info_raw: Option<String>,
    xmp_slot: &mut Option<String>,
    new_info: &mut Dict,
    fixes: &mut Vec<String>,
) {
    let info_date = info_raw.as_deref().and_then(parse_lenient_date);
    let xmp_raw = xmp_slot.clone();
    let xmp_date = xmp_raw.as_deref().and_then(parse_lenient_date);

    match (info_date, xmp_date) {
        (Some(id), Some(xd)) => {
            let target = format_iso8601(id);
            if id.to_unix() != xd.to_unix() {
                *xmp_slot = Some(target);
                fixes.push(format!(
                    "synchronized XMP {xmp_label} timestamp to match /Info /{info_key}"
                ));
            } else if xmp_raw.as_deref() != Some(target.as_str()) {
                *xmp_slot = Some(target);
                fixes.push(format!(
                    "normalized malformed XMP {xmp_label} date to ISO 8601"
                ));
            }
        }
        (Some(id), None) => {
            *xmp_slot = Some(format_iso8601(id));
            fixes.push(format!("populated XMP {xmp_label} from /Info /{info_key}"));
        }
        (None, Some(xd)) => {
            let target = format_iso8601(xd);
            new_info.set(info_key, xd.to_pdf_string());
            if xmp_raw.as_deref() != Some(target.as_str()) {
                *xmp_slot = Some(target);
                fixes.push(format!(
                    "normalized malformed XMP {xmp_label} date to ISO 8601"
                ));
            }
            fixes.push(format!("populated /Info /{info_key} from XMP {xmp_label}"));
        }
        (None, None) => {
            if xmp_raw.is_some() {
                *xmp_slot = None;
                fixes.push(format!("removed unparseable XMP {xmp_label} date"));
            }
        }
    }
}

fn parse_lenient_date(raw: &str) -> Option<PdfDate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(d) = PdfDate::parse(trimmed) {
        return Some(d);
    }
    // Accept ISO-like or slash-separated forms: `YYYY-MM-DD[T| ]HH:MM:SS[Z|+HH:MM]`.
    let normalized = trimmed.replace(['/', ' '], "-");
    let (date_part, time_part) = normalized
        .split_once('T')
        .or_else(|| {
            if normalized.len() > 10 && normalized.as_bytes().get(10) == Some(&b'-') {
                Some((&normalized[..10], &normalized[11..]))
            } else {
                None
            }
        })
        .unwrap_or((normalized.as_str(), ""));
    let zone_pos = time_part
        .find(['Z', 'z', '+', '-'])
        .unwrap_or(time_part.len());
    let (time_core, zone) = time_part.split_at(zone_pos);
    let time_core = time_core.split('.').next().unwrap_or("");
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
    let zone_clean = zone.replace(':', "'");
    let pdf_date_str = format!("D:{}{}{zone_clean}", digits(date_part), digits(time_core));
    PdfDate::parse(&pdf_date_str)
}

fn format_iso8601(date: PdfDate) -> String {
    let zone = match date.utc_offset {
        None | Some(0) => "Z".to_owned(),
        Some(minutes) => {
            let sign = if minutes < 0 { '-' } else { '+' };
            let abs = minutes.unsigned_abs();
            format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
        }
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}",
        date.year, date.month, date.day, date.hour, date.minute, date.second
    )
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<ExtendedPdfAProfile>();
    assert_shared::<ActionPolicy>();
    assert_shared::<PdfAConvertOptions>();
    assert_shared::<ConversionAction>();
    assert_shared::<ConversionBlocker>();
    assert_shared::<ConversionReport>();
    assert_shared::<PolicyRule>();
    assert_shared::<PolicyFinding>();
    assert_shared::<PolicyReport>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::{page_file, page_file_with};

    #[test]
    fn converts_rgb_pdf_with_javascript_to_valid_pdfa2b() {
        let file = page_file_with(
            "/OpenAction 5 0 R",
            "",
            "0.2 0.4 0.6 rg 10 10 50 50 re f",
            "5 0 obj << /Type /Action /S /JavaScript /JS (app.alert('hi')) >> endobj\n",
        );
        let mut opts = PdfAConvertOptions::new(ExtendedPdfAProfile::A2b);
        opts.title = Some("Archive Report".to_owned());
        opts.language = Some("en-US".to_owned());

        let (converted, report) = convert_to_pdfa(&file, &opts).expect("converts");
        assert!(
            report.converted,
            "expected valid PDF/A-2b, remaining violations: {:?}",
            report.remaining_violations
        );
        assert!(report.blockers.is_empty());
        assert!(
            report
                .actions_taken
                .iter()
                .any(|a| matches!(a, ConversionAction::AddedOutputIntent { .. }))
        );
        assert!(
            report
                .actions_taken
                .iter()
                .any(|a| matches!(a, ConversionAction::StrippedForbiddenAction { .. }))
        );

        let policy = check_policy(
            &converted,
            &[
                PolicyRule::RequirePdfA,
                PolicyRule::ForbidEncryption,
                PolicyRule::ForbidJavaScript,
                PolicyRule::MaxPageCount(5),
                PolicyRule::RequireMetadataField("title".into()),
                PolicyRule::CustomInfoMatch {
                    key: "Title".into(),
                    expected_substring: "Archive".into(),
                },
            ],
        );
        assert!(policy.passed, "policy failed: {:?}", policy.findings);
    }

    #[test]
    fn fix_metadata_sync_repairs_mismatches_and_malformed_xmp_dates() {
        let base = page_file("", "0 g 0 0 10 10 re f", "");
        let mut edit = Edit::new(&base);
        let mut info = Dict::new();
        info.set("Title", PdfString::from_text("Canonical Title"));
        info.set("CreationDate", PdfString::new(b"D:20260315102030Z"));
        let info_ref = edit.add(info);
        edit.set_trailer_entry("Info", Some(info_ref.into()));

        let mut bad_xmp = XmpPacket::new();
        bad_xmp.title = Some("Stale Title".to_owned());
        bad_xmp.create_date = Some("2026/03/15 10:20:30Z".to_owned());
        bad_xmp.write_to_edit(&mut edit);
        let broken = edit.commit();

        let (fixed, fixes) = fix_metadata_sync(&broken);
        assert!(!fixes.is_empty());
        let xmp = XmpPacket::from_file(&fixed).expect("XMP parsed");
        assert_eq!(xmp.title.as_deref(), Some("Canonical Title"));
        assert_eq!(xmp.create_date.as_deref(), Some("2026-03-15T10:20:30Z"));
    }
}
