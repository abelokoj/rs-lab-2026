package org.rupdf;

import java.util.Map;

/**
 * Loaded font face (TrueType, OpenType, CFF, Type 1, WOFF, WOFF2, or Standard 14).
 */
public class Font extends NativeHandle {
    public static final int LATIN = 0;
    public static final int GREEK = 1;
    public static final int CYRILLIC = 2;

    public static final int ADOBE_CNS = 0;
    public static final int ADOBE_GB = 1;
    public static final int ADOBE_JAPAN = 2;
    public static final int ADOBE_KOREA = 3;

    public Font(String nameOrPath, int index) {
        super(NativeBridge.fontNew(nameOrPath, index));
    }

    public Font(String nameOrPath) {
        this(nameOrPath, 0);
    }

    public Font(byte[] data, int index) {
        super(NativeBridge.fontFromBytes(data, index));
    }

    public Font(byte[] data) {
        this(data, 0);
    }

    public Font(Buffer buffer, int index) {
        this(buffer.getBytes(), index);
    }

    public Font(Buffer buffer) {
        this(buffer, 0);
    }

    Font(long handle) {
        super(handle);
    }

    private Map<String, Object> info() {
        return JsonMini.asObject(JsonMini.parse(NativeBridge.fontInfoJson(requireHandle())));
    }

    public String getName() {
        return JsonMini.asStringOrEmpty(info().get("name"));
    }

    public boolean isBold() {
        return JsonMini.asBoolean(info().get("bold"), false);
    }

    public boolean isItalic() {
        return JsonMini.asBoolean(info().get("italic"), false);
    }

    public boolean isSerif() {
        return JsonMini.asBoolean(info().get("serif"), false);
    }

    public boolean isMonospace() {
        return JsonMini.asBoolean(info().get("monospace"), false);
    }

    public float getAscent() {
        return JsonMini.asFloat(info().get("ascent"), 0.0f);
    }

    public float getDescent() {
        return JsonMini.asFloat(info().get("descent"), 0.0f);
    }

    public int getGlyphCount() {
        return JsonMini.asInt(info().get("glyph_count"), 0);
    }

    public Rect getBBox() {
        return JsonMini.asRect(info().get("bbox"));
    }

    public int encodeCharacter(int unicode) {
        return NativeBridge.fontEncodeCharacter(requireHandle(), unicode);
    }

    public float advanceGlyph(int glyph, boolean wmode) {
        return NativeBridge.fontAdvanceGlyph(requireHandle(), glyph, wmode ? 1 : 0);
    }

    public float advanceGlyph(int glyph) {
        return advanceGlyph(glyph, false);
    }

    public Rect getGlyphBBox(int glyph) {
        return Rect.fromArray(NativeBridge.fontGlyphBBox(requireHandle(), glyph));
    }

    /** Extracts the vector outline {@link Path} of {@code glyph} in em space (1.0 = font size). */
    public Path getGlyphOutline(int glyph) {
        return new Path(NativeBridge.fontGlyphOutline(requireHandle(), glyph));
    }

    /** Shapes {@code text} using this font's OpenType tables and returns positioned glyph IDs. */
    public int[] shapeGlyphs(String text) {
        return NativeBridge.fontShapeGlyphs(requireHandle(), text != null ? text : "");
    }

    /** Measures the horizontal advance width in points of {@code text} at {@code fontSize}. */
    public float measureString(String text, float fontSize) {
        if (text == null || text.isEmpty()) {
            return 0.0f;
        }
        int[] glyphs = shapeGlyphs(text);
        float sum = 0.0f;
        for (int gid : glyphs) {
            sum += advanceGlyph(gid, false);
        }
        return sum * fontSize;
    }

    @Override
    public String toString() {
        return "Font(" + getName() + ")";
    }
}
