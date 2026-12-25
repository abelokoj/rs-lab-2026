package org.rupdf;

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
    public boolean isIndirect() { return getKind() == KIND_REF; }

    public boolean asBoolean() {
        return Boolean.parseBoolean(asString());
    }

    public int asInteger() {
        return (int) Math.round(NativeBridge.pdfObjectAsDouble(requireHandle()));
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

    public String asName() {
        return NativeBridge.pdfObjectAsString(requireHandle());
    }

    public int size() {
        return NativeBridge.pdfObjectSize(requireHandle());
    }

    public PDFObject get(String key) {
        return new PDFObject(NativeBridge.pdfObjectGetKey(requireHandle(), key));
    }

    public PDFObject get(int index) {
        return new PDFObject(NativeBridge.pdfObjectGetIndex(requireHandle(), index));
    }

    public void put(String key, PDFObject value) {
        NativeBridge.pdfObjectPutKey(requireHandle(), key, value.requireHandle());
    }

    public void push(PDFObject value) {
        NativeBridge.pdfObjectPush(requireHandle(), value.requireHandle());
    }

    public byte[] readStream() {
        return NativeBridge.pdfObjectReadStream(requireHandle(), false);
    }

    public byte[] readRawStream() {
        return NativeBridge.pdfObjectReadStream(requireHandle(), true);
    }

    @Override
    public String toString() {
        return asString();
    }
}
