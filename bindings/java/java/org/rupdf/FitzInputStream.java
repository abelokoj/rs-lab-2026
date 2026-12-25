package org.rupdf;

import java.io.IOException;
import java.io.InputStream;

/**
 * Standard {@link InputStream} view over an in-memory or native-backed byte payload (such as a
 * {@link Buffer} or decoded PDF stream).
 */
public class FitzInputStream extends InputStream {
    private final byte[] data;
    private int pos;
    private int markPos;

    public FitzInputStream(byte[] data) {
        this.data = data != null ? data.clone() : new byte[0];
    }

    public FitzInputStream(Buffer buffer) {
        this(buffer.getBytes());
    }

    @Override
    public int read() {
        return pos < data.length ? (data[pos++] & 0xFF) : -1;
    }

    @Override
    public int read(byte[] b, int off, int len) {
        if (pos >= data.length) {
            return -1;
        }
        int count = Math.min(len, data.length - pos);
        System.arraycopy(data, pos, b, off, count);
        pos += count;
        return count;
    }

    @Override
    public int available() {
        return data.length - pos;
    }

    @Override
    public boolean markSupported() {
        return true;
    }

    @Override
    public synchronized void mark(int readlimit) {
        this.markPos = pos;
    }

    @Override
    public synchronized void reset() throws IOException {
        this.pos = markPos;
    }

    public void destroy() {
        // Pure Java buffer view; nothing to release natively.
    }
}
