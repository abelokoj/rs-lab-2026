//! Creating PDF documents from [`rupdf_display`] events, from any [`PagedDocument`](rupdf_display::PagedDocument),
//! or programmatically through [`PdfBuilder`].
//!
//! - [`PdfWriter`] streams pages into any [`std::io::Write`] sink without keeping every page in
//!   memory, matching the `DocumentWriter` call shape (`begin_page`, `end_page`, `add_page`,
//!   `finish`). It emits compact content streams, expands strokes PDF lacks (triangle caps,
//!   miter-clip joins, distinct start/dash/end caps), subsets and embeds CID-keyed fonts with
//!   `/ToUnicode` and `/ActualText`, embeds Type 3 glyph programs and color glyphs, encodes all
//!   shading kinds and tiling patterns, passes through or compresses images, deduplicates shared
//!   resources, and supports deterministic byte-for-byte output.
//! - [`convert_document`] and [`convert_document_pages`] turn any [`PagedDocument`](rupdf_display::PagedDocument)
//!   into a PDF while preserving metadata, outlines, page labels, named destinations, and links.
//! - [`PdfBuilder`] and [`PageBuilder`] construct PDFs by hand or insert pages, fonts, and images
//!   into an existing [`File`](crate::syntax::File) through [`Edit`](crate::syntax::Edit).
//! - [`StructureBuilder`] builds tagged PDF trees (`/StructTreeRoot`, `/ParentTree`, `/RoleMap`,
//!   `/Alt`, `/Lang`, `/Artifact`, and table `TH`/`Scope` headers).
//! - [`XmpPacket`] reads, edits, and writes XMP metadata packets, and [`check_conformance`]
//!   validates `PDF/A-1b`, `2b`, `2u`, `3b`, `4` and `PDF/UA-1`, `2` profiles in plain language.
//! - [`OcrPage`], [`emit_ocr_events`], and [`add_ocr_layer_to_page`] build invisible searchable
//!   OCR text layers (`3 Tr`) aligned to word bounding boxes.

mod builder;
mod conformance;
mod document;
mod error;
mod fonts;
mod json_qdf;
mod navigation;
mod objects;
mod ocr;
mod options;
mod page_device;
mod pdfx;
mod resources;
mod stroke;
mod structure;
mod xmp;

pub use builder::{FontHandle, ImageHandle, PageBuilder, PdfBuilder};
pub use conformance::{ConformanceReport, ConformanceViolation, check_conformance};
pub use document::{PdfWriter, convert_document, convert_document_pages};
pub use error::WritePdfError;
pub use fonts::StandardFont;
pub use json_qdf::{
    JsonLayout, LinearizationReport, PdfJsonOptions, StreamJsonMode, check_linearization,
    copy_encryption_settings, externalize_inline_images, fix_qdf, json_to_pdf, pdf_to_json,
    read_page_thumbnail, remove_page_thumbnails, remove_usage_restrictions, update_from_json,
    write_page_thumbnail, write_qdf,
};
pub use ocr::{OcrLayerOptions, OcrLine, OcrPage, OcrWord, add_ocr_layer_to_page, emit_ocr_events};
pub use options::{
    Conformance, ConformanceMode, DocumentMetadata, Duplex, ImageCompression, OutputIntentSpec,
    PageLayout, PageMode, PdfALevel, PdfUaLevel, PdfWriteOptions, PrintScaling, ReadingDirection,
    Trapped, ViewerPreferences,
};
pub use pdfx::{ExtendedProfile, PdfXLevel, PdfXOptions, check_extended_conformance, prepare_pdfx};
pub use structure::{StructureAttributes, StructureBuilder, StructureNodeId, TableScope};
pub use xmp::XmpPacket;

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<WritePdfError>();
    assert_shared::<PdfALevel>();
    assert_shared::<PdfUaLevel>();
    assert_shared::<Conformance>();
    assert_shared::<ConformanceMode>();
    assert_shared::<ConformanceViolation>();
    assert_shared::<ConformanceReport>();
    assert_shared::<ImageCompression>();
    assert_shared::<OutputIntentSpec>();
    assert_shared::<Trapped>();
    assert_shared::<DocumentMetadata>();
    assert_shared::<PageLayout>();
    assert_shared::<PageMode>();
    assert_shared::<ReadingDirection>();
    assert_shared::<PrintScaling>();
    assert_shared::<Duplex>();
    assert_shared::<ViewerPreferences>();
    assert_shared::<PdfWriteOptions>();
    assert_shared::<XmpPacket>();
    assert_shared::<TableScope>();
    assert_shared::<StructureAttributes>();
    assert_shared::<StructureNodeId>();
    assert_shared::<StructureBuilder>();
    assert_shared::<StandardFont>();
    assert_shared::<OcrWord>();
    assert_shared::<OcrLine>();
    assert_shared::<OcrPage>();
    assert_shared::<OcrLayerOptions>();
    assert_shared::<FontHandle>();
    assert_shared::<ImageHandle>();
    assert_shared::<PdfBuilder>();
    assert_shared::<PdfWriter<Vec<u8>>>();
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_codec::image::encode::jpeg as encode_jpeg;
    use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
    use rupdf_color::{
        ColorParams, ColorSpace, DeviceNAttributes, IccVersion, Overprint, TintTransform,
    };
    use rupdf_core::{CancelToken, Matrix, Path, Point, Quad, Rect};
    use rupdf_display::{
        Backdrop, BlendMode, ColorFunction, Destination, DestinationView, DisplayList,
        EncodedImage, EncodedKind, Event, FillRule, GlyphDrawing, GlyphProgram, Group, Image,
        ImageKind, ImageRequest, ImageSource, ImageSourceError, LineCap, LineJoin, Link,
        LinkTarget, Mask, MaskKind, Mesh, MeshPart, MeshVertex, MetadataKey, MetatextKind,
        OutlineItem, PageOptions, PagedDocument, Paint, Raster, RasterSamples, Shading,
        ShadingKind, StrokeStyle, StructureRole, Text, TextFont, TextSpan, Tile,
    };
    use rupdf_font::cmap::NoCMaps;
    use rupdf_font::{Font, FontLibrary, GlyphId, ShapeOptions, WritingMode, shape};

    use super::*;
    use crate::PdfDocument;
    use crate::resource::LoaderOptions;
    use crate::syntax::{
        Edit, File, FileSpec, LabelRange, LabelStyle, Name, Object, OpenOptions, PdfDate,
        PdfVersion,
    };

    fn open_file(bytes: Vec<u8>) -> File {
        File::open(Arc::from(bytes), &OpenOptions::default()).expect("valid written PDF")
    }

    fn open_doc(file: File) -> PdfDocument {
        let options = LoaderOptions {
            fonts: Arc::new(FontLibrary::new()),
            cmaps: Arc::new(NoCMaps),
        };
        PdfDocument::new(file, options)
    }

    /// Minimal valid TrueType font builder for self-contained unit tests.
    fn make_test_font(name: &str, chars: &str) -> Font {
        let mut unique = Vec::new();
        for ch in chars.chars() {
            if !unique.contains(&ch) {
                unique.push(ch);
            }
        }
        let glyphs: Vec<(char, Vec<(i16, i16)>)> = unique
            .into_iter()
            .enumerate()
            .map(|(idx, ch)| {
                let side = 300 + (idx as i16 % 20) * 10;
                (
                    ch,
                    vec![(80, 0), (80, side), (80 + side, side), (80 + side, 0)],
                )
            })
            .collect();
        let count = u16::try_from(glyphs.len() + 1).expect("small glyph count");
        let words =
            |vals: &[i16]| -> Vec<u8> { vals.iter().flat_map(|v| v.to_be_bytes()).collect() };

        let mut glyf = Vec::new();
        let mut loca = vec![0_u8; 8]; // glyph 0 is empty
        for (_, pts) in &glyphs {
            let mut g = words(&[1, 80, 0, 500, 500, (pts.len() - 1) as i16, 0]);
            g.extend(std::iter::repeat_n(1_u8, pts.len()));
            let mut px = 0_i16;
            for &(x, _) in pts {
                g.extend((x - px).to_be_bytes());
                px = x;
            }
            let mut py = 0_i16;
            for &(_, y) in pts {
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
        head[36..44].copy_from_slice(&words(&[0, -200, 600, 800]));
        head[51] = 1; // 32-bit loca offsets

        let mut hhea = vec![0_u8; 36];
        hhea[..8].copy_from_slice(&words(&[1, 0, 800, -200]));
        hhea[34..36].copy_from_slice(&count.to_be_bytes());

        let mut hmtx = [600_u16.to_be_bytes(), [0, 0]].concat();
        for _ in &glyphs {
            hmtx.extend(600_u16.to_be_bytes());
            hmtx.extend(80_i16.to_be_bytes());
        }

        let mut maxp = vec![0_u8; 32];
        maxp[..4].copy_from_slice(&[0, 1, 0, 0]);
        maxp[4..6].copy_from_slice(&count.to_be_bytes());
        maxp[7] = 64;
        maxp[9] = 1;
        maxp[15] = 2;

        // Format 12 cmap (platform 3, encoding 10).
        let mut codes: Vec<(u32, u32)> = (1_u32..)
            .zip(&glyphs)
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

        // Minimal `name` table with family (1) and PostScript name (6).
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
        Font::from_bytes(Arc::from(sfnt), 0).expect("valid test TrueType font")
    }

    fn make_text_event(font: &Font, text: &str, size: f32, origin: Point, paint: Paint) -> Event {
        let shaped = shape(font, text, &ShapeOptions::default());
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::new(size, 0.0, 0.0, -size, 0.0, 0.0),
            WritingMode::Horizontal,
        );
        let mut x = origin.x;
        for (i, sg) in shaped.iter().enumerate() {
            let end = shaped
                .get(i + 1)
                .map_or(text.len(), |n| n.cluster.max(sg.cluster));
            let slice = text.get(sg.cluster..end.min(text.len())).unwrap_or("");
            span.push(
                Some(sg.glyph),
                Point::new(x, origin.y),
                sg.x_advance,
                sg.glyph.0,
                slice,
            );
            x += sg.x_advance * size;
        }
        Event::FillText {
            text: Arc::new(Text { spans: vec![span] }),
            transform: Matrix::IDENTITY,
            paint,
        }
    }

    struct MemImage {
        raster: Arc<Raster>,
        encoded: Option<EncodedImage>,
    }

    impl ImageSource for MemImage {
        fn decode(
            &self,
            _request: ImageRequest,
            _cancel: &CancelToken,
        ) -> Result<Arc<Raster>, ImageSourceError> {
            Ok(Arc::clone(&self.raster))
        }

        fn encoded(&self) -> Option<EncodedImage> {
            self.encoded.clone()
        }
    }

    struct LinearRgbFunc;
    impl ColorFunction for LinearRgbFunc {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            let t = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            if output.len() >= 3 {
                output[0] = t;
                output[1] = 0.5;
                output[2] = 1.0 - t;
            }
        }
    }

    struct Plane2dFunc;
    impl ColorFunction for Plane2dFunc {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            let x = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let y = input.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            if output.len() >= 3 {
                output[0] = x;
                output[1] = y;
                output[2] = 0.25;
            }
        }
    }

    struct InvertTransfer;
    impl ColorFunction for InvertTransfer {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            if let Some(slot) = output.first_mut() {
                *slot = 1.0 - input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            }
        }
    }

    struct SpotTint;
    impl TintTransform for SpotTint {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            let t = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            if output.len() >= 3 {
                output[0] = 1.0;
                output[1] = 1.0 - 0.8 * t;
                output[2] = 1.0 - t;
            }
        }
    }

    struct DuoTint;
    impl TintTransform for DuoTint {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            let a = input.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let b = input.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
            if output.len() >= 3 {
                output[0] = 1.0 - a;
                output[1] = 1.0 - b;
                output[2] = 1.0 - 0.5 * (a + b);
            }
        }
    }

    struct SimpleType3Program;
    impl GlyphProgram for SimpleType3Program {
        fn name(&self) -> &str {
            "CustomT3"
        }

        fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
            Rect::new(0.0, 0.0, 0.6, 0.7)
        }

        fn glyph(&self, _glyph: GlyphId) -> Option<GlyphDrawing> {
            let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 1.0, 1.0));
            let mut p = Path::new();
            p.rect(Rect::new(0.1, 0.1, 0.5, 0.6));
            b.push(Event::FillPath {
                path: Arc::new(p),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
            Some(GlyphDrawing::Shape(Arc::new(b.finish())))
        }
    }

    #[test]
    fn round_trips_paths_expanded_strokes_and_clips() {
        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 400.0, 300.0))
                .expect("page");
            let mut rect = Path::new();
            rect.rect(Rect::new(20.0, 20.0, 120.0, 80.0));
            dev.event(&Event::FillPath {
                path: Arc::new(rect),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.2, 0.4, 0.8),
            })
            .expect("fill");

            // Stroke using Triangle caps and MiterClip join -> expanded to filled outline.
            let mut zig = Path::new();
            zig.move_to(Point::new(40.0, 140.0))
                .line_to(Point::new(200.0, 140.0))
                .line_to(Point::new(40.0, 160.0));
            let style = StrokeStyle {
                width: 12.0,
                start_cap: LineCap::Triangle,
                end_cap: LineCap::Triangle,
                join: LineJoin::MiterClip,
                miter_limit: 2.0,
                ..StrokeStyle::default()
            };
            dev.event(&Event::StrokePath {
                path: Arc::new(zig.clone()),
                style: Arc::new(style.clone()),
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.9, 0.1, 0.1),
            })
            .expect("expanded stroke");

            // ClipStrokePath + PopClip.
            dev.event(&Event::ClipStrokePath {
                path: Arc::new(zig),
                style: Arc::new(style),
                transform: Matrix::IDENTITY,
            })
            .expect("clip stroke");
            let mut inner = Path::new();
            inner.rect(Rect::new(0.0, 0.0, 400.0, 300.0));
            dev.event(&Event::FillPath {
                path: Arc::new(inner),
                rule: FillRule::EvenOdd,
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.5),
            })
            .expect("clipped fill");
            dev.event(&Event::PopClip).expect("pop");
        }
        let bytes = writer.finish().expect("finishes");
        let file = open_file(bytes);
        assert_eq!(file.page_count(), 1);
        let doc = open_doc(file);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("interprets back");
        assert!(list.bounds().width() == 400.0 && list.bounds().height() == 300.0);
        let fill_count = list
            .events()
            .filter(|e| matches!(e, Event::FillPath { .. }))
            .count();
        assert!(
            fill_count >= 3,
            "expected rect + expanded stroke + clipped fill"
        );
    }

    #[test]
    fn embeds_subset_cid_font_tounicode_actual_text_type3_and_deduplicates() {
        let font = make_test_font("DemoFont", " HelloWorld!");
        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 400.0, 200.0))
                .expect("page 1");
            dev.event(&make_text_event(
                &font,
                "Hello World!",
                18.0,
                Point::new(36.0, 72.0),
                Paint::gray(0.0),
            ))
            .expect("text");

            // Same glyph ID with divergent text triggers /ActualText wrapping.
            let mut span = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::new(18.0, 0.0, 0.0, -18.0, 0.0, 0.0),
                WritingMode::Horizontal,
            );
            let h_gid = font.glyph_for_char('H').expect("H glyph");
            span.push(Some(h_gid), Point::new(36.0, 110.0), 0.6, h_gid.0, "CUSTOM");
            dev.event(&Event::FillText {
                text: Arc::new(Text { spans: vec![span] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            })
            .expect("actual text");

            // Type 3 glyph program.
            let mut t3_span = TextSpan::new(
                TextFont::Program(Arc::new(SimpleType3Program)),
                Matrix::new(24.0, 0.0, 0.0, -24.0, 0.0, 0.0),
                WritingMode::Horizontal,
            );
            t3_span.push(Some(GlyphId(1)), Point::new(36.0, 150.0), 0.6, 1, "X");
            dev.event(&Event::FillText {
                text: Arc::new(Text {
                    spans: vec![t3_span],
                }),
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.1, 0.5, 0.2),
            })
            .expect("type 3");
        }
        // Second page reuses the exact same font (deduplication).
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 400.0, 200.0))
                .expect("page 2");
            dev.event(&make_text_event(
                &font,
                "Hello",
                14.0,
                Point::new(20.0, 50.0),
                Paint::gray(0.0),
            ))
            .expect("text page 2");
        }

        let bytes = writer.finish().expect("finishes");
        let file = open_file(bytes);
        assert_eq!(file.page_count(), 2);

        // Verify exactly ONE Type0 font object and ONE Type3 font object exist (deduplicated).
        let mut type0_count = 0usize;
        let mut type3_count = 0usize;
        for id in file.object_ids() {
            if let Some(d) = file.object(id).as_dict()
                && d.is_type("Font")
            {
                match file.get(d, "Subtype").as_name().map(|n| n.as_bytes()) {
                    Some(b"Type0") => {
                        type0_count += 1;
                        assert!(d.contains_key("ToUnicode"));
                    }
                    Some(b"Type3") => type3_count += 1,
                    _ => {}
                }
            }
        }
        assert_eq!(type0_count, 1);
        assert_eq!(type3_count, 1);

        // Round-trip through PdfDocument and confirm extracted text includes "Hello World!".
        let doc = open_doc(file);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("reads page 0");
        let mut collected = String::new();
        for ev in list.events() {
            if let Event::FillText { text, .. } = ev {
                for span in &text.spans {
                    collected.push_str(span.text());
                }
            }
        }
        assert!(collected.contains("Hello World!"), "got {collected:?}");
    }

    #[test]
    fn writes_all_shadings_patterns_images_masks_groups_colors_and_layers() {
        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 500.0, 500.0))
                .expect("page");

            // Optional content layer.
            dev.event(&Event::BeginLayer(Arc::from("Artwork")))
                .expect("layer");

            // Axial, Radial, Function, Triangle Mesh, and Patch Mesh shadings.
            let shadings = [
                Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: Some(Rect::new(0.0, 0.0, 100.0, 100.0)),
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Axial {
                        start: Point::new(0.0, 0.0),
                        end: Point::new(100.0, 0.0),
                        domain: [0.0, 1.0],
                        extend_start: true,
                        extend_end: true,
                        color: Arc::new(LinearRgbFunc),
                    },
                },
                Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: None,
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Radial {
                        start: Point::new(50.0, 50.0),
                        start_radius: 5.0,
                        end: Point::new(50.0, 50.0),
                        end_radius: 40.0,
                        domain: [0.0, 1.0],
                        extend_start: false,
                        extend_end: true,
                        color: Arc::new(LinearRgbFunc),
                    },
                },
                Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: None,
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Function {
                        domain: Rect::new(0.0, 0.0, 1.0, 1.0),
                        matrix: Matrix::scale(50.0, 50.0),
                        color: Arc::new(Plane2dFunc),
                    },
                },
                Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: None,
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Mesh(Mesh {
                        parts: Arc::from([MeshPart::Triangle([
                            MeshVertex {
                                point: Point::new(10.0, 10.0),
                                color: Arc::from([1.0, 0.0, 0.0]),
                            },
                            MeshVertex {
                                point: Point::new(60.0, 10.0),
                                color: Arc::from([0.0, 1.0, 0.0]),
                            },
                            MeshVertex {
                                point: Point::new(35.0, 60.0),
                                color: Arc::from([0.0, 0.0, 1.0]),
                            },
                        ])]),
                        color: None,
                    }),
                },
                Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: None,
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Mesh(Mesh {
                        parts: Arc::from([MeshPart::Patch {
                            points: Box::new(std::array::from_fn(|i| {
                                Point::new((i % 4) as f32 * 20.0, (i / 4) as f32 * 20.0)
                            })),
                            colors: Box::new([
                                Arc::from([1.0, 0.0, 0.0]),
                                Arc::from([0.0, 1.0, 0.0]),
                                Arc::from([0.0, 0.0, 1.0]),
                                Arc::from([1.0, 1.0, 0.0]),
                            ]),
                        }]),
                        color: None,
                    }),
                },
            ];
            for sh in shadings {
                dev.event(&Event::FillShading {
                    shading: Arc::new(sh),
                    transform: Matrix::IDENTITY,
                    alpha: 1.0,
                    params: ColorParams::default(),
                })
                .expect("shading");
            }

            // Tiling pattern.
            dev.event(&Event::BeginTile(Arc::new(Tile {
                area: Rect::new(0.0, 0.0, 100.0, 100.0),
                cell: Rect::new(0.0, 0.0, 10.0, 10.0),
                x_step: 10.0,
                y_step: 10.0,
                transform: Matrix::translate(200.0, 20.0),
                id: 1,
            })))
            .expect("tile");
            let mut dot = Path::new();
            dot.rect(Rect::new(202.0, 22.0, 206.0, 26.0));
            dev.event(&Event::FillPath {
                path: Arc::new(dot),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.1, 0.2, 0.3),
            })
            .expect("tile cell");
            dev.event(&Event::EndTile).expect("end tile");

            // Transparency group + blend mode + Luminosity soft mask with transfer function.
            dev.event(&Event::BeginMask(Arc::new(Mask {
                area: Rect::new(10.0, 10.0, 120.0, 120.0),
                transform: Matrix::IDENTITY,
                kind: MaskKind::Luminosity(Some(Backdrop {
                    space: ColorSpace::device_rgb(),
                    components: Arc::from([0.0, 0.0, 0.0]),
                })),
                transfer: Some(Arc::new(InvertTransfer)),
            })))
            .expect("mask");
            let mut mrect = Path::new();
            mrect.rect(Rect::new(10.0, 10.0, 120.0, 120.0));
            dev.event(&Event::FillPath {
                path: Arc::new(mrect),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.5),
            })
            .expect("mask fill");
            dev.event(&Event::EndMask).expect("end mask");

            dev.event(&Event::BeginGroup(Arc::new(Group {
                area: Rect::new(10.0, 10.0, 120.0, 120.0),
                transform: Matrix::IDENTITY,
                space: Some(ColorSpace::device_rgb()),
                isolated: true,
                knockout: false,
                blend_mode: BlendMode::Multiply,
                alpha: 0.75,
            })))
            .expect("group");

            // Separation, DeviceN, ICCBased, CalRGB, Lab, Indexed color spaces + Overprint.
            let icc_bytes = ColorSpace::device_rgb()
                .to_icc(IccVersion::V4)
                .expect("sRGB ICC");
            let spaces = [
                (
                    ColorSpace::from_icc(&icc_bytes, 3).expect("ICC"),
                    vec![0.3_f32, 0.6, 0.9],
                ),
                (
                    ColorSpace::separation(
                        vec!["PantoneRed".to_owned()],
                        ColorSpace::device_rgb(),
                        Arc::new(SpotTint),
                    ),
                    vec![0.8_f32],
                ),
                (
                    ColorSpace::device_n(
                        vec!["InkA".to_owned(), "InkB".to_owned()],
                        ColorSpace::device_rgb(),
                        Arc::new(DuoTint),
                        DeviceNAttributes {
                            n_channel: true,
                            ..DeviceNAttributes::default()
                        },
                    ),
                    vec![0.4_f32, 0.6],
                ),
                (
                    ColorSpace::lab(
                        [0.9642, 1.0, 0.8249],
                        [0.0; 3],
                        [-100.0, 100.0, -100.0, 100.0],
                    ),
                    vec![50.0_f32, 20.0, -10.0],
                ),
                (
                    ColorSpace::indexed(ColorSpace::device_rgb(), 1, vec![255, 0, 0, 0, 0, 255]),
                    vec![1.0_f32],
                ),
            ];
            for (space, comps) in spaces {
                let mut p = Path::new();
                p.rect(Rect::new(20.0, 20.0, 50.0, 50.0));
                let mut paint = Paint::new(space, comps);
                paint.params.overprint = Overprint::OnPreserveZero;
                dev.event(&Event::FillPath {
                    path: Arc::new(p),
                    rule: FillRule::NonZero,
                    transform: Matrix::IDENTITY,
                    paint,
                })
                .expect("special color");
            }
            dev.event(&Event::EndGroup).expect("end group");
            dev.event(&Event::PopClip).expect("pop mask");

            // JPEG pass-through image + RGBA Flate image + 1-bit CCITT/Flate image + Stencil.
            let jpeg_src_data = ImageData {
                width: 8,
                height: 8,
                bits_per_component: 8,
                model: SampleModel::Rgb,
                alpha: AlphaMode::None,
                stride: 24,
                data: vec![128_u8; 8 * 8 * 3],
                icc: None,
                dpi: None,
                orientation: 1,
            };
            let jpeg_bytes = encode_jpeg(&jpeg_src_data, 85).expect("encodes JPEG");
            let jpeg_img = Image::new(
                (8, 8),
                8,
                ImageKind::Color(ColorSpace::device_rgb()),
                Arc::new(MemImage {
                    raster: Arc::new(Raster {
                        width: 8,
                        height: 8,
                        components: 3,
                        has_alpha: false,
                        samples: RasterSamples::Eight(vec![128; 8 * 8 * 3]),
                    }),
                    encoded: Some(EncodedImage {
                        kind: EncodedKind::Jpeg,
                        data: Arc::from(jpeg_bytes),
                    }),
                }),
            );
            // Draw the same JPEG twice to exercise image deduplication.
            for x in [20.0_f32, 100.0] {
                dev.event(&Event::FillImage {
                    image: jpeg_img.clone(),
                    transform: Matrix::new(40.0, 0.0, 0.0, -40.0, x, 300.0),
                    alpha: 1.0,
                    params: ColorParams::default(),
                })
                .expect("jpeg");
            }

            let stencil_img = Image::new(
                (4, 4),
                8,
                ImageKind::Stencil,
                Arc::new(MemImage {
                    raster: Arc::new(Raster {
                        width: 4,
                        height: 4,
                        components: 1,
                        has_alpha: false,
                        samples: RasterSamples::Eight(vec![
                            255, 0, 255, 0, 0, 255, 0, 255, 255, 0, 255, 0, 0, 255, 0, 255,
                        ]),
                    }),
                    encoded: None,
                }),
            );
            dev.event(&Event::FillStencil {
                image: stencil_img,
                transform: Matrix::new(32.0, 0.0, 0.0, -32.0, 180.0, 300.0),
                paint: Paint::rgb(0.0, 0.0, 0.0),
            })
            .expect("stencil");

            dev.event(&Event::EndLayer).expect("end layer");
        }
        let bytes = writer.finish().expect("finishes");
        let file = open_file(bytes);
        assert!(file.root().contains_key("OCProperties"));

        // Confirm JPEG pass-through produced DCTDecode and was deduplicated to 1 XObject.
        let mut dct_images = 0usize;
        let mut shading_types = Vec::new();
        for id in file.object_ids() {
            let obj = file.object(id);
            if let Object::Stream(s) = &obj
                && file.stream_filters(s).iter().any(|f| f.name == "DCTDecode")
            {
                dct_images += 1;
            }
            if let Some(d) = obj.as_dict()
                && let Some(st) = file.get(d, "ShadingType").as_int()
            {
                shading_types.push(st);
            }
        }
        assert_eq!(dct_images, 1, "identical JPEG should be deduplicated");
        for expected in [1_i64, 2, 3, 4, 7] {
            assert!(
                shading_types.contains(&expected),
                "missing ShadingType {expected} in {shading_types:?}"
            );
        }
    }

    #[test]
    fn navigation_streaming_70_pages_determinism_and_convert_document() {
        let make_doc = || -> Vec<u8> {
            let opts = PdfWriteOptions {
                deterministic: true,
                metadata: DocumentMetadata {
                    title: Some("Streaming Navigation Test".to_owned()),
                    author: Some("RuPDF".to_owned()),
                    created: PdfDate::parse("D:20260501120000Z"),
                    ..DocumentMetadata::default()
                },
                viewer_preferences: ViewerPreferences {
                    display_doc_title: true,
                    page_layout: Some(PageLayout::TwoPageLeft),
                    page_mode: Some(PageMode::UseOutlines),
                    duplex: Some(Duplex::FlipLongEdge),
                    ..ViewerPreferences::default()
                },
                ..PdfWriteOptions::default()
            };

            let mut writer = PdfWriter::to_vec(opts).expect("starts");
            // Stream 70 pages (crosses the 64-page 2-level branch fanout).
            for i in 0..70 {
                let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 200.0, 300.0));
                let mut r = Path::new();
                r.rect(Rect::new(10.0, 10.0, 30.0 + (i % 10) as f32, 40.0));
                b.push(Event::FillPath {
                    path: Arc::new(r),
                    rule: FillRule::NonZero,
                    transform: Matrix::IDENTITY,
                    paint: Paint::gray(0.2),
                });
                let links = if i == 0 {
                    vec![
                        // Forward internal link to page 69!
                        Link {
                            areas: vec![Quad::from_rect(Rect::new(10.0, 10.0, 80.0, 30.0))],
                            target: LinkTarget::Internal(Destination::page_top(69)),
                            description: Some("Jump to last page".to_owned()),
                        },
                        Link {
                            areas: vec![Quad::from_rect(Rect::new(10.0, 40.0, 80.0, 60.0))],
                            target: LinkTarget::Uri("https://example.org".to_owned()),
                            description: Some("Example website".to_owned()),
                        },
                    ]
                } else {
                    Vec::new()
                };
                writer.add_page_with(&b.finish(), &links).expect("page");
            }
            writer.set_outline(vec![OutlineItem {
                title: "End".to_owned(),
                target: Some(LinkTarget::Internal(Destination {
                    page: 69,
                    view: DestinationView::Fit,
                })),
                open: true,
                bold: true,
                italic: false,
                color: Some([0.0, 0.0, 1.0]),
                children: Vec::new(),
            }]);
            writer.set_page_labels(vec![
                LabelRange {
                    first_page: 0,
                    style: Some(LabelStyle::LowerRoman),
                    prefix: String::new(),
                    start: 1,
                },
                LabelRange {
                    first_page: 2,
                    style: Some(LabelStyle::Decimal),
                    prefix: "P-".to_owned(),
                    start: 1,
                },
            ]);
            writer.add_named_destination("fin", Destination::page_top(69));
            let mut spec = FileSpec::default();
            spec.name = "notes.txt".to_owned();
            spec.mime_type = Some("text/plain".to_owned());
            spec.relationship = Some(Name::new("Supplement"));
            writer.add_attachment(spec, b"hello attachment".to_vec());
            writer.finish().expect("finishes")
        };

        let bytes_a = make_doc();
        let bytes_b = make_doc();
        assert_eq!(
            bytes_a, bytes_b,
            "deterministic output must be byte-for-byte identical"
        );

        let file = open_file(bytes_a);
        assert_eq!(file.page_count(), 70);
        assert_eq!(file.page_label(0), "i");
        assert_eq!(file.page_label(2), "P-1");
        assert_eq!(file.attachments().len(), 1);

        let src_doc = open_doc(file);
        assert_eq!(src_doc.outline().len(), 1);
        assert_eq!(src_doc.links(0).expect("links").len(), 2);
        assert_eq!(src_doc.named_destination("fin").map(|d| d.page), Some(69));
        assert_eq!(
            src_doc.metadata(MetadataKey::Title).as_deref(),
            Some("Streaming Navigation Test")
        );

        // Convert selected pages (pages 0 and 69 -> remapped to 0 and 1) into a new PDF.
        let converted = convert_document_pages(
            &src_doc,
            Some(&[0, 69]),
            Vec::new(),
            PdfWriteOptions::default(),
        )
        .expect("converts");
        let conv_file = open_file(converted);
        assert_eq!(conv_file.page_count(), 2);
        let conv_doc = open_doc(conv_file);
        let conv_links = conv_doc.links(0).expect("converted links");
        assert_eq!(conv_links.len(), 2);
        assert!(matches!(
            conv_links[0].target,
            LinkTarget::Internal(Destination { page: 1, .. })
        ));
    }

    #[test]
    fn builder_creates_new_pdf_and_edits_existing_file_with_tags_and_table() {
        let font = make_test_font("BuilderSans", " TitleNameScoreAda100");
        let mut builder = PdfBuilder::new();
        let f_handle = builder.add_font(font);
        let std_handle = builder
            .add_standard_font(StandardFont::Helvetica)
            .expect("std font");
        let meta = DocumentMetadata {
            title: Some("Tagged Report".to_owned()),
            language: Some("en-US".to_owned()),
            ..DocumentMetadata::default()
        };
        builder.set_metadata(meta);

        builder
            .add_page(Rect::new(0.0, 0.0, 400.0, 300.0), |page| {
                page.begin_tag(
                    Some(StructureRole::H1),
                    "MainTitle",
                    StructureAttributes::default(),
                );
                page.draw_text(
                    f_handle,
                    18.0,
                    Point::new(30.0, 40.0),
                    "Title",
                    &Paint::gray(0.0),
                )?;
                page.end_tag();

                // Accessible Table with TH /Scope and TD /Headers.
                page.begin_table(Some("Scores"))
                    .begin_table_head()
                    .begin_table_row()
                    .begin_table_header(TableScope::Column, Some("h-name"));
                page.draw_text(
                    f_handle,
                    12.0,
                    Point::new(30.0, 80.0),
                    "Name",
                    &Paint::gray(0.0),
                )?;
                page.end_tag()
                    .begin_table_header(TableScope::Column, Some("h-score"));
                page.draw_text(
                    f_handle,
                    12.0,
                    Point::new(120.0, 80.0),
                    "Score",
                    &Paint::gray(0.0),
                )?;
                page.end_tag()
                    .end_tag() // TR
                    .end_tag() // THead
                    .begin_table_body()
                    .begin_table_row()
                    .begin_table_cell(&["h-name"]);
                page.draw_text(
                    f_handle,
                    12.0,
                    Point::new(30.0, 100.0),
                    "Ada",
                    &Paint::gray(0.0),
                )?;
                page.end_tag().begin_table_cell(&["h-score"]);
                page.draw_text(
                    f_handle,
                    12.0,
                    Point::new(120.0, 100.0),
                    "100",
                    &Paint::gray(0.0),
                )?;
                page.end_tag()
                    .end_tag() // TR
                    .end_tag() // TBody
                    .end_tag(); // Table

                page.begin_artifact();
                page.draw_text(
                    std_handle,
                    9.0,
                    Point::new(30.0, 280.0),
                    "Page 1",
                    &Paint::gray(0.5),
                )?;
                page.end_artifact();
                Ok(())
            })
            .expect("page");

        let bytes = builder.finish_bytes().expect("writes");
        let file = open_file(bytes);
        assert_eq!(file.page_count(), 1);
        let root = file.root();
        assert!(root.contains_key("StructTreeRoot"));
        let sr = file.get(&root, "StructTreeRoot");
        let sr_dict = sr.as_dict().expect("StructTreeRoot dict");
        assert!(sr_dict.contains_key("ParentTree"));
        // Custom tag "MainTitle" mapped to standard role "H1" in /RoleMap.
        let role_map = file.get(sr_dict, "RoleMap");
        assert_eq!(
            role_map.as_dict().and_then(|d| file
                .get(d, "MainTitle")
                .as_name()
                .map(|n| n.as_bytes().to_vec())),
            Some(b"H1".to_vec())
        );

        // Now edit the existing file to append a second page with an image.
        let mut edit_builder = PdfBuilder::from_file(&file);
        let img_data = ImageData {
            width: 4,
            height: 4,
            bits_per_component: 8,
            model: SampleModel::Rgb,
            alpha: AlphaMode::None,
            stride: 12,
            data: vec![200_u8; 4 * 4 * 3],
            icc: None,
            dpi: None,
            orientation: 1,
        };
        let jpeg = encode_jpeg(&img_data, 80).expect("jpeg");
        let ih = edit_builder.add_image_bytes(&jpeg).expect("adds image");
        assert_eq!(edit_builder.image_size(ih), Some((4, 4)));
        edit_builder
            .add_page(Rect::new(0.0, 0.0, 200.0, 200.0), |page| {
                page.draw_image(ih, Rect::new(10.0, 10.0, 90.0, 90.0))?;
                Ok(())
            })
            .expect("appends page");
        let updated = open_file(edit_builder.finish_bytes().expect("writes updated"));
        assert_eq!(updated.page_count(), 2);
    }

    #[test]
    fn conformance_passes_valid_pdf_a_and_ua_and_refuses_violations() {
        let font = make_test_font("ArchivalSans", " HeadingBodyTextFigure");

        // 1. Valid PDF/A-1b (v1.4, no transparency, ICC v2 OutputIntent, embedded font).
        let opts_1b = PdfWriteOptions {
            conformance: Some(Conformance::pdf_a(PdfALevel::A1b)),
            metadata: DocumentMetadata {
                title: Some("Archive 1b".to_owned()),
                created: PdfDate::parse("D:20260301090000Z"),
                ..DocumentMetadata::default()
            },
            ..PdfWriteOptions::default()
        };
        let mut w1b = PdfWriter::to_vec(opts_1b).expect("starts 1b");
        {
            let dev = w1b
                .begin_page(Rect::new(0.0, 0.0, 300.0, 200.0))
                .expect("p");
            dev.event(&make_text_event(
                &font,
                "Body Text",
                14.0,
                Point::new(20.0, 40.0),
                Paint::rgb(0.1, 0.1, 0.1),
            ))
            .expect("text");
        }
        let f1b = open_file(w1b.finish().expect("valid 1b finishes"));
        assert_eq!(f1b.version(), PdfVersion::new(1, 4));
        let r1b = check_conformance(&f1b, Conformance::pdf_a(PdfALevel::A1b));
        assert!(r1b.is_conformant(), "1b violations: {r1b}");

        // 2. Transparency in PDF/A-1b MUST be rejected in Strict mode.
        let bad_1b = PdfWriteOptions {
            conformance: Some(Conformance::pdf_a(PdfALevel::A1b)),
            ..PdfWriteOptions::default()
        };
        let mut wb = PdfWriter::to_vec(bad_1b).expect("starts");
        {
            let dev = wb.begin_page(Rect::new(0.0, 0.0, 200.0, 200.0)).expect("p");
            let mut rect = Path::new();
            rect.rect(Rect::new(10.0, 10.0, 90.0, 90.0));
            dev.event(&Event::FillPath {
                path: Arc::new(rect),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(1.0, 0.0, 0.0).with_alpha(0.5),
            })
            .expect("alpha");
        }
        let err = wb.finish().expect_err("must refuse PDF/A-1b with alpha");
        assert!(matches!(err, WritePdfError::Conformance(ref r) if !r.is_conformant()));

        // 3. Valid PDF/A-2u + PDF/UA-1 combined (tagged, Lang, Title, Alt on Figure, embedded font).
        let opts_2u_ua = PdfWriteOptions {
            conformance: Some(Conformance::both(PdfALevel::A2u, PdfUaLevel::Ua1)),
            metadata: DocumentMetadata {
                title: Some("Accessible Archive".to_owned()),
                language: Some("en-US".to_owned()),
                created: PdfDate::parse("D:20260301090000Z"),
                ..DocumentMetadata::default()
            },
            ..PdfWriteOptions::default()
        };
        let mut w_both = PdfWriter::to_vec(opts_2u_ua).expect("starts 2u+ua1");
        {
            let dev = w_both
                .begin_page(Rect::new(0.0, 0.0, 400.0, 300.0))
                .expect("p");
            dev.event(&Event::BeginStructure {
                role: Some(StructureRole::H1),
                name: Arc::from("H1"),
                index: 0,
            })
            .expect("h1");
            dev.event(&make_text_event(
                &font,
                "Heading",
                18.0,
                Point::new(20.0, 40.0),
                Paint::rgb(0.0, 0.0, 0.0),
            ))
            .expect("heading");
            dev.event(&Event::EndStructure).expect("end h1");

            dev.event(&Event::BeginStructure {
                role: Some(StructureRole::Figure),
                name: Arc::from("Figure"),
                index: 1,
            })
            .expect("fig");
            dev.event(&Event::BeginMetatext {
                kind: MetatextKind::Alternate,
                text: Arc::from("A blue square diagram"),
            })
            .expect("alt");
            let mut sq = Path::new();
            sq.rect(Rect::new(20.0, 80.0, 80.0, 140.0));
            dev.event(&Event::FillPath {
                path: Arc::new(sq),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.0, 0.2, 0.8),
            })
            .expect("sq");
            dev.event(&Event::EndMetatext).expect("end alt");
            dev.event(&Event::EndStructure).expect("end fig");
        }
        let f_both = open_file(w_both.finish().expect("valid 2u+ua1 finishes"));
        let r_both = check_conformance(&f_both, Conformance::both(PdfALevel::A2u, PdfUaLevel::Ua1));
        assert!(r_both.is_conformant(), "2u+ua1 violations: {r_both}");

        // 4. Valid PDF/A-4 + PDF/UA-2 (PDF 2.0).
        let opts_4 = PdfWriteOptions {
            conformance: Some(Conformance::both(PdfALevel::A4, PdfUaLevel::Ua2)),
            metadata: DocumentMetadata {
                title: Some("Modern Archive".to_owned()),
                language: Some("en".to_owned()),
                ..DocumentMetadata::default()
            },
            ..PdfWriteOptions::default()
        };
        let mut w4 = PdfWriter::to_vec(opts_4).expect("starts a4+ua2");
        {
            let dev = w4.begin_page(Rect::new(0.0, 0.0, 300.0, 200.0)).expect("p");
            dev.event(&Event::BeginStructure {
                role: Some(StructureRole::Paragraph),
                name: Arc::from("P"),
                index: 0,
            })
            .expect("p");
            dev.event(&make_text_event(
                &font,
                "Body",
                12.0,
                Point::new(20.0, 40.0),
                Paint::gray(0.0),
            ))
            .expect("text");
            dev.event(&Event::EndStructure).expect("end p");
        }
        let f4 = open_file(w4.finish().expect("valid a4+ua2 finishes"));
        assert_eq!(f4.version(), PdfVersion::new(2, 0));
        let r4 = check_conformance(&f4, Conformance::both(PdfALevel::A4, PdfUaLevel::Ua2));
        assert!(r4.is_conformant(), "a4+ua2 violations: {r4}");

        // 5. PDF/A-3b with an associated file attachment.
        let opts_3b = PdfWriteOptions {
            conformance: Some(Conformance::pdf_a(PdfALevel::A3b)),
            metadata: DocumentMetadata {
                title: Some("With Data".to_owned()),
                ..DocumentMetadata::default()
            },
            ..PdfWriteOptions::default()
        };
        let mut w3b = PdfWriter::to_vec(opts_3b).expect("starts 3b");
        {
            let dev = w3b
                .begin_page(Rect::new(0.0, 0.0, 200.0, 200.0))
                .expect("p");
            let mut r = Path::new();
            r.rect(Rect::new(10.0, 10.0, 50.0, 50.0));
            dev.event(&Event::FillPath {
                path: Arc::new(r),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            })
            .expect("rect");
        }
        let mut spec = FileSpec::default();
        spec.name = "data.csv".to_owned();
        spec.mime_type = Some("text/csv".to_owned());
        spec.relationship = Some(Name::new("Data"));
        w3b.add_attachment(spec, b"a,b\n1,2\n".to_vec());
        let f3b = open_file(w3b.finish().expect("valid 3b finishes"));
        let r3b = check_conformance(&f3b, Conformance::pdf_a(PdfALevel::A3b));
        assert!(r3b.is_conformant(), "3b violations: {r3b}");

        // 6. PDF/UA-1 fails when Lang or Figure Alt is missing and OmitClaimOnFailure drops claim.
        let bad_ua = PdfWriteOptions {
            conformance: Some(Conformance::pdf_ua(PdfUaLevel::Ua1)),
            conformance_mode: ConformanceMode::OmitClaimOnFailure,
            ..PdfWriteOptions::default()
        };
        let mut w_bad_ua = PdfWriter::to_vec(bad_ua).expect("starts");
        {
            let dev = w_bad_ua
                .begin_page(Rect::new(0.0, 0.0, 200.0, 200.0))
                .expect("p");
            let mut r = Path::new();
            r.rect(Rect::new(10.0, 10.0, 40.0, 40.0));
            dev.event(&Event::FillPath {
                path: Arc::new(r),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            })
            .expect("untagged");
        }
        let f_unclaimed = open_file(w_bad_ua.finish().expect("writes without claim"));
        let xmp = XmpPacket::from_file(&f_unclaimed).expect("has XMP");
        assert_eq!(
            xmp.claimed_pdf_ua(),
            None,
            "must not claim failed conformance"
        );
        let checked = check_conformance(&f_unclaimed, Conformance::pdf_ua(PdfUaLevel::Ua1));
        assert!(!checked.is_conformant());
        assert!(checked.violations.len() >= 3);
    }

    #[test]
    fn invisible_ocr_layer_aligns_words_and_round_trips_on_new_and_existing_pdfs() {
        let ocr = OcrPage {
            bounds: Rect::new(0.0, 0.0, 400.0, 200.0),
            language: Some("en".to_owned()),
            lines: vec![OcrLine {
                bounds: Rect::new(20.0, 30.0, 220.0, 54.0),
                language: None,
                writing_mode: WritingMode::Horizontal,
                words: vec![
                    OcrWord {
                        text: "Scanned".to_owned(),
                        bounds: Rect::new(20.0, 30.0, 110.0, 54.0),
                        baseline: None,
                        confidence: Some(0.98),
                    },
                    OcrWord {
                        text: "Invoice".to_owned(),
                        bounds: Rect::new(120.0, 30.0, 220.0, 54.0),
                        baseline: None,
                        confidence: Some(0.95),
                    },
                ],
            }],
        };

        // Case 1: Fontless OCR overlay on a new page via PdfWriter::add_ocr_page.
        let mut page_builder = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 200.0));
        let mut bg = Path::new();
        bg.rect(Rect::new(0.0, 0.0, 400.0, 200.0));
        page_builder.push(Event::FillPath {
            path: Arc::new(bg),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.95),
        });
        let bg_list = page_builder.finish();

        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        writer
            .add_ocr_page(&bg_list, &ocr, &OcrLayerOptions::new())
            .expect("ocr page");
        let file = open_file(writer.finish().expect("finishes"));
        let doc = open_doc(file.clone());
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("interprets OCR page");
        let mut invisible = String::new();
        for ev in list.events() {
            if let Event::IgnoreText { text, .. } = ev {
                for span in &text.spans {
                    invisible.push_str(span.text());
                }
            }
        }
        assert!(
            invisible.contains("Scanned") && invisible.contains("Invoice"),
            "expected invisible OCR text, got {invisible:?}"
        );

        // Case 2: Adding an OCR layer to an existing scanned PDF through Edit.
        let mut plain_writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        plain_writer.add_page(&bg_list).expect("bg");
        let plain_file = open_file(plain_writer.finish().expect("finishes"));
        let mut edit = Edit::new(&plain_file);
        let font = make_test_font("OcrSans", " ScannedInvoice");
        let mut ocr_opts = OcrLayerOptions::new();
        ocr_opts.font = Some(font);
        add_ocr_layer_to_page(&mut edit, 0, &ocr, &ocr_opts).expect("adds OCR overlay");
        let edited = edit.commit();
        let edited_doc = open_doc(edited);
        let edited_list = edited_doc
            .display_list(0, &PageOptions::default())
            .expect("interprets edited OCR page");
        let mut edited_text = String::new();
        for ev in edited_list.events() {
            if let Event::IgnoreText { text, .. } = ev {
                for span in &text.spans {
                    edited_text.push_str(span.text());
                }
            }
        }
        assert!(
            edited_text.contains("Scanned") && edited_text.contains("Invoice"),
            "expected OCR text on edited page, got {edited_text:?}"
        );
    }

    struct MultiBitmapType3Program;

    impl GlyphProgram for MultiBitmapType3Program {
        fn name(&self) -> &str {
            "MultiBitmapT3"
        }

        fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
            Rect::new(0.0, 0.0, 1.0, 1.0)
        }

        fn glyph(&self, glyph: GlyphId) -> Option<GlyphDrawing> {
            let rgb = match glyph.0 {
                1 => vec![255_u8, 0, 0],
                2 => vec![0_u8, 0, 255],
                _ => return None,
            };
            let raster = Arc::new(Raster {
                width: 1,
                height: 1,
                components: 3,
                has_alpha: false,
                samples: RasterSamples::Eight(rgb),
            });
            let img = Image::new(
                (1, 1),
                8,
                ImageKind::Color(ColorSpace::device_rgb()),
                Arc::new(MemImage {
                    raster,
                    encoded: None,
                }),
            );
            let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 1.0, 1.0));
            b.push(Event::FillImage {
                image: img,
                transform: Matrix::IDENTITY,
                alpha: 1.0,
                params: ColorParams::default(),
            });
            Some(GlyphDrawing::Colored(Arc::new(b.finish())))
        }
    }

    #[test]
    fn type3_multi_bitmap_glyphs_do_not_collide_on_xobject_names() {
        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 200.0, 100.0))
                .expect("page");
            let mut span = TextSpan::new(
                TextFont::Program(Arc::new(MultiBitmapType3Program)),
                Matrix::new(20.0, 0.0, 0.0, -20.0, 0.0, 0.0),
                WritingMode::Horizontal,
            );
            span.push(Some(GlyphId(1)), Point::new(10.0, 40.0), 1.0, 1, "A");
            span.push(Some(GlyphId(2)), Point::new(40.0, 40.0), 1.0, 2, "B");
            dev.event(&Event::FillText {
                text: Arc::new(Text { spans: vec![span] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            })
            .expect("draws multi-bitmap type 3");
        }
        let file = open_file(writer.finish().expect("finishes"));

        let mut found_t3 = false;
        for id in file.object_ids() {
            let Some(dict) = file.object(id).as_dict().cloned() else {
                continue;
            };
            if file.get(&dict, "Subtype").as_name().map(|n| n.as_bytes()) != Some(b"Type3") {
                continue;
            }
            found_t3 = true;
            let res = file
                .get(&dict, "Resources")
                .as_dict()
                .cloned()
                .expect("res");
            let xobjs = file.get(&res, "XObject").as_dict().cloned().expect("xobjs");
            assert_eq!(xobjs.len(), 2, "expected 2 distinct XObjects: {xobjs:?}");
            assert!(xobjs.contains_key("X0") && xobjs.contains_key("X1"));

            let procs = file
                .get(&dict, "CharProcs")
                .as_dict()
                .cloned()
                .expect("charprocs");
            let g1 = file.get(&procs, "g1").as_stream().cloned().expect("g1");
            let g2 = file.get(&procs, "g2").as_stream().cloned().expect("g2");
            let s1 = String::from_utf8_lossy(&file.stream_bytes(&g1).data).into_owned();
            let s2 = String::from_utf8_lossy(&file.stream_bytes(&g2).data).into_owned();
            assert!(s1.contains("/X0 Do"), "g1 proc: {s1}");
            assert!(s2.contains("/X1 Do"), "g2 proc: {s2}");
        }
        assert!(found_t3);
    }

    #[test]
    fn outlined_text_scales_stroke_width_with_transform() {
        let font = make_test_font("StrokeScale", "H");
        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 200.0, 100.0))
                .expect("page");
            // Draw with 0.1x transform and pre-transform line width 10 => 1 pt effective stroke!
            let mut span = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::new(120.0, 0.0, 0.0, -120.0, 0.0, 0.0),
                WritingMode::Horizontal,
            );
            let gid = font.glyph_for_char('H').expect("H");
            span.push(Some(gid), Point::new(100.0, 500.0), 0.6, gid.0, "H");
            let style = StrokeStyle {
                width: 10.0,
                ..StrokeStyle::default()
            };
            dev.event(&Event::StrokeText {
                text: Arc::new(Text { spans: vec![span] }),
                style: Arc::new(style),
                transform: Matrix::scale(0.1, 0.1),
                paint: Paint::rgb(0.8, 0.1, 0.1),
            })
            .expect("strokes text");
        }
        let file = open_file(writer.finish().expect("finishes"));
        let doc = open_doc(file);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("replays page");
        let mut saw_stroke = false;
        for ev in list.events() {
            if let Event::StrokeText {
                style, transform, ..
            } = ev
            {
                saw_stroke = true;
                let effective = style.width * transform.max_expansion();
                assert!(
                    (effective - 1.0).abs() < 0.05,
                    "expected ~1.0 pt effective stroke width, got {effective} (w={}, ctm={transform:?})",
                    style.width
                );
            }
        }
        assert!(saw_stroke, "expected StrokeText event on round-trip");
    }

    /// Appends minimal `CPAL` v0 and `COLR` v0 tables so glyph 1 is a color glyph while glyph 2
    /// remains a plain monochrome outline glyph.
    fn make_mixed_colr_font() -> Font {
        let base = make_test_font("MixedColr", "AB");
        let raw = base.to_bytes().expect("sfnt bytes");
        let num_tables = u16::from_be_bytes([raw[4], raw[5]]) as usize;
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(num_tables + 2);
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = [raw[rec], raw[rec + 1], raw[rec + 2], raw[rec + 3]];
            let off = u32::from_be_bytes([raw[rec + 8], raw[rec + 9], raw[rec + 10], raw[rec + 11]])
                as usize;
            let len =
                u32::from_be_bytes([raw[rec + 12], raw[rec + 13], raw[rec + 14], raw[rec + 15]])
                    as usize;
            tables.push((tag, raw[off..off + len].to_vec()));
        }
        // CPAL v0: 1 palette, 1 entry (BGRA = [0x10, 0x80, 0xF0, 0xFF]).
        let mut cpal = Vec::new();
        cpal.extend_from_slice(&0_u16.to_be_bytes()); // version
        cpal.extend_from_slice(&1_u16.to_be_bytes()); // numPaletteEntries
        cpal.extend_from_slice(&1_u16.to_be_bytes()); // numPalettes
        cpal.extend_from_slice(&1_u16.to_be_bytes()); // numColorRecords
        cpal.extend_from_slice(&14_u32.to_be_bytes()); // colorRecordsArrayOffset
        cpal.extend_from_slice(&0_u16.to_be_bytes()); // colorRecordIndices[0]
        cpal.extend_from_slice(&[0x10, 0x80, 0xF0, 0xFF]);
        tables.push((*b"CPAL", cpal));

        // COLR v0: glyph 1 painted with layer (glyph 1, palette index 0); glyph 2 has no COLR record.
        let mut colr = Vec::new();
        colr.extend_from_slice(&0_u16.to_be_bytes()); // version
        colr.extend_from_slice(&1_u16.to_be_bytes()); // numBaseGlyphRecords
        colr.extend_from_slice(&14_u32.to_be_bytes()); // baseGlyphRecordsOffset
        colr.extend_from_slice(&20_u32.to_be_bytes()); // layerRecordsOffset
        colr.extend_from_slice(&1_u16.to_be_bytes()); // numLayerRecords
        colr.extend_from_slice(&1_u16.to_be_bytes()); // BaseGlyphRecord.glyphID = 1
        colr.extend_from_slice(&0_u16.to_be_bytes()); // firstLayerIndex = 0
        colr.extend_from_slice(&1_u16.to_be_bytes()); // numLayers = 1
        colr.extend_from_slice(&1_u16.to_be_bytes()); // LayerRecord.glyphID = 1
        colr.extend_from_slice(&0_u16.to_be_bytes()); // paletteIndex = 0
        tables.push((*b"COLR", colr));
        tables.sort_by_key(|(tag, _)| *tag);

        let total = tables.len() as u16;
        let mut sfnt = Vec::new();
        sfnt.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        sfnt.extend_from_slice(&total.to_be_bytes());
        sfnt.extend_from_slice(&[0, 64, 0, 2, 0, 0]);
        let mut offset = 12 + tables.len() * 16;
        for (tag, data) in &tables {
            sfnt.extend_from_slice(tag);
            sfnt.extend_from_slice(&[0; 4]);
            sfnt.extend_from_slice(&(offset as u32).to_be_bytes());
            sfnt.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len().next_multiple_of(4);
        }
        for (_, data) in tables {
            sfnt.extend_from_slice(&data);
            sfnt.resize(sfnt.len().next_multiple_of(4), 0);
        }
        Font::from_bytes(Arc::from(sfnt), 0).expect("valid mixed COLR font")
    }

    #[test]
    fn mixed_color_and_plain_glyphs_in_one_span_keep_plain_letters_visible() {
        let font = make_mixed_colr_font();
        assert!(font.color_glyph(GlyphId(1)).is_some());
        assert!(font.color_glyph(GlyphId(2)).is_none());

        let mut writer = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        {
            let dev = writer
                .begin_page(Rect::new(0.0, 0.0, 200.0, 100.0))
                .expect("page");
            dev.event(&make_text_event(
                &font,
                "AB",
                16.0,
                Point::new(20.0, 50.0),
                Paint::gray(0.0),
            ))
            .expect("writes mixed span");
        }
        let file = open_file(writer.finish().expect("finishes"));
        let doc = open_doc(file);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("replays mixed page");

        // Plain glyph 'B' must appear as visible FillText (not swallowed into IgnoreText!).
        let mut visible_text = String::new();
        let mut invisible_text = String::new();
        for ev in list.events() {
            match ev {
                Event::FillText { text, .. } => {
                    for s in &text.spans {
                        visible_text.push_str(s.text());
                    }
                }
                Event::IgnoreText { text, .. } => {
                    for s in &text.spans {
                        invisible_text.push_str(s.text());
                    }
                }
                _ => {}
            }
        }
        assert!(
            visible_text.contains('B'),
            "plain glyph B must stay visible (0 Tr), got visible={visible_text:?} invisible={invisible_text:?}"
        );
        assert!(
            invisible_text.contains('A'),
            "color glyph A must keep searchable invisible text (3 Tr), got invisible={invisible_text:?}"
        );
    }

    #[test]
    fn builder_from_edit_merges_layers_structure_output_intents_and_checks_conformance() {
        let font = make_test_font("MergeArchival", " FirstSecondPage");
        let opts_init = PdfWriteOptions {
            conformance: Some(Conformance::pdf_a(PdfALevel::A2b)),
            metadata: DocumentMetadata {
                title: Some("Incremental Tagged PDF".to_owned()),
                language: Some("en".to_owned()),
                ..DocumentMetadata::default()
            },
            ..PdfWriteOptions::default()
        };
        let mut b1 = PdfBuilder::with_options(opts_init.clone()).expect("starts b1");
        let f1 = b1.add_font(font.clone());
        b1.add_page(Rect::new(0.0, 0.0, 300.0, 200.0), |p| {
            p.begin_layer("LayerOne");
            p.begin_tag(
                Some(StructureRole::H1),
                "H1",
                StructureAttributes::default(),
            );
            p.draw_text(f1, 14.0, Point::new(20.0, 40.0), "First", &Paint::gray(0.0))?;
            p.end_tag();
            p.end_layer();
            Ok(())
        })
        .expect("page 1");
        let file1 = open_file(b1.finish_bytes().expect("writes file1"));

        // Append a second page via PdfBuilder::from_edit with a new layer and new tag without
        // clobbering LayerOne, StructTreeRoot, or OutputIntents.
        let mut b2 = PdfBuilder::from_edit(Edit::new(&file1), opts_init).expect("starts b2");
        let f2 = b2.add_font(font);
        b2.add_page(Rect::new(0.0, 0.0, 300.0, 200.0), |p| {
            p.begin_layer("LayerTwo");
            p.begin_tag(
                Some(StructureRole::Paragraph),
                "P",
                StructureAttributes::default(),
            );
            p.draw_text(
                f2,
                12.0,
                Point::new(20.0, 40.0),
                "Second Page",
                &Paint::gray(0.0),
            )?;
            p.end_tag();
            p.end_layer();
            Ok(())
        })
        .expect("page 2");
        let file2 = open_file(b2.finish_bytes().expect("writes file2"));
        assert_eq!(file2.page_count(), 2);

        let root = file2.root();
        let ocp = file2
            .get(&root, "OCProperties")
            .as_dict()
            .cloned()
            .expect("OCProperties");
        assert_eq!(
            file2.get(&ocp, "OCGs").as_array().map(<[Object]>::len),
            Some(2),
            "both LayerOne and LayerTwo must remain in /OCProperties"
        );
        let report = check_conformance(&file2, Conformance::pdf_a(PdfALevel::A2b));
        assert!(report.is_conformant(), "merged builder PDF/A-2b: {report}");

        // Adding an unembedded Standard 14 font to file2 and requesting Strict PDF/A-2b in
        // PdfBuilder::from_edit must fail check_conformance in commit().
        let mut bad = PdfBuilder::from_edit(
            Edit::new(&file2),
            PdfWriteOptions {
                conformance: Some(Conformance::pdf_a(PdfALevel::A2b)),
                ..PdfWriteOptions::default()
            },
        )
        .expect("starts bad");
        let helv = bad
            .add_standard_font(StandardFont::Helvetica)
            .expect("helv");
        bad.add_page(Rect::new(0.0, 0.0, 200.0, 100.0), |p| {
            p.draw_text(helv, 12.0, Point::new(10.0, 30.0), "Hi", &Paint::gray(0.0))?;
            Ok(())
        })
        .expect("p3");
        assert!(matches!(
            bad.finish_bytes(),
            Err(WritePdfError::Conformance(_))
        ));
    }

    #[test]
    fn pdfa4_rejects_embedded_files_while_pdfa4f_allows_af_attachments_and_conformance_walks_substreams()
     {
        let make_a4_with_attachment = |level: PdfALevel| -> Result<Vec<u8>, WritePdfError> {
            let mut w = PdfWriter::to_vec(PdfWriteOptions {
                conformance: Some(Conformance::pdf_a(level)),
                metadata: DocumentMetadata {
                    title: Some("Attachment Test".to_owned()),
                    ..DocumentMetadata::default()
                },
                ..PdfWriteOptions::default()
            })?;
            {
                let dev = w.begin_page(Rect::new(0.0, 0.0, 200.0, 200.0))?;
                let mut r = Path::new();
                r.rect(Rect::new(10.0, 10.0, 50.0, 50.0));
                dev.event(&Event::FillPath {
                    path: Arc::new(r),
                    rule: FillRule::NonZero,
                    transform: Matrix::IDENTITY,
                    paint: Paint::gray(0.0),
                })?;
            }
            let mut spec = FileSpec::default();
            spec.name = "payload.xml".to_owned();
            spec.mime_type = Some("text/xml".to_owned());
            spec.relationship = Some(Name::new("Data"));
            w.add_attachment(spec, b"<root/>".to_vec());
            w.finish()
        };

        // Plain PDF/A-4 must reject embedded files!
        assert!(matches!(
            make_a4_with_attachment(PdfALevel::A4),
            Err(WritePdfError::Conformance(_))
        ));

        // PDF/A-4f must accept embedded files with /AF + /AFRelationship + MIME /Subtype!
        let a4f_bytes = make_a4_with_attachment(PdfALevel::A4f).expect("PDF/A-4f succeeds");
        let a4f_file = open_file(a4f_bytes);
        let a4f_rep = check_conformance(&a4f_file, Conformance::pdf_a(PdfALevel::A4f));
        assert!(a4f_rep.is_conformant(), "a4f report: {a4f_rep}");
        assert!(
            !check_conformance(&a4f_file, Conformance::pdf_a(PdfALevel::A4)).is_conformant(),
            "plain PDF/A-4 check must reject embedded files"
        );

        // WRT-05: DeviceCMYK hidden inside a Form XObject (and cyclic reference) must be caught!
        let mut edit = Edit::new(&a4f_file);
        let form_id = edit.allocate();
        let mut sub_xobj = crate::syntax::Dict::new();
        sub_xobj.set("Self", form_id);
        let mut sub_res = crate::syntax::Dict::new();
        sub_res.set("XObject", sub_xobj);
        let mut form_dict = crate::syntax::Dict::new();
        form_dict.set("Type", Object::name("XObject"));
        form_dict.set("Subtype", Object::name("Form"));
        form_dict.set(
            "BBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(50),
                Object::Int(50),
            ],
        );
        form_dict.set("Resources", sub_res);
        edit.set(
            form_id,
            crate::syntax::Stream::new(form_dict, b"0.1 0.2 0.3 0.4 k 0 0 10 10 re f".to_vec()),
        );
        let page_id = edit.file().page(0).expect("p0").id().expect("id");
        let page_res = edit
            .file()
            .page(0)
            .expect("p0")
            .attribute("Resources")
            .and_then(|o| edit.file().resolve(o).as_dict().cloned())
            .unwrap_or_default();
        let mut updated_res = page_res;
        let mut xdict = crate::syntax::Dict::new();
        xdict.set("FmCmyk", form_id);
        updated_res.set("XObject", xdict);
        edit.update_dict(page_id, |d| d.set("Resources", updated_res))
            .expect("updates page res");
        let with_cmyk_form = edit.commit();
        let cmyk_rep = check_conformance(&with_cmyk_form, Conformance::pdf_a(PdfALevel::A4f));
        assert!(
            cmyk_rep
                .violations
                .iter()
                .any(|v| v.message.contains("DeviceCMYK")),
            "expected nested Form XObject DeviceCMYK violation, got {cmyk_rep}"
        );
    }

    #[test]
    fn tagged_content_inside_transparency_group_and_mid_page_default_color_space_isolation() {
        use rupdf_color::DefaultColorSpaces;
        use rupdf_core::Diagnostics;

        let font = make_test_font("GroupTagFont", " Grouped");
        let diag = Diagnostics::new();
        let opts = PdfWriteOptions {
            diagnostics: diag.clone(),
            ..PdfWriteOptions::default()
        };
        let mut builder = PdfBuilder::with_options(opts).expect("builder");
        let fh = builder.add_font(font);
        builder
            .add_page(Rect::new(0.0, 0.0, 300.0, 200.0), |page| {
                // Draw before SetDefaultColorSpaces, then change DefaultRGB mid-page (WRT-10).
                let mut r = Path::new();
                r.rect(Rect::new(10.0, 10.0, 40.0, 40.0));
                page.push_event(Event::FillPath {
                    path: Arc::new(r),
                    rule: FillRule::NonZero,
                    transform: Matrix::IDENTITY,
                    paint: Paint::rgb(0.2, 0.3, 0.4),
                });
                let cal_rgb = ColorSpace::device_rgb();
                page.push_event(Event::SetDefaultColorSpaces(Arc::new(DefaultColorSpaces {
                    rgb: Some(cal_rgb),
                    ..DefaultColorSpaces::default()
                })));

                // Open transparency group and emit structure tags inside it (WRT-09).
                page.push_event(Event::BeginGroup(Arc::new(Group {
                    area: Rect::new(0.0, 0.0, 300.0, 200.0),
                    transform: Matrix::IDENTITY,
                    space: None,
                    isolated: true,
                    knockout: false,
                    blend_mode: BlendMode::Normal,
                    alpha: 0.9,
                })));
                page.begin_tag(
                    Some(StructureRole::H1),
                    "H1",
                    StructureAttributes::default(),
                );
                page.draw_text(
                    fh,
                    16.0,
                    Point::new(20.0, 80.0),
                    "Grouped",
                    &Paint::rgb(0.1, 0.1, 0.1),
                )?;
                page.end_tag();
                page.push_event(Event::EndGroup);
                Ok(())
            })
            .expect("page");

        let file = open_file(builder.finish_bytes().expect("finishes"));
        assert!(
            !diag.take().is_empty(),
            "mid-stream SetDefaultColorSpaces must emit diagnostic warning"
        );

        let doc = open_doc(file);
        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("replays");
        let saw_h1 = list.events().any(|ev| {
            matches!(
                ev,
                Event::BeginStructure {
                    role: Some(StructureRole::H1),
                    ..
                }
            )
        });
        assert!(
            saw_h1,
            "tagged H1 inside transparency group must survive round-trip"
        );
    }

    #[test]
    fn remote_gotor_preserves_xyz_zoom_and_ocr_isolates_unbalanced_ctm_and_vertical_mode() {
        // 1. Remote GoToR link with explicit /XYZ coordinates and zoom (WRT-12).
        let mut list_b = DisplayList::builder(Rect::new(0.0, 0.0, 200.0, 200.0));
        let mut box_path = Path::new();
        box_path.rect(Rect::new(10.0, 10.0, 50.0, 50.0));
        list_b.push(Event::FillPath {
            path: Arc::new(box_path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.5),
        });
        let link = Link {
            areas: vec![Quad::from_rect(Rect::new(10.0, 10.0, 80.0, 30.0))],
            target: LinkTarget::File {
                path: "other.pdf".to_owned(),
                destination: Some(Box::new(LinkTarget::Internal(Destination {
                    page: 3,
                    view: DestinationView::Position {
                        x: Some(25.0),
                        y: Some(140.0),
                        zoom: Some(2.5),
                    },
                }))),
            },
            description: Some("Remote zoom link".to_owned()),
        };
        let mut w = PdfWriter::to_vec(PdfWriteOptions::default()).expect("starts");
        w.add_page_with(&list_b.finish(), &[link]).expect("page");
        let link_file = open_file(w.finish().expect("finishes"));
        let annots = link_file
            .get(link_file.page(0).expect("p0").dict(), "Annots")
            .as_array()
            .expect("annots")
            .to_vec();
        let adict = link_file
            .resolve(&annots[0])
            .as_dict()
            .cloned()
            .expect("link annot");
        let action = link_file
            .get(&adict, "A")
            .as_dict()
            .cloned()
            .expect("GoToR action");
        let d_arr = link_file
            .get(&action, "D")
            .as_array()
            .expect("D array")
            .to_vec();
        assert_eq!(
            d_arr.len(),
            5,
            "expected [page /XYZ x y zoom], got {d_arr:?}"
        );
        assert_eq!(d_arr[0].as_int(), Some(3));
        assert_eq!(d_arr[1].as_name().map(Name::as_bytes), Some(&b"XYZ"[..]));
        assert_eq!(d_arr[4].as_f64(), Some(2.5));

        // 2. Unbalanced page CTM + vertical WritingMode::Vertical OCR overlay (WRT-14).
        let mut edit = Edit::new(&File::empty());
        let unbalanced_stream = edit.add(crate::syntax::Stream::new(
            crate::syntax::Dict::new(),
            b"0.1 0 0 0.1 500 500 cm".to_vec(),
        ));
        let mut pdict = crate::syntax::Dict::new();
        pdict.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(200),
                Object::Int(300),
            ],
        );
        pdict.set("Contents", unbalanced_stream);
        edit.insert_page(0, pdict).expect("inserts page");

        let v_ocr = OcrPage {
            bounds: Rect::new(0.0, 0.0, 200.0, 300.0),
            language: Some("ja".to_owned()),
            lines: vec![OcrLine {
                bounds: Rect::new(80.0, 20.0, 104.0, 140.0),
                language: None,
                writing_mode: WritingMode::Vertical,
                words: vec![OcrWord {
                    text: "VERTICAL".to_owned(),
                    bounds: Rect::new(80.0, 20.0, 104.0, 140.0),
                    baseline: None,
                    confidence: Some(0.99),
                }],
            }],
        };
        add_ocr_layer_to_page(&mut edit, 0, &v_ocr, &OcrLayerOptions::new())
            .expect("adds vertical OCR");
        let ocr_file = edit.commit();
        let contents_arr = ocr_file
            .get(ocr_file.page(0).expect("p0").dict(), "Contents")
            .as_array()
            .expect("wrapped Contents array")
            .to_vec();
        assert_eq!(
            contents_arr.len(),
            4,
            "expected [q, original, Q, overlay] streams"
        );
        let doc = open_doc(ocr_file);
        let replayed = doc
            .display_list(0, &PageOptions::default())
            .expect("replays vertical OCR");
        let mut text_out = String::new();
        let mut origins_x = Vec::new();
        for ev in replayed.events() {
            if let Event::IgnoreText { text, transform } = ev {
                for span in &text.spans {
                    text_out.push_str(span.text());
                    for g in &span.glyphs {
                        origins_x.push(transform.transform_point(g.origin).x);
                    }
                }
            }
        }
        assert!(text_out.contains("VERTICAL"), "got {text_out:?}");
        // Because original unbalanced `0.1 ... 500 500 cm` was isolated in `q ... Q`, glyph x
        // positions must stay near x=80, NOT shifted to 500+!
        assert!(
            origins_x.iter().all(|&x| (70.0..=120.0).contains(&x)),
            "unbalanced CTM leaked into OCR positions: {origins_x:?}"
        );
    }
}
