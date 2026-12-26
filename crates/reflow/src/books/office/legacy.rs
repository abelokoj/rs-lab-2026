//! Legacy document and message readers: `RTF`, `RFC 5322` email (`.eml`), and legacy `CFB`
//! Microsoft Office binaries (`.doc`, `.xls`, `.ppt`).
//!
//! Each reader decodes its source format purely in Rust into clean `HTML`/`XHTML` chapters and
//! builds a paginated [`Book`] implementing [`PagedDocument`].

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::{Archive, ArchiveError, CfbArchive};
use rupdf_core::text::{Encoding, decode};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, push_text};
use super::{MAX_CELLS, MAX_COLS, MAX_DEPTH, MAX_ROWS, MAX_SHEETS, MAX_SLIDES};
use crate::html::{Book, Chapter, HtmlSource};
use crate::{OpenOptions, ReflowError};

/// Shared stylesheet for `RTF` documents.
const RTF_STYLE: &str = "body { font-family: serif; font-size: 11pt; line-height: 1.45; }
p { margin: 0 0 0.55em 0; }
table { border-collapse: collapse; margin: 0.6em 0; width: 100%; }
td, th { border: 0.75pt solid #888; padding: 3pt 5pt; vertical-align: top; }
div.page-break { break-before: page; }";

/// Shared stylesheet for `RFC 5322` email (`.eml`) messages.
const EML_STYLE: &str = "body { font-family: sans-serif; font-size: 10.5pt; line-height: 1.45; }
table.eml-headers { border-collapse: collapse; width: 100%; margin: 0 0 12pt 0; background-color: #f6f8fa; }
table.eml-headers th { text-align: left; width: 72pt; padding: 3pt 6pt; color: #4a5568; border-bottom: 0.5pt solid #d0d7de; }
table.eml-headers td { padding: 3pt 6pt; border-bottom: 0.5pt solid #d0d7de; }
div.eml-body { margin: 8pt 0; }
div.eml-attachments { margin-top: 12pt; padding: 6pt 8pt; border-top: 1pt solid #cbd5e0; font-size: 9.5pt; color: #4a5568; }";

/// Shared stylesheet for legacy `.doc`, `.xls`, and `.ppt` documents.
const LEGACY_OFFICE_STYLE: &str =
    "body { font-family: sans-serif; font-size: 10.5pt; line-height: 1.45; }
h1, h2 { margin: 0 0 0.6em 0; color: #1a202c; }
p { margin: 0 0 0.5em 0; }
table { border-collapse: collapse; margin: 0.6em 0; width: 100%; font-size: 9.5pt; }
td, th { border: 0.5pt solid #999; padding: 3pt 5pt; text-align: left; vertical-align: top; }
section.slide { margin: 0 0 14pt 0; padding: 10pt; border: 0.75pt solid #cbd5e0; }
div.page-break { break-before: page; }";

// ===========================================================================
// 1. Rich Text Format (`RTF`)
// ===========================================================================

/// Opens a Rich Text Format (`RTF`) document.
///
/// Supports formatting control words (`\b`, `\i`, `\ul`, `\fsN`), Unicode escapes (`\uN`),
/// code-page hex escapes (`\'hh` with `\ansicpgN`), paragraphs/line breaks (`\par`, `\line`,
/// `\tab`, `\page`), tables (`\trowd`/`\cell`/`\row`), document metadata (`\info`), and skips
/// ignorable destinations (`{\*\...}`, `\fonttbl`, `\colortbl`, `\stylesheet`).
///
/// # Errors
///
/// Returns [`ReflowError::LimitExceeded`] if `data` exceeds `options.limits.max_decoded_stream`,
/// or [`ReflowError::Corrupt`] if `data` does not start with an `RTF` header (`{\rtf`).
pub fn open_rtf(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    if data.len() > options.limits.max_decoded_stream {
        return Err(ReflowError::LimitExceeded("RTF document"));
    }
    let trimmed = strip_bom_and_ws(&data);
    if !trimmed.starts_with(b"{\\rtf") {
        return Err(ReflowError::Corrupt("missing {\\rtf header"));
    }
    let parsed = parse_rtf(trimmed)?;
    let title = parsed.title.as_deref().unwrap_or("");
    let html = markup::document(title, None, "", &parsed.body_html);
    let mut source = HtmlSource::xhtml(html, "rtf/0.xhtml");
    source.css.push(RTF_STYLE.to_owned());

    let mut builder = Book::builder(DocumentFormat::Rtf).chapter(Chapter::new(source));
    if let Some(title) = parsed.title {
        builder = builder.metadata(MetadataKey::Title, title);
    }
    if let Some(author) = parsed.author {
        builder = builder.metadata(MetadataKey::Author, author);
    }
    Ok(Arc::new(builder.build(options)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RtfDest {
    Body,
    Skip,
    Info,
    Title,
    Author,
}

#[derive(Debug, Clone, Copy)]
struct RtfState {
    bold: bool,
    italic: bool,
    underline: bool,
    font_size_half_pt: u16,
    uc: usize,
    dest: RtfDest,
}

impl Default for RtfState {
    fn default() -> Self {
        Self {
            bold: false,
            italic: false,
            underline: false,
            font_size_half_pt: 22,
            uc: 1,
            dest: RtfDest::Body,
        }
    }
}

struct RtfParsed {
    body_html: String,
    title: Option<String>,
    author: Option<String>,
}

fn parse_rtf(bytes: &[u8]) -> Result<RtfParsed, ReflowError> {
    let mut stack: Vec<RtfState> = vec![RtfState::default()];
    let mut codepage = Encoding::Windows1252;
    let mut skip_chars = 0_usize;
    let mut pending_hex: Vec<u8> = Vec::new();
    let mut pending_high_surrogate: Option<u16> = None;

    let mut out = String::with_capacity(bytes.len().min(1 << 20));
    let mut current_para = String::new();
    let mut in_table = false;
    let mut current_row: Vec<String> = Vec::new();
    let mut title_buf = String::new();
    let mut author_buf = String::new();

    let flush_hex = |pending: &mut Vec<u8>,
                     cp: Encoding,
                     state: RtfState,
                     para: &mut String,
                     title: &mut String,
                     author: &mut String| {
        if pending.is_empty() {
            return;
        }
        let decoded = decode(pending, cp);
        pending.clear();
        emit_rtf_text(&decoded, state, para, title, author);
    };

    let flush_para = |para: &mut String, out: &mut String, in_table: &mut bool| {
        if *in_table {
            out.push_str("</table>");
            *in_table = false;
        }
        if !para.is_empty() {
            out.push_str("<p>");
            out.push_str(para);
            out.push_str("</p>");
            para.clear();
        }
    };

    let mut i = 0_usize;
    while i < bytes.len() {
        let state = *stack.last().unwrap_or(&RtfState::default());
        let b = bytes[i];
        match b {
            b'{' => {
                flush_hex(
                    &mut pending_hex,
                    codepage,
                    state,
                    &mut current_para,
                    &mut title_buf,
                    &mut author_buf,
                );
                if stack.len() >= MAX_DEPTH * 4 {
                    return Err(ReflowError::LimitExceeded("RTF group nesting depth"));
                }
                stack.push(state);
                i += 1;
            }
            b'}' => {
                flush_hex(
                    &mut pending_hex,
                    codepage,
                    state,
                    &mut current_para,
                    &mut title_buf,
                    &mut author_buf,
                );
                if stack.len() > 1 {
                    stack.pop();
                }
                i += 1;
            }
            b'\r' | b'\n' => {
                i += 1;
            }
            b'\\' => {
                i += 1;
                let Some(&next) = bytes.get(i) else {
                    break;
                };
                if next == b'\'' {
                    // Hex escape `\'hh`
                    if let (Some(&h1), Some(&h2)) = (bytes.get(i + 1), bytes.get(i + 2))
                        && let (Some(d1), Some(d2)) = (hex_val(h1), hex_val(h2))
                    {
                        i += 3;
                        if skip_chars > 0 {
                            skip_chars -= 1;
                        } else if state.dest != RtfDest::Skip {
                            pending_hex.push((d1 << 4) | d2);
                        }
                        continue;
                    }
                    i += 1;
                    continue;
                }

                flush_hex(
                    &mut pending_hex,
                    codepage,
                    state,
                    &mut current_para,
                    &mut title_buf,
                    &mut author_buf,
                );

                if next == b'*' {
                    pending_high_surrogate = None;
                    if let Some(top) = stack.last_mut() {
                        top.dest = RtfDest::Skip;
                    }
                    i += 1;
                    continue;
                }
                if !next.is_ascii_alphabetic() {
                    pending_high_surrogate = None;
                    i += 1;
                    if skip_chars > 0 {
                        skip_chars -= 1;
                        continue;
                    }
                    match next {
                        b'\\' | b'{' | b'}' => {
                            let s = [next];
                            emit_rtf_text(
                                &String::from_utf8_lossy(&s),
                                state,
                                &mut current_para,
                                &mut title_buf,
                                &mut author_buf,
                            );
                        }
                        b'~' => emit_rtf_text(
                            "\u{00A0}",
                            state,
                            &mut current_para,
                            &mut title_buf,
                            &mut author_buf,
                        ),
                        b'_' => emit_rtf_text(
                            "\u{2011}",
                            state,
                            &mut current_para,
                            &mut title_buf,
                            &mut author_buf,
                        ),
                        b'-' => emit_rtf_text(
                            "\u{00AD}",
                            state,
                            &mut current_para,
                            &mut title_buf,
                            &mut author_buf,
                        ),
                        b'\r' | b'\n' if state.dest == RtfDest::Body => {
                            flush_para(&mut current_para, &mut out, &mut in_table);
                        }
                        _ => {}
                    }
                    continue;
                }

                let word_start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let word = &bytes[word_start..i];
                let param_start = i;
                if bytes.get(i) == Some(&b'-') {
                    i += 1;
                }
                let digits_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let param: Option<i32> = if i > digits_start {
                    std::str::from_utf8(&bytes[param_start..i])
                        .ok()
                        .and_then(|s| s.parse().ok())
                } else {
                    None
                };
                // A single space delimiter after a control word is consumed by the parser.
                if bytes.get(i) == Some(&b' ') {
                    i += 1;
                }

                if word != b"u" {
                    pending_high_surrogate = None;
                }

                match word {
                    b"ansicpg" => {
                        if let Some(cp) = param {
                            codepage = rtf_codepage(cp);
                        }
                    }
                    b"fonttbl"
                    | b"colortbl"
                    | b"stylesheet"
                    | b"pict"
                    | b"header"
                    | b"footer"
                    | b"headerl"
                    | b"headerr"
                    | b"headerf"
                    | b"footerl"
                    | b"footerr"
                    | b"footerf"
                    | b"listtable"
                    | b"listoverridetable"
                    | b"revtbl"
                    | b"rsidtbl"
                    | b"generator"
                    | b"object"
                    | b"themedata"
                    | b"colorschememapping" => {
                        if let Some(top) = stack.last_mut() {
                            top.dest = RtfDest::Skip;
                        }
                    }
                    b"info" => {
                        if let Some(top) = stack.last_mut()
                            && top.dest != RtfDest::Skip
                        {
                            top.dest = RtfDest::Info;
                        }
                    }
                    b"title" if state.dest == RtfDest::Info => {
                        if let Some(top) = stack.last_mut() {
                            top.dest = RtfDest::Title;
                        }
                    }
                    b"author" if state.dest == RtfDest::Info => {
                        if let Some(top) = stack.last_mut() {
                            top.dest = RtfDest::Author;
                        }
                    }
                    b"uc" => {
                        if let Some(top) = stack.last_mut()
                            && let Some(n) = param
                        {
                            top.uc = n.clamp(0, 16) as usize;
                        }
                    }
                    b"u" if state.dest != RtfDest::Skip => {
                        if let Some(raw) = param {
                            let code = if raw < 0 {
                                (raw + 65_536) as u16
                            } else {
                                raw as u16
                            };
                            if (0xD800..=0xDBFF).contains(&code) {
                                pending_high_surrogate = Some(code);
                            } else if (0xDC00..=0xDFFF).contains(&code)
                                && let Some(hi) = pending_high_surrogate.take()
                            {
                                let scalar = 0x1_0000
                                    + ((u32::from(hi - 0xD800) << 10) | u32::from(code - 0xDC00));
                                if let Some(ch) = char::from_u32(scalar) {
                                    let mut buf = [0_u8; 4];
                                    emit_rtf_text(
                                        ch.encode_utf8(&mut buf),
                                        state,
                                        &mut current_para,
                                        &mut title_buf,
                                        &mut author_buf,
                                    );
                                }
                            } else if let Some(ch) = char::from_u32(u32::from(code)) {
                                let mut buf = [0_u8; 4];
                                emit_rtf_text(
                                    ch.encode_utf8(&mut buf),
                                    state,
                                    &mut current_para,
                                    &mut title_buf,
                                    &mut author_buf,
                                );
                            }
                            skip_chars = state.uc;
                        }
                    }
                    b"b" => {
                        if let Some(top) = stack.last_mut() {
                            top.bold = param != Some(0);
                        }
                    }
                    b"i" => {
                        if let Some(top) = stack.last_mut() {
                            top.italic = param != Some(0);
                        }
                    }
                    b"ul" => {
                        if let Some(top) = stack.last_mut() {
                            top.underline = param != Some(0);
                        }
                    }
                    b"ulnone" => {
                        if let Some(top) = stack.last_mut() {
                            top.underline = false;
                        }
                    }
                    b"plain" => {
                        if let Some(top) = stack.last_mut() {
                            top.bold = false;
                            top.italic = false;
                            top.underline = false;
                            top.font_size_half_pt = 22;
                        }
                    }
                    b"fs" => {
                        if let Some(top) = stack.last_mut()
                            && let Some(sz) = param
                            && sz > 0
                        {
                            top.font_size_half_pt = sz.min(400) as u16;
                        }
                    }
                    b"par" if state.dest == RtfDest::Body => {
                        flush_para(&mut current_para, &mut out, &mut in_table);
                    }
                    b"line" if state.dest == RtfDest::Body => {
                        current_para.push_str("<br/>");
                    }
                    b"tab" if state.dest == RtfDest::Body => {
                        current_para.push_str("    ");
                    }
                    b"page" if state.dest == RtfDest::Body => {
                        flush_para(&mut current_para, &mut out, &mut in_table);
                        out.push_str("<div class=\"page-break\"></div>");
                    }
                    b"trowd" if state.dest == RtfDest::Body => {
                        if !current_para.is_empty() && current_row.is_empty() {
                            flush_para(&mut current_para, &mut out, &mut in_table);
                        }
                    }
                    b"cell" if state.dest == RtfDest::Body => {
                        current_row.push(std::mem::take(&mut current_para));
                    }
                    b"row" if state.dest == RtfDest::Body => {
                        if !current_para.is_empty() {
                            current_row.push(std::mem::take(&mut current_para));
                        }
                        if !current_row.is_empty() {
                            if !in_table {
                                out.push_str("<table>");
                                in_table = true;
                            }
                            out.push_str("<tr>");
                            for cell in current_row.drain(..) {
                                let _ = write!(out, "<td>{cell}</td>");
                            }
                            out.push_str("</tr>");
                        }
                    }
                    _ => {}
                }
            }
            _ => {
                flush_hex(
                    &mut pending_hex,
                    codepage,
                    state,
                    &mut current_para,
                    &mut title_buf,
                    &mut author_buf,
                );
                if skip_chars > 0 {
                    skip_chars -= 1;
                    i += 1;
                    continue;
                }
                pending_high_surrogate = None;
                let run_start = i;
                while i < bytes.len()
                    && !matches!(bytes[i], b'{' | b'}' | b'\\' | b'\r' | b'\n')
                    && (0x20..0x80).contains(&bytes[i])
                {
                    i += 1;
                }
                if i > run_start {
                    if state.dest != RtfDest::Skip
                        && let Ok(text) = std::str::from_utf8(&bytes[run_start..i])
                    {
                        emit_rtf_text(
                            text,
                            state,
                            &mut current_para,
                            &mut title_buf,
                            &mut author_buf,
                        );
                    }
                } else {
                    if state.dest != RtfDest::Skip && b >= 0x20 {
                        let ch = char::from(b);
                        let mut buf = [0_u8; 4];
                        emit_rtf_text(
                            ch.encode_utf8(&mut buf),
                            state,
                            &mut current_para,
                            &mut title_buf,
                            &mut author_buf,
                        );
                    }
                    i += 1;
                }
            }
        }
    }

    let final_state = *stack.last().unwrap_or(&RtfState::default());
    flush_hex(
        &mut pending_hex,
        codepage,
        final_state,
        &mut current_para,
        &mut title_buf,
        &mut author_buf,
    );
    if !current_row.is_empty() {
        if !in_table {
            out.push_str("<table>");
            in_table = true;
        }
        out.push_str("<tr>");
        for cell in current_row {
            let _ = write!(out, "<td>{cell}</td>");
        }
        out.push_str("</tr>");
    }
    flush_para(&mut current_para, &mut out, &mut in_table);
    if out.is_empty() {
        out.push_str("<p></p>");
    }

    let clean_opt = |s: String| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_owned())
    };
    Ok(RtfParsed {
        body_html: out,
        title: clean_opt(title_buf),
        author: clean_opt(author_buf),
    })
}

fn emit_rtf_text(
    text: &str,
    state: RtfState,
    para: &mut String,
    title: &mut String,
    author: &mut String,
) {
    match state.dest {
        RtfDest::Title => title.push_str(text),
        RtfDest::Author => author.push_str(text),
        RtfDest::Body => {
            let styled =
                state.bold || state.italic || state.underline || state.font_size_half_pt != 22;
            if styled {
                para.push_str("<span style=\"");
                if state.bold {
                    para.push_str("font-weight:bold;");
                }
                if state.italic {
                    para.push_str("font-style:italic;");
                }
                if state.underline {
                    para.push_str("text-decoration:underline;");
                }
                if state.font_size_half_pt != 22 {
                    let pt = f32::from(state.font_size_half_pt) * 0.5;
                    let _ = write!(para, "font-size:{pt:.1}pt;");
                }
                para.push_str("\">");
                push_text(para, text);
                para.push_str("</span>");
            } else {
                push_text(para, text);
            }
        }
        RtfDest::Skip | RtfDest::Info => {}
    }
}

const fn rtf_codepage(cp: i32) -> Encoding {
    match cp {
        874 => Encoding::Windows874,
        932 => Encoding::ShiftJis,
        936 => Encoding::Gb18030,
        949 => Encoding::EucKr,
        950 => Encoding::Big5,
        1250 => Encoding::Windows1250,
        1251 => Encoding::Windows1251,
        1253 => Encoding::Windows1253,
        1254 => Encoding::Windows1254,
        1255 => Encoding::Windows1255,
        1256 => Encoding::Windows1256,
        1257 => Encoding::Windows1257,
        1258 => Encoding::Windows1258,
        65001 => Encoding::Utf8,
        _ => Encoding::Windows1252,
    }
}

// ===========================================================================
// 2. RFC 5322 Email (`.eml`)
// ===========================================================================

/// Opens an `RFC 5322` / `MIME` email message (`.eml`).
///
/// Parses unfolded headers (`From`, `To`, `Cc`, `Subject`, `Date`, `Content-Type`,
/// `Content-Transfer-Encoding`), decodes `RFC 2047` `=?charset?B/Q?...?=` header words, handles
/// `multipart/alternative` and `multipart/mixed`, decodes `Base64` and `Quoted-Printable` bodies,
/// and renders a structured header table, body, and attachment summary into a paginated [`Book`].
///
/// # Errors
///
/// Returns [`ReflowError::LimitExceeded`] if `data` exceeds `options.limits.max_decoded_stream`,
/// or [`ReflowError::Corrupt`] if `data` contains no readable headers or body.
pub fn open_eml(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    if data.len() > options.limits.max_decoded_stream {
        return Err(ReflowError::LimitExceeded("EML email message"));
    }
    if data.is_empty() {
        return Err(ReflowError::Corrupt("empty email message"));
    }

    let (raw_headers, raw_body) = split_header_body(&data);
    let headers = parse_rfc5322_headers(raw_headers);
    let get_hdr = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| decode_rfc2047(v))
    };

    let subject = get_hdr("subject").unwrap_or_default();
    let from = get_hdr("from").unwrap_or_default();
    let to = get_hdr("to").unwrap_or_default();
    let cc = get_hdr("cc").unwrap_or_default();
    let date = get_hdr("date").unwrap_or_default();

    let mut extracted = ExtractedEmail::default();
    extract_mime_part(&headers, raw_body, 0, &mut extracted);

    let mut body_out = String::with_capacity(raw_body.len().min(1 << 20) + 512);
    body_out.push_str("<table class=\"eml-headers\">");
    for (label, val) in [
        ("Subject", subject.as_str()),
        ("From", from.as_str()),
        ("To", to.as_str()),
        ("Cc", cc.as_str()),
        ("Date", date.as_str()),
    ] {
        if !val.is_empty() {
            let _ = write!(body_out, "<tr><th>{label}</th><td>");
            push_text(&mut body_out, val);
            body_out.push_str("</td></tr>");
        }
    }
    body_out.push_str("</table><div class=\"eml-body\">");
    if let Some(html_body) = extracted.html_body {
        body_out.push_str(&strip_html_envelope(&html_body));
    } else if let Some(plain_body) = extracted.plain_body {
        for para in plain_body.split("\n\n") {
            let trimmed = para.trim();
            if trimmed.is_empty() {
                continue;
            }
            body_out.push_str("<p>");
            for (idx, line) in trimmed.split('\n').enumerate() {
                if idx > 0 {
                    body_out.push_str("<br/>");
                }
                push_text(&mut body_out, line);
            }
            body_out.push_str("</p>");
        }
    } else {
        body_out.push_str("<p></p>");
    }
    body_out.push_str("</div>");

    if !extracted.attachments.is_empty() {
        body_out.push_str("<div class=\"eml-attachments\"><strong>Attachments:</strong><ul>");
        for att in &extracted.attachments {
            body_out.push_str("<li>");
            push_text(&mut body_out, &att.filename);
            let _ = write!(body_out, " ({}, {} bytes)</li>", att.media_type, att.size);
        }
        body_out.push_str("</ul></div>");
    }

    let html = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"/><title>{}</title></head><body>{body_out}</body></html>",
        rupdf_core::xml::escape_text(&subject)
    );
    let mut source = HtmlSource::new(html, "email/0.html");
    source.css.push(EML_STYLE.to_owned());

    let mut builder = Book::builder(DocumentFormat::Eml).chapter(Chapter::new(source));
    if !subject.is_empty() {
        builder = builder.metadata(MetadataKey::Title, subject);
    }
    if !from.is_empty() {
        builder = builder.metadata(MetadataKey::Author, from);
    }
    if !date.is_empty() {
        builder = builder.metadata(MetadataKey::CreationDate, date);
    }
    Ok(Arc::new(builder.build(options)))
}

#[derive(Default)]
struct ExtractedEmail {
    html_body: Option<String>,
    plain_body: Option<String>,
    attachments: Vec<EmailAttachment>,
}

struct EmailAttachment {
    filename: String,
    media_type: String,
    size: usize,
}

fn split_header_body(data: &[u8]) -> (&[u8], &[u8]) {
    let mut i = 0;
    while i < data.len() {
        if data.get(i..i + 4) == Some(b"\r\n\r\n") {
            return (&data[..i], &data[i + 4..]);
        }
        if data.get(i..i + 2) == Some(b"\n\n") {
            return (&data[..i], &data[i + 2..]);
        }
        i += 1;
    }
    (data, &[])
}

fn parse_rfc5322_headers(raw: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, val)) = headers.last_mut() {
                val.push(' ');
                val.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), val.trim().to_owned()));
        }
    }
    headers
}

fn parse_header_params(value: &str) -> (String, BTreeMap<String, String>) {
    let mut parts = value.split(';');
    let main = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let mut params = BTreeMap::new();
    for part in parts {
        if let Some((k, v)) = part.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
            params.insert(key, val);
        }
    }
    (main, params)
}

fn extract_mime_part(
    headers: &[(String, String)],
    body: &[u8],
    depth: usize,
    out: &mut ExtractedEmail,
) {
    if depth >= MAX_DEPTH {
        return;
    }
    let header_val = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let (media_type, ct_params) = header_val("content-type")
        .map(parse_header_params)
        .unwrap_or_else(|| ("text/plain".to_owned(), BTreeMap::new()));
    let encoding = header_val("content-transfer-encoding")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let disposition = header_val("content-disposition").map(parse_header_params);

    if media_type.starts_with("multipart/")
        && let Some(boundary) = ct_params.get("boundary")
    {
        for part_bytes in split_multipart(body, boundary) {
            let (sub_hdrs_raw, sub_body) = split_header_body(part_bytes);
            let sub_hdrs = parse_rfc5322_headers(sub_hdrs_raw);
            extract_mime_part(&sub_hdrs, sub_body, depth + 1, out);
        }
        return;
    }

    let decoded_bytes = match encoding.as_str() {
        "base64" => decode_base64(body),
        "quoted-printable" => decode_quoted_printable(body),
        _ => body.to_vec(),
    };

    let is_attachment = disposition
        .as_ref()
        .is_some_and(|(disp, _)| disp == "attachment");
    let filename = disposition
        .as_ref()
        .and_then(|(_, p)| p.get("filename"))
        .or_else(|| ct_params.get("name"))
        .map(|s| decode_rfc2047(s));

    if is_attachment || (!media_type.starts_with("text/") && filename.is_some()) {
        out.attachments.push(EmailAttachment {
            filename: filename.unwrap_or_else(|| "attachment".to_owned()),
            media_type,
            size: decoded_bytes.len(),
        });
        return;
    }

    let charset = ct_params
        .get("charset")
        .and_then(|c| Encoding::from_label(c))
        .unwrap_or(Encoding::Utf8);
    let text = decode(&decoded_bytes, charset).replace("\r\n", "\n");

    match media_type.as_str() {
        "text/html" => {
            if let Some(existing) = &mut out.html_body {
                existing.push_str(&text);
            } else {
                out.html_body = Some(text);
            }
        }
        "text/plain" => {
            if let Some(existing) = &mut out.plain_body {
                existing.push_str("\n\n");
                existing.push_str(&text);
            } else {
                out.plain_body = Some(text);
            }
        }
        _ => {
            out.attachments.push(EmailAttachment {
                filename: filename.unwrap_or_else(|| "part.bin".to_owned()),
                media_type,
                size: decoded_bytes.len(),
            });
        }
    }
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    if boundary.is_empty() {
        return Vec::new();
    }
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();
    let mut parts = Vec::new();
    let mut positions = Vec::new();
    let mut pos = 0;
    while pos + marker_bytes.len() <= body.len() {
        if &body[pos..pos + marker_bytes.len()] == marker_bytes {
            positions.push(pos);
            pos += marker_bytes.len();
        } else {
            pos += 1;
        }
    }
    for window in positions.windows(2) {
        let mut start = window[0] + marker_bytes.len();
        if body.get(start..start + 2) == Some(b"--") {
            break;
        }
        if body.get(start..start + 2) == Some(b"\r\n") {
            start += 2;
        } else if body.get(start) == Some(&b'\n') {
            start += 1;
        }
        let mut end = window[1];
        if end >= 2 && &body[end - 2..end] == b"\r\n" {
            end -= 2;
        } else if end >= 1 && body[end - 1] == b'\n' {
            end -= 1;
        }
        if start <= end {
            parts.push(&body[start..end]);
        }
    }
    parts
}

/// Decodes `RFC 2047` `=?charset?B/Q?...?=` encoded words in email header values.
fn decode_rfc2047(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut prev_was_encoded = false;

    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        if !(prev_was_encoded && before.trim().is_empty()) {
            out.push_str(before);
        }
        let after_prefix = &rest[start + 2..];
        let Some(q1) = after_prefix.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let charset = &after_prefix[..q1];
        let after_cs = &after_prefix[q1 + 1..];
        let Some(q2) = after_cs.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let enc = &after_cs[..q2];
        let after_enc = &after_cs[q2 + 1..];
        let Some(end) = after_enc.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let payload = &after_enc[..end];
        let bytes = if enc.eq_ignore_ascii_case("B") {
            decode_base64(payload.as_bytes())
        } else if enc.eq_ignore_ascii_case("Q") {
            decode_rfc2047_q(payload.as_bytes())
        } else {
            payload.as_bytes().to_vec()
        };
        let encoding = Encoding::from_label(charset).unwrap_or(Encoding::Utf8);
        out.push_str(&decode(&bytes, encoding));
        rest = &after_enc[end + 2..];
        prev_was_encoded = true;
    }
    out.push_str(rest);
    out
}

fn decode_rfc2047_q(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < data.len() => {
                if let (Some(h), Some(l)) = (hex_val(data[i + 1]), hex_val(data[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

fn decode_quoted_printable(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'=' {
            if data.get(i + 1..i + 3) == Some(b"\r\n") {
                i += 3;
                continue;
            }
            if data.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if let (Some(&h), Some(&l)) = (data.get(i + 1), data.get(i + 2))
                && let (Some(hv), Some(lv)) = (hex_val(h), hex_val(l))
            {
                out.push((hv << 4) | lv);
                i += 3;
                continue;
            }
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

fn decode_base64(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut acc = 0_u32;
    let mut bits = 0_u8;
    for &byte in data {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn strip_html_envelope(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(body_open) = lower.find("<body")
        && let Some(tag_end_rel) = lower[body_open..].find('>')
    {
        let start = body_open + tag_end_rel + 1;
        let end = lower[start..]
            .rfind("</body>")
            .map_or(html.len(), |rel| start + rel);
        return html[start..end].to_owned();
    }
    html.to_owned()
}

// ===========================================================================
// 3. Legacy Binary Microsoft Word (`.doc` / `CFB`)
// ===========================================================================

/// Opens a legacy binary Microsoft Word document (`.doc`, `CFB` / `[MS-DOC]`).
///
/// Reads the `WordDocument` File Information Block (`FIB`), resolves the `PlcPcd` piece table in
/// `0Table` or `1Table` (supporting both compressed `CP1252` and `UTF-16LE` pieces), strips field
/// control markers, and converts paragraphs and Word table cells into `XHTML` for [`Book`].
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for encrypted Word documents, [`ReflowError::Archive`] for
/// unreadable `CFB` containers, or [`ReflowError::Corrupt`] for missing or invalid `FIB` headers.
pub fn open_legacy_doc(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let archive = CfbArchive::new(data)?;
    let limit = options.limits.max_decoded_stream;
    let word_doc = archive.read("WordDocument", limit).map_err(map_cfb_err)?;
    if word_doc.len() < 0x44 {
        return Err(ReflowError::Corrupt("WordDocument stream shorter than FIB"));
    }
    let w_ident = u16_le(&word_doc, 0).unwrap_or(0);
    if w_ident != 0xA5EC && w_ident != 0xA5DC {
        return Err(ReflowError::Corrupt("invalid Word FIB wIdent signature"));
    }
    let flags = u16_le(&word_doc, 0x000A).unwrap_or(0);
    if (flags & 0x0100) != 0 {
        return Err(ReflowError::Encrypted);
    }
    let table_name = if (flags & 0x0200) != 0 {
        "1Table"
    } else {
        "0Table"
    };

    let text = extract_word_text(&word_doc, &archive, table_name, limit)?;
    let body_html = word_text_to_html(&text);
    let html = markup::document("", None, "", &body_html);
    let mut source = HtmlSource::xhtml(html, "doc/0.xhtml");
    source.css.push(LEGACY_OFFICE_STYLE.to_owned());

    let book = Book::builder(DocumentFormat::Doc)
        .chapter(Chapter::new(source))
        .build(options);
    Ok(Arc::new(book))
}

fn extract_word_text(
    word_doc: &[u8],
    archive: &CfbArchive,
    table_name: &str,
    limit: usize,
) -> Result<String, ReflowError> {
    // Parse variable-length FIB sections (`FibBase` = 32 bytes).
    let mut pos = 32_usize;
    let csw = usize::from(u16_le(word_doc, pos).unwrap_or(0));
    pos = pos.saturating_add(2).saturating_add(csw.saturating_mul(2));
    let cslw = usize::from(u16_le(word_doc, pos).unwrap_or(0));
    let rg_lw_start = pos.saturating_add(2);
    let ccp_text = if cslw > 3 {
        u32_le(word_doc, rg_lw_start + 12).unwrap_or(0) as usize
    } else {
        0
    };
    pos = rg_lw_start.saturating_add(cslw.saturating_mul(4));
    let cb_rg_fclcb = usize::from(u16_le(word_doc, pos).unwrap_or(0));
    let rg_fclcb_start = pos.saturating_add(2);

    // `fcClx` / `lcbClx` is entry index 33 in `FibRgFcLcb97`.
    if cb_rg_fclcb > 33
        && let (Some(fc_clx), Some(lcb_clx)) = (
            u32_le(word_doc, rg_fclcb_start + 33 * 8),
            u32_le(word_doc, rg_fclcb_start + 33 * 8 + 4),
        )
        && lcb_clx > 0
        && let Ok(table) = archive.read(table_name, limit)
    {
        let start = fc_clx as usize;
        let end = start.saturating_add(lcb_clx as usize);
        if let Some(clx) = table.get(start..end) {
            let mut extracted = parse_word_clx(word_doc, clx, limit)?;
            if ccp_text > 0 && extracted.chars().count() > ccp_text {
                extracted = extracted.chars().take(ccp_text).collect();
            }
            return Ok(extracted);
        }
    }

    // Fallback for minimal pre-97 `.doc` streams without `Clx`: read text at `fcMin..fcMac`.
    let fc_min = u32_le(word_doc, 0x0018).unwrap_or(0) as usize;
    let fc_mac = u32_le(word_doc, 0x001C).unwrap_or(0) as usize;
    if fc_mac > fc_min && fc_mac <= word_doc.len() {
        return Ok(decode(&word_doc[fc_min..fc_mac], Encoding::Windows1252));
    }
    Err(ReflowError::Corrupt(
        "WordDocument missing piece table and text range",
    ))
}

fn parse_word_clx(word_doc: &[u8], clx: &[u8], limit: usize) -> Result<String, ReflowError> {
    let mut at = 0_usize;
    while at < clx.len() {
        match clx[at] {
            0x01 => {
                // `Prc`: 1-byte tag + 2-byte `cbGrpprl` + payload.
                let Some(cb) = u16_le(clx, at + 1) else {
                    break;
                };
                at = at.saturating_add(3 + usize::from(cb));
            }
            0x02 => {
                // `Pcdt`: 1-byte tag + 4-byte `lcb` + `PlcPcd`.
                let lcb =
                    u32_le(clx, at + 1).ok_or(ReflowError::Corrupt("truncated Pcdt"))? as usize;
                let plc = clx
                    .get(at + 5..at + 5 + lcb)
                    .ok_or(ReflowError::Corrupt("PlcPcd out of bounds"))?;
                if plc.len() < 16 {
                    return Ok(String::new());
                }
                let n = (plc.len() - 4) / 12;
                let pcd_base = (n + 1) * 4;
                let mut out = String::new();
                for i in 0..n {
                    let cp0 = u32_le(plc, i * 4).unwrap_or(0);
                    let cp1 = u32_le(plc, (i + 1) * 4).unwrap_or(cp0);
                    let char_len = cp1.saturating_sub(cp0) as usize;
                    let fc_raw = u32_le(plc, pcd_base + i * 8 + 2).unwrap_or(0);
                    let compressed = (fc_raw & 0x4000_0000) != 0;
                    if out.len().saturating_add(char_len) > limit {
                        return Err(ReflowError::LimitExceeded("Word piece table text"));
                    }
                    if compressed {
                        let byte_off = ((fc_raw & !0x4000_0000) / 2) as usize;
                        if let Some(slice) =
                            word_doc.get(byte_off..byte_off.saturating_add(char_len))
                        {
                            out.push_str(&decode(slice, Encoding::Windows1252));
                        }
                    } else {
                        let byte_off = fc_raw as usize;
                        let byte_len = char_len.saturating_mul(2);
                        if let Some(slice) =
                            word_doc.get(byte_off..byte_off.saturating_add(byte_len))
                        {
                            out.push_str(&decode(slice, Encoding::Utf16Le));
                        }
                    }
                }
                return Ok(out);
            }
            _ => break,
        }
    }
    Err(ReflowError::Corrupt("Word Clx missing Pcdt piece table"))
}

fn word_text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    let mut para = String::new();
    let mut row_cells: Vec<String> = Vec::new();
    let mut in_table = false;
    let mut in_field_code = false;

    let flush_para = |para: &mut String, out: &mut String, in_table: &mut bool| {
        if *in_table {
            out.push_str("</table>");
            *in_table = false;
        }
        if !para.is_empty() {
            out.push_str("<p>");
            out.push_str(para);
            out.push_str("</p>");
            para.clear();
        }
    };

    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{0013}' => in_field_code = true,
            '\u{0014}' | '\u{0015}' => in_field_code = false,
            _ if in_field_code => {}
            '\u{0007}' => {
                // Cell/row terminator: consecutive `\x07` ends the table row.
                if para.is_empty() && !row_cells.is_empty() {
                    if !in_table {
                        out.push_str("<table>");
                        in_table = true;
                    }
                    out.push_str("<tr>");
                    for cell in row_cells.drain(..) {
                        let _ = write!(out, "<td>{cell}</td>");
                    }
                    out.push_str("</tr>");
                } else {
                    row_cells.push(std::mem::take(&mut para));
                }
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                flush_para(&mut para, &mut out, &mut in_table);
            }
            '\u{000B}' => para.push_str("<br/>"),
            '\u{000C}' => {
                flush_para(&mut para, &mut out, &mut in_table);
                out.push_str("<div class=\"page-break\"></div>");
            }
            c if c.is_control() && c != '\t' => {}
            c => {
                let mut buf = [0_u8; 4];
                push_text(&mut para, c.encode_utf8(&mut buf));
            }
        }
    }
    if !row_cells.is_empty() {
        if !in_table {
            out.push_str("<table>");
            in_table = true;
        }
        out.push_str("<tr>");
        for cell in row_cells {
            let _ = write!(out, "<td>{cell}</td>");
        }
        out.push_str("</tr>");
    }
    flush_para(&mut para, &mut out, &mut in_table);
    if out.is_empty() {
        out.push_str("<p></p>");
    }
    out
}

// ===========================================================================
// 4. Legacy Binary Microsoft Excel (`.xls` / `CFB` / `BIFF8`)
// ===========================================================================

/// Opens a legacy binary Microsoft Excel workbook (`.xls`, `CFB` / `BIFF8`).
///
/// Parses `BOF`, `BOUNDSHEET`, `SST` + `CONTINUE`, `LABELSST`, `LABEL`, `NUMBER`, `RK`, `MULRK`,
/// `BOOLERR`, `FORMULA`, and `EOF` records and renders each worksheet as an `XHTML` table chapter
/// inside a paginated [`Book`].
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if a `FILEPASS` record is present, [`ReflowError::Archive`]
/// if the `CFB` archive is damaged, or [`ReflowError::Corrupt`] if no workbook stream exists.
pub fn open_legacy_xls(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let archive = CfbArchive::new(data)?;
    let limit = options.limits.max_decoded_stream;
    let stream = archive
        .read("Workbook", limit)
        .or_else(|_| archive.read("Book", limit))
        .map_err(map_cfb_err)?;

    let sheets = parse_biff_workbook(&stream, options.office.include_hidden)?;
    if sheets.is_empty() {
        return Err(ReflowError::Corrupt("XLS workbook contains no worksheets"));
    }

    let mut chapters = Vec::with_capacity(sheets.len());
    for (idx, sheet) in sheets.iter().enumerate() {
        let mut body = String::new();
        body.push_str("<h2>");
        push_text(&mut body, &sheet.name);
        body.push_str("</h2>");
        if sheet.cells.is_empty() {
            body.push_str("<p></p>");
        } else {
            let max_r = sheet.cells.keys().map(|(r, _)| *r).max().unwrap_or(0);
            let max_c = sheet.cells.keys().map(|(_, c)| *c).max().unwrap_or(0);
            body.push_str("<table>");
            for r in 0..=max_r {
                body.push_str("<tr>");
                for c in 0..=max_c {
                    body.push_str("<td>");
                    if let Some(val) = sheet.cells.get(&(r, c)) {
                        push_text(&mut body, val);
                    }
                    body.push_str("</td>");
                }
                body.push_str("</tr>");
            }
            body.push_str("</table>");
        }
        let html = markup::document(&sheet.name, None, "", &body);
        let mut source = HtmlSource::xhtml(html, format!("xls/sheet_{idx}.xhtml"));
        source.css.push(LEGACY_OFFICE_STYLE.to_owned());
        chapters.push(Chapter::new(source));
    }

    let book = Book::builder(DocumentFormat::Xls)
        .chapters(chapters)
        .build(options);
    Ok(Arc::new(book))
}

struct XlsSheet {
    name: String,
    cells: BTreeMap<(usize, usize), String>,
}

struct BoundSheetInfo {
    name: String,
    offset: usize,
    hidden: bool,
    sheet_type: u8,
}

#[derive(Clone, Copy)]
struct BiffRecord<'a> {
    id: u16,
    payload: &'a [u8],
}

fn iter_biff_records(stream: &[u8], start: usize) -> Vec<BiffRecord<'_>> {
    let mut records = Vec::new();
    let mut at = start;
    while at + 4 <= stream.len() {
        let id = u16_le(stream, at).unwrap_or(0);
        let len = usize::from(u16_le(stream, at + 2).unwrap_or(0));
        let end = at + 4 + len;
        if end > stream.len() {
            break;
        }
        records.push(BiffRecord {
            id,
            payload: &stream[at + 4..end],
        });
        at = end;
    }
    records
}

fn parse_biff_workbook(stream: &[u8], include_hidden: bool) -> Result<Vec<XlsSheet>, ReflowError> {
    const REC_BOF: u16 = 0x0809;
    const REC_EOF: u16 = 0x000A;
    const REC_FILEPASS: u16 = 0x002F;
    const REC_BOUNDSHEET: u16 = 0x0085;
    const REC_SST: u16 = 0x00FC;
    const REC_CONTINUE: u16 = 0x003C;

    let records = iter_biff_records(stream, 0);
    let mut bound_sheets: Vec<BoundSheetInfo> = Vec::new();
    let mut sst: Vec<String> = Vec::new();

    let mut i = 0;
    let mut bof_depth = 0_usize;
    while i < records.len() {
        let rec = records[i];
        match rec.id {
            REC_FILEPASS => return Err(ReflowError::Encrypted),
            REC_BOF => bof_depth += 1,
            REC_EOF => {
                bof_depth = bof_depth.saturating_sub(1);
                if bof_depth == 0 {
                    break;
                }
            }
            REC_BOUNDSHEET if rec.payload.len() >= 8 && bound_sheets.len() < MAX_SHEETS => {
                let offset = u32_le(rec.payload, 0).unwrap_or(0) as usize;
                let visibility = rec.payload[4] & 0x03;
                let sheet_type = rec.payload[5];
                let cch = usize::from(rec.payload[6]);
                let flags = rec.payload[7];
                let name = decode_biff8_chars(&rec.payload[8..], cch, (flags & 1) != 0);
                bound_sheets.push(BoundSheetInfo {
                    name,
                    offset,
                    hidden: visibility != 0,
                    sheet_type,
                });
            }
            REC_SST => {
                let mut chunks = vec![rec.payload];
                while i + 1 < records.len() && records[i + 1].id == REC_CONTINUE {
                    i += 1;
                    chunks.push(records[i].payload);
                }
                sst = parse_biff8_sst(&chunks);
            }
            _ => {}
        }
        i += 1;
    }

    let mut out = Vec::new();
    if bound_sheets.is_empty() {
        let cells = parse_biff_worksheet(stream, 0, &sst);
        out.push(XlsSheet {
            name: "Sheet1".to_owned(),
            cells,
        });
        return Ok(out);
    }

    for info in bound_sheets {
        if info.sheet_type != 0 || (info.hidden && !include_hidden) {
            continue;
        }
        if info.offset >= stream.len() {
            continue;
        }
        let cells = parse_biff_worksheet(stream, info.offset, &sst);
        out.push(XlsSheet {
            name: if info.name.is_empty() {
                format!("Sheet{}", out.len() + 1)
            } else {
                info.name
            },
            cells,
        });
    }
    Ok(out)
}

fn parse_biff_worksheet(
    stream: &[u8],
    start: usize,
    sst: &[String],
) -> BTreeMap<(usize, usize), String> {
    const REC_BOF: u16 = 0x0809;
    const REC_EOF: u16 = 0x000A;
    const REC_FORMULA: u16 = 0x0006;
    const REC_STRING: u16 = 0x0207;
    const REC_MULRK: u16 = 0x00BD;
    const REC_LABELSST: u16 = 0x00FD;
    const REC_NUMBER: u16 = 0x0203;
    const REC_LABEL: u16 = 0x0204;
    const REC_BOOLERR: u16 = 0x0205;
    const REC_RK: u16 = 0x027E;

    let records = iter_biff_records(stream, start);
    let mut cells: BTreeMap<(usize, usize), String> = BTreeMap::new();
    let mut depth = 0_usize;
    let mut pending_formula_cell: Option<(usize, usize)> = None;

    for rec in records {
        if cells.len() >= MAX_CELLS {
            break;
        }
        match rec.id {
            REC_BOF => depth += 1,
            REC_EOF => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            REC_LABELSST if rec.payload.len() >= 10 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                let idx = u32_le(rec.payload, 6).unwrap_or(0) as usize;
                if row < MAX_ROWS
                    && col < MAX_COLS
                    && let Some(val) = sst.get(idx)
                {
                    cells.insert((row, col), val.clone());
                }
            }
            REC_LABEL if rec.payload.len() >= 9 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                let cch = usize::from(u16_le(rec.payload, 6).unwrap_or(0));
                let flags = rec.payload[8];
                if row < MAX_ROWS && col < MAX_COLS {
                    let val = decode_biff8_chars(&rec.payload[9..], cch, (flags & 1) != 0);
                    cells.insert((row, col), val);
                }
            }
            REC_NUMBER if rec.payload.len() >= 14 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                if row < MAX_ROWS
                    && col < MAX_COLS
                    && let Some(bytes) = rec.payload.get(6..14)
                {
                    let num = f64::from_le_bytes([
                        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
                        bytes[7],
                    ]);
                    cells.insert((row, col), format_xls_number(num));
                }
            }
            REC_RK if rec.payload.len() >= 10 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                let rk = u32_le(rec.payload, 6).unwrap_or(0);
                if row < MAX_ROWS && col < MAX_COLS {
                    cells.insert((row, col), format_xls_number(decode_rk(rk)));
                }
            }
            REC_MULRK if rec.payload.len() >= 12 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col_first = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                let count = (rec.payload.len() - 6) / 6;
                for k in 0..count {
                    let col = col_first + k;
                    if row < MAX_ROWS && col < MAX_COLS && cells.len() < MAX_CELLS {
                        let rk = u32_le(rec.payload, 4 + k * 6 + 2).unwrap_or(0);
                        cells.insert((row, col), format_xls_number(decode_rk(rk)));
                    }
                }
            }
            REC_BOOLERR if rec.payload.len() >= 8 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                let val = rec.payload[6];
                let is_err = rec.payload[7] != 0;
                if row < MAX_ROWS && col < MAX_COLS {
                    let text = if is_err {
                        xls_error_name(val).to_owned()
                    } else if val != 0 {
                        "TRUE".to_owned()
                    } else {
                        "FALSE".to_owned()
                    };
                    cells.insert((row, col), text);
                }
            }
            REC_FORMULA if rec.payload.len() >= 14 => {
                let row = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                let col = usize::from(u16_le(rec.payload, 2).unwrap_or(0));
                pending_formula_cell = None;
                if row < MAX_ROWS && col < MAX_COLS {
                    let res = &rec.payload[6..14];
                    if res[6] == 0xFF && res[7] == 0xFF {
                        match res[0] {
                            0 => pending_formula_cell = Some((row, col)),
                            1 => {
                                cells.insert(
                                    (row, col),
                                    if res[2] != 0 { "TRUE" } else { "FALSE" }.to_owned(),
                                );
                            }
                            2 => {
                                cells.insert((row, col), xls_error_name(res[2]).to_owned());
                            }
                            _ => {}
                        }
                    } else {
                        let num = f64::from_le_bytes([
                            res[0], res[1], res[2], res[3], res[4], res[5], res[6], res[7],
                        ]);
                        cells.insert((row, col), format_xls_number(num));
                    }
                }
            }
            REC_STRING if rec.payload.len() >= 3 => {
                if let Some(pos) = pending_formula_cell.take() {
                    let cch = usize::from(u16_le(rec.payload, 0).unwrap_or(0));
                    let flags = rec.payload[2];
                    let val = decode_biff8_chars(&rec.payload[3..], cch, (flags & 1) != 0);
                    cells.insert(pos, val);
                }
            }
            _ => {}
        }
    }
    cells
}

struct SstCursor<'a> {
    chunks: &'a [&'a [u8]],
    chunk_idx: usize,
    pos: usize,
}

impl<'a> SstCursor<'a> {
    const fn new(chunks: &'a [&'a [u8]]) -> Self {
        Self {
            chunks,
            chunk_idx: 0,
            pos: 0,
        }
    }

    fn current(&self) -> Option<&'a [u8]> {
        self.chunks.get(self.chunk_idx).copied()
    }

    fn advance_chunk_if_end(&mut self) -> bool {
        while let Some(c) = self.current() {
            if self.pos < c.len() {
                return true;
            }
            self.chunk_idx += 1;
            self.pos = 0;
        }
        false
    }

    fn read_u8(&mut self) -> Option<u8> {
        if !self.advance_chunk_if_end() {
            return None;
        }
        let b = self.chunks[self.chunk_idx][self.pos];
        self.pos += 1;
        Some(b)
    }

    fn read_u16(&mut self) -> Option<u16> {
        let lo = self.read_u8()?;
        let hi = self.read_u8()?;
        Some(u16::from_le_bytes([lo, hi]))
    }

    fn read_u32(&mut self) -> Option<u32> {
        let b0 = self.read_u8()?;
        let b1 = self.read_u8()?;
        let b2 = self.read_u8()?;
        let b3 = self.read_u8()?;
        Some(u32::from_le_bytes([b0, b1, b2, b3]))
    }

    fn skip(&mut self, mut count: usize) {
        while count > 0 && self.advance_chunk_if_end() {
            let avail = self.chunks[self.chunk_idx].len() - self.pos;
            let step = avail.min(count);
            self.pos += step;
            count -= step;
        }
    }

    fn read_biff8_string(&mut self) -> Option<String> {
        let cch = usize::from(self.read_u16()?);
        let flags = self.read_u8()?;
        let mut high_byte = (flags & 0x01) != 0;
        let has_ext = (flags & 0x04) != 0;
        let has_rich = (flags & 0x08) != 0;
        let rich_runs = if has_rich {
            usize::from(self.read_u16()?)
        } else {
            0
        };
        let ext_bytes = if has_ext {
            self.read_u32()? as usize
        } else {
            0
        };

        let mut remaining = cch;
        let mut out = String::with_capacity(cch);
        while remaining > 0 {
            if let Some(c) = self.current()
                && self.pos >= c.len()
            {
                self.chunk_idx += 1;
                self.pos = 0;
                // Crossing into a `CONTINUE` record inside string data carries a 1-byte
                // compression flag at byte 0 of the continuation chunk.
                let cont_flag = self.read_u8()?;
                high_byte = (cont_flag & 0x01) != 0;
            }
            let Some(chunk) = self.current() else {
                break;
            };
            let avail_bytes = chunk.len() - self.pos;
            let char_width = if high_byte { 2 } else { 1 };
            let take_chars = (avail_bytes / char_width).min(remaining);
            if take_chars == 0 {
                self.pos = chunk.len();
                continue;
            }
            let take_bytes = take_chars * char_width;
            out.push_str(&decode_biff8_chars(
                &chunk[self.pos..self.pos + take_bytes],
                take_chars,
                high_byte,
            ));
            self.pos += take_bytes;
            remaining -= take_chars;
        }

        self.skip(rich_runs.saturating_mul(4));
        self.skip(ext_bytes);
        Some(out)
    }
}

fn parse_biff8_sst(chunks: &[&[u8]]) -> Vec<String> {
    let mut cursor = SstCursor::new(chunks);
    let _total = cursor.read_u32();
    let Some(unique) = cursor.read_u32() else {
        return Vec::new();
    };
    let count = (unique as usize).min(MAX_CELLS);
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let Some(s) = cursor.read_biff8_string() else {
            break;
        };
        out.push(s);
    }
    out
}

fn decode_biff8_chars(bytes: &[u8], char_count: usize, utf16: bool) -> String {
    if utf16 {
        let byte_len = char_count.saturating_mul(2).min(bytes.len());
        decode(&bytes[..byte_len], Encoding::Utf16Le)
    } else {
        let byte_len = char_count.min(bytes.len());
        decode(&bytes[..byte_len], Encoding::Windows1252)
    }
}

fn decode_rk(rk: u32) -> f64 {
    let div100 = (rk & 0x01) != 0;
    let is_int = (rk & 0x02) != 0;
    let val = if is_int {
        f64::from((rk as i32) >> 2)
    } else {
        let bits = u64::from(rk & 0xFFFF_FFFC) << 32;
        f64::from_bits(bits)
    };
    if div100 { val / 100.0 } else { val }
}

fn format_xls_number(num: f64) -> String {
    if !num.is_finite() {
        return String::new();
    }
    if (num - num.round()).abs() < 1e-9 && num.abs() < 1e15 {
        format!("{}", num.round() as i64)
    } else {
        format!("{num}")
    }
}

const fn xls_error_name(code: u8) -> &'static str {
    match code {
        0x00 => "#NULL!",
        0x07 => "#DIV/0!",
        0x0F => "#VALUE!",
        0x17 => "#REF!",
        0x1D => "#NAME?",
        0x24 => "#NUM!",
        0x2A => "#N/A",
        _ => "#ERROR!",
    }
}

// ===========================================================================
// 5. Legacy Binary Microsoft PowerPoint (`.ppt` / `CFB`)
// ===========================================================================

/// Opens a legacy binary Microsoft `PowerPoint` presentation (`.ppt`, `CFB` / `[MS-PPT]`).
///
/// Walks the `PowerPoint Document` record tree (`recVer`, `recInstance`, `recType`), extracting
/// `TextCharsAtom` (`0x0FA0`, `UTF-16LE`) and `TextBytesAtom` (`0x0FA8`, `Windows-1252`) within
/// each `Slide` (`0x03EE`) container and rendering slide chapters into a paginated [`Book`].
///
/// # Errors
///
/// Returns [`ReflowError::Archive`] for unreadable `CFB` containers or [`ReflowError::Corrupt`]
/// if the `PowerPoint Document` stream is missing or empty.
pub fn open_legacy_ppt(
    data: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let archive = CfbArchive::new(data)?;
    let limit = options.limits.max_decoded_stream;
    let stream = archive
        .read("PowerPoint Document", limit)
        .map_err(map_cfb_err)?;
    if stream.len() < 8 {
        return Err(ReflowError::Corrupt("PowerPoint Document stream too short"));
    }

    let mut slides: Vec<Vec<String>> = Vec::new();
    let mut loose_texts: Vec<String> = Vec::new();
    walk_ppt_records(&stream, 0, None, &mut slides, &mut loose_texts);
    if slides.is_empty() && !loose_texts.is_empty() {
        slides.push(loose_texts);
    }
    if slides.is_empty() {
        return Err(ReflowError::Corrupt(
            "PowerPoint Document contains no readable slides",
        ));
    }

    let mut chapters = Vec::with_capacity(slides.len());
    for (idx, paragraphs) in slides.iter().enumerate() {
        let heading = format!("Slide {}", idx + 1);
        let mut body = format!("<section class=\"slide\"><h2>{heading}</h2>");
        for para in paragraphs {
            for line in para.split(['\r', '\n', '\u{000B}']) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                body.push_str("<p>");
                push_text(&mut body, trimmed);
                body.push_str("</p>");
            }
        }
        body.push_str("</section>");
        let html = markup::document(&heading, None, "", &body);
        let mut source = HtmlSource::xhtml(html, format!("ppt/slide_{idx}.xhtml"));
        source.css.push(LEGACY_OFFICE_STYLE.to_owned());
        chapters.push(Chapter::new(source));
    }

    let book = Book::builder(DocumentFormat::Ppt)
        .chapters(chapters)
        .build(options);
    Ok(Arc::new(book))
}

fn walk_ppt_records(
    slice: &[u8],
    depth: usize,
    active_slide: Option<usize>,
    slides: &mut Vec<Vec<String>>,
    loose: &mut Vec<String>,
) {
    const RT_SLIDE: u16 = 0x03EE;
    const RT_NOTES: u16 = 0x03F0;
    const RT_MAIN_MASTER: u16 = 0x03F8;
    const RT_TEXT_CHARS_ATOM: u16 = 0x0FA0;
    const RT_TEXT_BYTES_ATOM: u16 = 0x0FA8;

    if depth >= MAX_DEPTH {
        return;
    }
    let mut at = 0_usize;
    while at + 8 <= slice.len() {
        let ver_inst = u16_le(slice, at).unwrap_or(0);
        let rec_ver = ver_inst & 0x000F;
        let rec_type = u16_le(slice, at + 2).unwrap_or(0);
        let rec_len = u32_le(slice, at + 4).unwrap_or(0) as usize;
        if ver_inst == 0 && rec_type == 0 && rec_len == 0 {
            break;
        }
        let end = at.saturating_add(8).saturating_add(rec_len);
        if end > slice.len() {
            break;
        }
        let body = &slice[at + 8..end];

        if rec_ver == 0x0F {
            // Container record.
            match rec_type {
                RT_SLIDE => {
                    if slides.len() < MAX_SLIDES {
                        let idx = slides.len();
                        slides.push(Vec::new());
                        walk_ppt_records(body, depth + 1, Some(idx), slides, loose);
                    }
                }
                RT_MAIN_MASTER | RT_NOTES => {
                    // Skip master/notes boilerplate when collecting slide text.
                }
                _ => {
                    walk_ppt_records(body, depth + 1, active_slide, slides, loose);
                }
            }
        } else {
            let text = match rec_type {
                RT_TEXT_CHARS_ATOM => Some(decode(body, Encoding::Utf16Le)),
                RT_TEXT_BYTES_ATOM => Some(decode(body, Encoding::Windows1252)),
                _ => None,
            };
            if let Some(t) = text
                && !t.trim().is_empty()
            {
                if let Some(idx) = active_slide {
                    if let Some(slot) = slides.get_mut(idx) {
                        slot.push(t);
                    }
                } else {
                    loose.push(t);
                }
            }
        }
        at = end;
    }
}

// ===========================================================================
// Shared Low-Level Helpers
// ===========================================================================

fn map_cfb_err(err: ArchiveError) -> ReflowError {
    match err {
        ArchiveError::Encrypted { .. } => ReflowError::Encrypted,
        ArchiveError::TooLarge { .. } => ReflowError::LimitExceeded("CFB stream"),
        other => ReflowError::Archive(other),
    }
}

fn strip_bom_and_ws(data: &[u8]) -> &[u8] {
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    data.trim_ascii_start()
}

const fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn u16_le(data: &[u8], at: usize) -> Option<u16> {
    let b = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_le(data: &[u8], at: usize) -> Option<u32> {
    let b = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[cfg(test)]
mod tests {
    use rupdf_core::CancelToken;
    use rupdf_display::PageOptions;

    use super::*;

    /// Builds a minimal valid 512-byte-sector `CFB` archive holding named streams (`>= 4096` bytes
    /// each so they live directly in regular FAT sectors).
    fn build_synthetic_cfb(streams: &[(&str, &[u8])]) -> Vec<u8> {
        const FREE: u32 = u32::MAX;
        const END: u32 = 0xFFFF_FFFE;
        const FAT_SECT: u32 = 0xFFFF_FFFD;

        fn dir_entry(
            name: &str,
            kind: u8,
            links: [u32; 3],
            first_sector: u32,
            size: u64,
        ) -> Vec<u8> {
            let mut out: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let name_len = (out.len() + 2) as u16;
            out.resize(64, 0);
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&[kind, 1]);
            for link in links {
                out.extend_from_slice(&link.to_le_bytes());
            }
            out.resize(116, 0);
            out.extend_from_slice(&first_sector.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out
        }

        // Sector 0 = FAT, Sector 1 = Directory, Sector 2+ = stream data (padded to >= 4096 bytes).
        let mut fat = vec![FAT_SECT, END];
        let mut data_sectors: Vec<u8> = Vec::new();
        let mut dir_bytes = Vec::new();
        dir_bytes.extend(dir_entry(
            "Root Entry",
            5,
            [FREE, FREE, if streams.is_empty() { FREE } else { 1 }],
            END,
            0,
        ));

        for (idx, &(name, content)) in streams.iter().enumerate() {
            let padded_len = content.len().max(4096).next_multiple_of(512);
            let n_sects = padded_len / 512;
            let first_sect = fat.len() as u32;
            for k in 0..n_sects {
                let next = if k + 1 == n_sects {
                    END
                } else {
                    first_sect + (k as u32) + 1
                };
                fat.push(next);
            }
            data_sectors.extend_from_slice(content);
            data_sectors.resize(data_sectors.len() + (padded_len - content.len()), 0);

            let right = if idx + 1 < streams.len() {
                (idx + 2) as u32
            } else {
                FREE
            };
            // Store logical size >= 4096? We store actual size only when >= 4096, so pad to 4096
            // with trailing zeros if shorter (all tested formats stop at FIB/EOF/record end).
            let stored_size = content.len().max(4096) as u64;
            dir_bytes.extend(dir_entry(
                name,
                2,
                [FREE, right, FREE],
                first_sect,
                stored_size,
            ));
        }

        assert!(fat.len() <= 128, "test CFB fits in single FAT sector");
        fat.resize(128, FREE);
        dir_bytes.resize(512, 0);

        let mut header = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1".to_vec();
        header.resize(24, 0);
        for val in [0x003E_u16, 3, 0xFFFE, 9, 6] {
            header.extend_from_slice(&val.to_le_bytes());
        }
        header.resize(44, 0);
        for val in [1_u32, 1, 0, 4096, END, 0, END, 0, 0] {
            header.extend_from_slice(&val.to_le_bytes());
        }
        header.resize(512, 0xFF);

        let mut out = header;
        for entry in fat {
            out.extend_from_slice(&entry.to_le_bytes());
        }
        out.extend(dir_bytes);
        out.extend(data_sectors);
        out
    }

    #[test]
    fn parses_rtf_formatting_unicode_hex_and_tables() {
        let rtf = br#"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Times;}}{\info{\title Quarterly Note}{\author Ada}}{\*\generator Hidden}
{\b Hello} {\i World} caf\'e9 \u945? \par
\trowd\cellx1000\cellx2000 Cell A\cell Cell B\cell\row
}"#;
        let parsed = parse_rtf(rtf).expect("RTF parses");
        assert_eq!(parsed.title.as_deref(), Some("Quarterly Note"));
        assert_eq!(parsed.author.as_deref(), Some("Ada"));
        assert!(!parsed.body_html.contains("Hidden"));
        assert!(parsed.body_html.contains("Hello"));
        assert!(parsed.body_html.contains("caf\u{00E9}"));
        assert!(parsed.body_html.contains('\u{03B1}'));
        assert!(
            parsed
                .body_html
                .contains("<table><tr><td>Cell A</td><td>Cell B</td></tr></table>")
        );

        let doc = open_rtf(Arc::from(rtf.as_slice()), &OpenOptions::default()).expect("RTF opens");
        assert_eq!(doc.format(), DocumentFormat::Rtf);
        assert_eq!(
            doc.metadata(MetadataKey::Title).as_deref(),
            Some("Quarterly Note")
        );
        assert!(doc.page_count(&CancelToken::new()).expect("pages") >= 1);
    }

    #[test]
    fn parses_rfc5322_multipart_email_with_rfc2047_and_encodings() {
        let eml = concat!(
            "From: =?UTF-8?Q?Ada_Lovelace?= <ada@example.org>\r\n",
            "To: team@example.org\r\n",
            "Subject: =?UTF-8?B?UmVwb3J0OiBRNA==?=\r\n",
            "Date: Sat, 26 Dec 2026 12:00:00 +0000\r\n",
            "Content-Type: multipart/mixed; boundary=\"BOUND123\"\r\n",
            "\r\n",
            "--BOUND123\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "Hello=20Team,\r\nCaf=C3=A9 ready.\r\n",
            "--BOUND123\r\n",
            "Content-Type: application/pdf; name=\"invoice.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "JVBERi0xLjc=\r\n",
            "--BOUND123--\r\n"
        );
        let doc = open_eml(Arc::from(eml.as_bytes()), &OpenOptions::default()).expect("EML opens");
        assert_eq!(doc.format(), DocumentFormat::Eml);
        assert_eq!(
            doc.metadata(MetadataKey::Title).as_deref(),
            Some("Report: Q4")
        );
        assert_eq!(
            doc.metadata(MetadataKey::Author).as_deref(),
            Some("Ada Lovelace <ada@example.org>")
        );
        assert!(doc.page_count(&CancelToken::new()).expect("pages") >= 1);
        let _ = doc
            .display_list(0, &PageOptions::default())
            .expect("renders");
    }

    #[test]
    fn opens_synthetic_legacy_cfb_doc_with_cp1252_and_utf16_pieces() {
        // Construct WordDocument FIB + compressed CP1252 piece + UTF-16LE piece.
        let cp1252_text = b"Hello Word\r";
        let utf16_text: Vec<u8> = "Unicode \u{03A9}\r"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let total_chars = (cp1252_text.len() + "Unicode \u{03A9}\r".chars().count()) as u32;

        let mut word_doc = vec![0_u8; 2048];
        word_doc[0..2].copy_from_slice(&0xA5EC_u16.to_le_bytes()); // wIdent
        word_doc[2..4].copy_from_slice(&0x00C1_u16.to_le_bytes()); // nFib (Word 97)
        word_doc[0x000A..0x000C].copy_from_slice(&0x0200_u16.to_le_bytes()); // fWhichTblStm = 1Table
        // FibRgW: csw = 14 at 0x20
        word_doc[32..34].copy_from_slice(&14_u16.to_le_bytes());
        // FibRgLw: cslw = 22 at 32 + 2 + 28 = 62; ccpText at 62 + 2 + 12 = 76
        word_doc[62..64].copy_from_slice(&22_u16.to_le_bytes());
        word_doc[76..80].copy_from_slice(&total_chars.to_le_bytes());
        // FibRgFcLcb: cbRgFcLcb = 93 at 64 + 88 = 152; fcClx/lcbClx at 154 + 33*8 = 418
        word_doc[152..154].copy_from_slice(&93_u16.to_le_bytes());

        let cp1252_off = 1024_u32;
        let utf16_off = 1200_u32;
        word_doc[cp1252_off as usize..cp1252_off as usize + cp1252_text.len()]
            .copy_from_slice(cp1252_text);
        word_doc[utf16_off as usize..utf16_off as usize + utf16_text.len()]
            .copy_from_slice(&utf16_text);

        // Build PlcPcd with 2 pieces inside 1Table.
        let mut table = Vec::new();
        let plc_len = (3 * 4 + 2 * 8) as u32;
        table.push(0x02); // Pcdt
        table.extend_from_slice(&plc_len.to_le_bytes());
        table.extend_from_slice(&0_u32.to_le_bytes());
        table.extend_from_slice(&(cp1252_text.len() as u32).to_le_bytes());
        table.extend_from_slice(&total_chars.to_le_bytes());
        // Piece 0: compressed CP1252 (`fc = (byte_off * 2) | 0x4000_0000`)
        let fc0 = (cp1252_off * 2) | 0x4000_0000;
        table.extend_from_slice(&0_u16.to_le_bytes());
        table.extend_from_slice(&fc0.to_le_bytes());
        table.extend_from_slice(&0_u16.to_le_bytes());
        // Piece 1: UTF-16LE (`fc = byte_off`)
        table.extend_from_slice(&0_u16.to_le_bytes());
        table.extend_from_slice(&utf16_off.to_le_bytes());
        table.extend_from_slice(&0_u16.to_le_bytes());

        word_doc[418..422].copy_from_slice(&0_u32.to_le_bytes()); // fcClx = 0
        word_doc[422..426].copy_from_slice(&(table.len() as u32).to_le_bytes()); // lcbClx

        let cfb = build_synthetic_cfb(&[("WordDocument", &word_doc), ("1Table", &table)]);
        let doc =
            open_legacy_doc(Arc::from(cfb), &OpenOptions::default()).expect("legacy DOC opens");
        assert_eq!(doc.format(), DocumentFormat::Doc);
        assert!(doc.page_count(&CancelToken::new()).expect("pages") >= 1);
    }

    #[test]
    fn opens_synthetic_legacy_cfb_xls_biff8_workbook() {
        fn rec(id: u16, payload: &[u8]) -> Vec<u8> {
            let mut v = Vec::with_capacity(4 + payload.len());
            v.extend_from_slice(&id.to_le_bytes());
            v.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            v.extend_from_slice(payload);
            v
        }

        // Build worksheet first to know its offset after workbook globals.
        let mut sst_payload = Vec::new();
        sst_payload.extend_from_slice(&1_u32.to_le_bytes()); // total
        sst_payload.extend_from_slice(&1_u32.to_le_bytes()); // unique
        sst_payload.extend_from_slice(&5_u16.to_le_bytes()); // cch = 5
        sst_payload.push(0); // compressed CP1252
        sst_payload.extend_from_slice(b"Total");

        let bof_global = rec(0x0809, &[0; 16]);
        let sst_rec = rec(0x00FC, &sst_payload);
        let eof_rec = rec(0x000A, &[]);

        // Sheet name = "Sales" (5 bytes) -> BOUNDSHEET payload = 4 + 1 + 1 + 1 + 1 + 5 = 13 bytes.
        let sheet_offset = (bof_global.len() + 4 + 13 + sst_rec.len() + eof_rec.len()) as u32;
        let mut bs_payload = Vec::new();
        bs_payload.extend_from_slice(&sheet_offset.to_le_bytes());
        bs_payload.push(0); // visible
        bs_payload.push(0); // worksheet
        bs_payload.push(5); // cch
        bs_payload.push(0); // compressed
        bs_payload.extend_from_slice(b"Sales");
        let bs_rec = rec(0x0085, &bs_payload);

        let mut labelsst = Vec::new();
        labelsst.extend_from_slice(&0_u16.to_le_bytes()); // row 0
        labelsst.extend_from_slice(&0_u16.to_le_bytes()); // col 0
        labelsst.extend_from_slice(&0_u16.to_le_bytes()); // xf
        labelsst.extend_from_slice(&0_u32.to_le_bytes()); // sst index 0 ("Total")

        let mut rk_payload = Vec::new();
        rk_payload.extend_from_slice(&0_u16.to_le_bytes()); // row 0
        rk_payload.extend_from_slice(&1_u16.to_le_bytes()); // col 1
        rk_payload.extend_from_slice(&0_u16.to_le_bytes()); // xf
        let rk_val = (42_u32 << 2) | 0x02; // integer 42
        rk_payload.extend_from_slice(&rk_val.to_le_bytes());

        let mut num_payload = Vec::new();
        num_payload.extend_from_slice(&1_u16.to_le_bytes()); // row 1
        num_payload.extend_from_slice(&1_u16.to_le_bytes()); // col 1
        num_payload.extend_from_slice(&0_u16.to_le_bytes()); // xf
        num_payload.extend_from_slice(&99.5_f64.to_le_bytes());

        let mut wb = Vec::new();
        wb.extend(bof_global);
        wb.extend(bs_rec);
        wb.extend(sst_rec);
        wb.extend(&eof_rec);
        wb.extend(rec(0x0809, &[0; 16]));
        wb.extend(rec(0x00FD, &labelsst));
        wb.extend(rec(0x027E, &rk_payload));
        wb.extend(rec(0x0203, &num_payload));
        wb.extend(&eof_rec);

        let sheets = parse_biff_workbook(&wb, false).expect("BIFF8 parses");
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].name, "Sales");
        assert_eq!(
            sheets[0].cells.get(&(0, 0)).map(String::as_str),
            Some("Total")
        );
        assert_eq!(sheets[0].cells.get(&(0, 1)).map(String::as_str), Some("42"));
        assert_eq!(
            sheets[0].cells.get(&(1, 1)).map(String::as_str),
            Some("99.5")
        );

        let cfb = build_synthetic_cfb(&[("Workbook", &wb)]);
        let doc =
            open_legacy_xls(Arc::from(cfb), &OpenOptions::default()).expect("legacy XLS opens");
        assert_eq!(doc.format(), DocumentFormat::Xls);
        assert!(doc.page_count(&CancelToken::new()).expect("pages") >= 1);
    }

    #[test]
    fn opens_synthetic_legacy_cfb_ppt_slides() {
        fn ppt_rec(ver: u16, rec_type: u16, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&ver.to_le_bytes());
            out.extend_from_slice(&rec_type.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
            out
        }

        let utf16: Vec<u8> = "Slide One Title"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut slide1_body = ppt_rec(0, 0x0FA0, &utf16);
        slide1_body.extend(ppt_rec(0, 0x0FA8, b"Bullet text"));
        let slide1 = ppt_rec(0x0F, 0x03EE, &slide1_body);
        let slide2 = ppt_rec(0x0F, 0x03EE, &ppt_rec(0, 0x0FA8, b"Second slide"));

        let mut ppt_stream = slide1;
        ppt_stream.extend(slide2);

        let cfb = build_synthetic_cfb(&[("PowerPoint Document", &ppt_stream)]);
        let doc =
            open_legacy_ppt(Arc::from(cfb), &OpenOptions::default()).expect("legacy PPT opens");
        assert_eq!(doc.format(), DocumentFormat::Ppt);
        assert!(doc.page_count(&CancelToken::new()).expect("pages") >= 2);
    }
}
