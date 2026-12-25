package org.rupdf;

import java.io.IOException;

/**
 * Common positioning interface for seekable binary streams.
 */
public interface SeekableStream extends AutoCloseable {
    int SEEK_SET = 0;
    int SEEK_CUR = 1;
    int SEEK_END = 2;

    long seek(long offset, int whence) throws IOException;

    long position() throws IOException;

    @Override
    default void close() throws IOException {}
}
