//! Deterministic bounded CI fuzz-smoke suite across all parser families.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rupdf_barcode::{
    BarcodeFormat, DecodeOptions as BarcodeDecodeOptions, EncodeOptions as BarcodeEncodeOptions,
    RotationMode, ScanEffort, decode_image as decode_barcode_image, decode_pixmap, encode_bytes,
};
use rupdf_codec::image::{
    AlphaMode, DecodeOptions as ImageDecodeOptions, ImageData, SampleModel, decode_dct,
    decode_image as decode_raster_image, decode_image_checked, detect as detect_image,
    info as image_info,
};
use rupdf_codec::{CcittParams, Filter, Predictor, apply_png_predictor, decode, decode_packbits};
use rupdf_color::{ColorParams, ColorSpace, Converter, IccProfile};
use rupdf_core::archive::{
    self, Archive, CabArchive, CfbArchive, RarArchive, SevenZArchive, TarArchive, ZipArchive,
};
use rupdf_core::xml::Document as XmlDocument;
use rupdf_core::{CancelToken, DocumentFormat, Limits, Rect};
use rupdf_display::{PageOptions, PagedDocument};
use rupdf_font::cmap::{CMap, NoCMaps};
use rupdf_font::type1::Type1Font;
use rupdf_font::{Font, FontLibrary, GlyphId, WritingMode};
use rupdf_js::{RefusingHost, Runtime};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::content::{Operation, OperationParser, write_operations};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{
    ContentParser, File as PdfFile, Lexer, OpenOptions as PdfOpenOptions, Parser, Token, check,
};
use rupdf_reflow::fixed::svg::{self, SvgOptions};
use rupdf_reflow::fixed::xps;
use rupdf_reflow::html::{self, Dom};
use rupdf_reflow::{OpenOptions as ReflowOpenOptions, books};

const DEFAULT_ITERATIONS: usize = 2_500;
const MAX_ITERATION_WALL: Duration = Duration::from_secs(5);
const MAX_INPUT_BYTES: usize = 32 * 1024;
const FILTER_LIMIT: usize = 128 * 1024;
const ARCHIVE_READ_LIMIT: usize = 128 * 1024;

/// Runs the deterministic bounded CI fuzz-smoke suite.
///
/// Supports `--iterations <N>` (default `2500`).
pub(crate) fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let _ = root;
    let iterations = parse_iterations(args)?;
    let summary = run_smoke(iterations, 0x5255_5044_4631_3500)?;
    println!(
        "fuzz-smoke: {} iterations across {} parser categories passed (0 panics, max {:.1}ms)",
        summary.iterations,
        Category::ALL.len(),
        summary.max_iteration.as_secs_f64() * 1000.0
    );
    Ok(())
}

fn parse_iterations(args: &[&str]) -> Result<usize, String> {
    match args {
        [] => Ok(DEFAULT_ITERATIONS),
        ["--iterations", value] => {
            let n: usize = value
                .parse()
                .map_err(|_| format!("'{value}' is not a valid iteration count"))?;
            if n == 0 {
                return Err("--iterations must be at least 1".to_owned());
            }
            Ok(n)
        }
        _ => Err("usage: rupdf-parity fuzz-smoke [--iterations N]".to_owned()),
    }
}

#[derive(Debug, Clone, Copy)]
struct SmokeSummary {
    iterations: usize,
    max_iteration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    PdfSyntax,
    PdfContent,
    PdfFilters,
    Images,
    FontsCmaps,
    IccColor,
    XmlHtmlCss,
    SvgXps,
    EbooksOffice,
    DjvuOfdChmLegacy,
    Archives,
    JsGuard,
    Barcodes,
}

impl Category {
    const ALL: [Self; 13] = [
        Self::PdfSyntax,
        Self::PdfContent,
        Self::PdfFilters,
        Self::Images,
        Self::FontsCmaps,
        Self::IccColor,
        Self::XmlHtmlCss,
        Self::SvgXps,
        Self::EbooksOffice,
        Self::DjvuOfdChmLegacy,
        Self::Archives,
        Self::JsGuard,
        Self::Barcodes,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::PdfSyntax => "pdf_syntax",
            Self::PdfContent => "pdf_content",
            Self::PdfFilters => "pdf_filters",
            Self::Images => "images",
            Self::FontsCmaps => "fonts_cmaps",
            Self::IccColor => "icc_color",
            Self::XmlHtmlCss => "xml_html_css",
            Self::SvgXps => "svg_xps",
            Self::EbooksOffice => "ebooks_office",
            Self::DjvuOfdChmLegacy => "djvu_ofd_chm_legacy",
            Self::Archives => "archives",
            Self::JsGuard => "js_guard",
            Self::Barcodes => "barcodes",
        }
    }
}

/// Deterministic `SplitMix64` PRNG.
#[derive(Clone, Copy)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    const fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    const fn index(&mut self, len: usize) -> usize {
        if len == 0 {
            0
        } else {
            (self.next_u64() as usize) % len
        }
    }
}

fn bounded_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_decoded_stream = 512 * 1024;
    limits.max_bitmap = 1024 * 1024;
    limits.max_cache = 1024 * 1024;
    limits.max_depth = 32;
    limits.max_function_samples = 64 * 1024;
    limits.max_script_steps = 15_000;
    limits.max_script_memory = 2 * 1024 * 1024;
    limits
}

fn run_smoke(iterations: usize, seed: u64) -> Result<SmokeSummary, String> {
    let seeds = build_seed_bank();
    let mut rng = SplitMix64::new(seed);
    let mut max_iteration = Duration::ZERO;
    let mut js_cases: Vec<(usize, Vec<u8>)> = Vec::new();

    for iter in 0..iterations {
        let category = Category::ALL[iter % Category::ALL.len()];
        let pool = seeds.for_category(category);
        let base = &pool[rng.index(pool.len())];
        let input = mutate(&mut rng, base);

        if category == Category::JsGuard {
            js_cases.push((iter, input));
            continue;
        }

        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| run_non_js(category, &input)));
        let elapsed = started.elapsed();
        max_iteration = max_iteration.max(elapsed);

        if outcome.is_err() {
            return Err(format!(
                "panic in category '{}' at iteration {iter} ({} bytes)",
                category.name(),
                input.len()
            ));
        }
        if elapsed >= MAX_ITERATION_WALL {
            return Err(format!(
                "timeout in category '{}' at iteration {iter}: {:.2}s >= {:.2}s",
                category.name(),
                elapsed.as_secs_f64(),
                MAX_ITERATION_WALL.as_secs_f64()
            ));
        }
    }

    if !js_cases.is_empty() {
        let js_max = run_js_batch(js_cases)?;
        max_iteration = max_iteration.max(js_max);
    }

    Ok(SmokeSummary {
        iterations,
        max_iteration,
    })
}

fn run_js_batch(cases: Vec<(usize, Vec<u8>)>) -> Result<Duration, String> {
    let handle = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || -> Result<Duration, String> {
            let limits = bounded_limits();
            let mut runtime = Runtime::new(&limits, RefusingHost)
                .map_err(|err| format!("failed to initialize JS runtime: {err}"))?;
            let mut max_elapsed = Duration::ZERO;

            for (iter, input) in cases {
                let source = String::from_utf8_lossy(&input);
                let started = Instant::now();
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    let _ = runtime.evaluate("fuzz_smoke", &source);
                }));
                let elapsed = started.elapsed();
                max_elapsed = max_elapsed.max(elapsed);

                if outcome.is_err() {
                    return Err(format!(
                        "panic in category 'js_guard' at iteration {iter} ({} bytes)",
                        input.len()
                    ));
                }
                if elapsed >= MAX_ITERATION_WALL {
                    return Err(format!(
                        "timeout in category 'js_guard' at iteration {iter}: {:.2}s >= {:.2}s",
                        elapsed.as_secs_f64(),
                        MAX_ITERATION_WALL.as_secs_f64()
                    ));
                }
            }
            Ok(max_elapsed)
        })
        .map_err(|err| format!("failed to spawn JS smoke thread: {err}"))?;

    handle
        .join()
        .map_err(|_| "JS smoke thread panicked unexpectedly".to_owned())?
}

fn run_non_js(category: Category, data: &[u8]) {
    let limits = bounded_limits();
    match category {
        Category::PdfSyntax => fuzz_pdf_syntax(data, limits),
        Category::PdfContent => fuzz_pdf_content(data, limits),
        Category::PdfFilters => fuzz_pdf_filters(data),
        Category::Images => fuzz_images(data, limits),
        Category::FontsCmaps => fuzz_fonts_cmaps(data),
        Category::IccColor => fuzz_icc_color(data),
        Category::XmlHtmlCss => fuzz_xml_html_css(data, limits),
        Category::SvgXps => fuzz_svg_xps(data, limits),
        Category::EbooksOffice => fuzz_ebooks_office(data, limits),
        Category::DjvuOfdChmLegacy => fuzz_djvu_ofd_chm_legacy(data, limits),
        Category::Archives => fuzz_archives(data),
        Category::Barcodes => fuzz_barcodes(data, limits),
        Category::JsGuard => {}
    }
}

fn fuzz_pdf_syntax(data: &[u8], limits: Limits) {
    let mut lexer = Lexer::new(data, 0);
    for _ in 0..512 {
        if matches!(lexer.next_token(), Token::Eof) {
            break;
        }
    }
    let mut parser = Parser::new(data, 0, limits.max_depth);
    for _ in 0..64 {
        if parser.parse_object().is_none() {
            break;
        }
    }
    let opts = PdfOpenOptions {
        limits,
        ..PdfOpenOptions::default()
    };
    if let Ok(file) = PdfFile::open(Arc::from(data), &opts) {
        let _ = check(&file);
        let _ = file.page_count();
        let _ = file.page(0);
        for id in file.object_ids().into_iter().take(8) {
            let obj = file.object(id);
            if let Some(stream) = obj.as_stream() {
                let _ = file.stream_bytes(stream);
            }
        }
    }
}

fn fuzz_pdf_content(data: &[u8], limits: Limits) {
    for _ in ContentParser::new(data, limits.max_depth).take(512) {}
    let ops: Vec<Operation> = OperationParser::new(data, limits.max_depth)
        .take(512)
        .collect();
    let _ = write_operations(&ops);

    let header = format!(
        "%PDF-1.7\n\
         1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
         2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >> endobj\n\
         3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n\
         4 0 obj << /Length {} >>\nstream\n",
        data.len()
    );
    let mut pdf = Vec::with_capacity(header.len() + data.len() + 96);
    pdf.extend_from_slice(header.as_bytes());
    pdf.extend_from_slice(data);
    pdf.extend_from_slice(
        b"\nendstream\nendobj\ntrailer << /Root 1 0 R /Size 5 >>\nstartxref\n0\n%%EOF\n",
    );
    let opts = PdfOpenOptions {
        limits,
        ..PdfOpenOptions::default()
    };
    if let Ok(file) = PdfFile::open(Arc::from(pdf), &opts) {
        let mut loader = LoaderOptions::default();
        loader.fonts = Arc::new(FontLibrary::new());
        loader.cmaps = Arc::new(NoCMaps);
        let doc = PdfDocument::new(file, loader);
        let _ = doc.display_list(0, &PageOptions::default());
    }
}

fn fuzz_pdf_filters(data: &[u8]) {
    let tag = data.first().copied().unwrap_or(0);
    let payload = data.get(1..).unwrap_or(data);
    let predictor = Predictor {
        kind: match tag & 0x07 {
            0 => 1,
            1 => 2,
            2 => 10,
            3 => 11,
            4 => 12,
            5 => 13,
            6 => 14,
            _ => 15,
        },
        colors: u32::from((tag >> 3) & 0x03) + 1,
        bits_per_component: match (tag >> 5) & 0x03 {
            0 => 1,
            1 => 4,
            2 => 8,
            _ => 16,
        },
        columns: u32::from(tag).clamp(1, 128),
    };

    let _ = decode(payload, &Filter::AsciiHex, FILTER_LIMIT);
    let _ = decode(payload, &Filter::Ascii85, FILTER_LIMIT);
    let _ = decode(payload, &Filter::RunLength, FILTER_LIMIT);
    let _ = decode(
        payload,
        &Filter::Lzw {
            early_change: tag & 1 != 0,
            predictor,
        },
        FILTER_LIMIT,
    );
    let _ = decode(payload, &Filter::Flate(predictor), FILTER_LIMIT);
    let _ = decode(payload, &Filter::Brotli(predictor), FILTER_LIMIT);
    let ccitt = CcittParams {
        k: match tag % 3 {
            0 => -1,
            1 => 0,
            _ => 2,
        },
        columns: u32::from(tag).clamp(1, 256),
        rows: 32,
        ..CcittParams::default()
    };
    let _ = decode(payload, &Filter::CcittFax(ccitt), FILTER_LIMIT);
    let _ = decode(payload, &Filter::Jbig2 { globals: None }, FILTER_LIMIT);
    let _ = decode_packbits(payload, FILTER_LIMIT);
    let _ = apply_png_predictor(payload, predictor);
}

fn fuzz_images(data: &[u8], limits: Limits) {
    let _ = detect_image(data);
    let _ = image_info(data);
    let opts = ImageDecodeOptions {
        limit: limits.max_bitmap,
        ..ImageDecodeOptions::default()
    };
    let _ = decode_image_checked(data, &opts);
    let _ = decode_dct(data, &opts);
}

fn fuzz_fonts_cmaps(data: &[u8]) {
    if let Ok(font) = Font::from_bytes(Arc::from(data), 0) {
        let _ = font.metrics();
        let _ = font.bbox();
        let _ = font.glyph_for_char('A');
        for gid in 0..font.glyph_count().min(4) {
            let id = GlyphId(gid);
            let _ = font.advance(id, WritingMode::Horizontal);
            let _ = font.outline(id);
        }
    }
    if let Ok(t1) = Type1Font::parse(data) {
        for gid in 0..t1.glyph_count().min(4) {
            let _ = t1.outline(gid);
        }
    }
    if let Ok(cmap) = CMap::parse(data, &NoCMaps) {
        let _ = cmap.next_code(b"\x00\x41");
        let _ = cmap.cid(0x41);
        let _ = cmap.unicode(0x41);
    }
}

fn fuzz_icc_color(data: &[u8]) {
    if let Ok(profile) = IccProfile::parse(data) {
        let components = profile.components();
        if (1..=16).contains(&components)
            && let Ok(space) = ColorSpace::from_icc(data, components)
            && let Ok(conv) =
                Converter::new(&space, &ColorSpace::device_rgb(), ColorParams::default())
        {
            let src = vec![0.5_f32; components];
            let mut dst = [0.0_f32; 3];
            conv.convert(&src, &mut dst);
        }
    }
}

fn reflow_options(limits: Limits) -> ReflowOpenOptions {
    let mut opts = ReflowOpenOptions::default();
    opts.limits = limits;
    opts.fonts = Arc::new(FontLibrary::new());
    opts
}

fn fuzz_xml_html_css(data: &[u8], limits: Limits) {
    let _ = XmlDocument::parse(data);
    let xml = XmlDocument::parse_lenient(data);
    let _ = xml.to_xml();
    let text = String::from_utf8_lossy(data);
    let dom = Dom::parse(&text);
    let _ = dom.text(dom.root());

    let opts = reflow_options(limits);
    if let Ok(doc) = html::open(Arc::from(data), &opts) {
        let _ = doc.page_count(&CancelToken::new());
        let _ = doc.display_list(0, &PageOptions::default());
    }
}

fn fuzz_svg_xps(data: &[u8], limits: Limits) {
    let opts = reflow_options(limits);
    let cancel = CancelToken::new();
    let shared: Arc<[u8]> = Arc::from(data);

    if let Ok(doc) = svg::open(Arc::clone(&shared), &opts) {
        let _ = doc.display_list(0, &PageOptions::default());
    }
    let xml = XmlDocument::parse_lenient(data);
    let _ = svg::render(&xml, &SvgOptions::from(&opts));

    if let Ok(doc) = xps::open(shared, &opts) {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }
}

fn fuzz_ebooks_office(data: &[u8], limits: Limits) {
    const FORMATS: [DocumentFormat; 11] = [
        DocumentFormat::Epub,
        DocumentFormat::Mobi,
        DocumentFormat::Fb2,
        DocumentFormat::Docx,
        DocumentFormat::Xlsx,
        DocumentFormat::Pptx,
        DocumentFormat::Odt,
        DocumentFormat::Ods,
        DocumentFormat::Odp,
        DocumentFormat::Hwpx,
        DocumentFormat::Markdown,
    ];
    let opts = reflow_options(limits);
    let cancel = CancelToken::new();
    let shared: Arc<[u8]> = Arc::from(data);
    let format = DocumentFormat::detect(data, None)
        .filter(|fmt| FORMATS.contains(fmt))
        .unwrap_or_else(|| {
            let tag = data.first().copied().unwrap_or(0);
            FORMATS[usize::from(tag) % FORMATS.len()]
        });
    if let Ok(doc) = books::open_as(format, shared, &opts) {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }
}

fn fuzz_djvu_ofd_chm_legacy(data: &[u8], limits: Limits) {
    const FORMATS: [DocumentFormat; 8] = [
        DocumentFormat::DjVu,
        DocumentFormat::Ofd,
        DocumentFormat::Chm,
        DocumentFormat::Rtf,
        DocumentFormat::Eml,
        DocumentFormat::Doc,
        DocumentFormat::Xls,
        DocumentFormat::Ppt,
    ];
    let opts = reflow_options(limits);
    let cancel = CancelToken::new();
    let shared: Arc<[u8]> = Arc::from(data);
    let format = DocumentFormat::detect(data, None)
        .filter(|fmt| FORMATS.contains(fmt))
        .unwrap_or_else(|| {
            let tag = data.first().copied().unwrap_or(0);
            FORMATS[usize::from(tag) % FORMATS.len()]
        });
    if let Ok(doc) = books::open_as(format, shared, &opts) {
        let _ = doc.page_count(&cancel);
        let _ = doc.display_list(0, &PageOptions::default());
    }
}

fn drain_archive(archive: &dyn Archive) {
    for name in archive.names().into_iter().take(8) {
        let _ = archive.contains(&name);
        let _ = archive.read(&name, ARCHIVE_READ_LIMIT);
    }
}

fn fuzz_archives(data: &[u8]) {
    let shared: Arc<[u8]> = Arc::from(data);
    if let Ok(arch) = archive::open(Arc::clone(&shared)) {
        drain_archive(arch.as_ref());
    }
    if let Ok(zip) = ZipArchive::new(Arc::clone(&shared)) {
        drain_archive(&zip);
    }
    if let Ok(tar) = TarArchive::new(Arc::clone(&shared)) {
        drain_archive(&tar);
    }
    if let Ok(cfb) = CfbArchive::new(Arc::clone(&shared)) {
        drain_archive(&cfb);
    }
    if let Ok(cab) = CabArchive::new(Arc::clone(&shared)) {
        drain_archive(&cab);
    }
    if let Ok(rar) = RarArchive::new(Arc::clone(&shared)) {
        drain_archive(&rar);
    }
    if let Ok(sevenz) = SevenZArchive::new(shared) {
        drain_archive(&sevenz);
    }
}

fn fuzz_barcodes(data: &[u8], limits: Limits) {
    let tag = data.first().copied().unwrap_or(0);
    let rest = data.get(1..).unwrap_or(data);
    let mut decode_opts = BarcodeDecodeOptions::default();
    decode_opts.effort = ScanEffort::Fast;
    decode_opts.rotation = RotationMode::UprightOnly;
    decode_opts.max_results = 4;
    decode_opts.limits = limits;

    if tag & 1 == 0 {
        let format = BarcodeFormat::ALL[usize::from(tag >> 1) % BarcodeFormat::ALL.len()];
        let payload = rest.get(..128).unwrap_or(rest);
        let mut encode_opts = BarcodeEncodeOptions::default();
        encode_opts.limits = limits;
        if let Ok(sym) = encode_bytes(format, payload, &encode_opts) {
            let _ = sym.to_svg(2.0);
            let _ = sym.to_display_list(Rect::new(0.0, 0.0, 100.0, 50.0));
            if let Ok(pixmap) = sym.to_pixmap(2) {
                let _ = decode_pixmap(&pixmap, &decode_opts);
            }
        }
    } else {
        let img_opts = ImageDecodeOptions {
            limit: limits.max_bitmap,
            ..ImageDecodeOptions::default()
        };
        if let Ok(img) = decode_raster_image(rest, &img_opts) {
            let _ = decode_barcode_image(&img, &decode_opts);
        } else if rest.len() >= 2 {
            let width = u32::from(rest[0]).clamp(8, 64);
            let height = u32::from(rest[1]).clamp(8, 64);
            if let Ok(mut img) = ImageData::new(
                width,
                height,
                8,
                SampleModel::Gray,
                AlphaMode::None,
                limits.max_bitmap,
            ) {
                let pixels = &rest[2..];
                if !pixels.is_empty() {
                    for (idx, dst) in img.data.iter_mut().enumerate() {
                        *dst = pixels[idx % pixels.len()];
                    }
                }
                let _ = decode_barcode_image(&img, &decode_opts);
            }
        }
    }
}

/// Applies 1 to 4 deterministic structure- and boundary-aware mutations to `seed`.
fn mutate(rng: &mut SplitMix64, seed: &[u8]) -> Vec<u8> {
    const BOUNDARY_INTS: [&[u8]; 12] = [
        b"0",
        b"-1",
        b"255",
        b"65535",
        b"2147483647",
        b"-2147483648",
        b"4294967295",
        b"\x00\x00\x00\x00",
        b"\xFF\xFF\xFF\xFF",
        b"\x7F\xFF\xFF\xFF",
        b"\x80\x00\x00\x00",
        b"\xFF\xFF",
    ];
    const PDF_TOKENS: [&[u8]; 16] = [
        b" /Filter /FlateDecode ",
        b" /Length 9999999 ",
        b" stream\n",
        b"\nendstream ",
        b" 1 0 obj ",
        b" endobj ",
        b" xref\n0 1\n0000000000 65535 f \n",
        b" trailer << /Root 1 0 R >> ",
        b" startxref\n0\n%%EOF\n",
        b" BI /W 4 /H 4 /BPC 8 /CS /G ID \x00\x01\x02 EI ",
        b" q 1 0 0 1 0 0 cm Q ",
        b" BT /F1 12 Tf (hi) Tj ET ",
        b" 0 0 R ",
        b" /Encrypt << /V 4 /R 4 >> ",
        b" [ 0 0 100000 100000 ] ",
        b" << >> ",
    ];
    const NESTING_PAIRS: [(&[u8], &[u8]); 4] = [
        (b"(", b")"),
        (b"[", b"]"),
        (b"<<", b">>"),
        (b"<a>", b"</a>"),
    ];

    let mut buf = seed.to_vec();
    let ops = 1 + rng.index(4);
    for _ in 0..ops {
        match rng.index(7) {
            // Bit flip.
            0 if !buf.is_empty() => {
                let pos = rng.index(buf.len());
                buf[pos] ^= 1_u8 << (rng.next_u8() & 7);
            }
            // Byte insert.
            1 if buf.len() < MAX_INPUT_BYTES => {
                let pos = rng.index(buf.len() + 1);
                buf.insert(pos, rng.next_u8());
            }
            // Byte delete.
            2 if !buf.is_empty() => {
                let pos = rng.index(buf.len());
                buf.remove(pos);
            }
            // Truncation.
            3 if buf.len() > 1 => {
                let new_len = rng.index(buf.len());
                buf.truncate(new_len);
            }
            // Boundary integer splice.
            4 if buf.len() < MAX_INPUT_BYTES => {
                let token = BOUNDARY_INTS[rng.index(BOUNDARY_INTS.len())];
                let pos = rng.index(buf.len() + 1);
                buf.splice(pos..pos, token.iter().copied());
            }
            // Nested brackets or XML/HTML tags.
            5 if buf.len() + 128 < MAX_INPUT_BYTES => {
                let (open, close) = NESTING_PAIRS[rng.index(NESTING_PAIRS.len())];
                let depth = 4 + rng.index(20);
                let mut nested = Vec::with_capacity((open.len() + close.len()) * depth);
                for _ in 0..depth {
                    nested.extend_from_slice(open);
                }
                for _ in 0..depth {
                    nested.extend_from_slice(close);
                }
                let pos = rng.index(buf.len() + 1);
                buf.splice(pos..pos, nested);
            }
            // PDF token splice (or no-op when an earlier arm's guard declined).
            _ => {
                if buf.len() < MAX_INPUT_BYTES {
                    let token = PDF_TOKENS[rng.index(PDF_TOKENS.len())];
                    let pos = rng.index(buf.len() + 1);
                    buf.splice(pos..pos, token.iter().copied());
                }
            }
        }
    }
    if buf.len() > MAX_INPUT_BYTES {
        buf.truncate(MAX_INPUT_BYTES);
    }
    buf
}

struct SeedBank {
    pdf_syntax: Vec<Vec<u8>>,
    pdf_content: Vec<Vec<u8>>,
    pdf_filters: Vec<Vec<u8>>,
    images: Vec<Vec<u8>>,
    fonts_cmaps: Vec<Vec<u8>>,
    icc_color: Vec<Vec<u8>>,
    xml_html_css: Vec<Vec<u8>>,
    svg_xps: Vec<Vec<u8>>,
    ebooks_office: Vec<Vec<u8>>,
    djvu_ofd_chm_legacy: Vec<Vec<u8>>,
    archives: Vec<Vec<u8>>,
    js_guard: Vec<Vec<u8>>,
    barcodes: Vec<Vec<u8>>,
}

impl SeedBank {
    fn for_category(&self, category: Category) -> &[Vec<u8>] {
        match category {
            Category::PdfSyntax => &self.pdf_syntax,
            Category::PdfContent => &self.pdf_content,
            Category::PdfFilters => &self.pdf_filters,
            Category::Images => &self.images,
            Category::FontsCmaps => &self.fonts_cmaps,
            Category::IccColor => &self.icc_color,
            Category::XmlHtmlCss => &self.xml_html_css,
            Category::SvgXps => &self.svg_xps,
            Category::EbooksOffice => &self.ebooks_office,
            Category::DjvuOfdChmLegacy => &self.djvu_ofd_chm_legacy,
            Category::Archives => &self.archives,
            Category::JsGuard => &self.js_guard,
            Category::Barcodes => &self.barcodes,
        }
    }
}

fn build_seed_bank() -> SeedBank {
    let epub_zip = build_stored_zip(&[
        ("mimetype", b"application/epub+zip"),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
            "content.opf",
            br#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf"><metadata/><manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#,
        ),
        (
            "ch1.xhtml",
            br#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><p>Hello EPUB</p></body></html>"#,
        ),
    ]);

    let docx_zip = build_stored_zip(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
        ),
        (
            "word/document.xml",
            br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Hi</w:t></w:r></w:p></w:body></w:document>"#,
        ),
    ]);

    let xlsx_zip = build_stored_zip(&[
        (
            "xl/workbook.xml",
            br#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheets><sheet name="S1" sheetId="1"/></sheets></workbook>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            br#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>42</v></c></row></sheetData></worksheet>"#,
        ),
    ]);

    let pptx_zip = build_stored_zip(&[
        (
            "ppt/presentation.xml",
            br#"<?xml version="1.0"?><p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"/>"#,
        ),
        (
            "ppt/slides/slide1.xml",
            br#"<?xml version="1.0"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree/></p:cSld></p:sld>"#,
        ),
    ]);

    let odt_zip = build_stored_zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text"),
        (
            "content.xml",
            br#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:text><text:p>ODT</text:p></office:text></office:body></office:document-content>"#,
        ),
    ]);

    let ofd_zip = build_stored_zip(&[
        (
            "OFD.xml",
            br#"<?xml version="1.0"?><ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.1"><ofd:DocBody><ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot></ofd:DocBody></ofd:OFD>"#,
        ),
        (
            "Doc_0/Document.xml",
            br#"<?xml version="1.0"?><ofd:Document xmlns:ofd="http://www.ofdspec.org/2016"><ofd:CommonData><ofd:PageArea><ofd:PhysicalBox>0 0 210 297</ofd:PhysicalBox></ofd:PageArea></ofd:CommonData><ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages></ofd:Document>"#,
        ),
        (
            "Doc_0/Pages/Page_0/Content.xml",
            br#"<?xml version="1.0"?><ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer ID="2"/></ofd:Content></ofd:Page>"#,
        ),
    ]);

    let xps_zip = build_stored_zip(&[
        (
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocSeq.fdseq" Id="r1"/></Relationships>"#,
        ),
        (
            "FixedDocSeq.fdseq",
            br#"<?xml version="1.0"?><FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06"><DocumentReference Source="/Documents/1/FixedDoc.fdoc"/></FixedDocumentSequence>"#,
        ),
        (
            "Documents/1/FixedDoc.fdoc",
            br#"<?xml version="1.0"?><FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06"><PageContent Source="Pages/1.fpage"/></FixedDocument>"#,
        ),
        (
            "Documents/1/Pages/1.fpage",
            br##"<?xml version="1.0"?><FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="100" Height="100"><Path Data="M 0,0 L 50,50" Fill="#FF0000"/></FixedPage>"##,
        ),
    ]);

    let mut icc_header = vec![0_u8; 132];
    icc_header[0..4].copy_from_slice(&132_u32.to_be_bytes());
    icc_header[8] = 2;
    icc_header[12..16].copy_from_slice(b"mntr");
    icc_header[16..20].copy_from_slice(b"RGB ");
    icc_header[20..24].copy_from_slice(b"XYZ ");
    icc_header[36..40].copy_from_slice(b"acsp");

    let mut djvu_seed = Vec::new();
    djvu_seed.extend_from_slice(b"AT&TFORM");
    djvu_seed.extend_from_slice(&22_u32.to_be_bytes());
    djvu_seed.extend_from_slice(b"DJVUINFO");
    djvu_seed.extend_from_slice(&10_u32.to_be_bytes());
    djvu_seed.extend_from_slice(&[0, 64, 0, 64, 24, 0, 0x2C, 0x01, 22, 1]);

    let mut cfb_seed = vec![0_u8; 512];
    cfb_seed[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);

    let flate_sample = rupdf_codec::encode_flate(b"Hello RuPDF Flate Stream", 6);
    let mut flate_seed = vec![0_u8];
    flate_seed.extend_from_slice(&flate_sample);

    SeedBank {
        pdf_syntax: vec![
            b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R >> endobj\ntrailer << /Root 1 0 R /Size 4 >>\nstartxref\n0\n%%EOF\n".to_vec(),
            b"%PDF-1.7\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [] /Count 0 >> endobj\n3 0 obj << /Filter /Standard /V 2 /R 3 /Length 128 /O <00112233> /U <44556677> /P -4 >> endobj\ntrailer << /Root 1 0 R /Encrypt 3 0 R /ID [<0123><0123>] /Size 4 >>\nstartxref\n0\n%%EOF\n".to_vec(),
        ],
        pdf_content: vec![
            b"q 1 0 0 rg 10 10 40 30 re f Q BT /F1 12 Tf 10 50 Td (Hello) Tj ET".to_vec(),
            b"q 2 w [3 1] 0 d 0 0 m 10 20 30 40 50 60 c h S BI /W 2 /H 2 /BPC 8 /CS /G ID \x00\xFF\xFF\x00 EI Q".to_vec(),
        ],
        pdf_filters: vec![
            b"\x0048656c6c6f>".to_vec(),
            b"\x0187cURDZ~>".to_vec(),
            flate_seed,
            b"\x02\x04Hello\x80".to_vec(),
            b"\x40\x00\x00\x00\x01\x30\x00\x01\x00\x00\x00\x13".to_vec(),
        ],
        images: vec![
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00".to_vec(),
            b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9".to_vec(),
            b"II*\x00\x08\x00\x00\x00\x00\x00".to_vec(),
            b"GIF89a\x02\x00\x02\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x02\x00\x02\x00\x00\x02\x02\x4c\x01\x00;".to_vec(),
            b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00\x28\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00\x01\x00\x18\x00".to_vec(),
            b"RIFF\x18\x00\x00\x00WEBPVP8 \x0c\x00\x00\x00\x30\x01\x00\x9d\x01\x2a\x02\x00\x02\x00".to_vec(),
            b"P6\n2 2\n255\n\xff\x00\x00\x00\xff\x00\x00\x00\xff\xff\xff\xff".to_vec(),
            b"\x97JB2\r\n\x1a\n\x01\x00\x00\x00\x01".to_vec(),
            b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00avifmif1".to_vec(),
        ],
        fonts_cmaps: vec![
            b"\x00\x01\x00\x00\x00\x02\x00\x20\x00\x01\x00\x00head\x00\x00\x00\x00\x00\x00\x00\x2c\x00\x00\x00\x36maxp\x00\x00\x00\x00\x00\x00\x00\x62\x00\x00\x00\x06".to_vec(),
            b"%!PS-Font-1.0\n/FontName /Demo def\n/FontMatrix [0.001 0 0 0.001 0 0] def\n/CharStrings 1 dict dup begin /.notdef 4 RD \x8b\x8b\x0d\x0e ND end\n".to_vec(),
            b"/CMapName /Demo-H def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n1 beginbfchar\n<0041> <0041>\nendbfchar\n".to_vec(),
        ],
        icc_color: vec![icc_header],
        xml_html_css: vec![
            br#"<?xml version="1.0"?><root attr="v"><child>Hello &amp; world</child></root>"#.to_vec(),
            b"<!doctype html><html><head><style>body{color:#123;font-size:12pt}p{margin:4px}</style></head><body><h1>Hi</h1><p>Paragraph</p></body></html>".to_vec(),
        ],
        svg_xps: vec![
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="40"><rect x="2" y="2" width="56" height="36" fill="navy"/><circle cx="30" cy="20" r="10" fill="gold"/></svg>"#.to_vec(),
            xps_zip.clone(),
        ],
        ebooks_office: vec![
            epub_zip.clone(),
            docx_zip.clone(),
            xlsx_zip,
            pptx_zip,
            odt_zip,
            b"# Markdown Heading\n\nParagraph with *emphasis* and `code`.\n".to_vec(),
        ],
        djvu_ofd_chm_legacy: vec![
            djvu_seed,
            ofd_zip,
            b"ITSF\x03\x00\x00\x00\x60\x00\x00\x00\x01\x00\x00\x00".to_vec(),
            br"{\rtf1\ansi\deff0 {\b Hello} \par World}".to_vec(),
            b"From: sender@example.com\r\nTo: reader@example.com\r\nSubject: Smoke\r\n\r\nHello email body.\r\n".to_vec(),
            cfb_seed.clone(),
        ],
        archives: vec![
            epub_zip,
            docx_zip,
            xps_zip,
            cfb_seed,
            b"MSCF\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x00\x00\x00".to_vec(),
            b"Rar!\x1A\x07\x01\x00".to_vec(),
            b"7z\xBC\xAF\x27\x1C\x00\x04".to_vec(),
        ],
        js_guard: vec![
            b"var a = [3, 1, 2].sort(function(x, y){ return x - y; }); JSON.stringify(a);".to_vec(),
            b"'hello world'.replace(/([a-z]+)/g, function(m){ return m.toUpperCase(); });".to_vec(),
            b"var o = Object.create({ k: 1 }); Object.keys(o).length;".to_vec(),
        ],
        barcodes: vec![
            b"\x00HELLO-12345".to_vec(),
            b"\x104006381333931".to_vec(),
            b"\x24RUPDF QR PAYLOAD".to_vec(),
            b"\x01\x18\x18\x00\xFF\x00\xFF\xFF\x00\x00\xFF".to_vec(),
        ],
    }
}

/// Builds a valid minimal stored-entry ZIP archive in memory (zero external crates).
fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for &(name, content) in entries {
        let offset = out.len() as u32;
        let crc = crc32(content);
        let size = content.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;

        // Local file header.
        out.extend_from_slice(&0x0403_4B50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(content);

        // Central directory entry.
        central.extend_from_slice(&0x0201_4B50_u32.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory record.
    out.extend_from_slice(&0x0605_4B50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iterations_flag() {
        assert_eq!(parse_iterations(&[]), Ok(DEFAULT_ITERATIONS));
        assert_eq!(parse_iterations(&["--iterations", "120"]), Ok(120));
        assert!(parse_iterations(&["--iterations", "0"]).is_err());
        assert!(parse_iterations(&["--unknown"]).is_err());
    }

    #[test]
    fn deterministic_smoke_120_iterations_zero_panics() {
        let summary = run_smoke(120, 0x1234_5678_9ABC_DEF0).expect("120-iteration fuzz smoke");
        assert_eq!(summary.iterations, 120);
        assert!(summary.max_iteration < MAX_ITERATION_WALL);
    }
}
