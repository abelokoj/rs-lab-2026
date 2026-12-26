//! Markdown documents (`CommonMark` and GitHub Flavored Markdown with math and footnotes).

use std::sync::Arc;

use comrak::nodes::{AstNode, NodeCodeBlock, NodeMath, NodeValue};
use comrak::{Arena, Options, format_html, parse_document};
use rupdf_core::DocumentFormat;
use rupdf_core::text::{decode, detect_encoding};
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_display::{MetadataKey, PagedDocument};

use super::markup::squeeze;
use super::math::tex_to_mathml;
use crate::html::{Book, Chapter, HtmlSource};
use crate::{OpenOptions, ReflowError};

/// Default style sheet for Markdown documents.
const STYLE: &str = "body { font-family: serif; line-height: 1.5; }
h1, h2, h3, h4, h5, h6 { font-family: sans-serif; margin-top: 1.2em; margin-bottom: 0.4em; }
h1, h2 { border-bottom: 1px solid #d0d7de; padding-bottom: 0.2em; }
pre { background-color: #f6f8fa; padding: 0.75em; border-radius: 3px; overflow: hidden; }
code { background-color: #f6f8fa; padding: 0.1em 0.25em; border-radius: 2px; }
pre code { background-color: transparent; padding: 0; }
blockquote { border-left: 3pt solid #d0d7de; padding-left: 0.8em; margin-left: 0; color: #57606a; }
table { border-collapse: collapse; margin-block: 1em; width: 100%; }
th, td { border: 1px solid #d0d7de; padding: 4pt 6pt; text-align: left; }
th { background-color: #f6f8fa; font-weight: bold; }
hr { border: none; border-top: 1px solid #d0d7de; margin-block: 1.2em; }
img { max-width: 100%; }
section.footnotes { border-top: 1px solid #d0d7de; margin-top: 1.5em; padding-top: 0.6em; font-size: 0.9em; }";

/// Opens a Markdown document.
///
/// Images and other local resources are resolved exclusively from [`OpenOptions::resources`];
/// nothing is loaded from the network.
///
/// # Errors
///
/// Returns [`ReflowError::LimitExceeded`] if `data` is larger than
/// [`Limits::max_decoded_stream`](rupdf_core::Limits::max_decoded_stream).
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    if data.len() > options.limits.max_decoded_stream {
        return Err(ReflowError::LimitExceeded("markdown document"));
    }
    let encoding = detect_encoding(&data);
    let text = decode(&data, encoding);
    let rendered = render_markdown(&text);
    let mut source = HtmlSource::new(rendered.html, "");
    source.css.push(STYLE.to_owned());
    let mut builder = Book::builder(DocumentFormat::Markdown).chapter(Chapter::new(source));
    for (key, value) in rendered.metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

struct RenderedMarkdown {
    html: String,
    metadata: Vec<(MetadataKey, String)>,
}

fn comrak_options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.tagfilter = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.superscript = true;
    options.extension.footnotes = true;
    options.extension.description_lists = true;
    options.extension.math_dollars = true;
    options.extension.math_code = true;
    options.extension.alerts = true;
    options.extension.front_matter_delimiter = Some("---".to_owned());
    options.extension.header_ids = Some(String::new());
    // Tagfilter escapes script/style/iframe/etc., while allowing benign inline HTML like <br>,
    // <sub>, <sup>, and <img>. Resources never touch the network.
    options.render.unsafe_ = true;
    options
}

fn render_markdown(input: &str) -> RenderedMarkdown {
    let options = comrak_options();
    let arena = Arena::new();
    let root = parse_document(&arena, input, &options);

    let mut metadata = Vec::new();
    let mut first_heading: Option<String> = None;

    for node in root.descendants() {
        let (is_h1, replacement) = {
            let data = node.data.borrow();
            match &data.value {
                NodeValue::FrontMatter(raw) => {
                    parse_front_matter(raw, &mut metadata);
                    (false, None)
                }
                NodeValue::Heading(heading) if heading.level == 1 && first_heading.is_none() => {
                    (true, None)
                }
                NodeValue::Math(NodeMath {
                    display_math,
                    literal,
                    ..
                }) => (
                    false,
                    Some(NodeValue::Raw(tex_to_mathml(literal, *display_math))),
                ),
                NodeValue::CodeBlock(NodeCodeBlock { info, literal, .. })
                    if is_math_fence(info) =>
                {
                    (false, Some(NodeValue::Raw(tex_to_mathml(literal, true))))
                }
                _ => (false, None),
            }
        };
        if is_h1 {
            let text = squeeze(&collect_plain_text(node));
            if !text.is_empty() {
                first_heading = Some(text);
            }
        }
        if let Some(value) = replacement {
            node.data.borrow_mut().value = value;
        }
    }

    if !metadata.iter().any(|(key, _)| *key == MetadataKey::Title)
        && let Some(title) = first_heading
    {
        metadata.push((MetadataKey::Title, title));
    }

    let mut out = Vec::with_capacity(input.len() + 256);
    // Writing to a Vec<u8> cannot fail.
    let _ = format_html(root, &options, &mut out);
    let raw_body = String::from_utf8(out).unwrap_or_default();
    let body = annotate_markdown_footnotes(&raw_body);

    let language = metadata
        .iter()
        .find(|(key, _)| *key == MetadataKey::Language)
        .map(|(_, value)| value.as_str());
    let title = metadata
        .iter()
        .find(|(key, _)| *key == MetadataKey::Title)
        .map(|(_, value)| value.as_str())
        .unwrap_or("");

    let mut html = String::with_capacity(body.len() + 128);
    html.push_str("<!DOCTYPE html><html");
    if let Some(lang) = language {
        html.push_str(" lang=\"");
        html.push_str(&escape_attribute(lang));
        html.push('"');
    }
    html.push_str("><head><meta charset=\"utf-8\"/><title>");
    html.push_str(&escape_text(title));
    html.push_str("</title></head><body>");
    html.push_str(&body);
    html.push_str("</body></html>");

    RenderedMarkdown { html, metadata }
}

fn is_math_fence(info: &str) -> bool {
    let lang = info.split_whitespace().next().unwrap_or_default();
    lang.eq_ignore_ascii_case("math")
        || lang.eq_ignore_ascii_case("latex")
        || lang.eq_ignore_ascii_case("tex")
}

/// Tags Comrak's `<section class="footnotes">` block and `<li id="fn-...">` items so the HTML
/// paginator places cited Markdown footnotes at the bottom of the citing page with explicit
/// numbering.
fn annotate_markdown_footnotes(body: &str) -> String {
    const SECTION_OPEN: &str = "<section class=\"footnotes\"";
    const LI_PREFIX: &str = "<li id=\"fn-";
    let Some(sec_start) = body.find(SECTION_OPEN) else {
        return body.to_owned();
    };
    let Some(sec_rel_end) = body[sec_start..].find("</section>") else {
        return body.to_owned();
    };
    let sec_end = sec_start + sec_rel_end;
    let mut out = String::with_capacity(body.len() + 256);
    out.push_str(&body[..sec_start]);
    out.push_str("<section class=\"footnotes rupdf-footnote-container\"");
    let mut rest = &body[sec_start + SECTION_OPEN.len()..sec_end];
    let mut ordinal = 0_usize;
    while let Some(li_pos) = rest.find(LI_PREFIX) {
        out.push_str(&rest[..li_pos]);
        ordinal += 1;
        out.push_str("<li class=\"rupdf-footnote-body\" role=\"doc-footnote\" id=\"fn-");
        rest = &rest[li_pos + LI_PREFIX.len()..];
        let Some(tag_close) = rest.find('>') else {
            break;
        };
        out.push_str(&rest[..=tag_close]);
        rest = &rest[tag_close + 1..];
        let ws_len = rest.len() - rest.trim_start().len();
        out.push_str(&rest[..ws_len]);
        rest = &rest[ws_len..];
        if rest.starts_with("<p>") || rest.starts_with("<p ") {
            if let Some(p_close) = rest.find('>') {
                out.push_str(&rest[..=p_close]);
                let _ = std::fmt::Write::write_fmt(
                    &mut out,
                    format_args!("<span class=\"footnote-num\">{ordinal}. </span>"),
                );
                rest = &rest[p_close + 1..];
                continue;
            }
        }
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("<span class=\"footnote-num\">{ordinal}. </span>"),
        );
    }
    out.push_str(rest);
    out.push_str(&body[sec_end..]);
    out
}

fn collect_plain_text<'a>(node: &'a AstNode<'a>) -> String {
    let mut out = String::new();
    for child in node.descendants() {
        let data = child.data.borrow();
        match &data.value {
            NodeValue::Text(t) => out.push_str(t),
            NodeValue::Code(c) => out.push_str(&c.literal),
            NodeValue::SoftBreak | NodeValue::LineBreak => out.push(' '),
            _ => {}
        }
    }
    out
}

/// Reads simple `key: value` lines from YAML front matter.
fn parse_front_matter(raw: &str, out: &mut Vec<(MetadataKey, String)>) {
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line == "---" || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).trim();
        if value.is_empty() {
            continue;
        }
        let meta_key = match key.trim().to_ascii_lowercase().as_str() {
            "title" => MetadataKey::Title,
            "author" | "authors" => MetadataKey::Author,
            "subject" | "description" => MetadataKey::Subject,
            "keywords" | "tags" => MetadataKey::Keywords,
            "date" => MetadataKey::CreationDate,
            "lang" | "language" => MetadataKey::Language,
            _ => continue,
        };
        if !out.iter().any(|(existing, _)| *existing == meta_key) {
            out.push((meta_key, value.to_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gfm_extensions_footnotes_and_math_render_to_html() {
        let md = "---\ntitle: Spec\nauthor: Ada\nlang: en\n---\n\n\
            # Heading\n\n\
            Text with ~~strike~~, https://example.org, inline $x^2 + 1$, and note[^1].\n\n\
            | A | B |\n|---|---|\n| 1 | 2 |\n\n\
            - [x] Done\n- [ ] Todo\n\n\
            $$\\frac{a}{b}$$\n\n\
            [^1]: Footnote body.\n";
        let rendered = render_markdown(md);
        assert!(
            rendered.html.contains("<del>strike</del>"),
            "{}",
            rendered.html
        );
        assert!(rendered.html.contains("<table>"), "{}", rendered.html);
        assert!(
            rendered.html.contains("type=\"checkbox\""),
            "{}",
            rendered.html
        );
        assert!(
            rendered.html.contains("Footnote body."),
            "{}",
            rendered.html
        );
        assert!(rendered.html.contains("<math "), "{}", rendered.html);
        assert!(rendered.html.contains("<msup>"), "{}", rendered.html);
        assert!(rendered.html.contains("<mfrac>"), "{}", rendered.html);
        assert!(
            rendered.html.contains("href=\"https://example.org\""),
            "{}",
            rendered.html
        );
        assert!(
            rendered
                .metadata
                .contains(&(MetadataKey::Title, "Spec".to_owned()))
        );
        assert!(
            rendered
                .metadata
                .contains(&(MetadataKey::Author, "Ada".to_owned()))
        );
    }

    #[test]
    fn tagfilter_escapes_scripts_and_document_opens() {
        let md = b"# Hello\n\n<script>alert(1)</script>\n\n```math\n\\sqrt{2}\n```\n";
        let rendered = render_markdown(std::str::from_utf8(md).expect("utf8"));
        assert!(rendered.html.contains("&lt;script>"), "{}", rendered.html);
        assert!(rendered.html.contains("<msqrt>"), "{}", rendered.html);

        let doc = open(md.as_slice().into(), &OpenOptions::default()).expect("opens markdown");
        assert_eq!(doc.format(), DocumentFormat::Markdown);
        assert_eq!(doc.metadata(MetadataKey::Title).as_deref(), Some("Hello"));
    }

    #[test]
    fn oversized_markdown_is_refused() {
        let mut options = OpenOptions::default();
        options.limits.max_decoded_stream = 4;
        assert!(matches!(
            open(b"# Too long".as_slice().into(), &options),
            Err(ReflowError::LimitExceeded(_))
        ));
    }

    #[test]
    fn markdown_footnotes_place_at_bottom_of_citing_page() {
        use rupdf_core::CancelToken;
        use rupdf_display::{Event, Layout, PageOptions};
        use rupdf_font::FontLibrary;

        let mut md = String::from("Opening paragraph with citation[^1].\n\n");
        for idx in 0..25 {
            md.push_str(&format!(
                "Filler paragraph {idx} keeping later content on subsequent pages.\n\n"
            ));
        }
        md.push_str("[^1]: BottomNotePayload.\n");

        let opts = OpenOptions {
            fonts: Arc::new(FontLibrary::bundled()),
            layout: Layout {
                width: 260.0,
                height: 180.0,
                font_size: 10.0,
                ..Layout::default()
            },
            ..OpenOptions::default()
        };
        let doc = open(md.as_bytes().into(), &opts).expect("markdown opens");
        let pages = doc.page_count(&CancelToken::new()).expect("page count");
        assert!(pages >= 2, "expected multi-page markdown, got {pages}");

        let page_text = |page: usize| {
            let list = doc
                .display_list(page, &PageOptions::default())
                .expect("page renders");
            let mut s = String::new();
            for event in list.events() {
                if let Event::FillText { text, .. } = event {
                    for span in &text.spans {
                        s.push_str(span.text());
                    }
                    s.push(' ');
                }
            }
            s
        };
        let p0 = page_text(0);
        assert!(
            p0.contains("BottomNotePayload"),
            "cited footnote must appear at bottom of page 0: {p0}"
        );
        for later in 1..pages {
            let text = page_text(later);
            assert!(
                !text.contains("BottomNotePayload"),
                "cited footnote must not repeat at document end (page {later}): {text}"
            );
        }
    }
}
