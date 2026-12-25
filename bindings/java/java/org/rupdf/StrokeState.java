package org.rupdf;

/**
 * Stroke parameters for stroking a {@link Path} (line width, caps, joins, miter limit, dash array).
 */
public class StrokeState extends NativeHandle {
    public static final int LINE_CAP_BUTT = 0;
    public static final int LINE_CAP_ROUND = 1;
    public static final int LINE_CAP_SQUARE = 2;
    public static final int LINE_CAP_TRIANGLE = 3;

    public static final int LINE_JOIN_MITER = 0;
    public static final int LINE_JOIN_ROUND = 1;
    public static final int LINE_JOIN_BEVEL = 2;
    public static final int LINE_JOIN_MITER_XPS = 3;

    public StrokeState(
            int startCap,
            int dashCap,
            int endCap,
            int lineJoin,
            float lineWidth,
            float miterLimit,
            float dashPhase,
            float[] dash) {
        super(NativeBridge.strokeStateNew(
                startCap, dashCap, endCap, lineJoin, lineWidth, miterLimit, dashPhase, dash));
    }

    public StrokeState(int lineCap, int lineJoin, float lineWidth, float miterLimit) {
        this(lineCap, lineCap, lineCap, lineJoin, lineWidth, miterLimit, 0.0f, null);
    }

    public StrokeState(float lineWidth) {
        this(LINE_CAP_BUTT, LINE_JOIN_MITER, lineWidth, 10.0f);
    }
}
