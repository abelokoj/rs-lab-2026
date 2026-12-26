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

    public static ColorSpace fromIcc(Buffer iccProfile, int components) {
        return fromIcc(iccProfile.getBytes(), components);
    }

    /** Returns the number of color components in this color space. */
    public int getNumberOfComponents() {
        return NativeBridge.colorSpaceComponents(requireHandle());
    }

    /** Returns the canonical family name (for example {@code "DeviceRGB"} or {@code "ICCBased"}). */
    public String getName() {
        return NativeBridge.colorSpaceName(requireHandle());
    }

    public boolean isGray() {
        return getNumberOfComponents() == 1;
    }

    public boolean isRGB() {
        return "DeviceRGB".equals(getName());
    }

    public boolean isCMYK() {
        return getNumberOfComponents() == 4;
    }

    /** Converts a single color sample tuple {@code srcValues} from this color space into {@code destination}. */
    public float[] convertColor(float[] srcValues, ColorSpace destination) {
        return NativeBridge.colorSpaceConvert(
                requireHandle(),
                srcValues,
                destination != null ? destination.requireHandle() : DeviceRGB.requireHandle());
    }

    @Override
    public String toString() {
        return getName();
    }
}
