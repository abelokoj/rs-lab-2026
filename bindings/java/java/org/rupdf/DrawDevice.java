package org.rupdf;

/**
 * Software rasterizer {@link NativeDevice} drawing into a target {@link Pixmap}.
 *
 * <p>Call {@link #close()} (or {@link #flush()}) after drawing to write rendered pixels back into
 * the target {@link Pixmap}.
 */
public class DrawDevice extends NativeDevice {
    public DrawDevice(Pixmap pixmap) {
        super(NativeBridge.drawDeviceNew(pixmap.requireHandle()));
    }
}
