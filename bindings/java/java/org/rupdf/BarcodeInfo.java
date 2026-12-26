package org.rupdf;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * Rich barcode descriptor supporting both encoding and decoding across all 20 1D and 2D barcode
 * symbologies (QR, Micro QR, rMQR, Data Matrix, Aztec, PDF417, MaxiCode, Code 128, GS1-128,
 * Code 39, Code 93, Codabar, ITF, EAN-13, EAN-8, UPC-A, UPC-E, GS1 DataBar, MSI, Pharmacode).
 */
public class BarcodeInfo {
    public static final String FORMAT_QR = "qrcode";
    public static final String FORMAT_MICRO_QR = "microqrcode";
    public static final String FORMAT_RMQR = "rmqr";
    public static final String FORMAT_DATA_MATRIX = "datamatrix";
    public static final String FORMAT_AZTEC = "aztec";
    public static final String FORMAT_PDF417 = "pdf417";
    public static final String FORMAT_MAXICODE = "maxicode";
    public static final String FORMAT_CODE_128 = "code128";
    public static final String FORMAT_GS1_128 = "gs1-128";
    public static final String FORMAT_CODE_39 = "code39";
    public static final String FORMAT_CODE_93 = "code93";
    public static final String FORMAT_CODABAR = "codabar";
    public static final String FORMAT_ITF = "itf";
    public static final String FORMAT_EAN_13 = "ean13";
    public static final String FORMAT_EAN_8 = "ean8";
    public static final String FORMAT_UPC_A = "upca";
    public static final String FORMAT_UPC_E = "upce";
    public static final String FORMAT_DATABAR = "databar";
    public static final String FORMAT_MSI = "msi";
    public static final String FORMAT_PHARMACODE = "pharmacode";

    private final String format;
    private final String text;
    private final byte[] rawBytes;
    private final int eci;
    private final Rect bounds;
    private final Quad quad;
    private final Point[] points;
    private final float orientationDegrees;
    private final int errorsCorrected;
    private final String eccLevel;
    private final String version;
    private final int defaultScale;

    public BarcodeInfo(
            String format,
            String text,
            byte[] rawBytes,
            int eci,
            Rect bounds,
            Quad quad,
            float orientationDegrees,
            int errorsCorrected,
            String eccLevel,
            String version,
            int defaultScale) {
        this.format = format != null ? format : "";
        this.text = text != null ? text : "";
        this.rawBytes = rawBytes != null ? rawBytes.clone() : this.text.getBytes(StandardCharsets.UTF_8);
        this.eci = eci;
        this.quad = quad != null ? quad : (bounds != null ? bounds.toQuad() : new Quad(0, 0, 0, 0, 0, 0, 0, 0));
        this.bounds = bounds != null ? new Rect(bounds) : this.quad.toRect();
        this.points = new Point[] {
            new Point(this.quad.ul_x, this.quad.ul_y),
            new Point(this.quad.ur_x, this.quad.ur_y),
            new Point(this.quad.lr_x, this.quad.lr_y),
            new Point(this.quad.ll_x, this.quad.ll_y)
        };
        this.orientationDegrees = orientationDegrees;
        this.errorsCorrected = errorsCorrected;
        this.eccLevel = eccLevel;
        this.version = version;
        this.defaultScale = Math.max(1, defaultScale);
    }

    /** Encodes UTF-8 {@code text} in {@code format} at default module scale 4. */
    public static BarcodeInfo encode(String format, String text) {
        return encode(format, text, 4);
    }

    /** Encodes UTF-8 {@code text} in {@code format} at module {@code scale}. */
    public static BarcodeInfo encode(String format, String text, int scale) {
        if (text == null) {
            throw new RuPdfException("Barcode payload text must not be null");
        }
        return encode(format, text.getBytes(StandardCharsets.UTF_8), scale);
    }

    /** Encodes binary {@code payload} in {@code format} at module {@code scale}. */
    public static BarcodeInfo encode(String format, byte[] payload, int scale) {
        if (payload == null) {
            throw new RuPdfException("Barcode payload bytes must not be null");
        }
        int effScale = Math.max(1, scale);
        String json = NativeBridge.barcodeEncodeInfoJson(format, payload, effScale);
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(json));
        float w = JsonMini.asFloat(m.get("width"), 0.0f);
        float h = JsonMini.asFloat(m.get("height"), 0.0f);
        Rect rect = new Rect(0.0f, 0.0f, w, h);
        return new BarcodeInfo(
                JsonMini.asStringOrEmpty(m.get("format")),
                JsonMini.asStringOrEmpty(m.get("text")),
                payload,
                -1,
                rect,
                rect.toQuad(),
                0.0f,
                0,
                JsonMini.asString(m.get("ecc_level")),
                JsonMini.asString(m.get("version")),
                effScale);
    }

    /** Decodes all barcodes visible in {@code pixmap}. */
    public static List<BarcodeInfo> decode(Pixmap pixmap) {
        return decode(pixmap, (CancelToken) null);
    }

    /** Decodes all barcodes visible in {@code pixmap} with cooperative {@code cookie}. */
    public static List<BarcodeInfo> decode(Pixmap pixmap, Cookie cookie) {
        return decode(pixmap, (CancelToken) cookie);
    }

    /** Decodes all barcodes visible in {@code pixmap} with cooperative {@code cancel}. */
    public static List<BarcodeInfo> decode(Pixmap pixmap, CancelToken cancel) {
        return parseDecodedList(NativeBridge.barcodeDecodeFullJson(
                pixmap.requireHandle(), 0, cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    /** Decodes all barcodes present on {@code page}. */
    public static List<BarcodeInfo> decode(Page page) {
        return decode(page, (CancelToken) null);
    }

    /** Decodes all barcodes present on {@code page} with cooperative {@code cookie}. */
    public static List<BarcodeInfo> decode(Page page, Cookie cookie) {
        return decode(page, (CancelToken) cookie);
    }

    /** Decodes all barcodes present on {@code page} with cooperative {@code cancel}. */
    public static List<BarcodeInfo> decode(Page page, CancelToken cancel) {
        return parseDecodedList(NativeBridge.barcodeDecodeFullJson(
                page.requireHandle(), 1, cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    /** Decodes all barcodes present in {@code displayList}. */
    public static List<BarcodeInfo> decode(DisplayList displayList) {
        return decode(displayList, null);
    }

    /** Decodes all barcodes present in {@code displayList} with cooperative {@code cancel}. */
    public static List<BarcodeInfo> decode(DisplayList displayList, CancelToken cancel) {
        return parseDecodedList(NativeBridge.barcodeDecodeFullJson(
                displayList.requireHandle(), 2, cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public String getFormat() {
        return format;
    }

    public String getText() {
        return text;
    }

    public byte[] getRawBytes() {
        return rawBytes.clone();
    }

    /** Returns the Extended Channel Interpretation designator, or {@code -1} if none. */
    public int getEci() {
        return eci;
    }

    public Rect getBounds() {
        return new Rect(bounds);
    }

    public Point[] getPoints() {
        Point[] copy = new Point[points.length];
        for (int i = 0; i < points.length; i++) {
            copy[i] = new Point(points[i]);
        }
        return copy;
    }

    public Quad getQuad() {
        return new Quad(quad.ul_x, quad.ul_y, quad.ur_x, quad.ur_y, quad.ll_x, quad.ll_y, quad.lr_x, quad.lr_y);
    }

    public float getOrientationDegrees() {
        return orientationDegrees;
    }

    public int getErrorsCorrected() {
        return errorsCorrected;
    }

    public String getEccLevel() {
        return eccLevel;
    }

    public String getVersion() {
        return version;
    }

    /** Renders this barcode to an sRGB {@link Pixmap} at its default module scale. */
    public Pixmap toPixmap() {
        return toPixmap(defaultScale);
    }

    /** Renders this barcode to an sRGB {@link Pixmap} at module {@code scale}. */
    public Pixmap toPixmap(int scale) {
        return new Pixmap(NativeBridge.barcodeEncodeBytesToPixmap(format, rawBytes, Math.max(1, scale)));
    }

    /** Renders this barcode to standalone SVG markup at its default module scale. */
    public String toSVG() {
        return toSVG(defaultScale);
    }

    /** Renders this barcode to standalone SVG markup at module {@code scale}. */
    public String toSVG(int scale) {
        return NativeBridge.barcodeEncodeBytesToSvg(format, rawBytes, Math.max(1, scale));
    }

    /** Renders this barcode as a vector {@link DisplayList} fitted to {@code targetBounds}. */
    public DisplayList toDisplayList(Rect targetBounds) {
        Rect r = targetBounds != null ? targetBounds : bounds;
        return new DisplayList(NativeBridge.barcodeEncodeToDisplayList(format, rawBytes, r.x0, r.y0, r.x1, r.y1));
    }

    @Override
    public String toString() {
        return "BarcodeInfo(" + format + ": " + text + ")";
    }

    @Override
    public boolean equals(Object obj) {
        if (this == obj) return true;
        if (!(obj instanceof BarcodeInfo other)) return false;
        return format.equals(other.format)
                && text.equals(other.text)
                && eci == other.eci
                && Arrays.equals(rawBytes, other.rawBytes);
    }

    @Override
    public int hashCode() {
        int result = format.hashCode();
        result = 31 * result + text.hashCode();
        result = 31 * result + Arrays.hashCode(rawBytes);
        return result;
    }

    private static List<BarcodeInfo> parseDecodedList(String json) {
        List<Object> items = JsonMini.asArray(JsonMini.parse(json));
        List<BarcodeInfo> out = new ArrayList<>(items.size());
        for (Object item : items) {
            Map<String, Object> m = JsonMini.asObject(item);
            List<Object> rawArr = JsonMini.asArray(m.get("raw_bytes"));
            byte[] raw = new byte[rawArr.size()];
            for (int i = 0; i < rawArr.size(); i++) {
                raw[i] = (byte) (JsonMini.asInt(rawArr.get(i), 0) & 0xFF);
            }
            out.add(new BarcodeInfo(
                    JsonMini.asStringOrEmpty(m.get("format")),
                    JsonMini.asStringOrEmpty(m.get("text")),
                    raw,
                    JsonMini.asInt(m.get("eci"), -1),
                    JsonMini.asRect(m.get("bounds")),
                    JsonMini.asQuad(m.get("quad")),
                    JsonMini.asFloat(m.get("orientation_degrees"), 0.0f),
                    JsonMini.asInt(m.get("errors_corrected"), 0),
                    JsonMini.asString(m.get("ecc_level")),
                    JsonMini.asString(m.get("version")),
                    4));
        }
        return out;
    }
}
