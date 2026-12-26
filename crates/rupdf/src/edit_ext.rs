//! High-level one-call editing helpers for existing [`PdfFile`] documents.
//!
//! - [`insert_text`]: inserts single- or multi-line wrapped text onto an existing page.
//! - [`insert_htmlbox`]: lays out an `HTML` + `CSS` fragment via [`Story`] into a target box and
//!   grafts it onto an existing page as a Form `XObject`.
//! - [`insert_image`]: places encoded image bytes (`PNG`, `JPEG`, `BMP`, `TIFF`, `WebP`, etc.)
//!   into a page rectangle.
//! - [`add_detected_web_links`]: scans every page with [`detect_web_links`] and adds clickable
//!   `/Link` `URI` annotations where no existing link overlaps.

use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_core::number::format_real_f32;
use rupdf_core::{CancelToken, Matrix, Point, Quad, Rect};
use rupdf_display::{
    Device, DeviceError, DisplayList, DisplayListBuilder, Event, PageOptions, PagedDocument, Paint,
};
use rupdf_font::{Font, FontLibrary, WritingMode};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::content::{
    ContentError, InsertTextSpec, Operation, PageEditor, PageObjectColor, write_operations,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{
    Dict, Edit, File as PdfFile, Graft, Name, Object, PdfString, Real, Stream,
};
use rupdf_pdf::writer::{PdfBuilder, StandardFont};
use rupdf_reflow::OpenOptions as ReflowOpenOptions;
use rupdf_reflow::html::{HtmlSource, Story, StoryError};
use rupdf_stext::{StextOptions, TextPage, detect_web_links};

use crate::error::Error;

const FLATE_LEVEL: u8 = 6;

/// Options for [`insert_text`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InsertTextOptions {
    /// Text to draw (explicit `\n` begins a new line).
    pub text: String,
    /// Baseline start point of the first line in page space (origin top-left, y down).
    pub origin: Point,
    /// Font size in points.
    pub font_size: f32,
    /// Standard 14 `PDF` font used when [`Self::custom_font`] is `None`.
    pub standard_font: StandardFont,
    /// Optional embedded `TrueType` / `OpenType` font overriding [`Self::standard_font`].
    pub custom_font: Option<Font>,
    /// `RGB` fill color with components in `0.0..=1.0`.
    pub color: [f32; 3],
    /// Optional maximum line width in points for automatic word wrapping.
    pub max_width: Option<f32>,
    /// Optional line leading in points (defaults to `font_size * 1.2`).
    pub line_height: Option<f32>,
}

impl InsertTextOptions {
    /// Creates black `Helvetica` text insertion options at `origin`.
    #[must_use]
    pub fn new(text: impl Into<String>, origin: Point, font_size: f32) -> Self {
        Self {
            text: text.into(),
            origin,
            font_size,
            standard_font: StandardFont::Helvetica,
            custom_font: None,
            color: [0.0, 0.0, 0.0],
            max_width: None,
            line_height: None,
        }
    }

    /// Selects a Standard 14 `PDF` font.
    #[must_use]
    pub const fn with_standard_font(mut self, font: StandardFont) -> Self {
        self.standard_font = font;
        self
    }

    /// Embeds and uses a custom [`Font`] instead of [`Self::standard_font`].
    #[must_use]
    pub fn with_font(mut self, font: Font) -> Self {
        self.custom_font = Some(font);
        self
    }

    /// Sets the `RGB` fill color (`0.0..=1.0` per channel).
    #[must_use]
    pub const fn with_color(mut self, r: f32, g: f32, b: f32) -> Self {
        self.color = [r, g, b];
        self
    }

    /// Enables word wrapping at `max_width` points.
    #[must_use]
    pub const fn with_max_width(mut self, max_width: f32) -> Self {
        self.max_width = Some(max_width);
        self
    }

    /// Sets explicit line leading in points.
    #[must_use]
    pub const fn with_line_height(mut self, line_height: f32) -> Self {
        self.line_height = Some(line_height);
        self
    }
}

/// Inserts text onto 0-based `page_index` of an existing [`PdfFile`] and returns a new immutable
/// snapshot.
///
/// # Errors
///
/// Returns [`Error::PageOutOfRange`] if `page_index` does not exist, [`Error::InvalidOption`] if
/// `options.font_size` is not positive, or another [`Error`] if editing fails.
pub fn insert_text(
    file: &PdfFile,
    page_index: usize,
    options: &InsertTextOptions,
) -> Result<PdfFile, Error> {
    let page_count = file.page_count();
    if page_index >= page_count {
        return Err(Error::PageOutOfRange {
            index: page_index,
            page_count,
        });
    }
    if !options.font_size.is_finite() || options.font_size <= 0.0 {
        return Err(Error::InvalidOption(
            "font_size must be finite and positive".to_owned(),
        ));
    }

    if let Some(custom_font) = &options.custom_font {
        let page = file.page(page_index)?;
        let bounds = page.geometry(file).bounds();
        let leading = options
            .line_height
            .filter(|h| h.is_finite() && *h > 0.0)
            .unwrap_or(options.font_size * 1.2);
        let lines = wrap_with_font(
            &options.text,
            custom_font,
            options.font_size,
            options.max_width,
        );
        let paint = Paint::rgb(
            options.color[0].clamp(0.0, 1.0),
            options.color[1].clamp(0.0, 1.0),
            options.color[2].clamp(0.0, 1.0),
        );

        let mut builder = PdfBuilder::new();
        let handle = builder.add_font(custom_font.clone());
        builder.add_page(bounds, |pb| {
            for (idx, line) in lines.iter().enumerate() {
                let y = options.origin.y + (idx as f32) * leading;
                pb.draw_text(
                    handle,
                    options.font_size,
                    Point::new(options.origin.x, y),
                    line,
                    &paint,
                )?;
            }
            Ok(())
        })?;
        let overlay = builder.commit()?;
        return graft_overlay_onto_page(file, page_index, &overlay, bounds);
    }

    let mut editor = PageEditor::open(file, page_index).map_err(map_content_error)?;
    let mut spec = InsertTextSpec::new(&options.text, options.origin, options.font_size)
        .with_font_name(options.standard_font.pdf_name())
        .with_color(PageObjectColor::Rgb(
            options.color[0],
            options.color[1],
            options.color[2],
        ));
    if let Some(max_w) = options.max_width {
        spec = spec.with_max_width(max_w);
    }
    if let Some(lh) = options.line_height {
        spec = spec.with_line_height(lh);
    }
    editor
        .insert_text_object(&spec)
        .map_err(map_content_error)?;
    editor.commit().map_err(map_content_error)
}

/// Lays out an `HTML` fragment (with optional `CSS` stylesheet) into `rect` (page space) using
/// [`Story`] and grafts the rendered content as a Form `XObject` onto 0-based `page_index` of
/// `file`.
///
/// # Errors
///
/// Returns [`Error::PageOutOfRange`] if `page_index` does not exist, [`Error::InvalidOption`] if
/// `rect` is invalid or empty, or another [`Error`] if layout or `PDF` writing fails.
pub fn insert_htmlbox(
    file: &PdfFile,
    page_index: usize,
    rect: Rect,
    html: &str,
    css: Option<&str>,
) -> Result<PdfFile, Error> {
    let page_count = file.page_count();
    if page_index >= page_count {
        return Err(Error::PageOutOfRange {
            index: page_index,
            page_count,
        });
    }
    if !rect.is_valid() || rect.is_empty() {
        return Err(Error::InvalidOption(
            "HTML box rectangle must be valid and non-empty".to_owned(),
        ));
    }

    let mut source = HtmlSource::new(html, "");
    if let Some(stylesheet) = css
        && !stylesheet.trim().is_empty()
    {
        source.css.push(stylesheet.to_owned());
    }
    let mut reflow_opts = ReflowOpenOptions::default();
    reflow_opts.fonts = Arc::new(FontLibrary::bundled());

    let local_box = Rect::new(0.0, 0.0, rect.width(), rect.height());
    let mut story = Story::new(source, &reflow_opts);
    story.place(local_box).map_err(map_story_error)?;
    let mut recorder = DisplayListRecorder(DisplayList::builder(local_box));
    story
        .draw(&mut recorder, Matrix::IDENTITY)
        .map_err(map_story_error)?;
    let list = recorder.0.finish();

    let mut builder = PdfBuilder::new();
    builder.add_display_list_page(0, &list, &[])?;
    let overlay_pdf = builder.commit()?;

    graft_overlay_onto_page(file, page_index, &overlay_pdf, rect)
}

/// Inserts an encoded image (`PNG`, `JPEG`, `BMP`, `TIFF`, `WebP`, etc.) into `rect` (page space)
/// on 0-based `page_index` of `file`.
///
/// # Errors
///
/// Returns [`Error::PageOutOfRange`] if `page_index` does not exist, [`Error::InvalidOption`] if
/// `rect` is empty or `image_bytes` cannot be decoded, or another [`Error`] if editing fails.
pub fn insert_image(
    file: &PdfFile,
    page_index: usize,
    rect: Rect,
    image_bytes: &[u8],
) -> Result<PdfFile, Error> {
    let page_count = file.page_count();
    if page_index >= page_count {
        return Err(Error::PageOutOfRange {
            index: page_index,
            page_count,
        });
    }
    if !rect.is_valid() || rect.is_empty() {
        return Err(Error::InvalidOption(
            "image rectangle must be valid and non-empty".to_owned(),
        ));
    }
    let mut editor = PageEditor::open(file, page_index).map_err(map_content_error)?;
    editor
        .insert_image_object(image_bytes, rect)
        .map_err(map_content_error)?;
    editor.commit().map_err(map_content_error)
}

/// Runs [`detect_web_links`] on every page of `file` and adds clickable `/Link` `URI` annotations
/// wherever no existing link annotation already overlaps.
///
/// Returns `(updated_file, added_link_count)`.
///
/// # Errors
///
/// Returns [`Error`] if extracting page text or updating page annotations fails.
pub fn add_detected_web_links(file: &PdfFile) -> Result<(PdfFile, usize), Error> {
    let doc = PdfDocument::new(file.clone(), LoaderOptions::default());
    let cancel = CancelToken::default();
    let page_opts = PageOptions::default();
    let stext_opts = StextOptions::default();

    let mut edit = Edit::new(file);
    let mut added_total = 0_usize;

    for page_index in 0..file.page_count() {
        let list = doc.display_list(page_index, &page_opts)?;
        let text_page = TextPage::from_display_list(&list, &stext_opts, &cancel)?;
        let detected = detect_web_links(&text_page, page_index);
        if detected.is_empty() {
            continue;
        }

        let existing_links = doc.links(page_index)?;
        let mut occupied_rects: Vec<Rect> = existing_links
            .iter()
            .flat_map(|link| link.areas.iter().map(|quad| quad.bounds()))
            .filter(|rect| !rect.is_empty())
            .collect();

        let page = file.page(page_index)?;
        let Some(page_id) = page.id() else {
            continue;
        };
        let to_pdf = page.geometry(file).to_pdf();
        let mut annots: Vec<Object> = match file.get(page.dict(), "Annots") {
            Object::Array(items) => Vec::clone(&items),
            _ => Vec::new(),
        };
        let mut page_added = 0_usize;

        for web_link in detected {
            if web_link.quads.is_empty() {
                continue;
            }
            let link_rects: Vec<Rect> = web_link
                .quads
                .iter()
                .map(|quad| quad.bounds())
                .filter(|rect| !rect.is_empty())
                .collect();
            if link_rects.is_empty() {
                continue;
            }
            let overlaps_existing = link_rects.iter().any(|candidate| {
                occupied_rects
                    .iter()
                    .any(|existing| !candidate.intersect(*existing).is_empty())
            });
            if overlaps_existing {
                continue;
            }

            let mut pdf_bounds = Rect::INVALID;
            let mut quad_points: Vec<Object> = Vec::with_capacity(web_link.quads.len() * 8);
            for quad in &web_link.quads {
                let q = to_pdf.transform_quad(*quad);
                pdf_bounds = pdf_bounds.enclose(q.bounds());
                for pt in [q.ul, q.ur, q.ll, q.lr] {
                    quad_points.push(real32(pt.x));
                    quad_points.push(real32(pt.y));
                }
            }
            if !pdf_bounds.is_valid() {
                continue;
            }

            let mut action = Dict::new();
            action.set("Type", Object::name("Action"));
            action.set("S", Object::name("URI"));
            action.set("URI", PdfString::new(web_link.uri.as_bytes()));

            let mut annot = Dict::new();
            annot.set("Type", Object::name("Annot"));
            annot.set("Subtype", Object::name("Link"));
            annot.set("Rect", rect_array(pdf_bounds));
            annot.set(
                "Border",
                vec![Object::Int(0), Object::Int(0), Object::Int(0)],
            );
            annot.set("F", 4);
            annot.set("P", page_id);
            annot.set("Contents", PdfString::from_text(&web_link.display_text));
            annot.set("A", action);
            if web_link.quads.len() > 1
                || !is_axis_aligned_quad(&web_link.quads[0], pdf_bounds, to_pdf)
            {
                annot.set("QuadPoints", quad_points);
            }

            let annot_ref = edit.add(annot);
            annots.push(Object::Reference(annot_ref));
            occupied_rects.extend(link_rects);
            page_added += 1;
        }

        if page_added > 0 {
            edit.update_dict(page_id, |dict| {
                dict.set("Annots", annots);
            })?;
            added_total += page_added;
        }
    }

    if added_total == 0 {
        return Ok((file.clone(), 0));
    }
    Ok((edit.commit(), added_total))
}

struct DisplayListRecorder(DisplayListBuilder);

impl Device for DisplayListRecorder {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.0.push(event.clone());
        Ok(())
    }
}

fn graft_overlay_onto_page(
    target_file: &PdfFile,
    page_index: usize,
    overlay_pdf: &PdfFile,
    target_rect: Rect,
) -> Result<PdfFile, Error> {
    let overlay_page = overlay_pdf.page(0)?;
    let overlay_media = overlay_page.media_box(overlay_pdf);
    let overlay_content = decode_page_contents(overlay_pdf, overlay_page.dict())?;
    let overlay_res_obj = overlay_page
        .attribute("Resources")
        .map(|obj| overlay_pdf.resolve(obj));

    let target_page = target_file.page(page_index)?;
    let Some(target_id) = target_page.id() else {
        return Err(Error::InvalidOption(
            "cannot edit a page stored inline in the page tree".to_owned(),
        ));
    };

    let mut edit = Edit::new(target_file);
    let mut graft = Graft::new(overlay_pdf);

    let grafted_resources = match overlay_res_obj {
        Some(obj) if !obj.is_null() => graft.object(&mut edit, &obj),
        _ => Dict::new().into(),
    };

    let mut form_dict = Dict::new();
    form_dict.set("Type", Object::name("XObject"));
    form_dict.set("Subtype", Object::name("Form"));
    form_dict.set("FormType", 1);
    form_dict.set("BBox", rect_array(overlay_media));
    form_dict.set(
        "Matrix",
        vec![
            Object::Int(1),
            Object::Int(0),
            Object::Int(0),
            Object::Int(1),
            Object::Int(0),
            Object::Int(0),
        ],
    );
    form_dict.set("Resources", grafted_resources);
    let form_ref = edit.add(pack_stream(form_dict, overlay_content));

    let mut target_res = target_page
        .attribute("Resources")
        .map(|obj| target_file.resolve(obj))
        .and_then(|obj| obj.as_dict().cloned())
        .unwrap_or_default();
    let mut xobjects = target_file
        .get(&target_res, "XObject")
        .as_dict()
        .cloned()
        .unwrap_or_default();
    let mut seq = 1_usize;
    let form_name = loop {
        let candidate = Name::new(format!("RuOverlay{seq}"));
        seq += 1;
        if xobjects.get_bytes(candidate.as_bytes()).is_none() {
            break candidate;
        }
    };
    xobjects.insert(form_name.clone(), Object::Reference(form_ref));
    target_res.set("XObject", xobjects);

    let to_pdf = target_page.geometry(target_file).to_pdf();
    let origin_pdf = to_pdf.transform_point(Point::new(target_rect.x0, target_rect.y1));
    let sx = if overlay_media.width() > 0.0 {
        target_rect.width() / overlay_media.width()
    } else {
        1.0
    };
    let sy = if overlay_media.height() > 0.0 {
        target_rect.height() / overlay_media.height()
    } else {
        1.0
    };
    let x_axis = to_pdf.transform_vector(Point::new(sx, 0.0));
    let y_axis = to_pdf.transform_vector(Point::new(0.0, -sy));
    let place = Matrix::new(
        x_axis.x,
        x_axis.y,
        y_axis.x,
        y_axis.y,
        origin_pdf.x,
        origin_pdf.y,
    );

    let existing_content = decode_page_contents(target_file, target_page.dict())?;
    let draw_ops = write_operations(&[
        Operation::Save,
        Operation::Concat(place),
        Operation::XObject(form_name),
        Operation::Restore,
    ]);
    let mut combined = Vec::with_capacity(existing_content.len() + draw_ops.len() + 12);
    if !existing_content.is_empty() {
        combined.extend_from_slice(b"q\n");
        combined.extend_from_slice(&existing_content);
        if !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(b"Q\n");
    }
    combined.extend_from_slice(&draw_ops);

    let content_ref = edit.add(pack_stream(Dict::new(), combined));
    edit.update_dict(target_id, |dict| {
        dict.set("Contents", content_ref);
        dict.set("Resources", target_res);
    })?;

    Ok(edit.commit())
}

fn decode_page_contents(file: &PdfFile, page_dict: &Dict) -> Result<Vec<u8>, Error> {
    let contents = file.get(page_dict, "Contents");
    let parts = match &contents {
        Object::Array(parts) => parts.as_slice(),
        Object::Null => return Ok(Vec::new()),
        single => std::slice::from_ref(single),
    };
    let limit = file.limits().max_decoded_stream;
    let mut out = Vec::new();
    for part in parts {
        if let Object::Stream(stream) = file.resolve(part) {
            let decoded = file.stream_bytes(&stream).data;
            if out.len().saturating_add(decoded.len()) > limit {
                return Err(Error::LimitExceeded("page content"));
            }
            out.extend_from_slice(&decoded);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
    }
    Ok(out)
}

fn wrap_with_font(text: &str, font: &Font, font_size: f32, max_width: Option<f32>) -> Vec<String> {
    let Some(limit) = max_width.filter(|w| w.is_finite() && *w > 0.0) else {
        return text.split('\n').map(str::to_owned).collect();
    };
    let measure = |line: &str| -> f32 {
        line.chars()
            .map(|ch| {
                font.glyph_for_char(ch)
                    .map_or(0.52, |gid| font.advance(gid, WritingMode::Horizontal))
                    * font_size
            })
            .sum()
    };
    let mut lines = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in para.split_whitespace() {
            if current.is_empty() {
                current.push_str(word);
            } else {
                let candidate = format!("{current} {word}");
                if measure(&candidate) <= limit {
                    current = candidate;
                } else {
                    lines.push(current);
                    current = word.to_owned();
                }
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn pack_stream(mut dict: Dict, data: Vec<u8>) -> Stream {
    let packed = encode_flate(&data, FLATE_LEVEL);
    if packed.len() + 20 < data.len() {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, packed)
    } else {
        Stream::new(dict, data)
    }
}

fn real32(value: f32) -> Object {
    if !value.is_finite() || value == 0.0 {
        return Object::Int(0);
    }
    if value.fract() == 0.0 && value.abs() <= 1e7 {
        Object::Int(value as i64)
    } else {
        let text = format_real_f32(value);
        let parsed = text.parse::<f64>().unwrap_or(f64::from(value));
        Object::Real(Real::new(parsed))
    }
}

fn rect_array(rect: Rect) -> Vec<Object> {
    vec![
        real32(rect.x0),
        real32(rect.y0),
        real32(rect.x1),
        real32(rect.y1),
    ]
}

fn is_axis_aligned_quad(quad: &Quad, pdf_bounds: Rect, to_pdf: Matrix) -> bool {
    let q = to_pdf.transform_quad(*quad);
    let close = |a: Point, b: Point| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3;
    close(q.ul, Point::new(pdf_bounds.x0, pdf_bounds.y1))
        && close(q.ur, Point::new(pdf_bounds.x1, pdf_bounds.y1))
        && close(q.ll, Point::new(pdf_bounds.x0, pdf_bounds.y0))
        && close(q.lr, Point::new(pdf_bounds.x1, pdf_bounds.y0))
}

fn map_content_error(error: ContentError) -> Error {
    match error {
        ContentError::Syntax(err) => err.into(),
        ContentError::Cancelled => Error::Cancelled,
        ContentError::LimitExceeded(what) => Error::LimitExceeded(what),
        ContentError::Unsupported(what) => Error::InvalidOption(what.to_owned()),
        other => Error::InvalidOption(other.to_string()),
    }
}

fn map_story_error(error: StoryError) -> Error {
    match error {
        StoryError::InvalidArea => Error::InvalidOption("invalid HTML box area".to_owned()),
        StoryError::NoProgress => {
            Error::InvalidOption("HTML box area too small for content".to_owned())
        }
        StoryError::Cancelled => Error::Cancelled,
        StoryError::Device(err) => err.into(),
        other => Error::InvalidOption(other.to_string()),
    }
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<InsertTextOptions>();
};

#[cfg(test)]
mod tests {
    use rupdf_codec::image::encode::jpeg as encode_jpeg;
    use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
    use rupdf_display::LinkTarget;
    use rupdf_stext::FlattenOptions;

    use super::*;

    fn empty_page_pdf(width: f32, height: f32) -> PdfFile {
        let mut builder = PdfBuilder::new();
        builder
            .add_page(Rect::new(0.0, 0.0, width, height), |_| Ok(()))
            .expect("adds blank page");
        builder.commit().expect("commits pdf")
    }

    fn extract_page_text(file: &PdfFile, page_index: usize) -> String {
        let doc = PdfDocument::new(file.clone(), LoaderOptions::default());
        let list = doc
            .display_list(page_index, &PageOptions::default())
            .expect("display list");
        let text =
            TextPage::from_display_list(&list, &StextOptions::default(), &CancelToken::new())
                .expect("stext");
        text.flatten(&FlattenOptions::default()).as_str().to_owned()
    }

    fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
        let img = ImageData {
            width,
            height,
            bits_per_component: 8,
            model: SampleModel::Rgb,
            alpha: AlphaMode::None,
            stride: (width * 3) as usize,
            data: vec![160_u8; (width * height * 3) as usize],
            icc: None,
            dpi: None,
            orientation: 1,
        };
        encode_jpeg(&img, 85).expect("encodes jpeg")
    }

    #[test]
    fn insert_text_htmlbox_and_image_onto_existing_pdf() {
        let base = empty_page_pdf(400.0, 500.0);

        // 1. Insert text.
        let with_text = insert_text(
            &base,
            0,
            &InsertTextOptions::new("Hello Facade", Point::new(24.0, 40.0), 14.0)
                .with_color(0.1, 0.2, 0.5),
        )
        .expect("inserts text");
        let text_out = extract_page_text(&with_text, 0);
        assert!(text_out.contains("Hello Facade"), "got: {text_out:?}");

        // 2. Insert HTML box below it.
        let with_html = insert_htmlbox(
            &with_text,
            0,
            Rect::new(24.0, 70.0, 360.0, 220.0),
            "<h2>Box Title</h2><p>Styled paragraph inside box.</p>",
            Some("h2 { color: #224488; font-size: 14pt; } p { font-size: 11pt; }"),
        )
        .expect("inserts htmlbox");
        let html_text = extract_page_text(&with_html, 0);
        assert!(
            html_text.contains("Hello Facade"),
            "existing text kept: {html_text:?}"
        );
        assert!(
            html_text.contains("Box Title"),
            "html heading rendered: {html_text:?}"
        );
        assert!(
            html_text.contains("Styled paragraph"),
            "html paragraph rendered: {html_text:?}"
        );

        // 3. Insert image below the HTML box.
        let jpeg = make_jpeg(8, 8);
        let with_image = insert_image(&with_html, 0, Rect::new(24.0, 250.0, 124.0, 350.0), &jpeg)
            .expect("inserts image");
        let doc = PdfDocument::new(with_image, LoaderOptions::default());
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("renders page");
        let has_image = list
            .events()
            .any(|ev| matches!(ev, Event::FillImage { .. }));
        assert!(has_image, "expected inserted image event on page");
    }

    #[test]
    fn add_detected_web_links_creates_uri_annotations_and_skips_duplicates() {
        let base = empty_page_pdf(500.0, 300.0);
        let with_urls = insert_text(
            &base,
            0,
            &InsertTextOptions::new(
                "Visit https://example.org/docs or www.rust-lang.org or mail team@example.com.",
                Point::new(20.0, 60.0),
                11.0,
            ),
        )
        .expect("inserts url text");

        let (linked, count) = add_detected_web_links(&with_urls).expect("adds web links");
        assert_eq!(count, 3);

        let doc = PdfDocument::new(linked.clone(), LoaderOptions::default());
        let links = doc.links(0).expect("reads links");
        assert_eq!(links.len(), 3);
        let uris: Vec<&str> = links
            .iter()
            .filter_map(|l| match &l.target {
                LinkTarget::Uri(u) => Some(u.as_str()),
                _ => None,
            })
            .collect();
        assert!(uris.contains(&"https://example.org/docs"), "got {uris:?}");
        assert!(uris.contains(&"https://www.rust-lang.org"), "got {uris:?}");
        assert!(uris.contains(&"mailto:team@example.com"), "got {uris:?}");

        // Running a second time must not add overlapping duplicate links!
        let (_again, added_again) = add_detected_web_links(&linked).expect("second pass succeeds");
        assert_eq!(added_again, 0);
    }
}
