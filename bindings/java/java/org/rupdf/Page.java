package org.rupdf;

import java.util.Arrays;
import java.util.List;

/**
 * Single page loaded from a {@link Document}.
 */
public class Page extends NativeHandle {
    Page(long handle) {
        super(handle);
    }

    /** Returns this page as a {@link PDFPage}, or {@code null} if not backed by a PDF document. */
    public PDFPage asPDFPage() {
        return this instanceof PDFPage p ? p : null;
    }

    /** Returns the page bounding rectangle in points (origin top-left). */
    public Rect getBounds() {
        return Rect.fromArray(NativeBridge.pageGetBounds(requireHandle()));
    }

    /** Returns the 0-based page index within the owning document. */
    public int getIndex() {
        return NativeBridge.pageGetIndex(requireHandle());
    }

    /** Renders this page into a new {@link Pixmap}. */
    public Pixmap toPixmap(Matrix ctm, ColorSpace cs, boolean alpha, boolean annots, CancelToken cancel) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        return new Pixmap(NativeBridge.pageToPixmap(
                requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                alpha,
                annots,
                cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public Pixmap toPixmap(Matrix ctm, ColorSpace cs, boolean alpha, boolean annots) {
        return toPixmap(ctm, cs, alpha, annots, null);
    }

    public Pixmap toPixmap(Matrix ctm, ColorSpace cs, boolean alpha) {
        return toPixmap(ctm, cs, alpha, true, null);
    }

    public Pixmap toPixmap() {
        return toPixmap(Matrix.Identity(), ColorSpace.DeviceRGB, false, true, null);
    }

    /** Records this page into a thread-safe shareable {@link DisplayList}. */
    public DisplayList toDisplayList(boolean annots, CancelToken cancel) {
        return new DisplayList(NativeBridge.pageToDisplayList(
                requireHandle(),
                annots,
                cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public DisplayList toDisplayList(boolean annots) {
        return toDisplayList(annots, null);
    }

    public DisplayList toDisplayList() {
        return toDisplayList(true, null);
    }

    /** Extracts structured reading-order text from this page. */
    public StructuredText toStructuredText(String options, CancelToken cancel) {
        return new StructuredText(NativeBridge.pageToStructuredText(
                requireHandle(),
                options,
                cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public StructuredText toStructuredText(String options) {
        return toStructuredText(options, null);
    }

    public StructuredText toStructuredText() {
        return toStructuredText(null, null);
    }

    /** Runs this page's drawing events into {@code dev}. */
    public void run(Device dev, Matrix ctm, boolean annots, Cookie cookie) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.pageRun(
                requireHandle(),
                dev.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                annots,
                cookie != null ? cookie.rawHandleOrZero() : 0L);
    }

    public void run(Device dev, Matrix ctm, Cookie cookie) {
        run(dev, ctm, true, cookie);
    }

    public void run(Device dev, Matrix ctm) {
        run(dev, ctm, true, null);
    }

    public void runPageContents(Device dev, Matrix ctm, Cookie cookie) {
        run(dev, ctm, false, cookie);
    }

    public void runPageAnnots(Device dev, Matrix ctm, Cookie cookie) {
        if (this instanceof PDFPage pdfPage) {
            for (PDFAnnotation annot : pdfPage.getAnnotations()) {
                try (annot) {
                    if (!annot.isWidget()) {
                        annot.run(dev, ctm, cookie);
                    }
                }
            }
        }
    }

    public void runPageWidgets(Device dev, Matrix ctm, Cookie cookie) {
        if (this instanceof PDFPage pdfPage) {
            for (PDFWidget widget : pdfPage.getWidgets()) {
                try (widget) {
                    widget.run(dev, ctm, cookie);
                }
            }
        }
    }

    /** Returns all interactive links on this page. */
    public Link[] getLinks() {
        List<Object> list = JsonMini.asArray(JsonMini.parse(NativeBridge.pageGetLinksJson(requireHandle())));
        Link[] out = new Link[list.size()];
        for (int i = 0; i < list.size(); i++) {
            out[i] = Link.fromJson(JsonMini.asObject(list.get(i)));
        }
        return out;
    }

    /** Searches this page for {@code needle} and returns matching quad groups. */
    public Quad[][] search(String needle) {
        List<Object> groups = JsonMini.asArray(JsonMini.parse(NativeBridge.pageSearchJson(requireHandle(), needle)));
        Quad[][] out = new Quad[groups.size()][];
        for (int i = 0; i < groups.size(); i++) {
            List<Object> quads = JsonMini.asArray(groups.get(i));
            out[i] = new Quad[quads.size()];
            for (int j = 0; j < quads.size(); j++) {
                out[i][j] = JsonMini.asQuad(quads.get(j));
            }
        }
        return out;
    }

    public Quad[][] search(String needle, int maxHits) {
        Quad[][] all = search(needle);
        if (maxHits > 0 && all.length > maxHits) {
            return Arrays.copyOf(all, maxHits);
        }
        return all;
    }

    /** Decodes all 1D and 2D barcodes present on this page. */
    public List<BarcodeInfo> decodeBarcodes() {
        return BarcodeInfo.decode(this);
    }
}
