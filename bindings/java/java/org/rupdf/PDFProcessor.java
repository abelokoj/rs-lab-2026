package org.rupdf;

/**
 * High-level PDF content-stream processor wrapping RuPDF's {@code Sanitizer},
 * {@code TextOutliner}, and {@code Recolorer} filters.
 */
public final class PDFProcessor {
    public static final int MODE_SANITIZE = 0;
    public static final int MODE_OUTLINE_TEXT = 1;
    public static final int MODE_RECOLOR_GRAY = 2;
    public static final int MODE_RECOLOR_RGB = 3;
    public static final int MODE_RECOLOR_CMYK = 4;

    private PDFProcessor() {}

    /** Cleans redundant operators, unbalanced state, and unused resources on every page. */
    public static void sanitize(PDFDocument doc) {
        NativeBridge.pdfProcessContents(doc.requireHandle(), MODE_SANITIZE);
    }

    /** Converts all text glyphs on every page to vector path outlines. */
    public static void outlineText(PDFDocument doc) {
        NativeBridge.pdfProcessContents(doc.requireHandle(), MODE_OUTLINE_TEXT);
    }

    /** Converts all page colors, images, shadings, and patterns to DeviceGray. */
    public static void recolorToGray(PDFDocument doc) {
        NativeBridge.pdfProcessContents(doc.requireHandle(), MODE_RECOLOR_GRAY);
    }

    /** Converts all page colors, images, shadings, and patterns to DeviceRGB. */
    public static void recolorToRgb(PDFDocument doc) {
        NativeBridge.pdfProcessContents(doc.requireHandle(), MODE_RECOLOR_RGB);
    }

    /** Converts all page colors, images, shadings, and patterns to DeviceCMYK. */
    public static void recolorToCmyk(PDFDocument doc) {
        NativeBridge.pdfProcessContents(doc.requireHandle(), MODE_RECOLOR_CMYK);
    }
}
