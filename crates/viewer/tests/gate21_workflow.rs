//! Gate 21 end-to-end headless workflow integration tests for Phase 21 (`E-52`, `E-63`, `E-64`,
//! `E-71`..`E-77`, `E-79`).

#![forbid(unsafe_code)]

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rupdf::codec::encode_flate;
use rupdf_color::ColorSpace;
use rupdf_core::{CancelToken, IntRect, Point, Rect};
use rupdf_pdf::interactive::{
    AnnotationEdit, AnnotationKind, Appearances, FieldKind, FieldValue, Form, FormEdit, Sound,
    annotations,
};
use rupdf_pdf::protect::{ByteRangeCoverage, Certificate, KeySigner, SignatureCheck};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::{WriteMode, WriteOptions, write as write_pdf};
use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, FileSpec, Object, PdfString, Stream};
use rupdf_render::{PixelFormat, Pixmap, Samples};
use rupdf_viewer::a11y::{AccessibilityTreeBuilder, ROOT_NODE_ID};
use rupdf_viewer::accessibility_media::{
    MediaConsent, MediaKind, MediaPanel, MockSpeechBackend, ReadAloudController, ReadAloudState,
    ViewerOcrBackend, ViewerOcrController, ViewerOcrRegion, ViewerOcrResult, ViewerOcrSpan,
};
use rupdf_viewer::actions::{Action, PanelKind};
use rupdf_viewer::canvas_tools::{
    AltTextPanel, CanvasTool, CanvasToolState, MeasureTool, MeasureUnit, MeasurementResult,
    PolygonClosure,
};
use rupdf_viewer::cli::ViewerConfig;
use rupdf_viewer::color_mode::{
    MarginAutoCrop, NightLight, apply_night_light_rgba8, detect_content_crop_box,
};
use rupdf_viewer::gestures::{
    GestureEvent, GestureRecognizer, PenSample, SwipeDirection, TouchPhase, TouchPoint,
};
use rupdf_viewer::panels::{FormsPanel, SignaturesPanel};
use rupdf_viewer::print_job::{
    MemorySpooler, PrintDuplex, PrintJobConfig, PrintPageRange, PrintScalingMode,
    SystemCommandSpooler,
};
use rupdf_viewer::synctex::SyncTeXIndex;
use rupdf_viewer::tabs::ViewerApp;
use rupdf_viewer::ui::{Framebuffer, UiCompositor};

/// Valid self-signed ECDSA P-256 X.509 v3 test certificate (`CN=Gate21 Test Signer`,
/// valid `2020-01-01`..`2040-01-01`, `BasicConstraints: CA=TRUE`,
/// `KeyUsage: DigitalSignature | KeyCertSign`).
const TEST_CERT_HEX: &str = "\
308201533081FAA003020102020900943B675BB3F3674E300A06082A8648CE3D\
040302301D311B3019060355040313124761746532312054657374205369676E\
6572301E170D3230303130313030303030305A170D3430303130313030303030\
305A301D311B3019060355040313124761746532312054657374205369676E65\
723059301306072A8648CE3D020106082A8648CE3D030107034200046A7D7258\
B9C5EE3394A0BBB8ABF8939DBC1493ABBC977A8B5C87F01226987F8761C4E7F4\
2749827DF940670F7441B4D4D05CBC0957FBF3E4D385FCB0BD5ED8E2A3233021\
300F0603551D130101FF040530030101FF300E0603551D0F0101FF0404030202\
84300A06082A8648CE3D0403020348003045022100AC839FC05EE6C3007C51D5\
2C39F8DF5324533B069F597B68B576DE555859CC5E022051052219B0602158C8\
4A4B659C2D0F1731D4743EC9034DF9AF9A158434998181";

/// Matching PKCS#8 DER private key (ECDSA P-256) for [`TEST_CERT_HEX`].
const TEST_PKCS8_HEX: &str = "\
3041020100301306072A8648CE3D020106082A8648CE3D030107042730250201\
01042031D6AEEA6A5D4B8FFA9DA554ABCE0D0D3D5AA73E6450277078B5456116\
B94F5B";

fn decode_hex(hex: &str) -> Vec<u8> {
    let bytes = hex.as_bytes();
    assert_eq!(bytes.len() % 2, 0, "hex length must be even");
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = char::from(pair[0]).to_digit(16).expect("valid hex hi");
        let lo = char::from(pair[1]).to_digit(16).expect("valid hex lo");
        out.push(((hi << 4) | lo) as u8);
    }
    out
}

fn test_signer_and_cert() -> (KeySigner, Certificate) {
    let cert_der = decode_hex(TEST_CERT_HEX);
    let key_der = decode_hex(TEST_PKCS8_HEX);
    let cert = Certificate::from_bytes(&cert_der).expect("parse test certificate");
    let signer =
        KeySigner::from_pkcs8(&key_der, std::slice::from_ref(&cert)).expect("build KeySigner");
    (signer, cert)
}

fn build_gate21_workflow_pdf() -> Arc<[u8]> {
    let mut edit = Edit::new(&PdfFile::empty());

    let mut font = Dict::new();
    font.set("Type", Object::name("Font"));
    font.set("Subtype", Object::name("Type1"));
    font.set("BaseFont", Object::name("Helvetica"));
    let font_ref = edit.add(font);

    // Embed a tiny 4x4 RGB image XObject so AltTextPanel discovers a real figure on page 0.
    let mut img_dict = Dict::new();
    img_dict.set("Type", Object::name("XObject"));
    img_dict.set("Subtype", Object::name("Image"));
    img_dict.set("Width", 4);
    img_dict.set("Height", 4);
    img_dict.set("ColorSpace", Object::name("DeviceRGB"));
    img_dict.set("BitsPerComponent", 8);
    let img_pixels = vec![40_u8, 120, 210].repeat(16);
    let img_ref = edit.add(Stream::new(img_dict, img_pixels));

    let mut fonts = Dict::new();
    fonts.set("F1", font_ref);
    let mut xobjects = Dict::new();
    xobjects.set("Im1", img_ref);
    let mut res = Dict::new();
    res.set("Font", fonts);
    res.set("XObject", xobjects);

    // Page 0: text sentences, raster figure + caption, and `/VP` `/Measure` (`1 in = 10 ft`).
    let page0_content = concat!(
        "BT /F1 14 Tf 40 720 Td (Gate 21 Contract. Ready for review! Approved?) Tj ET\n",
        "q 120 0 0 80 40 560 cm /Im1 Do Q\n",
        "BT /F1 11 Tf 40 540 Td (Figure 1: System architecture diagram) Tj ET\n",
    );
    let s0 = edit.add(Stream::new(Dict::new(), page0_content.as_bytes().to_vec()));

    let mut x_fmt = Dict::new();
    x_fmt.set("Type", Object::name("NumberFormat"));
    x_fmt.set("U", Object::String(PdfString::from_text("ft")));
    x_fmt.set("C", 10.0 / 72.0);
    let mut measure = Dict::new();
    measure.set("Type", Object::name("Measure"));
    measure.set("Subtype", Object::name("RL"));
    measure.set("R", Object::String(PdfString::from_text("1 in = 10 ft")));
    measure.set("X", vec![Object::from(x_fmt)]);
    let mut vp = Dict::new();
    vp.set("Type", Object::name("Viewport"));
    vp.set(
        "BBox",
        vec![
            Object::Int(0),
            Object::Int(0),
            Object::Int(612),
            Object::Int(792),
        ],
    );
    vp.set("Measure", measure);

    let mut page0 = Dict::new();
    page0.set(
        "MediaBox",
        vec![
            Object::Int(0),
            Object::Int(0),
            Object::Int(612),
            Object::Int(792),
        ],
    );
    page0.set("Resources", res.clone());
    page0.set("Contents", s0);
    page0.set("VP", vec![Object::from(vp)]);
    edit.insert_page(0, page0).expect("insert page 0");

    // Page 1: second page for print ranges and swipe navigation.
    let s1 = edit.add(Stream::new(
        Dict::new(),
        b"BT /F1 14 Tf 40 720 Td (Page Two Appendix.) Tj ET".as_slice(),
    ));
    let mut page1 = Dict::new();
    page1.set(
        "MediaBox",
        vec![
            Object::Int(0),
            Object::Int(0),
            Object::Int(612),
            Object::Int(792),
        ],
    );
    page1.set("Resources", res);
    page1.set("Contents", s1);
    edit.insert_page(1, page1).expect("insert page 1");

    // Add AcroForm text field and unsigned signature field on page 0.
    let mut looks = Appearances::new(LoaderOptions::default());
    FormEdit::new(&mut edit)
        .create_field(
            0,
            "reviewer_role",
            FieldKind::Text,
            Rect::new(40.0, 420.0, 260.0, 450.0),
            &mut looks,
        )
        .expect("create text field");
    FormEdit::new(&mut edit)
        .create_field(
            0,
            "approval_sig",
            FieldKind::Signature,
            Rect::new(40.0, 320.0, 260.0, 380.0),
            &mut looks,
        )
        .expect("create signature field");
    looks.finish(&mut edit).expect("finish appearances");

    let file = edit.commit();
    let bytes = write_pdf(&file, &WriteOptions::default()).expect("write workflow pdf");
    Arc::from(bytes)
}

#[test]
fn gate21_end_to_end_annotate_fill_sign_print_save_and_reopen() {
    let cancel = CancelToken::new();
    let pdf_bytes = build_gate21_workflow_pdf();
    let (signer, cert) = test_signer_and_cert();

    // 1. Open the PDF with an AcroForm field + unsigned signature field in headless ViewerApp.
    let mut app = ViewerApp::new(ViewerConfig::default());
    app.resize(1024, 720);
    app.open_bytes("contract.pdf", pdf_bytes, None)
        .expect("open contract pdf");
    {
        let tab = app.active_tab().expect("active tab");
        assert_eq!(tab.forms.fields.len(), 2);
        assert_eq!(tab.signatures.fields.len(), 1);
        assert!(!tab.signatures.fields[0].is_signed);
    }

    // 2. Add a sticky note comment AND an ink stroke via CanvasToolState (plus undo/redo check).
    {
        let tab = app.active_tab_mut().expect("active tab");
        tab.canvas_tools.select_tool(CanvasTool::StickyNote);
        tab.canvas_tools.note_text = "Verified clauses 1-4".to_owned();
        tab.canvas_tools
            .begin_drag(0, Point::new(320.0, 140.0), 0.5);
        let note_draft = tab.canvas_tools.finish_drag().expect("note draft");
        tab.commit_canvas_draft(&note_draft, &cancel)
            .expect("commit sticky note");

        tab.canvas_tools.select_tool(CanvasTool::Ink);
        tab.canvas_tools.stroke_width = 2.5;
        tab.canvas_tools
            .begin_drag(0, Point::new(300.0, 220.0), 0.25);
        tab.canvas_tools.push_point(Point::new(360.0, 240.0), 0.75);
        tab.canvas_tools.push_point(Point::new(420.0, 230.0), 0.55);
        let ink_draft = tab.canvas_tools.finish_drag().expect("ink draft");
        tab.commit_canvas_draft(&ink_draft, &cancel)
            .expect("commit ink stroke");
    }

    // Verify Undo reverts ink stroke while keeping sticky note, and Redo restores ink stroke.
    let count_with_both = annotations(
        app.active_tab()
            .expect("tab")
            .document
            .pdf_file()
            .expect("pdf"),
        0,
    )
    .expect("annots")
    .len();
    assert_eq!(count_with_both, 4); // 2 widgets + 1 sticky note + 1 ink

    app.handle_action(Action::Undo, None);
    let count_after_undo = annotations(
        app.active_tab()
            .expect("tab")
            .document
            .pdf_file()
            .expect("pdf"),
        0,
    )
    .expect("annots")
    .len();
    assert_eq!(count_after_undo, 3);

    app.handle_action(Action::Redo, None);
    let count_after_redo = annotations(
        app.active_tab()
            .expect("tab")
            .document
            .pdf_file()
            .expect("pdf"),
        0,
    )
    .expect("annots")
    .len();
    assert_eq!(count_after_redo, 4);

    // 3. Fill the form field via FormsPanel.
    {
        let tab = app.active_tab_mut().expect("tab");
        let file = tab.document.pdf_file().expect("pdf").clone();
        let field_id = Form::new(&file)
            .find("reviewer_role")
            .and_then(|f| f.id())
            .expect("reviewer_role id");
        let edited = FormsPanel::set_field_value_no_js(
            &file,
            field_id,
            &FieldValue::Text("Principal Engineer".to_owned()),
        )
        .expect("fill reviewer_role");
        tab.commit_pdf_snapshot("Fill reviewer_role", edited, &cancel)
            .expect("commit form value");
    }

    // 4. Sign the signature field via KeySigner and inspect coverage, trust, later_changes, and
    //    signed revision via SignaturesPanel.
    let signed_snapshot = {
        let tab = app.active_tab_mut().expect("tab");
        tab.signatures.verify_options.roots = vec![cert.clone()];
        tab.signatures.sign_reason = "Gate 21 Approval".to_owned();
        tab.signatures.sign_location = "Headless Test Lab".to_owned();
        let file = tab.document.pdf_file().expect("pdf").clone();
        let signed = tab
            .signatures
            .sign_with_signer(&file, &signer, Some("approval_sig".to_owned()))
            .expect("sign approval_sig");
        tab.commit_pdf_snapshot("Sign approval_sig", signed.clone(), &cancel)
            .expect("commit signed snapshot");

        assert_eq!(tab.signatures.reports.len(), 1);
        let report = &tab.signatures.reports[0];
        assert_eq!(report.field_name, "approval_sig");
        assert!(report.digest_matches);
        assert_eq!(report.signature_check, SignatureCheck::Valid);
        assert_eq!(report.coverage, ByteRangeCoverage::WholeFile);

        let info = tab
            .signatures
            .fields
            .iter()
            .find(|f| f.field_name == "approval_sig")
            .expect("approval_sig field info");
        assert!(info.is_signed);
        assert!(info.chain_trusted);
        assert_eq!(info.trust_summary, "Trust: Trusted root");
        assert_eq!(info.coverage_summary, "Coverage: Whole file");
        assert!(info.later_changes.is_empty());
        assert!(info.later_changes_allowed);
        assert!(info.revision_index.is_some());
        signed
    };

    // Inspect the exact signed revision snapshot via SignaturesPanel::inspect_signed_revision.
    let rev_file = SignaturesPanel::inspect_signed_revision(&signed_snapshot, 0)
        .expect("inspect signed revision 0");
    assert_eq!(
        Form::new(&rev_file)
            .find("reviewer_role")
            .expect("reviewer_role in revision")
            .value(),
        FieldValue::Text("Principal Engineer".to_owned())
    );

    // Also verify post-signing incremental update detection (`later_changes`) + historical
    // revision snapshot isolation on a separate branched copy.
    {
        let mut branch_tools = CanvasToolState::new();
        branch_tools.select_tool(CanvasTool::StickyNote);
        branch_tools.note_text = "Post-sign note".to_owned();
        branch_tools.begin_drag(0, Point::new(460.0, 120.0), 0.5);
        let post_draft = branch_tools.finish_drag().expect("post-sign draft");
        let (post_edited, _) = post_draft
            .apply_to_pdf(&signed_snapshot)
            .expect("apply post-sign annot");
        let inc_bytes = write_pdf(
            &post_edited,
            &WriteOptions {
                mode: WriteMode::Incremental,
                ..WriteOptions::default()
            },
        )
        .expect("incremental write");
        let reopened_post = PdfFile::open(
            Arc::from(inc_bytes),
            &rupdf_pdf::syntax::OpenOptions::default(),
        )
        .expect("reopen post-sign incremental");
        let mut post_panel = SignaturesPanel::default();
        post_panel.verify_options.roots = vec![cert.clone()];
        post_panel.refresh_and_verify(&reopened_post);
        assert_eq!(post_panel.reports.len(), 1);
        assert!(post_panel.reports[0].digest_matches);
        assert_eq!(post_panel.reports[0].signature_check, SignatureCheck::Valid);
        assert!(matches!(
            post_panel.reports[0].coverage,
            ByteRangeCoverage::SignedRevision { .. }
        ));
        assert!(!post_panel.fields[0].later_changes.is_empty());

        // Inspecting revision 0 must show only the 4 pre-post-sign annotations (not the 5th).
        let earlier_rev = SignaturesPanel::inspect_signed_revision(&reopened_post, 0)
            .expect("inspect earlier revision");
        assert_eq!(annotations(&earlier_rev, 0).expect("rev annots").len(), 4);
        assert_eq!(
            annotations(&reopened_post, 0).expect("latest annots").len(),
            5
        );
    }

    // 5. Execute a PrintJob through MemorySpooler (and verify SystemCommandSpooler PWG output).
    let mem_spooler = MemorySpooler::new();
    let mut print_cfg = PrintJobConfig::new("Gate 21 Contract Print");
    print_cfg.page_range = PrintPageRange::Range(vec![0, 1]);
    print_cfg.duplex = PrintDuplex::LongEdge;
    print_cfg.scaling = PrintScalingMode::Fit;
    print_cfg.copies = 1;
    print_cfg.dpi = 72.0;

    let summary = app
        .print_active_tab(&print_cfg, &mem_spooler)
        .expect("execute print job");
    assert_eq!(summary.pages_printed, 2);
    assert_eq!(summary.duplex, PrintDuplex::LongEdge);
    assert!(summary.bytes_spooled > 0);
    let recorded = mem_spooler.jobs();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].finished);
    assert_eq!(recorded[0].pages.len(), 2);
    assert_eq!(recorded[0].pages[0].page_index, 0);
    assert_eq!(recorded[0].pages[1].page_index, 1);
    assert!(recorded[0].pages[0].width > 0 && recorded[0].pages[0].height > 0);

    let sys_spooler = SystemCommandSpooler::in_memory_staging();
    let sys_summary = app
        .print_active_tab(&print_cfg, &sys_spooler)
        .expect("system spool print");
    assert_eq!(sys_summary.pages_printed, 2);
    let pwg = sys_spooler.last_spooled_bytes().expect("pwg bytes");
    assert!(pwg.starts_with(b"RaS2PwgRaster"));

    // 6. Save cleanly to disk and reopen in a fresh ViewerApp to verify comment, ink stroke,
    //    form value, and valid cryptographic signature all persisted intact!
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let saved_path = std::env::temp_dir().join(format!(
        "rupdf_gate21_workflow_{}_{stamp}.pdf",
        std::process::id()
    ));

    app.active_tab_mut()
        .expect("active tab")
        .save_as(&saved_path)
        .expect("save signed contract");

    let mut reopened_app = ViewerApp::new(ViewerConfig::default());
    reopened_app
        .open_local(&saved_path, None)
        .expect("reopen saved contract");
    let _ = fs::remove_file(&saved_path);

    let reopened_tab = reopened_app.active_tab_mut().expect("reopened tab");
    reopened_tab.signatures.verify_options.roots = vec![cert];
    let reopened_file = reopened_tab
        .document
        .pdf_file()
        .expect("reopened pdf")
        .clone();
    reopened_tab.signatures.refresh_and_verify(&reopened_file);

    // Check annotations persisted (sticky note + ink stroke + 2 widgets).
    let persisted_annots = annotations(&reopened_file, 0).expect("reopened annots");
    assert!(
        persisted_annots
            .iter()
            .any(|a| a.kind() == Some(AnnotationKind::Text)
                && a.contents() == "Verified clauses 1-4"),
        "sticky note comment must persist across save/reopen"
    );
    assert!(
        persisted_annots
            .iter()
            .any(|a| a.kind() == Some(AnnotationKind::Ink)),
        "ink stroke annotation must persist across save/reopen"
    );

    // Check form value persisted.
    assert_eq!(
        Form::new(&reopened_file)
            .find("reviewer_role")
            .expect("reopened reviewer_role")
            .value(),
        FieldValue::Text("Principal Engineer".to_owned())
    );

    // Check signature remained cryptographically valid and trusted after save/reopen.
    assert_eq!(reopened_tab.signatures.reports.len(), 1);
    let sig_rep = &reopened_tab.signatures.reports[0];
    assert!(sig_rep.digest_matches);
    assert_eq!(sig_rep.signature_check, SignatureCheck::Valid);
    assert_eq!(sig_rep.coverage, ByteRangeCoverage::WholeFile);
    assert!(reopened_tab.signatures.fields[0].chain_trusted);
}

#[test]
fn gate21_synctex_measure_alt_text_read_aloud_ocr_media_night_light_and_gestures() {
    let cancel = CancelToken::new();
    let pdf_bytes = build_gate21_workflow_pdf();
    let mut app = ViewerApp::new(ViewerConfig::default());
    app.resize(1024, 720);
    app.open_bytes("gate21_suite.pdf", pdf_bytes, None)
        .expect("open pdf");

    // 1. SyncTeX forward & inverse search (plain and `.synctex.gz`).
    let synctex_plain = "\
SyncTeX Version:1
Input:1:./thesis/main.tex
Output:main.pdf
Magnification:1000
Unit:1
X Offset:0
Y Offset:0
Content:
{1
[1,20:4736286,9472573:26214400,786432,196608
(1,22,7:4736286,9472573:13107200,655360,131072
x1,22,7:4736286,9472573
)
]
}1
Postamble:
SyncTeX Version:1
";
    let zlib = encode_flate(synctex_plain.as_bytes(), 6);
    let mut gz = vec![0x1F, 0x8B, 0x08, 0x00, 0, 0, 0, 0, 0, 0x03];
    gz.extend_from_slice(&zlib[2..zlib.len() - 4]);
    gz.extend_from_slice(&[0, 0, 0, 0]);
    gz.extend_from_slice(&(synctex_plain.len() as u32).to_le_bytes());

    let idx = SyncTeXIndex::parse(&gz).expect("parse synctex.gz");
    let targets = idx.forward_search("main.tex", 22, Some(7));
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].page, 0);
    let inv = idx
        .inverse_search(
            0,
            (targets[0].rect.x0 + targets[0].rect.x1) * 0.5,
            (targets[0].rect.y0 + targets[0].rect.y1) * 0.5,
        )
        .expect("inverse search");
    assert_eq!(inv.file, "./thesis/main.tex");
    assert_eq!(inv.line, 22);
    assert_eq!(inv.column, Some(7));

    // 2. MeasureTool reads PDF `/VP` `/Measure` (`1 in = 10 ft`) and computes distance/area/perimeter.
    {
        let tab = app.active_tab_mut().expect("tab");
        assert_eq!(tab.measure_tool.scale.unit, MeasureUnit::Feet);
        let dist = tab
            .measure_tool
            .measure_distance(Point::new(0.0, 0.0), Point::new(144.0, 0.0));
        match dist {
            MeasurementResult::Distance {
                scaled_value, unit, ..
            } => {
                assert!((scaled_value - 20.0).abs() < 1e-3);
                assert_eq!(unit, MeasureUnit::Feet);
            }
            _ => panic!("expected distance"),
        }
        let rect_verts = [
            Point::new(0.0, 0.0),
            Point::new(72.0, 0.0),
            Point::new(72.0, 72.0),
            Point::new(0.0, 72.0),
        ];
        let area = tab.measure_tool.measure_area(&rect_verts);
        match area {
            MeasurementResult::Area { scaled_value, .. } => {
                assert!((scaled_value - 100.0).abs() < 1e-3);
            }
            _ => panic!("expected area"),
        }
        let perim = tab
            .measure_tool
            .measure_perimeter(&rect_verts, PolygonClosure::Closed);
        match perim {
            MeasurementResult::Perimeter { scaled_value, .. } => {
                assert!((scaled_value - 40.0).abs() < 1e-3);
            }
            _ => panic!("expected perimeter"),
        }
        // Recalibrate manually to millimeters (`72 pt = 25.4 mm`).
        tab.measure_tool
            .calibrate(
                Point::new(0.0, 0.0),
                Point::new(72.0, 0.0),
                25.4,
                MeasureUnit::Millimeters,
            )
            .expect("calibrate");
        assert_eq!(tab.measure_tool.scale.unit, MeasureUnit::Millimeters);
    }

    // 3. AltTextPanel enumerates page 0 figure, suggests caption-based alt text, edits & approves.
    {
        let tab = app.active_tab_mut().expect("tab");
        let count = tab.refresh_alt_text(&cancel).expect("refresh alt text");
        assert_eq!(count, 1);
        assert_eq!(tab.alt_text.items[0].figure_index, 0);
        assert!(tab.alt_text.items[0].current_alt.is_none());
        assert!(
            tab.alt_text.items[0]
                .suggested_alt
                .contains("Figure 1: System architecture diagram"),
            "unexpected suggestion: {}",
            tab.alt_text.items[0].suggested_alt
        );
        assert!(tab.alt_text.edit_alt(0, "System architecture diagram"));
        assert!(!tab.alt_text.items[0].approved);
        assert!(tab.alt_text.approve(0));
        assert!(tab.alt_text.items[0].approved);
        assert_eq!(tab.alt_text.unapproved_count(), 0);
        let _ = AltTextPanel::new();
    }

    // 4. ReadAloudController splits sentences with quads and steps via MockSpeechBackend.
    {
        let tab = app.active_tab_mut().expect("tab");
        let sent_count = tab.load_read_aloud_current_page().expect("load sentences");
        assert!(sent_count >= 3);
        tab.read_aloud.set_rate(1.25);
        let speech = MockSpeechBackend::new();
        tab.read_aloud.play(&speech).expect("play");
        assert_eq!(tab.read_aloud.state(), ReadAloudState::Speaking);
        tab.read_aloud.next_sentence(&speech).expect("next");
        assert_eq!(tab.read_aloud.current_index(), 1);
        tab.read_aloud.pause(&speech).expect("pause");
        assert_eq!(tab.read_aloud.state(), ReadAloudState::Paused);
        tab.read_aloud.stop(&speech).expect("stop");
        assert_eq!(tab.read_aloud.state(), ReadAloudState::Stopped);
        assert_eq!(speech.spoken_utterances().len(), 2);
        let _ = ReadAloudController::new();
    }

    // 5. ViewerOcrController renders a region and caches results.
    {
        struct StubOcr(AtomicUsize);
        impl ViewerOcrBackend for StubOcr {
            fn recognize(
                &self,
                pixmap: &Pixmap,
                page: usize,
                region: Option<Rect>,
                dpi: f32,
                _cancel: &CancelToken,
            ) -> Result<ViewerOcrResult, rupdf_viewer::ViewerError> {
                let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(ViewerOcrResult {
                    page,
                    region,
                    dpi,
                    text: format!("Run {n} ({}x{})", pixmap.width(), pixmap.height()),
                    spans: vec![ViewerOcrSpan {
                        text: "Gate 21".to_owned(),
                        bbox: region.unwrap_or_else(|| Rect::new(0.0, 0.0, 50.0, 20.0)),
                        confidence: 0.99,
                    }],
                })
            }
        }

        let backend = StubOcr(AtomicUsize::new(0));
        let tab = app.active_tab_mut().expect("tab");
        let region = ViewerOcrRegion::sub_region(0, Rect::new(30.0, 40.0, 320.0, 120.0), 144.0);
        let r1 = tab
            .ocr
            .recognize_region(&tab.document, region, &backend, &cancel)
            .expect("ocr 1");
        let r2 = tab
            .ocr
            .recognize_region(&tab.document, region, &backend, &cancel)
            .expect("ocr cached");
        assert_eq!(r1, r2);
        assert_eq!(backend.0.load(Ordering::Relaxed), 1);
        let _ = ViewerOcrController::new();
    }

    // 6. MediaPanel opt-in consent guard (never auto-plays).
    {
        let mut edit = Edit::new(&PdfFile::empty());
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(400),
                Object::Int(400),
            ],
        );
        edit.insert_page(0, page).expect("insert media page");
        let mut looks = Appearances::new(LoaderOptions::default());

        let mut sound = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::Sound,
            Rect::new(10.0, 10.0, 40.0, 40.0),
        )
        .expect("create sound");
        sound.set_contents("Audio Note");
        sound.set_sound(&Sound {
            rate: 16_000.0,
            channels: 1,
            bits: 16,
            encoding: "Signed".to_owned(),
            data: vec![1, 2, 3, 4, 5, 6],
        });
        sound.finish(&mut looks).expect("finish sound");

        let spec = FileSpec {
            name: "demo.webm".to_owned(),
            mime_type: Some("video/webm".to_owned()),
            ..FileSpec::default()
        };
        let fs_ref = edit.embed_file(&spec, b"WEBM-PAYLOAD");
        let mut assets = Dict::new();
        assets.set(
            "Names",
            vec![
                Object::String(PdfString::from_text("demo.webm")),
                Object::Reference(fs_ref),
            ],
        );
        let mut rm = Dict::new();
        rm.set("Assets", assets);
        let mut rm_annot = AnnotationEdit::create(
            &mut edit,
            0,
            AnnotationKind::RichMedia,
            Rect::new(60.0, 10.0, 180.0, 90.0),
        )
        .expect("create richmedia");
        rm_annot.set_entry("RichMediaContent", Some(Object::from(rm)));
        rm_annot.finish(&mut looks).expect("finish richmedia");
        looks.finish(&mut edit).expect("finish looks");
        let media_file = edit.commit();

        let mut media_panel = MediaPanel::new();
        media_panel.refresh(&media_file, 0);
        assert_eq!(media_panel.items.len(), 2);
        assert_eq!(media_panel.items[0].kind, MediaKind::Sound);
        assert_eq!(media_panel.items[1].kind, MediaKind::RichMedia);
        assert_eq!(media_panel.items[0].consent, MediaConsent::Pending);
        assert!(
            media_panel
                .extract_playable_payload(&media_file, 0)
                .is_err()
        );
        media_panel.allow_playback(0).expect("allow sound");
        let sound_payload = media_panel
            .extract_playable_payload(&media_file, 0)
            .expect("extract sound");
        assert_eq!(sound_payload.bytes, vec![1, 2, 3, 4, 5, 6]);
        assert!(
            media_panel
                .extract_playable_payload(&media_file, 0)
                .is_err()
        );
    }

    // 7. NightLight warm amber filter + MarginAutoCrop content detection.
    {
        let mut px = vec![255_u8, 255, 255, 255];
        apply_night_light_rgba8(&mut px, NightLight::warm(2700));
        assert_eq!(px[0], 255);
        assert!(px[2] < px[1] && px[1] < px[0]);

        let area = IntRect::new(0, 0, 30, 30);
        let fmt = PixelFormat::new(ColorSpace::device_rgb());
        let mut rgb = vec![255_u8; 30 * 30 * 3];
        for y in 8..22 {
            for x in 5..25 {
                let idx = (y * 30 + x) * 3;
                rgb[idx] = 10;
                rgb[idx + 1] = 10;
                rgb[idx + 2] = 10;
            }
        }
        let pm = Pixmap::from_samples(area, fmt, 30 * 3, Samples::Eight(rgb), 1024 * 1024)
            .expect("pixmap");
        assert_eq!(
            detect_content_crop_box(&pm, 245),
            IntRect::new(5, 8, 25, 22)
        );
        assert_eq!(
            MarginAutoCrop::enabled_with(245, 3).crop_box(&pm),
            IntRect::new(2, 5, 28, 25)
        );
    }

    // 8. GestureRecognizer pinch-zoom, swipe page turn, pen pressure, and ViewerApp wiring.
    {
        let mut rec = GestureRecognizer::new();
        let _ = rec.on_touch(TouchPhase::Started, TouchPoint::new(1, 100.0, 200.0));
        let _ = rec.on_touch(TouchPhase::Started, TouchPoint::new(2, 200.0, 200.0));
        let evs = rec.on_touch(TouchPhase::Moved, TouchPoint::new(2, 260.0, 200.0));
        assert!(evs.iter().any(|e| matches!(
            e,
            GestureEvent::PinchZoom { scale_factor, .. } if *scale_factor > 1.0
        )));
        let _ = rec.on_touch(TouchPhase::Ended, TouchPoint::new(1, 100.0, 200.0));
        let _ = rec.on_touch(TouchPhase::Ended, TouchPoint::new(2, 260.0, 200.0));

        let _ = rec.on_touch(TouchPhase::Started, TouchPoint::new(9, 400.0, 200.0));
        let swipe = rec.on_touch(TouchPhase::Ended, TouchPoint::new(9, 250.0, 200.0));
        assert_eq!(
            swipe,
            vec![GestureEvent::SwipePage {
                direction: SwipeDirection::Left
            }]
        );

        let verts = rec.pen_stroke_to_vertices(
            &[
                PenSample::new(0.0, 0.0, 0.1, 0.0, 0.0),
                PenSample::new(10.0, 0.0, 0.9, 15.0, 0.0),
            ],
            2.0,
        );
        assert!(verts[1].radius > verts[0].radius);

        // Drive live pinch-zoom & swipe through ViewerApp::handle_touch.
        let dpi_before = app.active_tab().expect("tab").viewport.target_dpi();
        app.handle_touch(TouchPhase::Started, TouchPoint::new(10, 300.0, 300.0));
        app.handle_touch(TouchPhase::Started, TouchPoint::new(11, 400.0, 300.0));
        app.handle_touch(TouchPhase::Moved, TouchPoint::new(11, 480.0, 300.0));
        assert!(app.active_tab().expect("tab").viewport.target_dpi() > dpi_before);
        app.handle_touch(TouchPhase::Ended, TouchPoint::new(10, 300.0, 300.0));
        app.handle_touch(TouchPhase::Ended, TouchPoint::new(11, 480.0, 300.0));

        app.handle_touch(TouchPhase::Started, TouchPoint::new(12, 500.0, 300.0));
        app.handle_touch(TouchPhase::Ended, TouchPoint::new(12, 320.0, 300.0));
        assert_eq!(app.active_tab().expect("tab").viewport.current_page(), 1);
    }

    // 9. Actions, UI composition, and AccessKit tree across all 13 panels including AltText & Media.
    app.handle_action(Action::ToggleNightLight, None);
    assert!(
        app.active_tab()
            .expect("tab")
            .color
            .settings
            .night_light
            .enabled
    );
    app.handle_action(Action::ToggleMarginAutoCrop, None);
    assert!(
        app.active_tab()
            .expect("tab")
            .color
            .settings
            .margin_auto_crop
            .enabled
    );
    app.handle_action(Action::CycleCanvasTool, None);
    assert_eq!(
        app.active_tab().expect("tab").canvas_tools.active_tool,
        CanvasTool::SelectText
    );

    let mut fb = Framebuffer::new(1024, 720);
    let comp = UiCompositor::new();
    let mut a11y = AccessibilityTreeBuilder::new();
    for &panel in PanelKind::ALL {
        app.active_panel = Some(panel);
        let layout = comp.compose(&app, &mut fb);
        assert!(!layout.regions.is_empty());
        let update = a11y.build_tree(&mut app);
        assert!(update.nodes.iter().any(|(id, _)| *id == ROOT_NODE_ID));
    }
    let _ = MeasureTool::default();
}
