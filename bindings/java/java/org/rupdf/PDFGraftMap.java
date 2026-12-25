package org.rupdf;

/**
 * Cross-document object deduplication map for copying pages and resources from a source
 * {@link PDFDocument} into a destination {@link PDFDocument}.
 */
public class PDFGraftMap extends NativeHandle {
    PDFGraftMap(long handle) {
        super(handle);
    }

    /**
     * Copies 0-based page {@code pageFrom} from the source document of this graft map into
     * {@code dst} before index {@code pageTo} (use {@code -1} to append).
     */
    public void graftPage(PDFDocument dst, int pageTo, int pageFrom) {
        NativeBridge.pdfGraftPage(requireHandle(), dst.requireHandle(), pageTo, pageFrom);
    }
}
