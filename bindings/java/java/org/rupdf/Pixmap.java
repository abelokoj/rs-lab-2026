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

    public Pixmap(ColorSpace cs, RectI rect, boolean alpha) {
        this(cs, rect.x0, rect.y0, rect.width(), rect.height(), alpha);
    }

    public Pixmap(ColorSpace cs, Rect rect, boolean alpha) {
        this(cs, rect.round(), alpha);
    }

    Pixmap(long handle) {
        super(handle);
    }

    /** Clears all pixels to opaque paper white. */
    public void clear() {
        NativeBridge.pixmapClear(requireHandle(), 255);
    }

    /** Clears all pixels to uniform gray level {@code 0..255} (or transparent when {@code value < 0}). */
    public void clear(int value) {
        NativeBridge.pixmapClear(requireHandle(), value);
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

    public void setResolution(int xres, int yres) {
        NativeBridge.pixmapSetResolution(requireHandle(), xres, yres);
    }

    /** Encodes this pixmap as a PNG byte array. */
    public byte[] asPNG() {
        return NativeBridge.pixmapAsPng(requireHandle());
    }

    /** Encodes this pixmap as a JPEG byte array with quality {@code 1..100}. */
    public byte[] asJPEG(int quality) {
        return NativeBridge.pixmapAsJpeg(requireHandle(), quality);
    }

    /** Converts this pixmap to a 1-bit halftoned {@link Bitmap}. */
    public Bitmap toBitmap() {
        return new Bitmap(NativeBridge.pixmapToBitmap(requireHandle()));
    }

    /** Saves this pixmap as a PNG file at {@code path}. */
    public void saveAsPNG(String path) {
        try (Buffer buf = new Buffer()) {
            buf.writeBytes(asPNG());
            buf.save(path);
        }
    }
}
