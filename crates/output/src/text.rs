//! Text, HTML, XHTML, structured XML and JSON, Markdown, CSV, and event trace writers.

use std::io::Write;

use rupdf_core::number::format_real_f32;
use rupdf_core::options::Options;
use rupdf_display::{Device, DisplayList, ReplayOptions, TraceDevice};
use rupdf_stext::{
    ImageOutput, OutputFormat as StextFormat, OutputOptions, StextOptions, TextPage, TextWriter,
};

use crate::error::invalid;
use crate::pages::{Context, PageExtras, PageWriter};
use crate::params::take_choice;
use crate::{OutputError, OutputFormat, Sink};

/// Starts a writer for the text family or for the event trace.
pub(crate) fn writer(
    format: OutputFormat,
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    if format == OutputFormat::Trace {
        let mut out = sink.into_single()?;
        out.write_all(b"<?xml version=\"1.0\"?>\n<document>\n")?;
        return Ok(Box::new(TraceWriter {
            out,
            context,
            pages: 0,
        }));
    }

    let flat_flag = if format == OutputFormat::Text {
        options.take_bool("flat")?.unwrap_or(false)
    } else {
        false
    };
    let stext_format = match format {
        OutputFormat::Text if flat_flag => StextFormat::FlatText,
        OutputFormat::Text => StextFormat::Text,
        OutputFormat::FlatText => StextFormat::FlatText,
        OutputFormat::Html => StextFormat::Html,
        OutputFormat::Xhtml => StextFormat::Xhtml,
        OutputFormat::StextXml => StextFormat::Xml,
        OutputFormat::StextJson => StextFormat::Json,
        OutputFormat::Markdown => StextFormat::Markdown,
        OutputFormat::Csv => StextFormat::Csv,
        _ => return Err(OutputError::Unsupported("this format as text output")),
    };

    let stext = take_stext_options(format, options)?;
    let output_options = take_output_options(options, &stext, &context)?;
    let writer = TextWriter::new(sink.into_single()?, stext_format, output_options)?;
    Ok(Box::new(StructuredTextWriter {
        writer,
        stext,
        context,
        pages: 0,
    }))
}

/// Reads extraction options and applies format-appropriate defaults when not explicitly set.
fn take_stext_options(
    format: OutputFormat,
    options: &mut Options,
) -> Result<StextOptions, OutputError> {
    let has = |options: &Options, name: &str| options.get(name).is_some();
    let explicit_images = has(options, "preserve-images");
    let explicit_para = has(options, "paragraph-break");
    let explicit_dehyphen = has(options, "dehyphenate");
    let explicit_styles = has(options, "collect-styles");
    let explicit_clip = has(options, "clip");
    let explicit_tables = has(options, "table-hunt");

    let mut stext = StextOptions::take(options)?;
    match format {
        OutputFormat::Xhtml | OutputFormat::Markdown => {
            if !explicit_images {
                stext.preserve_images = true;
            }
            if !explicit_para {
                stext.paragraph_break = true;
            }
            if !explicit_dehyphen {
                stext.dehyphenate = true;
            }
            if !explicit_styles {
                stext.collect_styles = true;
            }
            if !explicit_clip {
                stext.clip = true;
            }
            if !explicit_tables {
                stext.table_hunt = true;
            }
        }
        OutputFormat::Html => {
            if !explicit_images {
                stext.preserve_images = true;
            }
            if !explicit_styles {
                stext.collect_styles = true;
            }
            if !explicit_clip {
                stext.clip = true;
            }
        }
        OutputFormat::Csv => {
            if !explicit_tables {
                stext.table_hunt = true;
            }
            if !explicit_dehyphen {
                stext.dehyphenate = true;
            }
            if !explicit_clip {
                stext.clip = true;
            }
        }
        _ => {}
    }
    Ok(stext)
}

fn take_output_options(
    options: &mut Options,
    stext: &StextOptions,
    context: &Context,
) -> Result<OutputOptions, OutputError> {
    let image_choices = [
        ("embed", ImageOutput::Embed),
        ("describe", ImageOutput::Describe),
    ];
    let images =
        take_choice(options, "images", &image_choices, "embed or describe")?.unwrap_or_default();
    let scale = match options.take_number("scale")? {
        Some(value) if value <= 0.0 => {
            return Err(invalid("scale", value.to_string(), "a positive number"));
        }
        Some(value) => value as f32,
        None => 1.0,
    };
    Ok(OutputOptions {
        images,
        image_limit: context.limits.max_bitmap,
        scale,
        tuning: stext.tuning,
    })
}

/// Streams pages through `rupdf-stext`'s [`TextWriter`].
struct StructuredTextWriter {
    writer: TextWriter<Box<dyn Write + Send>>,
    stext: StextOptions,
    context: Context,
    pages: usize,
}

impl PageWriter for StructuredTextWriter {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let extracted = TextPage::from_display_list(page, &self.stext, &self.context.cancel)?;
        for warning in extracted.warnings() {
            self.context.diagnostics.warn(warning);
        }
        self.pages += 1;
        self.writer.write_page(&extracted, self.pages)?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<(), OutputError> {
        self.writer.finish()?;
        Ok(())
    }
}

/// Writes every drawing event as deterministic XML.
struct TraceWriter {
    out: Box<dyn Write + Send>,
    context: Context,
    pages: usize,
}

impl PageWriter for TraceWriter {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        self.pages += 1;
        let bounds = page.bounds();
        let mediabox = if bounds.is_infinite() {
            "infinite".to_owned()
        } else {
            format!(
                "{} {} {} {}",
                format_real_f32(bounds.x0),
                format_real_f32(bounds.y0),
                format_real_f32(bounds.x1),
                format_real_f32(bounds.y1),
            )
        };
        writeln!(
            self.out,
            "<page number=\"{}\" mediabox=\"{mediabox}\">",
            self.pages
        )?;
        let mut device = TraceDevice::new(&mut self.out);
        let replay = ReplayOptions {
            cancel: self.context.cancel.clone(),
            ..ReplayOptions::default()
        };
        page.replay(&mut device, &replay)?;
        device.finish()?;
        self.out.write_all(b"</page>\n")?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        self.out.write_all(b"</document>\n")?;
        self.out.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::xml::Document;
    use rupdf_core::{Matrix, Path, Point, Rect};
    use rupdf_display::{Event, FillRule, Paint, StrokeStyle, Text, TextFont, TextSpan};
    use rupdf_font::WritingMode;

    use super::*;
    use crate::webfont::tests::proportional;
    use crate::{WriterOptions, create_writer};

    fn line_span(font: &rupdf_font::Font, text: &str, x: f32, y: f32, size: f32) -> TextSpan {
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::scale(size, -size),
            WritingMode::Horizontal,
        );
        let mut cursor = x;
        for ch in text.chars() {
            let id = font.glyph_for_char(ch);
            let adv = id.map_or(0.6, |g| font.advance(g, WritingMode::Horizontal));
            let mut buf = [0; 4];
            span.push(
                id,
                Point::new(cursor, y),
                adv,
                u32::from(ch),
                ch.encode_utf8(&mut buf),
            );
            cursor += adv * size;
        }
        span
    }

    fn text_page(lines: &[(&str, f32, f32, f32)]) -> DisplayList {
        let font = proportional(
            "TestSans",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.,-",
        );
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 300.0));
        for &(content, x, y, size) in lines {
            let text = Text {
                spans: vec![line_span(&font, content, x, y, size)],
            };
            builder.push(Event::FillText {
                text: Arc::new(text),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        builder.finish()
    }

    fn ruled_table_page() -> DisplayList {
        let font = proportional("TestSans", 1000.0, " ABab0123456789");
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 300.0, 200.0));
        let style = Arc::new(StrokeStyle {
            width: 1.0,
            ..StrokeStyle::default()
        });
        // 2x2 grid: x = 20, 120, 220; y = 20, 50, 80.
        for &y in &[20.0, 50.0, 80.0] {
            let mut path = Path::new();
            path.move_to(Point::new(20.0, y));
            path.line_to(Point::new(220.0, y));
            builder.push(Event::StrokePath {
                path: Arc::new(path),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &x in &[20.0, 120.0, 220.0] {
            let mut path = Path::new();
            path.move_to(Point::new(x, 20.0));
            path.line_to(Point::new(x, 80.0));
            builder.push(Event::StrokePath {
                path: Arc::new(path),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &(content, x, y) in &[
            ("A", 30.0, 40.0),
            ("B", 130.0, 40.0),
            ("12", 30.0, 70.0),
            ("34", 130.0, 70.0),
        ] {
            let text = Text {
                spans: vec![line_span(&font, content, x, y, 12.0)],
            };
            builder.push(Event::FillText {
                text: Arc::new(text),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        builder.finish()
    }

    fn run(format: OutputFormat, options: &str, pages: &[DisplayList]) -> String {
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::parse(options).expect("valid options");
        let mut writer = create_writer(format, options, sink).expect("writer");
        for page in pages {
            writer.add_page(page).expect("page");
        }
        writer.finish().expect("finish");
        String::from_utf8(buffer.take()).expect("UTF-8 output")
    }

    #[test]
    fn text_and_flat_text_write_all_pages() {
        let p1 = text_page(&[
            ("Hello world", 20.0, 40.0, 12.0),
            ("Second line", 20.0, 60.0, 12.0),
        ]);
        let p2 = text_page(&[("Page two", 20.0, 40.0, 12.0)]);

        let plain = run(OutputFormat::Text, "", &[p1.clone(), p2.clone()]);
        assert!(plain.contains("Hello world"), "{plain:?}");
        assert!(
            plain.contains('\x0c'),
            "pages separated by form feed: {plain:?}"
        );
        assert!(plain.contains("Page two"), "{plain:?}");

        let flat_format = run(OutputFormat::FlatText, "", &[p1.clone(), p2.clone()]);
        let flat_option = run(OutputFormat::Text, "flat=yes", &[p1, p2]);
        assert_eq!(flat_format, flat_option);
        assert!(
            flat_format.contains("Hello world Second line"),
            "{flat_format:?}"
        );
        assert_eq!(flat_format.lines().count(), 2);
    }

    #[test]
    fn markup_and_structured_formats_are_well_formed() {
        let page = text_page(&[("Title", 20.0, 40.0, 24.0), ("Body text", 20.0, 80.0, 12.0)]);

        let html = run(OutputFormat::Html, "", std::slice::from_ref(&page));
        assert!(html.starts_with("<!DOCTYPE html>") && html.contains("Title"));

        let xhtml = run(OutputFormat::Xhtml, "", std::slice::from_ref(&page));
        assert!(Document::parse(xhtml.as_bytes()).is_ok(), "{xhtml}");
        assert!(xhtml.contains("Body text"));

        let xml = run(OutputFormat::StextXml, "", std::slice::from_ref(&page));
        assert!(Document::parse(xml.as_bytes()).is_ok(), "{xml}");
        assert!(xml.contains("id=\"page1\""));

        let json = run(
            OutputFormat::StextJson,
            "scale=2",
            std::slice::from_ref(&page),
        );
        assert!(json.starts_with("{\"pages\":[") && json.contains("\"Title\""));

        let md = run(OutputFormat::Markdown, "", std::slice::from_ref(&page));
        assert!(md.contains("Title") && md.contains("Body text"), "{md:?}");
    }

    #[test]
    fn csv_extracts_tables_by_default() {
        let page = ruled_table_page();
        let csv = run(OutputFormat::Csv, "", &[page]);
        assert_eq!(csv, "A,B\r\n12,34\r\n");
    }

    #[test]
    fn trace_writes_deterministic_xml() {
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 100.0, 50.0));
        let mut path = Path::new();
        path.rect(Rect::new(5.0, 5.0, 20.0, 20.0));
        builder.push(Event::FillPath {
            path: Arc::new(path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(1.0, 0.0, 0.0),
        });
        let page = builder.finish();
        let first = run(OutputFormat::Trace, "", std::slice::from_ref(&page));
        let second = run(OutputFormat::Trace, "", std::slice::from_ref(&page));
        assert_eq!(first, second);
        let parsed = Document::parse(first.as_bytes()).expect("valid XML");
        assert_eq!(parsed.root().map(|node| node.name()), Some("document"));
        assert!(first.contains("<fill_path"));
        assert!(first.contains("mediabox=\"0 0 100 50\""));
    }

    #[test]
    fn invalid_text_options_fail() {
        for bad in ["scale=0", "scale=-1", "images=invalid"] {
            let (sink, _) = Sink::memory();
            let options = WriterOptions::parse(bad).expect("valid syntax");
            let result = create_writer(OutputFormat::Html, options, sink);
            assert!(matches!(result, Err(OutputError::Option(_))), "{bad}");
        }
    }
}
