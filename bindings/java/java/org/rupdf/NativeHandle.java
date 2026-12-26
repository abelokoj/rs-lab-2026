package org.rupdf;

import java.util.concurrent.atomic.AtomicLong;

/**
 * Base class for all native-backed RuPDF handles.
 *
 * <p>Stores an opaque non-zero native registry identifier inside an {@link AtomicLong} so
 * {@link #close()} and {@link #destroy()} are thread-safe and idempotent.
 */
public abstract class NativeHandle implements AutoCloseable {
    private final AtomicLong handle;
    private final boolean owned;

    protected NativeHandle(long handle) {
        this(handle, true);
    }

    protected NativeHandle(long handle, boolean owned) {
        if (handle <= 0L) {
            throw new RuPdfException("Invalid native handle: " + handle);
        }
        this.handle = new AtomicLong(handle);
        this.owned = owned;
    }

    /** Returns the raw native handle ID or throws if already closed. */
    protected long requireHandle() {
        long h = handle.get();
        if (h == 0L) {
            throw new IllegalStateException(getClass().getSimpleName() + " has already been closed");
        }
        return h;
    }

    /** Returns the raw native handle ID, or {@code 0L} if closed. */
    final long rawHandleOrZero() {
        return handle.get();
    }

    /** Returns {@code true} if this handle has not been closed yet. */
    public boolean isOpen() {
        return handle.get() != 0L;
    }

    /**
     * Releases the underlying Rust {@code Arc}-backed handle. Idempotent across repeated or
     * concurrent calls.
     */
    @Override
    public void close() {
        long h = handle.getAndSet(0L);
        if (h != 0L && owned) {
            NativeBridge.release(h);
        }
    }

    /** Alias for {@link #close()} matching the MuPDF Java {@code destroy()} convention. */
    public void destroy() {
        close();
    }
}
