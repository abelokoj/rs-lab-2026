package org.rupdf;

import java.util.Map;

/**
 * Interactive hyperlink or internal jump region on a {@link Page}.
 */
public class Link {
    public final Rect bounds;
    public final String uri;
    public final LinkDestination destination;

    public Link(Rect bounds, String uri, LinkDestination destination) {
        this.bounds = bounds;
        this.uri = uri;
        this.destination = destination;
    }

    public Rect getBounds() {
        return bounds;
    }

    public String getURI() {
        return uri;
    }

    public LinkDestination getDestination() {
        return destination;
    }

    public boolean isExternal() {
        return destination != null && destination.isExternal();
    }

    static Link fromJson(Map<String, Object> m) {
        Rect bounds = JsonMini.asRect(m.get("bounds"));
        Map<String, Object> target = JsonMini.asObject(m.get("target"));
        LinkDestination dest = LinkDestination.fromJson(target);
        String uri = dest != null && dest.uri != null ? dest.uri : "";
        return new Link(bounds, uri, dest);
    }

    @Override
    public String toString() {
        return "Link(" + bounds + " -> " + uri + ")";
    }
}
