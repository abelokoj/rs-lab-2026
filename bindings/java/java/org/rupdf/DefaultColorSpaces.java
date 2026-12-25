package org.rupdf;

/**
 * Page-level default color space overrides ({@code DefaultGray}, {@code DefaultRGB},
 * {@code DefaultCMYK}, and output intent).
 */
public class DefaultColorSpaces extends NativeHandle {
    private final ColorSpace defaultGray;
    private final ColorSpace defaultRgb;
    private final ColorSpace defaultCmyk;
    private final ColorSpace outputIntent;

    public DefaultColorSpaces(
            ColorSpace defaultGray,
            ColorSpace defaultRgb,
            ColorSpace defaultCmyk,
            ColorSpace outputIntent) {
        super(NativeBridge.defaultColorSpacesNew(
                defaultGray != null ? defaultGray.rawHandleOrZero() : 0L,
                defaultRgb != null ? defaultRgb.rawHandleOrZero() : 0L,
                defaultCmyk != null ? defaultCmyk.rawHandleOrZero() : 0L,
                outputIntent != null ? outputIntent.rawHandleOrZero() : 0L));
        this.defaultGray = defaultGray;
        this.defaultRgb = defaultRgb;
        this.defaultCmyk = defaultCmyk;
        this.outputIntent = outputIntent;
    }

    public ColorSpace getDefaultGray() {
        return defaultGray;
    }

    public ColorSpace getDefaultRgb() {
        return defaultRgb;
    }

    public ColorSpace getDefaultCmyk() {
        return defaultCmyk;
    }

    public ColorSpace getOutputIntent() {
        return outputIntent;
    }
}
