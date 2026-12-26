package org.rupdf;

/**
 * Abstract drawing sink receiving vector, text, image, shading, mask, tile, layer, structure, and
 * group/clip events from {@link Page#run}, {@link DisplayList#run}, and {@link Story#draw}.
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

    public void fillPath(Path path, boolean evenOdd, Matrix ctm, ColorSpace cs, float[] color, float alpha) {
        fillPath(path, evenOdd, ctm, cs, color, alpha, 0);
    }

    public abstract void strokePath(
            Path path, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof);

    public void strokePath(Path path, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha) {
        strokePath(path, stroke, ctm, cs, color, alpha, 0);
    }

    public void clipPath(Path path, boolean evenOdd, Matrix ctm) {}

    public void clipStrokePath(Path path, StrokeState stroke, Matrix ctm) {}

    public abstract void fillText(
            Text text, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof);

    public void fillText(Text text, Matrix ctm, ColorSpace cs, float[] color, float alpha) {
        fillText(text, ctm, cs, color, alpha, 0);
    }

    public void strokeText(
            Text text, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {}

    public void strokeText(Text text, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha) {
        strokeText(text, stroke, ctm, cs, color, alpha, 0);
    }

    public void clipText(Text text, Matrix ctm) {}

    public void clipStrokeText(Text text, StrokeState stroke, Matrix ctm) {}

    public void ignoreText(Text text, Matrix ctm) {}

    public abstract void fillShade(Shade shd, Matrix ctm, float alpha, int colorProof);

    public void fillShade(Shade shd, Matrix ctm, float alpha) {
        fillShade(shd, ctm, alpha, 0);
    }

    public abstract void fillImage(Image img, Matrix ctm, float alpha, int colorProof);

    public void fillImage(Image img, Matrix ctm, float alpha) {
        fillImage(img, ctm, alpha, 0);
    }

    public void fillImageMask(
            Image img, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {}

    public void fillImageMask(Image img, Matrix ctm, ColorSpace cs, float[] color, float alpha) {
        fillImageMask(img, ctm, cs, color, alpha, 0);
    }

    public void clipImageMask(Image img, Matrix ctm) {}

    public abstract void popClip();

    public void beginMask(Rect area, boolean luminosity, ColorSpace cs, float[] backdropColor, int colorProof) {}

    public void beginMask(Rect area, boolean luminosity, ColorSpace cs, float[] backdropColor) {
        beginMask(area, luminosity, cs, backdropColor, 0);
    }

    public abstract void endMask();

    public abstract void beginGroup(
            Rect area, ColorSpace cs, boolean isolated, boolean knockout, int blendmode, float alpha);

    public abstract void endGroup();

    public int beginTile(Rect area, Rect view, float xstep, float ystep, Matrix ctm, int id) {
        return 0;
    }

    public abstract void endTile();

    public void beginLayer(String layerName) {}

    public abstract void endLayer();

    public void beginStructure(String standardRole, String rawRole, int index) {}

    public void endStructure() {}

    public void setDefaultColorSpaces(DefaultColorSpaces defaultColorSpaces) {}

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
