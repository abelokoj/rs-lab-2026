package org.rupdf;

/**
 * Drawable raster image decoded from PNG, JPEG, WebP, TIFF, BMP, GIF, JP2, JXL, or a {@link Pixmap}.
 */
public class Image extends NativeHandle {
    public Image(String filename) {
        super(NativeBridge.imageOpenPath(filename));
    }

    public Image(byte[] bytes) {
        super(NativeBridge.imageFromBytes(bytes));
    }

    public Image(Buffer buffer) {
        this(buffer.getBytes());
    }

    public Image(Pixmap pixmap) {
        super(NativeBridge.imageFromPixmap(pixmap.requireHandle()));
    }

    protected Image(long handle) {
        super(handle);
    }

    private int[] metrics() {
        return NativeBridge.imageMetrics(requireHandle());
    }

    public int getWidth() {
        return metrics()[0];
    }

    public int getHeight() {
        return metrics()[1];
    }

    public int getBitsPerComponent() {
        return metrics()[2];
    }

    public ColorSpace getColorSpace() {
        long h = NativeBridge.imageColorSpace(requireHandle());
        return h != 0L ? new ColorSpace(h) : null;
    }

    public int getNumberOfComponents() {
        try (ColorSpace cs = getColorSpace()) {
            return cs != null ? cs.getNumberOfComponents() : 1;
        }
    }

    public boolean getImageMask() {
        long h = NativeBridge.imageColorSpace(requireHandle());
        if (h != 0L) {
            NativeBridge.release(h);
            return false;
        }
        return true;
    }

    public boolean getInterpolate() {
        return false;
    }

    public int getXResolution() {
        return 72;
    }

    public int getYResolution() {
        return 72;
    }

    public Pixmap toPixmap() {
        return new Pixmap(NativeBridge.imageToPixmap(requireHandle()));
    }
}
