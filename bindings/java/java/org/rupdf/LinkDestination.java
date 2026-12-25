package org.rupdf;

import java.util.Map;

/**
 * Resolved target of an internal link or document outline entry.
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
        this.loc = loc;
        this.type = type;
        this.x = x;
        this.y = y;
        this.w = w;
        this.h = h;
        this.zoom = zoom;
        this.kind = kind;
        this.uri = uri;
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
            case "fith" -> LINK_FIT_H;
            case "fitv" -> LINK_FIT_V;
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

    public boolean isExternal() {
        return "uri".equals(kind);
    }
}
