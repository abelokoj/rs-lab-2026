package org.rupdf;

import java.util.Map;

/**
 * Loaded font face (TrueType, OpenType, CFF, Type 1, WOFF, WOFF2, or Standard 14).
 */
public class Font extends NativeHandle {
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

    @Override
    public String toString() {
        return "Font(" + getName() + ")";
    }
}
