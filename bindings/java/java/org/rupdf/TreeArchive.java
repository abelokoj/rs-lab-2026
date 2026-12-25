package org.rupdf;

/**
 * Mutable in-memory resource archive backed by {@code rupdf_core::archive::MemoryArchive},
 * suitable for supplying CSS, images, and fonts to {@link Story}.
 */
public class TreeArchive extends Archive {
    public TreeArchive() {
        super(NativeBridge.treeArchiveNew());
    }

    /** Inserts or replaces a named entry with raw bytes. */
    public void add(String name, byte[] data) {
        NativeBridge.treeArchiveAdd(requireHandle(), name, data);
    }

    /** Inserts or replaces a named entry from a {@link Buffer}. */
    public void add(String name, Buffer buffer) {
        add(name, buffer.getBytes());
    }
}
