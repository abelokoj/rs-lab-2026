package org.rupdf;

import java.nio.ByteBuffer;

/**
 * Raster pixel image backed by a Rust {@code rupdf_render::Pixmap}.
 */
public class Pixmap extends NativeHandle {
    public Pixmap(ColorSpace cs, int x, int y, int w, int h, boolean alpha) {
        super(NativeBridge.pixmapNew(cs != null ? cs.requireHandle() : 0L, x, y, w, h, alpha));
    }

    public Pixmap(ColorSpace cs, int x, int y, int w, int h) {
        this(cs, x, y, w, h, false);
    }

    public Pixmap(ColorSpace cs, int w, int h, boolean alpha) {
        this(cs, 0, 0, w, h, alpha);
    }

    public Pixmap(ColorSpace cs, RectI rect, boolean alpha) {
        this(cs, rect.x0, rect.y0, rect.width(), rect.height(), alpha);
    }

    public Pixmap(ColorSpace cs, Rect rect, boolean alpha) {
        this(cs, rect.round(), alpha);
    }

    Pixmap(long handle) {
        super(handle);
    }

    /** Clears all pixels to transparent zero (if alpha is present) or black zero. */
    public void clear() {
        NativeBridge.pixmapClear(requireHandle(), 255);
    }

    /** Clears all pixels to uniform gray level {@code 0..255} (or transparent when {@code value < 0}). */
    public void clear(int value) {
        NativeBridge.pixmapClear(requireHandle(), value);
    }

    /** Alias for {@link #clear(int)} matching {@code Pixmap.clearWithValue(int)}. */
    public void clearWithValue(int value) {
        clear(value);
    }

    private int[] metrics() {
        return NativeBridge.pixmapMetrics(requireHandle());
    }

    public int getX() {
        return metrics()[0];
    }

    public int getY() {
        return metrics()[1];
    }

    public int getWidth() {
        return metrics()[2];
    }

    public int getHeight() {
        return metrics()[3];
    }

    public int getNumberOfComponents() {
        return metrics()[4];
    }

    public boolean getAlpha() {
        return metrics()[5] != 0;
    }

    public int getStride() {
        return metrics()[6];
    }

    public RectI getBounds() {
        int[] m = metrics();
        return new RectI(m[0], m[1], m[0] + m[2], m[1] + m[3]);
    }

    public ColorSpace getColorSpace() {
        long h = NativeBridge.pixmapColorSpace(requireHandle());
        return h != 0L ? new ColorSpace(h) : null;
    }

    public int getXResolution() {
        return NativeBridge.pixmapResolution(requireHandle())[0];
    }

    public int getYResolution() {
        return NativeBridge.pixmapResolution(requireHandle())[1];
    }

    public void setResolution(int xres, int yres) {
        NativeBridge.pixmapSetResolution(requireHandle(), xres, yres);
    }

    /** Returns a single 8-bit sample value ({@code 0..255}) at local pixel {@code (x, y)} and {@code channel}. */
    public int getSample(int x, int y, int channel) {
        return NativeBridge.pixmapGetSample(requireHandle(), x, y, channel);
    }

    /** Sets a single 8-bit sample value ({@code 0..255}) at local pixel {@code (x, y)} and {@code channel}. */
    public void setSample(int x, int y, int channel, int value) {
        NativeBridge.pixmapSetSample(requireHandle(), x, y, channel, value);
    }

    /** Returns raw 8-bit sample bytes in the pixmap's native color space. */
    public byte[] getSamples() {
        return NativeBridge.pixmapSamples(requireHandle());
    }

    /** Returns packed {@code 0xAARRGGBB} pixels for JVM {@code BufferedImage} or Android {@code Bitmap}. */
    public int[] getPixels() {
        return NativeBridge.pixmapPixelsArgb(requireHandle());
    }

    /**
     * Copies packed RGBA_8888 pixel bytes directly into a direct {@link ByteBuffer} without
     * intermediate JVM array allocation (used by {@code AndroidDrawDevice}).
     *
     * @return number of bytes written ({@code width * height * 4}).
     */
    public int copyRgbaToDirectBuffer(ByteBuffer directBuffer) {
        if (directBuffer == null || !directBuffer.isDirect()) {
            throw new IllegalArgumentException("Buffer must be a non-null direct ByteBuffer");
        }
        return NativeBridge.pixmapCopyRgbaToDirectBuffer(requireHandle(), directBuffer);
    }

    // --- Pixel color & photo/scan processing ---

    public void gamma(float gamma) {
        NativeBridge.pixmapGamma(requireHandle(), gamma);
    }

    public void invert() {
        NativeBridge.pixmapInvert(requireHandle(), false);
    }

    public void invertLuminance() {
        NativeBridge.pixmapInvert(requireHandle(), true);
    }

    public void tint(int blackRgb, int whiteRgb) {
        NativeBridge.pixmapTint(requireHandle(), blackRgb, whiteRgb);
    }

    /** Detects the clockwise text-line skew angle in degrees ({@code -15..15}). */
    public float detectSkew() {
        return NativeBridge.pixmapDetectSkew(requireHandle());
    }

    /** Straightens a skewed scanned document image into a new {@link Pixmap}. */
    public Pixmap deskew() {
        return new Pixmap(NativeBridge.pixmapDeskew(requireHandle()));
    }

    /** Detects a four-corner document quadrilateral in a camera photo, or returns {@code null} if none. */
    public Quad detectDocument() {
        float[] q = NativeBridge.pixmapDetectDocument(requireHandle());
        if (q == null || q.length < 8) {
            return null;
        }
        return new Quad(q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7]);
    }

    /** Perspective-rectifies {@code quad} from this photo into a new {@code (width, height)} {@link Pixmap}. */
    public Pixmap warp(Quad quad, int width, int height) {
        float[] arr = new float[] {
            quad.ul_x, quad.ul_y, quad.ur_x, quad.ur_y,
            quad.ll_x, quad.ll_y, quad.lr_x, quad.lr_y
        };
        return new Pixmap(NativeBridge.pixmapWarp(requireHandle(), arr, width, height));
    }

    /** Automatically detects, perspective-rectifies, and deskews a photographed document page. */
    public Pixmap autowarp() {
        return new Pixmap(NativeBridge.pixmapAutowarp(requireHandle()));
    }

    /** Resamples this pixmap to {@code (targetWidth, targetHeight)} pixels. */
    public Pixmap scale(int targetWidth, int targetHeight) {
        return new Pixmap(NativeBridge.pixmapScale(requireHandle(), targetWidth, targetHeight));
    }

    /** Resamples this pixmap by scale factors {@code (sx, sy)}. */
    public Pixmap scale(float sx, float sy) {
        int tw = Math.max(1, Math.round(getWidth() * sx));
        int th = Math.max(1, Math.round(getHeight() * sy));
        return scale(tw, th);
    }

    /** Converts this pixmap into {@code destination} color space with default color parameters. */
    public Pixmap convertToColorSpace(ColorSpace destination) {
        return convertToColorSpace(destination, ColorParams.pack(
                ColorParams.RenderingIntent.RELATIVE_COLORIMETRIC, true, false, false));
    }

    /** Converts this pixmap into {@code destination} color space using packed {@link ColorParams} flags. */
    public Pixmap convertToColorSpace(ColorSpace destination, int colorParamsFlags) {
        int intent = ColorParams.RI(colorParamsFlags).code;
        boolean bp = ColorParams.BP(colorParamsFlags);
        int op = ColorParams.OP(colorParamsFlags) ? (ColorParams.OPM(colorParamsFlags) ? 2 : 1) : 0;
        return new Pixmap(NativeBridge.pixmapConvert(
                requireHandle(),
                destination != null ? destination.requireHandle() : 0L,
                intent,
                bp,
                op));
    }

    /** Crops this pixmap to {@code area} in global pixel coordinates. */
    public Pixmap crop(RectI area) {
        return crop(area.x0, area.y0, area.x1, area.y1);
    }

    public Pixmap crop(int x0, int y0, int x1, int y1) {
        return new Pixmap(NativeBridge.pixmapCrop(requireHandle(), x0, y0, x1, y1));
    }

    /** Downsamples this pixmap by {@code 2^shift} along both axes. */
    public Pixmap subsample(int shift) {
        return new Pixmap(NativeBridge.pixmapSubsample(requireHandle(), shift));
    }

    /** Composites any alpha channel over opaque white into a new opaque {@link Pixmap}. */
    public Pixmap toOpaque() {
        return new Pixmap(NativeBridge.pixmapToOpaque(requireHandle()));
    }

    /** Computes a deterministic 32-byte SHA-256 content digest of this pixmap. */
    public byte[] digest() {
        return NativeBridge.pixmapDigest(requireHandle());
    }

    // --- Image format encoding & saving ---

    /** Encodes this pixmap as a PNG byte array. */
    public byte[] asPNG() {
        return NativeBridge.pixmapAsPng(requireHandle());
    }

    /** Encodes this pixmap as a JPEG byte array with quality {@code 1..100}. */
    public byte[] asJPEG(int quality) {
        return NativeBridge.pixmapAsJpeg(requireHandle(), quality);
    }

    /** Encodes this pixmap as a PNM (PGM/PPM) byte array. */
    public byte[] asPNM() {
        return NativeBridge.pixmapAsPnm(requireHandle());
    }

    /** Encodes this pixmap as a PAM ({@code P7}) byte array. */
    public byte[] asPAM() {
        return NativeBridge.pixmapAsPam(requireHandle());
    }

    /** Converts this pixmap to a 1-bit halftoned {@link Bitmap}. */
    public Bitmap toBitmap() {
        return new Bitmap(NativeBridge.pixmapToBitmap(requireHandle()));
    }

    /** Saves this pixmap as a PNG file at {@code path}. */
    public void saveAsPNG(String path) {
        saveBytes(path, asPNG());
    }

    /** Saves this pixmap as a JPEG file at {@code path} with quality {@code 1..100}. */
    public void saveAsJPEG(String path, int quality) {
        saveBytes(path, asJPEG(quality));
    }

    public void saveAsJPEG(String path) {
        saveAsJPEG(path, 85);
    }

    /** Saves this pixmap as a PNM (PGM/PPM) file at {@code path}. */
    public void saveAsPNM(String path) {
        saveBytes(path, asPNM());
    }

    /** Saves this pixmap as a PAM ({@code P7}) file at {@code path}. */
    public void saveAsPAM(String path) {
        saveBytes(path, asPAM());
    }

    private static void saveBytes(String path, byte[] encoded) {
        try (Buffer buf = new Buffer()) {
            buf.writeBytes(encoded);
            buf.save(path);
        }
    }
}
