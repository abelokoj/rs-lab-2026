package org.rupdf;

/**
 * Measuring {@link NativeDevice} that computes the tight bounding box of all painted geometry.
 */
public class BBoxDevice extends NativeDevice {
    private final Rect target;

    public BBoxDevice(Rect rect) {
        super(NativeBridge.bboxDeviceNew());
        this.target = rect;
    }

    public BBoxDevice() {
        this(null);
    }

    /** Returns the accumulated painted bounding box. */
    public Rect getRect() {
        Rect r = Rect.fromArray(NativeBridge.bboxDeviceRect(requireHandle()));
        if (target != null) {
            target.x0 = r.x0;
            target.y0 = r.y0;
            target.x1 = r.x1;
            target.y1 = r.y1;
        }
        return r;
    }

    @Override
    public void close() {
        if (isOpen() && target != null) {
            getRect();
        }
        super.close();
    }
}
