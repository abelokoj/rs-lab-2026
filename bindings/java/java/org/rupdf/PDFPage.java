package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * PDF-specific {@link Page} subclass exposing annotations and interactive form widgets.
 */
public class PDFPage extends Page {
    PDFPage(long handle) {
        super(handle);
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

    /** Creates a new annotation by MuPDF integer type constant ({@code PDFAnnotation.TYPE_*}). */
    public PDFAnnotation createAnnotation(int type, Rect rect) {
        return createAnnotation(PDFAnnotation.typeName(type), rect);
    }

    public PDFAnnotation createAnnotation(int type) {
        return createAnnotation(type, new Rect(72, 72, 220, 110));
    }

    /** Creates a new annotation by PDF 2.0 subtype name (e.g., {@code "Highlight"}, {@code "Redact"}). */
    public PDFAnnotation createAnnotation(String subtypeName, Rect rect) {
        Rect r = rect != null ? rect : new Rect(72, 72, 220, 110);
        long h = NativeBridge.pdfPageCreateAnnotation(requireHandle(), subtypeName, r.x0, r.y0, r.x1, r.y1);
        return "Widget".equals(subtypeName) ? new PDFWidget(h) : new PDFAnnotation(h);
    }

    /** Permanently deletes an annotation from this page and closes its handle. */
    public void deleteAnnotation(PDFAnnotation annot) {
        NativeBridge.pdfPageDeleteAnnotation(annot.requireHandle());
        annot.close();
    }
}
