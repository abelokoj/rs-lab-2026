package org.rupdf;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.List;

/**
 * Standalone JNI smoke test runner executed in CI via {@code java -Djava.library.path=...}.
 *
 * <p>Exercises {@link Context}, {@link Document}, {@link PDFDocument}, {@link PDFPage},
 * {@link PDFAnnotation}, {@link Pixmap}, {@link Bitmap}, {@link Story}, {@link DocumentWriter},
 * {@link StructuredText}, {@link Barcode}, and {@link OcrEngine} without external test jars.
 */
public final class JniSmokeTest {
    private JniSmokeTest() {}

    private static void check(boolean condition, String message) {
        if (!condition) {
            throw new AssertionError(message);
        }
    }

    public static void main(String[] args) {
        Context.init();
        check(Context.isInitialized(), "Context should initialize native library");
        String ver = Context.version();
        check(ver != null && !ver.isBlank(), "Context.version() should be non-empty");
        check(ColorSpace.DeviceRGB.getNumberOfComponents() == 3, "DeviceRGB must have 3 components");
        long beforeHandles = Context.activeHandleCount();

        byte[] savedPdf;
        try (PDFDocument pdf = new PDFDocument()) {
            check(pdf.isPDF(), "new PDFDocument must report isPDF()");
            check(pdf.countPages() == 0, "empty PDFDocument should have 0 pages");

            try (PDFObject pageObj = pdf.insertPage(0, 612.0f, 792.0f, 0)) {
                check(pageObj.isDictionary(), "inserted page object must be a dictionary");
            }
            check(pdf.countPages() == 1, "PDFDocument should have 1 page after insertPage");
            check(pdf.canUndo(), "PDFDocument should support undo after insertPage");

            try (PDFPage page = pdf.loadPage(0)) {
                check(Math.abs(page.getBounds().width() - 612.0f) < 0.5f, "page width mismatch");
                check(Math.abs(page.getBounds().height() - 792.0f) < 0.5f, "page height mismatch");

                try (PDFAnnotation note = page.createAnnotation(
                        PDFAnnotation.TYPE_TEXT, new Rect(72.0f, 72.0f, 120.0f, 120.0f))) {
                    note.setContents("JNI smoke annotation");
                    check("JNI smoke annotation".equals(note.getContents()), "annotation contents mismatch");
                }

                try (Pixmap pix = page.toPixmap(Matrix.Scale(1.0f), ColorSpace.DeviceRGB, true);
                     Bitmap bmp = pix.toBitmap()) {
                    check(pix.getWidth() == 612 && pix.getHeight() == 792, "pixmap dimensions mismatch");
                    check(pix.asPNG().length > 8, "PNG output too short");
                    check(bmp.getWidth() == 612, "bitmap width mismatch");

                    ByteBuffer direct = ByteBuffer.allocateDirect(pix.getWidth() * pix.getHeight() * 4);
                    int copied = pix.copyRgbaToDirectBuffer(direct);
                    check(copied == pix.getWidth() * pix.getHeight() * 4, "RGBA direct buffer byte count mismatch");
                }
            }

            String xfdf = pdf.exportXfdf();
            check(xfdf != null && xfdf.contains("JNI smoke annotation"), "exported XFDF missing annotation");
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
                 DocumentWriter writer = DocumentWriter.toMemory("pdf", "")) {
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
                    check(pix.getWidth() == 595 && pix.getHeight() == 842, "rendered Story page size mismatch");
                }
            }
        }

        try (Pixmap qr = Barcode.encodeToPixmap("qr", "https://example.com/rupdf", 4);
             OcrEngine ocr = OcrEngine.builtinLatin()) {
            List<Barcode.DecodedBarcode> decoded = Barcode.decode(qr);
            check(!decoded.isEmpty(), "QR barcode should decode");
            check("https://example.com/rupdf".equals(decoded.get(0).text), "QR payload mismatch");
            check(ocr.recognize(qr) != null, "OCR recognition returned null");
        }

        long afterHandles = Context.activeHandleCount();
        check(afterHandles == beforeHandles,
                "native handle leak detected: before=" + beforeHandles + ", after=" + afterHandles);
        System.out.println("RuPDF Java JNI smoke test passed (version " + ver + ").");
    }
}
