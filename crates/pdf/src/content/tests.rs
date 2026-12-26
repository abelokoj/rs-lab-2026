//! Integration-style unit tests for page interpretation, layers, navigation, rewriting, and
//! partial redraws, built from small in-memory PDFs.

use std::sync::Arc;

use rupdf_color::{BlackPoint, ColorSpaceKind, Overprint, RenderingIntent};
use rupdf_core::{CancelToken, DocumentFormat, Rect};
use rupdf_display::{
    BlendMode, Destination, DestinationView, Device, Event, FillRule, GlyphDrawing, ImageKind,
    LineCap, LineJoin, LinkTarget, MaskKind, MetadataKey, MetatextKind, PageError, PageOptions,
    PageParts, PagedDocument, ReplayOptions, StructureRole, TextFont, TraceDevice, Usage,
};
use rupdf_font::GlyphId;

use super::testing::{build, document, event_names, events, id, page_file, stream_object, trace};
use super::{
    Action, AppearanceBuilder, AppearanceRequest, ContentError, ContentFilter, FilterContext,
    LayerAudience, LayerState, LayerSwitch, LayerVisibility, Layers, Operation, PageChange,
    RadioGroups, Recolorer, Sanitizer, Step, TargetColors, TextOutliner, TransitionAxis,
    TransitionStyle, page_usage, rewrite_pages,
};
use crate::PdfDocument;
use crate::syntax::{Dict, Edit, LabelRange, LabelStyle, Object, Stream};

/// Encodes `bytes` as uppercase hexadecimal ASCII for inline `/ASCIIHexDecode` streams.
fn ascii_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2 + 1);
    for byte in bytes {
        write!(out, "{byte:02X}").expect("writing to a string");
    }
    out.push('>');
    out
}

/// Builds a tiny valid TrueType font whose glyphs are 500x500 squares in a 1000-unit em box.
///
/// Maps ASCII `'A'` (65) to glyph 1 and `'B'` (66) to glyph 2.
fn sample_truetype() -> Vec<u8> {
    let words = |values: &[i32]| -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| (*value as u16).to_be_bytes())
            .collect()
    };
    let glyph_count: i32 = 3;
    // Simple glyph with 1 contour of 4 on-curve points forming (0,0)-(500,500).
    let mut glyph = words(&[1, 0, 0, 500, 500, 3, 0]);
    glyph.extend([1_u8; 4]);
    glyph.extend(words(&[0, 500, 0, -500, 0, 0, 500, 0]));

    let mut head = words(&[1, 0, 1, 0, 0, 0, 0x5f0f, 0x3cf5, 0, 1000]);
    head.extend([0_u8; 16]);
    head.extend(words(&[0, 0, 500, 500, 0, 8, 2, 0, 0]));

    let mut hhea = words(&[1, 0, 800, -200, 0, 1000, 0, 0, 500, 1, 0, 0, 0, 0, 0, 0, 0]);
    hhea.extend(words(&[glyph_count]));

    let maxp = words(&[1, 0, glyph_count, 4, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    // Advances: glyph 0 = 500, glyph 1 = 600, glyph 2 = 700.
    let hmtx = words(&[500, 0, 600, 0, 700, 0]);
    let glyf = glyph.repeat(glyph_count as usize);
    let half = glyph.len() as i32 / 2;
    let loca: Vec<u8> = (0..=glyph_count).flat_map(|n| words(&[n * half])).collect();

    // Format 6 cmap (platform 3, encoding 1) covering codes 65..=66 -> glyphs 1, 2.
    let mut cmap = words(&[0, 1, 3, 1, 0, 12]);
    cmap.extend(words(&[6, 14, 0, 65, 2, 1, 2]));

    let parts: [(&[u8; 4], Vec<u8>); 7] = [
        (b"cmap", cmap),
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
    ];
    let mut file = words(&[1, 0, 7, 64, 2, 48]);
    let mut offset = 12 + parts.len() * 16;
    for (tag, data) in &parts {
        file.extend(*tag);
        file.extend([0_u8; 4]);
        file.extend((offset as u32).to_be_bytes());
        file.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in parts {
        file.extend(&data);
        file.resize(file.len().next_multiple_of(4), 0);
    }
    file
}

/// Returns objects 10 (font), 11 (descriptor), 12 (`FontFile2` stream) for an embedded TrueType font.
fn truetype_objects() -> (String, String, String) {
    let hex = ascii_hex(&sample_truetype());
    let font = "<< /Type /Font /Subtype /TrueType /BaseFont /TestTT \
                /FirstChar 65 /LastChar 66 /Widths [600 700] \
                /Encoding /WinAnsiEncoding /FontDescriptor 11 0 R >>"
        .to_owned();
    let descriptor = "<< /Type /FontDescriptor /FontName /TestTT /Flags 32 \
                      /FontBBox [0 0 500 500] /Ascent 800 /Descent -200 /CapHeight 500 \
                      /StemV 80 /FontFile2 12 0 R >>"
        .to_owned();
    let stream = stream_object("/Filter /ASCIIHexDecode", &hex);
    (font, descriptor, stream)
}

/// Replays a display list of `doc` into XML trace text.
fn trace_doc(doc: &PdfDocument, page: usize, options: &PageOptions) -> String {
    let list = doc.display_list(page, options).expect("display list");
    let mut device = TraceDevice::new(Vec::new());
    list.replay(&mut device, &ReplayOptions::default())
        .expect("replay");
    device.finish().expect("finish");
    String::from_utf8(device.into_inner()).expect("UTF-8")
}

#[test]
fn paths_clips_state_stack_and_extgstate() {
    let file = page_file(
        "q 10 20 30 40 re W n \
         /G1 gs 1 0 0 RG 0 0 1 rg 5 5 10 10 re B Q \
         0 0 2 2 re f*",
        "/Resources << /ExtGState << /G1 << \
            /LW 3 /LC 1 /LJ 2 /ML 5 /D [[4 2] 1] /RI /Perceptual /FL 2 /SM 0.02 /SA true \
            /OP true /op false /OPM 1 /UseBlackPtComp /OFF \
            /BG2 /Default /UCR2 /Default /TR2 /Default /HT /Default /HTO [1 2] \
            /CA 0.5 /ca 0.5 /AIS true /TK false /BM [/NotAMode /Multiply] \
         >> >> >>",
        &[],
    );
    let list = events(&file);
    let names = event_names(&file);
    // ClipPath, BeginGroup (fill+stroke with Multiply), FillPath, StrokePath, EndGroup, PopClip, FillPath.
    assert_eq!(
        names,
        [
            "ClipPath",
            "BeginGroup",
            "FillPath",
            "StrokePath",
            "EndGroup",
            "PopClip",
            "FillPath",
        ]
    );
    let Event::BeginGroup(group) = &list[1] else {
        panic!("expected BeginGroup, got {:?}", list[1]);
    };
    assert_eq!(group.blend_mode, BlendMode::Multiply);
    // Overprint + equal fill/stroke alpha blends as one non-isolated group.
    assert!(!group.isolated);
    assert!(!group.knockout);
    assert_eq!(group.alpha, 0.5);

    let Event::FillPath { paint, .. } = &list[2] else {
        panic!("expected FillPath");
    };
    assert_eq!(paint.params.intent, RenderingIntent::Perceptual);
    assert_eq!(paint.params.black_point, BlackPoint::Off);
    assert_eq!(paint.params.overprint, Overprint::Off);

    let Event::StrokePath { style, paint, .. } = &list[3] else {
        panic!("expected StrokePath");
    };
    assert_eq!(style.width, 3.0);
    assert_eq!(style.start_cap, LineCap::Round);
    assert_eq!(style.join, LineJoin::Bevel);
    assert_eq!(style.miter_limit, 5.0);
    assert_eq!(&*style.dashes, &[4.0, 2.0]);
    assert_eq!(style.dash_phase, 1.0);
    assert!(style.adjust);
    assert_eq!(paint.params.overprint, Overprint::OnPreserveZero);

    // After Q, state returned to default: opaque gray even-odd fill.
    let Event::FillPath { rule, paint, .. } = &list[6] else {
        panic!("expected trailing FillPath");
    };
    assert_eq!(*rule, FillRule::EvenOdd);
    assert_eq!(paint.space.kind(), ColorSpaceKind::Gray);
    assert_eq!(paint.alpha, 1.0);
    assert_eq!(paint.params.overprint, Overprint::Off);
}

#[test]
fn text_rendering_modes_knockout_and_metrics() {
    let (font, descriptor, stream) = truetype_objects();
    let file = page_file(
        "BT /F1 12 Tf 1 0 0 1 10 100 Tm 50 Tz 2 Ts 1 Tc 2 Tw 14 TL \
         0 Tr (A) Tj 1 Tr (B) Tj 2 Tr (A) Tj 3 Tr (B) Tj \
         4 Tr (A) Tj 7 Tr [(A) -250 (B)] TJ T* (A) ' 0 0 (B) \" ET \
         0 0 50 50 re f",
        "/Resources << /Font << /F1 10 0 R >> >>",
        &[(10, &font), (11, &descriptor), (12, &stream)],
    );
    let names = event_names(&file);
    assert!(names.contains(&"FillText".to_owned()), "{names:?}");
    assert!(names.contains(&"StrokeText".to_owned()), "{names:?}");
    assert!(names.contains(&"IgnoreText".to_owned()), "{names:?}");
    assert!(names.contains(&"ClipText".to_owned()), "{names:?}");
    assert!(names.contains(&"PopClip".to_owned()), "{names:?}");
    // ClipText must appear before the final FillPath and PopClip after it.
    let clip_pos = names
        .iter()
        .position(|n| n == "ClipText")
        .expect("ClipText");
    let fill_pos = names
        .iter()
        .rposition(|n| n == "FillPath")
        .expect("FillPath");
    let pop_pos = names.iter().rposition(|n| n == "PopClip").expect("PopClip");
    assert!(clip_pos < fill_pos && fill_pos < pop_pos, "{names:?}");

    // Translucent text with TK=true wraps multiple glyphs in a knockout group.
    let knockout_file = page_file(
        "/G1 gs BT /F1 12 Tf (AB) Tj ET",
        "/Resources << /Font << /F1 10 0 R >> /ExtGState << /G1 << /ca 0.5 /TK true >> >> >>",
        &[(10, &font), (11, &descriptor), (12, &stream)],
    );
    let list = events(&knockout_file);
    let has_knockout = list.iter().any(|event| {
        matches!(
            event,
            Event::BeginGroup(group) if group.knockout && !group.isolated
        )
    });
    assert!(has_knockout, "expected knockout group: {list:?}");

    // With TK=false, no knockout group is opened.
    let no_knockout = page_file(
        "/G1 gs BT /F1 12 Tf (AB) Tj ET",
        "/Resources << /Font << /F1 10 0 R >> /ExtGState << /G1 << /ca 0.5 /TK false >> >> >>",
        &[(10, &font), (11, &descriptor), (12, &stream)],
    );
    let has_knockout = events(&no_knockout)
        .iter()
        .any(|event| matches!(event, Event::BeginGroup(group) if group.knockout));
    assert!(!has_knockout);
}

#[test]
fn type3_fonts_shape_colored_and_mixed_glyphs() {
    // Glyph A: d1 shape only; Glyph B: d0 own color; Glyph C: d0 mixes inherited + own color.
    let a = stream_object("", "500 0 0 0 400 400 d1 0 0 400 400 re f");
    let b = stream_object("", "500 0 d0 1 0 0 rg 0 0 400 400 re f");
    let c = stream_object("", "500 0 d0 0 0 200 200 re f 0 1 0 rg 200 0 200 200 re f");
    let font = "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 500 500] \
                /FontMatrix [0.001 0 0 0.001 0 0] \
                /CharProcs << /a 11 0 R /b 12 0 R /c 13 0 R >> \
                /Encoding << /Type /Encoding /Differences [65 /a /b /c] >> \
                /FirstChar 65 /LastChar 67 /Widths [500 500 500] >>";
    let file = page_file(
        "BT /F3 10 Tf (ABC) Tj ET",
        "/Resources << /Font << /F3 10 0 R >> >>",
        &[(10, font), (11, &a), (12, &b), (13, &c)],
    );
    let list = events(&file);
    let mut found_program = None;
    let mut inline_fills = 0;
    for event in &list {
        match event {
            Event::FillText { text, .. } => {
                if let Some(TextFont::Program(program)) = text.spans.first().map(|s| &s.font) {
                    found_program = Some(Arc::clone(program));
                }
            }
            Event::FillPath { .. } => inline_fills += 1,
            _ => {}
        }
    }
    let program = found_program.expect("Type 3 GlyphProgram");
    // Glyph 65 ('a') is Shape, glyph 66 ('b') is Colored, glyph 67 ('c') was drawn inline as two FillPaths.
    assert!(matches!(
        program.glyph(GlyphId(65)),
        Some(GlyphDrawing::Shape(_))
    ));
    assert!(matches!(
        program.glyph(GlyphId(66)),
        Some(GlyphDrawing::Colored(_))
    ));
    assert_eq!(inline_fills, 2);
}

#[test]
fn patterns_shadings_images_forms_and_soft_masks() {
    // Tiling pattern (10x10 repeating across 40x40), axial shading, 1x1 RGB image, stencil,
    // inline image, isolated form group, page transparency group, and luminosity soft mask
    // with a transfer function that lifts 0 to 0.5 (expanding mask area to page bounds).
    let pattern = stream_object(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
         /BBox [0 0 10 10] /XStep 10 /YStep 10",
        "0 0 5 5 re f",
    );
    let shading = "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 100 0] \
                   /Background [0 0 1] \
                   /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 1 0] /N 1 >> >>";
    let image = stream_object(
        "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 \
         /ColorSpace /DeviceRGB /Filter /ASCIIHexDecode",
        "FF0000>",
    );
    let stencil = stream_object(
        "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ImageMask true \
         /Filter /ASCIIHexDecode",
        "00>",
    );
    let form = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 20 20] \
         /Group << /S /Transparency /I true /CS /DeviceRGB >>",
        "0 0 10 10 re f",
    );
    let mask_group = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10] \
         /Group << /S /Transparency /I true /CS /DeviceGray >>",
        "1 g 0 0 10 10 re f",
    );
    let lift_tr = "<< /FunctionType 2 /Domain [0 1] /C0 [0.5] /C1 [1] /N 1 >>";
    let file = page_file(
        "/Pattern cs /P1 scn 0 0 40 40 re f \
         /Sh1 sh \
         /Im1 Do 0 g /St1 Do \
         BI /W 1 /H 1 /BPC 8 /CS /G ID \x7F EI \
         /Fm1 Do \
         /GM gs 0 0 100 200 re f",
        "/Group << /S /Transparency /CS /DeviceRGB >> \
         /Resources << \
            /Pattern << /P1 10 0 R >> \
            /Shading << /Sh1 11 0 R >> \
            /XObject << /Im1 12 0 R /St1 13 0 R /Fm1 14 0 R >> \
            /ExtGState << /GM << /SMask << /S /Luminosity /G 15 0 R /TR 16 0 R >> >> >> \
         >>",
        &[
            (10, &pattern),
            (11, shading),
            (12, &image),
            (13, &stencil),
            (14, &form),
            (15, &mask_group),
            (16, lift_tr),
        ],
    );
    let list = events(&file);
    let names = event_names(&file);
    // Page group wraps everything because transparency (soft mask / form group) is used.
    assert_eq!(names.first().map(String::as_str), Some("BeginGroup"));
    assert_eq!(names.last().map(String::as_str), Some("EndGroup"));
    assert!(names.contains(&"BeginTile".to_owned()), "{names:?}");
    assert!(names.contains(&"EndTile".to_owned()), "{names:?}");
    assert!(names.contains(&"FillShading".to_owned()), "{names:?}");
    assert!(names.contains(&"FillImage".to_owned()), "{names:?}");
    assert!(names.contains(&"FillStencil".to_owned()), "{names:?}");
    assert!(names.contains(&"BeginMask".to_owned()), "{names:?}");
    assert!(names.contains(&"EndMask".to_owned()), "{names:?}");

    // `sh` must strip `/Background` from the shading.
    let sh_event = list
        .iter()
        .find(|e| matches!(e, Event::FillShading { .. }))
        .expect("FillShading");
    if let Event::FillShading { shading, .. } = sh_event {
        assert!(shading.background.is_none());
    }

    // Because transfer function lifts 0 -> 0.5, the mask area expands to the page bounds (100x200).
    let mask_event = list
        .iter()
        .find_map(|e| match e {
            Event::BeginMask(mask) => Some(mask),
            _ => None,
        })
        .expect("BeginMask");
    assert_eq!(mask_event.area, Rect::new(0.0, 0.0, 100.0, 200.0));
    assert!(matches!(mask_event.kind, MaskKind::Luminosity(_)));
    assert!(mask_event.transfer.is_some());
}

#[test]
fn translucent_fill_triggers_page_transparency_group() {
    // Even with BlendMode::Normal and no explicit Form group or SMask, ca < 1 triggers
    // the page-level transparency group.
    let file = page_file(
        "/G1 gs 1 0 0 rg 0 0 10 10 re f",
        "/Group << /S /Transparency /CS /DeviceRGB >> \
         /Resources << /ExtGState << /G1 << /ca 0.5 >> >> >>",
        &[],
    );
    let names = event_names(&file);
    assert_eq!(names, ["BeginGroup", "FillPath", "EndGroup"]);
}

#[test]
fn self_referencing_form_stops_without_stack_overflow() {
    let form = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /Loop 10 0 R >> >>",
        "0 0 5 5 re f /Loop Do",
    );
    let file = page_file(
        "/Loop Do",
        "/Resources << /XObject << /Loop 10 0 R >> >>",
        &[(10, &form)],
    );
    let doc = document(file);
    let list = doc
        .display_list(0, &PageOptions::default())
        .expect("display list");
    assert!(!list.is_empty());
    assert!(!doc.take_warnings().is_empty());
}

#[test]
fn marked_content_structure_roles_artifacts_and_metatext() {
    let file = build(
        "/Lang (en) /StructTreeRoot 20 0 R",
        "/StructParents 0",
        "/Custom << /MCID 0 /ActualText (Hello) /Alt (Greeting) /E (Expanded) /Lang (fr) >> BDC \
         0 0 10 10 re f EMC \
         /Artifact BMC 20 20 5 5 re f EMC",
        &[
            (
                20,
                "<< /Type /StructTreeRoot /K [21 0 R] /RoleMap << /Custom /P >> \
                 /ParentTree << /Nums [0 [21 0 R]] >> >>",
            ),
            (
                21,
                "<< /Type /StructElem /S /Custom /P 20 0 R /T (Intro) /K 0 >>",
            ),
        ],
    );
    let list = events(&file);
    let has_para = list.iter().any(|event| {
        matches!(
            event,
            Event::BeginStructure {
                role: Some(StructureRole::Paragraph),
                name,
                index: 0,
            } if &**name == "Custom"
        )
    });
    let has_artifact = list.iter().any(|event| {
        matches!(
            event,
            Event::BeginStructure {
                role: Some(StructureRole::Artifact),
                ..
            }
        )
    });
    let metatexts: Vec<(MetatextKind, String)> = list
        .iter()
        .filter_map(|event| match event {
            Event::BeginMetatext { kind, text } => Some((*kind, text.to_string())),
            _ => None,
        })
        .collect();
    assert!(has_para, "missing mapped Paragraph structure: {list:?}");
    assert!(has_artifact, "missing Artifact structure: {list:?}");
    assert!(metatexts.contains(&(MetatextKind::Title, "Intro".into())));
    assert!(metatexts.contains(&(MetatextKind::ActualText, "Hello".into())));
    assert!(metatexts.contains(&(MetatextKind::Alternate, "Greeting".into())));
    assert!(metatexts.contains(&(MetatextKind::Expansion, "Expanded".into())));
}

#[test]
fn optional_content_controls_drawing_while_keeping_graphics_state() {
    let file = build(
        "/OCProperties << /OCGs [10 0 R 11 0 R] /D << /ON [10 0 R] /OFF [11 0 R] \
         /AS [<< /Event /View /OCGs [10 0 R] /Category [/Zoom /User] >>] >> >>",
        "/Resources << /Properties << /L1 10 0 R /L2 11 0 R >> >>",
        // Hidden layer L2 changes fill color to red; graphics state changes still apply outside.
        "/OC /L1 BDC 0 0 10 10 re f EMC \
         /OC /L2 BDC 1 0 0 rg 20 20 10 10 re f EMC \
         30 30 10 10 re f",
        &[
            (
                10,
                "<< /Type /OCG /Name (Visible) /Usage << \
                 /Zoom << /min 0.5 /max 2.0 >> \
                 /User << /Type /Ind /Name [(Alice) (Bob)] >> \
                 >> >>",
            ),
            (11, "<< /Type /OCG /Name (Hidden) >>"),
        ],
    );
    let doc = document(file.clone());
    let list = doc
        .display_list(0, &PageOptions::default())
        .expect("display list");
    let fills: Vec<&Event> = list
        .events()
        .filter(|e| matches!(e, Event::FillPath { .. }))
        .collect();
    // L1 painted, L2 skipped, trailing rect painted in red set inside L2.
    assert_eq!(fills.len(), 2);
    if let Event::FillPath { paint, .. } = fills[1] {
        assert_eq!(paint.space.kind(), ColorSpaceKind::Rgb);
        assert_eq!(&*paint.components, &[1.0, 0.0, 0.0]);
    }
    let has_layer_marker = list
        .events()
        .any(|e| matches!(e, Event::BeginLayer(name) if &**name == "Visible"));
    assert!(has_layer_marker);

    // Zoom outside [0.5, 2.0) hides L1 via AS Zoom rule; user "Alice" at zoom 1.0 keeps it on.
    let mut layers = LayerState::new(Arc::new(Layers::read(&file)));
    layers.set_audience(LayerAudience {
        zoom: Some(3.0),
        user: vec!["Alice".into()],
        languages: Vec::new(),
    });
    let zoomed_out = doc.with_layers(layers.clone());
    let fills_zoomed = zoomed_out
        .display_list(0, &PageOptions::default())
        .expect("list")
        .events()
        .filter(|e| matches!(e, Event::FillPath { .. }))
        .count();
    assert_eq!(fills_zoomed, 1);

    // User mismatch hides L1 even when zoom matches.
    layers.set_audience(LayerAudience {
        zoom: Some(1.0),
        user: vec!["Mallory".into()],
        languages: Vec::new(),
    });
    assert!(!layers.is_visible(&file, &Object::Reference(id(10)), Usage::View));

    // Toggle L2 on with SetOCGState -> now all 3 rectangles draw.
    layers.set_audience(LayerAudience::default());
    layers.apply(&[(id(11), LayerSwitch::On)], RadioGroups::Keep);
    let all_on = doc.with_layers(layers);
    let fills_all = all_on
        .display_list(0, &PageOptions::default())
        .expect("list")
        .events()
        .filter(|e| matches!(e, Event::FillPath { .. }))
        .count();
    assert_eq!(fills_all, 3);
}

#[test]
fn annotations_appearances_flags_rotation_and_builder_hook() {
    struct FallbackBuilder;

    impl AppearanceBuilder for FallbackBuilder {
        fn build(&self, request: &AppearanceRequest<'_>) -> Option<Arc<Stream>> {
            if request.existing.is_some() {
                return None;
            }
            let mut dict = Dict::new();
            dict.set("Type", Object::name("XObject"));
            dict.set("Subtype", Object::name("Form"));
            dict.set(
                "BBox",
                vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(10),
                    Object::Int(10),
                ],
            );
            Some(Arc::new(Stream::new(
                dict,
                b"0 1 0 rg 0 0 10 10 re f".as_slice(),
            )))
        }
    }

    let ap_on = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 20 10] /Matrix [2 0 0 1 0 0]",
        "1 0 0 rg 0 0 20 10 re f",
    );
    let file = page_file(
        "0 0 5 5 re f",
        "/Annots [ \
            << /Type /Annot /Subtype /Stamp /Rect [10 20 50 40] /F 4 /AS /On /BM /Multiply \
               /AP << /N << /On 10 0 R >> >> >> \
            << /Type /Annot /Subtype /Square /Rect [60 20 80 40] /F 4 >> \
            << /Type /Annot /Subtype /Stamp /Rect [0 0 10 10] /F 32 /AP << /N 10 0 R >> >> \
            << /Type /Annot /Subtype /Stamp /Rect [0 0 10 10] /F 2 /AP << /N 10 0 R >> >> \
        ]",
        &[(10, &ap_on)],
    );
    let doc = document(file).with_appearance_builder(Arc::new(FallbackBuilder));

    // View mode: Stamp (F=4 Print), Square (built by hook), skips NoView (32) and Hidden (2).
    let mut view_opts = PageOptions::default();
    view_opts.usage = Usage::View;
    view_opts.parts = PageParts::Annotations;
    let view_annots = doc.display_list(0, &view_opts).expect("annotations only");
    let fills: Vec<&Event> = view_annots
        .events()
        .filter(|e| matches!(e, Event::FillPath { .. }))
        .collect();
    assert_eq!(fills.len(), 2);
    // Stamp appearance fitted onto Rect [10 20 50 40] in page space (y flipped: y0=160, y1=180).
    assert_eq!(fills[0].bounds(), Rect::new(10.0, 160.0, 50.0, 180.0));
    // Square appearance built by AppearanceBuilder fitted onto Rect [60 20 80 40].
    assert_eq!(fills[1].bounds(), Rect::new(60.0, 160.0, 80.0, 180.0));

    // Print mode: only annotations with Print flag (bit 4) draw; NoView without Print stays hidden.
    let mut print_opts = PageOptions::default();
    print_opts.usage = Usage::Print;
    print_opts.parts = PageParts::Annotations;
    let print_annots = doc.display_list(0, &print_opts).expect("print annotations");
    let print_fills = print_annots
        .events()
        .filter(|e| matches!(e, Event::FillPath { .. }))
        .count();
    assert_eq!(print_fills, 2);

    // Contents only omits all annotations.
    let mut content_opts = PageOptions::default();
    content_opts.parts = PageParts::Contents;
    let contents_only = doc.display_list(0, &content_opts).expect("contents only");
    let content_fills = contents_only
        .events()
        .filter(|e| matches!(e, Event::FillPath { .. }))
        .count();
    assert_eq!(content_fills, 1);

    // NoRotate (bit 16) on a 90-degree rotated page keeps annotation upright around its UL corner.
    let base = page_file("", "", &[(10, &ap_on)]);
    let mut edit = Edit::new(&base);
    let mut ap_dict = Dict::new();
    ap_dict.set("N", id(10));
    let mut annot = Dict::new();
    annot.set("Type", Object::name("Annot"));
    annot.set("Subtype", Object::name("Stamp"));
    annot.set(
        "Rect",
        vec![
            Object::Int(10),
            Object::Int(20),
            Object::Int(30),
            Object::Int(50),
        ],
    );
    annot.set("F", 16);
    annot.set("AP", ap_dict);
    edit.update_dict(id(4), |page| {
        page.set("Annots", vec![Object::from(annot)]);
    })
    .expect("add rotated annot");
    let rotated = edit.commit();
    let rotated_list = document(rotated)
        .display_list(1, &PageOptions::default())
        .expect("rotated page");
    let fill = rotated_list
        .events()
        .find(|e| matches!(e, Event::FillPath { .. }))
        .expect("NoRotate fill");
    // UL corner (10, 50) in PDF space maps to (50, 10) on the 90-degree rotated page;
    // width=20 goes right (+x to 70), height=30 goes down (+y to 40).
    assert_eq!(fill.bounds(), Rect::new(50.0, 10.0, 70.0, 40.0));
}

#[test]
fn document_navigation_actions_labels_transitions_and_metadata() {
    let js_stream = stream_object("", "console.println('hi');");
    let file = build(
        "/URI << /Base (https://example.org/docs/start.pdf) >> \
         /Names << /Dests << /Names [(sec1) [3 0 R /FitR 10 20 50 60]] >> >> \
         /PageLabels << /Nums [0 << /S /r >> 1 << /S /D /P (P-) /St 5 >>] >>",
        "/Dur 4.5 /Trans << /S /Split /D 2 /Dm /V /M /O >> \
         /Annots [ \
            << /Subtype /Link /Rect [0 100 20 120] /A << /S /URI /URI (next.html#top) >> >> \
            << /Subtype /Link /Rect [0 80 20 90] /A << /S /GoToR /F (other.pdf) /D (ch2) >> >> \
            << /Subtype /Link /Rect [0 60 20 70] /A << /S /GoToE /D [0 /Fit] \
               /T << /R /C /N (inner.pdf) /T << /R /C /N (leaf.pdf) >> >> >> >> \
            << /Subtype /Link /Rect [0 40 20 50] /A << /S /Launch /F (app.exe) >> >> \
            << /Subtype /Link /Rect [0 20 20 30] /A << /S /JavaScript /JS 15 0 R >> >> \
         ]",
        "",
        &[(15, &js_stream)],
    );
    let doc = document(file);
    assert_eq!(doc.format(), DocumentFormat::Pdf);
    assert_eq!(
        PagedDocument::page_count(&doc, &CancelToken::default()).expect("count"),
        2
    );
    assert_eq!(doc.page_size(0).expect("size"), (100.0, 200.0));
    assert_eq!(doc.page_size(1).expect("rotated size"), (200.0, 100.0));
    assert_eq!(doc.page_label(0).as_deref(), Some("i"));
    assert_eq!(doc.page_label(1).as_deref(), Some("P-5"));

    let dest = doc.named_destination("sec1").expect("named dest");
    assert_eq!(
        dest,
        Destination {
            page: 0,
            view: DestinationView::FitArea(Rect::new(10.0, 140.0, 50.0, 180.0)),
        }
    );

    let links = doc.links(0).expect("links");
    assert_eq!(links.len(), 5);
    assert_eq!(
        links[0].target,
        LinkTarget::Uri("https://example.org/docs/next.html#top".into())
    );
    assert_eq!(
        links[1].target,
        LinkTarget::File {
            path: "other.pdf".into(),
            destination: Some(Box::new(LinkTarget::Named("ch2".into()))),
        }
    );
    assert_eq!(
        links[2].target,
        LinkTarget::Attachment {
            name: "inner.pdf".into(),
            destination: Some(Box::new(LinkTarget::Attachment {
                name: "leaf.pdf".into(),
                destination: Some(Box::new(LinkTarget::Internal(Destination::page_top(0)))),
            })),
        }
    );
    assert_eq!(links[3].target, LinkTarget::Launch("app.exe".into()));
    assert_eq!(
        links[4].target,
        LinkTarget::Script("console.println('hi');".into())
    );

    let pres = doc.presentation(0).expect("presentation");
    assert_eq!(pres.display_time, Some(4.5));
    let trans = pres.transition.expect("transition");
    assert_eq!(trans.style, TransitionStyle::Split);
    assert_eq!(trans.axis, TransitionAxis::Vertical);
    assert_eq!(trans.duration, 2.0);
    assert_eq!(
        doc.metadata(MetadataKey::Format).as_deref(),
        Some("PDF 1.7")
    );

    // Direct action parsing with SetOCGState and PreserveRB=false.
    let mut act_dict = Dict::new();
    act_dict.set("S", Object::name("SetOCGState"));
    act_dict.set(
        "State",
        vec![Object::name("OFF"), Object::Reference(id(10))],
    );
    act_dict.set("PreserveRB", false);
    assert_eq!(
        doc.actions(&act_dict.into()),
        [Action::SetLayers {
            changes: vec![(id(10), LayerSwitch::Off)],
            groups: RadioGroups::Ignore,
        }]
    );
}

#[test]
fn sanitizer_preserves_appearance_and_prunes_unused_resources() {
    let form = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 20 20]",
        "q 1 0 0 1 0 0 cm 2 w 2 w 0 0 10 10 re f Q",
    );
    let unused_form = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10]",
        "0 0 5 5 re f",
    );
    let file = page_file(
        "BX /Junk 1 2 bogus EX \
         q 1 w q 0.5 g Q Q \
         0 0 5 5 re n \
         1 0 0 1 0 0 cm \
         2 w 2 w 0 0 10 10 re S \
         /Used Do \
         q 1 0 0 rg 20 20 10 10 re f",
        "/Group << /S /Transparency /CS /GroupCS >> \
         /Resources << \
            /XObject << /Used 10 0 R /Unused 11 0 R >> \
            /ColorSpace << \
                /DefaultRGB [/CalRGB << /WhitePoint [1 1 1] >>] \
                /GroupCS [/CalRGB << /WhitePoint [1 1 1] >>] \
                /DeadCS /DeviceCMYK \
            >> \
         >>",
        &[(10, &form), (11, &unused_form)],
    );
    let before = trace(&file);
    let doc = document(file);
    let mut edit = Edit::new(doc.file());
    rewrite_pages(
        &mut edit,
        doc.loader(),
        &[0],
        &mut Sanitizer::new(),
        &CancelToken::default(),
    )
    .expect("sanitize");
    let cleaned = edit.commit();
    assert_eq!(trace(&cleaned), before);

    // Unused resources are pruned; DefaultRGB and GroupCS stay.
    let page = cleaned.page(0).expect("page 0");
    let resources = cleaned.get(page.dict(), "Resources");
    let resources = resources.as_dict().expect("resources");
    let xobjects = cleaned.get(resources, "XObject");
    let xobjects = xobjects.as_dict().expect("xobjects");
    assert!(xobjects.contains_key("Used"));
    assert!(!xobjects.contains_key("Unused"));
    let spaces = cleaned.get(resources, "ColorSpace");
    let spaces = spaces.as_dict().expect("spaces");
    assert!(spaces.contains_key("DefaultRGB"));
    assert!(spaces.contains_key("GroupCS"));
    assert!(!spaces.contains_key("DeadCS"));
}

#[test]
fn text_outliner_replaces_truetype_and_type3_text_with_paths_and_forms() {
    let (tt_font, tt_desc, tt_stream) = truetype_objects();
    let t3_glyph = stream_object("", "500 0 0 0 400 400 d1 0 0 400 400 re f");
    let t3_font = "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 500 500] \
                   /FontMatrix [0.001 0 0 0.001 0 0] \
                   /CharProcs << /a 14 0 R >> \
                   /Encoding << /Type /Encoding /Differences [65 /a] >> \
                   /FirstChar 65 /LastChar 65 /Widths [500] >>";
    let file = page_file(
        "1 0 0 rg BT /F1 12 Tf 10 50 Td (AB) Tj ET \
         0 0 1 rg BT /F3 10 Tf 10 80 Td (A) Tj ET \
         BT /F1 12 Tf 4 Tr (A) Tj ET 0 0 50 50 re f",
        "/Resources << /Font << /F1 10 0 R /F3 13 0 R >> >>",
        &[
            (10, &tt_font),
            (11, &tt_desc),
            (12, &tt_stream),
            (13, t3_font),
            (14, &t3_glyph),
        ],
    );
    let doc = document(file);
    let mut edit = Edit::new(doc.file());
    rewrite_pages(
        &mut edit,
        doc.loader(),
        &[0],
        &mut TextOutliner::new(),
        &CancelToken::default(),
    )
    .expect("outline text");
    let outlined = edit.commit();

    // No text events remain, only paths and clips.
    let list = events(&outlined);
    assert!(
        !list.iter().any(|e| matches!(
            e,
            Event::FillText { .. }
                | Event::StrokeText { .. }
                | Event::ClipText { .. }
                | Event::IgnoreText { .. }
        )),
        "text event remained: {list:?}"
    );
    assert!(list.iter().any(|e| matches!(e, Event::FillPath { .. })));
    assert!(list.iter().any(|e| matches!(e, Event::ClipPath { .. })));

    // Fonts were pruned from the page resources.
    let page = outlined.page(0).expect("page 0");
    let resources = outlined.get(page.dict(), "Resources");
    let fonts = resources
        .as_dict()
        .map(|dict| outlined.get(dict, "Font"))
        .unwrap_or_default();
    assert!(fonts.is_null(), "expected fonts pruned, got {fonts:?}");
}

#[test]
fn recolorer_converts_colors_shadings_and_images() {
    let image = stream_object(
        "/Type /XObject /Subtype /Image /Width 2 /Height 1 /BitsPerComponent 8 \
         /ColorSpace /DeviceRGB /Filter /ASCIIHexDecode",
        "FF000000FF00>",
    );
    let shading = "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 100 0] \
                   /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>";
    let spot = "[/Separation /BrandRed /DeviceCMYK \
                << /FunctionType 2 /Domain [0 1] /C0 [0 0 0 0] /C1 [0 1 1 0] /N 1 >>]";
    let file = page_file(
        "1 0 0 rg 0 0 10 10 re f \
         /Spot cs 0.8 sc 10 0 10 10 re f \
         /Sh1 sh /Im1 Do \
         BI /W 1 /H 1 /BPC 8 /CS /RGB /F /AHx ID FF0000> EI",
        "/Group << /S /Transparency /CS /DeviceRGB >> \
         /Resources << \
            /ColorSpace << /Spot 12 0 R >> \
            /Shading << /Sh1 11 0 R >> \
            /XObject << /Im1 10 0 R >> \
         >>",
        &[(10, &image), (11, shading), (12, spot)],
    );
    for (target, expected_kind) in [
        (TargetColors::Gray, ColorSpaceKind::Gray),
        (TargetColors::Rgb, ColorSpaceKind::Rgb),
        (TargetColors::Cmyk, ColorSpaceKind::Cmyk),
    ] {
        let doc = document(file.clone());
        let mut edit = Edit::new(doc.file());
        rewrite_pages(
            &mut edit,
            doc.loader(),
            &[0],
            &mut Recolorer::new(target),
            &CancelToken::default(),
        )
        .expect("recolor");
        let recolored = edit.commit();
        for event in events(&recolored) {
            match event {
                Event::FillPath { paint, .. } | Event::StrokePath { paint, .. } => {
                    assert_eq!(paint.space.kind(), expected_kind, "{target:?}");
                }
                Event::FillShading { shading, .. } => {
                    assert_eq!(shading.space.kind(), expected_kind, "{target:?}");
                }
                Event::FillImage { image, .. } => {
                    let ImageKind::Color(space) = image.kind() else {
                        panic!("expected color image");
                    };
                    assert_eq!(space.kind(), expected_kind, "{target:?}");
                }
                _ => {}
            }
        }
    }
}

#[test]
fn page_usage_lists_fonts_images_and_inks() {
    let (tt_font, tt_desc, tt_stream) = truetype_objects();
    let image = stream_object(
        "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 \
         /ColorSpace /DeviceCMYK /Filter /ASCIIHexDecode",
        "FF000000>",
    );
    let spot = "[/Separation /PantoneRed /DeviceCMYK \
                << /FunctionType 2 /Domain [0 1] /C0 [0 0 0 0] /C1 [0 1 1 0] /N 1 >>]";
    let mask_group = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10] \
         /Group << /S /Transparency /I true /CS /DeviceGray >>",
        "0 g 0 0 10 10 re f",
    );
    let file = page_file(
        "1 0 0 rg 0 0 10 10 re f \
         /GM gs \
         /Spot cs 0.5 sc BT /F1 10 Tf (AB) Tj ET \
         0.2 0 0 0 k 10 10 5 5 re f \
         /Im1 Do \
         BI /W 1 /H 1 /BPC 8 /CS /G ID \x00 EI",
        "/Resources << \
            /Font << /F1 10 0 R >> \
            /XObject << /Im1 13 0 R >> \
            /ColorSpace << /Spot 14 0 R >> \
            /ExtGState << /GM << /SMask << /S /Alpha /G 15 0 R >> >> >> \
         >>",
        &[
            (10, &tt_font),
            (11, &tt_desc),
            (12, &tt_stream),
            (13, &image),
            (14, spot),
            (15, &mask_group),
        ],
    );
    let doc = document(file);
    let usage = page_usage(doc.loader(), 0, &CancelToken::default()).expect("usage");
    assert_eq!(usage.fonts.len(), 1);
    assert!(usage.fonts[0].is_embedded);
    assert!(usage.fonts[0].codes.contains(&65));
    assert!(usage.fonts[0].codes.contains(&66));
    assert_eq!(usage.images.len(), 2);
    assert!(usage.images[0].object.is_some());
    assert!(usage.images[1].object.is_none());
    assert_eq!(
        usage.inks,
        ["PantoneRed", "Cyan", "Magenta", "Yellow", "Black"]
    );

    // A page with only RGB content and an alpha soft mask uses no printing inks.
    let rgb_with_mask = page_file(
        "/GM gs 1 0 0 rg 0 0 10 10 re f",
        "/Resources << /ExtGState << /GM << /SMask << /S /Alpha /G 15 0 R >> >> >>",
        &[(15, &mask_group)],
    );
    let rgb_doc = document(rgb_with_mask);
    let rgb_usage = page_usage(rgb_doc.loader(), 0, &CancelToken::default()).expect("usage");
    assert!(rgb_usage.inks.is_empty(), "inks: {:?}", rgb_usage.inks);
}

#[test]
fn custom_filter_rolls_back_edit_on_error() {
    struct FailOnFill;

    impl ContentFilter for FailOnFill {
        fn operation(
            &mut self,
            operation: &Operation,
            _context: &mut FilterContext<'_>,
        ) -> Result<Step, ContentError> {
            if matches!(operation, Operation::PaintPath(_)) {
                return Err(ContentError::Unsupported("no fills"));
            }
            Ok(Step::Keep)
        }
    }

    let file = page_file("0 0 10 10 re f", "", &[]);
    let doc = document(file);
    let mut edit = Edit::new(doc.file());
    let before_page = edit.file().page(0).expect("page 0");
    let err = rewrite_pages(
        &mut edit,
        doc.loader(),
        &[0],
        &mut FailOnFill,
        &CancelToken::default(),
    )
    .expect_err("filter fails");
    assert!(matches!(err, ContentError::Unsupported("no fills")));
    assert_eq!(edit.file().page(0).expect("page 0"), before_page);
}

#[test]
fn partial_redraw_reports_none_areas_and_everything() {
    let file = build(
        "/OCProperties << /OCGs [10 0 R] /D << /ON [10 0 R] >> >>",
        "/Resources << /Properties << /L1 10 0 R >> >>",
        "0 0 10 10 re f /OC /L1 BDC 50 50 20 20 re f EMC",
        &[(10, "<< /Type /OCG /Name (Box) >>")],
    );
    let doc = document(file);
    let opts = PageOptions::default();

    // Same snapshot -> None.
    assert_eq!(
        doc.page_change(&doc, 0, &opts).expect("diff"),
        PageChange::None
    );

    // Edit page 1 only -> page 0 is untouched (None).
    let mut edit_other = Edit::new(doc.file());
    let s = edit_other.add(Stream::new(Dict::new(), b"0 0 5 5 re f".as_slice()));
    edit_other
        .update_dict(id(4), |dict| dict.set("Contents", s))
        .expect("update page 1");
    let doc_other = doc.with_file(edit_other.commit());
    assert_eq!(
        doc.page_change(&doc_other, 0, &opts).expect("diff"),
        PageChange::None
    );

    // Move second rectangle on page 0 -> Areas covering old and new spots.
    let mut edit_move = Edit::new(doc.file());
    edit_move.set(
        id(5),
        Stream::new(
            Dict::new(),
            b"0 0 10 10 re f /OC /L1 BDC 50 100 20 20 re f EMC".as_slice(),
        ),
    );
    let doc_moved = doc.with_file(edit_move.commit());
    let PageChange::Areas(areas) = doc.page_change(&doc_moved, 0, &opts).expect("diff") else {
        panic!("expected Areas");
    };
    // Old rect (50, 130)-(70, 150) and new rect (50, 80)-(70, 100) in page space.
    assert_eq!(areas.len(), 2);
    assert!(areas.contains(&Rect::new(50.0, 130.0, 70.0, 150.0)));
    assert!(areas.contains(&Rect::new(50.0, 80.0, 70.0, 100.0)));

    // Toggle layer L1 off -> Areas containing only the toggled box.
    let mut layers = doc.layers().clone();
    layers.set_visibility(id(10), LayerVisibility::Hidden);
    let doc_hidden = doc.with_layers(layers);
    assert_eq!(
        doc.page_change(&doc_hidden, 0, &opts).expect("diff"),
        PageChange::Areas(vec![Rect::new(50.0, 130.0, 70.0, 150.0)])
    );

    // Rotate page 0 -> geometry changed -> Everything.
    let mut edit_rot = Edit::new(doc.file());
    edit_rot
        .update_dict(id(3), |dict| dict.set("Rotate", 90))
        .expect("rotate");
    let doc_rot = doc.with_file(edit_rot.commit());
    assert_eq!(
        doc.page_change(&doc_rot, 0, &opts).expect("diff"),
        PageChange::Everything
    );
}

#[test]
fn cancellation_determinism_and_multithreaded_reads_with_concurrent_edits() {
    let file = page_file("q 1 0 0 rg 10 20 30 40 re f Q 0 0 5 5 re S", "", &[]);
    let doc = document(file);

    // Cancellation stops display_list, page_count, rewrite_pages, and page_usage.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(matches!(
        PagedDocument::page_count(&doc, &cancelled),
        Err(PageError::Cancelled)
    ));
    let mut cancel_opts = PageOptions::default();
    cancel_opts.cancel = cancelled.clone();
    assert!(matches!(
        doc.display_list(0, &cancel_opts),
        Err(PageError::Cancelled)
    ));
    let mut edit = Edit::new(doc.file());
    assert!(matches!(
        rewrite_pages(
            &mut edit,
            doc.loader(),
            &[0],
            &mut Sanitizer::new(),
            &cancelled,
        ),
        Err(ContentError::Cancelled)
    ));
    assert!(matches!(
        page_usage(doc.loader(), 0, &cancelled),
        Err(ContentError::Cancelled)
    ));

    // Trace output is deterministic across threads even while another thread builds an edited snapshot.
    let expected = trace_doc(&doc, 0, &PageOptions::default());
    std::thread::scope(|scope| {
        let mut readers = Vec::new();
        for _ in 0..8 {
            let shared = doc.clone();
            readers.push(scope.spawn(move || trace_doc(&shared, 0, &PageOptions::default())));
        }
        let writer_doc = doc.clone();
        let edited = scope.spawn(move || {
            let mut edit = Edit::new(writer_doc.file());
            edit.set(
                id(5),
                Stream::new(Dict::new(), b"0 1 0 rg 0 0 10 10 re f".as_slice()),
            );
            edit.set_page_labels(&[LabelRange {
                first_page: 0,
                style: Some(LabelStyle::UpperLetters),
                prefix: String::new(),
                start: 1,
            }]);
            writer_doc.with_file(edit.commit())
        });

        for reader in readers {
            assert_eq!(reader.join().expect("reader"), expected);
        }
        let newer = edited.join().expect("writer");
        assert_ne!(trace_doc(&newer, 0, &PageOptions::default()), expected);
        assert_eq!(newer.page_label(0).as_deref(), Some("A"));
        assert_eq!(doc.page_label(0), None);
    });
}

#[test]
fn extgstate_transfer_functions_and_ais_apply_to_painted_colors_and_groups() {
    // Exponential transfer function `f(x) = 1 - x` (`C0 [1]`, `C1 [0]`, `N 1`).
    let invert_fn = "<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>";
    let mask_group = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 20 20] \
         /Group << /S /Transparency /I true /CS /DeviceGray >>",
        "0.5 g 0 0 20 20 re f",
    );
    let inner_group = stream_object(
        "/Type /XObject /Subtype /Form /BBox [0 0 20 20] \
         /Group << /S /Transparency /I true /K true >>",
        "0.2 0.4 0.8 rg 0 0 10 10 re f",
    );
    let file = page_file(
        "/GSInv gs 0.25 0.5 0.75 rg 0 0 10 10 re f \
         /GSId gs 0.25 0.5 0.75 rg 10 0 10 10 re f \
         /GSAis gs /Fm1 Do",
        "/Resources << \
            /XObject << /Fm1 12 0 R >> \
            /ExtGState << \
                /GSInv << /TR2 10 0 R >> \
                /GSId << /TR2 /Default >> \
                /GSAis << /AIS true /ca 0.5 /SMask << /S /Alpha /G 11 0 R >> >> \
            >> \
         >>",
        &[(10, invert_fn), (11, &mask_group), (12, &inner_group)],
    );
    let recorded = events(&file);
    let fills: Vec<_> = recorded
        .iter()
        .filter_map(|ev| match ev {
            Event::FillPath { paint, .. } => Some(paint),
            _ => None,
        })
        .collect();
    assert!(
        fills.len() >= 3,
        "expected at least 3 fills, got {}",
        fills.len()
    );
    // First fill has `TR2` `1 - x` applied to `[0.25, 0.5, 0.75]` -> `[0.75, 0.5, 0.25]`.
    assert!((fills[0].components[0] - 0.75).abs() < 1e-5);
    assert!((fills[0].components[1] - 0.5).abs() < 1e-5);
    assert!((fills[0].components[2] - 0.25).abs() < 1e-5);
    // Second fill reset `/TR2 /Default` -> `[0.25, 0.5, 0.75]`.
    assert!((fills[1].components[0] - 0.25).abs() < 1e-5);
    assert!((fills[1].components[1] - 0.5).abs() < 1e-5);
    assert!((fills[1].components[2] - 0.75).abs() < 1e-5);
    // Form transparency group pushes a soft mask + isolated knockout group.
    assert!(recorded.iter().any(|ev| matches!(ev, Event::BeginMask(_))));
    assert!(
        recorded
            .iter()
            .any(|ev| matches!(ev, Event::BeginGroup(g) if g.isolated && g.knockout))
    );
}

#[test]
fn type3_word_spacing_applies_only_to_single_byte_0x20_and_scales_glyph_widths() {
    let glyph_a = stream_object("", "50 0 0 0 40 80 d1 0 0 40 80 re f");
    let glyph_sp = stream_object("", "20 0 d0");
    let t3_font = "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 100 100] \
                   /FontMatrix [0.01 0 0 0.01 0 0] \
                   /CharProcs << /A 11 0 R /altsp 12 0 R >> \
                   /Encoding << /Differences [33 /altsp 65 /A] >> \
                   /FirstChar 65 /LastChar 65 /Widths [50] >>";
    // At size 10 and Tw = 7:
    // - 'A' (65) advances by `50 * 0.01 * 10 = 5.0` -> next glyph at x = 15.0
    // - ' ' (32, `0x20`, width 0) advances by `0 + Tw = 7.0` -> next 'A' at x = 22.0
    // - '!' (33, `/altsp`, `d0` width 20, NOT `0x20`) advances by `20 * 0.01 * 10 = 2.0` (NO `Tw`!) -> final 'A' at x = 29.0
    let file = page_file(
        "BT /F3 10 Tf 7 Tw 10 50 Td (A A!A) Tj ET",
        "/Resources << /Font << /F3 10 0 R >> >>",
        &[(10, t3_font), (11, &glyph_a), (12, &glyph_sp)],
    );
    let recorded = events(&file);
    let text = recorded
        .iter()
        .find_map(|ev| match ev {
            Event::FillText { text, .. } => Some(text),
            _ => None,
        })
        .expect("FillText event");
    let span = &text.spans[0];
    let origins_x: Vec<f32> = span.glyphs.iter().map(|g| g.origin.x).collect();
    assert_eq!(origins_x.len(), 5);
    assert!((origins_x[0] - 10.0).abs() < 1e-4);
    assert!((origins_x[1] - 15.0).abs() < 1e-4);
    assert!((origins_x[2] - 22.0).abs() < 1e-4);
    assert!((origins_x[3] - 27.0).abs() < 1e-4);
    assert!((origins_x[4] - 29.0).abs() < 1e-4);
}

#[test]
fn document_with_zoom_switches_ocg_usage_zoom_layers() {
    let file = build(
        "/OCProperties << /OCGs [10 0 R] /D << /BaseState /ON >> >>",
        "/Resources << /Properties << /LZoom 10 0 R >> >>",
        "/OC /LZoom BDC 10 10 30 30 re f EMC",
        &[(
            10,
            "<< /Type /OCG /Name (HighZoom) /Usage << /Zoom << /min 2.0 /max 5.0 >> >> >>",
        )],
    );
    let doc = document(file);
    let low = doc
        .with_zoom(1.0)
        .display_list(0, &PageOptions::default())
        .expect("1x display list");
    assert!(!low.events().any(|e| matches!(e, Event::FillPath { .. })));

    let high = doc
        .with_zoom(2.5)
        .display_list(0, &PageOptions::default())
        .expect("2.5x display list");
    assert!(high.events().any(|e| matches!(e, Event::FillPath { .. })));
}
