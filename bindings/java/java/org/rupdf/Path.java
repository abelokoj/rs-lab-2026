package org.rupdf;

import java.util.List;
import java.util.Map;

/**
 * Mutable 2D vector path supporting move, line, cubic/quadratic Bezier curves, rectangles, and
 * affine transformations.
 */
public class Path extends NativeHandle implements PathWalker {
    private float lastX;
    private float lastY;

    public Path() {
        super(NativeBridge.pathNew());
    }

    public Path(Path copy) {
        super(NativeBridge.pathClone(copy.requireHandle()));
        this.lastX = copy.lastX;
        this.lastY = copy.lastY;
    }

    Path(long handle) {
        super(handle);
    }

    public Path clonePath() {
        return new Path(this);
    }

    public int countSegments() {
        return NativeBridge.pathCountSegments(requireHandle());
    }

    public boolean isEmpty() {
        return countSegments() == 0;
    }

    public Point currentPoint() {
        return new Point(lastX, lastY);
    }

    @Override
    public void moveTo(float x, float y) {
        NativeBridge.pathOp(requireHandle(), 0, x, y, 0, 0, 0, 0);
        lastX = x;
        lastY = y;
    }

    public void moveTo(Point xy) {
        moveTo(xy.x, xy.y);
    }

    @Override
    public void lineTo(float x, float y) {
        NativeBridge.pathOp(requireHandle(), 1, x, y, 0, 0, 0, 0);
        lastX = x;
        lastY = y;
    }

    public void lineTo(Point xy) {
        lineTo(xy.x, xy.y);
    }

    @Override
    public void curveTo(float cx1, float cy1, float cx2, float cy2, float ex, float ey) {
        NativeBridge.pathOp(requireHandle(), 2, cx1, cy1, cx2, cy2, ex, ey);
        lastX = ex;
        lastY = ey;
    }

    public void curveTo(Point c1, Point c2, Point e) {
        curveTo(c1.x, c1.y, c2.x, c2.y, e.x, e.y);
    }

    public void curveToV(float cx, float cy, float ex, float ey) {
        curveTo(lastX, lastY, cx, cy, ex, ey);
    }

    public void curveToV(Point c, Point e) {
        curveToV(c.x, c.y, e.x, e.y);
    }

    public void curveToY(float cx, float cy, float ex, float ey) {
        curveTo(cx, cy, ex, ey, ex, ey);
    }

    public void curveToY(Point c, Point e) {
        curveToY(c.x, c.y, e.x, e.y);
    }

    public void quadTo(float cx, float cy, float ex, float ey) {
        NativeBridge.pathOp(requireHandle(), 5, cx, cy, ex, ey, 0, 0);
        lastX = ex;
        lastY = ey;
    }

    public void quadTo(Point c, Point e) {
        quadTo(c.x, c.y, e.x, e.y);
    }

    @Override
    public void closePath() {
        NativeBridge.pathOp(requireHandle(), 3, 0, 0, 0, 0, 0, 0);
    }

    public void rect(float x0, float y0, float x1, float y1) {
        NativeBridge.pathOp(requireHandle(), 4, x0, y0, x1, y1, 0, 0);
        lastX = x0;
        lastY = y0;
    }

    public void rect(Rect r) {
        rect(r.x0, r.y0, r.x1, r.y1);
    }

    public void transform(Matrix mat) {
        if (mat == null) return;
        NativeBridge.pathTransform(requireHandle(), mat.a, mat.b, mat.c, mat.d, mat.e, mat.f);
        Point p = new Point(lastX, lastY).transform(mat);
        lastX = p.x;
        lastY = p.y;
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
