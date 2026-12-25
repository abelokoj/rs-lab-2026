package org.rupdf;

/**
 * Visitor callback interface for iterating over positioned glyphs in a {@link Text} object.
 */
public interface TextWalker {
    void showGlyph(
            String fontName,
            Matrix trm,
            int glyph,
            int unicode,
            boolean wmode);
}
