package org.rupdf;

import java.io.IOException;

/**
 * Writable seekable binary stream interface for saving PDFs or writing output formats.
 */
public interface SeekableOutputStream extends SeekableStream {
    void write(byte[] b, int off, int len) throws IOException;

    default void write(byte[] b) throws IOException {
        write(b, 0, b.length);
    }

    void truncate() throws IOException;
}
