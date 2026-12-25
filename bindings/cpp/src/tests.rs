//! In-process unit tests exercising the `rupdf_c` C ABI directly.

use std::ffi::{CStr, CString};
use std::ptr;

use crate::*;

const SAMPLE_PDF: &[u8] = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >> endobj\n\
4 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n\
5 0 obj << /Length 44 >> stream\n\
BT /F1 18 Tf 10 60 Td (Hello RuPDF C ABI) Tj ET\n\
endstream endobj\n\
startxref\n0\n%%EOF\n";

const SAMPLE_HTML: &[u8] =
    b"<!DOCTYPE html><html><body><h1>Title</h1><p>Hello HTML world</p></body></html>";

const SAMPLE_SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"120\" height=\"60\">\
<rect width=\"120\" height=\"60\" fill=\"#224488\"/></svg>";

fn take_c_string(ptr: *mut std::ffi::c_char) -> String {
    assert!(!ptr.is_null(), "expected non-null C string");
    // SAFETY: `ptr` was allocated by a `rupdf_*` function and is freed immediately below.
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .expect("valid UTF-8")
        .to_owned();
    // SAFETY: `ptr` matches `rupdf_string_free`.
    unsafe { rupdf_string_free(ptr) };
    s
}

#[test]
fn open_render_extract_search_and_convert_pdf() {
    let ctx = rupdf_context_new();
    assert!(!ctx.is_null());

    let mut err: *mut RupdfError = ptr::null_mut();
    // SAFETY: valid byte buffer and context pointer.
    let doc = unsafe {
        rupdf_document_open_bytes(
            ctx,
            SAMPLE_PDF.as_ptr(),
            SAMPLE_PDF.len(),
            ptr::null(),
            ptr::null(),
            &mut err,
        )
    };
    assert!(!doc.is_null(), "PDF open failed");
    assert!(err.is_null());

    // SAFETY: valid document handle.
    unsafe {
        assert_eq!(rupdf_document_format(doc), RupdfFormat::Pdf);
        assert!(!rupdf_document_needs_password(doc));
        assert_eq!(rupdf_document_page_count(doc, &mut err), 1);
        assert!(err.is_null());

        let page = rupdf_document_load_page(doc, 0, &mut err);
        assert!(!page.is_null());
        let bounds = rupdf_page_bounds(page);
        assert!((bounds.x1 - 200.0).abs() < 0.5);
        assert!((bounds.y1 - 100.0).abs() < 0.5);

        let mut cfg = rupdf_render_config_default();
        cfg.dpi = 72.0;
        let pix = rupdf_page_render(page, &cfg, &mut err);
        assert!(!pix.is_null());
        assert_eq!(rupdf_pixmap_width(pix), 200);
        assert_eq!(rupdf_pixmap_height(pix), 100);
        let mut sample_len = 0_usize;
        let samples = rupdf_pixmap_samples(pix, &mut sample_len);
        assert!(!samples.is_null());
        assert!(sample_len >= 200 * 100 * 3);

        // Encode PNG bytes.
        let mut png_ptr: *mut u8 = ptr::null_mut();
        let mut png_len = 0_usize;
        assert_eq!(
            rupdf_pixmap_encode_png(pix, &mut png_ptr, &mut png_len, &mut err),
            RupdfErrorCode::Ok
        );
        assert!(png_len > 8);
        let png_slice = std::slice::from_raw_parts(png_ptr, png_len);
        assert_eq!(&png_slice[..8], b"\x89PNG\r\n\x1A\n");
        rupdf_bytes_free(png_ptr, png_len);

        // Extract text & search.
        let tp = rupdf_page_text(page, ptr::null(), &mut err);
        assert!(!tp.is_null());
        let text = take_c_string(rupdf_text_page_to_string(tp, ptr::null(), &mut err));
        assert!(text.contains("Hello"), "extracted text: {text:?}");

        let needle = CString::new("RuPDF").expect("cstr");
        let hits = rupdf_page_search(page, needle.as_ptr(), ptr::null(), &mut err);
        assert!(!hits.is_null());
        assert!(rupdf_search_hit_count(hits) >= 1);
        rupdf_search_hit_free(hits);

        // Convert to PDF bytes.
        let fmt = CString::new("pdf").expect("cstr");
        let mut out_ptr: *mut u8 = ptr::null_mut();
        let mut out_len = 0_usize;
        assert_eq!(
            rupdf_document_convert_to_bytes(
                doc,
                fmt.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                &mut out_ptr,
                &mut out_len,
                &mut err,
            ),
            RupdfErrorCode::Ok
        );
        assert!(out_len > 16);
        let pdf_out = std::slice::from_raw_parts(out_ptr, out_len);
        assert!(pdf_out.starts_with(b"%PDF-"));
        rupdf_bytes_free(out_ptr, out_len);

        rupdf_text_page_free(tp);
        rupdf_pixmap_free(pix);
        rupdf_page_free(page);
        rupdf_document_free(doc);
        rupdf_context_free(ctx);
    }
}

#[test]
fn open_html_and_svg_documents() {
    let mut err: *mut RupdfError = ptr::null_mut();
    // SAFETY: valid static buffers.
    unsafe {
        let html_doc = rupdf_document_open_bytes(
            ptr::null(),
            SAMPLE_HTML.as_ptr(),
            SAMPLE_HTML.len(),
            ptr::null(),
            ptr::null(),
            &mut err,
        );
        assert!(!html_doc.is_null());
        assert_eq!(rupdf_document_format(html_doc), RupdfFormat::Html);
        assert!(rupdf_document_is_reflowable(html_doc));
        assert!(rupdf_document_page_count(html_doc, &mut err) >= 1);
        rupdf_document_free(html_doc);

        let svg_doc = rupdf_document_open_bytes(
            ptr::null(),
            SAMPLE_SVG.as_ptr(),
            SAMPLE_SVG.len(),
            ptr::null(),
            ptr::null(),
            &mut err,
        );
        assert!(!svg_doc.is_null());
        assert_eq!(rupdf_document_format(svg_doc), RupdfFormat::Svg);
        assert_eq!(rupdf_document_page_count(svg_doc, &mut err), 1);
        rupdf_document_free(svg_doc);
    }
}

#[test]
fn pdf_annotations_forms_undo_and_save() {
    let mut err: *mut RupdfError = ptr::null_mut();
    let pdf = rupdf_pdf_new();
    assert!(!pdf.is_null());
    // SAFETY: valid handles and C strings.
    unsafe {
        assert_eq!(
            rupdf_pdf_insert_blank_page(pdf, 0, 595.0, 842.0, &mut err),
            RupdfErrorCode::Ok
        );
        assert_eq!(rupdf_pdf_page_count(pdf), 1);

        let kind = CString::new("Text").expect("cstr");
        let contents = CString::new("Initial note").expect("cstr");
        let author = CString::new("Alice").expect("cstr");
        let rect = RupdfRect {
            x0: 20.0,
            y0: 20.0,
            x1: 50.0,
            y1: 50.0,
        };
        let annot = rupdf_pdf_annot_create(
            pdf,
            0,
            kind.as_ptr(),
            rect,
            contents.as_ptr(),
            author.as_ptr(),
            &mut err,
        );
        assert!(!annot.is_null());
        assert_eq!(rupdf_pdf_annot_count(pdf, 0, &mut err), 1);
        assert_eq!(
            take_c_string(rupdf_annot_contents(annot, &mut err)),
            "Initial note"
        );

        let field_name = CString::new("customer.name").expect("cstr");
        let field_kind = CString::new("text").expect("cstr");
        let widget = rupdf_pdf_widget_create(
            pdf,
            0,
            field_name.as_ptr(),
            field_kind.as_ptr(),
            RupdfRect {
                x0: 20.0,
                y0: 100.0,
                x1: 200.0,
                y1: 124.0,
            },
            &mut err,
        );
        assert!(!widget.is_null());
        let val = CString::new("Ada Lovelace").expect("cstr");
        assert_eq!(
            rupdf_pdf_widget_set_value(pdf, widget, val.as_ptr(), &mut err),
            RupdfErrorCode::Ok
        );
        assert_eq!(
            take_c_string(rupdf_widget_value(widget, &mut err)),
            "Ada Lovelace"
        );
        assert!(rupdf_pdf_can_undo(pdf));
        assert!(rupdf_pdf_undo(pdf));
        assert!(rupdf_pdf_can_redo(pdf));
        assert!(rupdf_pdf_redo(pdf));

        let mut bytes_ptr: *mut u8 = ptr::null_mut();
        let mut bytes_len = 0_usize;
        assert_eq!(
            rupdf_pdf_save_to_bytes(
                pdf,
                false,
                1,
                true,
                &mut bytes_ptr,
                &mut bytes_len,
                &mut err
            ),
            RupdfErrorCode::Ok
        );
        assert!(bytes_len > 32);
        rupdf_bytes_free(bytes_ptr, bytes_len);

        rupdf_widget_free(widget);
        rupdf_annot_free(annot);
        rupdf_pdf_free(pdf);
    }
}

#[test]
fn story_barcode_ocr_and_cancel_token() {
    let mut err: *mut RupdfError = ptr::null_mut();
    // SAFETY: valid handles and C strings.
    unsafe {
        // Story layout + PDF export.
        let html = CString::new("<h1>Invoice</h1><p>Line 1</p>").expect("cstr");
        let story = rupdf_story_new(html.as_ptr(), ptr::null(), 12.0, ptr::null(), &mut err);
        assert!(!story.is_null());
        let area = RupdfRect {
            x0: 36.0,
            y0: 36.0,
            x1: 559.0,
            y1: 756.0,
        };
        let mut placement = RupdfPlacement::default();
        assert_eq!(
            rupdf_story_place(story, area, &mut placement, &mut err),
            RupdfErrorCode::Ok
        );
        assert!(!placement.more);
        rupdf_story_restart(story);
        let mut pdf_ptr: *mut u8 = ptr::null_mut();
        let mut pdf_len = 0_usize;
        assert_eq!(
            rupdf_story_write_pdf_bytes(
                story,
                RupdfRect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 595.0,
                    y1: 842.0
                },
                area,
                &mut pdf_ptr,
                &mut pdf_len,
                &mut err,
            ),
            RupdfErrorCode::Ok
        );
        assert!(pdf_len > 32);
        rupdf_bytes_free(pdf_ptr, pdf_len);
        rupdf_story_free(story);

        // Barcode encode + decode round-trip.
        let fmt = CString::new("qrcode").expect("cstr");
        let payload = CString::new("RUPDF-C-ABI-QR").expect("cstr");
        let bc = rupdf_barcode_encode(fmt.as_ptr(), payload.as_ptr(), &mut err);
        assert!(!bc.is_null());
        let bc_pix = rupdf_barcode_to_pixmap(bc, 4, &mut err);
        assert!(!bc_pix.is_null());
        let decoded = rupdf_barcode_decode_pixmap(bc_pix, &mut err);
        assert!(!decoded.is_null());
        assert!(rupdf_barcode_result_count(decoded) >= 1);
        assert_eq!(
            take_c_string(rupdf_barcode_result_text(decoded, 0, &mut err)),
            "RUPDF-C-ABI-QR"
        );
        rupdf_barcode_result_free(decoded);
        rupdf_pixmap_free(bc_pix);
        rupdf_barcode_free(bc);

        // Builtin OCR engine creation & invocation.
        let ocr = rupdf_ocr_engine_new_builtin();
        assert!(!ocr.is_null());
        let name = take_c_string(rupdf_ocr_engine_name(ocr, &mut err));
        assert!(name.contains("rupdf"));
        rupdf_ocr_engine_free(ocr);

        // CancelToken stops document open cleanly.
        let tok = rupdf_cancel_token_new();
        assert!(!rupdf_cancel_token_is_cancelled(tok));
        rupdf_cancel_token_cancel(tok);
        assert!(rupdf_cancel_token_is_cancelled(tok));
        let mut opts = rupdf_open_options_default();
        opts.cancel = tok;
        let cancelled = rupdf_document_open_bytes(
            ptr::null(),
            SAMPLE_PDF.as_ptr(),
            SAMPLE_PDF.len(),
            ptr::null(),
            &opts,
            &mut err,
        );
        assert!(cancelled.is_null());
        assert_eq!(rupdf_error_get_code(err), RupdfErrorCode::Cancelled);
        rupdf_error_free(err);
        rupdf_cancel_token_free(tok);
    }
}

#[test]
fn null_pointers_report_clean_errors_without_panicking() {
    let mut err: *mut RupdfError = ptr::null_mut();
    // SAFETY: intentionally passing NULL to verify FFI null-safety contracts.
    unsafe {
        let doc = rupdf_document_open(ptr::null(), ptr::null(), ptr::null(), &mut err);
        assert!(doc.is_null());
        assert_eq!(rupdf_error_get_code(err), RupdfErrorCode::NullPointer);
        assert_eq!(rupdf_last_error_code(), RupdfErrorCode::NullPointer);
        rupdf_error_free(err);

        let page = rupdf_document_load_page(ptr::null(), 0, &mut err);
        assert!(page.is_null());
        assert_eq!(rupdf_error_get_code(err), RupdfErrorCode::NullPointer);
        rupdf_error_free(err);

        // Freeing NULL pointers is always a safe no-op.
        rupdf_document_free(ptr::null_mut());
        rupdf_page_free(ptr::null_mut());
        rupdf_pixmap_free(ptr::null_mut());
        rupdf_text_page_free(ptr::null_mut());
        rupdf_story_free(ptr::null_mut());
        rupdf_writer_free(ptr::null_mut());
        rupdf_pdf_free(ptr::null_mut());
        rupdf_string_free(ptr::null_mut());
        rupdf_bytes_free(ptr::null_mut(), 0);
    }
}

#[test]
fn standard14_helvetica_renders_visible_glyphs_and_layout() {
    let ctx = rupdf_context_new();
    assert!(!ctx.is_null());

    let mut err: *mut RupdfError = ptr::null_mut();
    // SAFETY: valid byte slice, context, and handles throughout this test.
    unsafe {
        let doc = rupdf_document_open_bytes(
            ctx,
            SAMPLE_PDF.as_ptr(),
            SAMPLE_PDF.len(),
            ptr::null(),
            ptr::null(),
            &mut err,
        );
        assert!(!doc.is_null(), "failed to open Helvetica sample PDF");
        assert!(err.is_null());

        let page = rupdf_document_load_page(doc, 0, &mut err);
        assert!(!page.is_null());

        let mut cfg = rupdf_render_config_default();
        cfg.dpi = 72.0;
        let pix = rupdf_page_render(page, &cfg, &mut err);
        assert!(!pix.is_null());

        let mut sample_len = 0_usize;
        let samples_ptr = rupdf_pixmap_samples(pix, &mut sample_len);
        assert!(!samples_ptr.is_null());
        let samples = std::slice::from_raw_parts(samples_ptr, sample_len);
        let non_white = samples.iter().filter(|&&b| b < 250).count();
        assert!(
            non_white > 0,
            "expected Standard 14 Helvetica glyphs to paint non-white pixels, got 0 across {sample_len} bytes"
        );

        let tp = rupdf_page_text(page, ptr::null(), &mut err);
        assert!(!tp.is_null());
        assert_eq!(rupdf_text_page_line_count(tp), 1);
        let font_size = rupdf_text_page_line_font_size(tp, 0);
        assert!(
            (font_size - 18.0).abs() < 0.5,
            "expected 18pt line font size, got {font_size}"
        );
        let line_bounds = rupdf_text_page_line_bounds(tp, 0);
        assert!(
            (line_bounds.x1 - line_bounds.x0) > 40.0 && (line_bounds.y1 - line_bounds.y0) > 8.0,
            "expected non-degenerate Helvetica line bounds, got {line_bounds:?}"
        );

        rupdf_text_page_free(tp);
        rupdf_pixmap_free(pix);
        rupdf_page_free(page);
        rupdf_document_free(doc);

        // Also verify widget appearance generation resolves Helvetica and draws ink.
        let pdf = rupdf_pdf_new();
        assert!(!pdf.is_null());
        assert_eq!(
            rupdf_pdf_insert_blank_page(pdf, 0, 200.0, 100.0, &mut err),
            RupdfErrorCode::Ok
        );
        let field_name = CString::new("invoice.total").expect("cstr");
        let field_kind = CString::new("text").expect("cstr");
        let widget = rupdf_pdf_widget_create(
            pdf,
            0,
            field_name.as_ptr(),
            field_kind.as_ptr(),
            RupdfRect {
                x0: 10.0,
                y0: 20.0,
                x1: 180.0,
                y1: 56.0,
            },
            &mut err,
        );
        assert!(!widget.is_null());
        let val = CString::new("420.00").expect("cstr");
        assert_eq!(
            rupdf_pdf_widget_set_value(pdf, widget, val.as_ptr(), &mut err),
            RupdfErrorCode::Ok
        );

        let form_doc = rupdf_pdf_to_document(pdf, &mut err);
        assert!(!form_doc.is_null());
        let form_page = rupdf_document_load_page(form_doc, 0, &mut err);
        assert!(!form_page.is_null());
        let form_pix = rupdf_page_render(form_page, &cfg, &mut err);
        assert!(!form_pix.is_null());
        let mut form_sample_len = 0_usize;
        let form_samples_ptr = rupdf_pixmap_samples(form_pix, &mut form_sample_len);
        let form_samples = std::slice::from_raw_parts(form_samples_ptr, form_sample_len);
        assert!(
            form_samples.iter().any(|&b| b < 250),
            "expected form widget appearance stream to paint non-white pixels"
        );

        rupdf_pixmap_free(form_pix);
        rupdf_page_free(form_page);
        rupdf_document_free(form_doc);
        rupdf_widget_free(widget);
        rupdf_pdf_free(pdf);
        rupdf_context_free(ctx);
    }
}
