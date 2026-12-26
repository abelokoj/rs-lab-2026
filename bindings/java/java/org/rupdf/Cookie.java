package org.rupdf;

/**
 * Cooperative cancellation cookie and progress/error accumulator backed by a Rust
 * {@code CookieState} and {@code rupdf_core::CancelToken}.
 */
public class Cookie extends CancelToken {
    public Cookie() {
        super();
    }

    /** Returns {@code true} if an operation marked its output incomplete (for example on abort or missing data). */
    public boolean incomplete() {
        int[] m = NativeBridge.cookieMetrics(requireHandle());
        return m.length > 1 && m[1] != 0;
    }

    public void setIncomplete(boolean incomplete) {
        NativeBridge.cookieUpdate(requireHandle(), 0, incomplete ? 1 : 0);
    }

    /** Returns the current operation progress step counter. */
    public int getProgress() {
        int[] m = NativeBridge.cookieMetrics(requireHandle());
        return m.length > 2 ? m[2] : 0;
    }

    public void setProgress(int progress) {
        NativeBridge.cookieUpdate(requireHandle(), 1, progress);
    }

    /** Returns the expected maximum progress step count ({@code 0} or {@code -1} when indeterminate). */
    public int getProgressMax() {
        int[] m = NativeBridge.cookieMetrics(requireHandle());
        return m.length > 3 ? m[3] : 0;
    }

    public void setProgressMax(int progressMax) {
        NativeBridge.cookieUpdate(requireHandle(), 2, progressMax);
    }

    /** Returns the number of non-fatal warnings or errors accumulated during the operation. */
    public int getErrorCount() {
        int[] m = NativeBridge.cookieMetrics(requireHandle());
        return m.length > 4 ? m[4] : 0;
    }

    public void setErrorCount(int errors) {
        NativeBridge.cookieUpdate(requireHandle(), 3, errors);
    }

    public void incrementErrorCount() {
        NativeBridge.cookieUpdate(requireHandle(), 4, 0);
    }

    /** Resets progress, max progress, incomplete flag, and error count (leaves abort state intact). */
    public void reset() {
        NativeBridge.cookieUpdate(requireHandle(), 5, 0);
    }
}
