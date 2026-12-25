//! Visible signature appearance Form `XObject`s (ISO 32000-2, 12.7.5.5).

use rupdf_core::Rect;
use rupdf_core::number::format_real_f32;

use crate::protect::read;
use crate::syntax::{Dict, Edit, ObjRef, Object, PdfDate, Stream};

/// Visual appearance for a visible digital signature widget.
///
/// Coordinates in [`Self::rect`] are in **page space** (origin at the top-left of the visible
/// page, y pointing down, in points), matching `rupdf_core::page_space::PageGeometry`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct VisibleAppearance {
    /// Zero-based page index where the signature box is placed.
    pub page: usize,
    /// Bounding box of the visible signature in page space.
    pub rect: Rect,
    /// Heading line, such as `"Digitally signed by Ada Lovelace"`.
    /// When `None`, one is built from the signer's certificate common name.
    pub title: Option<String>,
    /// Extra detail lines shown under the heading. When empty, lines are built from the signer's
    /// name, reason, location, and signing time.
    pub lines: Vec<String>,
    /// Optional RGB background fill color (each channel in `0.0..=1.0`).
    pub background: Option<[f32; 3]>,
    /// Optional RGB border color (each channel in `0.0..=1.0`).
    pub border_color: Option<[f32; 3]>,
    /// Border thickness in points. Zero omits the border.
    pub border_width: f32,
    /// RGB text color (each channel in `0.0..=1.0`).
    pub text_color: [f32; 3],
    /// Font size in points, or `None` to fit the lines inside the rectangle automatically.
    pub font_size: Option<f32>,
}

impl VisibleAppearance {
    /// Creates a visible appearance at `rect` on `page` with a subtle border and dark text.
    #[must_use]
    pub fn new(page: usize, rect: Rect) -> Self {
        Self {
            page,
            rect,
            title: None,
            lines: Vec::new(),
            background: Some([0.97, 0.98, 0.99]),
            border_color: Some([0.25, 0.30, 0.38]),
            border_width: 0.75,
            text_color: [0.1, 0.1, 0.12],
            font_size: None,
        }
    }
}

/// Information used to populate default text lines when the caller leaves them empty.
pub(super) struct AppearanceInfo<'a> {
    pub(super) signer_name: &'a str,
    pub(super) reason: Option<&'a str>,
    pub(super) location: Option<&'a str>,
    pub(super) signing_time: Option<i64>,
}

/// Builds a self-contained Form `XObject` stream representing a visible signature appearance.
pub(super) fn build_appearance_stream(
    edit: &mut Edit,
    appearance: &VisibleAppearance,
    pdf_rect: Rect,
    info: &AppearanceInfo<'_>,
) -> ObjRef {
    let width = pdf_rect.width().max(1.0);
    let height = pdf_rect.height().max(1.0);

    let mut all_lines = Vec::new();
    let heading = appearance.title.clone().unwrap_or_else(|| {
        if info.signer_name.is_empty() {
            "Digitally signed".to_owned()
        } else {
            format!("Digitally signed by {}", info.signer_name)
        }
    });
    if !heading.is_empty() {
        all_lines.push(heading);
    }
    if appearance.lines.is_empty() {
        if let Some(reason) = info.reason.filter(|s| !s.is_empty()) {
            all_lines.push(format!("Reason: {reason}"));
        }
        if let Some(location) = info.location.filter(|s| !s.is_empty()) {
            all_lines.push(format!("Location: {location}"));
        }
        if let Some(time) = info.signing_time.and_then(PdfDate::from_unix) {
            all_lines.push(format!(
                "Date: {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                time.year, time.month, time.day, time.hour, time.minute, time.second
            ));
        }
    } else {
        all_lines.extend(appearance.lines.iter().cloned());
    }

    let pad = (width.min(height) * 0.08).clamp(2.0, 8.0);
    let inner_w = (width - 2.0 * pad).max(1.0);
    let inner_h = (height - 2.0 * pad).max(1.0);
    let line_count = all_lines.len().max(1) as f32;
    let max_chars = all_lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(1)
        .max(1) as f32;

    let size = appearance.font_size.unwrap_or_else(|| {
        // Fit both vertically (1.25x line height) and horizontally (~0.52em average width).
        let by_height = inner_h / (line_count * 1.28);
        let by_width = inner_w / (max_chars * 0.54);
        by_height.min(by_width).clamp(4.0, 12.0)
    });
    let leading = size * 1.25;

    let mut content = String::new();
    let num = format_real_f32;

    content.push_str("q\n");
    if let Some([r, g, b]) = appearance.background {
        content.push_str(&format!(
            "{} {} {} rg\n0 0 {} {} re f\n",
            num(r.clamp(0.0, 1.0)),
            num(g.clamp(0.0, 1.0)),
            num(b.clamp(0.0, 1.0)),
            num(width),
            num(height)
        ));
    }
    if let Some([r, g, b]) = appearance.border_color
        && appearance.border_width > 0.0
    {
        let bw = appearance.border_width;
        let half = bw * 0.5;
        let rw = (width - bw).max(0.0);
        let rh = (height - bw).max(0.0);
        content.push_str(&format!(
            "{} w {} {} {} RG\n{} {} {} {} re S\n",
            num(bw),
            num(r.clamp(0.0, 1.0)),
            num(g.clamp(0.0, 1.0)),
            num(b.clamp(0.0, 1.0)),
            num(half),
            num(half),
            num(rw),
            num(rh)
        ));
    }

    // Clip text strictly inside the padded area.
    content.push_str(&format!(
        "{} {} {} {} re W n\n",
        num(pad),
        num(pad),
        num(inner_w),
        num(inner_h)
    ));
    let [tr, tg, tb] = appearance.text_color;
    content.push_str(&format!(
        "{} {} {} rg\nBT\n",
        num(tr.clamp(0.0, 1.0)),
        num(tg.clamp(0.0, 1.0)),
        num(tb.clamp(0.0, 1.0))
    ));
    let start_y = height - pad - size * 0.9;
    for (index, line) in all_lines.iter().enumerate() {
        let font = if index == 0 { "/F2" } else { "/F1" };
        let line_size = if index == 0 && all_lines.len() > 1 {
            size * 1.05
        } else {
            size
        };
        let y = start_y - (index as f32) * leading;
        content.push_str(&format!(
            "{font} {} Tf\n1 0 0 1 {} {} Tm\n({}) Tj\n",
            num(line_size),
            num(pad),
            num(y),
            pdf_literal_win_ansi(line)
        ));
    }
    content.push_str("ET\nQ\n");

    let mut f1 = Dict::new();
    f1.set("Type", Object::name("Font"));
    f1.set("Subtype", Object::name("Type1"));
    f1.set("BaseFont", Object::name("Helvetica"));
    f1.set("Encoding", Object::name("WinAnsiEncoding"));

    let mut f2 = Dict::new();
    f2.set("Type", Object::name("Font"));
    f2.set("Subtype", Object::name("Type1"));
    f2.set("BaseFont", Object::name("Helvetica-Bold"));
    f2.set("Encoding", Object::name("WinAnsiEncoding"));

    let mut fonts = Dict::new();
    fonts.set("F1", f1);
    fonts.set("F2", f2);

    let mut resources = Dict::new();
    resources.set("Font", fonts);

    let mut form_dict = Dict::new();
    form_dict.set("Type", Object::name("XObject"));
    form_dict.set("Subtype", Object::name("Form"));
    form_dict.set("FormType", 1);
    form_dict.set(
        "BBox",
        read::rect_object(Rect::new(0.0, 0.0, width, height)),
    );
    form_dict.set("Resources", resources);

    edit.add(Stream::new(form_dict, content.into_bytes()))
}

/// Encodes text into a PDF literal string body using `WinAnsi`-compatible single-byte codes.
fn pdf_literal_win_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let byte = match ch {
            ' '..='~' => ch as u8,
            '\u{00A0}'..='\u{00FF}' => ch as u8,
            '\u{20AC}' => 0x80,
            '\u{2013}' => 0x96,
            '\u{2014}' => 0x97,
            '\u{2018}' => 0x91,
            '\u{2019}' => 0x92,
            '\u{201C}' => 0x93,
            '\u{201D}' => 0x94,
            '\u{2022}' => 0x95,
            _ => b'?',
        };
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(char::from(byte));
            }
            0x20..=0x7E => out.push(char::from(byte)),
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protect::testing::page_file;

    #[test]
    fn builds_visible_signature_form_xobject() {
        let file = page_file("", "", "");
        let mut edit = Edit::new(&file);
        let appearance = VisibleAppearance::new(0, Rect::new(10.0, 10.0, 190.0, 60.0));
        let info = AppearanceInfo {
            signer_name: "Ada Lovelace",
            reason: Some("Approved (final)"),
            location: Some("London"),
            signing_time: Some(super::super::testing::NOW),
        };
        let form_ref = build_appearance_stream(
            &mut edit,
            &appearance,
            Rect::new(10.0, 40.0, 190.0, 90.0),
            &info,
        );
        let committed = edit.commit();
        let obj = committed.object(form_ref);
        let stream = obj.as_stream().expect("form stream");
        let text = String::from_utf8_lossy(&committed.stream_bytes(stream).data).into_owned();
        assert!(text.contains("Digitally signed by Ada Lovelace"));
        assert!(text.contains("Reason: Approved \\(final\\)"));
        assert!(text.contains("Location: London"));
        assert!(text.contains("Date: 2026-01-02 03:04:05 UTC"));
    }
}
