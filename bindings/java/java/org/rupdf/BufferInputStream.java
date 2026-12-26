package org.rupdf;

import java.io.IOException;
import java.io.InputStream;
import java.util.Objects;

/**
 * {@link InputStream} view reading directly from a native {@link Buffer} without copying the entire
 * buffer onto the Java heap.
 *
 * <p>Closing this stream marks the stream closed without destroying the underlying {@link Buffer}.
 */
public class BufferInputStream extends InputStream {
    private final Buffer buffer;
    private int position;
    private int markPosition;
    private boolean closed;

    public BufferInputStream(Buffer buffer) {
        this.buffer = Objects.requireNonNull(buffer, "buffer must not be null");
        this.position = 0;
        this.markPosition = 0;
        this.closed = false;
    }

    public Buffer getBuffer() {
        return buffer;
    }

    public int getPosition() {
        return position;
    }

    public void setPosition(int position) {
        if (position < 0) {
            throw new IllegalArgumentException("position must be non-negative");
        }
        this.position = position;
    }

    @Override
    public int read() throws IOException {
        ensureOpen();
        int b = NativeBridge.bufferReadByte(buffer.requireHandle(), position);
        if (b >= 0) {
            position++;
        }
        return b;
    }

    @Override
    public int read(byte[] b, int off, int len) throws IOException {
        Objects.checkFromIndexSize(off, len, b.length);
        ensureOpen();
        if (len == 0) {
            return 0;
        }
        int total = NativeBridge.bufferLength(buffer.requireHandle());
        if (position >= total) {
            return -1;
        }
        int toRead = Math.min(len, total - position);
        byte[] chunk = NativeBridge.bufferReadSlice(buffer.requireHandle(), position, toRead);
        if (chunk.length == 0) {
            return -1;
        }
        System.arraycopy(chunk, 0, b, off, chunk.length);
        position += chunk.length;
        return chunk.length;
    }

    @Override
    public long skip(long n) throws IOException {
        ensureOpen();
        if (n <= 0L) {
            return 0L;
        }
        int total = NativeBridge.bufferLength(buffer.requireHandle());
        int remaining = Math.max(0, total - position);
        int step = (int) Math.min(n, remaining);
        position += step;
        return step;
    }

    @Override
    public int available() throws IOException {
        ensureOpen();
        int total = NativeBridge.bufferLength(buffer.requireHandle());
        return Math.max(0, total - position);
    }

    @Override
    public boolean markSupported() {
        return true;
    }

    @Override
    public synchronized void mark(int readlimit) {
        this.markPosition = this.position;
    }

    @Override
    public synchronized void reset() throws IOException {
        ensureOpen();
        this.position = this.markPosition;
    }

    @Override
    public void close() {
        this.closed = true;
    }

    private void ensureOpen() throws IOException {
        if (closed) {
            throw new IOException("BufferInputStream is closed");
        }
    }
}
