package org.rupdf;

import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;

/**
 * PDF content-stream operator interpreter, callback visitor, and stream filter.
 *
 * <p>Subclasses can override any {@code op_*} method to inspect or rewrite PDF 2.0 graphics, path,
 * text, color, XObject, shading, inline-image, compatibility, and marked-content operators. Every
 * {@code op_*} method defaults to passing the operator through unchanged so subclasses only need
 * to override the specific operators they inspect or filter.
 *
 * <p>Also provides static high-speed native whole-document filters ({@link #sanitize},
 * {@link #outlineText}, {@link #recolorToGray}, {@link #recolorToRgb}, {@link #recolorToCmyk}).
 */
public class PDFProcessor {
    public static final int MODE_SANITIZE = 0;
    public static final int MODE_OUTLINE_TEXT = 1;
    public static final int MODE_RECOLOR_GRAY = 2;
    public static final int MODE_RECOLOR_RGB = 3;
    public static final int MODE_RECOLOR_CMYK = 4;

    private StringBuilder rewriteOut;
    private String currentRawOp;

    public PDFProcessor() {}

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

    /** Walks all content-stream operators of {@code pageIndex} on {@code doc}. */
    public void processPage(PDFDocument doc, int pageIndex) {
        String json = NativeBridge.pdfParseOperationsJson(doc.requireHandle(), pageIndex, null);
        dispatchJson(json);
    }

    /** Walks all content-stream operators of {@code page} on {@code doc}. */
    public void processPage(PDFDocument doc, PDFPage page) {
        processPage(doc, page.getIndex());
    }

    /**
     * Filters {@code pageIndex} on {@code doc} through this processor, writing any operators
     * retained or emitted by {@code op_*} callbacks back to the page's {@code /Contents} stream.
     */
    public void filterPage(PDFDocument doc, int pageIndex) {
        String json = NativeBridge.pdfParseOperationsJson(doc.requireHandle(), pageIndex, null);
        StringBuilder prev = this.rewriteOut;
        this.rewriteOut = new StringBuilder();
        try {
            dispatchJson(json);
            byte[] updated = this.rewriteOut.toString().getBytes(StandardCharsets.ISO_8859_1);
            NativeBridge.pdfSetPageContentBytes(doc.requireHandle(), pageIndex, updated);
        } finally {
            this.rewriteOut = prev;
        }
    }

    /** Walks all content-stream operators in {@code streamBytes}. */
    public void processStream(byte[] streamBytes) {
        if (streamBytes == null || streamBytes.length == 0) {
            op_END();
            return;
        }
        String json = NativeBridge.pdfParseOperationsJson(0L, -1, streamBytes);
        dispatchJson(json);
    }

    /** Walks all content-stream operators in {@code buffer}. */
    public void processStream(Buffer buffer) {
        processStream(buffer != null ? buffer.getBytes() : null);
    }

    /** Filters {@code streamBytes} through this processor and returns the resulting content stream bytes. */
    public byte[] filterStream(byte[] streamBytes) {
        StringBuilder prev = this.rewriteOut;
        this.rewriteOut = new StringBuilder();
        try {
            processStream(streamBytes);
            return this.rewriteOut.toString().getBytes(StandardCharsets.ISO_8859_1);
        } finally {
            this.rewriteOut = prev;
        }
    }

    /** Emits raw PDF operator syntax when running inside {@link #filterPage} or {@link #filterStream}. */
    protected void emitRaw(String rawLine) {
        if (rewriteOut != null && rawLine != null) {
            rewriteOut.append(rawLine);
            if (!rawLine.endsWith("\n")) {
                rewriteOut.append('\n');
            }
        }
    }

    /** Default pass-through action invoked by every unoverridden {@code op_*} method. */
    protected void passThrough() {
        if (rewriteOut != null && currentRawOp != null) {
            rewriteOut.append(currentRawOp);
        }
    }

    // --- General graphics state ---
    public void op_w(float lineWidth) { passThrough(); }
    public void op_J(int lineCap) { passThrough(); }
    public void op_j(int lineJoin) { passThrough(); }
    public void op_M(float miterLimit) { passThrough(); }
    public void op_d(float[] dashArray, float dashPhase) { passThrough(); }
    public void op_ri(String intent) { passThrough(); }
    public void op_i(float flatness) { passThrough(); }
    public void op_gs(String name) { passThrough(); }

    // --- Special graphics state ---
    public void op_q() { passThrough(); }
    public void op_Q() { passThrough(); }
    public void op_cm(float a, float b, float c, float d, float e, float f) { passThrough(); }

    // --- Path construction ---
    public void op_m(float x, float y) { passThrough(); }
    public void op_l(float x, float y) { passThrough(); }
    public void op_c(float x1, float y1, float x2, float y2, float x3, float y3) { passThrough(); }
    public void op_v(float x2, float y2, float x3, float y3) { passThrough(); }
    public void op_y(float x1, float y1, float x3, float y3) { passThrough(); }
    public void op_h() { passThrough(); }
    public void op_re(float x, float y, float w, float h) { passThrough(); }

    // --- Path painting ---
    public void op_S() { passThrough(); }
    public void op_s() { passThrough(); }
    public void op_F() { passThrough(); }
    public void op_f() { passThrough(); }
    public void op_fstar() { passThrough(); }
    public void op_B() { passThrough(); }
    public void op_Bstar() { passThrough(); }
    public void op_b() { passThrough(); }
    public void op_bstar() { passThrough(); }
    public void op_n() { passThrough(); }

    // --- Clipping paths ---
    public void op_W() { passThrough(); }
    public void op_Wstar() { passThrough(); }

    // --- Text objects, state, positioning, showing ---
    public void op_BT() { passThrough(); }
    public void op_ET() { passThrough(); }
    public void op_Tc(float charSpace) { passThrough(); }
    public void op_Tw(float wordSpace) { passThrough(); }
    public void op_Tz(float scale) { passThrough(); }
    public void op_TL(float leading) { passThrough(); }
    public void op_Tf(String fontName, float size) { passThrough(); }
    public void op_Tr(int renderMode) { passThrough(); }
    public void op_Ts(float rise) { passThrough(); }
    public void op_Td(float tx, float ty) { passThrough(); }
    public void op_TD(float tx, float ty) { passThrough(); }
    public void op_Tm(float a, float b, float c, float d, float e, float f) { passThrough(); }
    public void op_Tstar() { passThrough(); }
    public void op_Tj(String text) { passThrough(); }
    public void op_TJ(Object[] items) { passThrough(); }
    public void op_squote(String text) { passThrough(); }
    public void op_dquote(float wordSpacing, float charSpacing, String text) { passThrough(); }

    // --- Type 3 fonts ---
    public void op_d0(float wx, float wy) { passThrough(); }
    public void op_d1(float wx, float wy, float llx, float lly, float urx, float ury) { passThrough(); }

    // --- Color ---
    public void op_CS(String name) { passThrough(); }
    public void op_cs(String name) { passThrough(); }
    public void op_SC(float[] components) { passThrough(); }
    public void op_SCN(float[] components, String patternName) { passThrough(); }
    public void op_sc(float[] components) { passThrough(); }
    public void op_scn(float[] components, String patternName) { passThrough(); }
    public void op_G(float gray) { passThrough(); }
    public void op_g(float gray) { passThrough(); }
    public void op_RG(float r, float g, float b) { passThrough(); }
    public void op_rg(float r, float g, float b) { passThrough(); }
    public void op_K(float c, float m, float y, float k) { passThrough(); }
    public void op_k(float c, float m, float y, float k) { passThrough(); }

    // --- Shading, inline images, XObjects ---
    public void op_sh(String name) { passThrough(); }
    public void op_BI(int dataByteLength) { passThrough(); }
    public void op_Do(String name) { passThrough(); }

    // --- Marked content & compatibility ---
    public void op_MP(String tag) { passThrough(); }
    public void op_DP(String tag, String properties) { passThrough(); }
    public void op_BMC(String tag) { passThrough(); }
    public void op_BDC(String tag, String properties) { passThrough(); }
    public void op_EMC() { passThrough(); }
    public void op_BX() { passThrough(); }
    public void op_EX() { passThrough(); }
    public void op_END() {}

    private void dispatchJson(String json) {
        List<Object> list = JsonMini.asArray(JsonMini.parse(json));
        for (Object item : list) {
            Map<String, Object> m = JsonMini.asObject(item);
            String op = JsonMini.asStringOrEmpty(m.get("op"));
            float[] nums = JsonMini.asFloatArray(m.get("nums"));
            List<Object> strs = JsonMini.asArray(m.get("strs"));
            this.currentRawOp = JsonMini.asStringOrEmpty(m.get("raw"));
            dispatchOne(op, nums, strs);
        }
        this.currentRawOp = null;
        op_END();
    }

    private static String strAt(List<Object> strs, int idx) {
        return idx < strs.size() ? JsonMini.asStringOrEmpty(strs.get(idx)) : "";
    }

    private static float numAt(float[] nums, int idx) {
        return idx < nums.length ? nums[idx] : 0.0f;
    }

    private void dispatchOne(String op, float[] n, List<Object> s) {
        switch (op) {
            case "q" -> op_q();
            case "Q" -> op_Q();
            case "cm" -> op_cm(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3), numAt(n, 4), numAt(n, 5));
            case "w" -> op_w(numAt(n, 0));
            case "J" -> op_J(Math.round(numAt(n, 0)));
            case "j" -> op_j(Math.round(numAt(n, 0)));
            case "M" -> op_M(numAt(n, 0));
            case "d" -> {
                float phase = numAt(n, 0);
                float[] dashes = n.length > 1 ? java.util.Arrays.copyOfRange(n, 1, n.length) : new float[0];
                op_d(dashes, phase);
            }
            case "ri" -> op_ri(strAt(s, 0));
            case "i" -> op_i(numAt(n, 0));
            case "gs" -> op_gs(strAt(s, 0));
            case "m" -> op_m(numAt(n, 0), numAt(n, 1));
            case "l" -> op_l(numAt(n, 0), numAt(n, 1));
            case "c" -> op_c(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3), numAt(n, 4), numAt(n, 5));
            case "v" -> op_v(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3));
            case "y" -> op_y(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3));
            case "h" -> op_h();
            case "re" -> op_re(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3));
            case "S" -> op_S();
            case "s" -> op_s();
            case "F" -> op_F();
            case "f" -> op_f();
            case "f*" -> op_fstar();
            case "B" -> op_B();
            case "B*" -> op_Bstar();
            case "b" -> op_b();
            case "b*" -> op_bstar();
            case "n" -> op_n();
            case "W" -> op_W();
            case "W*" -> op_Wstar();
            case "BT" -> op_BT();
            case "ET" -> op_ET();
            case "Tc" -> op_Tc(numAt(n, 0));
            case "Tw" -> op_Tw(numAt(n, 0));
            case "Tz" -> op_Tz(numAt(n, 0));
            case "TL" -> op_TL(numAt(n, 0));
            case "Tf" -> op_Tf(strAt(s, 0), numAt(n, 0));
            case "Tr" -> op_Tr(Math.round(numAt(n, 0)));
            case "Ts" -> op_Ts(numAt(n, 0));
            case "Td" -> op_Td(numAt(n, 0), numAt(n, 1));
            case "TD" -> op_TD(numAt(n, 0), numAt(n, 1));
            case "Tm" -> op_Tm(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3), numAt(n, 4), numAt(n, 5));
            case "T*" -> op_Tstar();
            case "Tj" -> op_Tj(strAt(s, 0));
            case "TJ" -> {
                int itemCount = n.length / 2;
                Object[] items = new Object[itemCount];
                int strIdx = 0;
                for (int i = 0; i < itemCount; i++) {
                    if (n[i * 2] < 0.5f) {
                        items[i] = strAt(s, strIdx++);
                    } else {
                        items[i] = Float.valueOf(n[i * 2 + 1]);
                    }
                }
                op_TJ(items);
            }
            case "'" -> op_squote(strAt(s, 0));
            case "\"" -> op_dquote(numAt(n, 0), numAt(n, 1), strAt(s, 0));
            case "d0" -> op_d0(numAt(n, 0), numAt(n, 1));
            case "d1" -> op_d1(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3), numAt(n, 4), numAt(n, 5));
            case "CS" -> op_CS(strAt(s, 0));
            case "cs" -> op_cs(strAt(s, 0));
            case "SC" -> op_SC(n);
            case "SCN" -> op_SCN(n, s.isEmpty() ? null : strAt(s, 0));
            case "sc" -> op_sc(n);
            case "scn" -> op_scn(n, s.isEmpty() ? null : strAt(s, 0));
            case "G" -> op_G(numAt(n, 0));
            case "g" -> op_g(numAt(n, 0));
            case "RG" -> op_RG(numAt(n, 0), numAt(n, 1), numAt(n, 2));
            case "rg" -> op_rg(numAt(n, 0), numAt(n, 1), numAt(n, 2));
            case "K" -> op_K(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3));
            case "k" -> op_k(numAt(n, 0), numAt(n, 1), numAt(n, 2), numAt(n, 3));
            case "sh" -> op_sh(strAt(s, 0));
            case "BI" -> op_BI(Math.round(numAt(n, 0)));
            case "Do" -> op_Do(strAt(s, 0));
            case "MP" -> op_MP(strAt(s, 0));
            case "DP" -> op_DP(strAt(s, 0), strAt(s, 1));
            case "BMC" -> op_BMC(strAt(s, 0));
            case "BDC" -> op_BDC(strAt(s, 0), strAt(s, 1));
            case "EMC" -> op_EMC();
            case "BX" -> op_BX();
            case "EX" -> op_EX();
            default -> passThrough();
        }
    }
}
