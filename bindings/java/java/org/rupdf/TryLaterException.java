package org.rupdf;

/**
 * Thrown during progressive loading when a requested PDF byte range has not yet arrived.
 */
public class TryLaterException extends RuPdfException {
    private static final long serialVersionUID = 1L;

    public TryLaterException(String message) {
        super(message);
    }
}
