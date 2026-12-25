package org.rupdf;

/**
 * Recording {@link NativeDevice} that captures drawing commands into a {@link DisplayList}.
 */
public class DisplayListDevice extends NativeDevice {
    public DisplayListDevice(Rect bounds) {
        super(NativeBridge.displayListDeviceNew(
                bounds != null ? bounds.x0 : 0.0f,
                bounds != null ? bounds.y0 : 0.0f,
                bounds != null ? bounds.x1 : 0.0f,
                bounds != null ? bounds.y1 : 0.0f));
    }

    public DisplayListDevice() {
        this(null);
    }

    /** Finalizes recording and returns the resulting immutable {@link DisplayList}. */
    public DisplayList finish() {
        return new DisplayList(NativeBridge.displayListDeviceFinish(requireHandle()));
    }
}
