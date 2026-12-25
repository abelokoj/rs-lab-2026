package org.rupdf;

/**
 * Visitor callback interface for walking the structured text hierarchy of a {@link StructuredText}
 * page (blocks, lines, characters, images, and logical structure nodes).
 */
public interface StructuredTextWalker {
    default void onImageBlock(Rect bbox) {}

    default void beginTextBlock(Rect bbox) {}

    default void endTextBlock() {}

    default void beginLine(Rect bbox, int wmode, Point dir) {}

    default void endLine() {}

    void onChar(int c, Point origin, String fontName, float size, Quad quad, int argb, int bidi);

    default void beginStructure(String name, Rect bbox) {}

    default void endStructure() {}
}
