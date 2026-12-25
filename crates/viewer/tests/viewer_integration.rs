//! End-to-end headless Gate 13 integration tests covering every `rupdf-viewer` feature.

#![forbid(unsafe_code)]

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rupdf_core::{CancelToken, IntRect, Point, Rect};
use rupdf_display::LinkTarget;
use rupdf_pdf::content::{TransitionAxis, TransitionMotion, TransitionStyle};
use rupdf_pdf::interactive::{
    AnnotationKind, Appearances, FieldKind, FieldValue, Form, FormEdit, annotations,
};
use rupdf_pdf::resource::LoaderOptions;
use rupdf_pdf::syntax::write::{WriteOptions, write};
use rupdf_pdf::syntax::{Dict, Edit, File as PdfFile, Object, Stream};
use rupdf_viewer::a11y::{AccessibilityTreeBuilder, ROOT_NODE_ID};
use rupdf_viewer::actions::{Action, PanelKind, PlatformCommand, PointerButton, PointerEvent};
use rupdf_viewer::cli::{ColorFilterMode, ViewerConfig};
use rupdf_viewer::color_mode::{DisplayColorSettings, apply_photo_preserving_dark_mode};
use rupdf_viewer::http::{HttpConfig, HttpTransport, ProbeInfo, RangeResponse};
use rupdf_viewer::keymap::{KeyChord, Keymap};
use rupdf_viewer::panels::{
    AnnotationSpec, AnnotationsPanel, FormsPanel, JsConsentState, ThumbnailPanel,
};
use rupdf_viewer::tabs::{ModalDialog, ViewerApp};
use rupdf_viewer::transitions::{RgbaFrame, TransitionSpec, composite_transition};
use rupdf_viewer::ui::{Framebuffer, UiCompositor};
use rupdf_viewer::viewport::{FitMode, Rotation, ViewMode};

fn build_rich_test_pdf() -> Arc<[u8]> {
    let mut edit = Edit::new(&PdfFile::empty());

    let mut font = Dict::new();
    font.set("Type", Object::name("Font"));
    font.set("Subtype", Object::name("Type1"));
    font.set("BaseFont", Object::name("Helvetica"));
    let font_ref = edit.add(font);

    let mut fonts = Dict::new();
    fonts.set("F1", font_ref);
    let mut res = Dict::new();
    res.set("Font", fonts);

    let texts = [
        "BT /F1 16 Tf 40 700 Td (Alpha Secret Report) Tj ET",
        "BT /F1 14 Tf 40 700 Td (Beta Chapter Two) Tj ET",
        "BT /F1 14 Tf 40 700 Td (Gamma Final Page) Tj ET",
    ];
    for (idx, content_bytes) in texts.iter().enumerate() {
        let stream = edit.add(Stream::new(Dict::new(), content_bytes.as_bytes().to_vec()));
        let mut page = Dict::new();
        page.set(
            "MediaBox",
            vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(500),
                Object::Int(800),
            ],
        );
        page.set("Resources", res.clone());
        page.set("Contents", stream);
        edit.insert_page(idx, page).expect("insert page");
    }

    let mut looks = Appearances::new(LoaderOptions::default());
    FormEdit::new(&mut edit)
        .create_field(
            0,
            "reviewer_name",
            FieldKind::Text,
            Rect::new(40.0, 520.0, 260.0, 548.0),
            &mut looks,
        )
        .expect("create text field");
    FormEdit::new(&mut edit)
        .create_field(
            0,
            "approved",
            FieldKind::CheckBox,
            Rect::new(40.0, 480.0, 60.0, 500.0),
            &mut looks,
        )
        .expect("create checkbox");
    looks.finish(&mut edit).expect("finish appearances");

    let file = edit.commit();
    let bytes = write(&file, &WriteOptions::default()).expect("write pdf");
    Arc::from(bytes)
}

#[test]
fn gate13_navigation_zoom_modes_keymap_and_multi_tab() {
    let pdf = build_rich_test_pdf();
    let mut app = ViewerApp::new(ViewerConfig::default());
    app.open_bytes("first.pdf", Arc::clone(&pdf), None)
        .expect("open tab 1");
    app.open_bytes("second.pdf", Arc::clone(&pdf), Some(2))
        .expect("open tab 2");
    assert_eq!(app.tabs().len(), 2);
    assert_eq!(app.active_tab().expect("t2").viewport.current_page(), 1);

    // Tab switching & reordering.
    app.handle_action(Action::PrevTab, None);
    assert_eq!(app.active_tab_index(), 0);
    assert!(app.reorder_tab(0, 1));
    assert_eq!(app.active_tab_index(), 1);

    // Numeric prefix <N>g, G, bookmarks <0..9>m / '0..9, history t/T.
    app.handle_key_chord(KeyChord::char('3'));
    app.handle_key_chord(KeyChord::char('g'));
    assert_eq!(app.active_tab().expect("t").viewport.current_page(), 2);

    app.handle_key_chord(KeyChord::char('7'));
    app.handle_key_chord(KeyChord::char('m'));
    app.handle_key_chord(KeyChord::char('g'));
    assert_eq!(app.active_tab().expect("t").viewport.current_page(), 0);
    app.handle_key_chord(KeyChord::char('\''));
    app.handle_key_chord(KeyChord::char('7'));
    assert_eq!(app.active_tab().expect("t").viewport.current_page(), 2);

    // Zoom, fit, rotation, view modes.
    app.handle_action(Action::ZoomIn, None);
    app.handle_action(Action::FitWidth, None);
    assert_eq!(
        app.active_tab().expect("t").viewport.fit_mode(),
        FitMode::FitWidth
    );
    app.handle_action(Action::RotateCw, None);
    assert_eq!(
        app.active_tab().expect("t").viewport.rotation(),
        Rotation::Deg90
    );
    app.handle_action(Action::CycleViewMode, None);
    assert_eq!(
        app.active_tab().expect("t").viewport.view_mode(),
        ViewMode::Single
    );

    // Custom JSON keymap round-trip + conflict detection.
    let json = r#"{
        "replace_defaults": false,
        "bindings": [
            { "chord": { "key": { "char": "x" } }, "action": "next_page" },
            { "chord": { "key": { "char": "x" } }, "action": "prev_page" }
        ]
    }"#;
    let (custom, conflicts) = Keymap::from_json(json).expect("parse keymap");
    assert_eq!(conflicts.len(), 1);
    assert_eq!(custom.lookup(KeyChord::char('x')), Some(Action::PrevPage));
}

#[test]
fn gate13_parallel_search_annotations_forms_redaction_and_undo() {
    let pdf = build_rich_test_pdf();
    let mut app = ViewerApp::new(ViewerConfig::default());
    app.open_bytes("work.pdf", pdf, None).expect("open");

    // 1. Parallel all-page search.
    app.active_tab_mut().expect("tab").search.query = "Chapter".to_owned();
    app.run_active_search();
    {
        let tab = app.active_tab().expect("tab");
        assert_eq!(tab.search.hits.len(), 1);
        assert_eq!(tab.search.hits[0].page, 1);
        assert_eq!(tab.viewport.current_page(), 1);
    }

    // 2. Annotation create -> edit -> undo -> redo -> delete.
    let cancel = CancelToken::new();
    {
        let tab = app.active_tab_mut().expect("tab");
        let file = tab.document.pdf_file().expect("pdf").clone();
        let (next, _) = AnnotationsPanel::create_annotation(
            &file,
            0,
            &AnnotationSpec {
                kind: AnnotationKind::Highlight,
                pdf_rect: Rect::new(40.0, 690.0, 180.0, 715.0),
                contents: "Check secret".to_owned(),
                ..AnnotationSpec::default()
            },
        )
        .expect("create highlight");
        tab.commit_pdf_snapshot("Add highlight", next, &cancel)
            .expect("commit");
        assert!(tab.is_dirty());
        assert_eq!(
            annotations(tab.document.pdf_file().expect("pdf"), 0)
                .expect("annots")
                .len(),
            3 // 2 form widgets + 1 highlight
        );
    }

    // Quit with unsaved changes must prompt instead of immediately exiting.
    let quit_cmds = app.handle_action(Action::Quit, None);
    assert!(!quit_cmds.iter().any(|c| matches!(c, PlatformCommand::Exit)));
    assert!(matches!(
        app.modal,
        Some(ModalDialog::ConfirmQuitUnsaved { .. })
    ));
    app.dismiss_modal();

    // Undo and redo highlight.
    app.handle_action(Action::Undo, None);
    assert_eq!(
        annotations(
            app.active_tab()
                .expect("t")
                .document
                .pdf_file()
                .expect("pdf"),
            0
        )
        .expect("annots")
        .len(),
        2
    );
    app.handle_action(Action::Redo, None);
    assert_eq!(
        annotations(
            app.active_tab()
                .expect("t")
                .document
                .pdf_file()
                .expect("pdf"),
            0
        )
        .expect("annots")
        .len(),
        3
    );

    // 3. Edit AcroForm text field.
    {
        let tab = app.active_tab_mut().expect("tab");
        let file = tab.document.pdf_file().expect("pdf").clone();
        let field_id = Form::new(&file)
            .find("reviewer_name")
            .and_then(|f| f.id())
            .expect("field id");
        let edited = FormsPanel::set_field_value_no_js(
            &file,
            field_id,
            &FieldValue::Text("Ada Lovelace".to_owned()),
        )
        .expect("set field");
        tab.commit_pdf_snapshot("Fill reviewer", edited, &cancel)
            .expect("commit");
        assert_eq!(
            Form::new(tab.document.pdf_file().expect("pdf"))
                .find("reviewer_name")
                .expect("field")
                .value(),
            FieldValue::Text("Ada Lovelace".to_owned())
        );
    }

    // 4. Permanent true redaction of "Alpha Secret Report" on page 0.
    {
        let tab = app.active_tab_mut().expect("tab");
        tab.redaction.overlay_label = "REDACTED".to_owned();
        // Page space y is top-down: page height 800, text at PDF y=700 -> page y ~ 80..115.
        tab.redaction
            .mark_rect(0, Rect::new(30.0, 60.0, 320.0, 125.0));
        let file = tab.document.pdf_file().expect("pdf").clone();
        let loader = tab.document.as_pdf().expect("pdf doc").loader().clone();
        let (redacted_file, report) = tab
            .redaction
            .apply_redactions(&file, &loader, &cancel)
            .expect("apply redaction");
        assert!(report.removed_glyphs > 0);
        tab.commit_pdf_snapshot("Apply redactions", redacted_file, &cancel)
            .expect("commit redaction");
    }

    // Verify redacted word "Secret" is completely absent on search.
    app.active_tab_mut().expect("tab").search.query = "Secret".to_owned();
    app.run_active_search();
    assert!(app.active_tab().expect("tab").search.hits.is_empty());

    // 5. Thumbnail page reorder & delete.
    let cur_file = app
        .active_tab()
        .expect("tab")
        .document
        .pdf_file()
        .expect("pdf")
        .clone();
    let reordered = ThumbnailPanel::reorder_pdf_page(&cur_file, 0, 2).expect("reorder");
    assert_eq!(reordered.page_count(), 3);
    let deleted = ThumbnailPanel::delete_pdf_page(&reordered, 1).expect("delete");
    assert_eq!(deleted.page_count(), 2);
}

#[test]
fn gate13_js_sandbox_consent_and_dark_mode_photo_preservation() {
    let pdf = build_rich_test_pdf();

    // With `-J`, JS must stay permanently blocked.
    let cfg = ViewerConfig {
        disable_javascript: true,
        ..ViewerConfig::default()
    };
    let mut blocked_app = ViewerApp::new(cfg);
    blocked_app
        .open_bytes("blocked.pdf", Arc::clone(&pdf), None)
        .expect("open");
    assert_eq!(
        blocked_app.active_tab().expect("t").js_console.consent,
        JsConsentState::DisabledByCli
    );
    assert!(
        blocked_app
            .active_tab_mut()
            .expect("t")
            .js_console
            .evaluate("1 + 1")
            .is_err()
    );

    // Without `-J`, JS is disabled by default until explicit user consent.
    let mut app = ViewerApp::new(ViewerConfig::default());
    app.open_bytes("js.pdf", pdf, None).expect("open");
    assert_eq!(
        app.active_tab().expect("t").js_console.consent,
        JsConsentState::DisabledDefault
    );
    app.enable_javascript_for_active_tab();
    let (res, _) = app
        .active_tab_mut()
        .expect("t")
        .js_console
        .evaluate("this.numPages * 10")
        .expect("eval");
    assert_eq!(res, "30");

    // Photo-preserving dark mode preserves colorful photographic image region while darkening white paper.
    let mut rgba = vec![255_u8; 40 * 40 * 4];
    for y in 10..30 {
        for x in 10..30 {
            let idx = (y * 40 + x) * 4;
            rgba[idx] = 220;
            rgba[idx + 1] = 40;
            rgba[idx + 2] = 50;
            rgba[idx + 3] = 255;
        }
    }
    let photo_boxes = [IntRect::new(10, 10, 30, 30)];
    apply_photo_preserving_dark_mode(&mut rgba, IntRect::new(0, 0, 40, 40), &photo_boxes);
    // Paper pixel (0, 0) inverted to dark paper (~24..31).
    assert!(rgba[0] < 40);
    // Photo interior pixel (20, 20) keeps its original vibrant red hue.
    let p = (20 * 40 + 20) * 4;
    assert!(rgba[p] > 180 && rgba[p + 1] < 60 && rgba[p + 2] < 60);

    // Toggle dark mode via Action::ToggleDarkMode.
    app.handle_action(Action::ToggleDarkMode, None);
    assert_eq!(
        app.active_tab().expect("t").color.settings.filter_mode,
        ColorFilterMode::DarkPhotoPreserving
    );
    let _ = DisplayColorSettings::default();
}

#[test]
fn gate13_all_11_transitions_and_progressive_http_and_a11y_and_ui() {
    let from = RgbaFrame::solid(32, 24, [20, 40, 200, 255]);
    let to = RgbaFrame::solid(32, 24, [220, 180, 30, 255]);
    let all_styles = [
        TransitionStyle::Split,
        TransitionStyle::Blinds,
        TransitionStyle::Box,
        TransitionStyle::Wipe,
        TransitionStyle::Dissolve,
        TransitionStyle::Glitter,
        TransitionStyle::Replace,
        TransitionStyle::Fly,
        TransitionStyle::Push,
        TransitionStyle::Cover,
        TransitionStyle::Uncover,
        TransitionStyle::Fade,
    ];
    for style in all_styles {
        let spec = TransitionSpec {
            style,
            duration: 1.0,
            axis: TransitionAxis::Horizontal,
            motion: TransitionMotion::Inward,
            direction: Some(0.0),
            scale: 0.5,
            is_opaque: false,
            strips: 4,
        };
        let mid = composite_transition(&from, &to, spec, 0.5);
        assert_eq!((mid.width, mid.height), (32, 24));
        assert_eq!(composite_transition(&from, &to, spec, 1.0), to);
    }

    // Progressive HTTP Range transport test.
    struct MockRangeServer {
        data: Arc<[u8]>,
        range_fetches: AtomicUsize,
    }
    impl HttpTransport for MockRangeServer {
        fn head(
            &self,
            _url: &str,
            _cancel: &CancelToken,
        ) -> Result<ProbeInfo, rupdf_viewer::ViewerError> {
            Ok(ProbeInfo {
                supports_ranges: true,
                content_length: Some(self.data.len()),
                content_type: Some("application/pdf".to_owned()),
            })
        }
        fn fetch_range(
            &self,
            _url: &str,
            range: Range<usize>,
            _max_bytes: usize,
            _cancel: &CancelToken,
        ) -> Result<RangeResponse, rupdf_viewer::ViewerError> {
            self.range_fetches.fetch_add(1, Ordering::Relaxed);
            let start = range.start.min(self.data.len());
            let end = range.end.min(self.data.len());
            Ok(RangeResponse {
                status: 206,
                start,
                total_len: Some(self.data.len()),
                bytes: self.data[start..end].to_vec(),
            })
        }
        fn download_stream(
            &self,
            _url: &str,
            _max_bytes: usize,
            _cancel: &CancelToken,
            _on_progress: &mut dyn FnMut(usize, Option<usize>),
        ) -> Result<Vec<u8>, rupdf_viewer::ViewerError> {
            Ok(self.data.to_vec())
        }
    }

    let pdf = build_rich_test_pdf();
    let server = Arc::new(MockRangeServer {
        data: pdf,
        range_fetches: AtomicUsize::new(0),
    });
    let mut app = ViewerApp::new(ViewerConfig::default());
    app.open_http_with_transport(
        "https://docs.example.test/manual.pdf",
        None,
        HttpConfig {
            chunk_size: 4096,
            ..HttpConfig::default()
        },
        Arc::clone(&server) as Arc<dyn HttpTransport>,
    )
    .expect("open via progressive HTTP");
    assert!(server.range_fetches.load(Ordering::Relaxed) >= 1);
    assert_eq!(app.active_tab().expect("t").viewport.page_count(), 3);

    // Sync tile render + UI framebuffer composition + AccessKit tree build + wheel zoom.
    app.resize(1024, 720);
    let rendered = app.render_visible_sync().expect("render visible tiles");
    assert!(rendered >= 1);

    app.handle_canvas_pointer(PointerEvent::Wheel {
        dx: 0.0,
        dy: 1.0,
        pos: Point::new(500.0, 360.0),
        shift: false,
        ctrl: true,
    });
    app.handle_canvas_pointer(PointerEvent::Down {
        button: PointerButton::Left,
        pos: Point::new(400.0, 300.0),
        click_count: 1,
    });
    app.handle_canvas_pointer(PointerEvent::Up {
        button: PointerButton::Left,
        pos: Point::new(400.0, 300.0),
    });
    app.active_panel = Some(PanelKind::Search);

    let mut fb = Framebuffer::new(1024, 720);
    let layout = UiCompositor::new().compose(&app, &mut fb);
    assert!(!layout.regions.is_empty());

    let mut a11y = AccessibilityTreeBuilder::new();
    let update = a11y.build_tree(&mut app);
    assert!(update.nodes.iter().any(|(id, _)| *id == ROOT_NODE_ID));

    // Link confirmation guard test.
    let _ = app.activate_link_target(&LinkTarget::Launch("calc.exe".to_owned()));
    assert!(matches!(app.modal, Some(ModalDialog::ConfirmLaunch { .. })));
}
