package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Pure-Rust barcode encoder and decoder supporting all 20 1D and 2D symbologies (QR, Micro QR,
 * rMQR, Data Matrix, Aztec, PDF417, MaxiCode, Code 128, GS1-128, Code 39, Code 93, Codabar,
 * ITF, EAN-13, EAN-8, UPC-A, UPC-E, GS1 DataBar, MSI, Pharmacode).
 */
public final class Barcode {
    /** Decoded barcode hit returned by {@link #decode(Pixmap)} or {@link #decode(Page)}. */
    public static final class DecodedBarcode {
        public final String format;
        public final String text;
        public final Quad quad;
        public final float orientationDegrees;
        public final int errorsCorrected;

        public DecodedBarcode(String format, String text, Quad quad, float orientationDegrees, int errorsCorrected) {
            this.format = format;
            this.text = text;
            this.quad = quad;
            this.orientationDegrees = orientationDegrees;
            this.errorsCorrected = errorsCorrected;
        }

        @Override
        public String toString() {
            return format + ":" + text;
        }
    }

    private Barcode() {}

    /** Encodes {@code payload} in {@code format} and returns a crisp sRGB {@link Pixmap}. */
    public static Pixmap encodeToPixmap(String format, String payload, int scale) {
        return new Pixmap(NativeBridge.barcodeEncodeToPixmap(format, payload, scale));
    }

    /** Encodes {@code payload} in {@code format} and returns a standalone SVG document string. */
    public static String encodeToSvg(String format, String payload, int scale) {
        return NativeBridge.barcodeEncodeToSvg(format, payload, scale);
    }

    /** Decodes all barcodes visible in {@code pixmap}. */
    public static List<DecodedBarcode> decode(Pixmap pixmap, CancelToken cancel) {
        return parseDecoded(NativeBridge.barcodeDecodeJson(
                pixmap.requireHandle(), false, cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public static List<DecodedBarcode> decode(Pixmap pixmap) {
        return decode(pixmap, null);
    }

    /** Decodes all barcodes present on {@code page}. */
    public static List<DecodedBarcode> decode(Page page, CancelToken cancel) {
        return parseDecoded(NativeBridge.barcodeDecodeJson(
                page.requireHandle(), true, cancel != null ? cancel.rawHandleOrZero() : 0L));
    }

    public static List<DecodedBarcode> decode(Page page) {
        return decode(page, null);
    }

    private static List<DecodedBarcode> parseDecoded(String json) {
        List<Object> raw = JsonMini.asArray(JsonMini.parse(json));
        List<DecodedBarcode> out = new ArrayList<>(raw.size());
        for (Object item : raw) {
            Map<String, Object> m = JsonMini.asObject(item);
            out.add(new DecodedBarcode(
                    JsonMini.asStringOrEmpty(m.get("format")),
                    JsonMini.asStringOrEmpty(m.get("text")),
                    JsonMini.asQuad(m.get("quad")),
                    JsonMini.asFloat(m.get("orientation_degrees"), 0.0f),
                    JsonMini.asInt(m.get("errors_corrected"), 0)));
        }
        return out;
    }
}
