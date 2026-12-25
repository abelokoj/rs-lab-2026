package org.rupdf;

/**
 * Packed 1-bit halftoned bitmap produced by {@link Pixmap#toBitmap()}.
 */
public class Bitmap extends NativeHandle {
    Bitmap(long handle) {
        super(handle);
    }

    private int[] metrics() {
        return NativeBridge.bitmapMetrics(requireHandle());
    }

    public int getWidth() {
        return metrics()[0];
    }

    public int getHeight() {
        return metrics()[1];
    }

    public int getColorants() {
        return metrics()[2];
    }

    public int getStride() {
        return metrics()[3];
    }

    public byte[] getData() {
        return NativeBridge.bitmapData(requireHandle());
    }
}
