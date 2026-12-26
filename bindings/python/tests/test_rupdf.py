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
