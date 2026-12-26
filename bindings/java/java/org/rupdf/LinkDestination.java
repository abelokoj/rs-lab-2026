package org.rupdf;

import java.util.Map;

/**
 * Resolved target of an internal link, named destination, or document outline entry.
 */
public class LinkDestination {
    public static final int LINK_NONE = 0;
    public static final int LINK_XYZ = 1;
    public static final int LINK_FIT = 2;
    public static final int LINK_FIT_B = 3;
    public static final int LINK_FIT_H = 4;
    public static final int LINK_FIT_BH = 5;
    public static final int LINK_FIT_V = 6;
    public static final int LINK_FIT_BV = 7;
    public static final int LINK_FIT_R = 8;

    public final Location loc;
    public final int type;
    public final float x;
    public final float y;
    public final float w;
    public final float h;
    public final float zoom;
    public final String kind;
    public final String uri;

    public LinkDestination(
            Location loc, int type, float x, float y, float w, float h, float zoom, String kind, String uri) {
        this.loc = loc != null ? loc : new Location(0, -1);
        this.type = type;
        this.x = x;
        this.y = y;
        this.w = w;
        this.h = h;
        this.zoom = zoom;
        this.kind = kind != null ? kind : "internal";
        this.uri = uri;
    }

    public static LinkDestination Fit(int chapter, int page) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT,
                Float.NaN,
                Float.NaN,
                Float.NaN,
                Float.NaN,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination Fit(int page) {
        return Fit(0, page);
    }

    public static LinkDestination FitB(int chapter, int page) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT_B,
                Float.NaN,
                Float.NaN,
                Float.NaN,
                Float.NaN,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination FitB(int page) {
        return FitB(0, page);
    }

    public static LinkDestination FitH(int chapter, int page, float y) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT_H,
                Float.NaN,
                y,
                Float.NaN,
                Float.NaN,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination FitH(int page, float y) {
        return FitH(0, page, y);
    }

    public static LinkDestination FitBH(int chapter, int page, float y) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT_BH,
                Float.NaN,
                y,
                Float.NaN,
                Float.NaN,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination FitBH(int page, float y) {
        return FitBH(0, page, y);
    }

    public static LinkDestination FitV(int chapter, int page, float x) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT_V,
                x,
                Float.NaN,
                Float.NaN,
                Float.NaN,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination FitV(int page, float x) {
        return FitV(0, page, x);
    }

    public static LinkDestination FitBV(int chapter, int page, float x) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT_BV,
                x,
                Float.NaN,
                Float.NaN,
                Float.NaN,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination FitBV(int page, float x) {
        return FitBV(0, page, x);
    }

    public static LinkDestination FitR(int chapter, int page, float x0, float y0, float x1, float y1) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_FIT_R,
                x0,
                y0,
                x1 - x0,
                y1 - y0,
                0.0f,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination FitR(int page, float x0, float y0, float x1, float y1) {
        return FitR(0, page, x0, y0, x1, y1);
    }

    public static LinkDestination XYZ(int chapter, int page, float x, float y, float zoom) {
        return new LinkDestination(
                new Location(chapter, page),
                LINK_XYZ,
                x,
                y,
                Float.NaN,
                Float.NaN,
                zoom,
                "internal",
                "#page=" + (page + 1));
    }

    public static LinkDestination XYZ(int page, float x, float y, float zoom) {
        return XYZ(0, page, x, y, zoom);
    }

    static LinkDestination fromJson(Map<String, Object> m) {
        if (m == null || m.isEmpty()) {
            return null;
        }
        String kind = JsonMini.asStringOrEmpty(m.get("kind"));
        String uri = JsonMini.asString(m.get("uri"));
        int page = JsonMini.asInt(m.get("page"), -1);
        Location loc = page >= 0 ? new Location(0, page) : new Location(0, -1);
        String view = JsonMini.asStringOrEmpty(m.get("view"));
        int type = switch (view) {
            case "xyz" -> LINK_XYZ;
            case "fit" -> LINK_FIT;
            case "fitb" -> LINK_FIT_B;
            case "fith" -> LINK_FIT_H;
            case "fitbh" -> LINK_FIT_BH;
            case "fitv" -> LINK_FIT_V;
            case "fitbv" -> LINK_FIT_BV;
            case "fitr" -> LINK_FIT_R;
            default -> page >= 0 ? LINK_FIT : LINK_NONE;
        };
        float x = JsonMini.asFloat(m.get("x"), Float.NaN);
        float y = JsonMini.asFloat(m.get("y"), Float.NaN);
        float zoom = JsonMini.asFloat(m.get("zoom"), Float.NaN);
        float w = Float.NaN;
        float h = Float.NaN;
        float[] area = JsonMini.asFloatArray(m.get("area"));
        if (area.length >= 4) {
            x = area[0];
            y = area[1];
            w = area[2] - area[0];
            h = area[3] - area[1];
        }
        return new LinkDestination(loc, type, x, y, w, h, zoom, kind, uri);
    }

    public Location getLocation() {
        return loc;
    }

    public int getChapter() {
        return loc.chapter;
    }

    public int getPage() {
        return loc.page;
    }

    public int getType() {
        return type;
    }

    public float getX() {
        return x;
    }

    public float getY() {
        return y;
    }

    public float getWidth() {
        return w;
    }

    public float getHeight() {
        return h;
    }

    public float getZoom() {
        return zoom;
    }

    public String getKind() {
        return kind;
    }

    public String getUri() {
        return uri;
    }

    public boolean isExternal() {
        return "uri".equals(kind);
    }

    @Override
    public String toString() {
        if (isExternal()) {
            return "LinkDestination(uri=" + uri + ")";
        }
        return "LinkDestination(page=" + loc.page + ", type=" + type + ", x=" + x + ", y=" + y + ", zoom=" + zoom + ")";
    }
}
