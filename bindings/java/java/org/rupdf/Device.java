package org.rupdf;

/**
 * Abstract drawing sink receiving vector, text, image, shading, and group/clip events from
 * {@link Page#run}, {@link DisplayList#run}, and {@link Story#draw}.
 */
public abstract class Device extends NativeHandle {
    public static final int BLEND_NORMAL = 0;
    public static final int BLEND_MULTIPLY = 1;
    public static final int BLEND_SCREEN = 2;
    public static final int BLEND_OVERLAY = 3;
    public static final int BLEND_DARKEN = 4;
    public static final int BLEND_LIGHTEN = 5;
    public static final int BLEND_COLOR_DODGE = 6;
    public static final int BLEND_COLOR_BURN = 7;
    public static final int BLEND_HARD_LIGHT = 8;
    public static final int BLEND_SOFT_LIGHT = 9;
    public static final int BLEND_DIFFERENCE = 10;
    public static final int BLEND_EXCLUSION = 11;
    public static final int BLEND_HUE = 12;
    public static final int BLEND_SATURATION = 13;
    public static final int BLEND_COLOR = 14;
    public static final int BLEND_LUMINOSITY = 15;

    protected Device(long handle) {
        super(handle);
    }

    public abstract void fillPath(
            Path path, boolean evenOdd, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof);

    public abstract void strokePath(
            Path path, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof);

    public abstract void fillText(
            Text text, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof);

    public abstract void fillImage(Image img, Matrix ctm, float alpha, int colorProof);

    public abstract void fillShade(Shade shd, Matrix ctm, float alpha, int colorProof);

    public abstract void popClip();

    public abstract void beginGroup(
            Rect area, ColorSpace cs, boolean isolated, boolean knockout, int blendmode, float alpha);

    public abstract void endGroup();

    public abstract void endMask();

    public abstract void endTile();

    public abstract void endLayer();

    /** Flushes any buffered drawing operations on this device. */
    public void flush() {
        NativeBridge.deviceClose(requireHandle());
    }

    @Override
    public void close() {
        if (isOpen()) {
            try {
                NativeBridge.deviceClose(requireHandle());
            } finally {
                super.close();
            }
        }
    }
}
