package org.rupdf;

/**
 * Thread-safe cooperative cancellation token passed to rendering, text extraction, search,
 * barcode decoding, and OCR calls.
 */
public class CancelToken extends NativeHandle {
    public CancelToken() {
        super(NativeBridge.cancelTokenNew());
    }

    /** Signals all operations sharing this token to cancel promptly. */
    public void cancel() {
        NativeBridge.cancelTokenAbort(requireHandle());
    }

    /** Alias for {@link #cancel()} matching MuPDF's {@code Cookie.abort()}. */
    public void abort() {
        cancel();
    }

    /** Returns {@code true} if {@link #cancel()} has been called. */
    public boolean isCancelled() {
        return NativeBridge.cancelTokenIsAborted(requireHandle());
    }
}
