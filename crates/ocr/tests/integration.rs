//! End-to-end integration tests for `rupdf-ocr`: font rendering -> `TemplateOcrEngine` ->
//! `OcrDevice` -> parallel document OCR -> all 7 Phase 12 output formats (`ocr.txt`, `ocr.html`,
//! `ocr.xhtml`, `ocr.stext`, `ocr.stext.json`, `ocr.trace`, `ocr.pdf`), selective hybrid OCR,
//! and synthetic `NeuralOcrEngine` (`DBNet` + `BiLSTM` + CTC) verification.

use std::collections::BTreeMap;
use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::xml::Document as XmlDocument;
use rupdf_core::{CancelToken, DocumentFormat, Matrix, Point, Rect};
use rupdf_display::{
    Device, DisplayList, Event, Image, ImageKind, ImageRequest, ImageSource, ImageSourceError,
    Link, PageError, PageOptions, PagedDocument, Paint, Raster, RasterSamples, Text, TextFont,
    TextSpan,
};
use rupdf_font::cmap::NoCMaps;
use rupdf_font::{Font, FontLibrary, WritingMode};
use rupdf_ocr::{
    ChecksumPolicy, CtcDecodeMode, DeskewMode, LanguageSpec, MemoryModelSource, ModelStore,
    NeuralOcrEngine, OcrDevice, OcrEngine, OcrEngineKind, OcrError, OcrOptions, OcrOutputFormat,
    OcrScope, OcrWriteOptions, OcrsEngine, OrientationMode, PageOcrDecision, SafetensorsEntry,
    Script, TemplateOcrEngine, TensorDType, ocr_document, serialize_safetensors, sha256_hex,
    write_ocr_output,
};
use rupdf_pdf::PdfDocument;
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::{File, OpenOptions};
use rupdf_render::{Pixmap, RenderOptions, Renderer, Splitting};
use rupdf_stext::{StextOptions, TextPage};

type Contour = Vec<(i16, i16)>;
type GlyphSpec = (char, Vec<Contour>);

/// Simple rectangle helper `(x0, y0, x1, y1)` in TrueType em units (`1000 UPM`, y up).
fn rect_contour(x0: i16, y0: i16, x1: i16, y1: i16) -> Contour {
    vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0)]
}

/// Builds a valid TrueType font whose uppercase letters and digits have genuinely distinct
/// multi-contour vector outlines (so rendering -> rasterizing -> `TemplateOcrEngine::from_font`
/// recognizes real character shapes end-to-end).
fn make_distinct_ttf_font() -> Font {
    let glyph_specs: Vec<GlyphSpec> = vec![
        (' ', vec![]),
        (
            'H',
            vec![
                rect_contour(80, 0, 190, 720),
                rect_contour(450, 0, 560, 720),
                rect_contour(180, 310, 460, 410),
            ],
        ),
        (
            'E',
            vec![
                rect_contour(90, 0, 200, 720),
                rect_contour(190, 610, 540, 720),
                rect_contour(190, 310, 470, 410),
                rect_contour(190, 0, 540, 110),
            ],
        ),
        (
            'L',
            vec![
                rect_contour(90, 0, 200, 720),
                rect_contour(190, 0, 540, 110),
            ],
        ),
        (
            'O',
            vec![
                rect_contour(80, 0, 560, 720),
                // Counter-clockwise inner hole cut-out.
                vec![(190, 110), (450, 110), (450, 610), (190, 610)],
            ],
        ),
        (
            'T',
            vec![
                rect_contour(70, 610, 570, 720),
                rect_contour(265, 0, 375, 620),
            ],
        ),
        (
            '1',
            vec![
                rect_contour(260, 0, 380, 720),
                rect_contour(160, 0, 480, 95),
                rect_contour(180, 570, 270, 660),
            ],
        ),
        (
            '2',
            vec![
                rect_contour(100, 610, 540, 720),
                rect_contour(430, 350, 540, 620),
                rect_contour(100, 310, 540, 410),
                rect_contour(100, 100, 210, 320),
                rect_contour(100, 0, 540, 110),
            ],
        ),
    ];

    let count = u16::try_from(glyph_specs.len() + 1).expect("small glyph count");
    let words = |vals: &[i16]| -> Vec<u8> { vals.iter().flat_map(|v| v.to_be_bytes()).collect() };

    let mut glyf = Vec::new();
    let mut loca = vec![0_u8; 8]; // glyph 0 (.notdef) is empty

    for (_, contours) in &glyph_specs {
        if contours.is_empty() {
            loca.extend((glyf.len() as u32).to_be_bytes());
            continue;
        }
        let mut x_min = i16::MAX;
        let mut y_min = i16::MAX;
        let mut x_max = i16::MIN;
        let mut y_max = i16::MIN;
        let mut end_pts = Vec::with_capacity(contours.len());
        let mut all_pts = Vec::new();
        for c in contours {
            for &(x, y) in c {
                x_min = x_min.min(x);
                y_min = y_min.min(y);
                x_max = x_max.max(x);
                y_max = y_max.max(y);
                all_pts.push((x, y));
            }
            end_pts.push((all_pts.len() - 1) as i16);
        }

        let mut g = words(&[contours.len() as i16, x_min, y_min, x_max, y_max]);
        g.extend(words(&end_pts));
        g.extend(0_u16.to_be_bytes()); // instructionLength = 0
        g.extend(std::iter::repeat_n(1_u8, all_pts.len())); // ON_CURVE, 16-bit deltas

        let mut px = 0_i16;
        for &(x, _) in &all_pts {
            g.extend((x - px).to_be_bytes());
            px = x;
        }
        let mut py = 0_i16;
        for &(_, y) in &all_pts {
            g.extend((y - py).to_be_bytes());
            py = y;
        }
        g.resize(g.len().next_multiple_of(4), 0);
        glyf.extend(g);
        loca.extend((glyf.len() as u32).to_be_bytes());
    }

    let mut head = vec![0_u8; 54];
    head[..4].copy_from_slice(&[0, 1, 0, 0]);
    head[12..16].copy_from_slice(&0x5F0F_3CF5_u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    head[36..44].copy_from_slice(&words(&[0, -200, 650, 800]));
    head[51] = 1; // 32-bit loca offsets

    let mut hhea = vec![0_u8; 36];
    hhea[..8].copy_from_slice(&words(&[1, 0, 800, -200]));
    hhea[34..36].copy_from_slice(&count.to_be_bytes());

    let mut hmtx = [640_u16.to_be_bytes(), [0, 0]].concat();
    for (ch, _) in &glyph_specs {
        let adv: u16 = if *ch == ' ' { 520 } else { 640 };
        hmtx.extend(adv.to_be_bytes());
        hmtx.extend(60_i16.to_be_bytes());
    }

    let mut maxp = vec![0_u8; 32];
    maxp[..4].copy_from_slice(&[0, 1, 0, 0]);
    maxp[4..6].copy_from_slice(&count.to_be_bytes());
    maxp[6..8].copy_from_slice(&64_u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&8_u16.to_be_bytes());
    maxp[15] = 2;

    let mut codes: Vec<(u32, u32)> = (1_u32..)
        .zip(&glyph_specs)
        .map(|(gid, (ch, _))| (u32::from(*ch), gid))
        .collect();
    codes.sort_unstable();
    let groups = codes.len() as u32;
    let mut cmap = Vec::new();
    for v in [0_u16, 1, 3, 10, 0, 12, 12, 0] {
        cmap.extend(v.to_be_bytes());
    }
    for v in [16 + groups * 12, 0, groups] {
        cmap.extend(v.to_be_bytes());
    }
    for (code, gid) in codes {
        for v in [code, code, gid] {
            cmap.extend(v.to_be_bytes());
        }
    }

    let name = "RuPdfOcrTestSans";
    let text: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let len = text.len() as u16;
    let mut name_tbl = Vec::new();
    for v in [0_u16, 2, 30, 3, 1, 0x409, 1, len, 0, 3, 1, 0x409, 6, len, 0] {
        name_tbl.extend(v.to_be_bytes());
    }
    name_tbl.extend(text);

    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name_tbl),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let mut sfnt = vec![0_u8, 1, 0, 0];
    sfnt.extend((tables.len() as u16).to_be_bytes());
    sfnt.extend([0_u8; 6]);
    let mut offset = 12 + tables.len() * 16;
    for (tag, data) in &tables {
        sfnt.extend(tag);
        sfnt.extend([0_u8; 4]);
        sfnt.extend((offset as u32).to_be_bytes());
        sfnt.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        sfnt.extend(data);
        sfnt.resize(sfnt.len().next_multiple_of(4), 0);
    }
    Font::from_bytes(Arc::from(sfnt), 0).expect("valid synthetic TrueType font")
}

struct PixmapImageSource {
    raster: Arc<Raster>,
}

impl PixmapImageSource {
    fn from_gray_pixmap(pixmap: &Pixmap) -> Self {
        let area = pixmap.area();
        let mut buf = Vec::with_capacity(pixmap.width() as usize * pixmap.height() as usize);
        for y in area.y0..area.y1 {
            if let Some(row) = pixmap.row_8(y) {
                buf.extend_from_slice(row);
            }
        }
        Self {
            raster: Arc::new(Raster {
                width: pixmap.width(),
                height: pixmap.height(),
                components: 1,
                has_alpha: false,
                samples: RasterSamples::Eight(buf),
            }),
        }
    }
}

impl ImageSource for PixmapImageSource {
    fn decode(
        &self,
        _request: ImageRequest,
        _cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        Ok(Arc::clone(&self.raster))
    }
}

fn build_text_event(font: &Font, text: &str, size: f32, origin: Point) -> Event {
    let mut span = TextSpan::new(
        TextFont::Font(font.clone()),
        Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0),
        WritingMode::Horizontal,
    );
    let mut x = origin.x;
    let mut utf8 = [0_u8; 4];
    for ch in text.chars() {
        let gid = font.glyph_for_char(ch);
        let adv = gid.map_or(0.52, |g| font.advance(g, WritingMode::Horizontal));
        span.push(
            gid,
            Point::new(x, origin.y),
            adv,
            gid.map_or(u32::from(ch), |g| g.0),
            ch.encode_utf8(&mut utf8),
        );
        x += adv * size;
    }
    Event::FillText {
        text: Arc::new(Text { spans: vec![span] }),
        transform: Matrix::IDENTITY,
        paint: Paint::gray(0.0),
    }
}

/// Renders a vector text page into a raster-only scanned `DisplayList` (containing only
/// `Event::FillImage` and zero text events).
fn make_scanned_page(font: &Font, text: &str, bounds: Rect, dpi: f32) -> DisplayList {
    let mut vec_builder = DisplayList::builder(bounds);
    vec_builder.push(build_text_event(font, text, 24.0, Point::new(24.0, 64.0)));
    let vec_list = vec_builder.finish();

    let mut render_opts = RenderOptions::for_resolution(dpi);
    render_opts.space = ColorSpace::device_gray();
    render_opts.splitting = Splitting::Whole;
    let pixmap = Renderer::new(render_opts)
        .render(&vec_list)
        .expect("renders raster scan");

    let image = Image::new(
        (pixmap.width(), pixmap.height()),
        8,
        ImageKind::Color(ColorSpace::device_gray()),
        Arc::new(PixmapImageSource::from_gray_pixmap(&pixmap)),
    );
    let mut scan_builder = DisplayList::builder(bounds);
    scan_builder.push(Event::FillImage {
        image,
        transform: Matrix::new(
            bounds.width(),
            0.0,
            0.0,
            -bounds.height(),
            bounds.x0,
            bounds.y1,
        ),
        alpha: 1.0,
        params: ColorParams::default(),
    });
    scan_builder.finish()
}

struct InMemoryDoc {
    pages: Vec<Arc<DisplayList>>,
}

impl PagedDocument for InMemoryDoc {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Pdf
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.pages.len())
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        let dl = self.pages.get(page).ok_or(PageError::NoSuchPage(page))?;
        Ok((dl.bounds().width(), dl.bounds().height()))
    }

    fn display_list(
        &self,
        page: usize,
        _options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        self.pages
            .get(page)
            .cloned()
            .ok_or(PageError::NoSuchPage(page))
    }

    fn links(&self, _page: usize) -> Result<Vec<Link>, PageError> {
        Ok(Vec::new())
    }
}

#[test]
fn end_to_end_font_render_to_template_ocr_and_all_seven_output_formats() {
    let font = make_distinct_ttf_font();
    let engine = TemplateOcrEngine::from_font(&font, "HELOT12").expect("builds font templates");
    assert_eq!(engine.template_count(), 7);

    let bounds = Rect::new(0.0, 0.0, 260.0, 100.0);
    let page0 = Arc::new(make_scanned_page(&font, "HELLO 12", bounds, 144.0));
    let page1 = Arc::new(make_scanned_page(&font, "LOT 21", bounds, 144.0));
    let doc = InMemoryDoc {
        pages: vec![Arc::clone(&page0), Arc::clone(&page1)],
    };

    let mut ocr_opts = OcrOptions::default();
    ocr_opts.dpi = 144.0;
    ocr_opts.deskew = DeskewMode::Off;
    ocr_opts.orientation = OrientationMode::Keep;

    // Parallel multi-page OCR across both scanned pages.
    let doc_result = ocr_document(&doc, None, &engine, &ocr_opts, Some(&font)).expect("ocr doc");
    assert_eq!(doc_result.pages.len(), 2);
    let p0_text = doc_result.pages[0]
        .result
        .as_ref()
        .expect("page 0 OCRed")
        .plain_text();
    let p1_text = doc_result.pages[1]
        .result
        .as_ref()
        .expect("page 1 OCRed")
        .plain_text();
    assert_eq!(p0_text, "HELLO 12");
    assert_eq!(p1_text, "LOT 21");

    let mut write_opts = OcrWriteOptions::default();
    write_opts.layer_font = Some(font.clone());

    // 1. ocr.txt
    let txt_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrTxt,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.txt");
    let txt = String::from_utf8(txt_bytes).expect("utf-8 txt");
    assert!(txt.contains("HELLO") && txt.contains("12"), "txt={txt:?}");
    assert!(txt.contains("LOT") && txt.contains("21"), "txt={txt:?}");

    // 2. ocr.html
    let html_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrHtml,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.html");
    let html = String::from_utf8(html_bytes).expect("utf-8 html");
    assert!(html.starts_with("<!DOCTYPE html>") && html.contains("HELLO"));

    // 3. ocr.xhtml
    let xhtml_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrXhtml,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.xhtml");
    assert!(XmlDocument::parse(&xhtml_bytes).is_ok());

    // 4. ocr.stext
    let stext_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrStext,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.stext");
    let stext_xml = XmlDocument::parse(&stext_bytes).expect("valid stext xml");
    assert_eq!(stext_xml.root().map(|n| n.name()), Some("document"));

    // 5. ocr.stext.json
    let json_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrStextJson,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.stext.json");
    let json_val: serde_json::Value =
        serde_json::from_slice(&json_bytes).expect("valid stext json");
    assert_eq!(json_val["pages"].as_array().map(Vec::len), Some(2));

    // 6. ocr.trace
    let trace_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrTrace,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.trace");
    let trace = String::from_utf8(trace_bytes).expect("utf-8 trace");
    assert!(XmlDocument::parse(trace.as_bytes()).is_ok());
    assert!(trace.contains("<ignore_text"), "trace={trace}");

    // 7. ocr.pdf -> open back with rupdf-pdf and extract searchable text via rupdf-stext!
    let pdf_bytes = write_ocr_output(
        &doc_result,
        OcrOutputFormat::OcrPdf,
        Vec::new(),
        &write_opts,
    )
    .expect("ocr.pdf");
    let file = File::open(Arc::from(pdf_bytes), &OpenOptions::default()).expect("valid ocr.pdf");
    assert_eq!(file.page_count(), 2);

    let mut loader_opts = LoaderOptions::default();
    loader_opts.fonts = Arc::new(FontLibrary::new());
    loader_opts.cmaps = Arc::new(NoCMaps);
    let reopened = PdfDocument::new(file, loader_opts);
    let dl0 = reopened
        .display_list(0, &PageOptions::default())
        .expect("reads page 0 back");
    let tp0 = TextPage::from_display_list(&dl0, &StextOptions::default(), &CancelToken::new())
        .expect("extracts text from ocr.pdf");
    let extracted: String = tp0.chars().iter().map(|c| c.c).collect();
    assert!(
        extracted.contains("HELLO") && extracted.contains("12"),
        "extracted={extracted:?}"
    );
}

#[test]
fn ocr_device_selective_regions_preserves_native_text_and_ocrs_uncovered_figure() {
    let font = make_distinct_ttf_font();
    let engine: Arc<dyn OcrEngine> =
        Arc::new(TemplateOcrEngine::from_font(&font, "HELOT12").expect("templates"));

    // Build a raster figure containing "T1".
    let fig_bounds = Rect::new(0.0, 0.0, 120.0, 70.0);
    let mut fig_vec = DisplayList::builder(fig_bounds);
    fig_vec.push(build_text_event(&font, "T1", 24.0, Point::new(20.0, 48.0)));
    let mut ropts = RenderOptions::for_resolution(144.0);
    ropts.space = ColorSpace::device_gray();
    ropts.splitting = Splitting::Whole;
    let fig_pix = Renderer::new(ropts)
        .render(&fig_vec.finish())
        .expect("figure pixmap");
    let fig_img = Image::new(
        (fig_pix.width(), fig_pix.height()),
        8,
        ImageKind::Color(ColorSpace::device_gray()),
        Arc::new(PixmapImageSource::from_gray_pixmap(&fig_pix)),
    );

    let page_bounds = Rect::new(0.0, 0.0, 400.0, 300.0);
    let mut ocr_opts = OcrOptions::default();
    ocr_opts.dpi = 144.0;
    ocr_opts.deskew = DeskewMode::Off;
    ocr_opts.orientation = OrientationMode::Keep;
    ocr_opts.selective.scope = OcrScope::TextlessRegions;
    ocr_opts.selective.min_existing_chars = 6;

    let mut device = OcrDevice::new(
        DisplayList::builder(page_bounds),
        page_bounds,
        engine,
        ocr_opts,
    );
    // Native text at top of page.
    device
        .event(&build_text_event(
            &font,
            "HELLO LOT",
            18.0,
            Point::new(20.0, 40.0),
        ))
        .expect("native text");
    // Uncovered scanned figure lower down.
    device
        .event(&Event::FillImage {
            image: fig_img,
            transform: Matrix::new(120.0, 0.0, 0.0, -70.0, 40.0, 210.0),
            alpha: 1.0,
            params: ColorParams::default(),
        })
        .expect("figure image");
    device.finish().expect("ocr device finish");

    assert!(matches!(
        device.last_decision(),
        Some(PageOcrDecision::Regions(regs)) if regs.len() == 1
    ));
    let ocr_text = device.last_result().expect("figure OCRed").plain_text();
    assert_eq!(ocr_text, "T1");

    // Combined display list carries BOTH the untouched native text and the new invisible OCR text.
    let final_dl = device.into_inner().finish();
    let tp = TextPage::from_display_list(&final_dl, &StextOptions::default(), &CancelToken::new())
        .expect("extract combined");
    let combined: String = tp.chars().iter().map(|c| c.c).collect();
    assert!(combined.contains("HELLO LOT"), "combined={combined:?}");
    assert!(combined.contains("T1"), "combined={combined:?}");
}

#[test]
fn neural_engine_runs_dbnet_detector_plus_bilstm_ctc_and_handles_missing_and_cancel() {
    let to_le = |s: &[f32]| -> Vec<u8> { s.iter().flat_map(|v| v.to_le_bytes()).collect() };

    // Detector: 1x1 conv inverting normalized input so dark text pixels score high after sigmoid.
    let det_w = to_le(&[-4.0]);
    let det_b = to_le(&[0.5]);
    let det_bytes = serialize_safetensors(
        &[
            SafetensorsEntry {
                name: "det.w",
                dtype: TensorDType::F32,
                shape: &[1, 1, 1, 1],
                bytes: &det_w,
            },
            SafetensorsEntry {
                name: "det.b",
                dtype: TensorDType::F32,
                shape: &[1],
                bytes: &det_b,
            },
        ],
        &BTreeMap::new(),
    )
    .expect("det safetensors");
    let det_sha = sha256_hex(&det_bytes);

    // Recognizer: AdaptiveAvgPool2d(1, 3) -> FlattenToSequence -> BiLSTM(in=1, hidden=2 -> out=4)
    // -> Linear(4 -> 3) biased to emit class 1 ("O").
    let w_ih = to_le(&[0.0; 8]);
    let w_hh = to_le(&[0.0; 16]);
    let b_ih = to_le(&[1.0; 8]);
    let fc_w = to_le(&[0.0; 12]);
    let fc_b = to_le(&[-4.0, 6.0, -4.0]);
    let rec_bytes = serialize_safetensors(
        &[
            SafetensorsEntry {
                name: "lstm.w_ih_f",
                dtype: TensorDType::F32,
                shape: &[8, 1],
                bytes: &w_ih,
            },
            SafetensorsEntry {
                name: "lstm.w_hh_f",
                dtype: TensorDType::F32,
                shape: &[8, 2],
                bytes: &w_hh,
            },
            SafetensorsEntry {
                name: "lstm.b_ih_f",
                dtype: TensorDType::F32,
                shape: &[8],
                bytes: &b_ih,
            },
            SafetensorsEntry {
                name: "lstm.w_ih_b",
                dtype: TensorDType::F32,
                shape: &[8, 1],
                bytes: &w_ih,
            },
            SafetensorsEntry {
                name: "lstm.w_hh_b",
                dtype: TensorDType::F32,
                shape: &[8, 2],
                bytes: &w_hh,
            },
            SafetensorsEntry {
                name: "lstm.b_ih_b",
                dtype: TensorDType::F32,
                shape: &[8],
                bytes: &b_ih,
            },
            SafetensorsEntry {
                name: "head.w",
                dtype: TensorDType::F32,
                shape: &[3, 4],
                bytes: &fc_w,
            },
            SafetensorsEntry {
                name: "head.b",
                dtype: TensorDType::F32,
                shape: &[3],
                bytes: &fc_b,
            },
        ],
        &BTreeMap::new(),
    )
    .expect("rec safetensors");
    let rec_sha = sha256_hex(&rec_bytes);

    let manifest = format!(
        r#"{{
            "schema_version": 1,
            "name": "synth-dbnet-bilstm",
            "license": "Apache-2.0",
            "languages": ["eng"],
            "detector": {{
                "weights_file": "det.safetensors",
                "sha256": "{det_sha}",
                "input_height": 32,
                "input_width": 64,
                "input_channels": 1,
                "det_threshold": 0.6,
                "det_unclip_ratio": 1.2,
                "layers": [
                    {{"type": "conv2d", "weight": "det.w", "bias": "det.b"}},
                    {{"type": "sigmoid"}}
                ]
            }},
            "recognizer": {{
                "weights_file": "rec.safetensors",
                "sha256": "{rec_sha}",
                "input_height": 8,
                "input_width": 12,
                "input_channels": 1,
                "alphabet": ["", "O", "X"],
                "blank_index": 0,
                "layers": [
                    {{"type": "adaptive_avg_pool_2d", "output_size": [1, 3]}},
                    {{"type": "flatten_to_sequence"}},
                    {{
                        "type": "bi_lstm",
                        "weight_ih_fwd": "lstm.w_ih_f",
                        "weight_hh_fwd": "lstm.w_hh_f",
                        "bias_ih_fwd": "lstm.b_ih_f",
                        "weight_ih_bwd": "lstm.w_ih_b",
                        "weight_hh_bwd": "lstm.w_hh_b",
                        "bias_ih_bwd": "lstm.b_ih_b"
                    }},
                    {{"type": "linear", "weight": "head.w", "bias": "head.b"}}
                ]
            }}
        }}"#
    );

    let mut mem = MemoryModelSource::new("dbnet-test");
    mem.insert("eng/manifest.json", manifest.into_bytes());
    mem.insert("eng/det.safetensors", det_bytes);
    mem.insert("eng/rec.safetensors", rec_bytes);

    let mut store = ModelStore::new().with_checksum_policy(ChecksumPolicy::RequireAll);
    store.add_source(Arc::new(mem));
    let engine = NeuralOcrEngine::new(store);

    let font = make_distinct_ttf_font();
    let dl = make_scanned_page(&font, "O", Rect::new(0.0, 0.0, 120.0, 60.0), 72.0);
    let mut ropts = RenderOptions::for_resolution(72.0);
    ropts.space = ColorSpace::device_gray();
    ropts.splitting = Splitting::Whole;
    let pixmap = Renderer::new(ropts).render(&dl).expect("pixmap");

    let mut opts = OcrOptions::default();
    opts.deskew = DeskewMode::Off;
    opts.orientation = OrientationMode::Keep;
    opts.ctc_decode = CtcDecodeMode::BeamSearch { beam_width: 4 };
    let res = engine.recognize_pixmap(&pixmap, &opts).expect("neural run");
    assert_eq!(res.plain_text(), "O");
    assert_eq!(res.detected_script, Script::Latin);

    // Missing language must return ModelNotInstalled with search paths.
    let ara_opts = OcrOptions::for_language("ara").expect("ara");
    let err = engine
        .recognize_pixmap(&pixmap, &ara_opts)
        .expect_err("missing ara");
    assert!(matches!(err, OcrError::ModelNotInstalled { ref language, .. } if language == "ara"));

    // Cancelled token must fail immediately with OcrError::Cancelled.
    opts.cancel.cancel();
    let cancel_err = engine
        .recognize_pixmap(&pixmap, &opts)
        .expect_err("must cancel");
    assert!(matches!(cancel_err, OcrError::Cancelled));
}

#[test]
fn ocrs_engine_public_api_and_engine_option_parsing() {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<OcrsEngine>();

    let (opts, warnings) = OcrOptions::parse("engine=template,language=eng").expect("parse");
    assert!(warnings.is_empty());
    assert_eq!(opts.engine, OcrEngineKind::Template);

    let missing_dir = std::env::temp_dir().join(format!(
        "rupdf_ocr_nonexistent_models_{}",
        std::process::id()
    ));
    let lang = LanguageSpec::english();
    let err = OcrsEngine::from_dir(&missing_dir, &lang).expect_err("missing dir must fail");
    match err {
        OcrError::ModelNotFound {
            ref directory,
            ref expected_files,
        } => {
            assert_eq!(directory, &missing_dir);
            assert!(expected_files.iter().any(|f| f == "text-detection.rten"));
            assert!(expected_files.iter().any(|f| f == "text-recognition.rten"));
        }
        other => panic!("expected ModelNotFound, got {other:?}"),
    }
}

#[test]
fn default_ocr_options_do_not_double_existing_searchable_text() {
    let font = make_distinct_ttf_font();
    let engine = TemplateOcrEngine::from_font(&font, "HELOT12").expect("templates");

    // A page that ALREADY contains real searchable native text ("HELLO LOT") and no scanned images.
    let page_bounds = Rect::new(0.0, 0.0, 320.0, 140.0);
    let mut builder = DisplayList::builder(page_bounds);
    builder.push(build_text_event(
        &font,
        "HELLO LOT",
        24.0,
        Point::new(24.0, 70.0),
    ));
    let searchable_page = Arc::new(builder.finish());

    let res = rupdf_ocr::ocr_display_list(
        0,
        Arc::clone(&searchable_page),
        &engine,
        &OcrOptions::default(),
        Some(&font),
    )
    .expect("ocr_display_list succeeds");

    assert_eq!(res.decision, PageOcrDecision::Skip);
    assert!(res.result.is_none());

    let extracted = TextPage::from_display_list(
        &res.ocr_display_list,
        &StextOptions::default(),
        &CancelToken::new(),
    )
    .expect("extract text");
    let flat = extracted.flatten(&rupdf_stext::FlattenOptions::default());
    let text = flat.as_str();
    assert_eq!(
        text.matches("HELLO").count(),
        1,
        "doubled text in: {text:?}"
    );
    assert_eq!(text.matches("LOT").count(), 1, "doubled text in: {text:?}");
}

#[test]
fn multi_language_eng_plus_deu_evaluates_both_bundles_and_reports_missing_language() {
    let to_le = |s: &[f32]| -> Vec<u8> { s.iter().flat_map(|v| v.to_le_bytes()).collect() };

    let make_bundle = |lang: &str, token: &str, logit_margin: f32| -> (Vec<u8>, Vec<u8>) {
        // 3 classes: 0 = blank, 1 = token (driven to `logit_margin`), 2 = other (`0.0`).
        let conv_w = to_le(&[0.0_f32, 0.0]);
        let conv_b = to_le(&[1.0_f32, 0.0]);
        let fc_w = to_le(&[0.0_f32, 0.0, logit_margin, 0.0, 0.0, 0.0]);
        let weights = serialize_safetensors(
            &[
                SafetensorsEntry {
                    name: "c.w",
                    dtype: TensorDType::F32,
                    shape: &[2, 1, 1, 1],
                    bytes: &conv_w,
                },
                SafetensorsEntry {
                    name: "c.b",
                    dtype: TensorDType::F32,
                    shape: &[2],
                    bytes: &conv_b,
                },
                SafetensorsEntry {
                    name: "fc.w",
                    dtype: TensorDType::F32,
                    shape: &[3, 2],
                    bytes: &fc_w,
                },
            ],
            &BTreeMap::new(),
        )
        .expect("safetensors");
        let digest = sha256_hex(&weights);
        let manifest = format!(
            r#"{{
                "schema_version": 1,
                "name": "synth-{lang}",
                "license": "Apache-2.0",
                "languages": ["{lang}"],
                "recognizer": {{
                    "weights_file": "rec.safetensors",
                    "sha256": "{digest}",
                    "input_height": 4,
                    "input_width": 8,
                    "input_channels": 1,
                    "alphabet": ["", "{token}", "?"],
                    "blank_index": 0,
                    "layers": [
                        {{"type": "conv2d", "weight": "c.w", "bias": "c.b"}},
                        {{"type": "relu"}},
                        {{"type": "adaptive_avg_pool_2d", "output_size": [1, 3]}},
                        {{"type": "flatten_to_sequence"}},
                        {{"type": "linear", "weight": "fc.w"}}
                    ]
                }}
            }}"#
        );
        (manifest.into_bytes(), weights)
    };

    // `eng` has low confidence (`logit_margin = 0.4` -> softmax ~ 0.43), while `deu` has high
    // confidence (`logit_margin = 6.0` -> softmax ~ 0.995) emitting "UE".
    let (eng_manifest, eng_weights) = make_bundle("eng", "E", 0.4);
    let (deu_manifest, deu_weights) = make_bundle("deu", "U", 6.0);

    let mut mem = MemoryModelSource::new("multi-lang");
    mem.insert("eng/manifest.json", eng_manifest.clone());
    mem.insert("eng/rec.safetensors", eng_weights.clone());
    mem.insert("deu/manifest.json", deu_manifest);
    mem.insert("deu/rec.safetensors", deu_weights);

    let mut store = ModelStore::new();
    store.add_source(Arc::new(mem));
    let engine = NeuralOcrEngine::new(store);

    let font = make_distinct_ttf_font();
    let dl = make_scanned_page(&font, "O", Rect::new(0.0, 0.0, 120.0, 60.0), 72.0);
    let mut ropts = RenderOptions::for_resolution(72.0);
    ropts.space = ColorSpace::device_gray();
    ropts.splitting = Splitting::Whole;
    let pixmap = Renderer::new(ropts).render(&dl).expect("pixmap");

    let mut opts = OcrOptions::for_language("eng+deu").expect("eng+deu");
    opts.deskew = DeskewMode::Off;
    opts.orientation = OrientationMode::Keep;
    let res = engine
        .recognize_pixmap(&pixmap, &opts)
        .expect("multi-lang ocr");
    assert_eq!(res.plain_text(), "U");
    assert_eq!(
        res.blocks[0].lines[0].language.as_deref(),
        Some("de"),
        "winning line should record German BCP 47 tag"
    );

    // Requesting `eng+fra` when `fra` is missing must report `fra` rather than silently using `eng`.
    let missing_opts = OcrOptions::for_language("eng+fra").expect("eng+fra");
    let err = engine
        .recognize_pixmap(&pixmap, &missing_opts)
        .expect_err("missing fra must fail");
    assert!(
        matches!(err, OcrError::ModelNotInstalled { ref language, .. } if language == "fra"),
        "unexpected error: {err:?}"
    );
}
