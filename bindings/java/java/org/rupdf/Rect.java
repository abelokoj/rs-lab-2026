package org.rupdf;

import java.util.Objects;

/**
 * Axis-aligned floating-point rectangle {@code [x0, y0, x1, y1]} in page coordinates.
 */
public class Rect {
    private static final float INFINITE_MIN = -1e20f;
    private static final float INFINITE_MAX = 1e20f;

    public float x0;
    public float y0;
    public float x1;
    public float y1;

    public Rect() {
        this(0.0f, 0.0f, 0.0f, 0.0f);
    }

    public Rect(float x0, float y0, float x1, float y1) {
        this.x0 = x0;
        this.y0 = y0;
        this.x1 = x1;
        this.y1 = y1;
    }

    public Rect(Rect r) {
        this(r.x0, r.y0, r.x1, r.y1);
    }

    public Rect(RectI r) {
        this(r.x0, r.y0, r.x1, r.y1);
    }

    public Rect(Quad q) {
        this(q.toRect());
    }

    public static Rect Empty() {
        return new Rect(0.0f, 0.0f, 0.0f, 0.0f);
    }

    public static Rect Infinite() {
        return new Rect(INFINITE_MIN, INFINITE_MIN, INFINITE_MAX, INFINITE_MAX);
    }

    public float width() {
        return Math.max(0.0f, x1 - x0);
    }

    public float height() {
        return Math.max(0.0f, y1 - y0);
    }

    public float centerX() {
        return (x0 + x1) * 0.5f;
    }

    public float centerY() {
        return (y0 + y1) * 0.5f;
    }

    public boolean isEmpty() {
        return x0 >= x1 || y0 >= y1;
    }

    public boolean isInfinite() {
        return x0 <= INFINITE_MIN * 0.5f && x1 >= INFINITE_MAX * 0.5f;
    }

    public boolean isValid() {
        return x0 <= x1 && y0 <= y1;
    }

    public boolean contains(float x, float y) {
        return !isEmpty() && x >= x0 && x < x1 && y >= y0 && y < y1;
    }

    public boolean contains(Point p) {
        return p != null && contains(p.x, p.y);
    }

    public boolean contains(Rect r) {
        return r != null && !isEmpty() && !r.isEmpty()
                && r.x0 >= x0 && r.x1 <= x1 && r.y0 >= y0 && r.y1 <= y1;
    }

    public boolean intersects(Rect r) {
        return r != null && !isEmpty() && !r.isEmpty()
                && x0 < r.x1 && x1 > r.x0 && y0 < r.y1 && y1 > r.y0;
    }

    public Rect union(Rect r) {
        if (r == null || r.isEmpty()) return this;
        if (isEmpty()) {
            x0 = r.x0;
            y0 = r.y0;
            x1 = r.x1;
            y1 = r.y1;
            return this;
        }
        if (r.x0 < x0) x0 = r.x0;
        if (r.y0 < y0) y0 = r.y0;
        if (r.x1 > x1) x1 = r.x1;
        if (r.y1 > y1) y1 = r.y1;
        return this;
    }

    public Rect includePoint(float x, float y) {
        if (isEmpty()) {
            x0 = x;
            y0 = y;
            x1 = x;
            y1 = y;
        } else {
            if (x < x0) x0 = x;
            if (y < y0) y0 = y;
            if (x > x1) x1 = x;
            if (y > y1) y1 = y;
        }
        return this;
    }

    public Rect intersect(Rect r) {
        if (r == null || isEmpty() || r.isEmpty()) {
            x0 = 0.0f;
            y0 = 0.0f;
            x1 = 0.0f;
            y1 = 0.0f;
            return this;
        }
        x0 = Math.max(x0, r.x0);
        y0 = Math.max(y0, r.y0);
        x1 = Math.min(x1, r.x1);
        y1 = Math.min(y1, r.y1);
        if (x0 >= x1 || y0 >= y1) {
            x0 = 0.0f;
            y0 = 0.0f;
            x1 = 0.0f;
            y1 = 0.0f;
        }
        return this;
    }

    public Rect offset(float dx, float dy) {
        if (!isEmpty() && !isInfinite()) {
            x0 += dx;
            y0 += dy;
            x1 += dx;
            y1 += dy;
        }
        return this;
    }

    public Rect inset(float dx, float dy) {
        x0 += dx;
        y0 += dy;
        x1 -= dx;
        y1 -= dy;
        return this;
    }

    public Rect transform(Matrix tm) {
        if (tm == null || isEmpty() || isInfinite()) return this;
        float[] xs = {
            x0 * tm.a + y0 * tm.c + tm.e,
            x1 * tm.a + y0 * tm.c + tm.e,
            x0 * tm.a + y1 * tm.c + tm.e,
            x1 * tm.a + y1 * tm.c + tm.e
        };
        float[] ys = {
            x0 * tm.b + y0 * tm.d + tm.f,
            x1 * tm.b + y0 * tm.d + tm.f,
            x0 * tm.b + y1 * tm.d + tm.f,
            x1 * tm.b + y1 * tm.d + tm.f
        };
        x0 = Math.min(Math.min(xs[0], xs[1]), Math.min(xs[2], xs[3]));
        x1 = Math.max(Math.max(xs[0], xs[1]), Math.max(xs[2], xs[3]));
        y0 = Math.min(Math.min(ys[0], ys[1]), Math.min(ys[2], ys[3]));
        y1 = Math.max(Math.max(ys[0], ys[1]), Math.max(ys[2], ys[3]));
        return this;
    }

    public RectI round() {
        return new RectI(
                (int) Math.floor(x0),
                (int) Math.floor(y0),
                (int) Math.ceil(x1),
                (int) Math.ceil(y1));
    }

    public Quad toQuad() {
        return Quad.fromRect(this);
    }

    public float[] toArray() {
        return new float[] {x0, y0, x1, y1};
    }

    static Rect fromArray(float[] arr) {
        if (arr == null || arr.length < 4) {
            return new Rect();
        }
        return new Rect(arr[0], arr[1], arr[2], arr[3]);
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof Rect r)) return false;
        return Float.compare(x0, r.x0) == 0
                && Float.compare(y0, r.y0) == 0
                && Float.compare(x1, r.x1) == 0
                && Float.compare(y1, r.y1) == 0;
    }

    @Override
    public int hashCode() {
        return Objects.hash(x0, y0, x1, y1);
    }

    @Override
    public String toString() {
        return "[" + x0 + " " + y0 + " " + x1 + " " + y1 + "]";
    }
}
