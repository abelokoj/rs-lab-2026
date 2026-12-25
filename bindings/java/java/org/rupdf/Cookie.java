package org.rupdf;

/**
 * MuPDF-compatible cancellation cookie backed by a Rust {@code rupdf_core::CancelToken}.
 */
public class Cookie extends CancelToken {
    public Cookie() {
        super();
    }
}
