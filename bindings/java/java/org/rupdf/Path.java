package org.rupdf;

import java.util.List;
import java.util.Map;

/**
 * Mutable 2D vector path supporting move, line, cubic/quadratic Bezier curves, rectangles, and
 * affine transformations.
 */
public class Path extends NativeHandle implements PathWalker {
    public Path() {
        super(NativeBridge.pathNew());
    }

    Path(long handle) {
        super(handle);
    }

    @Override
    public void moveTo(float x, float y) {
        NativeBridge.pathOp(requireHandle(), 0, x, y, 0, 0, 0, 0);
    }

    @Override
    public void lineTo(float x, float y) {
        NativeBridge.pathOp(requireHandle(), 1, x, y, 0, 0, 0, 0);
    }

    @Override
    public void curveTo(float cx1, float cy1, float cx2, float cy2, float ex, float ey) {
        NativeBridge.pathOp(requireHandle(), 2, cx1, cy1, cx2, cy2, ex, ey);
    }

    public void quadTo(float cx, float cy, float ex, float ey) {
        NativeBridge.pathOp(requireHandle(), 5, cx, cy, ex, ey, 0, 0);
    }

    @Override
    public void closePath() {
        NativeBridge.pathOp(requireHandle(), 3, 0, 0, 0, 0, 0, 0);
    }

    public void rect(float x0, float y0, float x1, float y1) {
        NativeBridge.pathOp(requireHandle(), 4, x0, y0, x1, y1, 0, 0);
    }

    public void rect(Rect r) {
        rect(r.x0, r.y0, r.x1, r.y1);
    }

    public void transform(Matrix mat) {
        NativeBridge.pathTransform(requireHandle(), mat.a, mat.b, mat.c, mat.d, mat.e, mat.f);
    }

    public Rect getBounds(StrokeState stroke, Matrix ctm) {
        Rect r = Rect.fromArray(NativeBridge.pathBounds(
                requireHandle(), stroke != null ? stroke.requireHandle() : 0L));
        return ctm != null ? r.transform(ctm) : r;
    }

    public Rect getBounds() {
        return getBounds(null, null);
    }

    /** Visits every segment of this path via {@code walker}. */
    public void walk(PathWalker walker) {
        List<Object> segs = JsonMini.asArray(JsonMini.parse(NativeBridge.pathSegmentsJson(requireHandle())));
        for (Object item : segs) {
            Map<String, Object> obj = JsonMini.asObject(item);
            String op = JsonMini.asStringOrEmpty(obj.get("op"));
            float[] coords = JsonMini.asFloatArray(obj.get("coords"));
            switch (op) {
                case "M" -> walker.moveTo(coords[0], coords[1]);
                case "L" -> walker.lineTo(coords[0], coords[1]);
                case "C" -> walker.curveTo(coords[0], coords[1], coords[2], coords[3], coords[4], coords[5]);
                case "Z" -> walker.closePath();
                default -> {}
            }
        }
    }
}
