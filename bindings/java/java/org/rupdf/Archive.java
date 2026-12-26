package org.rupdf;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.Arrays;
import java.util.List;

/**
 * Read-only container archive (ZIP, TAR, CFB, RAR, or filesystem directory).
 */
public class Archive extends NativeHandle {
    public Archive(String path) {
        super(NativeBridge.archiveOpenPath(path));
    }

    public Archive(byte[] bytes) {
        super(NativeBridge.archiveOpenBytes(bytes));
    }

    public Archive(Buffer buffer) {
        this(buffer.getBytes());
    }

    public Archive(SeekableInputStream stream) throws IOException {
        this(stream.readAllBytes());
    }

    protected Archive(long handle) {
        super(handle);
    }

    /** Returns the number of entries stored in this archive. */
    public int countEntries() {
        return NativeBridge.archiveCountEntries(requireHandle());
    }

    /** Returns {@code true} if the archive contains an entry named {@code name}. */
    public boolean hasEntry(String name) {
        return NativeBridge.archiveHasEntry(requireHandle(), name);
    }

    /** Reads the full contents of entry {@code name} as a byte array. */
    public byte[] readEntryBytes(String name) {
        return NativeBridge.archiveReadEntry(requireHandle(), name);
    }

    /** Reads entry {@code name} into a new native {@link Buffer}. */
    public Buffer readEntry(String name) {
        Buffer buf = new Buffer();
        buf.writeBytes(readEntryBytes(name));
        return buf;
    }

    /** Opens an {@link InputStream} reading the contents of entry {@code name}. */
    public InputStream openEntryStream(String name) {
        return new ByteArrayInputStream(readEntryBytes(name));
    }

    /** Lists all entry names stored in this archive. */
    public List<String> listEntries() {
        String[] names = NativeBridge.archiveListEntries(requireHandle());
        return names == null ? List.of() : Arrays.asList(names);
    }
}
