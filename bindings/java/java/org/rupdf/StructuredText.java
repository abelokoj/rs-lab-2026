package org.rupdf;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * Extracted reading-order structured text page supporting search, selection, highlight quads,
 * block/line/character walking, and multi-format export (plain text, HTML, XHTML, XML, JSON,
 * Markdown, CSV).
 */
public class StructuredText extends NativeHandle {
    public static final int SELECT_CHARS = 0;
    public static final int SELECT_WORDS = 1;
    public static final int SELECT_LINES = 2;
    public static final int SELECT_BLOCKS = 3;

    public static final int FORMAT_TEXT = 0;
    public static final int FORMAT_FLAT_TEXT = 1;
    public static final int FORMAT_HTML = 2;
    public static final int FORMAT_XHTML = 3;
    public static final int FORMAT_XML = 4;
    public static final int FORMAT_JSON = 5;
    public static final int FORMAT_MARKDOWN = 6;
    public static final int FORMAT_CSV = 7;

    StructuredText(long handle) {
        super(handle);
    }

    /** Immutable character node returned by {@link #getBlocks()}. */
    public static final class TextChar {
        public final int c;
        public final Point origin;
        public final Quad quad;
        public final float size;
        public final int argb;
        public final String fontName;
        public final int bidi;

        TextChar(int c, Point origin, Quad quad, float size, int argb, String fontName, int bidi) {
            this.c = c;
            this.origin = origin;
            this.quad = quad;
            this.size = size;
            this.argb = argb;
            this.fontName = fontName;
            this.bidi = bidi;
        }

        public boolean isWhitespace() {
            return Character.isWhitespace(c);
        }
    }

    /** Immutable line node returned by {@link #getBlocks()}. */
    public static final class TextLine {
        public final Rect bbox;
        public final int wmode;
        public final Point direction;
        public final TextChar[] chars;

        TextLine(Rect bbox, int wmode, Point direction, TextChar[] chars) {
            this.bbox = bbox;
            this.wmode = wmode;
            this.direction = direction;
            this.chars = chars;
        }
    }

    /** Immutable block node returned by {@link #getBlocks()}. */
    public static final class TextBlock {
        public static final int TYPE_TEXT = 0;
        public static final int TYPE_IMAGE = 1;
        public static final int TYPE_TABLE = 2;
        public static final int TYPE_STRUCTURE = 3;

        public final int type;
        public final Rect bbox;
        public final TextLine[] lines;
        public final String structureName;
        public final TextBlock[] children;

        TextBlock(int type, Rect bbox, TextLine[] lines, String structureName, TextBlock[] children) {
            this.type = type;
            this.bbox = bbox;
            this.lines = lines;
            this.structureName = structureName;
            this.children = children;
        }
    }

    /** Returns the bounding box of this extracted text page. */
    public Rect getBounds() {
        return Rect.fromArray(NativeBridge.stextBounds(requireHandle()));
    }

    public int getCharCount() {
        return NativeBridge.stextStats(requireHandle())[0];
    }

    public int getWordCount() {
        return NativeBridge.stextStats(requireHandle())[1];
    }

    public int getLineCount() {
        return NativeBridge.stextStats(requireHandle())[2];
    }

    public int getBlockCount() {
        return NativeBridge.stextStats(requireHandle())[3];
    }

    public boolean isEmpty() {
        return getCharCount() == 0;
    }

    public Quad[][] search(String needle) {
        List<Object> groups = JsonMini.asArray(JsonMini.parse(NativeBridge.stextSearchJson(requireHandle(), needle)));
        Quad[][] out = new Quad[groups.size()][];
        for (int i = 0; i < groups.size(); i++) {
            List<Object> quads = JsonMini.asArray(groups.get(i));
            out[i] = new Quad[quads.size()];
            for (int j = 0; j < quads.size(); j++) {
                out[i][j] = JsonMini.asQuad(quads.get(j));
            }
        }
        return out;
    }

    public Quad[][] search(String needle, int maxHits) {
        Quad[][] all = search(needle);
        if (maxHits > 0 && all.length > maxHits) {
            return Arrays.copyOf(all, maxHits);
        }
        return all;
    }

    public Quad[] highlight(Point a, Point b) {
        List<Object> list = JsonMini.asArray(JsonMini.parse(
                NativeBridge.stextHighlightJson(requireHandle(), a.x, a.y, b.x, b.y)));
        Quad[] out = new Quad[list.size()];
        for (int i = 0; i < list.size(); i++) {
            out[i] = JsonMini.asQuad(list.get(i));
        }
        return out;
    }

    public String copy(Point a, Point b, int mode) {
        return NativeBridge.stextCopy(requireHandle(), a.x, a.y, b.x, b.y, mode);
    }

    public String copy(Point a, Point b) {
        return copy(a, b, SELECT_CHARS);
    }

    public String copyArea(Rect area) {
        return NativeBridge.stextCopyArea(requireHandle(), area.x0, area.y0, area.x1, area.y1);
    }

    public String asText() {
        return format(FORMAT_TEXT, 0);
    }

    public String asFlatText() {
        return format(FORMAT_FLAT_TEXT, 0);
    }

    public String asHtml() {
        return format(FORMAT_HTML, 0);
    }

    public String asXhtml() {
        return format(FORMAT_XHTML, 0);
    }

    public String asXml() {
        return format(FORMAT_XML, 0);
    }

    public String asJson() {
        return format(FORMAT_JSON, 0);
    }

    public String asMarkdown() {
        return format(FORMAT_MARKDOWN, 0);
    }

    public String asCsv() {
        return format(FORMAT_CSV, 0);
    }

    public String format(int formatCode, int pageNumber) {
        return NativeBridge.stextFormat(requireHandle(), formatCode, pageNumber);
    }

    /** Returns the full parsed block tree for this page. */
    public TextBlock[] getBlocks() {
        List<Object> raw = JsonMini.asArray(JsonMini.parse(NativeBridge.stextWalkJson(requireHandle())));
        return parseBlocks(raw);
    }

    /** Walks every block, line, and character of this page using {@code walker}. */
    public void walk(StructuredTextWalker walker) {
        walkBlocks(getBlocks(), walker);
    }

    private static void walkBlocks(TextBlock[] blocks, StructuredTextWalker walker) {
        for (TextBlock b : blocks) {
            switch (b.type) {
                case TextBlock.TYPE_TEXT -> {
                    walker.beginTextBlock(b.bbox);
                    for (TextLine line : b.lines) {
                        walker.beginLine(line.bbox, line.wmode, line.direction);
                        for (TextChar ch : line.chars) {
                            walker.onChar(ch.c, ch.origin, ch.fontName, ch.size, ch.quad, ch.argb, ch.bidi);
                        }
                        walker.endLine();
                    }
                    walker.endTextBlock();
                }
                case TextBlock.TYPE_IMAGE -> walker.onImageBlock(b.bbox);
                case TextBlock.TYPE_STRUCTURE -> {
                    walker.beginStructure(b.structureName != null ? b.structureName : "", b.bbox);
                    walkBlocks(b.children, walker);
                    walker.endStructure();
                }
                default -> walkBlocks(b.children, walker);
            }
        }
    }

    private static TextBlock[] parseBlocks(List<Object> raw) {
        List<TextBlock> result = new ArrayList<>(raw.size());
        for (Object item : raw) {
            Map<String, Object> m = JsonMini.asObject(item);
            String kind = JsonMini.asStringOrEmpty(m.get("kind"));
            int type = switch (kind) {
                case "text" -> TextBlock.TYPE_TEXT;
                case "image" -> TextBlock.TYPE_IMAGE;
                case "table" -> TextBlock.TYPE_TABLE;
                case "structure" -> TextBlock.TYPE_STRUCTURE;
                default -> TextBlock.TYPE_TEXT;
            };
            Rect bbox = JsonMini.asRect(m.get("bbox"));
            List<Object> rawLines = JsonMini.asArray(m.get("lines"));
            TextLine[] lines = new TextLine[rawLines.size()];
            for (int i = 0; i < rawLines.size(); i++) {
                Map<String, Object> lm = JsonMini.asObject(rawLines.get(i));
                Rect lbbox = JsonMini.asRect(lm.get("bbox"));
                int wmode = JsonMini.asInt(lm.get("wmode"), 0);
                float[] dir = JsonMini.asFloatArray(lm.get("dir"));
                Point dirPt = dir.length >= 2 ? new Point(dir[0], dir[1]) : new Point(1.0f, 0.0f);
                List<Object> rawChars = JsonMini.asArray(lm.get("chars"));
                TextChar[] chars = new TextChar[rawChars.size()];
                for (int j = 0; j < rawChars.size(); j++) {
                    Map<String, Object> cm = JsonMini.asObject(rawChars.get(j));
                    float[] orig = JsonMini.asFloatArray(cm.get("origin"));
                    Point origPt = orig.length >= 2 ? new Point(orig[0], orig[1]) : new Point();
                    chars[j] = new TextChar(
                            JsonMini.asInt(cm.get("c"), 0),
                            origPt,
                            JsonMini.asQuad(cm.get("quad")),
                            JsonMini.asFloat(cm.get("size"), 0.0f),
                            JsonMini.asInt(cm.get("argb"), 0xFF000000),
                            JsonMini.asStringOrEmpty(cm.get("font_name")),
                            JsonMini.asInt(cm.get("bidi"), 0));
                }
                lines[i] = new TextLine(lbbox, wmode, dirPt, chars);
            }
            TextBlock[] children = parseBlocks(JsonMini.asArray(m.get("children")));
            result.add(new TextBlock(type, bbox, lines, JsonMini.asString(m.get("structure_name")), children));
        }
        return result.toArray(new TextBlock[0]);
    }
}
