package org.rupdf;

import java.util.List;

/**
 * Thread-safe recorded drawing list for one page, replayable across concurrent threads.
 */
public class DisplayList extends NativeHandle {
    public DisplayList(Rect mediabox) {
        super(NativeBridge.displayListNew(
                mediabox != null ? mediabox.x0 : 0.0f,
                mediabox != null ? mediabox.y0 : 0.0f,
                mediabox != null ? mediabox.x1 : 0.0f,
                mediabox != null ? mediabox.y1 : 0.0f));
    }

    DisplayList(long handle) {
        super(handle);
    }

    public Rect getBounds() {
        return Rect.fromArray(NativeBridge.displayListBounds(requireHandle()));
    }

    public int getEventCount() {
        return NativeBridge.displayListEventCount(requireHandle());
    }

    public void run(Device dev, Matrix ctm, Cookie cookie) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.displayListRun(
                requireHandle(),
                dev.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cookie != null ? cookie.rawHandleOrZero() : 0L);
    }

    public void run(Device dev, Matrix ctm) {
        run(dev, ctm, null);
    }

    public Pixmap toPixmap(Matrix ctm, ColorSpace cs, boolean alpha, CancelToken cancel) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        return new Pixmap(NativeBridge.displayListToPixmap(
                requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                alpha,
                cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public Pixmap toPixmap(Matrix ctm, ColorSpace cs, boolean alpha) {
        return toPixmap(ctm, cs, alpha, null);
    }

    public StructuredText toStructuredText(String options, CancelToken cancel) {
        return new StructuredText(NativeBridge.displayListToStructuredText(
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

    /** Searches text inside this display list for {@code needle}. */
    public Quad[][] search(String needle) {
        List<Object> groups = JsonMini.asArray(
                JsonMini.parse(NativeBridge.displayListSearchJson(requireHandle(), needle)));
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

    /** Decodes all 1D and 2D barcodes present in this display list. */
    public List<BarcodeInfo> decodeBarcodes() {
        return BarcodeInfo.decode(this);
    }
}
