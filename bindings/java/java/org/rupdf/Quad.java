package org.rupdf;

import java.util.Objects;

/**
 * Arbitrary four-corner quadrilateral ({@code ul, ur, ll, lr}) used for text selection, search
 * highlights, barcode outlines, and redaction regions.
 */
public class Quad {
    public float ul_x;
    public float ul_y;
    public float ur_x;
    public float ur_y;
    public float ll_x;
    public float ll_y;
    public float lr_x;
    public float lr_y;

    public Quad(
            float ul_x, float ul_y,
            float ur_x, float ur_y,
            float ll_x, float ll_y,
            float lr_x, float lr_y) {
        this.ul_x = ul_x;
        this.ul_y = ul_y;
        this.ur_x = ur_x;
        this.ur_y = ur_y;
        this.ll_x = ll_x;
        this.ll_y = ll_y;
        this.lr_x = lr_x;
        this.lr_y = lr_y;
    }

    public Quad(Point ul, Point ur, Point ll, Point lr) {
        this(ul.x, ul.y, ur.x, ur.y, ll.x, ll.y, lr.x, lr.y);
    }

    public static Quad fromRect(Rect r) {
        return new Quad(r.x0, r.y0, r.x1, r.y0, r.x0, r.y1, r.x1, r.y1);
    }

    public Point getUL() {
        return new Point(ul_x, ul_y);
    }

    public Point getUR() {
        return new Point(ur_x, ur_y);
    }

    public Point getLL() {
        return new Point(ll_x, ll_y);
    }

    public Point getLR() {
        return new Point(lr_x, lr_y);
    }

    /** Returns the axis-aligned bounding {@link Rect} of this quadrilateral. */
    public Rect toRect() {
        float x0 = Math.min(Math.min(ul_x, ur_x), Math.min(ll_x, lr_x));
        float y0 = Math.min(Math.min(ul_y, ur_y), Math.min(ll_y, lr_y));
        float x1 = Math.max(Math.max(ul_x, ur_x), Math.max(ll_x, lr_x));
        float y1 = Math.max(Math.max(ul_y, ur_y), Math.max(ll_y, lr_y));
        return new Rect(x0, y0, x1, y1);
    }

    public boolean contains(float x, float y) {
        return inTriangle(x, y, ul_x, ul_y, ur_x, ur_y, lr_x, lr_y)
                || inTriangle(x, y, ul_x, ul_y, lr_x, lr_y, ll_x, ll_y);
    }

    public boolean contains(Point p) {
        return p != null && contains(p.x, p.y);
    }

    private static boolean inTriangle(
            float px, float py, float ax, float ay, float bx, float by, float cx, float cy) {
        float d1 = (px - bx) * (ay - by) - (ax - bx) * (py - by);
        float d2 = (px - cx) * (by - cy) - (bx - cx) * (py - cy);
        float d3 = (px - ax) * (cy - ay) - (cx - ax) * (py - ay);
        boolean hasNeg = (d1 < 0) || (d2 < 0) || (d3 < 0);
        boolean hasPos = (d1 > 0) || (d2 > 0) || (d3 > 0);
        return !(hasNeg && hasPos);
    }

    /** Transforms this {@code Quad} in place by {@code tm}. */
    public Quad transform(Matrix tm) {
        Quad t = transformed(tm);
        this.ul_x = t.ul_x;
        this.ul_y = t.ul_y;
        this.ur_x = t.ur_x;
        this.ur_y = t.ur_y;
        this.ll_x = t.ll_x;
        this.ll_y = t.ll_y;
        this.lr_x = t.lr_x;
        this.lr_y = t.lr_y;
        return this;
    }

    /** Returns a new {@code Quad} transformed by {@code tm}. */
    public Quad transformed(Matrix tm) {
        return new Quad(
                ul_x * tm.a + ul_y * tm.c + tm.e, ul_x * tm.b + ul_y * tm.d + tm.f,
                ur_x * tm.a + ur_y * tm.c + tm.e, ur_x * tm.b + ur_y * tm.d + tm.f,
                ll_x * tm.a + ll_y * tm.c + tm.e, ll_x * tm.b + ll_y * tm.d + tm.f,
                lr_x * tm.a + lr_y * tm.c + tm.e, lr_x * tm.b + lr_y * tm.d + tm.f);
    }

    public float[] toArray() {
        return new float[] {ul_x, ul_y, ur_x, ur_y, ll_x, ll_y, lr_x, lr_y};
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof Quad q)) return false;
        return Float.compare(ul_x, q.ul_x) == 0
                && Float.compare(ul_y, q.ul_y) == 0
                && Float.compare(ur_x, q.ur_x) == 0
                && Float.compare(ur_y, q.ur_y) == 0
                && Float.compare(ll_x, q.ll_x) == 0
                && Float.compare(ll_y, q.ll_y) == 0
                && Float.compare(lr_x, q.lr_x) == 0
                && Float.compare(lr_y, q.lr_y) == 0;
    }

    @Override
    public int hashCode() {
        return Objects.hash(ul_x, ul_y, ur_x, ur_y, ll_x, ll_y, lr_x, lr_y);
    }

    @Override
    public String toString() {
        return "[" + ul_x + " " + ul_y + " " + ur_x + " " + ur_y + " "
                + ll_x + " " + ll_y + " " + lr_x + " " + lr_y + "]";
    }
}
