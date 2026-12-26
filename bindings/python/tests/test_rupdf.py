"""Comprehensive pytest suite for the RuPDF Python bindings (all 34 ledger classes)."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path as FsPath
import pytest

import rupdf


SVG_SAMPLE = b"""<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100">
  <rect x="0" y="0" width="200" height="100" fill="#ffffff"/>
  <rect x="20" y="20" width="160" height="60" fill="#2563eb"/>
</svg>"""

HTML_SAMPLE = (
    "<html><body><h1>RuPDF Python</h1>"
    "<p>Pure Rust document processing with GIL release.</p>"
    "<table><tr><th>Item</th><th>Value</th></tr>"
    "<tr><td>Alpha</td><td>42</td></tr></table>"
    "</body></html>"
)


def test_geometry_types_and_operators() -> None:
    p = rupdf.Point(3.0, 4.0)
    assert len(p) == 2
    assert p[0] == pytest.approx(3.0)
    assert p.distance_to(rupdf.Point(0.0, 0.0)) == pytest.approx(5.0)

    m = rupdf.Matrix.scale(2.0, 3.0) * rupdf.Matrix.translate(10.0, 20.0)
    assert m.is_rectilinear
    p2 = p * m
    assert p2.x == pytest.approx(16.0)
    assert p2.y == pytest.approx(32.0)
    inv = ~m
    p_back = p2 * inv
    assert p_back.x == pytest.approx(3.0, abs=1e-4)
    assert p_back.y == pytest.approx(4.0, abs=1e-4)

    r1 = rupdf.Rect(0.0, 0.0, 100.0, 50.0)
    r2 = rupdf.Rect(50.0, 25.0, 150.0, 75.0)
    assert rupdf.Point(25.0, 25.0) in r1
    assert (r1 | r2).width == pytest.approx(150.0)
    assert (r1 & r2).width == pytest.approx(50.0)
    ir = r1.round_out()
    assert isinstance(ir, rupdf.IRect)
    assert ir.width == 100 and ir.height == 50
    q = r1.quad
    assert isinstance(q, rupdf.Quad)
    assert q.contains(rupdf.Point(50.0, 25.0))


def test_context_manager_slicing_and_pathlike(tmp_path: FsPath) -> None:
    html_file = tmp_path / "sample.html"
    html_file.write_text(HTML_SAMPLE, encoding="utf-8")

    with rupdf.open(html_file) as doc:
        assert not doc.is_closed
        assert doc.format == "html"
        assert len(doc) >= 1
        pages = [page for page in doc]
        assert len(pages) == len(doc)
        sliced = doc[0:1]
        assert len(sliced) == 1
        assert doc[-1].index == len(doc) - 1

        text = doc[0].get_text("text")
        assert "RuPDF Python" in text

        tp = doc[0].get_textpage()
        assert "RuPDF Python" in tp.extract_markdown()
        hits = doc.search_all("GIL release")
        assert len(hits) >= 1
        assert len(hits[0].quads) >= 1
        tables = tp.tables()
        if tables:
            assert isinstance(tables[0], rupdf.Table)
            assert tables[0].rows >= 1
            assert "Alpha" in tables[0].to_csv()

    assert doc.is_closed
    with pytest.raises(ValueError):
        _ = doc.page_count


def test_pixmap_bytes_memoryview_and_encoding(tmp_path: FsPath) -> None:
    with rupdf.open_bytes(SVG_SAMPLE, hint="sample.svg") as doc:
        pm_72 = doc[0].render(dpi=72.0)
        assert pm_72.width == 150
        assert pm_72.height == 75

        pm = doc[0].render(dpi=96.0)
        assert pm.width == 200
        assert pm.height == 100
        assert pm.n == 3
        raw = bytes(pm)
        mv = pm.samples_mv
        assert isinstance(mv, memoryview)
        assert len(mv) == len(raw) == pm.stride * pm.height

        png = pm.to_png()
        assert png[:8] == b"\x89PNG\r\n\x1a\n"
        jpg = pm.to_jpeg(quality=85)
        assert jpg[:3] == b"\xff\xd8\xff"

        out_png = tmp_path / "render.png"
        pm.save(out_png)
        assert out_png.read_bytes()[:8] == b"\x89PNG\r\n\x1a\n"

        # Round-trip Image decoding from PNG bytes
        img = rupdf.Image.from_bytes(png)
        assert img.width == 200
        assert img.height == 100
        pm2 = img.to_pixmap()
        assert pm2.width == 200


def test_device_draw_device_path_stroke_and_shade() -> None:
    bounds = rupdf.Rect(0.0, 0.0, 120.0, 80.0)
    dev = rupdf.Device.recorder(bounds)

    path = rupdf.Path()
    path.rect(rupdf.Rect(10.0, 10.0, 110.0, 70.0))
    stroke = rupdf.StrokeState(width=2.0, join="round", start_cap="round")
    shade = rupdf.Shade.axial(
        rupdf.Point(0.0, 0.0),
        rupdf.Point(120.0, 0.0),
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
    )

    dev.fill_shading(shade)
    dev.fill_path(path, [0.1, 0.5, 0.9], alpha=0.8)
    dev.stroke_path(path, stroke, [0.0, 0.0, 0.0])
    dl = dev.finish()
    assert isinstance(dl, rupdf.DisplayList)
    assert len(dl) >= 3
    assert "<fill_path" in dl.trace()
    assert not dl.painted_bounds().is_empty

    canvas = rupdf.Pixmap(rupdf.ColorSpace.rgb(), rupdf.IRect(0, 0, 120, 80))
    draw = rupdf.DrawDevice(canvas)
    draw.run(dl)
    finished = draw.finish()
    assert finished.width == 120 and finished.height == 80


def test_pdf_editing_graft_annotations_widgets_undo_redo_and_validation() -> None:
    pdf = rupdf.PdfDocument()
    pdf.insert_blank_page(0, 595.0, 842.0)
    assert pdf.page_count == 1
    assert pdf.can_undo

    annot = pdf.create_annotation(
        0,
        "Text",
        rupdf.Rect(50.0, 700.0, 90.0, 740.0),
        contents="Initial comment",
        author="QA",
    )
    assert annot.subtype == "Text"
    assert annot.contents == "Initial comment"
    pdf.set_annotation_contents(annot, "Updated comment")
    assert annot.contents == "Updated comment"

    widget = pdf.create_widget(0, "customer.email", "text", rupdf.Rect(50.0, 620.0, 250.0, 650.0))
    pdf.set_widget_value(widget, "user@example.com")
    assert widget.value == "user@example.com"
    assert pdf.find_widget("customer.email") is not None
    xfdf = pdf.export_xfdf()
    assert "<xfdf" in xfdf.lower()
    assert '<field name="customer">' in xfdf
    assert '<field name="email">' in xfdf
    assert "user@example.com" in xfdf

    # Low-level PdfObject & PdfGraftMap
    catalog = pdf.catalog
    assert catalog.kind == "dict"
    assert "Pages" in catalog.keys()
    obj_ids = pdf.object_ids()
    assert len(obj_ids) >= 2

    dst = rupdf.PdfDocument()
    gmap = rupdf.PdfGraftMap(pdf)
    grafted_ids = gmap.graft_pages(dst, [0])
    assert len(grafted_ids) == 1
    assert dst.page_count == 1

    # Undo/Redo
    assert pdf.undo()
    assert pdf.redo()

    # Serialize, reopen, validate, compare, verify signatures
    raw_pdf = pdf.tobytes(compress=True)
    assert raw_pdf.startswith(b"%PDF-")
    with rupdf.open_bytes(raw_pdf, hint="edited.pdf") as doc:
        report = rupdf.validate_pdf(doc)
        assert isinstance(report, rupdf.ValidationReport)
        assert report.is_valid, report.violations
        cmp = rupdf.compare_documents(doc, doc, mode="text")
        assert isinstance(cmp, rupdf.ComparisonReport)
        assert cmp.is_equal
        sigs = doc.as_pdf().verify_signatures()
        assert sigs == []


def test_story_writer_barcode_ocr_and_parallel_gil_release(tmp_path: FsPath) -> None:
    story = rupdf.Story("<h1>Report</h1><p>Paginated via RuPDF Story.</p>")
    story.append_element("p", "Appended paragraph.", "color", "#111111")
    pdf_bytes = story.write_pdf_bytes()
    assert pdf_bytes.startswith(b"%PDF-")

    # DocumentWriter context manager
    out_pdf = tmp_path / "writer.pdf"
    with rupdf.open_bytes(pdf_bytes, hint="story.pdf") as src:
        with rupdf.DocumentWriter(out_pdf) as writer:
            writer.set_info(title="Writer Test", author="RuPDF")
            for page in src:
                writer.add_page(page.display_list())
    assert out_pdf.exists() and out_pdf.stat().st_size > 0

    # Multi-threaded rendering verifies GIL release & thread safety
    with rupdf.open_bytes(pdf_bytes, hint="story.pdf") as src:
        def render_once(_: int) -> int:
            return len(src[0].render(dpi=72.0).to_png())

        with ThreadPoolExecutor(max_workers=4) as pool:
            sizes = list(pool.map(render_once, range(8)))
        assert all(sz > 0 for sz in sizes)

    # Barcode encode -> pixmap -> decode round-trip
    bc = rupdf.Barcode.encode("qrcode", "https://rupdf.dev")
    assert bc.width > 0 and bc.height > 0
    assert "<svg" in bc.to_svg()
    bc_pm = bc.to_pixmap(scale=4)
    decoded = rupdf.Barcode.decode_pixmap(bc_pm)
    assert any(item.text == "https://rupdf.dev" for item in decoded)

    # Built-in OCR engine
    ocr = rupdf.OcrEngine.builtin()
    assert len(ocr.name) > 0
    ocr_res = ocr.recognize(bc_pm)
    assert isinstance(ocr_res, rupdf.OcrResult)


def test_cancel_token_and_archive(tmp_path: FsPath) -> None:
    tok = rupdf.CancelToken()
    assert not tok.is_cancelled
    tok.cancel()
    assert tok.is_cancelled

    with rupdf.open_bytes(SVG_SAMPLE, hint="a.svg") as doc:
        with pytest.raises(rupdf.CancelledError):
            _ = doc[0].render(cancel=tok)

    (tmp_path / "note.txt").write_text("hello archive", encoding="utf-8")
    arch = rupdf.Archive.from_directory(tmp_path)
    assert "note.txt" in arch
    assert arch.read("note.txt") == b"hello archive"


LAYER_AND_TEXT_PDF = (
    b"%PDF-1.7\n"
    b"1 0 obj << /Type /Catalog /Pages 2 0 R "
    b"/OCProperties << /OCGs [6 0 R 7 0 R] /D << /BaseState /ON /ON [6 0 R] /OFF [7 0 R] >> >> >> endobj\n"
    b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 240 120] >> endobj\n"
    b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >> endobj\n"
    b"4 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n"
    b"5 0 obj << /Length 44 >> stream\n"
    b"BT /F1 16 Tf 12 60 Td (CONFIDENTIAL DATA) Tj ET\n"
    b"endstream endobj\n"
    b"6 0 obj << /Type /OCG /Name (LayerVisible) >> endobj\n"
    b"7 0 obj << /Type /OCG /Name (LayerHidden) >> endobj\n"
    b"startxref\n0\n%%EOF\n"
)

PHOTO_PAGE_SVG = b"""<svg xmlns="http://www.w3.org/2000/svg" width="240" height="160">
  <rect width="240" height="160" fill="#101010"/>
  <rect x="30" y="20" width="180" height="120" fill="#ffffff"/>
  <rect x="55" y="55" width="110" height="10" fill="#111111"/>
</svg>"""

INVOICE_CII_XML = (
    b'<?xml version="1.0" encoding="UTF-8"?>'
    b'<rsm:CrossIndustryInvoice xmlns:rsm="urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100" '
    b'xmlns:ram="urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100">'
    b"<rsm:ExchangedDocument><ram:ID>PY-INV-2026</ram:ID></rsm:ExchangedDocument>"
    b"</rsm:CrossIndustryInvoice>"
)


def test_read_write_annotations_and_pdf_page() -> None:
    pdf = rupdf.PdfDocument()
    pdf.insert_blank_page(0, 400.0, 300.0)
    page = pdf[0]
    assert isinstance(page, rupdf.PdfPage)
    assert page.index == 0
    assert page.rect.width == pytest.approx(400.0)

    # Create and mutate Square annotation directly
    sq = page.add_annot("Square", rupdf.Rect(20.0, 20.0, 120.0, 80.0), contents="Box", author="A")
    sq.set_rect(rupdf.Rect(25.0, 25.0, 140.0, 95.0))
    assert sq.rect.x0 == pytest.approx(25.0)
    sq.set_contents("Updated box")
    assert sq.contents == "Updated box"
    sq.set_title("Reviewer 1")
    assert sq.title == "Reviewer 1"
    sq.set_author("Reviewer 2")
    assert sq.author == "Reviewer 2"
    sq.set_colors(stroke=[1.0, 0.25, 0.0], fill=[0.9, 0.95, 1.0])
    assert sq.colors["stroke"] == pytest.approx([1.0, 0.25, 0.0])
    assert sq.colors["fill"] == pytest.approx([0.9, 0.95, 1.0])
    sq.set_opacity(0.65)
    assert sq.opacity == pytest.approx(0.65, abs=1e-3)
    sq.set_border(width=2.5, style="D", dashes=[4.0, 2.0], clouds=1.0)
    assert sq.border["width"] == pytest.approx(2.5)
    assert sq.border["style"] == "D"
    sq.set_flags(4)
    assert sq.flags == 4
    sq.update()

    # Line, Polygon vertices, Highlight quad_points, and Text sticky-note set_open
    line_annot = page.add_annot("Line", rupdf.Rect(10.0, 100.0, 150.0, 150.0))
    line_annot.set_line(rupdf.Point(15.0, 105.0), rupdf.Point(145.0, 145.0))
    assert line_annot.line is not None
    assert line_annot.line[0].x == pytest.approx(15.0)

    poly = pdf.add_annot(0, "Polygon", rupdf.Rect(10.0, 160.0, 90.0, 230.0))
    poly.set_vertices([rupdf.Point(10.0, 160.0), rupdf.Point(90.0, 160.0), rupdf.Point(50.0, 230.0)])
    assert len(poly.vertices) == 3

    hl = page.add_annot("Highlight", rupdf.Rect(100.0, 180.0, 220.0, 200.0))
    q = rupdf.Rect(100.0, 180.0, 220.0, 200.0).quad
    hl.set_quad_points([q])
    assert len(hl.quad_points) == 1

    sticky = page.add_annot("Text", rupdf.Rect(250.0, 40.0, 280.0, 70.0), contents="Open me")
    sticky.set_open(True)
    assert sticky.is_open

    assert len(page.annots()) == 5
    page.delete_annot(sticky)
    assert len(page.annots()) == 4
    pdf.delete_annot(poly)
    assert len(pdf.annotations(0)) == 3


def test_fdf_xfdf_round_trip_bake_attachments_invoice_outline_ocr_move_and_merge() -> None:
    pdf = rupdf.PdfDocument()
    pdf.insert_blank_page(0, 300.0, 200.0)
    field = pdf.create_widget(0, "account.id", "text", rupdf.Rect(20.0, 120.0, 200.0, 146.0))
    pdf.set_widget_value(field, "ACC-500")
    _ = pdf.add_annot(0, "Square", rupdf.Rect(20.0, 20.0, 100.0, 60.0), contents="Stamp box")

    # XFDF round-trip
    xfdf = pdf.export_xfdf()
    pdf.set_widget_value(field, "MUTATED")
    pdf.import_xfdf(xfdf)
    restored = pdf.find_widget("account.id")
    assert restored is not None and restored.value == "ACC-500"

    # FDF round-trip
    fdf = pdf.export_fdf()
    assert len(fdf) > 16
    pdf.set_widget_value(field, "MUTATED-2")
    pdf.import_fdf(fdf)
    restored2 = pdf.find_widget("account.id")
    assert restored2 is not None and restored2.value == "ACC-500"

    # Bake annotations and form fields with InteractiveAppearances
    pdf.bake(annotations=True, forms=True)
    assert pdf.annotations(0) == []
    assert pdf.widgets() == []

    # Embedded files & portfolio collection
    pdf.add_embedded_file("spec.json", b'{"v":1}', mime_type="application/json", description="Spec")
    assert "spec.json" in pdf.embedded_files()
    assert pdf.extract_embedded_file("spec.json") == b'{"v":1}'
    pdf.set_collection("tile", initial_document="spec.json")
    assert pdf.delete_embedded_file("spec.json")
    assert "spec.json" not in pdf.embedded_files()

    # Factur-X / ZUGFeRD invoice embed & extract
    assert pdf.extract_invoice() is None
    pdf.embed_invoice(INVOICE_CII_XML, standard="factur-x", profile="EN 16931")
    inv = pdf.extract_invoice()
    assert inv is not None
    assert inv["invoice_number"] == "PY-INV-2026"
    assert inv["standard"] == "factur-x"

    # Outline & invisible OCR layer
    pdf.set_outline([{"title": "Overview", "page": 0, "open": True}])
    pdf.add_ocr_layer(
        0,
        [{"text": "PYTHONOCRWORD", "rect": rupdf.Rect(15.0, 30.0, 160.0, 50.0), "confidence": 0.99}],
        language="en",
    )
    snap = pdf.to_document()
    assert len(snap.outline()) == 1
    assert snap.outline()[0].title == "Overview"
    assert len(snap.search_all("PYTHONOCRWORD")) >= 1

    # Page move, merge, transforms & audit
    other = rupdf.PdfDocument()
    other.insert_blank_page(0, 150.0, 150.0)
    pdf.merge_pdf(other)
    assert pdf.page_count == 2
    pdf.move_page(0, 1)
    assert pdf[0].rect.width == pytest.approx(150.0)
    assert pdf[1].rect.width == pytest.approx(300.0)

    pdf.deduplicate()
    pdf.subset_fonts()
    pdf.rewrite_images(target_dpi=150.0, jpeg_quality=80)
    pdf.recolor("gray")
    pdf.trim("crop")
    pdf.poster(2, 1)
    assert pdf.page_count == 4
    report = pdf.audit(top_n=5)
    assert report["total_objects"] > 0
    assert isinstance(report["categories"], list)
    pdf.clear_signatures()


def test_layers_redaction_and_pixmap_photo_tools() -> None:
    pdf = rupdf.PdfDocument(data=LAYER_AND_TEXT_PDF)
    layers = pdf.layers()
    assert len(layers) == 2
    assert layers[0]["name"] == "LayerVisible" and layers[0]["visible"] is True
    assert layers[1]["name"] == "LayerHidden" and layers[1]["visible"] is False

    pdf.set_layer_visible("LayerVisible", False)
    pdf.set_layer_visible(1, True)
    updated_layers = pdf.layers()
    assert updated_layers[0]["visible"] is False
    assert updated_layers[1]["visible"] is True

    # Redact confidential text from page 0
    pdf.redact(0, [rupdf.Rect(0.0, 0.0, 240.0, 120.0)], overlay_text="REDACTED")
    redacted_text = pdf.to_document()[0].get_text("text")
    assert "CONFIDENTIAL" not in redacted_text

    # Pixmap.deskew & Pixmap.autowarp
    with rupdf.open_bytes(PHOTO_PAGE_SVG, hint="photo.svg") as pdoc:
        pm = pdoc[0].render(dpi=72.0)
        straight = pm.deskew()
        assert straight.width > 0 and straight.height > 0
        warped = pm.autowarp()
        assert warped is not None
        assert warped.width > 50 and warped.height > 30

    blank = rupdf.Pixmap(rupdf.ColorSpace.rgb(), rupdf.IRect(0, 0, 64, 64))
    assert blank.autowarp() is None

