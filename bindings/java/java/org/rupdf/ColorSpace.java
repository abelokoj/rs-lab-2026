package org.rupdf;

/**
 * Color space descriptor (DeviceGray, DeviceRGB, DeviceBGR, DeviceCMYK, or ICC-based).
 */
public class ColorSpace extends NativeHandle {
    public static final ColorSpace DeviceGray = new ColorSpace(NativeBridge.colorSpaceDevice(0), false);
    public static final ColorSpace DeviceRGB = new ColorSpace(NativeBridge.colorSpaceDevice(1), false);
    public static final ColorSpace DeviceBGR = new ColorSpace(NativeBridge.colorSpaceDevice(2), false);
    public static final ColorSpace DeviceCMYK = new ColorSpace(NativeBridge.colorSpaceDevice(3), false);

    private ColorSpace(long handle, boolean owned) {
        super(handle, owned);
    }

    ColorSpace(long handle) {
        super(handle);
    }

    /** Creates an ICC-based {@code ColorSpace} from raw ICC profile bytes and component count. */
    public static ColorSpace fromIcc(byte[] iccProfile, int components) {
        return new ColorSpace(NativeBridge.colorSpaceFromIcc(iccProfile, components));
    }

    /** Returns the number of color components in this color space. */
    public int getNumberOfComponents() {
        return NativeBridge.colorSpaceComponents(requireHandle());
    }

    /** Returns the canonical family name (e.g., {@code "DeviceRGB"}, {@code "ICCBased"}). */
    public String getName() {
        return NativeBridge.colorSpaceName(requireHandle());
    }

    @Override
    public String toString() {
        return getName();
    }
}
