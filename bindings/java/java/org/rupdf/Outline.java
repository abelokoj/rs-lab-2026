package org.rupdf;

import java.util.List;
import java.util.Map;

/**
 * Table-of-contents / bookmark tree node returned by {@link Document#loadOutline()} and written by
 * {@link PDFDocument#setOutline(Outline[])}.
 */
public class Outline {
    public final String title;
    public final String uri;
    public final boolean isOpen;
    public final LinkDestination destination;
    public final Outline[] down;

    public Outline(String title, String uri, boolean isOpen, LinkDestination destination, Outline[] down) {
        this.title = title != null ? title : "";
        this.uri = uri;
        this.isOpen = isOpen;
        this.destination = destination;
        this.down = down;
    }

    public Outline(String title, int page, boolean isOpen, Outline[] down) {
        this(title, "#page=" + (page + 1), isOpen, LinkDestination.Fit(page), down);
    }

    public Outline(String title, String uri) {
        this(title, uri, true, null, null);
    }

    public String getTitle() {
        return title;
    }

    public String getUri() {
        return uri;
    }

    public boolean isOpen() {
        return isOpen;
    }

    public LinkDestination getDestination() {
        return destination;
    }

    public Outline[] getChildren() {
        return down != null ? down.clone() : new Outline[0];
    }

    public boolean hasChildren() {
        return down != null && down.length > 0;
    }

    static Outline[] fromJsonArray(List<Object> list) {
        if (list == null || list.isEmpty()) {
            return new Outline[0];
        }
        Outline[] out = new Outline[list.size()];
        for (int i = 0; i < list.size(); i++) {
            out[i] = fromJson(JsonMini.asObject(list.get(i)));
        }
        return out;
    }

    static Outline fromJson(Map<String, Object> m) {
        String title = JsonMini.asStringOrEmpty(m.get("title"));
        boolean open = JsonMini.asBoolean(m.get("open"), true);
        Map<String, Object> targetMap = JsonMini.asObject(m.get("target"));
        LinkDestination dest = targetMap.isEmpty() ? null : LinkDestination.fromJson(targetMap);
        String uri = dest != null && dest.uri != null ? dest.uri : null;
        Outline[] children = fromJsonArray(JsonMini.asArray(m.get("children")));
        return new Outline(title, uri, open, dest, children);
    }

    static String toJsonArray(Outline[] items) {
        if (items == null || items.length == 0) {
            return "[]";
        }
        StringBuilder sb = new StringBuilder();
        appendArrayJson(sb, items);
        return sb.toString();
    }

    private static void appendArrayJson(StringBuilder sb, Outline[] items) {
        sb.append('[');
        if (items != null) {
            boolean first = true;
            for (Outline item : items) {
                if (item == null) continue;
                if (!first) sb.append(',');
                first = false;
                appendItemJson(sb, item);
            }
        }
        sb.append(']');
    }

    private static void appendItemJson(StringBuilder sb, Outline item) {
        sb.append("{\"title\":\"").append(escapeJson(item.title)).append('"');
        sb.append(",\"open\":").append(item.isOpen);
        if (item.destination != null && !item.destination.isExternal() && item.destination.getPage() >= 0) {
            LinkDestination d = item.destination;
            sb.append(",\"target\":{\"kind\":\"internal\",\"page\":").append(d.getPage());
            String view = switch (d.getType()) {
                case LinkDestination.LINK_XYZ -> "xyz";
                case LinkDestination.LINK_FIT_H, LinkDestination.LINK_FIT_BH -> "fith";
                case LinkDestination.LINK_FIT_V, LinkDestination.LINK_FIT_BV -> "fitv";
                case LinkDestination.LINK_FIT_R -> "fitr";
                default -> "fit";
            };
            sb.append(",\"view\":\"").append(view).append('"');
            if (Float.isFinite(d.getX())) sb.append(",\"x\":").append(d.getX());
            if (Float.isFinite(d.getY())) sb.append(",\"y\":").append(d.getY());
            if (Float.isFinite(d.getZoom()) && d.getZoom() > 0.0f) sb.append(",\"zoom\":").append(d.getZoom());
            if (d.getType() == LinkDestination.LINK_FIT_R
                    && Float.isFinite(d.getX())
                    && Float.isFinite(d.getY())
                    && Float.isFinite(d.getWidth())
                    && Float.isFinite(d.getHeight())) {
                sb.append(",\"area\":[")
                  .append(d.getX()).append(',')
                  .append(d.getY()).append(',')
                  .append(d.getX() + d.getWidth()).append(',')
                  .append(d.getY() + d.getHeight()).append(']');
            }
            sb.append('}');
        } else if (item.uri != null && !item.uri.isEmpty()) {
            if (item.uri.startsWith("#page=")) {
                try {
                    int p = Integer.parseInt(item.uri.substring(6).trim()) - 1;
                    if (p >= 0) {
                        sb.append(",\"target\":{\"kind\":\"internal\",\"page\":").append(p)
                          .append(",\"view\":\"fit\"}");
                    }
                } catch (NumberFormatException ignored) {
                    sb.append(",\"target\":{\"kind\":\"uri\",\"uri\":\"")
                      .append(escapeJson(item.uri)).append("\"}");
                }
            } else {
                sb.append(",\"target\":{\"kind\":\"uri\",\"uri\":\"")
                  .append(escapeJson(item.uri)).append("\"}");
            }
        }
        sb.append(",\"children\":");
        appendArrayJson(sb, item.down);
        sb.append('}');
    }

    private static String escapeJson(String s) {
        if (s == null) return "";
        StringBuilder out = new StringBuilder(s.length());
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"' -> out.append("\\\"");
                case '\\' -> out.append("\\\\");
                case '\n' -> out.append("\\n");
                case '\r' -> out.append("\\r");
                case '\t' -> out.append("\\t");
                default -> {
                    if (c < 0x20) {
                        out.append(String.format("\\u%04x", (int) c));
                    } else {
                        out.append(c);
                    }
                }
            }
        }
        return out.toString();
    }

    @Override
    public String toString() {
        return title + (uri != null ? " -> " + uri : "");
    }
}
