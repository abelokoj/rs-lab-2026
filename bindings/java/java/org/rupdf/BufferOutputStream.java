package org.rupdf;

import java.io.IOException;
import java.io.OutputStream;
import java.util.Objects;

/**
 * {@link OutputStream} appending bytes into a native {@link Buffer}.
 *
 * <p>Closing this stream marks the stream closed while leaving the underlying {@link Buffer} open
 * for subsequent reading or saving via {@link #getBuffer()}.
 */
public class BufferOutputStream extends OutputStream {
    private final Buffer buffer;
    private boolean closed;

    public BufferOutputStream() {
        this(new Buffer());
    }

    public BufferOutputStream(int initialCapacity) {
        this(new Buffer(Math.max(0, initialCapacity)));
    }

    public BufferOutputStream(Buffer buffer) {
        this.buffer = Objects.requireNonNull(buffer, "buffer must not be null");
        this.closed = false;
    }

    /** Returns the backing native {@link Buffer}. */
    public Buffer getBuffer() {
        return buffer;
    }

    /** Returns the current byte length written in the backing {@link Buffer}. */
    public int size() {
        return buffer.getLength();
    }

    /** Truncates the backing {@link Buffer} to zero bytes. */
    public void reset() {
        NativeBridge.bufferTruncate(buffer.requireHandle(), 0);
    }

    /** Copies the current bytes of the backing {@link Buffer} into a Java {@code byte[]}. */
    public byte[] toByteArray() {
        return buffer.getBytes();
    }

    @Override
    public void write(int b) throws IOException {
        ensureOpen();
        buffer.writeByte((byte) b);
    }

    @Override
    public void write(byte[] b) throws IOException {
        Objects.requireNonNull(b, "b must not be null");
        ensureOpen();
        if (b.length > 0) {
            buffer.writeBytes(b);
        }
    }

    @Override
    public void write(byte[] b, int off, int len) throws IOException {
        Objects.checkFromIndexSize(off, len, b.length);
        ensureOpen();
        if (len > 0) {
            buffer.writeBytesFrom(b, off, len);
        }
    }

    @Override
    public void flush() throws IOException {
        ensureOpen();
    }

    @Override
    public void close() {
        this.closed = true;
    }

    private void ensureOpen() throws IOException {
        if (closed) {
            throw new IOException("BufferOutputStream is closed");
        }
    }
}
