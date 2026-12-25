package org.rupdf;

import java.util.Arrays;

/**
 * Default text appearance parameters ({@code /DA}: font name, size, color) for free-text
 * annotations and interactive form fields.
 */
public class DefaultAppearance {
    public String font;
    public float size;
    public float[] color;

    public DefaultAppearance(String font, float size, float[] color) {
        this.font = font != null ? font : "Helv";
        this.size = size;
        this.color = color != null ? color.clone() : new float[] {0.0f};
    }

    public DefaultAppearance() {
        this("Helv", 12.0f, new float[] {0.0f});
    }

    @Override
    public String toString() {
        return "DefaultAppearance(font=" + font + ", size=" + size + ", color=" + Arrays.toString(color) + ")";
    }
}
