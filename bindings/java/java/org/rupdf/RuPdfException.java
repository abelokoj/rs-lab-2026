package org.rupdf;

/**
 * Unchecked exception thrown when a native RuPDF operation fails.
 */
public class RuPdfException extends RuntimeException {
    private static final long serialVersionUID = 1L;

    public RuPdfException(String message) {
        super(message);
    }

    public RuPdfException(String message, Throwable cause) {
        super(message, cause);
    }
}
