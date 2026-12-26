package org.rupdf;

/**
 * Cross-document object deduplication map for copying pages and resources between
 * {@link PDFDocument} instances without duplicating shared fonts, images, or streams.
 */
public class PDFGraftMap extends NativeHandle {
    private final PDFDocument owner;

    PDFGraftMap(long handle, PDFDocument owner) {
        super(handle);
        this.owner = owner;
    }

    PDFGraftMap(long handle) {
        this(handle, null);
    }

    /**
     * Copies {@code srcObject} from its owning source document into this graft map's destination
     * document (or {@code dst}), deduplicating shared indirect references.
     */
    public PDFObject graftObject(PDFObject srcObject) {
        if (owner == null) {
            throw new RuPdfException("PDFGraftMap has no destination owner; use graftObject(dst, srcObject)");
        }
        return graftObject(owner, srcObject);
    }

    /** Copies {@code srcObject} into {@code dst} using this graft map. */
    public PDFObject graftObject(PDFDocument dst, PDFObject srcObject) {
        return new PDFObject(NativeBridge.pdfGraftObject(
                requireHandle(), 0L, dst.requireHandle(), srcObject.requireHandle()));
    }

    /**
     * Copies 0-based page {@code pageFrom} from the source document of this graft map into
     * {@code dst} before index {@code pageTo} (use {@code -1} to append).
     */
    public void graftPage(PDFDocument dst, int pageTo, int pageFrom) {
        NativeBridge.pdfGraftPage(requireHandle(), dst.requireHandle(), pageTo, pageFrom);
    }

    /**
     * Copies 0-based page {@code pageFrom} from {@code src} into this graft map's destination
     * document before index {@code pageTo} (use {@code -1} to append).
     */
    public void graftPage(int pageTo, PDFDocument src, int pageFrom) {
        if (owner == null) {
            throw new RuPdfException("PDFGraftMap has no destination owner; use graftPage(dst, pageTo, src, pageFrom)");
        }
        graftPage(owner, pageTo, src, pageFrom);
    }

    /** Copies 0-based page {@code pageFrom} from {@code src} into {@code dst} before {@code pageTo}. */
    public void graftPage(PDFDocument dst, int pageTo, PDFDocument src, int pageFrom) {
        NativeBridge.pdfGraftPagesFrom(
                requireHandle(), src.requireHandle(), dst.requireHandle(), pageTo, pageFrom, false);
    }
}
