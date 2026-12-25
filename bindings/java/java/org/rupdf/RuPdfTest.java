package org.rupdf;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

/**
 * JUnit 5 test suite covering pure-JVM geometry/stream types and full JNI integration tests
 * (native tests run automatically whenever {@code librupdf_java} is available on the library path).
 */
class RuPdfTest {

    private static boolean isNativeAvailable() {
        try {
            Context.init();
            return Context.isInitialized();
        } catch (UnsatisfiedLinkError ignored) {
            return false;
        }
    }

    @Test
    void geometryMathMatchesPdfAffineRules() {
        Point p = new Point(10.0f, 20.0f);
        Matrix m = Matrix.Scale(2.0f, 3.0f).translate(5.0f, 4.0f);
        p.transform(m);
        assertEquals(30.0f, p.x, 1e-4f);
        assertEquals(72.0f, p.y, 1e-4f);

        Rect r = new Rect(0.0f, 0.0f, 100.0f, 200.0f);
        assertEquals(100.0f, r.width(), 1e-4f);
        assertEquals(200.0f, r.height(), 1e-4f);
        assertTrue(r.contains(50.0f, 50.0f));
        assertFalse(r.contains(120.0f, 50.0f));

        Quad q = Quad.fromRect(r);
        assertEquals(r, q.toRect());

        RectI ri = new Rect(0.2f, 0.3f, 10.1f, 20.4f).round();
        assertEquals(new RectI(0, 0, 11, 21), ri);

        int packed = ColorParams.pack(ColorParams.RenderingIntent.SATURATION, true, false, true);
        assertEquals(ColorParams.RenderingIntent.SATURATION, ColorParams.RI(packed));
        assertTrue(ColorParams.BP(packed));
        assertFalse(ColorParams.OP(packed));
        assertTrue(ColorParams.OPM(packed));
    }

    @Test
    void jsonMiniParsesNestedObjectsAndArrays() {
        Object parsed = JsonMini.parse("{\"ok\":true,\"nums\":[1,2.5],\"msg\":\"hi\\nworld\"}");
        var map = JsonMini.asObject(parsed);
        assertTrue(JsonMini.asBoolean(map.get("ok"), false));
        assertEquals("hi\nworld", JsonMini.asString(map.get("msg")));
        assertArrayEquals(new float[] {1.0f, 2.5f}, JsonMini.asFloatArray(map.get("nums")), 1e-5f);
    }

    @Test
    void nativeLifecycleAndPdfRoundTrip() {
        Assumptions.assumeTrue(isNativeAvailable(), "native rupdf_java library not loaded");
        assertEquals(3, ColorSpace.DeviceRGB.getNumberOfComponents());
        long before = Context.activeHandleCount();

        byte[] savedBytes;
        try (PDFDocument doc = new PDFDocument()) {
            assertTrue(doc.isPDF());
            assertEquals(0, doc.countPages());

            try (PDFObject pageObj = doc.insertPage(0, 612.0f, 792.0f, 0)) {
                assertTrue(pageObj.isDictionary());
            }
            assertEquals(1, doc.countPages());
            assertTrue(doc.canUndo());

            try (PDFPage page = doc.loadPage(0)) {
                assertEquals(612.0f, page.getBounds().width(), 0.5f);
                assertEquals(792.0f, page.getBounds().height(), 0.5f);

                try (PDFAnnotation note = page.createAnnotation(PDFAnnotation.TYPE_TEXT, new Rect(72, 72, 120, 120))) {
                    note.setContents("Hello from Java");
                    assertEquals("Hello from Java", note.getContents());
                }

                try (Pixmap pix = page.toPixmap(Matrix.Scale(1.0f), ColorSpace.DeviceRGB, true);
                     Bitmap bmp = pix.toBitmap()) {
                    assertEquals(612, pix.getWidth());
                    assertEquals(792, pix.getHeight());
                    assertTrue(pix.asPNG().length > 8);
                    assertEquals(612, bmp.getWidth());

                    ByteBuffer direct = ByteBuffer.allocateDirect(pix.getWidth() * pix.getHeight() * 4);
                    int written = pix.copyRgbaToDirectBuffer(direct);
                    assertEquals(pix.getWidth() * pix.getHeight() * 4, written);
                }
            }

            savedBytes = doc.saveToBytes("compress");
            assertTrue(savedBytes.length > 64);

            assertTrue(doc.undo());
            assertTrue(doc.canRedo());
            assertTrue(doc.redo());
        }

        // Re-open serialized bytes and verify auto-detection returns PDFDocument
        try (Document reopened = Document.openDocument(savedBytes, "test.pdf")) {
            assertTrue(reopened instanceof PDFDocument);
            assertEquals(1, reopened.countPages());
        }

        assertEquals(before, Context.activeHandleCount());
    }

    @Test
    void nativeStoryWriterDisplayListPathAndBarcode() {
        Assumptions.assumeTrue(isNativeAvailable(), "native rupdf_java library not loaded");

        try (TreeArchive archive = new TreeArchive()) {
            archive.add("style.css", "p { color: #222222; }".getBytes(StandardCharsets.UTF_8));
            assertTrue(archive.hasEntry("style.css"));

            try (Story story = new Story("<html><body><h1>RuPDF Java</h1><p>Hello world</p></body></html>", "", archive, 12.0f);
                 DocumentWriter writer = DocumentWriter.toMemory("pdf", "")) {
                Rect pageBox = new Rect(0, 0, 595, 842);
                Rect contentBox = new Rect(72, 72, 523, 770);
                Story.PlaceResult placed = story.place(contentBox);
                assertNotNull(placed.filled);

                try (Device dev = writer.beginPage(pageBox)) {
                    story.draw(dev, Matrix.Identity());
                }
                writer.endPage();
                byte[] pdfBytes = writer.finishToBytes();
                assertTrue(pdfBytes.length > 100);

                try (Document doc = Document.openDocument(pdfBytes, "story.pdf");
                     Page page = doc.loadPage(0);
                     StructuredText stext = page.toStructuredText()) {
                    assertTrue(stext.asText().contains("RuPDF Java"));
                    AtomicInteger charCount = new AtomicInteger();
                    stext.walk((c, origin, fontName, size, quad, argb, bidi) -> charCount.incrementAndGet());
                    assertTrue(charCount.get() > 0);
                }
            }
        }

        try (Path path = new Path()) {
            path.moveTo(0, 0);
            path.lineTo(50, 0);
            path.lineTo(50, 50);
            path.closePath();
            AtomicInteger segments = new AtomicInteger();
            path.walk(new PathWalker() {
                @Override public void moveTo(float x, float y) { segments.incrementAndGet(); }
                @Override public void lineTo(float x, float y) { segments.incrementAndGet(); }
                @Override public void curveTo(float cx1, float cy1, float cx2, float cy2, float ex, float ey) { segments.incrementAndGet(); }
                @Override public void closePath() { segments.incrementAndGet(); }
            });
            assertEquals(4, segments.get());
        }

        try (Pixmap qr = Barcode.encodeToPixmap("qr", "https://rupdf.org", 4);
             OcrEngine ocr = OcrEngine.builtinLatin()) {
            List<Barcode.DecodedBarcode> hits = Barcode.decode(qr);
            assertFalse(hits.isEmpty());
            assertEquals("https://rupdf.org", hits.get(0).text);
            assertNotNull(ocr.recognize(qr));
        }

        // Closed handle raises IllegalStateException cleanly rather than crashing.
        Buffer closed = new Buffer();
        closed.close();
        closed.close(); // idempotent
        assertThrows(IllegalStateException.class, closed::getLength);
    }
}
