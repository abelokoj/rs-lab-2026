package org.rupdf;

import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.List;

/**
 * Low-level PDF syntax object (null, boolean, integer, real, string, name, array, dictionary,
 * stream, or indirect reference) owned by or detached from a {@link PDFDocument}.
 */
public class PDFObject extends NativeHandle {
    public static final int KIND_NULL = 0;
    public static final int KIND_BOOL = 1;
    public static final int KIND_INT = 2;
    public static final int KIND_REAL = 3;
    public static final int KIND_STRING = 4;
    public static final int KIND_NAME = 5;
    public static final int KIND_ARRAY = 6;
    public static final int KIND_DICT = 7;
    public static final int KIND_STREAM = 8;
    public static final int KIND_REF = 9;

    /** Shared stateless PDF null sentinel handle ({@code null}-safe convenience). */
    public static final PDFObject Null = null;

    PDFObject(long handle) {
        super(handle);
    }

    public int getKind() {
        return NativeBridge.pdfObjectKind(requireHandle());
    }

    public boolean isNull() { return getKind() == KIND_NULL; }
    public boolean isBoolean() { return getKind() == KIND_BOOL; }
    public boolean isInteger() { return getKind() == KIND_INT; }
    public boolean isReal() { return getKind() == KIND_REAL; }
    public boolean isNumber() { int k = getKind(); return k == KIND_INT || k == KIND_REAL; }
    public boolean isString() { return getKind() == KIND_STRING; }
    public boolean isName() { return getKind() == KIND_NAME; }
    public boolean isArray() { return getKind() == KIND_ARRAY; }
    public boolean isDictionary() { int k = getKind(); return k == KIND_DICT || k == KIND_STREAM; }
    public boolean isStream() { return getKind() == KIND_STREAM; }

    public boolean isIndirect() {
        int[] info = NativeBridge.pdfObjectInfo(requireHandle());
        return info[0] == KIND_REF || info[1] > 0;
    }

    public int asIndirect() {
        return NativeBridge.pdfObjectInfo(requireHandle())[1];
    }

    public int getGeneration() {
        return NativeBridge.pdfObjectInfo(requireHandle())[2];
    }

    /** Follows indirect references and returns a direct {@link PDFObject}. */
    public PDFObject resolve() {
        return new PDFObject(NativeBridge.pdfObjectResolve(requireHandle()));
    }

    public boolean asBoolean() {
        return Boolean.parseBoolean(asString());
    }

    public int asInteger() {
        return (int) Math.round(NativeBridge.pdfObjectAsDouble(requireHandle()));
    }

    public long asLong() {
        return Math.round(NativeBridge.pdfObjectAsDouble(requireHandle()));
    }

    public float asFloat() {
        return (float) NativeBridge.pdfObjectAsDouble(requireHandle());
    }

    public double asDouble() {
        return NativeBridge.pdfObjectAsDouble(requireHandle());
    }

    public String asString() {
        return NativeBridge.pdfObjectAsString(requireHandle());
    }

    public byte[] asByteString() {
        return NativeBridge.pdfObjectAsBytes(requireHandle());
    }

    public String asName() {
        return NativeBridge.pdfObjectAsString(requireHandle());
    }

    public int size() {
        return NativeBridge.pdfObjectSize(requireHandle());
    }

    // --- Dictionary accessors & mutators ---

    public boolean has(String key) {
        return NativeBridge.pdfObjectContainsKey(requireHandle(), key);
    }

    public boolean contains(String key) {
        return has(key);
    }

    public List<String> keys() {
        String[] arr = NativeBridge.pdfObjectKeys(requireHandle());
        return arr == null ? List.of() : Arrays.asList(arr);
    }

    public PDFObject get(String key) {
        return new PDFObject(NativeBridge.pdfObjectGetKey(requireHandle(), key));
    }

    public void put(String key, PDFObject value) {
        if (value == null) {
            delete(key);
            return;
        }
        NativeBridge.pdfObjectPutKey(requireHandle(), key, value.requireHandle());
    }

    public void put(String key, boolean value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_BOOL, value, 0L, 0.0, null))) {
            put(key, obj);
        }
    }

    public void put(String key, long value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_INT, false, value, 0.0, null))) {
            put(key, obj);
        }
    }

    public void put(String key, double value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_REAL, false, 0L, value, null))) {
            put(key, obj);
        }
    }

    public void put(String key, String nameValue) {
        if (nameValue == null) {
            delete(key);
            return;
        }
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_NAME, false, 0L, 0.0, nameValue))) {
            put(key, obj);
        }
    }

    public void putString(String key, String textValue) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_STRING, false, 0L, 0.0, textValue))) {
            put(key, obj);
        }
    }

    public void delete(String key) {
        NativeBridge.pdfObjectDeleteKey(requireHandle(), key);
    }

    // --- Array accessors & mutators ---

    public PDFObject get(int index) {
        return new PDFObject(NativeBridge.pdfObjectGetIndex(requireHandle(), index));
    }

    public void put(int index, PDFObject value) {
        NativeBridge.pdfObjectPutIndex(requireHandle(), index, value.requireHandle());
    }

    public void put(int index, long value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_INT, false, value, 0.0, null))) {
            put(index, obj);
        }
    }

    public void put(int index, double value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_REAL, false, 0L, value, null))) {
            put(index, obj);
        }
    }

    public void insert(int index, PDFObject value) {
        NativeBridge.pdfObjectInsertIndex(requireHandle(), index, value.requireHandle());
    }

    public void push(PDFObject value) {
        NativeBridge.pdfObjectPush(requireHandle(), value.requireHandle());
    }

    public void push(boolean value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_BOOL, value, 0L, 0.0, null))) {
            push(obj);
        }
    }

    public void push(long value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_INT, false, value, 0.0, null))) {
            push(obj);
        }
    }

    public void push(double value) {
        try (PDFObject obj = new PDFObject(NativeBridge.pdfObjectNew(0L, KIND_REAL, false, 0L, value, null))) {
            push(obj);
        }
    }

    public void delete(int index) {
        NativeBridge.pdfObjectDeleteIndex(requireHandle(), index);
    }

    public void clear() {
        NativeBridge.pdfObjectClear(requireHandle());
    }

    // --- Geometry helpers ---

    public Rect toRect() {
        if (!isArray() || size() < 4) {
            return new Rect();
        }
        try (PDFObject a = get(0); PDFObject b = get(1); PDFObject c = get(2); PDFObject d = get(3)) {
            return new Rect(a.asFloat(), b.asFloat(), c.asFloat(), d.asFloat());
        }
    }

    public Matrix toMatrix() {
        if (!isArray() || size() < 6) {
            return Matrix.Identity();
        }
        try (PDFObject a = get(0); PDFObject b = get(1); PDFObject c = get(2);
             PDFObject d = get(3); PDFObject e = get(4); PDFObject f = get(5)) {
            return new Matrix(a.asFloat(), b.asFloat(), c.asFloat(), d.asFloat(), e.asFloat(), f.asFloat());
        }
    }

    // --- Stream accessors & mutators ---

    public byte[] readStream() {
        return NativeBridge.pdfObjectReadStream(requireHandle(), false);
    }

    public byte[] readRawStream() {
        return NativeBridge.pdfObjectReadStream(requireHandle(), true);
    }

    public void writeStream(byte[] data) {
        NativeBridge.pdfObjectWriteStream(requireHandle(), data != null ? data : new byte[0], false);
    }

    public void writeStream(Buffer buffer) {
        writeStream(buffer != null ? buffer.getBytes() : new byte[0]);
    }

    public void writeStream(String text) {
        writeStream(text != null ? text.getBytes(StandardCharsets.UTF_8) : new byte[0]);
    }

    public void writeRawStream(byte[] rawData) {
        NativeBridge.pdfObjectWriteStream(requireHandle(), rawData != null ? rawData : new byte[0], true);
    }

    public void writeRawStream(Buffer rawBuffer) {
        writeRawStream(rawBuffer != null ? rawBuffer.getBytes() : new byte[0]);
    }

    @Override
    public String toString() {
        return asString();
    }
}
