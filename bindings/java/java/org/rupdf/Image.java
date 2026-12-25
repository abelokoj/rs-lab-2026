package org.rupdf;

/**
 * Drawable raster image decoded from PNG, JPEG, WebP, TIFF, BMP, GIF, JP2, JXL, or a {@link Pixmap}.
 */
public class Image extends NativeHandle {
    public Image(byte[] bytes) {
        super(NativeBridge.imageFromBytes(bytes));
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

    public Pixmap toPixmap() {
        return new Pixmap(NativeBridge.imageToPixmap(requireHandle()));
    }
}
