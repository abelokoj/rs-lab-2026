//! Integration unit tests for the `rupdf` umbrella facade.

use std::sync::Arc;
use std::thread;

use rupdf_core::archive::MemoryArchive;
use rupdf_core::{CancelToken, DocumentFormat, IntRect, Limits, Matrix, Path, Point, Rect};
use rupdf_display::{
    DisplayList, Event, FillRule, Layout, MetadataKey, PageOptions, PagedDocument, Paint,
    StructureRole, Text, TextFont, TextSpan,
};
use rupdf_font::{Font, FontLibrary, ShapeOptions, WritingMode, shape};
use rupdf_output::{OutputFormat, WriterOptions, ZipMethod, ZipWriter};
use rupdf_pdf::content::{PageChange, TransitionStyle};
use rupdf_pdf::interactive::{AnnotationEdit, AnnotationKind, Appearances};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{
    Dict, Edit, EncryptionChange, EncryptionMethod, EncryptionSettings, File as PdfFile, Object,
    Permissions, WriteOptions,
};
use rupdf_pdf::writer::{Conformance, PdfALevel, PdfWriteOptions, PdfWriter};
use rupdf_render::{AlphaChannel, Background, RenderOptions, Renderer, SvgGlyphs};
use rupdf_stext::{SearchOptions, StextOptions};

use crate::{
    CompareMode, CompareOptions, Document, Error, OpenOptions, ReflowMode, ReflowOptions,
    RenderConfig, Sink, SvgGlyphRenderer, compare_documents, convert_document,
    convert_document_to_pdf, create_writer, reflow_document, reflow_document_with, validate_pdf,
    validate_pdf_detailed,
};

/// Builds a self-contained ASCII `TrueType` font with solid square contours so tests never depend
/// on system fonts and produce visible pixels when rasterized.
fn test_font() -> Font {
    let chars: Vec<char> = (' '..='~').collect();
    let count = u16::try_from(chars.len() + 1).expect("ASCII count fits u16");
    let words = |vals: &[i16]| -> Vec<u8> { vals.iter().flat_map(|v| v.to_be_bytes()).collect() };

    let square = words(&[
        1, 60, 0, 520, 680, 3, 0, // single contour, 4 points
        0x0101, 0x0101, // all on-curve
        60, 0, 460, 0, 0, 680, 0, -680,
    ]);
    let mut glyf = Vec::new();
    let mut loca = vec![0_u8; 8]; // glyph 0 (.notdef) empty
    for ch in &chars {
        if *ch == ' ' {
            // Space has no outline.
            loca.extend((glyf.len() as u32).to_be_bytes());
        } else {
            glyf.extend_from_slice(&square);
            glyf.resize(glyf.len().next_multiple_of(4), 0);
            loca.extend((glyf.len() as u32).to_be_bytes());
        }
    }

    let mut head = vec![0_u8; 54];
    head[..4].copy_from_slice(&[0, 1, 0, 0]);
    head[12..16].copy_from_slice(&0x5F0F_3CF5_u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    head[36..44].copy_from_slice(&words(&[0, -200, 600, 800]));
    head[51] = 1; // 32-bit loca

    let mut hhea = vec![0_u8; 36];
    hhea[..8].copy_from_slice(&words(&[1, 0, 800, -200]));
    hhea[34..36].copy_from_slice(&count.to_be_bytes());

    let mut hmtx = Vec::with_capacity(usize::from(count) * 4);
    for _ in 0..count {
        hmtx.extend(600_u16.to_be_bytes());
        hmtx.extend(60_i16.to_be_bytes());
    }

    let mut maxp = vec![0_u8; 32];
    maxp[..4].copy_from_slice(&[0, 1, 0, 0]);
    maxp[4..6].copy_from_slice(&count.to_be_bytes());
    maxp[7] = 4;
    maxp[9] = 1;
    maxp[15] = 2;

    // Format 12 cmap for ASCII range 0x20..=0x7E -> glyph IDs 1..=95.
    let mut cmap = Vec::new();
    for v in [0_u16, 1, 3, 10, 0, 12, 12, 0] {
        cmap.extend(v.to_be_bytes());
    }
    for v in [16 + 12_u32, 0, 1, 0x20, 0x7E, 1] {
        cmap.extend(v.to_be_bytes());
    }

    let name_bytes: Vec<u8> = "FacadeTest"
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    let nlen = u16::try_from(name_bytes.len()).expect("short name");
    let mut name = Vec::new();
    for v in [
        0_u16, 2, 30, 3, 1, 0x409, 1, nlen, 0, 3, 1, 0x409, 6, nlen, 0,
    ] {
        name.extend(v.to_be_bytes());
    }
    name.extend(name_bytes);

    let tables: [(&[u8; 4], Vec<u8>); 8] = [
        (b"cmap", cmap),
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
        (b"name", name),
    ];

    let mut sfnt = vec![0_u8, 1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0];
    let mut offset = 12 + tables.len() * 16;
    for (tag, data) in &tables {
        sfnt.extend_from_slice(*tag);
        sfnt.extend_from_slice(&[0; 4]);
        sfnt.extend_from_slice(&(offset as u32).to_be_bytes());
        sfnt.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        sfnt.extend_from_slice(data);
        sfnt.resize(sfnt.len().next_multiple_of(4), 0);
    }

    Font::from_bytes(Arc::from(sfnt), 0).expect("valid test TrueType font")
}

fn test_open_options() -> OpenOptions {
    let library = FontLibrary::new();
    library.add(test_font());
    OpenOptions::new().with_fonts(Arc::new(library))
}

/// Wraps `payload` in a valid RFC 1952 gzip frame using a single stored DEFLATE block.
fn gzip_stored(name: Option<&str>, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= usize::from(u16::MAX), "test payload small");
    let flags = if name.is_some() { 0x08_u8 } else { 0x00_u8 };
    let mut out = vec![0x1F, 0x8B, 0x08, flags, 0, 0, 0, 0, 0, 0x03];
    if let Some(name) = name {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    let len = u16::try_from(payload.len()).expect("fits u16");
    out.push(0x01); // BFINAL=1, BTYPE=00 (stored)
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&[0; 4]); // CRC ignored by gunzip
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out
}

/// Creates a minimal multi-page PDF with real embedded `TrueType` text and colored shapes.
fn build_pdf_bytes(pages: &[(&str, [f32; 3])]) -> Vec<u8> {
    let font = test_font();
    let mut opts = PdfWriteOptions::default();
    opts.deterministic = true;
    opts.metadata.title = Some("RuPDF Facade Sample".to_owned());
    opts.metadata.author = Some("RuPDF Tests".to_owned());
    let mut writer = PdfWriter::to_vec(opts).expect("pdf writer starts");
    for (label, rgb) in pages {
        let bounds = Rect::new(0.0, 0.0, 240.0, 140.0);
        let mut list = DisplayList::builder(bounds);
        let mut rect = Path::new();
        rect.rect(Rect::new(16.0, 16.0, 80.0, 46.0));
        list.push(Event::FillPath {
            path: Arc::new(rect),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(rgb[0], rgb[1], rgb[2]),
        });

        let shaped = shape(&font, label, &ShapeOptions::default());
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::new(14.0, 0.0, 0.0, -14.0, 0.0, 0.0),
            WritingMode::Horizontal,
        );
        let mut x = 20.0;
        for (i, sg) in shaped.iter().enumerate() {
            let end = shaped
                .get(i + 1)
                .map_or(label.len(), |next| next.cluster.max(sg.cluster));
            let slice = label.get(sg.cluster..end.min(label.len())).unwrap_or("");
            span.push(
                Some(sg.glyph),
                Point::new(x, 90.0),
                sg.x_advance,
                sg.glyph.0,
                slice,
            );
            x += sg.x_advance * 14.0;
        }
        list.push(Event::FillText {
            text: Arc::new(Text { spans: vec![span] }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        writer.add_page(&list.finish()).expect("pdf page written");
    }
    writer.finish().expect("pdf finished")
}

#[test]
fn opens_minimal_pdf_extracts_text_renders_bands_area_and_searches() {
    let bytes = build_pdf_bytes(&[
        ("Alpha theorem one", [0.85, 0.15, 0.15]),
        ("Beta lemma two", [0.15, 0.25, 0.85]),
    ]);
    let doc =
        Document::from_bytes(Arc::from(bytes), None, &test_open_options()).expect("PDF opens");

    assert_eq!(doc.format(), DocumentFormat::Pdf);
    assert!(!doc.needs_password());
    assert!(!doc.is_reflowable());
    assert_eq!(doc.permissions(), Permissions::ALL);
    assert_eq!(doc.page_count(), 2);
    assert!(doc.as_pdf().is_some());
    assert!(doc.pdf_file().is_some());
    assert_eq!(
        doc.metadata(MetadataKey::Title).as_deref(),
        Some("RuPDF Facade Sample")
    );
    assert!(doc.with_layout(&Layout::default()).is_none());

    let p0 = doc.page(0).expect("page 0");
    assert_eq!(p0.index(), 0);
    assert_eq!(p0.bounds(), Rect::new(0.0, 0.0, 240.0, 140.0));

    let text0 = p0.text(&StextOptions::default()).expect("text 0");
    let flat0 = text0.flatten(&rupdf_stext::FlattenOptions::default());
    assert!(
        flat0.as_str().contains("Alpha theorem one"),
        "extracted: {:?}",
        flat0.as_str()
    );

    // Parallel search across all pages.
    let hits = doc
        .search_all(["lemma"], &SearchOptions::default())
        .expect("search succeeds");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].page, 1);

    // Page-level search.
    let page_hits = p0
        .search(["Alpha"], &SearchOptions::default())
        .expect("page search");
    assert_eq!(page_hits.len(), 1);

    // Full render, banded render, and area render must match pixel-for-pixel.
    let cfg = RenderConfig::for_dpi(72.0);
    let full = p0.render(&cfg).expect("full render");
    assert_eq!((full.width(), full.height()), (240, 140));
    let mut rows_seen = 0_u32;
    p0.render_bands(&cfg, 40, |band| {
        rows_seen += band.height();
        let cropped = full.crop(band.area())?;
        assert!(cropped == band, "band mismatch at {:?}", band.area());
        Ok(())
    })
    .expect("banded render");
    assert_eq!(rows_seen, 140);

    let sub = p0
        .render_area(&cfg, IntRect::new(16, 16, 80, 46))
        .expect("area render");
    assert_eq!((sub.width(), sub.height()), (64, 30));
    let center = sub.pixel(40, 30).expect("center pixel");
    assert!(center[0] > 0.75 && center[1] < 0.25, "red box: {center:?}");

    // Out-of-range page error.
    assert!(matches!(
        doc.page(5),
        Err(Error::PageOutOfRange {
            index: 5,
            page_count: 2
        })
    ));
}

#[test]
fn opens_html_xhtml_svg_markdown_plaintext_cbz_and_gzip() {
    let opts = test_open_options();

    // HTML
    let html_doc = Document::from_bytes(
        Arc::from(
            &b"<!DOCTYPE html><html><body><h1>Heading</h1><p>Hello HTML</p></body></html>"[..],
        ),
        Some("sample.html"),
        &opts,
    )
    .expect("HTML opens");
    assert_eq!(html_doc.format(), DocumentFormat::Html);
    assert!(html_doc.is_reflowable());
    assert!(html_doc.page_count() >= 1);
    let html_text = html_doc
        .page(0)
        .expect("html page 0")
        .text(&StextOptions::default())
        .expect("html text");
    assert!(
        html_text
            .flatten(&rupdf_stext::FlattenOptions::default())
            .as_str()
            .contains("Hello HTML")
    );

    // XHTML
    let xhtml_bytes = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Hello XHTML</p></body></html>";
    let xhtml_doc = Document::from_bytes(Arc::from(&xhtml_bytes[..]), Some("page.xhtml"), &opts)
        .expect("XHTML opens");
    assert_eq!(xhtml_doc.format(), DocumentFormat::Xhtml);
    assert!(xhtml_doc.is_reflowable());
    let xhtml_text = xhtml_doc
        .page(0)
        .expect("xhtml page 0")
        .text(&StextOptions::default())
        .expect("xhtml text");
    assert!(
        xhtml_text
            .flatten(&rupdf_stext::FlattenOptions::default())
            .as_str()
            .contains("Hello XHTML")
    );

    // SVG (including a pixel-based Gaussian blur filter exercising SvgFilterRasterizer!)
    let svg_bytes = br##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="60">
        <defs><filter id="b"><feGaussianBlur stdDeviation="2"/></filter></defs>
        <rect x="10" y="10" width="40" height="30" fill="#0080ff" filter="url(#b)"/>
    </svg>"##;
    let svg_doc =
        Document::from_bytes(Arc::from(&svg_bytes[..]), Some("pic.svg"), &opts).expect("SVG opens");
    assert_eq!(svg_doc.format(), DocumentFormat::Svg);
    assert!(!svg_doc.is_reflowable());
    assert_eq!(svg_doc.page_count(), 1);
    let svg_pix = svg_doc
        .page(0)
        .expect("svg page")
        .render(&RenderConfig::for_dpi(96.0))
        .expect("svg renders");
    assert_eq!((svg_pix.width(), svg_pix.height()), (80, 60));

    // Markdown
    let md_doc = Document::from_bytes(
        Arc::from(&b"# Title\n\nParagraph with **Markdown** text.\n"[..]),
        Some("README.md"),
        &opts,
    )
    .expect("Markdown opens");
    assert_eq!(md_doc.format(), DocumentFormat::Markdown);
    assert!(md_doc.is_reflowable());
    let md_text = md_doc
        .page(0)
        .expect("md page")
        .text(&StextOptions::default())
        .expect("md text");
    assert!(
        md_text
            .flatten(&rupdf_stext::FlattenOptions::default())
            .as_str()
            .contains("Markdown")
    );

    // PlainText
    let txt_doc = Document::from_bytes_as(
        Arc::from(&b"Plain text line one\nPlain text line two\n"[..]),
        DocumentFormat::Text,
        &opts,
    )
    .expect("PlainText opens");
    assert_eq!(txt_doc.format(), DocumentFormat::Text);
    assert!(txt_doc.page_count() >= 1);

    // CBZ containing a tiny valid binary PPM image
    let mut zip = ZipWriter::new(Vec::new());
    let ppm = b"P6\n2 2\n255\n\xff\x00\x00\x00\xff\x00\x00\x00\xff\xff\xff\x00";
    zip.add("page01.ppm", ppm, ZipMethod::Stored)
        .expect("add ppm");
    let cbz_bytes = zip.finish().expect("finish zip");
    let cbz_doc =
        Document::from_bytes(Arc::from(cbz_bytes), Some("comic.cbz"), &opts).expect("CBZ opens");
    assert_eq!(cbz_doc.format(), DocumentFormat::Cbz);
    assert_eq!(cbz_doc.page_count(), 1);
    let cbz_pix = cbz_doc
        .page(0)
        .expect("cbz page")
        .render(&RenderConfig::for_dpi(72.0))
        .expect("cbz renders");
    assert!(cbz_pix.width() >= 2 && cbz_pix.height() >= 2);

    // Transparent gzip-wrapped PDF
    let pdf_bytes = build_pdf_bytes(&[("Compressed PDF", [0.1, 0.7, 0.2])]);
    let gz_pdf = gzip_stored(Some("sample.pdf"), &pdf_bytes);
    let unpacked_pdf = Document::from_bytes(Arc::from(gz_pdf), Some("sample.pdf.gz"), &opts)
        .expect("gzipped PDF opens");
    assert_eq!(unpacked_pdf.format(), DocumentFormat::Pdf);
    assert_eq!(unpacked_pdf.page_count(), 1);

    // Transparent gzip-wrapped Markdown without stored FNAME (uses outer hint)
    let gz_md = gzip_stored(None, b"# Wrapped\n\nGzipped markdown body.\n");
    let unpacked_md = Document::from_bytes(Arc::from(gz_md), Some("notes.md.gz"), &opts)
        .expect("gzipped Markdown opens");
    assert_eq!(unpacked_md.format(), DocumentFormat::Markdown);
    assert!(unpacked_md.page_count() >= 1);
}

#[test]
fn reflows_pdf_into_html_book_and_relayouts() {
    let bytes = build_pdf_bytes(&[
        ("First page reflowable paragraph", [0.2, 0.3, 0.4]),
        ("Second page reflowable paragraph", [0.4, 0.3, 0.2]),
    ]);
    let opts = test_open_options();
    let pdf_doc = Document::from_bytes(Arc::from(bytes), None, &opts).expect("PDF opens");

    let narrow = Layout {
        width: 180.0,
        height: 240.0,
        font_size: 12.0,
        user_css: String::new(),
        document_css: true,
    };
    let reflowed = reflow_document(&pdf_doc, &narrow, &opts).expect("reflow succeeds");
    assert!(reflowed.is_reflowable());
    assert!(reflowed.page_count() >= 2);
    let hits = reflowed
        .search_all(["Second page"], &SearchOptions::default())
        .expect("search reflowed");
    assert_eq!(hits.len(), 1);

    // Relayout to a larger viewport.
    let wide = Layout {
        width: 500.0,
        height: 700.0,
        font_size: 10.0,
        user_css: String::new(),
        document_css: true,
    };
    let relaid = reflowed.with_layout(&wide).expect("supports with_layout");
    assert_eq!(relaid.layout(), &wide);
    assert!(relaid.page_count() >= 1);

    // Continuous reflow merges pages into one flow.
    let continuous_opts = ReflowOptions {
        mode: ReflowMode::Continuous,
        ..ReflowOptions::default()
    };
    let merged =
        reflow_document_with(&pdf_doc, &wide, &opts, &continuous_opts).expect("continuous reflow");
    assert_eq!(merged.page_count(), 1);
    let text = merged
        .page(0)
        .expect("merged page 0")
        .text(&StextOptions::default())
        .expect("merged text");
    let flat = text.flatten(&rupdf_stext::FlattenOptions::default());
    assert!(flat.as_str().contains("First page") && flat.as_str().contains("Second page"));
}

#[test]
fn converts_html_to_pdf_and_pdf_to_png_svg_and_text() {
    let opts = test_open_options();
    let html_doc = Document::from_bytes(
        Arc::from(&b"<html><body><h1>Conversion</h1><p>HTML into PDF</p></body></html>"[..]),
        Some("conv.html"),
        &opts,
    )
    .expect("HTML opens");

    // HTML -> PDF through unified convert_document
    let (pdf_sink, pdf_buf) = Sink::memory();
    convert_document(
        &html_doc,
        OutputFormat::Pdf,
        WriterOptions::parse("deterministic=yes,title=Converted").expect("pdf writer opts"),
        pdf_sink,
        None,
    )
    .expect("HTML -> PDF");
    let generated_pdf_bytes = pdf_buf.take();
    assert!(generated_pdf_bytes.starts_with(b"%PDF-"));

    let generated_pdf =
        Document::from_bytes(Arc::from(generated_pdf_bytes), None, &opts).expect("reopens PDF");
    assert_eq!(generated_pdf.format(), DocumentFormat::Pdf);
    assert!(generated_pdf.page_count() >= 1);
    assert_eq!(
        generated_pdf.metadata(MetadataKey::Title).as_deref(),
        Some("Converted")
    );

    // PDF -> PNG
    let (png_sink, png_buf) = Sink::memory();
    convert_document(
        &generated_pdf,
        OutputFormat::Png,
        WriterOptions::parse("resolution=72").expect("png opts"),
        png_sink,
        Some(&[0]),
    )
    .expect("PDF -> PNG");
    let png_bytes = png_buf.take();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1A\n"));

    // PDF -> SVG
    let (svg_sink, svg_buf) = Sink::memory();
    convert_document(
        &generated_pdf,
        OutputFormat::Svg,
        WriterOptions::default(),
        svg_sink,
        Some(&[0]),
    )
    .expect("PDF -> SVG");
    let svg_text = String::from_utf8(svg_buf.take()).expect("UTF-8 SVG");
    assert!(svg_text.contains("<svg"));

    // PDF -> Text
    let (txt_sink, txt_buf) = Sink::memory();
    convert_document(
        &generated_pdf,
        OutputFormat::Text,
        WriterOptions::default(),
        txt_sink,
        None,
    )
    .expect("PDF -> Text");
    let txt = String::from_utf8(txt_buf.take()).expect("UTF-8 text");
    assert!(txt.contains("HTML into PDF"), "text was: {txt:?}");

    // Streaming unified create_writer for OutputFormat::Pdf
    let (stream_sink, stream_buf) = Sink::memory();
    let mut writer = create_writer(OutputFormat::Pdf, WriterOptions::default(), stream_sink)
        .expect("create PDF writer");
    let list = DisplayList::builder(Rect::new(0.0, 0.0, 100.0, 100.0)).finish();
    writer.add_page(&list).expect("add page");
    writer.finish().expect("finish PDF");
    assert!(stream_buf.take().starts_with(b"%PDF-"));
}

#[test]
fn compares_identical_and_differing_documents_in_parallel() {
    let opts = test_open_options();
    let pdf_a = Document::from_bytes(
        Arc::from(build_pdf_bytes(&[
            ("Shared line", [0.1, 0.2, 0.8]),
            ("Original second page", [0.8, 0.2, 0.1]),
        ])),
        None,
        &opts,
    )
    .expect("doc A");
    let pdf_b = Document::from_bytes(
        Arc::from(build_pdf_bytes(&[
            ("Shared line", [0.1, 0.2, 0.8]),
            ("Changed second page", [0.1, 0.8, 0.1]),
        ])),
        None,
        &opts,
    )
    .expect("doc B");

    let cmp_opts = CompareOptions {
        dpi: 72.0,
        generate_diff_images: true,
        ..CompareOptions::default()
    };

    let same = compare_documents(&pdf_a, &pdf_a, &cmp_opts).expect("self compare");
    assert!(same.is_equal());
    assert!(same.differing_pages().is_empty());

    let diff = compare_documents(&pdf_a, &pdf_b, &cmp_opts).expect("diff compare");
    assert!(!diff.is_equal());
    assert_eq!(diff.differing_pages(), vec![1]);
    assert!(diff.pages[0].is_equal());
    assert!(!diff.pages[1].is_equal());

    let text_diff = diff.pages[1].text.as_ref().expect("text diff");
    assert!(!text_diff.equal);
    assert_eq!(text_diff.added_lines, 1);
    assert_eq!(text_diff.removed_lines, 1);

    let visual_diff = diff.pages[1].visual.as_ref().expect("visual diff");
    assert!(!visual_diff.equal);
    assert!(visual_diff.differing_pixels > 0);
    assert!(!visual_diff.regions.is_empty());
    assert!(visual_diff.diff_pixmap.is_some());

    // Text-only comparison mode.
    let text_only = CompareOptions {
        mode: CompareMode::TextOnly,
        ..CompareOptions::default()
    };
    let text_report = compare_documents(&pdf_a, &pdf_b, &text_only).expect("text only");
    assert!(text_report.pages[0].visual.is_none());
    assert_eq!(text_report.differing_pages(), vec![1]);
}

#[test]
fn validates_pdf_and_pdfa_and_detects_non_pdf_and_damage() {
    let opts = test_open_options();
    let source = Document::from_bytes(
        Arc::from(build_pdf_bytes(&[("Archival text", [0.1, 0.1, 0.1])])),
        None,
        &opts,
    )
    .expect("source PDF");

    // Convert to PDF/A-2b and validate.
    let (sink, buf) = Sink::memory();
    let mut pdfa_opts = PdfWriteOptions::default();
    pdfa_opts.conformance = Some(Conformance::pdf_a(PdfALevel::A2b));
    pdfa_opts.deterministic = true;
    convert_document_to_pdf(&source, pdfa_opts, sink, None).expect("writes PDF/A-2b");

    let pdfa_doc = Document::from_bytes(Arc::from(buf.take()), None, &opts).expect("opens PDF/A");
    let report =
        validate_pdf(&pdfa_doc, Conformance::pdf_a(PdfALevel::A2b)).expect("validates PDF/A");
    assert!(report.is_conformant(), "violations: {report}");

    // Damaged PDF triggers structural violations in validate_pdf_detailed.
    let broken = b"%PDF-1.4 1 0 obj<</Pages 2 0 R>>endobj \
        2 0 obj<</Type/Pages/Count 9/Kids[3 0 R]>>endobj \
        3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 50 50]>>endobj \
        trailer<</Root 1 0 R>>";
    let broken_doc = Document::from_bytes(Arc::from(&broken[..]), None, &opts).expect("repairs");
    let detailed = validate_pdf_detailed(&broken_doc, Conformance::default()).expect("detailed");
    assert!(!detailed.is_valid());
    assert!(!detailed.syntax.problems.is_empty());

    // Non-PDF returns Error::NotPdf.
    let html_doc = Document::from_bytes(Arc::from(&b"<p>Not PDF</p>"[..]), Some("a.html"), &opts)
        .expect("HTML");
    assert!(matches!(
        validate_pdf(&html_doc, Conformance::default()),
        Err(Error::NotPdf)
    ));
}

#[test]
fn handles_encrypted_pdf_locking_authentication_and_edits() {
    let opts = test_open_options();
    let plain = Document::from_bytes(
        Arc::from(build_pdf_bytes(&[("Secret", [0.3, 0.3, 0.3])])),
        None,
        &opts,
    )
    .expect("plain PDF");

    // Encrypt with user + owner passwords and restricted permissions.
    let enc = EncryptionSettings {
        method: EncryptionMethod::Aes256,
        user_password: "user-pass".to_owned(),
        owner_password: "owner-pass".to_owned(),
        permissions: Permissions::PRINT,
        ..EncryptionSettings::default()
    };
    let save_opts = WriteOptions {
        encryption: EncryptionChange::Set(enc),
        deterministic: true,
        ..WriteOptions::default()
    };
    let encrypted_bytes = plain.save_pdf(&save_opts).expect("saves encrypted PDF");

    // Opening without password produces a locked Document.
    let mut locked =
        Document::from_bytes(Arc::from(encrypted_bytes.clone()), None, &opts).expect("locked");
    assert!(locked.needs_password());
    assert_eq!(locked.permissions(), Permissions::NONE);
    assert!(matches!(locked.page(0), Err(Error::PasswordRequired)));

    // Wrong password leaves it locked and returns Ok(false).
    assert!(!locked.authenticate("wrong").expect("auth attempt"));
    assert!(locked.needs_password());

    // User password unlocks with restricted permissions.
    assert!(locked.authenticate("user-pass").expect("user auth"));
    assert!(!locked.needs_password());
    assert_eq!(locked.page_count(), 1);
    assert!(locked.permissions().allows(Permissions::PRINT));
    assert!(!locked.permissions().allows(Permissions::MODIFY));

    // Owner password upgrades permissions to ALL.
    let owner_doc = locked.authenticated("owner-pass").expect("owner auth");
    assert_eq!(owner_doc.permissions(), Permissions::ALL);

    // Passing wrong password in OpenOptions fails immediately with WrongPassword.
    let bad_opts = opts.clone().with_password("nope");
    assert!(matches!(
        Document::from_bytes(Arc::from(encrypted_bytes), None, &bad_opts),
        Err(Error::WrongPassword)
    ));
}

#[test]
fn pdf_edits_annotations_transitions_and_page_change_work() {
    let opts = test_open_options();
    let mut edit = Edit::new(&PdfFile::empty());
    let mut page_dict = Dict::new();
    page_dict.set(
        "MediaBox",
        vec![
            Object::Int(0),
            Object::Int(0),
            Object::Int(200),
            Object::Int(200),
        ],
    );
    let mut trans = Dict::new();
    trans.set("S", Object::name("Fade"));
    trans.set("D", Object::from(1.5_f64));
    page_dict.set("Trans", trans);
    edit.insert_page(0, page_dict).expect("insert page");
    let base_file = edit.commit();

    let base_doc = Document::from_pdf_file(base_file, &opts);
    let p0 = base_doc.page(0).expect("page 0");
    assert_eq!(
        p0.transition().expect("transition").map(|t| t.style),
        Some(TransitionStyle::Fade)
    );
    assert!(p0.annotations().expect("empty annots").is_empty());

    // Add a text annotation via Edit and attach new snapshot with with_pdf_file.
    let mut edit2 = Edit::new(base_doc.pdf_file().expect("pdf file"));
    let mut loader_opts = LoaderOptions::default();
    loader_opts.fonts = Arc::new(FontLibrary::new());
    let mut looks = Appearances::new(loader_opts);
    AnnotationEdit::create(
        &mut edit2,
        0,
        AnnotationKind::Text,
        Rect::new(20.0, 20.0, 44.0, 44.0),
    )
    .and_then(|mut a| {
        a.set_contents("Review note");
        a.finish(&mut looks)
    })
    .expect("create annotation");
    looks.finish(&mut edit2).expect("finish appearances");

    let updated = base_doc
        .with_pdf_file(edit2.commit())
        .expect("with_pdf_file");
    let updated_p0 = updated.page(0).expect("updated page 0");
    assert_eq!(updated_p0.annotations().expect("annots").len(), 1);
    let change = updated_p0
        .page_change_since(&base_doc, &PageOptions::default())
        .expect("page change");
    assert_ne!(change, PageChange::None);
}

#[test]
fn svg_glyph_renderer_hook_draws_opentype_svg_glyphs() {
    let font = test_font();
    let hook = SvgGlyphRenderer::new(Limits::default());
    let svg_doc = b"<svg xmlns='http://www.w3.org/2000/svg'>\
        <rect id='glyph1' width='600' height='600' fill='#ff0000'/></svg>";
    let glyph = font.glyph_for_char('A').expect("A glyph");
    // Construct an SVG doc whose element ID matches `glyph{id}` for 'A'.
    let dynamic = format!(
        "<svg xmlns='http://www.w3.org/2000/svg'>\
         <rect id='glyph{}' width='600' height='600' fill='#ff0000'/></svg>",
        glyph.0
    );
    let drawn = hook.draw(&font, glyph, dynamic.as_bytes());
    assert!(drawn.is_some());
    assert!(
        hook.draw(&font, rupdf_font::GlyphId(9999), svg_doc)
            .is_none()
    );

    // Also verify wiring into RenderOptions directly.
    let mut ropts = RenderOptions::default();
    ropts.svg_glyphs = Some(Arc::new(hook));
    ropts.alpha = AlphaChannel::None;
    ropts.background = Background::Paper;
    let empty = DisplayList::builder(Rect::new(0.0, 0.0, 10.0, 10.0)).finish();
    let pix = Renderer::new(ropts).render(&empty).expect("renders");
    assert_eq!((pix.width(), pix.height()), (10, 10));
}

#[test]
fn document_and_page_are_safely_shared_across_threads() {
    let bytes = build_pdf_bytes(&[
        ("Thread page zero", [0.2, 0.4, 0.6]),
        ("Thread page one", [0.6, 0.4, 0.2]),
    ]);
    let doc = Document::from_bytes(Arc::from(bytes), None, &test_open_options()).expect("opens");
    let baseline = doc
        .page(0)
        .expect("page 0")
        .render(&RenderConfig::for_dpi(72.0))
        .expect("baseline")
        .digest();

    thread::scope(|scope| {
        for worker in 0..4 {
            let shared = doc.clone();
            scope.spawn(move || {
                let page = shared.page(worker % 2).expect("page");
                let pix = page
                    .render(&RenderConfig::for_dpi(72.0))
                    .expect("threaded render");
                if worker % 2 == 0 {
                    assert_eq!(pix.digest(), baseline);
                }
                let hits = shared
                    .search_all(["Thread"], &SearchOptions::default())
                    .expect("threaded search");
                assert_eq!(hits.len(), 2);
            });
        }
    });

    // Verify cancellation stops search cleanly.
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        doc.search_all_with(
            ["Thread"],
            &SearchOptions::default(),
            &StextOptions::default(),
            &cancel,
        ),
        Err(Error::Cancelled)
    ));
}

#[test]
fn html_uses_explicit_memory_archive_resources() {
    let mut resources = MemoryArchive::new();
    resources.insert("theme.css", b"p { color: #ff0000 }".to_vec());
    let opts = test_open_options().with_resources(Arc::new(resources));
    let html = b"<!DOCTYPE html><html><head><link rel=\"stylesheet\" href=\"theme.css\"/></head>\
        <body><p>Styled</p></body></html>";
    let doc = Document::from_bytes(Arc::from(&html[..]), Some("index.html"), &opts).expect("opens");
    assert_eq!(doc.format(), DocumentFormat::Html);
    assert_eq!(doc.page_count(), 1);
    // Also verify Document implements PagedDocument directly.
    let paged: &dyn PagedDocument = &doc;
    assert_eq!(paged.format(), DocumentFormat::Html);
    let list = paged
        .display_list(0, &PageOptions::default())
        .expect("display list");
    assert!(!list.is_empty());
    let _ = StructureRole::Paragraph;
}

#[test]
fn search_index_filters_pages_and_matches_unindexed_search() {
    let bytes = build_pdf_bytes(&[
        ("First chapter introduction", [0.2, 0.2, 0.2]),
        ("Second chapter astrophysics equation", [0.3, 0.3, 0.3]),
        ("Third chapter conclusion", [0.4, 0.4, 0.4]),
        ("Fourth chapter astrophysics appendix", [0.5, 0.5, 0.5]),
    ]);
    let doc = Document::from_bytes(Arc::from(bytes), None, &test_open_options()).expect("opens");
    let index = doc.build_search_index().expect("builds search index");
    assert_eq!(index.len(), 4);

    let search_opts = SearchOptions::default();
    let searcher =
        rupdf_stext::Searcher::new(["astrophysics"], &search_opts).expect("valid searcher");
    assert!(!index.may_match(0, &searcher));
    assert!(index.may_match(1, &searcher));
    assert!(!index.may_match(2, &searcher));
    assert!(index.may_match(3, &searcher));

    let indexed_hits = doc
        .search_all_with_index("astrophysics", &search_opts, Some(&index))
        .expect("indexed search succeeds");
    let unindexed_hits = doc
        .search_all_with_index("astrophysics", &search_opts, None)
        .expect("unindexed search succeeds");
    assert_eq!(indexed_hits, unindexed_hits);
    assert_eq!(indexed_hits.len(), 2);
    assert_eq!(indexed_hits[0].0, 1);
    assert_eq!(indexed_hits[1].0, 3);
}

#[test]
fn convert_document_page_subset_remaps_internal_links_and_drops_outside_links() {
    use rupdf_core::Quad;
    use rupdf_display::{Destination, Link, LinkTarget};

    let font = test_font();
    let mut pdf_opts = PdfWriteOptions::default();
    pdf_opts.deterministic = true;
    let mut writer = PdfWriter::to_vec(pdf_opts).expect("pdf writer");
    for idx in 0..12_usize {
        let bounds = Rect::new(0.0, 0.0, 200.0, 120.0);
        let mut list = DisplayList::builder(bounds);
        let label = format!("Page {} JumpIn JumpOut", idx + 1);
        let shaped = shape(&font, &label, &ShapeOptions::default());
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::new(10.0, 0.0, 0.0, -10.0, 0.0, 0.0),
            WritingMode::Horizontal,
        );
        let mut x = 10.0;
        for (i, sg) in shaped.iter().enumerate() {
            let end = shaped
                .get(i + 1)
                .map_or(label.len(), |next| next.cluster.max(sg.cluster));
            let slice = label.get(sg.cluster..end.min(label.len())).unwrap_or("");
            span.push(
                Some(sg.glyph),
                Point::new(x, 50.0),
                sg.x_advance,
                sg.glyph.0,
                slice,
            );
            x += sg.x_advance * 10.0;
        }
        list.push(Event::FillText {
            text: Arc::new(Text { spans: vec![span] }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        let links = if idx == 4 {
            vec![
                Link {
                    areas: vec![Quad::from_rect(Rect::new(40.0, 35.0, 95.0, 60.0))],
                    target: LinkTarget::Internal(Destination::page_top(9)),
                    description: None,
                },
                Link {
                    areas: vec![Quad::from_rect(Rect::new(100.0, 35.0, 180.0, 60.0))],
                    target: LinkTarget::Internal(Destination::page_top(1)),
                    description: None,
                },
            ]
        } else {
            Vec::new()
        };
        writer
            .add_page_with(&list.finish(), &links)
            .expect("add page with links");
    }
    let pdf_bytes = writer.finish().expect("finish pdf");
    let doc = Document::from_bytes(Arc::from(pdf_bytes), None, &test_open_options()).expect("open");

    // Convert 1-based pages 5-10 (0-based 4..10) to single-file SVG:
    // link to source page 9 (1-based 10) -> `#page6`; link to source page 1 (1-based 2) -> dropped.
    let subset: Vec<usize> = (4..10).collect();
    let (svg_sink, svg_buf) = Sink::memory();
    convert_document(
        &doc,
        OutputFormat::Svg,
        WriterOptions::default(),
        svg_sink,
        Some(&subset),
    )
    .expect("convert subset to SVG");
    let svg = String::from_utf8(svg_buf.take()).expect("UTF-8 SVG");
    assert!(svg.contains("href=\"#page6\""), "{svg}");
    assert!(!svg.contains("href=\"#page2\""), "{svg}");
    assert!(!svg.contains("href=\"#page10\""), "{svg}");
}
