package org.rupdf;

import java.time.Instant;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

/**
 * Interactive PDF annotation (all 28 PDF 2.0 subtypes including Text, Link, FreeText, Line,
 * Square, Circle, Polygon, PolyLine, Highlight, Underline, Squiggly, StrikeOut, Redact, Stamp,
 * Caret, Ink, Popup, FileAttachment, Sound, RichMedia, Watermark, and Widget).
 */
public class PDFAnnotation extends NativeHandle {
    public static final int TYPE_TEXT = 0;
    public static final int TYPE_LINK = 1;
    public static final int TYPE_FREE_TEXT = 2;
    public static final int TYPE_LINE = 3;
    public static final int TYPE_SQUARE = 4;
    public static final int TYPE_CIRCLE = 5;
    public static final int TYPE_POLYGON = 6;
    public static final int TYPE_POLY_LINE = 7;
    public static final int TYPE_HIGHLIGHT = 8;
    public static final int TYPE_UNDERLINE = 9;
    public static final int TYPE_SQUIGGLY = 10;
    public static final int TYPE_STRIKE_OUT = 11;
    public static final int TYPE_REDACT = 12;
    public static final int TYPE_STAMP = 13;
    public static final int TYPE_CARET = 14;
    public static final int TYPE_INK = 15;
    public static final int TYPE_POPUP = 16;
    public static final int TYPE_FILE_ATTACHMENT = 17;
    public static final int TYPE_SOUND = 18;
    public static final int TYPE_MOVIE = 19;
    public static final int TYPE_RICH_MEDIA = 20;
    public static final int TYPE_WIDGET = 21;
    public static final int TYPE_SCREEN = 22;
    public static final int TYPE_PRINTER_MARK = 23;
    public static final int TYPE_TRAP_NET = 24;
    public static final int TYPE_WATERMARK = 25;
    public static final int TYPE_3D = 26;
    public static final int TYPE_PROJECTION = 27;
    public static final int TYPE_UNKNOWN = -1;

    public static final int IS_INVISIBLE = 1;
    public static final int IS_HIDDEN = 1 << 1;
    public static final int IS_PRINT = 1 << 2;
    public static final int IS_NO_ZOOM = 1 << 3;
    public static final int IS_NO_ROTATE = 1 << 4;
    public static final int IS_NO_VIEW = 1 << 5;
    public static final int IS_READ_ONLY = 1 << 6;
    public static final int IS_LOCKED = 1 << 7;
    public static final int IS_TOGGLE_NO_VIEW = 1 << 8;
    public static final int IS_LOCKED_CONTENTS = 1 << 9;

    public static final int LINE_ENDING_NONE = 0;
    public static final int LINE_ENDING_SQUARE = 1;
    public static final int LINE_ENDING_CIRCLE = 2;
    public static final int LINE_ENDING_DIAMOND = 3;
    public static final int LINE_ENDING_OPEN_ARROW = 4;
    public static final int LINE_ENDING_CLOSED_ARROW = 5;
    public static final int LINE_ENDING_BUTT = 6;
    public static final int LINE_ENDING_R_OPEN_ARROW = 7;
    public static final int LINE_ENDING_R_CLOSED_ARROW = 8;
    public static final int LINE_ENDING_SLASH = 9;

    public static final int QUADDING_LEFT = 0;
    public static final int QUADDING_CENTER = 1;
    public static final int QUADDING_RIGHT = 2;

    PDFAnnotation(long handle) {
        super(handle);
    }

    static String typeName(int typeCode) {
        return switch (typeCode) {
            case TYPE_TEXT -> "Text";
            case TYPE_LINK -> "Link";
            case TYPE_FREE_TEXT -> "FreeText";
            case TYPE_LINE -> "Line";
            case TYPE_SQUARE -> "Square";
            case TYPE_CIRCLE -> "Circle";
            case TYPE_POLYGON -> "Polygon";
            case TYPE_POLY_LINE -> "PolyLine";
            case TYPE_HIGHLIGHT -> "Highlight";
            case TYPE_UNDERLINE -> "Underline";
            case TYPE_SQUIGGLY -> "Squiggly";
            case TYPE_STRIKE_OUT -> "StrikeOut";
            case TYPE_REDACT -> "Redact";
            case TYPE_STAMP -> "Stamp";
            case TYPE_CARET -> "Caret";
            case TYPE_INK -> "Ink";
            case TYPE_POPUP -> "Popup";
            case TYPE_FILE_ATTACHMENT -> "FileAttachment";
            case TYPE_SOUND -> "Sound";
            case TYPE_MOVIE -> "Movie";
            case TYPE_RICH_MEDIA -> "RichMedia";
            case TYPE_WIDGET -> "Widget";
            case TYPE_SCREEN -> "Screen";
            case TYPE_PRINTER_MARK -> "PrinterMark";
            case TYPE_TRAP_NET -> "TrapNet";
            case TYPE_WATERMARK -> "Watermark";
            case TYPE_3D -> "3D";
            case TYPE_PROJECTION -> "Projection";
            default -> throw new IllegalArgumentException("Unknown annotation type code: " + typeCode);
        };
    }

    static int typeCode(String subtype) {
        if (subtype == null) return TYPE_UNKNOWN;
        return switch (subtype) {
            case "Text" -> TYPE_TEXT;
            case "Link" -> TYPE_LINK;
            case "FreeText" -> TYPE_FREE_TEXT;
            case "Line" -> TYPE_LINE;
            case "Square" -> TYPE_SQUARE;
            case "Circle" -> TYPE_CIRCLE;
            case "Polygon" -> TYPE_POLYGON;
            case "PolyLine" -> TYPE_POLY_LINE;
            case "Highlight" -> TYPE_HIGHLIGHT;
            case "Underline" -> TYPE_UNDERLINE;
            case "Squiggly" -> TYPE_SQUIGGLY;
            case "StrikeOut" -> TYPE_STRIKE_OUT;
            case "Redact" -> TYPE_REDACT;
            case "Stamp" -> TYPE_STAMP;
            case "Caret" -> TYPE_CARET;
            case "Ink" -> TYPE_INK;
            case "Popup" -> TYPE_POPUP;
            case "FileAttachment" -> TYPE_FILE_ATTACHMENT;
            case "Sound" -> TYPE_SOUND;
            case "Movie" -> TYPE_MOVIE;
            case "RichMedia" -> TYPE_RICH_MEDIA;
            case "Widget" -> TYPE_WIDGET;
            case "Screen" -> TYPE_SCREEN;
            case "PrinterMark" -> TYPE_PRINTER_MARK;
            case "TrapNet" -> TYPE_TRAP_NET;
            case "Watermark" -> TYPE_WATERMARK;
            case "3D" -> TYPE_3D;
            case "Projection" -> TYPE_PROJECTION;
            default -> TYPE_UNKNOWN;
        };
    }

    protected Map<String, Object> info() {
        return JsonMini.asObject(JsonMini.parse(NativeBridge.pdfAnnotFullJson(requireHandle())));
    }

    /** Returns the underlying annotation dictionary {@link PDFObject}. */
    public PDFObject getObject() {
        return new PDFObject(NativeBridge.pdfAnnotGetObject(requireHandle(), 0));
    }

    public int getType() {
        return typeCode(getSubtype());
    }

    public String getSubtype() {
        return JsonMini.asStringOrEmpty(info().get("subtype"));
    }

    public boolean isWidget() {
        return JsonMini.asBoolean(info().get("is_widget"), false);
    }

    public int getFlags() {
        return JsonMini.asInt(info().get("flags"), 0);
    }

    public void setFlags(int flags) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 0, flags, 0.0f);
    }

    public Rect getRect() {
        return JsonMini.asRect(info().get("rect"));
    }

    public void setRect(Rect rect) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 0, rect.toArray());
    }

    public Rect getBounds() {
        return JsonMini.asRect(info().get("bounds"));
    }

    public String getContents() {
        return JsonMini.asStringOrEmpty(info().get("contents"));
    }

    public void setContents(String contents) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 0, contents);
    }

    public String getAuthor() {
        return JsonMini.asString(info().get("author"));
    }

    public void setAuthor(String author) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 1, author);
    }

    public String getSubject() {
        return JsonMini.asString(info().get("subject"));
    }

    public void setSubject(String subject) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 11, subject);
    }

    public String getName() {
        return JsonMini.asString(info().get("name"));
    }

    public void setName(String name) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 12, name);
    }

    public String getModificationDate() {
        return JsonMini.asString(info().get("mod_date"));
    }

    public void setModificationDate(String pdfDate) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 2, pdfDate);
    }

    public void setModificationDate(long epochMillis) {
        ZonedDateTime zdt = Instant.ofEpochMilli(epochMillis).atZone(ZoneOffset.UTC);
        String formatted = String.format(
                "D:%04d%02d%02d%02d%02d%02dZ",
                zdt.getYear(), zdt.getMonthValue(), zdt.getDayOfMonth(),
                zdt.getHour(), zdt.getMinute(), zdt.getSecond());
        setModificationDate(formatted);
    }

    public String getCreationDate() {
        return JsonMini.asString(info().get("creation_date"));
    }

    public void setCreationDate(String pdfDate) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 3, pdfDate);
    }

    // --- Colors, opacity, blend mode ---

    public boolean hasColor() {
        return JsonMini.asBoolean(info().get("has_color"), false);
    }

    public float[] getColor() {
        return JsonMini.asFloatArray(info().get("color"));
    }

    public void setColor(float[] color) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 1, color != null ? color : new float[0]);
    }

    public void clearColor() {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 1, new float[0]);
    }

    public boolean hasInteriorColor() {
        return JsonMini.asBoolean(info().get("has_interior_color"), false);
    }

    public float[] getInteriorColor() {
        return JsonMini.asFloatArray(info().get("interior_color"));
    }

    public void setInteriorColor(float[] color) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 2, color != null ? color : new float[0]);
    }

    public void clearInteriorColor() {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 7, 0, 0.0f);
    }

    public float getOpacity() {
        return JsonMini.asFloat(info().get("opacity"), 1.0f);
    }

    public void setOpacity(float opacity) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 1, 0, opacity);
    }

    public String getBlendMode() {
        return JsonMini.asStringOrEmpty(info().get("blend_mode"));
    }

    public void setBlendMode(String blendMode) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 4, blendMode);
    }

    // --- Borders & dash patterns ---

    public float getBorder() {
        return getBorderWidth();
    }

    public void setBorder(float width) {
        setBorderWidth(width);
    }

    public void setBorder(float width, float[] dashPattern) {
        int dashLen = dashPattern != null ? dashPattern.length : 0;
        float[] packed = new float[1 + dashLen];
        packed[0] = width;
        if (dashLen > 0) {
            System.arraycopy(dashPattern, 0, packed, 1, dashLen);
        }
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 8, packed);
    }

    public float getBorderWidth() {
        return JsonMini.asFloat(info().get("border_width"), 1.0f);
    }

    public void setBorderWidth(float width) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 2, 0, width);
    }

    public String getBorderStyle() {
        return JsonMini.asStringOrEmpty(info().get("border_style"));
    }

    public void setBorderStyle(String style) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 5, style);
    }

    public String getBorderEffect() {
        return JsonMini.asStringOrEmpty(info().get("border_effect"));
    }

    public void setBorderEffect(String effect) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 6, effect);
    }

    public float getBorderEffectIntensity() {
        return JsonMini.asFloat(info().get("border_effect_intensity"), 0.0f);
    }

    public void setBorderEffectIntensity(float intensity) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 3, 0, intensity);
    }

    public float[] getLineDashPattern() {
        return JsonMini.asFloatArray(info().get("dash_pattern"));
    }

    public void setLineDashPattern(float[] dashes) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 3, dashes != null ? dashes : new float[0]);
    }

    public void clearLineDashPattern() {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 8, 0, 0.0f);
    }

    public void addLineDash(float dashLength) {
        float[] cur = getLineDashPattern();
        float[] next = Arrays.copyOf(cur, cur.length + 1);
        next[cur.length] = dashLength;
        setLineDashPattern(next);
    }

    // --- Line & line endings ---

    public boolean hasLine() {
        return JsonMini.asBoolean(info().get("has_line"), false);
    }

    public Point[] getLine() {
        float[] l = JsonMini.asFloatArray(info().get("line"));
        if (l.length < 4) {
            return new Point[] {new Point(0, 0), new Point(0, 0)};
        }
        return new Point[] {new Point(l[0], l[1]), new Point(l[2], l[3])};
    }

    public void setLine(Point start, Point end) {
        setLine(start.x, start.y, end.x, end.y);
    }

    public void setLine(float x0, float y0, float x1, float y1) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 4, new float[] {x0, y0, x1, y1});
    }

    public boolean hasLineEndingStyles() {
        return JsonMini.asBoolean(info().get("has_line_endings"), false);
    }

    public String[] getLineEndingStyles() {
        List<Object> arr = JsonMini.asArray(info().get("line_endings"));
        String start = !arr.isEmpty() ? JsonMini.asStringOrEmpty(arr.get(0)) : "None";
        String end = arr.size() > 1 ? JsonMini.asStringOrEmpty(arr.get(1)) : "None";
        return new String[] {start, end};
    }

    public void setLineEndingStyles(String startStyle, String endStyle) {
        NativeBridge.pdfAnnotSetLineEndings(requireHandle(), startStyle, endStyle);
    }

    public void setLineEndingStyles(int startStyle, int endStyle) {
        NativeBridge.pdfAnnotSetLineEndings(
                requireHandle(), Integer.toString(startStyle), Integer.toString(endStyle));
    }

    // --- Polygon / PolyLine vertices ---

    public boolean hasVertices() {
        return JsonMini.asBoolean(info().get("has_vertices"), false);
    }

    public Point[] getVertices() {
        float[] flat = JsonMini.asFloatArray(info().get("vertices"));
        int count = flat.length / 2;
        Point[] out = new Point[count];
        for (int i = 0; i < count; i++) {
            out[i] = new Point(flat[i * 2], flat[i * 2 + 1]);
        }
        return out;
    }

    public int getVertexCount() {
        return getVertices().length;
    }

    public Point getVertex(int index) {
        Point[] pts = getVertices();
        if (index < 0 || index >= pts.length) {
            throw new IndexOutOfBoundsException("Vertex index " + index + " out of bounds (" + pts.length + ")");
        }
        return pts[index];
    }

    public void setVertices(Point[] vertices) {
        if (vertices == null || vertices.length == 0) {
            clearVertices();
            return;
        }
        float[] flat = new float[vertices.length * 2];
        for (int i = 0; i < vertices.length; i++) {
            flat[i * 2] = vertices[i].x;
            flat[i * 2 + 1] = vertices[i].y;
        }
        setVertices(flat);
    }

    public void setVertices(float[] flatCoords) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 5, flatCoords != null ? flatCoords : new float[0]);
    }

    public void setVertex(int index, Point vertex) {
        setVertex(index, vertex.x, vertex.y);
    }

    public void setVertex(int index, float x, float y) {
        Point[] pts = getVertices();
        if (index < 0 || index >= pts.length) {
            throw new IndexOutOfBoundsException("Vertex index " + index + " out of bounds (" + pts.length + ")");
        }
        pts[index] = new Point(x, y);
        setVertices(pts);
    }

    public void clearVertices() {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 9, 0, 0.0f);
    }

    public void addVertex(Point vertex) {
        addVertex(vertex.x, vertex.y);
    }

    public void addVertex(float x, float y) {
        Point[] cur = getVertices();
        Point[] next = Arrays.copyOf(cur, cur.length + 1);
        next[cur.length] = new Point(x, y);
        setVertices(next);
    }

    // --- QuadPoints (Highlight, Underline, Squiggly, StrikeOut, Link, Redact) ---

    public boolean hasQuadPoints() {
        return JsonMini.asBoolean(info().get("has_quad_points"), false);
    }

    public Quad[] getQuadPoints() {
        List<Object> arr = JsonMini.asArray(info().get("quad_points"));
        Quad[] out = new Quad[arr.size()];
        for (int i = 0; i < arr.size(); i++) {
            out[i] = JsonMini.asQuad(arr.get(i));
        }
        return out;
    }

    public int getQuadPointCount() {
        return getQuadPoints().length;
    }

    public Quad getQuadPoint(int index) {
        Quad[] quads = getQuadPoints();
        if (index < 0 || index >= quads.length) {
            throw new IndexOutOfBoundsException("QuadPoint index " + index + " out of bounds (" + quads.length + ")");
        }
        return quads[index];
    }

    public void setQuadPoints(Quad[] quads) {
        if (quads == null || quads.length == 0) {
            clearQuadPoints();
            return;
        }
        float[] flat = new float[quads.length * 8];
        for (int i = 0; i < quads.length; i++) {
            Quad q = quads[i];
            int base = i * 8;
            flat[base] = q.ul_x;
            flat[base + 1] = q.ul_y;
            flat[base + 2] = q.ur_x;
            flat[base + 3] = q.ur_y;
            flat[base + 4] = q.ll_x;
            flat[base + 5] = q.ll_y;
            flat[base + 6] = q.lr_x;
            flat[base + 7] = q.lr_y;
        }
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 6, flat);
    }

    public void clearQuadPoints() {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 10, 0, 0.0f);
    }

    public void addQuadPoint(Quad quad) {
        Quad[] cur = getQuadPoints();
        Quad[] next = Arrays.copyOf(cur, cur.length + 1);
        next[cur.length] = quad;
        setQuadPoints(next);
    }

    // --- InkList (freehand multi-stroke Ink annotations) ---

    public boolean hasInkList() {
        return JsonMini.asBoolean(info().get("has_ink_list"), false);
    }

    public Point[][] getInkList() {
        List<Object> strokesRaw = JsonMini.asArray(info().get("ink_list"));
        Point[][] out = new Point[strokesRaw.size()][];
        for (int s = 0; s < strokesRaw.size(); s++) {
            float[] coords = JsonMini.asFloatArray(strokesRaw.get(s));
            int n = coords.length / 2;
            Point[] pts = new Point[n];
            for (int i = 0; i < n; i++) {
                pts[i] = new Point(coords[i * 2], coords[i * 2 + 1]);
            }
            out[s] = pts;
        }
        return out;
    }

    public void setInkList(Point[][] strokes) {
        if (strokes == null || strokes.length == 0) {
            clearInkList();
            return;
        }
        int[] counts = new int[strokes.length];
        int totalPts = 0;
        for (int s = 0; s < strokes.length; s++) {
            int n = strokes[s] != null ? strokes[s].length : 0;
            counts[s] = n;
            totalPts += n;
        }
        float[] flat = new float[totalPts * 2];
        int cursor = 0;
        for (Point[] stroke : strokes) {
            if (stroke == null) continue;
            for (Point p : stroke) {
                flat[cursor++] = p.x;
                flat[cursor++] = p.y;
            }
        }
        NativeBridge.pdfAnnotSetInkList(requireHandle(), counts, flat);
    }

    public void setInkList(float[][] strokes) {
        if (strokes == null || strokes.length == 0) {
            clearInkList();
            return;
        }
        Point[][] pts = new Point[strokes.length][];
        for (int s = 0; s < strokes.length; s++) {
            float[] row = strokes[s];
            int n = row != null ? row.length / 2 : 0;
            pts[s] = new Point[n];
            for (int i = 0; i < n; i++) {
                pts[s][i] = new Point(row[i * 2], row[i * 2 + 1]);
            }
        }
        setInkList(pts);
    }

    public void clearInkList() {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 11, 0, 0.0f);
    }

    public void addInkList(Point[] stroke) {
        Point[][] cur = getInkList();
        Point[][] next = Arrays.copyOf(cur, cur.length + 1);
        next[cur.length] = stroke != null ? stroke : new Point[0];
        setInkList(next);
    }

    private final List<Point> pendingInkStroke = new ArrayList<>();

    public void addInkListStroke() {
        if (!pendingInkStroke.isEmpty()) {
            addInkList(pendingInkStroke.toArray(new Point[0]));
            pendingInkStroke.clear();
        }
    }

    public void addInkListStrokeVertex(Point vertex) {
        addInkListStrokeVertex(vertex.x, vertex.y);
    }

    public void addInkListStrokeVertex(float x, float y) {
        Point[][] cur = getInkList();
        if (cur.length == 0 && pendingInkStroke.isEmpty()) {
            setInkList(new Point[][] {{new Point(x, y)}});
            return;
        }
        if (!pendingInkStroke.isEmpty()) {
            pendingInkStroke.add(new Point(x, y));
            return;
        }
        Point[] last = cur[cur.length - 1];
        Point[] extended = Arrays.copyOf(last, last.length + 1);
        extended[last.length] = new Point(x, y);
        cur[cur.length - 1] = extended;
        setInkList(cur);
    }

    // --- Icon, open state, popup, alignment, default appearance, language ---

    public boolean hasIcon() {
        return JsonMini.asBoolean(info().get("has_icon"), false);
    }

    public String getIcon() {
        return JsonMini.asString(info().get("icon"));
    }

    public void setIcon(String iconName) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 7, iconName);
    }

    public boolean hasOpen() {
        return JsonMini.asBoolean(info().get("has_open"), false);
    }

    public boolean getIsOpen() {
        return JsonMini.asBoolean(info().get("is_open"), false);
    }

    public void setIsOpen(boolean open) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 4, open ? 1 : 0, 0.0f);
    }

    public boolean hasPopup() {
        return JsonMini.asBoolean(info().get("has_popup"), false);
    }

    /** Returns the popup rectangle if a popup window is attached, or {@code null} if none. */
    public Rect getPopup() {
        try (PDFAnnotation popup = getPopupAnnotation()) {
            return popup != null ? popup.getRect() : null;
        }
    }

    /** Returns the attached popup {@link PDFAnnotation}, or {@code null} if none. */
    public PDFAnnotation getPopupAnnotation() {
        long h = NativeBridge.pdfAnnotGetObject(requireHandle(), 1);
        return h != 0L ? new PDFAnnotation(h) : null;
    }

    public void setPopup(Rect rect) {
        NativeBridge.pdfAnnotSetFloatsProp(requireHandle(), 7, rect.toArray());
    }

    public int getQuadding() {
        return JsonMini.asInt(info().get("quadding"), QUADDING_LEFT);
    }

    public void setQuadding(int quadding) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 5, quadding, 0.0f);
    }

    public String getDefaultAppearance() {
        return JsonMini.asStringOrEmpty(info().get("default_appearance"));
    }

    public void setDefaultAppearance(String da) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 8, da);
    }

    public void setDefaultAppearance(String fontName, float fontSize, float[] color) {
        StringBuilder sb = new StringBuilder();
        sb.append('/').append(fontName != null && !fontName.isEmpty() ? fontName : "Helv");
        sb.append(' ').append(fontSize).append(" Tf");
        if (color != null) {
            if (color.length == 1) {
                sb.append(' ').append(color[0]).append(" g");
            } else if (color.length == 3) {
                sb.append(' ').append(color[0]).append(' ').append(color[1]).append(' ').append(color[2]).append(" rg");
            } else if (color.length == 4) {
                sb.append(' ').append(color[0]).append(' ').append(color[1])
                  .append(' ').append(color[2]).append(' ').append(color[3]).append(" k");
            }
        }
        setDefaultAppearance(sb.toString());
    }

    public String getLanguage() {
        return JsonMini.asString(info().get("language"));
    }

    public void setLanguage(String language) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 9, language);
    }

    // --- Link, filespec, redaction overlay ---

    public String getLink() {
        return JsonMini.asString(info().get("link_uri"));
    }

    public void setLink(String uri) {
        NativeBridge.pdfAnnotSetLinkDest(requireHandle(), uri, -1, Float.NaN, Float.NaN, Float.NaN);
    }

    public void setLink(LinkDestination destination) {
        if (destination == null) {
            NativeBridge.pdfAnnotSetLinkDest(requireHandle(), null, -1, Float.NaN, Float.NaN, Float.NaN);
        } else if (destination.isExternal()) {
            setLink(destination.getUri());
        } else {
            NativeBridge.pdfAnnotSetLinkDest(
                    requireHandle(),
                    null,
                    destination.getPage(),
                    destination.getX(),
                    destination.getY(),
                    destination.getZoom());
        }
    }

    /** Returns the {@code /FS} filespec dictionary {@link PDFObject}, or {@code null} if absent. */
    public PDFObject getFilespec() {
        long h = NativeBridge.pdfAnnotGetObject(requireHandle(), 2);
        return h != 0L ? new PDFObject(h) : null;
    }

    public void setFilespec(PDFFilespecParams params, byte[] data) {
        setFilespec(params.filename, data, params.mimeType);
    }

    public void setFilespec(String filename, byte[] data, String mimeType) {
        NativeBridge.pdfAnnotSetFilespec(requireHandle(), filename, data, mimeType);
    }

    public byte[] extractFilespec() {
        return NativeBridge.pdfAnnotExtractFilespec(requireHandle());
    }

    public String getOverlayText() {
        return JsonMini.asString(info().get("overlay_text"));
    }

    public void setOverlayText(String overlayText) {
        NativeBridge.pdfAnnotSetStringProp(requireHandle(), 10, overlayText);
    }

    public boolean getOverlayTextRepeat() {
        return JsonMini.asBoolean(info().get("overlay_repeat"), false);
    }

    public void setOverlayTextRepeat(boolean repeat) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 6, repeat ? 1 : 0, 0.0f);
    }

    public void setRotation(float degrees) {
        NativeBridge.pdfAnnotSetNumProp(requireHandle(), 12, 0, degrees);
    }

    // --- Geometric transforms, interactive events, redaction, rendering ---

    public void transform(Matrix matrix) {
        Matrix m = matrix != null ? matrix : Matrix.Identity();
        NativeBridge.pdfAnnotTransform(requireHandle(), m.a, m.b, m.c, m.d, m.e, m.f);
    }

    public boolean eventEnter() {
        return NativeBridge.pdfAnnotTriggerEvent(requireHandle(), 0);
    }

    public boolean eventExit() {
        return NativeBridge.pdfAnnotTriggerEvent(requireHandle(), 1);
    }

    public boolean eventDown() {
        return NativeBridge.pdfAnnotTriggerEvent(requireHandle(), 2);
    }

    public boolean eventUp() {
        return NativeBridge.pdfAnnotTriggerEvent(requireHandle(), 3);
    }

    public boolean eventFocus() {
        return NativeBridge.pdfAnnotTriggerEvent(requireHandle(), 4);
    }

    public boolean eventBlur() {
        return NativeBridge.pdfAnnotTriggerEvent(requireHandle(), 5);
    }

    /** Applies this {@code /Redact} annotation permanently (with black overlay box by default). */
    public void applyRedaction() {
        applyRedaction(true);
    }

    /** Applies this {@code /Redact} annotation permanently. */
    public void applyRedaction(boolean blackBox) {
        NativeBridge.pdfAnnotApplyRedaction(requireHandle(), blackBox);
    }

    /** Regenerates the annotation's PDF appearance stream and returns {@code true} if changed. */
    public boolean update() {
        if (!pendingInkStroke.isEmpty()) {
            addInkListStroke();
        }
        return NativeBridge.pdfAnnotUpdateAppearance(requireHandle());
    }

    public DisplayList toDisplayList() {
        return new DisplayList(NativeBridge.pdfAnnotToDisplayList(requireHandle()));
    }

    public Pixmap toPixmap(Matrix ctm, ColorSpace cs, boolean alpha) {
        try (DisplayList dl = toDisplayList()) {
            return dl.toPixmap(ctm, cs, alpha);
        }
    }

    public void run(Device dev, Matrix ctm, Cookie cookie) {
        try (DisplayList dl = toDisplayList()) {
            dl.run(dev, ctm, cookie);
        }
    }
}
