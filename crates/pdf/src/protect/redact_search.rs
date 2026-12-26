//! Search, regex, and `PII` pattern redaction with preview (`E-62`), per-page `CMYK` ink coverage
//! measurement (`E-66`), and `ICC` output-profile recoloring (`E-68`).
//!
//! - **Query-driven redaction:** [`PiiPattern`], [`RedactionQuery`], [`RedactionPreviewMatch`],
//!   [`preview_redaction_matches`], and [`redact_by_queries`] with a linear-time Thompson `NFA`
//!   regex engine and checksum-validated `PII` detectors (`Luhn` credit cards, `ISO 13616` `IBAN`,
//!   `US` `SSN`, email, phone, `IPv4`).
//! - **Ink coverage analysis:** [`InkCoverage`] and [`page_ink_coverage`] computing per-channel
//!   `CMYK` averages and peak single-pixel Total Area Coverage (`TAC`).
//! - **`ICC` output-profile recoloring:** [`OutputIntentSubtype`], [`IccRecolorOptions`], and
//!   [`recolor_to_icc_profile`] converting page colors and raster images to a target `ICC` profile
//!   and embedding it in `/OutputIntents`.

use std::collections::HashSet;
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_color::{ColorParams, ColorSpace, Converter, ExtraChannels, IccProfile, IccSpace};
use rupdf_core::{CancelToken, Matrix, Point, Quad, Rect};
use rupdf_display::{FillRule, Image, ImageKind, ImageRequest, Raster, RasterSamples};
use rupdf_font::WritingMode;

use super::error::ProtectError;
use super::read;
use super::redact::{RedactOptions, RedactionArea, RedactionReport, redact};
use crate::content::{
    ContentError, ContentFilter, FilterContext, GlyphPainting, Operation, PaintTarget,
    ResourceKind, Step, StreamKind, inspect_page, rewrite_pages,
};
use crate::resource::{Loader, PaintSpace, PdfFont};
use crate::syntax::{Dict, Edit, File, Object, PdfString, Stream};

const FLATE_LEVEL: u8 = 6;
const MAX_INK_RASTER_DIM: usize = 2048;

// =========================================================================
// Search, Regex & PII Pattern Redaction with Preview (E-62)
// =========================================================================

/// Built-in Personally Identifiable Information (`PII`) detection pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PiiPattern {
    /// Electronic mail addresses (`local@domain.tld`).
    Email,
    /// Payment card numbers (13 to 19 digits, optional `-` or space grouping) validated with the
    /// `Luhn` mod-10 checksum.
    CreditCard,
    /// United States Social Security Numbers (`XXX-XX-XXXX` or `XXX XX XXXX`) with valid area,
    /// group, and serial ranges.
    UsSsn,
    /// Formatted domestic and international telephone numbers (10 to 15 digits).
    Phone,
    /// International Bank Account Numbers (`ISO 13616`) validated with the mod-97 checksum.
    Iban,
    /// Dotted-quad `IPv4` addresses (`0..=255` per octet).
    Ipv4,
}

impl PiiPattern {
    /// Returns a stable short label identifying this `PII` pattern in preview reports and `JSON`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Email => "pii:email",
            Self::CreditCard => "pii:card",
            Self::UsSsn => "pii:ssn",
            Self::Phone => "pii:phone",
            Self::Iban => "pii:iban",
            Self::Ipv4 => "pii:ipv4",
        }
    }

    /// Parses a pattern name from `CLI` or configuration text (e.g. `"email"`, `"card"`, `"ssn"`,
    /// `"phone"`, `"iban"`, `"ipv4"`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "email" => Some(Self::Email),
            "card" | "cc" | "creditcard" | "credit-card" => Some(Self::CreditCard),
            "ssn" | "us-ssn" | "us_ssn" => Some(Self::UsSsn),
            "phone" | "tel" => Some(Self::Phone),
            "iban" => Some(Self::Iban),
            "ipv4" | "ip" => Some(Self::Ipv4),
            _ => None,
        }
    }
}

/// One matching rule passed to [`preview_redaction_matches`] or [`redact_by_queries`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedactionQuery {
    /// Case-insensitive literal text substring.
    Literal(String),
    /// Regular expression executed by a linear-time Thompson `NFA` engine (immune to `ReDoS`).
    Regex(String),
    /// Built-in [`PiiPattern`] detector.
    Pii(PiiPattern),
}

impl RedactionQuery {
    fn rule_label(&self) -> String {
        match self {
            Self::Literal(text) => format!("literal:{text}"),
            Self::Regex(pattern) => format!("regex:{pattern}"),
            Self::Pii(pii) => pii.label().to_owned(),
        }
    }
}

/// One candidate redaction hit discovered by [`preview_redaction_matches`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RedactionPreviewMatch {
    /// Zero-based page index where the match was found.
    pub page: usize,
    /// Exact matched text slice from the page.
    pub matched_text: String,
    /// Identifier of the query or `PII` rule that matched.
    pub rule_label: String,
    /// Tight page-space quadrilaterals covering the matched glyphs.
    pub quads: Vec<Quad>,
}

/// Scans `file` for all matches of `queries` and returns their text, rule label, and page-space
/// quadrilaterals without modifying the document.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if a regex query has invalid syntax, or propagates
/// cancellation or content-stream parsing errors.
pub fn preview_redaction_matches(
    file: &File,
    loader: &Loader,
    queries: &[RedactionQuery],
    cancel: &CancelToken,
) -> Result<Vec<RedactionPreviewMatch>, ProtectError> {
    cancel.check()?;
    if queries.is_empty() {
        return Ok(Vec::new());
    }

    let compiled = compile_queries(queries)?;
    let mut matches = Vec::new();

    for page_index in 0..file.page_count() {
        cancel.check()?;
        let extracted = extract_page_chars(loader, page_index, cancel)?;
        if extracted.text.is_empty() {
            continue;
        }

        let mut seen_spans: HashSet<(usize, usize, String)> = HashSet::new();
        for query in &compiled {
            let spans = query.find_spans(&extracted.text);
            for (byte_start, byte_end) in spans {
                let Some(matched_text) = extracted.text.get(byte_start..byte_end) else {
                    continue;
                };
                if matched_text.trim().is_empty() {
                    continue;
                }
                let quads = quads_for_byte_span(&extracted, byte_start, byte_end);
                if quads.is_empty() {
                    continue;
                }
                let key = (byte_start, byte_end, query.label.clone());
                if seen_spans.insert(key) {
                    matches.push(RedactionPreviewMatch {
                        page: page_index,
                        matched_text: matched_text.to_owned(),
                        rule_label: query.label.clone(),
                        quads,
                    });
                }
            }
        }
    }

    Ok(matches)
}

/// Finds every match of `queries` in `file` and permanently redacts all matched regions using
/// [`redact`], returning the redacted [`File`], preview matches, and [`RedactionReport`].
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] for invalid regex syntax, or propagates any error from
/// [`preview_redaction_matches`] or [`redact`].
pub fn redact_by_queries(
    file: &File,
    loader: &Loader,
    queries: &[RedactionQuery],
    options: &RedactOptions,
    cancel: &CancelToken,
) -> Result<(File, Vec<RedactionPreviewMatch>, RedactionReport), ProtectError> {
    let matches = preview_redaction_matches(file, loader, queries, cancel)?;
    if matches.is_empty() {
        return Ok((file.clone(), matches, RedactionReport::default()));
    }

    let mut areas = Vec::with_capacity(matches.len());
    let mut effective_options = options.clone();
    for hit in &matches {
        areas.push(RedactionArea::quads(hit.page, hit.quads.clone()));
        if (options.scrub_metadata || options.scrub_structure)
            && !effective_options.extra_terms.contains(&hit.matched_text)
        {
            effective_options.extra_terms.push(hit.matched_text.clone());
        }
    }

    let (redacted_file, report) = redact(file, loader, &areas, &effective_options, cancel)?;
    Ok((redacted_file, matches, report))
}

struct PositionedChar {
    byte_start: usize,
    byte_end: usize,
    rect: Option<Rect>,
}

struct ExtractedPageText {
    text: String,
    chars: Vec<PositionedChar>,
}

fn extract_page_chars(
    loader: &Loader,
    page_index: usize,
    cancel: &CancelToken,
) -> Result<ExtractedPageText, ProtectError> {
    struct PageTextCollector {
        text: String,
        chars: Vec<PositionedChar>,
        last_end: Option<Point>,
        last_height: f32,
    }

    impl PageTextCollector {
        fn push_separator(&mut self, ch: char) {
            let start = self.text.len();
            self.text.push(ch);
            self.chars.push(PositionedChar {
                byte_start: start,
                byte_end: self.text.len(),
                rect: None,
            });
        }
    }

    impl ContentFilter for PageTextCollector {
        fn operation(
            &mut self,
            operation: &Operation,
            context: &mut FilterContext<'_>,
        ) -> Result<Step, ContentError> {
            if !operation.shows_text() {
                return Ok(Step::Keep);
            }
            let state = context.state();
            let mut text_state = state.text.clone();
            let ctm = state.ctm;
            if let Some(font) = text_state.font.clone() {
                let mode = font.writing_mode();
                text_state.show(operation, |code, glyph_mat| {
                    let glyph_text = code.text.as_str();
                    if glyph_text.is_empty() {
                        return;
                    }
                    let advance = match (mode, &code.vertical) {
                        (WritingMode::Vertical, Some(v)) => v.advance,
                        _ => code.width,
                    };
                    let em_box = glyph_em_rect(&font, mode, advance);
                    let full = glyph_mat.concat(ctm);
                    let page_box = full.transform_rect(em_box);
                    let origin = full.transform_point(Point::new(0.0, 0.0));
                    let end_pt = full.transform_point(match mode {
                        WritingMode::Horizontal => Point::new(advance, 0.0),
                        WritingMode::Vertical => Point::new(0.0, advance),
                    });
                    let height = (page_box.y1 - page_box.y0).abs().max(4.0);

                    if let Some(prev_end) = self.last_end {
                        let dy = (origin.y - prev_end.y).abs();
                        let dx = origin.x - prev_end.x;
                        let ref_h = self.last_height.max(height);
                        if dy > ref_h * 0.55 {
                            if !self.text.ends_with('\n') {
                                self.push_separator('\n');
                            }
                        } else if dx > ref_h * 0.22
                            && !self.text.ends_with(|c: char| c.is_whitespace())
                            && !glyph_text.starts_with(char::is_whitespace)
                        {
                            self.push_separator(' ');
                        }
                    }

                    let char_count = glyph_text.chars().count().max(1) as f32;
                    let width = (page_box.x1 - page_box.x0).max(0.5);
                    for (idx, ch) in glyph_text.chars().enumerate() {
                        let frac0 = idx as f32 / char_count;
                        let frac1 = (idx + 1) as f32 / char_count;
                        let rect = Rect::new(
                            page_box.x0 + width * frac0,
                            page_box.y0,
                            page_box.x0 + width * frac1,
                            page_box.y1,
                        );
                        let start = self.text.len();
                        self.text.push(ch);
                        self.chars.push(PositionedChar {
                            byte_start: start,
                            byte_end: self.text.len(),
                            rect: Some(rect),
                        });
                    }
                    self.last_end = Some(end_pt);
                    self.last_height = height;
                });
            }
            Ok(Step::Keep)
        }

        fn needs_position(&self) -> bool {
            true
        }
    }

    let mut collector = PageTextCollector {
        text: String::new(),
        chars: Vec::new(),
        last_end: None,
        last_height: 10.0,
    };
    inspect_page(loader, page_index, &mut collector, cancel)?;
    Ok(ExtractedPageText {
        text: collector.text,
        chars: collector.chars,
    })
}

fn glyph_em_rect(font: &PdfFont, mode: WritingMode, advance: f32) -> Rect {
    let _ = font;
    match mode {
        WritingMode::Horizontal => Rect::new(0.0, -0.25, advance.max(0.25), 0.90),
        WritingMode::Vertical => {
            let step = advance.abs().max(0.25);
            Rect::new(-0.5, -step, 0.5, 0.0)
        }
    }
}

fn quads_for_byte_span(
    extracted: &ExtractedPageText,
    byte_start: usize,
    byte_end: usize,
) -> Vec<Quad> {
    let mut line_rects: Vec<Rect> = Vec::new();
    for ch in &extracted.chars {
        if ch.byte_end <= byte_start || ch.byte_start >= byte_end {
            continue;
        }
        let Some(rect) = ch.rect else {
            continue;
        };
        if !rect.is_valid() {
            continue;
        }
        if let Some(last) = line_rects.last_mut() {
            let same_line = (last.y0 - rect.y0).abs() <= ((last.y1 - last.y0).max(4.0) * 0.65)
                && (last.y1 - rect.y1).abs() <= ((last.y1 - last.y0).max(4.0) * 0.65);
            if same_line {
                *last = last.enclose(rect);
                continue;
            }
        }
        line_rects.push(rect);
    }
    line_rects.into_iter().map(Quad::from_rect).collect()
}

struct CompiledQuery {
    label: String,
    kind: CompiledQueryKind,
}

enum CompiledQueryKind {
    Literal(String),
    Regex(NfaRegex),
    Pii(PiiPattern),
}

impl CompiledQuery {
    fn find_spans(&self, text: &str) -> Vec<(usize, usize)> {
        match &self.kind {
            CompiledQueryKind::Literal(needle) => find_literal_case_insensitive(text, needle),
            CompiledQueryKind::Regex(regex) => regex.find_all(text),
            CompiledQueryKind::Pii(pii) => find_pii_spans(text, *pii),
        }
    }
}

fn compile_queries(queries: &[RedactionQuery]) -> Result<Vec<CompiledQuery>, ProtectError> {
    let mut out = Vec::with_capacity(queries.len());
    for query in queries {
        let label = query.rule_label();
        let kind = match query {
            RedactionQuery::Literal(text) => {
                if text.is_empty() {
                    continue;
                }
                CompiledQueryKind::Literal(text.to_lowercase())
            }
            RedactionQuery::Regex(pattern) => {
                let compiled = NfaRegex::compile(pattern)?;
                CompiledQueryKind::Regex(compiled)
            }
            RedactionQuery::Pii(pii) => CompiledQueryKind::Pii(*pii),
        };
        out.push(CompiledQuery { label, kind });
    }
    Ok(out)
}

fn find_literal_case_insensitive(haystack: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }
    let hay_chars: Vec<(usize, usize, char)> = haystack
        .char_indices()
        .map(|(idx, ch)| {
            let lower = ch.to_lowercase().next().unwrap_or(ch);
            (idx, idx + ch.len_utf8(), lower)
        })
        .collect();

    let mut out = Vec::new();
    let mut i = 0usize;
    while i + needle_chars.len() <= hay_chars.len() {
        let matched = (0..needle_chars.len()).all(|k| hay_chars[i + k].2 == needle_chars[k]);
        if matched {
            let start = hay_chars[i].0;
            let end = hay_chars[i + needle_chars.len() - 1].1;
            out.push((start, end));
            i += needle_chars.len();
        } else {
            i += 1;
        }
    }
    out
}

// -------------------------------------------------------------------------
// Built-in PII Detectors with Checksum Validation
// -------------------------------------------------------------------------

fn find_pii_spans(text: &str, pattern: PiiPattern) -> Vec<(usize, usize)> {
    match pattern {
        PiiPattern::Email => find_emails(text),
        PiiPattern::CreditCard => find_credit_cards(text),
        PiiPattern::UsSsn => find_us_ssns(text),
        PiiPattern::Phone => find_phones(text),
        PiiPattern::Iban => find_ibans(text),
        PiiPattern::Ipv4 => find_ipv4s(text),
    }
}

fn find_emails(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] != b'@' {
            idx += 1;
            continue;
        }
        // Scan backwards for local part.
        let mut local_start = idx;
        while local_start > 0 && is_email_local(bytes[local_start - 1]) {
            local_start -= 1;
        }
        let local = &bytes[local_start..idx];
        if local.is_empty()
            || local.starts_with(b".")
            || local.ends_with(b".")
            || local.windows(2).any(|w| w == b"..")
        {
            idx += 1;
            continue;
        }

        // Scan forwards for domain part.
        let mut dom_end = idx + 1;
        while dom_end < bytes.len() && is_email_domain(bytes[dom_end]) {
            dom_end += 1;
        }
        while dom_end > idx + 1 && bytes[dom_end - 1] == b'.' {
            dom_end -= 1;
        }
        let domain = &bytes[idx + 1..dom_end];
        if is_valid_email_domain(domain) {
            out.push((local_start, dom_end));
            idx = dom_end;
        } else {
            idx += 1;
        }
    }
    out
}

const fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

const fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn is_valid_email_domain(domain: &[u8]) -> bool {
    let labels: Vec<&[u8]> = domain.split(|&b| b == b'.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty() || label.starts_with(b"-") || label.ends_with(b"-") {
            return false;
        }
    }
    let Some(tld) = labels.last() else {
        return false;
    };
    (2..=24).contains(&tld.len()) && tld.iter().all(u8::is_ascii_alphabetic)
}

fn find_credit_cards(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() || (i > 0 && (bytes[i - 1].is_ascii_alphanumeric())) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut digits = Vec::with_capacity(20);
        let mut last_sep = false;
        while j < bytes.len() && digits.len() <= 19 {
            let b = bytes[j];
            if b.is_ascii_digit() {
                digits.push(b - b'0');
                last_sep = false;
                j += 1;
            } else if matches!(b, b'-' | b' ') && !last_sep {
                last_sep = true;
                j += 1;
            } else {
                break;
            }
        }
        // Trim trailing separator.
        let mut end = j;
        while end > i && matches!(bytes[end - 1], b'-' | b' ') {
            end -= 1;
        }
        let bounded_right = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if bounded_right && (13..=19).contains(&digits.len()) && luhn_valid(&digits) {
            out.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// Validates a payment card digit sequence with the `Luhn` mod-10 algorithm.
fn luhn_valid(digits: &[u8]) -> bool {
    if digits.len() < 2 || digits.iter().all(|&d| d == 0) {
        return false;
    }
    let mut sum = 0u32;
    for (idx, &d) in digits.iter().rev().enumerate() {
        let mut v = u32::from(d);
        if idx % 2 == 1 {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
    }
    sum % 10 == 0
}

fn find_us_ssns(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 11 <= bytes.len() {
        let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let right_ok = i + 11 == bytes.len() || !bytes[i + 11].is_ascii_alphanumeric();
        let sep1 = bytes[i + 3];
        let sep2 = bytes[i + 6];
        let seps_ok = matches!(sep1, b'-' | b' ') && sep1 == sep2;
        let digits_ok = bytes[i..i + 3].iter().all(u8::is_ascii_digit)
            && bytes[i + 4..i + 6].iter().all(u8::is_ascii_digit)
            && bytes[i + 7..i + 11].iter().all(u8::is_ascii_digit);
        if left_ok && right_ok && seps_ok && digits_ok {
            let area = parse_ascii_u16(&bytes[i..i + 3]);
            let group = parse_ascii_u16(&bytes[i + 4..i + 6]);
            let serial = parse_ascii_u16(&bytes[i + 7..i + 11]);
            let valid_ssa = area != 0 && area != 666 && area < 900 && group != 0 && serial != 0;
            if valid_ssa {
                out.push((i, i + 11));
                i += 11;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn parse_ascii_u16(digits: &[u8]) -> u16 {
    digits
        .iter()
        .fold(0u16, |acc, &b| acc * 10 + u16::from(b.saturating_sub(b'0')))
}

fn find_phones(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let starts = b == b'+' || b == b'(' || b.is_ascii_digit();
        let left_ok = i == 0
            || (!bytes[i - 1].is_ascii_alphanumeric() && !matches!(bytes[i - 1], b'-' | b'.'));
        if !starts || !left_ok {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut digit_count = 0usize;
        let mut has_cue = b == b'+' || b == b'(';
        let mut prev_space = false;
        while j < bytes.len() {
            let ch = bytes[j];
            if ch.is_ascii_digit() {
                digit_count += 1;
                prev_space = false;
                j += 1;
            } else if ch == b'+' && j == i {
                j += 1;
            } else if matches!(ch, b'-' | b'.' | b'(' | b')') {
                has_cue = true;
                prev_space = false;
                j += 1;
            } else if ch == b' ' && !prev_space && digit_count > 0 {
                has_cue = true;
                prev_space = true;
                j += 1;
            } else {
                break;
            }
        }
        let mut end = j;
        while end > i && matches!(bytes[end - 1], b' ' | b'-' | b'.' | b'(') {
            end -= 1;
        }
        if digit_count > 15 {
            i = end.max(i + 1);
            continue;
        }
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        let slice = &bytes[i..end];
        let looks_like_ssn = slice.len() == 11
            && matches!(slice[3], b'-' | b' ')
            && slice[3] == slice[6]
            && slice[0..3].iter().all(u8::is_ascii_digit)
            && slice[4..6].iter().all(u8::is_ascii_digit)
            && slice[7..11].iter().all(u8::is_ascii_digit);
        let looks_like_ipv4 = slice.iter().filter(|&&c| c == b'.').count() == 3;
        if right_ok
            && has_cue
            && (10..=15).contains(&digit_count)
            && !looks_like_ssn
            && !looks_like_ipv4
        {
            out.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn find_ibans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 15 <= bytes.len() {
        let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let header_ok = bytes[i].is_ascii_uppercase()
            && bytes[i + 1].is_ascii_uppercase()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit();
        if !left_ok || !header_ok {
            i += 1;
            continue;
        }
        let mut j = i + 4;
        let mut compact = Vec::with_capacity(34);
        compact.extend_from_slice(&bytes[i..i + 4]);
        let mut prev_space = false;
        while j < bytes.len() && compact.len() < 34 {
            let b = bytes[j];
            if b.is_ascii_uppercase() || b.is_ascii_digit() {
                compact.push(b);
                prev_space = false;
                j += 1;
            } else if b == b' ' && !prev_space {
                prev_space = true;
                j += 1;
            } else {
                break;
            }
        }
        let mut end = j;
        while end > i && bytes[end - 1] == b' ' {
            end -= 1;
        }
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if right_ok && (15..=34).contains(&compact.len()) && iban_mod97_valid(&compact) {
            out.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// Validates an uppercase compact `IBAN` using `ISO 13616` mod-97 arithmetic.
fn iban_mod97_valid(compact: &[u8]) -> bool {
    if compact.len() < 15 {
        return false;
    }
    let mut rem = 0u32;
    for &b in compact[4..].iter().chain(&compact[..4]) {
        if b.is_ascii_digit() {
            rem = (rem * 10 + u32::from(b - b'0')) % 97;
        } else if b.is_ascii_uppercase() {
            let val = u32::from(b - b'A') + 10;
            rem = (rem * 100 + val) % 97;
        } else {
            return false;
        }
    }
    rem == 1
}

fn find_ipv4s(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let left_ok = i == 0 || (!bytes[i - 1].is_ascii_digit() && bytes[i - 1] != b'.');
        if !left_ok || !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let mut cursor = i;
        let mut valid = true;
        for part in 0..4 {
            let start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() && cursor - start < 4 {
                cursor += 1;
            }
            let slice = &bytes[start..cursor];
            if slice.is_empty()
                || slice.len() > 3
                || (slice.len() > 1 && slice[0] == b'0')
                || parse_ascii_u16(slice) > 255
            {
                valid = false;
                break;
            }
            if part < 3 {
                if bytes.get(cursor) != Some(&b'.') {
                    valid = false;
                    break;
                }
                cursor += 1;
            }
        }
        let right_ok =
            cursor == bytes.len() || (!bytes[cursor].is_ascii_digit() && bytes[cursor] != b'.');
        if valid && right_ok {
            out.push((i, cursor));
            i = cursor;
        } else {
            i += 1;
        }
    }
    out
}

// -------------------------------------------------------------------------
// Linear-Time Thompson NFA Regex Engine (No External Regex Crate Needed)
// -------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum CharPred {
    Literal(char),
    Any,
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl CharPred {
    fn matches(&self, ch: char, case_insensitive: bool) -> bool {
        match self {
            Self::Literal(target) => {
                if case_insensitive {
                    ch.eq_ignore_ascii_case(target) || ch.to_lowercase().eq(target.to_lowercase())
                } else {
                    ch == *target
                }
            }
            Self::Any => ch != '\n',
            Self::Digit => ch.is_ascii_digit(),
            Self::NotDigit => !ch.is_ascii_digit(),
            Self::Word => ch.is_ascii_alphanumeric() || ch == '_',
            Self::NotWord => !(ch.is_ascii_alphanumeric() || ch == '_'),
            Self::Space => ch.is_whitespace(),
            Self::NotSpace => !ch.is_whitespace(),
            Self::Class { negated, ranges } => {
                let hit = ranges.iter().any(|&(lo, hi)| {
                    if case_insensitive {
                        let lc = ch.to_ascii_lowercase();
                        let llo = lo.to_ascii_lowercase();
                        let lhi = hi.to_ascii_lowercase();
                        (llo..=lhi).contains(&lc) || (lo..=hi).contains(&ch)
                    } else {
                        (lo..=hi).contains(&ch)
                    }
                });
                if *negated { !hit } else { hit }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Anchor {
    Start,
    End,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Debug, Clone)]
enum NfaState {
    Match,
    Char(CharPred, usize),
    Anchor(Anchor, usize),
    Split(usize, usize),
    Jump(usize),
}

#[derive(Debug, Clone)]
enum RegexAst {
    Empty,
    Char(CharPred),
    Anchor(Anchor),
    Concat(Vec<Self>),
    Alt(Vec<Self>),
    Repeat {
        inner: Box<Self>,
        min: usize,
        max: Option<usize>,
    },
}

struct NfaRegex {
    states: Vec<NfaState>,
    start: usize,
    case_insensitive: bool,
}

impl NfaRegex {
    fn compile(pattern: &str) -> Result<Self, ProtectError> {
        let (case_insensitive, body) = if let Some(rest) = pattern.strip_prefix("(?i)") {
            (true, rest)
        } else {
            (false, pattern)
        };
        let chars: Vec<char> = body.chars().collect();
        let mut parser = RegexParser {
            chars: &chars,
            pos: 0,
        };
        let ast = parser.parse_alt()?;
        if parser.pos != chars.len() {
            return Err(ProtectError::InvalidInput(
                "unexpected trailing regex token",
            ));
        }

        let mut compiler = NfaCompiler { states: Vec::new() };
        let (start, exits) = compiler.compile_ast(&ast);
        let accept = compiler.push(NfaState::Match);
        compiler.patch(&exits, accept);
        Ok(Self {
            states: compiler.states,
            start,
            case_insensitive,
        })
    }

    fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        let chars: Vec<(usize, usize, char)> = text
            .char_indices()
            .map(|(byte_idx, ch)| (byte_idx, byte_idx + ch.len_utf8(), ch))
            .collect();
        let mut matches = Vec::new();
        let mut pos = 0usize;
        while pos <= chars.len() {
            if let Some(end_char_idx) = self.longest_match_at(&chars, pos) {
                let byte_start = chars.get(pos).map_or(text.len(), |c| c.0);
                let byte_end = if end_char_idx == 0 {
                    byte_start
                } else {
                    chars[end_char_idx - 1].1
                };
                if byte_end > byte_start {
                    matches.push((byte_start, byte_end));
                    pos = end_char_idx;
                    continue;
                }
            }
            pos += 1;
        }
        matches
    }

    fn longest_match_at(&self, chars: &[(usize, usize, char)], start_idx: usize) -> Option<usize> {
        let n_states = self.states.len();
        let mut current = Vec::with_capacity(n_states);
        let mut next = Vec::with_capacity(n_states);
        let mut visited = vec![0usize; n_states];
        let mut gen_id = 1usize;

        self.add_closure(
            self.start,
            chars,
            start_idx,
            &mut current,
            &mut visited,
            gen_id,
        );

        let mut best_end: Option<usize> = None;
        if current
            .iter()
            .any(|&s| matches!(self.states[s], NfaState::Match))
        {
            best_end = Some(start_idx);
        }

        let mut idx = start_idx;
        while idx < chars.len() && !current.is_empty() {
            let ch = chars[idx].2;
            next.clear();
            gen_id += 1;
            for &state_id in &current {
                if let NfaState::Char(pred, target) = &self.states[state_id]
                    && pred.matches(ch, self.case_insensitive)
                {
                    self.add_closure(*target, chars, idx + 1, &mut next, &mut visited, gen_id);
                }
            }
            idx += 1;
            std::mem::swap(&mut current, &mut next);
            if current
                .iter()
                .any(|&s| matches!(self.states[s], NfaState::Match))
            {
                best_end = Some(idx);
            }
        }
        best_end
    }

    fn add_closure(
        &self,
        start_state: usize,
        chars: &[(usize, usize, char)],
        char_pos: usize,
        out: &mut Vec<usize>,
        visited: &mut [usize],
        gen_id: usize,
    ) {
        let mut stack = vec![start_state];
        while let Some(state_id) = stack.pop() {
            if visited[state_id] == gen_id {
                continue;
            }
            visited[state_id] = gen_id;
            match &self.states[state_id] {
                NfaState::Jump(target) => stack.push(*target),
                NfaState::Split(a, b) => {
                    stack.push(*b);
                    stack.push(*a);
                }
                NfaState::Anchor(anchor, target) => {
                    if anchor_matches(*anchor, chars, char_pos) {
                        stack.push(*target);
                    }
                }
                NfaState::Char(..) | NfaState::Match => out.push(state_id),
            }
        }
    }
}

fn anchor_matches(anchor: Anchor, chars: &[(usize, usize, char)], pos: usize) -> bool {
    let prev = pos.checked_sub(1).and_then(|i| chars.get(i)).map(|c| c.2);
    let curr = chars.get(pos).map(|c| c.2);
    let is_word = |opt: Option<char>| opt.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    match anchor {
        Anchor::Start => pos == 0 || prev == Some('\n'),
        Anchor::End => pos == chars.len() || curr == Some('\n'),
        Anchor::WordBoundary => is_word(prev) != is_word(curr),
        Anchor::NotWordBoundary => is_word(prev) == is_word(curr),
    }
}

struct NfaCompiler {
    states: Vec<NfaState>,
}

impl NfaCompiler {
    fn push(&mut self, state: NfaState) -> usize {
        let id = self.states.len();
        self.states.push(state);
        id
    }

    fn patch(&mut self, exits: &[usize], target: usize) {
        for &state_id in exits {
            match &mut self.states[state_id] {
                NfaState::Char(_, next) | NfaState::Anchor(_, next) | NfaState::Jump(next) => {
                    *next = target;
                }
                NfaState::Split(_, b) => {
                    *b = target;
                }
                NfaState::Match => {}
            }
        }
    }

    fn compile_ast(&mut self, ast: &RegexAst) -> (usize, Vec<usize>) {
        match ast {
            RegexAst::Empty => {
                let id = self.push(NfaState::Jump(0));
                (id, vec![id])
            }
            RegexAst::Char(pred) => {
                let id = self.push(NfaState::Char(pred.clone(), 0));
                (id, vec![id])
            }
            RegexAst::Anchor(anchor) => {
                let id = self.push(NfaState::Anchor(*anchor, 0));
                (id, vec![id])
            }
            RegexAst::Concat(items) => {
                if items.is_empty() {
                    return self.compile_ast(&RegexAst::Empty);
                }
                let mut iter = items.iter();
                let first = iter.next().map(|a| self.compile_ast(a));
                let Some((start, mut exits)) = first else {
                    return self.compile_ast(&RegexAst::Empty);
                };
                for item in iter {
                    let (next_start, next_exits) = self.compile_ast(item);
                    self.patch(&exits, next_start);
                    exits = next_exits;
                }
                (start, exits)
            }
            RegexAst::Alt(branches) => {
                if branches.is_empty() {
                    return self.compile_ast(&RegexAst::Empty);
                }
                let compiled: Vec<(usize, Vec<usize>)> =
                    branches.iter().map(|b| self.compile_ast(b)).collect();
                let mut cur_start = compiled[0].0;
                let mut all_exits = compiled[0].1.clone();
                for (b_start, b_exits) in compiled.into_iter().skip(1) {
                    let split = self.push(NfaState::Split(cur_start, b_start));
                    cur_start = split;
                    all_exits.extend(b_exits);
                }
                (cur_start, all_exits)
            }
            RegexAst::Repeat { inner, min, max } => {
                let mut seq = Vec::new();
                for _ in 0..*min {
                    seq.push((**inner).clone());
                }
                match max {
                    None => {
                        // Zero or more repetitions of inner.
                        let (prefix_start, prefix_exits) = if seq.is_empty() {
                            (None, Vec::new())
                        } else {
                            let (s, e) = self.compile_ast(&RegexAst::Concat(seq));
                            (Some(s), e)
                        };
                        let split = self.push(NfaState::Split(0, 0));
                        let (body_start, body_exits) = self.compile_ast(inner);
                        if let NfaState::Split(a, _) = &mut self.states[split] {
                            *a = body_start;
                        }
                        self.patch(&body_exits, split);
                        if let Some(p_start) = prefix_start {
                            self.patch(&prefix_exits, split);
                            (p_start, vec![split])
                        } else {
                            (split, vec![split])
                        }
                    }
                    Some(max_val) => {
                        let extra = max_val.saturating_sub(*min);
                        for _ in 0..extra {
                            seq.push(RegexAst::Alt(vec![(**inner).clone(), RegexAst::Empty]));
                        }
                        self.compile_ast(&RegexAst::Concat(seq))
                    }
                }
            }
        }
    }
}

struct RegexParser<'a> {
    chars: &'a [char],
    pos: usize,
}

impl RegexParser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_alt(&mut self) -> Result<RegexAst, ProtectError> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap_or(RegexAst::Empty))
        } else {
            Ok(RegexAst::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<RegexAst, ProtectError> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == '|' || ch == ')' {
                break;
            }
            let atom = self.parse_atom()?;
            let quantified = self.parse_quantifier(atom)?;
            items.push(quantified);
        }
        if items.is_empty() {
            Ok(RegexAst::Empty)
        } else if items.len() == 1 {
            Ok(items.pop().unwrap_or(RegexAst::Empty))
        } else {
            Ok(RegexAst::Concat(items))
        }
    }

    fn parse_atom(&mut self) -> Result<RegexAst, ProtectError> {
        let ch = self
            .next()
            .ok_or(ProtectError::InvalidInput("unexpected end of regex"))?;
        match ch {
            '.' => Ok(RegexAst::Char(CharPred::Any)),
            '^' => Ok(RegexAst::Anchor(Anchor::Start)),
            '$' => Ok(RegexAst::Anchor(Anchor::End)),
            '(' => {
                // Support non-capturing (?:...) groups.
                if self.chars.get(self.pos..self.pos + 2) == Some(&['?', ':']) {
                    self.pos += 2;
                }
                let inner = self.parse_alt()?;
                if self.next() != Some(')') {
                    return Err(ProtectError::InvalidInput("unclosed regex group '('"));
                }
                Ok(inner)
            }
            '[' => self.parse_class(),
            '\\' => self.parse_escape(),
            '*' | '+' | '?' | '{' => Err(ProtectError::InvalidInput(
                "regex quantifier has no preceding atom",
            )),
            other => Ok(RegexAst::Char(CharPred::Literal(other))),
        }
    }

    fn parse_escape(&mut self) -> Result<RegexAst, ProtectError> {
        let esc = self
            .next()
            .ok_or(ProtectError::InvalidInput("dangling backslash in regex"))?;
        Ok(match esc {
            'd' => RegexAst::Char(CharPred::Digit),
            'D' => RegexAst::Char(CharPred::NotDigit),
            'w' => RegexAst::Char(CharPred::Word),
            'W' => RegexAst::Char(CharPred::NotWord),
            's' => RegexAst::Char(CharPred::Space),
            'S' => RegexAst::Char(CharPred::NotSpace),
            'b' => RegexAst::Anchor(Anchor::WordBoundary),
            'B' => RegexAst::Anchor(Anchor::NotWordBoundary),
            'n' => RegexAst::Char(CharPred::Literal('\n')),
            'r' => RegexAst::Char(CharPred::Literal('\r')),
            't' => RegexAst::Char(CharPred::Literal('\t')),
            other => RegexAst::Char(CharPred::Literal(other)),
        })
    }

    fn parse_class(&mut self) -> Result<RegexAst, ProtectError> {
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut ranges = Vec::new();
        let mut first = true;
        while let Some(ch) = self.next() {
            if ch == ']' && !first {
                return Ok(RegexAst::Char(CharPred::Class { negated, ranges }));
            }
            first = false;
            let start = if ch == '\\' {
                let esc = self
                    .next()
                    .ok_or(ProtectError::InvalidInput("dangling escape in regex class"))?;
                match esc {
                    'd' => {
                        ranges.push(('0', '9'));
                        continue;
                    }
                    'w' => {
                        ranges.push(('a', 'z'));
                        ranges.push(('A', 'Z'));
                        ranges.push(('0', '9'));
                        ranges.push(('_', '_'));
                        continue;
                    }
                    's' => {
                        ranges.push((' ', ' '));
                        ranges.push(('\t', '\r'));
                        continue;
                    }
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    other => other,
                }
            } else {
                ch
            };
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']') {
                self.pos += 1;
                let end_raw = self.next().ok_or(ProtectError::InvalidInput(
                    "incomplete range in regex class",
                ))?;
                let end = if end_raw == '\\' {
                    self.next()
                        .ok_or(ProtectError::InvalidInput("dangling escape in regex range"))?
                } else {
                    end_raw
                };
                if start > end {
                    return Err(ProtectError::InvalidInput(
                        "inverted character range in regex",
                    ));
                }
                ranges.push((start, end));
            } else {
                ranges.push((start, start));
            }
        }
        Err(ProtectError::InvalidInput(
            "unclosed regex character class '['",
        ))
    }

    fn parse_quantifier(&mut self, atom: RegexAst) -> Result<RegexAst, ProtectError> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => self.parse_brace_quantifier()?,
            _ => return Ok(atom),
        };
        // Consume optional lazy '?' modifier.
        if self.peek() == Some('?') {
            self.pos += 1;
        }
        if min > 100 || max.is_some_and(|m| m > 100) {
            return Err(ProtectError::LimitExceeded(
                "regex repetition bound exceeds 100",
            ));
        }
        Ok(RegexAst::Repeat {
            inner: Box::new(atom),
            min,
            max,
        })
    }

    fn parse_brace_quantifier(&mut self) -> Result<(usize, Option<usize>), ProtectError> {
        self.pos += 1; // consume '{'
        let min = self.parse_uint()?;
        let max = match self.peek() {
            Some('}') => {
                self.pos += 1;
                Some(min)
            }
            Some(',') => {
                self.pos += 1;
                if self.peek() == Some('}') {
                    self.pos += 1;
                    None
                } else {
                    let upper = self.parse_uint()?;
                    if self.next() != Some('}') || upper < min {
                        return Err(ProtectError::InvalidInput("invalid regex {m,n} quantifier"));
                    }
                    Some(upper)
                }
            }
            _ => {
                return Err(ProtectError::InvalidInput(
                    "unclosed regex {m,n} quantifier",
                ));
            }
        };
        Ok((min, max))
    }

    fn parse_uint(&mut self) -> Result<usize, ProtectError> {
        let start = self.pos;
        let mut value = 0usize;
        while let Some(ch) = self.peek() {
            if let Some(d) = ch.to_digit(10) {
                value = value
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(d as usize))
                    .ok_or(ProtectError::InvalidInput("regex quantifier overflow"))?;
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(ProtectError::InvalidInput(
                "expected integer in regex quantifier",
            ));
        }
        Ok(value)
    }
}

// =========================================================================
// Per-Page CMYK Ink Coverage (E-66)
// =========================================================================

/// Per-page `CMYK` ink coverage summary in percent (`0.0..=100.0` per channel, `0.0..=400.0` `TAC`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct InkCoverage {
    /// Zero-based page index measured.
    pub page: usize,
    /// Mean cyan channel coverage across the page (`0.0..=100.0`).
    pub cyan_pct: f32,
    /// Mean magenta channel coverage across the page (`0.0..=100.0`).
    pub magenta_pct: f32,
    /// Mean yellow channel coverage across the page (`0.0..=100.0`).
    pub yellow_pct: f32,
    /// Mean black (key) channel coverage across the page (`0.0..=100.0`).
    pub black_pct: f32,
    /// Mean total ink coverage (`C + M + Y + K`, `0.0..=400.0`).
    pub total_ink_pct: f32,
    /// Peak single-pixel Total Area Coverage (`max(C + M + Y + K)`, `0.0..=400.0`).
    pub max_pixel_tac_pct: f32,
}

/// Computes `CMYK` ink coverage statistics for `page_index` by rasterizing page vector paths,
/// text, images, and shadings into `DeviceCMYK` at `dpi` resolution.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `dpi` is non-positive or non-finite, or propagates
/// page range, syntax, content, or cancellation errors.
pub fn page_ink_coverage(
    file: &File,
    loader: &Loader,
    page_index: usize,
    dpi: f32,
    cancel: &CancelToken,
) -> Result<InkCoverage, ProtectError> {
    cancel.check()?;
    if !dpi.is_finite() || dpi <= 0.0 {
        return Err(ProtectError::InvalidInput(
            "DPI must be finite and positive",
        ));
    }
    let page = file.page(page_index)?;
    let (page_w, page_h) = page.geometry(file).size();
    let scale = dpi / 72.0;
    let raw_w = (page_w * scale).round().max(1.0) as usize;
    let raw_h = (page_h * scale).round().max(1.0) as usize;
    let clamp_scale = if raw_w > MAX_INK_RASTER_DIM || raw_h > MAX_INK_RASTER_DIM {
        (MAX_INK_RASTER_DIM as f32 / raw_w.max(raw_h) as f32).min(1.0)
    } else {
        1.0
    };
    let width = ((raw_w as f32 * clamp_scale).round() as usize).clamp(1, MAX_INK_RASTER_DIM);
    let height = ((raw_h as f32 * clamp_scale).round() as usize).clamp(1, MAX_INK_RASTER_DIM);
    let sx = width as f32 / page_w.max(1.0);
    let sy = height as f32 / page_h.max(1.0);

    let mut rasterizer = CmykInkRasterizer {
        width,
        height,
        sx,
        sy,
        pixels: vec![[0.0f32; 4]; width * height],
        subpaths: Vec::new(),
        current_subpath: Vec::new(),
    };
    inspect_page(loader, page_index, &mut rasterizer, cancel)?;

    let count = rasterizer.pixels.len() as f64;
    let mut sum_c = 0.0f64;
    let mut sum_m = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut sum_k = 0.0f64;
    let mut max_tac = 0.0f32;

    for &[c, m, y, k] in &rasterizer.pixels {
        let c = c.clamp(0.0, 1.0);
        let m = m.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        let k = k.clamp(0.0, 1.0);
        sum_c += f64::from(c);
        sum_m += f64::from(m);
        sum_y += f64::from(y);
        sum_k += f64::from(k);
        let tac = (c + m + y + k) * 100.0;
        if tac > max_tac {
            max_tac = tac;
        }
    }

    let cyan_pct = (sum_c / count * 100.0) as f32;
    let magenta_pct = (sum_m / count * 100.0) as f32;
    let yellow_pct = (sum_y / count * 100.0) as f32;
    let black_pct = (sum_k / count * 100.0) as f32;

    Ok(InkCoverage {
        page: page_index,
        cyan_pct,
        magenta_pct,
        yellow_pct,
        black_pct,
        total_ink_pct: cyan_pct + magenta_pct + yellow_pct + black_pct,
        max_pixel_tac_pct: max_tac,
    })
}

struct CmykInkRasterizer {
    width: usize,
    height: usize,
    sx: f32,
    sy: f32,
    pixels: Vec<[f32; 4]>,
    subpaths: Vec<(Vec<Point>, bool)>,
    current_subpath: Vec<Point>,
}

impl CmykInkRasterizer {
    fn to_pixel(&self, pt: Point) -> Point {
        Point::new(pt.x * self.sx, pt.y * self.sy)
    }

    fn blend_pixel(&mut self, x: usize, y: usize, cmyk: [f32; 4], alpha: f32) {
        if x >= self.width || y >= self.height || alpha <= 0.0 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        let inv = 1.0 - a;
        let dst = &mut self.pixels[y * self.width + x];
        for i in 0..4 {
            dst[i] = cmyk[i].clamp(0.0, 1.0) * a + dst[i] * inv;
        }
    }

    fn fill_rect_page(&mut self, rect: Rect, cmyk: [f32; 4], alpha: f32) {
        if !rect.is_valid() {
            return;
        }
        let x0 = (rect.x0 * self.sx).floor().max(0.0) as usize;
        let y0 = (rect.y0 * self.sy).floor().max(0.0) as usize;
        let x1 = (rect.x1 * self.sx).ceil().min(self.width as f32).max(0.0) as usize;
        let y1 = (rect.y1 * self.sy).ceil().min(self.height as f32).max(0.0) as usize;
        for y in y0..y1 {
            for x in x0..x1 {
                self.blend_pixel(x, y, cmyk, alpha);
            }
        }
    }

    fn flush_subpath(&mut self, closed: bool) {
        if !self.current_subpath.is_empty() {
            let pts = std::mem::take(&mut self.current_subpath);
            self.subpaths.push((pts, closed));
        }
    }

    fn fill_current_path(&mut self, ctm: Matrix, rule: FillRule, cmyk: [f32; 4], alpha: f32) {
        let mut edges: Vec<(Point, Point)> = Vec::new();
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for (pts, _) in self
            .subpaths
            .iter()
            .chain(std::iter::once(&(self.current_subpath.clone(), false)))
        {
            if pts.len() < 2 {
                continue;
            }
            let transformed: Vec<Point> = pts
                .iter()
                .map(|&p| self.to_pixel(ctm.transform_point(p)))
                .collect();
            for p in &transformed {
                min_y = min_y.min(p.y);
                max_y = max_y.max(p.y);
            }
            for win in transformed.windows(2) {
                edges.push((win[0], win[1]));
            }
            if let (Some(&last), Some(&first)) = (transformed.last(), transformed.first()) {
                edges.push((last, first));
            }
        }
        if edges.is_empty() || !min_y.is_finite() {
            return;
        }

        let y_start = min_y.floor().max(0.0) as usize;
        let y_end = (max_y.ceil().min(self.height as f32).max(0.0)) as usize;
        let mut crossings: Vec<(f32, i32)> = Vec::new();

        for y in y_start..y_end {
            let scan_y = y as f32 + 0.5;
            crossings.clear();
            for &(p0, p1) in &edges {
                let (a, b, dir) = if p0.y <= p1.y {
                    (p0, p1, 1)
                } else {
                    (p1, p0, -1)
                };
                if scan_y >= a.y && scan_y < b.y && (b.y - a.y).abs() > 1e-6 {
                    let t = (scan_y - a.y) / (b.y - a.y);
                    let x = a.x + t * (b.x - a.x);
                    crossings.push((x, dir));
                }
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));

            match rule {
                FillRule::EvenOdd => {
                    for pair in crossings.as_chunks::<2>().0 {
                        let x0 = pair[0].0.floor().max(0.0) as usize;
                        let x1 = pair[1].0.ceil().min(self.width as f32).max(0.0) as usize;
                        for x in x0..x1 {
                            self.blend_pixel(x, y, cmyk, alpha);
                        }
                    }
                }
                FillRule::NonZero => {
                    let mut winding = 0i32;
                    for pair in crossings.windows(2) {
                        winding += pair[0].1;
                        if winding != 0 {
                            let x0 = pair[0].0.floor().max(0.0) as usize;
                            let x1 = pair[1].0.ceil().min(self.width as f32).max(0.0) as usize;
                            for x in x0..x1 {
                                self.blend_pixel(x, y, cmyk, alpha);
                            }
                        }
                    }
                }
            }
        }
    }

    fn stroke_current_path(&mut self, ctm: Matrix, line_width: f32, cmyk: [f32; 4], alpha: f32) {
        let scale = ((ctm.a.hypot(ctm.b) + ctm.c.hypot(ctm.d)) * 0.5).max(1.0);
        let half_px = ((line_width.max(0.5) * scale * self.sx.max(self.sy)) * 0.5).max(0.5);
        let all_paths: Vec<(Vec<Point>, bool)> = self
            .subpaths
            .iter()
            .cloned()
            .chain(std::iter::once((self.current_subpath.clone(), false)))
            .collect();

        for (pts, closed) in all_paths {
            if pts.len() < 2 {
                continue;
            }
            let transformed: Vec<Point> = pts
                .iter()
                .map(|&p| self.to_pixel(ctm.transform_point(p)))
                .collect();
            let mut segs: Vec<(Point, Point)> =
                transformed.windows(2).map(|w| (w[0], w[1])).collect();
            if closed && let (Some(&last), Some(&first)) = (transformed.last(), transformed.first())
            {
                segs.push((last, first));
            }
            for (p0, p1) in segs {
                self.paint_thick_segment(p0, p1, half_px, cmyk, alpha);
            }
        }
    }

    fn paint_thick_segment(
        &mut self,
        p0: Point,
        p1: Point,
        half_px: f32,
        cmyk: [f32; 4],
        alpha: f32,
    ) {
        let x0 = (p0.x.min(p1.x) - half_px).floor().max(0.0) as usize;
        let x1 = (p0.x.max(p1.x) + half_px)
            .ceil()
            .min(self.width as f32)
            .max(0.0) as usize;
        let y0 = (p0.y.min(p1.y) - half_px).floor().max(0.0) as usize;
        let y1 = (p0.y.max(p1.y) + half_px)
            .ceil()
            .min(self.height as f32)
            .max(0.0) as usize;
        let dx = p1.x - p0.x;
        let dy = p1.y - p0.y;
        let len_sq = dx * dx + dy * dy;
        let rad_sq = half_px * half_px;

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let t = if len_sq > 1e-6 {
                    (((px - p0.x) * dx + (py - p0.y) * dy) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cx = p0.x + t * dx;
                let cy = p0.y + t * dy;
                let d2 = (px - cx) * (px - cx) + (py - cy) * (py - cy);
                if d2 <= rad_sq {
                    self.blend_pixel(x, y, cmyk, alpha);
                }
            }
        }
    }

    fn paint_image(&mut self, image: &Image, ctm: Matrix, alpha: f32, context: &FilterContext<'_>) {
        let ImageKind::Color(space) = image.kind() else {
            return;
        };
        let params = context.state().color_params(PaintTarget::Fill);
        let src_space = context.default_color_spaces().resolve(space);
        let Ok(converter) = Converter::new(&src_space, &ColorSpace::device_cmyk(), params) else {
            return;
        };
        let req = ImageRequest {
            reduce: 0,
            limit: context.loader().limits().max_bitmap,
        };
        let Ok(raster) = image.decode(req, context.cancel_token()) else {
            return;
        };
        let pixel_count = (raster.width as usize).saturating_mul(raster.height as usize);
        if pixel_count == 0 {
            return;
        }
        let extra = ExtraChannels {
            source: usize::from(raster.has_alpha),
            destination: 0,
        };
        let mut cmyk_u8 = vec![0u8; pixel_count * 4];
        match &raster.samples {
            RasterSamples::Eight(samples) => {
                converter.convert_pixels_8(samples, &mut cmyk_u8, extra);
            }
            RasterSamples::Sixteen(samples) => {
                let mut cmyk_u16 = vec![0u16; pixel_count * 4];
                converter.convert_pixels_16(samples, &mut cmyk_u16, extra);
                for (dst, src) in cmyk_u8.iter_mut().zip(cmyk_u16.iter()) {
                    *dst = (*src >> 8) as u8;
                }
            }
        }

        // Map unit square [0,1]^2 through ctm to page space and sample onto raster grid.
        let unit_rect = ctm.transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        let Some(inv) = ctm.invert() else {
            return;
        };
        let x0 = (unit_rect.x0 * self.sx).floor().max(0.0) as usize;
        let y0 = (unit_rect.y0 * self.sy).floor().max(0.0) as usize;
        let x1 = (unit_rect.x1 * self.sx)
            .ceil()
            .min(self.width as f32)
            .max(0.0) as usize;
        let y1 = (unit_rect.y1 * self.sy)
            .ceil()
            .min(self.height as f32)
            .max(0.0) as usize;

        for y in y0..y1 {
            let page_y = (y as f32 + 0.5) / self.sy;
            for x in x0..x1 {
                let page_x = (x as f32 + 0.5) / self.sx;
                let u_pt = inv.transform_point(Point::new(page_x, page_y));
                if u_pt.x < 0.0 || u_pt.x > 1.0 || u_pt.y < 0.0 || u_pt.y > 1.0 {
                    continue;
                }
                let ix = ((u_pt.x * raster.width as f32).floor() as usize)
                    .min(raster.width as usize - 1);
                // PDF images have row 0 at y = 1.
                let iy = (((1.0 - u_pt.y) * raster.height as f32).floor() as usize)
                    .min(raster.height as usize - 1);
                let base = (iy * raster.width as usize + ix) * 4;
                let cmyk = [
                    f32::from(cmyk_u8[base]) / 255.0,
                    f32::from(cmyk_u8[base + 1]) / 255.0,
                    f32::from(cmyk_u8[base + 2]) / 255.0,
                    f32::from(cmyk_u8[base + 3]) / 255.0,
                ];
                self.blend_pixel(x, y, cmyk, alpha);
            }
        }
    }
}

fn current_color_to_cmyk(target: PaintTarget, context: &FilterContext<'_>) -> Option<[f32; 4]> {
    let state = context.state();
    let color = state.color(target);
    let space = color.color_space()?;
    let resolved = context.default_color_spaces().resolve(space);
    let params = state.color_params(target);
    let converter = Converter::new(&resolved, &ColorSpace::device_cmyk(), params).ok()?;
    let mut out = [0.0f32; 4];
    converter.convert(&color.components, &mut out);
    Some(out)
}

fn flatten_cubic(p0: Point, p1: Point, p2: Point, p3: Point, dst: &mut Vec<Point>) {
    const STEPS: usize = 8;
    for step in 1..=STEPS {
        let t = step as f32 / STEPS as f32;
        let mt = 1.0 - t;
        let x = mt * mt * mt * p0.x
            + 3.0 * mt * mt * t * p1.x
            + 3.0 * mt * t * t * p2.x
            + t * t * t * p3.x;
        let y = mt * mt * mt * p0.y
            + 3.0 * mt * mt * t * p1.y
            + 3.0 * mt * t * t * p2.y
            + t * t * t * p3.y;
        dst.push(Point::new(x, y));
    }
}

impl ContentFilter for CmykInkRasterizer {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        match operation {
            Operation::MoveTo(pt) => {
                self.flush_subpath(false);
                self.current_subpath.push(*pt);
            }
            Operation::LineTo(pt) => {
                self.current_subpath.push(*pt);
            }
            Operation::CurveTo(p1, p2, p3) => {
                let p0 = self.current_subpath.last().copied().unwrap_or(*p1);
                flatten_cubic(p0, *p1, *p2, *p3, &mut self.current_subpath);
            }
            Operation::CurveFromCurrent(p2, p3) => {
                let p0 = self.current_subpath.last().copied().unwrap_or(*p2);
                flatten_cubic(p0, p0, *p2, *p3, &mut self.current_subpath);
            }
            Operation::CurveToFinal(p1, p3) => {
                let p0 = self.current_subpath.last().copied().unwrap_or(*p1);
                flatten_cubic(p0, *p1, *p3, *p3, &mut self.current_subpath);
            }
            Operation::ClosePath => {
                self.flush_subpath(true);
            }
            Operation::Rectangle {
                origin,
                width,
                height,
            } => {
                self.flush_subpath(false);
                let p0 = *origin;
                let p1 = Point::new(origin.x + *width, origin.y);
                let p2 = Point::new(origin.x + *width, origin.y + *height);
                let p3 = Point::new(origin.x, origin.y + *height);
                self.subpaths.push((vec![p0, p1, p2, p3], true));
            }
            Operation::PaintPath(painting) => {
                let state = context.state();
                let ctm = state.ctm;
                if let Some(rule) = painting.fill()
                    && let Some(cmyk) = current_color_to_cmyk(PaintTarget::Fill, context)
                {
                    self.fill_current_path(ctm, rule, cmyk, state.fill_alpha);
                }
                if painting.strokes()
                    && let Some(cmyk) = current_color_to_cmyk(PaintTarget::Stroke, context)
                {
                    self.stroke_current_path(ctm, state.line.width, cmyk, state.stroke_alpha);
                }
                self.subpaths.clear();
                self.current_subpath.clear();
            }
            Operation::XObject(name) => {
                if let Some(listed) = context.resource(ResourceKind::XObject, name)
                    && let Object::Stream(stream) = context.loader().file().resolve(&listed)
                    && read::name(context.loader().file(), &stream.dict, "Subtype").as_deref()
                        == Some("Image")
                    && let Ok(image) = context.loader().image(&stream, &context.resources())
                {
                    let state = context.state();
                    self.paint_image(&image, state.ctm, state.fill_alpha, context);
                }
            }
            Operation::InlineImage(stream) => {
                if let Ok(image) = context.loader().image(stream, &context.resources()) {
                    let state = context.state();
                    self.paint_image(&image, state.ctm, state.fill_alpha, context);
                }
            }
            op if op.shows_text() => {
                let state = context.state();
                let mode_paint = state.text.mode.painting;
                if mode_paint == GlyphPainting::Invisible {
                    return Ok(Step::Keep);
                }
                let target = match mode_paint {
                    GlyphPainting::Stroke => PaintTarget::Stroke,
                    _ => PaintTarget::Fill,
                };
                let alpha = match target {
                    PaintTarget::Fill => state.fill_alpha,
                    PaintTarget::Stroke => state.stroke_alpha,
                };
                let Some(cmyk) = current_color_to_cmyk(target, context) else {
                    return Ok(Step::Keep);
                };
                let mut text_state = state.text.clone();
                let ctm = state.ctm;
                if let Some(font) = text_state.font.clone() {
                    let writing = font.writing_mode();
                    let mut boxes = Vec::new();
                    text_state.show(op, |code, glyph_mat| {
                        let adv = match (writing, &code.vertical) {
                            (WritingMode::Vertical, Some(v)) => v.advance,
                            _ => code.width,
                        };
                        let em = glyph_em_rect(&font, writing, adv);
                        boxes.push(glyph_mat.concat(ctm).transform_rect(em));
                    });
                    for rect in boxes {
                        self.fill_rect_page(rect, cmyk, alpha);
                    }
                }
            }
            _ => {}
        }
        Ok(Step::Keep)
    }

    fn enters(&self, kind: StreamKind) -> bool {
        kind != StreamKind::SoftMask
    }

    fn needs_position(&self) -> bool {
        true
    }
}

// =========================================================================
// ICC Output-Profile Recoloring (E-68)
// =========================================================================

/// Output intent subtype embedded alongside the target `ICC` profile in `/OutputIntents`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum OutputIntentSubtype {
    /// `PDF/A` archival output intent (`/GTS_PDFA1`).
    #[default]
    PdfA1,
    /// `PDF/X` press-ready output intent (`/GTS_PDFX`).
    PdfX,
    /// `PDF/E` engineering output intent (`/ISO_PDFE1`).
    PdfE1,
}

impl OutputIntentSubtype {
    const fn pdf_name(self) -> &'static str {
        match self {
            Self::PdfA1 => "GTS_PDFA1",
            Self::PdfX => "GTS_PDFX",
            Self::PdfE1 => "ISO_PDFE1",
        }
    }
}

/// Options for [`recolor_to_icc_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IccRecolorOptions {
    /// Zero-based page indices to recolor, or `None` for every page.
    pub pages: Option<Vec<usize>>,
    /// `/OutputConditionIdentifier` written to the embedded `/OutputIntents` dictionary.
    pub output_condition_identifier: String,
    /// Optional human-readable `/OutputCondition`.
    pub output_condition: Option<String>,
    /// Optional `/RegistryName` (e.g. `"http://www.color.org"`).
    pub registry_name: Option<String>,
    /// Output intent subtype (`/S`).
    pub intent_subtype: OutputIntentSubtype,
}

impl Default for IccRecolorOptions {
    fn default() -> Self {
        Self {
            pages: None,
            output_condition_identifier: "Custom ICC Profile".to_owned(),
            output_condition: None,
            registry_name: Some("http://www.color.org".to_owned()),
            intent_subtype: OutputIntentSubtype::PdfA1,
        }
    }
}

/// Converts page colors and raster images to the device color space defined by `icc_profile`
/// using [`rupdf_color::Converter`] and embeds `icc_profile` in `/OutputIntents`.
///
/// Supports 1-channel (`Gray`), 3-channel (`RGB`), and 4-channel (`CMYK`) `ICC` output profiles.
///
/// # Errors
///
/// Returns [`ProtectError::InvalidInput`] if `icc_profile` is malformed,
/// [`ProtectError::Unsupported`] for non-`Gray`/`RGB`/`CMYK` profiles, or propagates page range,
/// content rewriting, or cancellation errors.
pub fn recolor_to_icc_profile(
    file: &File,
    loader: &Loader,
    icc_profile: &[u8],
    options: &IccRecolorOptions,
    cancel: &CancelToken,
) -> Result<File, ProtectError> {
    cancel.check()?;
    let parsed = IccProfile::parse(icc_profile)
        .map_err(|_| ProtectError::InvalidInput("invalid ICC output profile"))?;
    let (channels, device_name) = match parsed.space() {
        IccSpace::Gray => (1usize, "DeviceGray"),
        IccSpace::Rgb => (3usize, "DeviceRGB"),
        IccSpace::Cmyk => (4usize, "DeviceCMYK"),
        _ => {
            return Err(ProtectError::Unsupported(
                "ICC recoloring supports Gray, RGB, and CMYK profiles",
            ));
        }
    };
    let target_space = ColorSpace::from_icc(icc_profile, channels)
        .map_err(|_| ProtectError::InvalidInput("ICC profile color space could not be built"))?;

    let pages = read::page_list(file, options.pages.as_deref())?;
    let mut edit = Edit::new(file);
    let mut filter = IccProfileRecolorer {
        target_space,
        channels,
        device_name,
    };
    rewrite_pages(&mut edit, loader, &pages, &mut filter, cancel)?;

    // Embed the ICC profile stream as /DestOutputProfile in /OutputIntents.
    let compressed_icc = encode_flate(icc_profile, FLATE_LEVEL);
    let mut icc_dict = Dict::new();
    icc_dict.set("N", channels as i64);
    icc_dict.set("Alternate", Object::name(device_name));
    icc_dict.set("Filter", Object::name("FlateDecode"));
    icc_dict.set("Length", compressed_icc.len() as i64);
    let icc_ref = edit.add(Stream::new(icc_dict, compressed_icc));

    let identifier = if options.output_condition_identifier.is_empty() {
        let desc = parsed.description();
        if desc.is_empty() {
            "Custom ICC Profile".to_owned()
        } else {
            desc.to_owned()
        }
    } else {
        options.output_condition_identifier.clone()
    };

    let mut intent = Dict::new();
    intent.set("Type", Object::name("OutputIntent"));
    intent.set("S", Object::name(options.intent_subtype.pdf_name()));
    intent.set(
        "OutputConditionIdentifier",
        PdfString::from_text(&identifier),
    );
    if let Some(cond) = &options.output_condition {
        intent.set("OutputCondition", PdfString::from_text(cond));
    }
    if let Some(reg) = &options.registry_name {
        intent.set("RegistryName", PdfString::from_text(reg));
    }
    intent.set("DestOutputProfile", icc_ref);

    edit.update_root(|root| {
        root.set("OutputIntents", vec![Object::from(intent)]);
    });

    Ok(edit.commit())
}

struct IccProfileRecolorer {
    target_space: ColorSpace,
    channels: usize,
    device_name: &'static str,
}

impl IccProfileRecolorer {
    fn converter(
        &self,
        from: &ColorSpace,
        params: ColorParams,
        context: &FilterContext<'_>,
    ) -> Result<Converter, ContentError> {
        let resolved = context.default_color_spaces().resolve(from);
        Converter::new(&resolved, &self.target_space, params)
            .map_err(|_| ContentError::Unsupported("nested or unsupported color space"))
    }

    fn device_op(&self, target: PaintTarget, values: &[f32]) -> Operation {
        let v = |i: usize| values.get(i).copied().unwrap_or(0.0);
        match self.channels {
            1 => Operation::Gray(target, v(0)),
            3 => Operation::Rgb(target, [v(0), v(1), v(2)]),
            _ => Operation::Cmyk(target, [v(0), v(1), v(2), v(3)]),
        }
    }

    fn convert_image(
        &self,
        stream: &Stream,
        image: &Image,
        space: &ColorSpace,
        context: &mut FilterContext<'_>,
    ) -> Result<Stream, ContentError> {
        let loader = context.loader();
        let params = context.state().color_params(PaintTarget::Fill);
        let converter = self.converter(space, params, context)?;
        let req = ImageRequest {
            reduce: 0,
            limit: loader.limits().max_bitmap,
        };
        let raster = image.decode(req, context.cancel_token())?;
        let (data, alpha) = self.convert_raster(&converter, &raster, loader.limits().max_bitmap)?;
        let bits = match raster.samples {
            RasterSamples::Eight(_) => 8,
            RasterSamples::Sixteen(_) => 16,
        };

        let mut dict = stream.dict.clone();
        for key in ["Decode", "SMaskInData", "Alternates"] {
            dict.remove(key);
        }
        dict.set("Width", raster.width);
        dict.set("Height", raster.height);
        dict.set("BitsPerComponent", bits);
        dict.set("ColorSpace", Object::name(self.device_name));
        if let Some(alpha_bytes) = alpha {
            dict.remove("Mask");
            dict.set("Type", Object::name("XObject"));
            dict.set("Subtype", Object::name("Image"));
            let mut mask = Dict::new();
            mask.set("Type", Object::name("XObject"));
            mask.set("Subtype", Object::name("Image"));
            mask.set("Width", raster.width);
            mask.set("Height", raster.height);
            mask.set("BitsPerComponent", bits);
            mask.set("ColorSpace", Object::name("DeviceGray"));
            let mask_ref = context.add_object(flate_stream(mask, &alpha_bytes));
            dict.set("SMask", mask_ref);
        }
        Ok(flate_stream(dict, &data))
    }

    fn convert_raster(
        &self,
        converter: &Converter,
        raster: &Raster,
        limit: usize,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), ContentError> {
        let count = (raster.width as usize)
            .checked_mul(raster.height as usize)
            .and_then(|px| px.checked_mul(self.channels))
            .filter(|c| *c <= limit / 2)
            .ok_or(ContentError::LimitExceeded("image exceeds bitmap limit"))?;
        let extra = ExtraChannels {
            source: usize::from(raster.has_alpha),
            destination: 0,
        };
        let stride = usize::from(raster.components) + extra.source;
        Ok(match &raster.samples {
            RasterSamples::Eight(samples) => {
                let mut out = vec![0u8; count];
                converter.convert_pixels_8(samples, &mut out, extra);
                let alpha = raster.has_alpha.then(|| {
                    samples
                        .chunks_exact(stride)
                        .map(|p| p[stride - 1])
                        .collect()
                });
                (out, alpha)
            }
            RasterSamples::Sixteen(samples) => {
                let mut out = vec![0u16; count];
                converter.convert_pixels_16(samples, &mut out, extra);
                let alpha = raster.has_alpha.then(|| {
                    samples
                        .chunks_exact(stride)
                        .flat_map(|p| p[stride - 1].to_be_bytes())
                        .collect()
                });
                let bytes = out.into_iter().flat_map(u16::to_be_bytes).collect();
                (bytes, alpha)
            }
        })
    }
}

fn flate_stream(mut dict: Dict, data: &[u8]) -> Stream {
    let encoded = encode_flate(data, FLATE_LEVEL);
    dict.set("Filter", Object::name("FlateDecode"));
    dict.remove("DecodeParms");
    dict.set("Length", encoded.len() as i64);
    Stream::new(dict, encoded)
}

impl ContentFilter for IccProfileRecolorer {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        if context.is_uncolored() {
            return Ok(Step::Keep);
        }
        if let Some(target) = operation.color_target() {
            let state = context.state_after(operation);
            let color = state.color(target);
            if let PaintSpace::Color(space) = &color.space {
                let params = state.color_params(target);
                let converter = self.converter(space, params, context)?;
                let mut out = vec![0.0f32; self.channels];
                converter.convert(&color.components, &mut out);
                return Ok(Step::Replace(vec![self.device_op(target, &out)]));
            }
            return Ok(Step::Keep);
        }

        let file = context.loader().file();
        match operation {
            Operation::XObject(name) => {
                if let Some(listed) = context.resource(ResourceKind::XObject, name)
                    && let Object::Stream(stream) = file.resolve(&listed)
                    && read::name(file, &stream.dict, "Subtype").as_deref() == Some("Image")
                    && let Ok(image) = context.loader().image(&stream, &context.resources())
                    && let ImageKind::Color(space) = image.kind().clone()
                {
                    let converted = self.convert_image(&stream, &image, &space, context)?;
                    let obj_ref = context.add_object(converted);
                    let res_name = context.add_resource(ResourceKind::XObject, obj_ref);
                    return Ok(Step::Replace(vec![Operation::XObject(res_name)]));
                }
            }
            Operation::InlineImage(stream) => {
                if let Ok(image) = context.loader().image(stream, &context.resources())
                    && let ImageKind::Color(space) = image.kind().clone()
                {
                    let converted = self.convert_image(stream, &image, &space, context)?;
                    if converted.dict.contains_key("SMask") {
                        let obj_ref = context.add_object(converted);
                        let res_name = context.add_resource(ResourceKind::XObject, obj_ref);
                        return Ok(Step::Replace(vec![Operation::XObject(res_name)]));
                    }
                    return Ok(Step::Replace(vec![Operation::InlineImage(Arc::new(
                        converted,
                    ))]));
                }
            }
            _ => {}
        }
        Ok(Step::Keep)
    }

    fn enters(&self, kind: StreamKind) -> bool {
        kind != StreamKind::SoftMask
    }

    fn needs_position(&self) -> bool {
        false
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}

    assert_shared::<PiiPattern>();
    assert_shared::<RedactionQuery>();
    assert_shared::<RedactionPreviewMatch>();
    assert_shared::<InkCoverage>();
    assert_shared::<OutputIntentSubtype>();
    assert_shared::<IccRecolorOptions>();
};

#[cfg(test)]
mod tests {
    use rupdf_color::{IccVersion, ProfileModel, ProfileSpec, write_profile};
    use rupdf_font::FontLibrary;
    use rupdf_font::cmap::NoCMaps;

    use super::*;
    use crate::protect::testing::{page_file, page_text};
    use crate::resource::LoaderOptions;

    fn test_loader(file: &File) -> Loader {
        Loader::new(
            file.clone(),
            LoaderOptions {
                fonts: Arc::new(FontLibrary::new()),
                cmaps: Arc::new(NoCMaps),
            },
        )
    }

    #[test]
    fn pii_detectors_validate_luhn_iban_ssn_email_phone_and_ipv4() {
        let sample = "Contact alice.dev@example.org or call +1 (555) 234-5678. \
                      SSN 123-45-6789, Card 4532-0151-1283-0366, bad card 4532-0151-1283-0367, \
                      IBAN DE89 3704 0044 0532 0130 00, bad IBAN DE00 3704 0044 0532 0130 00, \
                      Host 192.168.1.42 and invalid 999.1.1.1.";

        let emails = find_pii_spans(sample, PiiPattern::Email);
        assert_eq!(emails.len(), 1);
        assert_eq!(&sample[emails[0].0..emails[0].1], "alice.dev@example.org");

        let cards = find_pii_spans(sample, PiiPattern::CreditCard);
        assert_eq!(cards.len(), 1);
        assert_eq!(&sample[cards[0].0..cards[0].1], "4532-0151-1283-0366");

        let ssns = find_pii_spans(sample, PiiPattern::UsSsn);
        assert_eq!(ssns.len(), 1);
        assert_eq!(&sample[ssns[0].0..ssns[0].1], "123-45-6789");

        let phones = find_pii_spans(sample, PiiPattern::Phone);
        assert_eq!(phones.len(), 1);
        assert_eq!(&sample[phones[0].0..phones[0].1], "+1 (555) 234-5678");

        let ibans = find_pii_spans(sample, PiiPattern::Iban);
        assert_eq!(ibans.len(), 1);
        assert_eq!(
            &sample[ibans[0].0..ibans[0].1],
            "DE89 3704 0044 0532 0130 00"
        );

        let ips = find_pii_spans(sample, PiiPattern::Ipv4);
        assert_eq!(ips.len(), 1);
        assert_eq!(&sample[ips[0].0..ips[0].1], "192.168.1.42");
    }

    #[test]
    fn thompson_nfa_regex_matches_groups_classes_and_quantifiers() {
        let re = NfaRegex::compile(r"INV-\d{4}-[A-Z]{2,3}").expect("compiles");
        let text = "Invoices: INV-2026-US and INV-1999-GBR, skip INV-12-X.";
        let hits = re.find_all(text);
        assert_eq!(hits.len(), 2);
        assert_eq!(&text[hits[0].0..hits[0].1], "INV-2026-US");
        assert_eq!(&text[hits[1].0..hits[1].1], "INV-1999-GBR");
    }

    #[test]
    fn preview_and_redact_by_queries_removes_matched_pii_and_regex() {
        let file = page_file(
            "/Resources << /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 10 60 Td (Email: secret@example.com ID: INV-2026-AB) Tj ET",
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
        );
        let loader = test_loader(&file);
        let queries = vec![
            RedactionQuery::Pii(PiiPattern::Email),
            RedactionQuery::Regex(r"INV-\d{4}-[A-Z]{2}".to_owned()),
        ];

        let preview = preview_redaction_matches(&file, &loader, &queries, &CancelToken::default())
            .expect("previews matches");
        assert_eq!(preview.len(), 2);
        assert!(
            preview
                .iter()
                .any(|m| m.matched_text == "secret@example.com")
        );
        assert!(preview.iter().any(|m| m.matched_text == "INV-2026-AB"));

        let (redacted, hits, report) = redact_by_queries(
            &file,
            &loader,
            &queries,
            &RedactOptions::default(),
            &CancelToken::default(),
        )
        .expect("redacts by queries");
        assert_eq!(hits.len(), 2);
        assert!(report.removed_glyphs > 0);
        let remaining = page_text(&redacted, 0);
        assert!(!remaining.contains("secret@example.com"));
        assert!(!remaining.contains("INV-2026-AB"));
    }

    #[test]
    fn page_ink_coverage_measures_exact_cmyk_percentages_and_tac() {
        // Page is 200x100 pt. Fill left half (0..100, 0..100) with 100% Cyan + 50% Magenta.
        let file = page_file("", "1 0.5 0 0 k 0 0 100 100 re f", "");
        let loader = test_loader(&file);
        let ink = page_ink_coverage(&file, &loader, 0, 72.0, &CancelToken::default())
            .expect("computes ink coverage");

        assert_eq!(ink.page, 0);
        assert!((ink.cyan_pct - 50.0).abs() < 2.0, "cyan={}", ink.cyan_pct);
        assert!(
            (ink.magenta_pct - 25.0).abs() < 2.0,
            "magenta={}",
            ink.magenta_pct
        );
        assert!(ink.yellow_pct < 0.5);
        assert!(ink.black_pct < 0.5);
        assert!(
            (ink.total_ink_pct - 75.0).abs() < 3.0,
            "tac={}",
            ink.total_ink_pct
        );
        assert!(
            (ink.max_pixel_tac_pct - 150.0).abs() < 2.0,
            "max_tac={}",
            ink.max_pixel_tac_pct
        );
    }

    #[test]
    fn recolor_to_icc_profile_converts_colors_and_embeds_output_intent() {
        let cmyk_icc = write_profile(&ProfileSpec {
            version: IccVersion::V4,
            description: "Test Coated CMYK",
            model: ProfileModel::Cmyk,
        });
        let file = page_file("", "1 0 0 rg 10 10 50 50 re f", "");
        let loader = test_loader(&file);
        let recolored = recolor_to_icc_profile(
            &file,
            &loader,
            &cmyk_icc,
            &IccRecolorOptions {
                output_condition_identifier: "Test Coated CMYK".to_owned(),
                intent_subtype: OutputIntentSubtype::PdfX,
                ..IccRecolorOptions::default()
            },
            &CancelToken::default(),
        )
        .expect("recolors to ICC profile");

        let content = page_text(&recolored, 0);
        assert!(
            content.contains(" k\n") || content.contains(" k"),
            "got: {content}"
        );
        assert!(!content.contains(" rg"));

        let intents = recolored.get(&recolored.root(), "OutputIntents");
        let arr = intents.as_array().expect("OutputIntents array");
        assert_eq!(arr.len(), 1);
        let intent = recolored.resolve(&arr[0]);
        let dict = intent.as_dict().expect("OutputIntent dict");
        assert_eq!(
            dict.get("S")
                .and_then(Object::as_name)
                .map(crate::syntax::Name::as_bytes),
            Some(b"GTS_PDFX".as_slice())
        );
        assert!(dict.contains_key("DestOutputProfile"));
    }
}
