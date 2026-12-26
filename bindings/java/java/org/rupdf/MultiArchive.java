package org.rupdf;

import java.util.Objects;

/**
 * Composite archive that mounts multiple {@link Archive} or {@link TreeArchive} containers under
 * virtual path prefixes, resolving entries across all mounts in mount order.
 */
public class MultiArchive extends Archive {
    public MultiArchive() {
        super(NativeBridge.multiArchiveNew());
    }

    public MultiArchive(Archive primary) {
        super(createWithPrimary(primary));
    }

    private static long createWithPrimary(Archive primary) {
        long h = NativeBridge.multiArchiveNew();
        if (primary != null) {
            NativeBridge.multiArchiveMount(h, primary.requireHandle(), "");
        }
        return h;
    }

    /** Mounts {@code subArchive} at the root prefix {@code ""}. */
    public void mount(Archive subArchive) {
        mount(subArchive, "");
    }

    /** Mounts {@code subArchive} under virtual path {@code prefix} (for example {@code "fonts/"}). */
    public void mount(Archive subArchive, String prefix) {
        Objects.requireNonNull(subArchive, "subArchive must not be null");
        NativeBridge.multiArchiveMount(requireHandle(), subArchive.requireHandle(), prefix);
    }

    /** Opens an archive from {@code path} and mounts it under {@code prefix}. */
    public void mount(String path, String prefix) {
        try (Archive sub = new Archive(path)) {
            mount(sub, prefix);
        }
    }

    /** Opens an archive from in-memory {@code bytes} and mounts it under {@code prefix}. */
    public void mount(byte[] bytes, String prefix) {
        try (Archive sub = new Archive(bytes)) {
            mount(sub, prefix);
        }
    }

    /** Returns the total number of distinct entry names visible across all mounted archives. */
    @Override
    public int countEntries() {
        return NativeBridge.archiveCountEntries(requireHandle());
    }
}
