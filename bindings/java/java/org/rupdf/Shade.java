package org.rupdf;

/**
 * Smooth gradient shading object backed by {@code rupdf_display::Shading}.
 */
public class Shade extends NativeHandle {
    Shade(long handle) {
        super(handle);
    }

    /** Creates an axial (linear) two-stop gradient between {@code (x0, y0)} and {@code (x1, y1)}. */
    public static Shade createAxial(
            ColorSpace cs,
            float x0, float y0,
            float x1, float y1,
            float[] startColor,
            float[] endColor,
            boolean extendStart,
            boolean extendEnd) {
        return new Shade(NativeBridge.shadeNewAxial(
                cs != null ? cs.requireHandle() : 0L,
                x0, y0, x1, y1,
                startColor, endColor, extendStart, extendEnd));
    }

    /** Creates a radial two-stop gradient between circles {@code (x0, y0, r0)} and {@code (x1, y1, r1)}. */
    public static Shade createRadial(
            ColorSpace cs,
            float x0, float y0, float r0,
            float x1, float y1, float r1,
            float[] startColor,
            float[] endColor,
            boolean extendStart,
            boolean extendEnd) {
        return new Shade(NativeBridge.shadeNewRadial(
                cs != null ? cs.requireHandle() : 0L,
                x0, y0, r0, x1, y1, r1,
                startColor, endColor, extendStart, extendEnd));
    }

    /** Returns the shading's color space. */
    public ColorSpace getColorSpace() {
        long h = NativeBridge.shadeColorSpace(requireHandle());
        return h != 0L ? new ColorSpace(h) : null;
    }

    /** Returns the shading bounding box in user space. */
    public Rect getBounds() {
        return Rect.fromArray(NativeBridge.shadeBounds(requireHandle()));
    }
}
