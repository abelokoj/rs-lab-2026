package org.rupdf;

import java.nio.charset.StandardCharsets;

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

    Buffer(long handle) {
        super(handle);
    }

    public int getLength() {
        return NativeBridge.bufferLength(requireHandle());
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
        byte[] slice = new byte[len];
        System.arraycopy(bytes, off, slice, 0, len);
        NativeBridge.bufferAppend(requireHandle(), slice);
    }

    public void writeLine(String text) {
        writeBytes((text + "\n").getBytes(StandardCharsets.UTF_8));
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
}
