package org.rupdf;

import java.util.List;
import java.util.Map;

/**
 * Positioned text runs ready to be filled or stroked on a {@link Device}.
 */
public class Text extends NativeHandle {
    public Text() {
        super(NativeBridge.textNew());
    }

    Text(long handle) {
        super(handle);
    }

    /** Appends a Unicode string laid out with {@code font} and text matrix {@code trm}. */
    public void showString(Font font, Matrix trm, String str, boolean wmode) {
        Matrix m = trm != null ? trm : Matrix.Identity();
        NativeBridge.textShowString(
                requireHandle(),
                font.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                str,
                wmode ? 1 : 0);
    }

    public void showString(Font font, Matrix trm, String str) {
        showString(font, trm, str, false);
    }

    public Rect getBounds(StrokeState stroke, Matrix ctm) {
        Rect r = Rect.fromArray(NativeBridge.textBounds(requireHandle()));
        return ctm != null ? r.transform(ctm) : r;
    }

    public Rect getBounds() {
        return getBounds(null, null);
    }

    /** Iterates over all positioned glyphs in this {@code Text} object. */
    public void walk(TextWalker walker) {
        List<Object> glyphs = JsonMini.asArray(JsonMini.parse(NativeBridge.textWalkJson(requireHandle())));
        for (Object item : glyphs) {
            Map<String, Object> obj = JsonMini.asObject(item);
            String fontName = JsonMini.asStringOrEmpty(obj.get("font_name"));
            float[] m = JsonMini.asFloatArray(obj.get("matrix"));
            Matrix trm = m.length >= 6
                    ? new Matrix(m[0], m[1], m[2], m[3], m[4], m[5])
                    : Matrix.Identity();
            int glyph = JsonMini.asInt(obj.get("glyph"), -1);
            int unicode = JsonMini.asInt(obj.get("unicode"), 0);
            boolean wmode = JsonMini.asInt(obj.get("wmode"), 0) != 0;
            walker.showGlyph(fontName, trm, glyph, unicode, wmode);
        }
    }
}
