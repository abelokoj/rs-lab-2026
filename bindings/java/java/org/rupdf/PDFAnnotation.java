package org.rupdf;

import java.util.Map;

/**
 * Interactive PDF annotation (all 28 PDF 2.0 subtypes including Text, FreeText, Line, Square,
 * Circle, Highlight, Underline, StrikeOut, Stamp, Ink, Redact, FileAttachment, and Widget).
 */
public class PDFAnnotation extends NativeHandle {
    public static final int TYPE_TEXT = 0;
    public static final int TYPE_LINK = 1;
    public static final int TYPE_FREE_TEXT = 2;
    public static final int TYPE_LINE = 3;
    public static final int TYPE_SQUARE = 4;
    public static final int TYPE_CIRCLE = 5;
    public static final int TYPE_POLYGON = 6;
    public static final int TYPE_POLY_LINE = 7;
    public static final int TYPE_HIGHLIGHT = 8;
    public static final int TYPE_UNDERLINE = 9;
    public static final int TYPE_SQUIGGLY = 10;
    public static final int TYPE_STRIKE_OUT = 11;
    public static final int TYPE_REDACT = 12;
    public static final int TYPE_STAMP = 13;
    public static final int TYPE_CARET = 14;
    public static final int TYPE_INK = 15;
    public static final int TYPE_POPUP = 16;
    public static final int TYPE_FILE_ATTACHMENT = 17;
    public static final int TYPE_SOUND = 18;
    public static final int TYPE_MOVIE = 19;
    public static final int TYPE_RICH_MEDIA = 20;
    public static final int TYPE_WIDGET = 21;
    public static final int TYPE_SCREEN = 22;
    public static final int TYPE_PRINTER_MARK = 23;
    public static final int TYPE_TRAP_NET = 24;
    public static final int TYPE_WATERMARK = 25;
    public static final int TYPE_3D = 26;
    public static final int TYPE_PROJECTION = 27;

    public static final int IS_INVISIBLE = 1;
    public static final int IS_HIDDEN = 1 << 1;
    public static final int IS_PRINT = 1 << 2;
    public static final int IS_NO_ZOOM = 1 << 3;
    public static final int IS_NO_ROTATE = 1 << 4;
    public static final int IS_NO_VIEW = 1 << 5;
    public static final int IS_READ_ONLY = 1 << 6;
    public static final int IS_LOCKED = 1 << 7;
    public static final int IS_TOGGLE_NO_VIEW = 1 << 8;
    public static final int IS_LOCKED_CONTENTS = 1 << 9;

    PDFAnnotation(long handle) {
        super(handle);
    }

    static String typeName(int typeCode) {
        return switch (typeCode) {
            case TYPE_TEXT -> "Text";
            case TYPE_LINK -> "Link";
            case TYPE_FREE_TEXT -> "FreeText";
            case TYPE_LINE -> "Line";
            case TYPE_SQUARE -> "Square";
            case TYPE_CIRCLE -> "Circle";
            case TYPE_POLYGON -> "Polygon";
            case TYPE_POLY_LINE -> "PolyLine";
            case TYPE_HIGHLIGHT -> "Highlight";
            case TYPE_UNDERLINE -> "Underline";
            case TYPE_SQUIGGLY -> "Squiggly";
            case TYPE_STRIKE_OUT -> "StrikeOut";
            case TYPE_REDACT -> "Redact";
            case TYPE_STAMP -> "Stamp";
            case TYPE_CARET -> "Caret";
            case TYPE_INK -> "Ink";
            case TYPE_POPUP -> "Popup";
            case TYPE_FILE_ATTACHMENT -> "FileAttachment";
            case TYPE_SOUND -> "Sound";
            case TYPE_MOVIE -> "Movie";
            case TYPE_RICH_MEDIA -> "RichMedia";
            case TYPE_WIDGET -> "Widget";
            case TYPE_SCREEN -> "Screen";
            case TYPE_PRINTER_MARK -> "PrinterMark";
            case TYPE_TRAP_NET -> "TrapNet";
            case TYPE_WATERMARK -> "Watermark";
            case TYPE_3D -> "3D";
            case TYPE_PROJECTION -> "Projection";
            default -> throw new IllegalArgumentException("Unknown annotation type code: " + typeCode);
        };
    }

    protected Map<String, Object> info() {
        return JsonMini.asObject(JsonMini.parse(NativeBridge.pdfAnnotInfoJson(requireHandle())));
    }

    public String getSubtype() {
        return JsonMini.asStringOrEmpty(info().get("subtype"));
    }

    public Rect getRect() {
        return JsonMini.asRect(info().get("rect"));
    }

    public String getContents() {
        return JsonMini.asStringOrEmpty(info().get("contents"));
    }

    public int getFlags() {
        return JsonMini.asInt(info().get("flags"), 0);
    }

    public float getOpacity() {
        return JsonMini.asFloat(info().get("opacity"), 1.0f);
    }

    public float[] getColor() {
        return JsonMini.asFloatArray(info().get("color"));
    }

    public float[] getInteriorColor() {
        return JsonMini.asFloatArray(info().get("interior_color"));
    }

    public boolean isWidget() {
        return JsonMini.asBoolean(info().get("is_widget"), false);
    }

    public void setContents(String contents) {
        NativeBridge.pdfAnnotUpdate(requireHandle(), contents, null, -1, -1.0f, null, -1.0f);
    }

    public void setRect(Rect rect) {
        NativeBridge.pdfAnnotUpdate(requireHandle(), null, rect.toArray(), -1, -1.0f, null, -1.0f);
    }

    public void setFlags(int flags) {
        NativeBridge.pdfAnnotUpdate(requireHandle(), null, null, flags, -1.0f, null, -1.0f);
    }

    public void setOpacity(float opacity) {
        NativeBridge.pdfAnnotUpdate(requireHandle(), null, null, -1, opacity, null, -1.0f);
    }

    public void setColor(float[] color) {
        NativeBridge.pdfAnnotUpdate(requireHandle(), null, null, -1, -1.0f, color, -1.0f);
    }

    public void setBorder(float width) {
        NativeBridge.pdfAnnotUpdate(requireHandle(), null, null, -1, -1.0f, null, width);
    }

    /** Regenerates the annotation's PDF appearance stream (handled automatically on each setter). */
    public void update() {
        // Appearance regeneration runs automatically inside AnnotationEdit::finish on every setter.
    }
}
