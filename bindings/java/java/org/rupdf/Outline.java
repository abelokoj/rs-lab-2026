package org.rupdf;

import java.util.List;
import java.util.Map;

/**
 * Table-of-contents / bookmark tree node returned by {@link Document#loadOutline()}.
 */
public class Outline {
    public final String title;
    public final String uri;
    public final boolean isOpen;
    public final LinkDestination destination;
    public final Outline[] down;

    public Outline(String title, String uri, boolean isOpen, LinkDestination destination, Outline[] down) {
        this.title = title;
        this.uri = uri;
        this.isOpen = isOpen;
        this.destination = destination;
        this.down = down;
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

    @Override
    public String toString() {
        return title + (uri != null ? " -> " + uri : "");
    }
}
