package org.rupdf;

import java.util.Map;

/**
 * Mutable cursor for inspecting and editing a document's outline (table of contents) tree.
 */
public class OutlineIterator extends NativeHandle {
    /** Item payload used when reading or inserting entries via {@link OutlineIterator}. */
    public static final class OutlineItem {
        public final String title;
        public final String uri;
        public final int page;
        public final boolean isOpen;

        public OutlineItem(String title, String uri, boolean isOpen) {
            this(title, uri, -1, isOpen);
        }

        public OutlineItem(String title, int page, boolean isOpen) {
            this(title, null, page, isOpen);
        }

        public OutlineItem(String title, String uri, int page, boolean isOpen) {
            this.title = title;
            this.uri = uri;
            this.page = page;
            this.isOpen = isOpen;
        }
    }

    OutlineIterator(long handle) {
        super(handle);
    }

    public OutlineItem item() {
        String json = NativeBridge.outlineIterItemJson(requireHandle());
        if (json == null || json.isEmpty()) {
            return null;
        }
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(json));
        Outline node = Outline.fromJson(m);
        int page = node.destination != null ? node.destination.loc.page : -1;
        return new OutlineItem(node.title, node.uri, page, node.isOpen);
    }

    public int next() {
        return NativeBridge.outlineIterMove(requireHandle(), 0);
    }

    public int prev() {
        return NativeBridge.outlineIterMove(requireHandle(), 1);
    }

    public int up() {
        return NativeBridge.outlineIterMove(requireHandle(), 2);
    }

    public int down() {
        return NativeBridge.outlineIterMove(requireHandle(), 3);
    }

    public void insert(OutlineItem item) {
        NativeBridge.outlineIterInsert(requireHandle(), item.title, item.uri, item.page, item.isOpen);
    }

    public void delete() {
        NativeBridge.outlineIterDelete(requireHandle());
    }
}
