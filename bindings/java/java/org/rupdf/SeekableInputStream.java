package org.rupdf;

import java.io.ByteArrayOutputStream;
import java.io.IOException;

/**
 * Readable seekable binary stream interface for opening documents from custom storage backends.
 */
public interface SeekableInputStream extends SeekableStream {
    int read(byte[] b) throws IOException;

    /** Drains all remaining bytes from the start of this stream into a byte array. */
    default byte[] readAllBytes() throws IOException {
        seek(0, SEEK_SET);
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] chunk = new byte[16384];
        int n;
        while ((n = read(chunk)) > 0) {
            out.write(chunk, 0, n);
        }
        return out.toByteArray();
    }
}
