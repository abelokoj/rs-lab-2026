package org.rupdf;

import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Native library initialization and global RuPDF runtime configuration.
 *
 * <p>Unlike MuPDF's C {@code fz_context}, RuPDF's Rust core is completely thread-safe and requires
 * no thread-local context pinning. {@code Context} preserves MuPDF Java compatibility for native
 * library loading, version inspection, anti-aliasing defaults, and handle-leak diagnostics.
 */
public final class Context {
    private static final AtomicBoolean INITIALIZED = new AtomicBoolean(false);
    private static volatile int aaLevel = 8;
    private static volatile boolean iccEnabled = true;

    private Context() {}

    /**
     * Loads the native {@code rupdf_java} shared library if it has not already been loaded.
     *
     * <p>Applications may override the library path via system property {@code rupdf.library.path}.
     */
    public static void init() {
        if (INITIALIZED.compareAndSet(false, true)) {
            String explicitPath = System.getProperty("rupdf.library.path");
            if (explicitPath != null && !explicitPath.isBlank()) {
                System.load(explicitPath);
            } else {
                try {
                    System.loadLibrary("rupdf_java");
                } catch (UnsatisfiedLinkError e) {
                    INITIALIZED.set(false);
                    throw e;
                }
            }
        }
    }

    /** Returns {@code true} if the native library has been loaded. */
    public static boolean isInitialized() {
        return INITIALIZED.get();
    }

    /** Returns the RuPDF JNI binding version string. */
    public static String version() {
        init();
        return NativeBridge.version();
    }

    /** Returns the number of live native handles in the Rust handle registry. */
    public static long activeHandleCount() {
        init();
        return NativeBridge.activeHandleCount();
    }

    /** Sets the default anti-aliasing bits ({@code 0}..{@code 8}). */
    public static void setAntiAliasLevel(int bits) {
        aaLevel = Math.max(0, Math.min(8, bits));
    }

    /** Returns the default anti-aliasing bits. */
    public static int getAntiAliasLevel() {
        return aaLevel;
    }

    /** Enables ICC color management. */
    public static void enableICC() {
        iccEnabled = true;
    }

    /** Disables ICC color management. */
    public static void disableICC() {
        iccEnabled = false;
    }

    /** Returns whether ICC color management is enabled. */
    public static boolean isICCEnabled() {
        return iccEnabled;
    }

    /** No-op compatibility hook (RuPDF manages caches automatically). */
    public static void emptyStore() {
        // RuPDF manages immutable per-document resource caches automatically.
    }
}
