package org.rupdf;

/**
 * Metadata parameters describing a file embedded into a {@link PDFDocument} via
 * {@link PDFDocument#addEmbeddedFile}.
 */
public class PDFFilespecParams {
    public String filename;
    public String description;
    public String mimeType;
    public String relationship;

    public PDFFilespecParams(String filename, String description, String mimeType, String relationship) {
        this.filename = filename;
        this.description = description;
        this.mimeType = mimeType;
        this.relationship = relationship;
    }

    public PDFFilespecParams(String filename, String mimeType) {
        this(filename, null, mimeType, "Unspecified");
    }
}
