package org.rupdf;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

/**
 * JUnit 5 test suite covering pure-JVM geometry/destination/stream types and full JNI integration
 * tests (native tests run automatically whenever {@code librupdf_java} is available on the library
 * path).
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
    void geometryAndLinkDestinationsMatchPdfRules() {
        Point p = new Point(10.0f, 20.0f);
        Matrix m = Matrix.Scale(2.0f, 3.0f).translate(5.0f, 4.0f);
        p.transform(m);
        assertEquals(30.0f, p.x, 1e-4f);
        assertEquals(72.0f, p.y, 1e-4f);

        Matrix inv = m.invert();
        assertNotNull(inv);
        Point restored = p.transformed(inv);
        assertEquals(10.0f, restored.x, 1e-3f);
        assertEquals(20.0f, restored.y, 1e-3f);

        Rect r = new Rect(0.0f, 0.0f, 100.0f, 200.0f);
        assertEquals(100.0f, r.width(), 1e-4f);
        assertEquals(200.0f, r.height(), 1e-4f);
        assertTrue(r.contains(50.0f, 50.0f));
        assertFalse(r.contains(120.0f, 50.0f));

        Quad q = Quad.fromRect(r);
        assertEquals(r, q.toRect());
        assertTrue(q.contains(25.0f, 25.0f));

        RectI ri = new Rect(0.2f, 0.3f, 10.1f, 20.4f).round();
        assertEquals(new RectI(0, 0, 11, 21), ri);

        LinkDestination xyz = LinkDestination.XYZ(0, 4, 12.0f, 34.0f, 2.0f);
        assertEquals(LinkDestination.LINK_XYZ, xyz.getType());
        assertEquals(4, xyz.getPage());
        assertEquals(12.0f, xyz.getX(), 1e-4f);
        assertEquals(34.0f, xyz.getY(), 1e-4f);
        assertEquals(2.0f, xyz.getZoom(), 1e-4f);

        LinkDestination fitR = LinkDestination.FitR(1, 10.0f, 20.0f, 50.0f, 80.0f);
        assertEquals(LinkDestination.LINK_FIT_R, fitR.getType());
        assertEquals(40.0f, fitR.getWidth(), 1e-4f);
        assertEquals(60.0f, fitR.getHeight(), 1e-4f);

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
    void nativeBufferStreamsDomMultiArchiveCookieAndStrokeState() throws IOException {
        Assumptions.assumeTrue(isNativeAvailable(), "native rupdf_java library not loaded");
        long before = Context.activeHandleCount();

        try (Cookie cookie = new Cookie();
             StrokeState stroke = new StrokeState(
                     StrokeState.LINE_CAP_ROUND,
                     StrokeState.LINE_CAP_BUTT,
                     StrokeState.LINE_CAP_SQUARE,
                     StrokeState.LINE_JOIN_ROUND,
                     3.0f,
                     6.0f,
                     0.5f,
                     new float[] {5.0f, 3.0f})) {
            cookie.setProgressMax(100);
            cookie.setProgress(25);
            cookie.incrementErrorCount();
            assertEquals(25, cookie.getProgress());
            assertEquals(100, cookie.getProgressMax());
            assertEquals(1, cookie.getErrorCount());
            cookie.abort();
            assertTrue(cookie.isAborted());

            assertEquals(StrokeState.LINE_CAP_ROUND, stroke.getStartCap());
            assertEquals(StrokeState.LINE_CAP_SQUARE, stroke.getEndCap());
            assertEquals(StrokeState.LINE_JOIN_ROUND, stroke.getLineJoin());
            assertEquals(3.0f, stroke.getLineWidth(), 1e-4f);
            assertArrayEquals(new float[] {5.0f, 3.0f}, stroke.getDashes(), 1e-4f);
        }

        try (Buffer buf = new Buffer();
             BufferOutputStream bos = new BufferOutputStream(buf)) {
            bos.write("Hello Buffer".getBytes(StandardCharsets.UTF_8));
            try (BufferInputStream bis = new BufferInputStream(buf)) {
                assertEquals(12, bis.available());
                bis.mark(16);
                assertEquals('H', bis.read());
                bis.reset();
                assertEquals("Hello Buffer", new String(bis.readAllBytes(), StandardCharsets.UTF_8));
            }
        }

        try (DOM dom = DOM.parseXML("<Library><Shelf code=\"S1\">Physics</Shelf></Library>")) {
            DOM root = dom.root();
            assertEquals("Library", root.getTag());
            DOM shelf = root.find("Shelf");
            assertNotNull(shelf);
            assertEquals("S1", shelf.getAttribute("code"));
            assertEquals("Physics", shelf.getText());
            DOM second = root.addChild("Shelf").setAttribute("code", "S2").setText("Math");
            assertNotNull(shelf.findNext("Shelf", "code", "S2"));
            assertEquals("S1", shelf.removeAttribute("code"));
            assertNull(shelf.getAttribute("code"));
            second.remove();
            assertFalse(root.toXML().contains("Math"));
        }

        try (TreeArchive t1 = new TreeArchive();
             TreeArchive t2 = new TreeArchive();
             MultiArchive multi = new MultiArchive()) {
            t1.add("a.txt", "one".getBytes(StandardCharsets.UTF_8));
            t2.add("b.txt", "two".getBytes(StandardCharsets.UTF_8));
            multi.mount(t1, "");
            multi.mount(t2, "sub/");
            assertEquals(2, multi.countEntries());
            assertTrue(multi.hasEntry("sub/b.txt"));
            try (Buffer read = multi.readEntry("sub/b.txt")) {
                assertEquals("two", read.asString());
            }
        }

        assertEquals(before, Context.activeHandleCount());
    }

    @Test
    void nativeLifecycleAnnotationsWidgetsProcessorAndPdfRoundTrip() {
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
                    note.setAuthor("Ada");
                    assertEquals("Hello from Java", note.getContents());
                    assertEquals("Ada", note.getAuthor());
                }

                try (PDFWidget field = page.createWidget(PDFWidget.TYPE_TEXT, "title", new Rect(72, 160, 260, 188))) {
                    assertTrue(field.setTextValue("RuPDF 1.0"));
                    assertEquals("RuPDF 1.0", field.getValue());
                    assertEquals(1, field.layoutTextWidget().lines.length);
                }

                try (Pixmap pix = page.toPixmap(Matrix.Scale(1.0f), ColorSpace.DeviceRGB, true);
                     Bitmap bmp = pix.toBitmap();
                     Pixmap gray = pix.convertToColorSpace(ColorSpace.DeviceGray)) {
                    assertEquals(612, pix.getWidth());
                    assertEquals(792, pix.getHeight());
                    assertEquals(1, gray.getNumberOfComponents());
                    assertTrue(pix.asPNG().length > 8);
                    assertEquals(612, bmp.getWidth());

                    ByteBuffer direct = ByteBuffer.allocateDirect(pix.getWidth() * pix.getHeight() * 4);
                    int written = pix.copyRgbaToDirectBuffer(direct);
                    assertEquals(pix.getWidth() * pix.getHeight() * 4, written);
                }
            }

            doc.bake();
            List<String> ops = new ArrayList<>();
            new PDFProcessor() {
                @Override
                public void op_cm(float a, float b, float c, float d, float e, float f) {
                    ops.add("cm");
                }
            }.processStream("1 0 0 1 10 20 cm\n".getBytes(StandardCharsets.ISO_8859_1));
            assertTrue(ops.contains("cm"));

            savedBytes = doc.saveToBytes("compress");
            assertTrue(savedBytes.length > 64);

            assertTrue(doc.undo());
            assertTrue(doc.canRedo());
            assertTrue(doc.redo());
        }

        try (Document reopened = Document.openDocument(savedBytes, "test.pdf")) {
            assertTrue(reopened instanceof PDFDocument);
            assertEquals(1, reopened.countPages());
        }

        assertEquals(before, Context.activeHandleCount());
    }

    @Test
    void nativeStoryWriterDisplayListPathAndBarcodeInfo() {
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
            assertEquals(4, path.countSegments());
            AtomicInteger segments = new AtomicInteger();
            path.walk(new PathWalker() {
                @Override public void moveTo(float x, float y) { segments.incrementAndGet(); }
                @Override public void lineTo(float x, float y) { segments.incrementAndGet(); }
                @Override public void curveTo(float cx1, float cy1, float cx2, float cy2, float ex, float ey) { segments.incrementAndGet(); }
                @Override public void closePath() { segments.incrementAndGet(); }
            });
            assertEquals(4, segments.get());
        }

        BarcodeInfo info = BarcodeInfo.encode(BarcodeInfo.FORMAT_QR, "https://rupdf.org", 4);
        assertTrue(info.toSVG().contains("<svg"));
        try (Pixmap qr = info.toPixmap();
             OcrEngine ocr = OcrEngine.builtinLatin()) {
            List<BarcodeInfo> hits = BarcodeInfo.decode(qr);
            assertFalse(hits.isEmpty());
            assertEquals("https://rupdf.org", hits.get(0).getText());
            assertNotNull(ocr.recognize(qr));
        }

        Buffer closed = new Buffer();
        closed.close();
        closed.close();
        assertThrows(IllegalStateException.class, closed::getLength);
    }
}
