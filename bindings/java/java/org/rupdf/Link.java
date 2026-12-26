package org.rupdf;

import java.util.List;
import java.util.Map;

/**
 * Interactive hyperlink or internal jump region on a {@link Page}.
 */
public class Link {
    public final Rect bounds;
    public final String uri;
    public final LinkDestination destination;
    public final Quad[] quads;
    public final String description;

    public Link(Rect bounds, String uri, LinkDestination destination) {
        this(bounds, uri, destination, null, null);
    }

    public Link(Rect bounds, String uri, LinkDestination destination, Quad[] quads, String description) {
        this.bounds = bounds != null ? bounds : new Rect();
        this.uri = uri != null ? uri : "";
        this.destination = destination;
        this.quads = quads != null ? quads.clone() : new Quad[] {this.bounds.toQuad()};
        this.description = description;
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

    public Quad[] getQuads() {
        return quads.clone();
    }

    public String getDescription() {
        return description;
    }

    public boolean isExternal() {
        return destination != null && destination.isExternal();
    }

    public boolean isInternal() {
        return destination != null && !destination.isExternal();
    }

    static Link fromJson(Map<String, Object> m) {
        Rect bounds = JsonMini.asRect(m.get("bounds"));
        Map<String, Object> target = JsonMini.asObject(m.get("target"));
        LinkDestination dest = LinkDestination.fromJson(target);
        String uri = dest != null && dest.uri != null ? dest.uri : "";
        List<Object> rawQuads = JsonMini.asArray(m.get("quads"));
        Quad[] quads = new Quad[rawQuads.size()];
        for (int i = 0; i < rawQuads.size(); i++) {
            quads[i] = JsonMini.asQuad(rawQuads.get(i));
        }
        String desc = JsonMini.asString(m.get("description"));
        return new Link(bounds, uri, dest, quads.length > 0 ? quads : null, desc);
    }

    @Override
    public String toString() {
        return "Link(" + bounds + " -> " + uri + ")";
    }
}
