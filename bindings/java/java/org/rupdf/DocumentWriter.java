package org.rupdf;

/**
 * Multi-format streaming document writer supporting PDF (including PDF/A and PDF/UA), PNG, JPEG,
 * WebP, TIFF, SVG, CBZ, text, HTML, Markdown, DOCX, PPTX, ODT, PCL, PS, and more.
 */
public class DocumentWriter extends NativeHandle {
    private final Buffer targetBuffer;
    private byte[] outputBytes;

    public DocumentWriter(String filename, String format, String options) {
        super(NativeBridge.writerNew(filename, format, options));
        this.targetBuffer = null;
    }

    public DocumentWriter(String filename, String format) {
        this(filename, format, "");
    }

    public DocumentWriter(Buffer buffer, String format, String options) {
        super(NativeBridge.writerNew(null, format, options));
        this.targetBuffer = buffer;
    }

    /** Creates an in-memory {@code DocumentWriter}; call {@link #finishToBytes()} when complete. */
    public static DocumentWriter toMemory(String format, String options) {
        return new DocumentWriter((String) null, format, options);
    }

    /** Begins a new output page with bounds {@code mediabox} and returns a drawing {@link Device}. */
    public Device beginPage(Rect mediabox) {
        Rect r = mediabox != null ? mediabox : new Rect(0, 0, 595, 842);
        return new NativeDevice(NativeBridge.writerBeginPage(requireHandle(), r.x0, r.y0, r.x1, r.y1));
    }

    public Device beginPage(float width, float height) {
        return beginPage(new Rect(0, 0, width, height));
    }

    /** Finishes the currently open page created by {@link #beginPage(Rect)}. */
    public void endPage() {
        NativeBridge.writerEndPage(requireHandle());
    }

    /** Writes an entire {@link DisplayList} as one page. */
    public void addPage(DisplayList displayList) {
        NativeBridge.writerAddPage(requireHandle(), displayList.requireHandle());
    }

    /** Finalizes the output document and returns the written bytes (for in-memory writers). */
    public byte[] finishToBytes() {
        if (outputBytes == null && isOpen()) {
            outputBytes = NativeBridge.writerClose(requireHandle());
            if (targetBuffer != null && outputBytes != null && outputBytes.length > 0) {
                targetBuffer.writeBytes(outputBytes);
            }
            super.close();
        }
        return outputBytes != null ? outputBytes : new byte[0];
    }

    /** Finalizes the output document into a new native {@link Buffer}. */
    public Buffer finishToBuffer() {
        byte[] bytes = finishToBytes();
        Buffer buf = new Buffer(bytes.length);
        buf.writeBytes(bytes);
        return buf;
    }

    @Override
    public void close() {
        if (isOpen()) {
            try {
                outputBytes = NativeBridge.writerClose(requireHandle());
                if (targetBuffer != null && outputBytes != null && outputBytes.length > 0) {
                    targetBuffer.writeBytes(outputBytes);
                }
            } finally {
                super.close();
            }
        }
    }
}
