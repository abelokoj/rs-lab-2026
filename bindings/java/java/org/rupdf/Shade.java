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

    /** Returns the shading bounding box in user space. */
    public Rect getBounds() {
        return Rect.fromArray(NativeBridge.shadeBounds(requireHandle()));
    }
}
