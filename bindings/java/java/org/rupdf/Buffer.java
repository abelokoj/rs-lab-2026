package org.rupdf;

import java.nio.charset.StandardCharsets;
import java.util.Objects;

/**
 * Native growable byte buffer backed by a Rust {@code Vec<u8>}.
 */
public class Buffer extends NativeHandle {
    public Buffer() {
        this(0);
    }

    public Buffer(int capacity) {
        super(NativeBridge.bufferNew(Math.max(0, capacity)));
    }

    public Buffer(byte[] initialBytes) {
        super(createWithBytes(initialBytes));
    }

    private static long createWithBytes(byte[] initialBytes) {
        long h = NativeBridge.bufferNew(initialBytes != null ? initialBytes.length : 0);
        if (initialBytes != null && initialBytes.length > 0) {
            NativeBridge.bufferAppend(h, initialBytes);
        }
        return h;
    }

    public Buffer(String utf8Text) {
        this(utf8Text != null ? utf8Text.getBytes(StandardCharsets.UTF_8) : new byte[0]);
    }

    Buffer(long handle) {
        super(handle);
    }

    public int getLength() {
        return NativeBridge.bufferLength(requireHandle());
    }

    public boolean isEmpty() {
        return getLength() == 0;
    }

    /** Reads an unsigned byte ({@code 0..255}) at {@code offset}, or {@code -1} if out of range. */
    public int readByte(int offset) {
        return NativeBridge.bufferReadByte(requireHandle(), offset);
    }

    /** Copies up to {@code len} bytes starting at {@code offset} into {@code dst[dstOff..]}. */
    public int readInto(int offset, byte[] dst, int dstOff, int len) {
        Objects.checkFromIndexSize(dstOff, len, dst.length);
        if (len == 0) {
            return 0;
        }
        byte[] slice = NativeBridge.bufferReadSlice(requireHandle(), offset, len);
        if (slice.length == 0) {
            return -1;
        }
        System.arraycopy(slice, 0, dst, dstOff, slice.length);
        return slice.length;
    }

    public void truncate(int newLength) {
        NativeBridge.bufferTruncate(requireHandle(), Math.max(0, newLength));
    }

    public void clear() {
        truncate(0);
    }

    public void writeByte(byte b) {
        NativeBridge.bufferAppend(requireHandle(), new byte[] {b});
    }

    public void writeBytes(byte[] bytes) {
        if (bytes != null && bytes.length > 0) {
            NativeBridge.bufferAppend(requireHandle(), bytes);
        }
    }

    public void writeBytesFrom(byte[] bytes, int off, int len) {
        if (bytes == null || len <= 0) return;
        Objects.checkFromIndexSize(off, len, bytes.length);
        byte[] slice = new byte[len];
        System.arraycopy(bytes, off, slice, 0, len);
        NativeBridge.bufferAppend(requireHandle(), slice);
    }

    public void writeBuffer(Buffer other) {
        if (other != null) {
            writeBytes(other.getBytes());
        }
    }

    public void writeLine(String text) {
        writeBytes(((text != null ? text : "") + "\n").getBytes(StandardCharsets.UTF_8));
    }

    public void writeRune(int codePoint) {
        writeBytes(new String(Character.toChars(codePoint)).getBytes(StandardCharsets.UTF_8));
    }

    public byte[] getBytes() {
        return NativeBridge.bufferGetBytes(requireHandle());
    }

    public String asString() {
        return new String(getBytes(), StandardCharsets.UTF_8);
    }

    public void save(String filename) {
        NativeBridge.bufferSave(requireHandle(), filename);
    }

    /** Wraps this buffer in a streaming {@link BufferInputStream}. */
    public BufferInputStream toInputStream() {
        return new BufferInputStream(this);
    }

    /** Wraps this buffer in an appending {@link BufferOutputStream}. */
    public BufferOutputStream toOutputStream() {
        return new BufferOutputStream(this);
    }
}
