package org.rupdf;

/**
 * Spot-color separation descriptor and native separations registry entry.
 */
public class Separation extends NativeHandle {
    public static final int COMPOSITE = 0;
    public static final int SPOT = 1;
    public static final int DISABLED = 2;

    public final String name;
    public final int rgba;
    public final int cmyk;

    public Separation(String name, int rgba, int cmyk) {
        super(NativeBridge.separationsNew());
        this.name = name;
        this.rgba = rgba;
        this.cmyk = cmyk;
        float r = ((rgba >>> 16) & 0xFF) / 255.0f;
        float g = ((rgba >>> 8) & 0xFF) / 255.0f;
        float b = (rgba & 0xFF) / 255.0f;
        NativeBridge.separationsAdd(requireHandle(), name, r, g, b, SPOT);
    }

    /** Registers an additional spot ink with RGB fallback and separation behavior. */
    public void addSeparation(String inkName, float r, float g, float b, int behavior) {
        NativeBridge.separationsAdd(requireHandle(), inkName, r, g, b, behavior);
    }
}
