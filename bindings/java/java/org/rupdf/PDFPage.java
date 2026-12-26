package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * PDF-specific {@link Page} subclass exposing page boxes, rotation, underlying page dictionary,
 * annotations, links, redactions, and interactive form widgets.
 */
public class PDFPage extends Page {
    PDFPage(long handle) {
        super(handle);
    }

    /** Returns the underlying page dictionary {@link PDFObject}. */
    public PDFObject getObject() {
        return new PDFObject(NativeBridge.pdfPageObject(requireHandle()));
    }

    /** Returns the clockwise page rotation in degrees ({@code 0}, {@code 90}, {@code 180}, or {@code 270}). */
    public int getRotation() {
        return NativeBridge.pdfPageGetRotation(requireHandle());
    }

    /** Sets the clockwise page rotation in degrees ({@code 0}, {@code 90}, {@code 180}, or {@code 270}). */
    public void setRotation(int degrees) {
        NativeBridge.pdfPageSetRotation(requireHandle(), degrees);
    }

    public Rect getPageBox(String boxName) {
        return Rect.fromArray(NativeBridge.pdfPageGetBox(requireHandle(), boxName));
    }

    public void setPageBox(String boxName, Rect box) {
        NativeBridge.pdfPageSetBox(requireHandle(), boxName, box.x0, box.y0, box.x1, box.y1);
    }

    public Rect getMediaBox() {
        return getPageBox("MediaBox");
    }

    public void setMediaBox(Rect box) {
        setPageBox("MediaBox", box);
    }

    public Rect getCropBox() {
        return getPageBox("CropBox");
    }

    public void setCropBox(Rect box) {
        setPageBox("CropBox", box);
    }

    public Rect getBleedBox() {
        return getPageBox("BleedBox");
    }

    public void setBleedBox(Rect box) {
        setPageBox("BleedBox", box);
    }

    public Rect getTrimBox() {
        return getPageBox("TrimBox");
    }

    public void setTrimBox(Rect box) {
        setPageBox("TrimBox", box);
    }

    public Rect getArtBox() {
        return getPageBox("ArtBox");
    }

    public void setArtBox(Rect box) {
        setPageBox("ArtBox", box);
    }

    /** Lists all annotations on this page, returning {@link PDFWidget} instances for form widgets. */
    public PDFAnnotation[] getAnnotations() {
        long[] handles = NativeBridge.pdfPageGetAnnotations(requireHandle());
        if (handles == null || handles.length == 0) {
            return new PDFAnnotation[0];
        }
        PDFAnnotation[] out = new PDFAnnotation[handles.length];
        for (int i = 0; i < handles.length; i++) {
            Map<String, Object> info = JsonMini.asObject(JsonMini.parse(NativeBridge.pdfAnnotInfoJson(handles[i])));
            boolean isWidget = JsonMini.asBoolean(info.get("is_widget"), false);
            out[i] = isWidget ? new PDFWidget(handles[i]) : new PDFAnnotation(handles[i]);
        }
        return out;
    }

    /** Lists only interactive form field widgets on this page. */
    public PDFWidget[] getWidgets() {
        PDFAnnotation[] all = getAnnotations();
        List<PDFWidget> widgets = new ArrayList<>();
        for (PDFAnnotation annot : all) {
            if (annot instanceof PDFWidget w) {
                widgets.add(w);
            } else {
                annot.close();
            }
        }
        return widgets.toArray(new PDFWidget[0]);
    }

    /** Finds a form widget on this page at {@code point}, or returns {@code null} if none contains it. */
    public PDFWidget activateWidgetAt(float pageX, float pageY) {
        for (PDFWidget w : getWidgets()) {
            if (w.getRect().contains(pageX, pageY)) {
                return w;
            }
            w.close();
        }
        return null;
    }

    /** Creates a new annotation by integer type constant ({@code PDFAnnotation.TYPE_*}). */
    public PDFAnnotation createAnnotation(int type, Rect rect) {
        return createAnnotation(PDFAnnotation.typeName(type), rect);
    }

    public PDFAnnotation createAnnotation(int type) {
        return createAnnotation(type, new Rect(72, 72, 220, 110));
    }

    /** Creates a new annotation by PDF 2.0 subtype name (for example {@code "Highlight"}, {@code "Redact"}). */
    public PDFAnnotation createAnnotation(String subtypeName, Rect rect) {
        Rect r = rect != null ? rect : new Rect(72, 72, 220, 110);
        long h = NativeBridge.pdfPageCreateAnnotation(requireHandle(), subtypeName, r.x0, r.y0, r.x1, r.y1);
        return "Widget".equals(subtypeName) ? new PDFWidget(h) : new PDFAnnotation(h);
    }

    /** Creates a new interactive form widget ({@code PDFWidget.TYPE_*}) on this page. */
    public PDFWidget createWidget(int widgetType, String fieldName, Rect rect) {
        Rect r = rect != null ? rect : new Rect(72, 72, 220, 96);
        long h = NativeBridge.pdfPageCreateWidget(
                requireHandle(),
                widgetType,
                fieldName != null && !fieldName.isEmpty() ? fieldName : "Field",
                r.x0, r.y0, r.x1, r.y1);
        return new PDFWidget(h);
    }

    /** Creates a {@code /Link} annotation pointing to an external URI. */
    public PDFAnnotation createLink(Rect bbox, String uri) {
        Rect r = bbox != null ? bbox : new Rect(0, 0, 100, 20);
        return new PDFAnnotation(NativeBridge.pdfPageCreateLink(
                requireHandle(), r.x0, r.y0, r.x1, r.y1, uri, -1));
    }

    /** Creates a {@code /Link} annotation pointing to an internal {@link LinkDestination}. */
    public PDFAnnotation createLink(Rect bbox, LinkDestination dest) {
        Rect r = bbox != null ? bbox : new Rect(0, 0, 100, 20);
        if (dest != null && dest.isExternal()) {
            return createLink(r, dest.getUri());
        }
        int targetPage = dest != null ? dest.getPage() : 0;
        return new PDFAnnotation(NativeBridge.pdfPageCreateLink(
                requireHandle(), r.x0, r.y0, r.x1, r.y1, null, targetPage));
    }

    /** Permanently deletes an annotation from this page and closes its handle. */
    public void deleteAnnotation(PDFAnnotation annot) {
        NativeBridge.pdfPageDeleteAnnotation(annot.requireHandle());
        annot.close();
    }

    /** Applies all {@code /Redact} annotations on this page permanently. */
    public boolean applyRedactions() {
        return applyRedactions(true);
    }

    /** Applies all {@code /Redact} annotations on this page permanently. */
    public boolean applyRedactions(boolean blackBoxes) {
        boolean applied = false;
        for (PDFAnnotation annot : getAnnotations()) {
            try (annot) {
                if (annot.getType() == PDFAnnotation.TYPE_REDACT) {
                    annot.applyRedaction(blackBoxes);
                    applied = true;
                }
            }
        }
        return applied;
    }

    /** Regenerates any missing annotation appearances on this page and returns {@code true} if updated. */
    public boolean update() {
        return NativeBridge.pdfPageUpdate(requireHandle());
    }
}
