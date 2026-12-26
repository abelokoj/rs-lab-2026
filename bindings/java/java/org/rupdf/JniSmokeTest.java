package org.rupdf;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Standalone JNI smoke test runner executed in CI via {@code java -Djava.library.path=...}.
 *
 * <p>Exercises {@link Context}, {@link Document}, {@link PDFDocument}, {@link PDFPage},
 * {@link PDFObject}, {@link PDFAnnotation}, {@link PDFWidget}, {@link PDFProcessor},
 * {@link Pixmap}, {@link Bitmap}, {@link Story}, {@link DOM}, {@link BufferInputStream},
 * {@link BufferOutputStream}, {@link MultiArchive}, {@link LinkDestination}, {@link Cookie},
 * {@link StrokeState}, {@link DocumentWriter}, {@link StructuredText}, {@link Barcode},
 * {@link BarcodeInfo}, and {@link OcrEngine} without external test jars.
 */
public final class JniSmokeTest {
    private JniSmokeTest() {}

    private static void check(boolean condition, String message) {
        if (!condition) {
            throw new AssertionError(message);
        }
    }

    public static void main(String[] args) throws IOException {
        Context.init();
        check(Context.isInitialized(), "Context should initialize native library");
        String ver = Context.version();
        check(ver != null && !ver.isBlank(), "Context.version() should be non-empty");
        check(ColorSpace.DeviceRGB.getNumberOfComponents() == 3, "DeviceRGB must have 3 components");

        // Pure-JVM LinkDestination factories & getters
        LinkDestination xyz = LinkDestination.XYZ(0, 3, 72.0f, 700.0f, 1.5f);
        check(xyz.getType() == LinkDestination.LINK_XYZ, "XYZ type mismatch");
        check(xyz.getPage() == 3 && xyz.getChapter() == 0, "XYZ page/chapter mismatch");
        check(Math.abs(xyz.getX() - 72.0f) < 1e-4f && Math.abs(xyz.getY() - 700.0f) < 1e-4f, "XYZ coords mismatch");
        check(Math.abs(xyz.getZoom() - 1.5f) < 1e-4f, "XYZ zoom mismatch");
        LinkDestination fitR = LinkDestination.FitR(2, 10.0f, 20.0f, 110.0f, 220.0f);
        check(fitR.getType() == LinkDestination.LINK_FIT_R, "FitR type mismatch");
        check(Math.abs(fitR.getWidth() - 100.0f) < 1e-4f && Math.abs(fitR.getHeight() - 200.0f) < 1e-4f, "FitR size mismatch");
        check(LinkDestination.Fit(1).getType() == LinkDestination.LINK_FIT, "Fit type mismatch");
        check(LinkDestination.FitB(1).getType() == LinkDestination.LINK_FIT_B, "FitB type mismatch");
        check(LinkDestination.FitH(1, 50.0f).getType() == LinkDestination.LINK_FIT_H, "FitH type mismatch");
        check(LinkDestination.FitBH(1, 50.0f).getType() == LinkDestination.LINK_FIT_BH, "FitBH type mismatch");
        check(LinkDestination.FitV(1, 25.0f).getType() == LinkDestination.LINK_FIT_V, "FitV type mismatch");
        check(LinkDestination.FitBV(1, 25.0f).getType() == LinkDestination.LINK_FIT_BV, "FitBV type mismatch");

        long beforeHandles = Context.activeHandleCount();

        // Cookie & StrokeState round-trip
        try (Cookie cookie = new Cookie();
             StrokeState stroke = new StrokeState(
                     StrokeState.LINE_CAP_ROUND,
                     StrokeState.LINE_CAP_SQUARE,
                     StrokeState.LINE_CAP_TRIANGLE,
                     StrokeState.LINE_JOIN_BEVEL,
                     2.5f,
                     8.0f,
                     1.25f,
                     new float[] {4.0f, 2.0f})) {
            cookie.setProgressMax(10);
            cookie.setProgress(4);
            cookie.incrementErrorCount();
            cookie.setIncomplete(true);
            check(cookie.getProgress() == 4 && cookie.getProgressMax() == 10, "Cookie progress mismatch");
            check(cookie.getErrorCount() == 1 && cookie.incomplete(), "Cookie error/incomplete mismatch");
            check(!cookie.isAborted(), "Cookie should not start aborted");
            cookie.abort();
            check(cookie.isAborted(), "Cookie should report isAborted() after abort()");

            check(stroke.getStartCap() == StrokeState.LINE_CAP_ROUND, "StrokeState startCap mismatch");
            check(stroke.getDashCap() == StrokeState.LINE_CAP_SQUARE, "StrokeState dashCap mismatch");
            check(stroke.getEndCap() == StrokeState.LINE_CAP_TRIANGLE, "StrokeState endCap mismatch");
            check(stroke.getLineJoin() == StrokeState.LINE_JOIN_BEVEL, "StrokeState lineJoin mismatch");
            check(Math.abs(stroke.getLineWidth() - 2.5f) < 1e-4f, "StrokeState lineWidth mismatch");
            check(Math.abs(stroke.getMiterLimit() - 8.0f) < 1e-4f, "StrokeState miterLimit mismatch");
            check(Math.abs(stroke.getDashPhase() - 1.25f) < 1e-4f, "StrokeState dashPhase mismatch");
            check(stroke.getDashes().length == 2, "StrokeState dashes length mismatch");
        }

        // BufferInputStream & BufferOutputStream
        try (Buffer buf = new Buffer();
             BufferOutputStream out = new BufferOutputStream(buf)) {
            out.write('R');
            out.write("uPDF-Stream".getBytes(StandardCharsets.UTF_8));
            check(out.size() == 12, "BufferOutputStream size mismatch");
            try (BufferInputStream in = new BufferInputStream(out.getBuffer())) {
                check(in.markSupported(), "BufferInputStream must support mark");
                check(in.available() == 12, "BufferInputStream available mismatch");
                check(in.read() == 'R', "BufferInputStream first byte mismatch");
                in.mark(32);
                byte[] chunk = new byte[4];
                check(in.read(chunk, 0, 4) == 4, "BufferInputStream slice read mismatch");
                check("uPDF".equals(new String(chunk, StandardCharsets.UTF_8)), "BufferInputStream slice mismatch");
                in.reset();
                check(in.skip(5) == 5, "BufferInputStream skip mismatch");
                byte[] rest = in.readAllBytes();
                check("Stream".equals(new String(rest, StandardCharsets.UTF_8)), "BufferInputStream tail mismatch");
            }
        }

        // DOM XML & HTML parsing, traversal, mutation, and serialization
        try (DOM dom = DOM.parseXML("<Doc version=\"1\"><Item id=\"a\">Alpha</Item></Doc>")) {
            DOM root = dom.root();
            check("Doc".equals(root.getTag()), "DOM root tag mismatch: " + root.getTag());
            check("1".equals(root.getAttribute("version")), "DOM root attribute mismatch");
            DOM item = root.find("Item", "id", "a");
            check(item != null && "Alpha".equals(item.getText()), "DOM find/getText mismatch");
            DOM sibling = root.addChild("Item");
            sibling.setAttribute("id", "b").setText("Beta");
            DOM cloned = sibling.cloneNode();
            cloned.setAttribute("id", "c").setText("Gamma");
            sibling.insertAfter(cloned);
            check(item.nextSibling() != null, "DOM nextSibling mismatch");
            check("Doc".equals(item.parent().getTag()), "DOM parent mismatch");
            String removed = root.removeAttribute("version");
            check("1".equals(removed) && root.getAttribute("version") == null, "DOM removeAttribute mismatch");
            try (Buffer xmlBuf = root.saveToBuffer()) {
                String xml = xmlBuf.asString();
                check(xml.contains("<Item id=\"b\">Beta</Item>") && xml.contains("Gamma"), "DOM serialized XML mismatch");
            }
            cloned.remove();
            check(!root.toString().contains("Gamma"), "DOM remove() should detach node");
        }

        // MultiArchive mounting
        try (TreeArchive a1 = new TreeArchive();
             TreeArchive a2 = new TreeArchive();
             MultiArchive multi = new MultiArchive()) {
            a1.add("hello.txt", "hello".getBytes(StandardCharsets.UTF_8));
            a2.add("font.css", "body {}".getBytes(StandardCharsets.UTF_8));
            multi.mount(a1, "");
            multi.mount(a2, "assets/");
            check(multi.countEntries() == 2, "MultiArchive countEntries mismatch");
            check(multi.hasEntry("hello.txt") && multi.hasEntry("assets/font.css"), "MultiArchive hasEntry mismatch");
            check(multi.listEntries().size() == 2, "MultiArchive listEntries mismatch");
            try (Buffer entryBuf = multi.readEntry("assets/font.css")) {
                check("body {}".equals(entryBuf.asString()), "MultiArchive readEntry mismatch");
            }
        }

        // PDFDocument, PDFPage, PDFObject, PDFAnnotation, PDFWidget, PDFProcessor, bake (PRO-08)
        byte[] savedPdf;
        try (PDFDocument pdf = new PDFDocument()) {
            check(pdf.isPDF(), "new PDFDocument must report isPDF()");
            check(pdf.countPages() == 0, "empty PDFDocument should have 0 pages");

            try (PDFObject pageObj = pdf.insertPage(0, 612.0f, 792.0f, 0)) {
                check(pageObj.isDictionary(), "inserted page object must be a dictionary");
                check(pageObj.isIndirect() && pageObj.asIndirect() > 0, "inserted page must be indirect");
            }
            check(pdf.countPages() == 1, "PDFDocument should have 1 page after insertPage");
            check(pdf.canUndo(), "PDFDocument should support undo after insertPage");

            try (PDFPage page = pdf.loadPage(0)) {
                check(Math.abs(page.getBounds().width() - 612.0f) < 0.5f, "page width mismatch");
                check(Math.abs(page.getBounds().height() - 792.0f) < 0.5f, "page height mismatch");
                check(page.getRotation() == 0, "initial page rotation should be 0");

                try (PDFAnnotation note = page.createAnnotation(
                        PDFAnnotation.TYPE_SQUARE, new Rect(72.0f, 72.0f, 160.0f, 140.0f))) {
                    note.setContents("JNI smoke annotation");
                    note.setAuthor("Tester");
                    note.setColor(new float[] {0.9f, 0.2f, 0.1f});
                    note.setInteriorColor(new float[] {1.0f, 1.0f, 0.8f});
                    note.setBorderWidth(2.0f);
                    note.setPopup(new Rect(170.0f, 72.0f, 300.0f, 160.0f));
                    check("JNI smoke annotation".equals(note.getContents()), "annotation contents mismatch");
                    check("Tester".equals(note.getAuthor()), "annotation author mismatch");
                    check(note.hasColor() && note.hasInteriorColor(), "annotation color flags mismatch");
                    check(note.hasPopup(), "annotation popup flag mismatch");
                    note.clearInteriorColor();
                    check(!note.hasInteriorColor(), "clearInteriorColor failed");
                    try (DisplayList annotDl = note.toDisplayList()) {
                        check(annotDl.getBounds().width() > 0.0f, "annotation DisplayList bounds empty");
                    }
                }

                try (PDFWidget textWidget = page.createWidget(
                        PDFWidget.TYPE_TEXT, "customer.name", new Rect(72.0f, 200.0f, 260.0f, 228.0f))) {
                    check(textWidget.getFieldType() == PDFWidget.TYPE_TEXT, "widget fieldType mismatch");
                    check("customer.name".equals(textWidget.getName()), "widget name mismatch");
                    check(textWidget.setTextValue("Ada Lovelace"), "widget setTextValue rejected");
                    check("Ada Lovelace".equals(textWidget.getValue()), "widget getValue mismatch");
                    PDFWidget.TextWidgetLayout layout = textWidget.layoutTextWidget();
                    check(layout.lines.length >= 1 && "Ada Lovelace".equals(layout.lines[0].text),
                            "widget layoutTextWidget mismatch");
                    textWidget.setEditingState(true);
                    check(textWidget.editingState(), "widget editingState mismatch");
                }

                try (Pixmap pix = page.toPixmap(Matrix.Scale(1.0f), ColorSpace.DeviceRGB, true);
                     Bitmap bmp = pix.toBitmap()) {
                    check(pix.getWidth() == 612 && pix.getHeight() == 792, "pixmap dimensions mismatch");
                    pix.setSample(5, 5, 0, 123);
                    check(pix.getSample(5, 5, 0) == 123, "pixmap getSample/setSample mismatch");
                    check(pix.asPNG().length > 8, "PNG output too short");
                    check(pix.asPNM().length > 8, "PNM output too short");
                    check(pix.asPAM().length > 8, "PAM output too short");
                    check(pix.digest().length == 32, "pixmap digest length mismatch");
                    check(bmp.getWidth() == 612, "bitmap width mismatch");

                    try (Pixmap scaled = pix.scale(120, 160);
                         Pixmap gray = scaled.convertToColorSpace(ColorSpace.DeviceGray);
                         Pixmap deskewed = gray.deskew();
                         Pixmap warped = scaled.autowarp()) {
                        check(scaled.getWidth() == 120 && scaled.getHeight() == 160, "scaled pixmap mismatch");
                        check(gray.getNumberOfComponents() == (gray.getAlpha() ? 2 : 1),
                                "gray pixmap component mismatch");
                        check(Float.isFinite(gray.detectSkew()), "detectSkew must be finite");
                        check(deskewed.getWidth() > 0 && warped.getWidth() > 0, "deskew/autowarp failed");
                    }

                    ByteBuffer direct = ByteBuffer.allocateDirect(pix.getWidth() * pix.getHeight() * 4);
                    int copied = pix.copyRgbaToDirectBuffer(direct);
                    check(copied == pix.getWidth() * pix.getHeight() * 4, "RGBA direct buffer byte count mismatch");
                }
            }

            check(pdf.hasAcroForm(), "PDFDocument should report hasAcroForm()");
            String xfdf = pdf.exportXFDF();
            check(xfdf != null && xfdf.contains("Ada Lovelace"), "exported XFDF missing field value");
            byte[] fdf = pdf.exportFDF();
            check(fdf.length > 16, "exported FDF unexpectedly short");
            pdf.importFDF(fdf);

            pdf.addEmbeddedFile("readme.txt", "Attachment payload".getBytes(StandardCharsets.UTF_8));
            check(pdf.countEmbeddedFiles() == 1, "embedded file count mismatch");
            check(Arrays.equals(
                    "Attachment payload".getBytes(StandardCharsets.UTF_8),
                    pdf.extractEmbeddedFile("readme.txt")), "extracted attachment mismatch");
            check(pdf.deleteEmbeddedFile("readme.txt") && pdf.countEmbeddedFiles() == 0,
                    "deleteEmbeddedFile failed");

            pdf.setOutline(new Outline[] {new Outline("Page One", 0, true, null)});
            check(pdf.loadOutline().length == 1, "setOutline/loadOutline mismatch");

            PDFDocument.AuditReport audit = pdf.audit();
            check(audit.totalObjects > 0, "audit totalObjects should be positive");
            pdf.deduplicate();
            pdf.subsetFonts();

            // PRO-08: bake flattens interactive widget + annotation appearances into page content
            pdf.bake(true, true);
            List<String> seenOps = new ArrayList<>();
            PDFProcessor inspector = new PDFProcessor() {
                @Override
                public void op_Do(String name) {
                    seenOps.add("Do:" + name);
                }

                @Override
                public void op_re(float x, float y, float w, float h) {
                    seenOps.add("re");
                }
            };
            inspector.processPage(pdf, 0);
            inspector.processStream("q 1 0 0 rg 10 20 30 40 re f Q\n".getBytes(StandardCharsets.ISO_8859_1));
            check(seenOps.contains("re"), "PDFProcessor failed to dispatch op_re");

            savedPdf = pdf.saveToBytes("compress");
            check(savedPdf.length > 64, "saved PDF bytes unexpectedly small");
        }

        try (Document reopened = Document.openDocument(savedPdf, "smoke.pdf")) {
            check(reopened instanceof PDFDocument, "reopened PDF should instantiate PDFDocument");
            check(reopened.countPages() == 1, "reopened PDF should have 1 page");
        }

        try (TreeArchive archive = new TreeArchive()) {
            archive.add("style.css", "p { color: #222222; }".getBytes(StandardCharsets.UTF_8));
            try (Story story = new Story(
                    "<html><body><h1>RuPDF JNI Smoke</h1><p>Verified over JNI.</p></body></html>",
                    "",
                    archive,
                    12.0f);
                 DOM storyDom = story.document();
                 DocumentWriter writer = DocumentWriter.toMemory("pdf", "")) {
                check(storyDom.find("h1") != null, "Story.document() DOM missing h1");
                Rect pageBox = new Rect(0.0f, 0.0f, 595.0f, 842.0f);
                Rect contentBox = new Rect(72.0f, 72.0f, 523.0f, 770.0f);
                Story.PlaceResult placed = story.place(contentBox);
                check(placed.filled != null, "Story.place should return filled rect");
                try (Device dev = writer.beginPage(pageBox)) {
                    story.draw(dev, Matrix.Identity());
                }
                writer.endPage();
                byte[] storyPdf = writer.finishToBytes();
                check(storyPdf.length > 100, "Story PDF bytes too short");

                try (Document doc = Document.openDocument(storyPdf, "story.pdf");
                     Page page = doc.loadPage(0);
                     StructuredText stext = page.toStructuredText();
                     Pixmap pix = page.toPixmap(Matrix.Scale(1.0f), ColorSpace.DeviceRGB, false)) {
                    check(stext.asText().contains("RuPDF JNI Smoke"), "extracted text missing heading");
                    check(stext.getCharCount() > 5, "StructuredText charCount too small");
                    check(pix.getWidth() == 595 && pix.getHeight() == 842, "rendered Story page size mismatch");
                }
            }
        }

        // BarcodeInfo encode -> toSVG / toPixmap / toDisplayList -> decode
        BarcodeInfo encodedQr = BarcodeInfo.encode(BarcodeInfo.FORMAT_QR, "https://example.com/rupdf", 4);
        check("https://example.com/rupdf".equals(encodedQr.getText()), "BarcodeInfo text mismatch");
        check(encodedQr.toSVG().contains("<svg"), "BarcodeInfo SVG missing <svg>");
        check(encodedQr.getPoints().length == 4, "BarcodeInfo points count mismatch");
        try (Pixmap qr = encodedQr.toPixmap();
             DisplayList qrDl = encodedQr.toDisplayList(new Rect(0, 0, 120, 120));
             OcrEngine ocr = OcrEngine.builtinLatin()) {
            check(qrDl.getEventCount() > 0, "BarcodeInfo DisplayList should have events");
            List<BarcodeInfo> decoded = BarcodeInfo.decode(qr);
            check(!decoded.isEmpty(), "BarcodeInfo QR should decode");
            check("https://example.com/rupdf".equals(decoded.get(0).getText()), "Decoded BarcodeInfo text mismatch");
            check(decoded.get(0).getRawBytes().length > 0, "Decoded BarcodeInfo rawBytes empty");
            check(ocr.recognize(qr) != null, "OCR recognition returned null");
        }

        long afterHandles = Context.activeHandleCount();
        check(afterHandles == beforeHandles,
                "native handle leak detected: before=" + beforeHandles + ", after=" + afterHandles);
        System.out.println("RuPDF Java JNI smoke test passed (version " + ver + ").");
    }
}
