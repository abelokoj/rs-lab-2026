package org.rupdf;

import java.util.Objects;

/**
 * Integer pixel-grid bounding box {@code [x0, y0, x1, y1]}.
 */
public class RectI {
    public int x0;
    public int y0;
    public int x1;
    public int y1;

    public RectI() {
        this(0, 0, 0, 0);
    }

    public RectI(int x0, int y0, int x1, int y1) {
        this.x0 = x0;
        this.y0 = y0;
        this.x1 = x1;
        this.y1 = y1;
    }

    public RectI(RectI r) {
        this(r.x0, r.y0, r.x1, r.y1);
    }

    public RectI(Rect r) {
        this(
                (int) Math.floor(r.x0),
                (int) Math.floor(r.y0),
                (int) Math.ceil(r.x1),
                (int) Math.ceil(r.y1));
    }

    public int width() {
        return Math.max(0, x1 - x0);
    }

    public int height() {
        return Math.max(0, y1 - y0);
    }

    public boolean isEmpty() {
        return x0 >= x1 || y0 >= y1;
    }

    public boolean isValid() {
        return x0 <= x1 && y0 <= y1;
    }

    public boolean contains(int x, int y) {
        return !isEmpty() && x >= x0 && x < x1 && y >= y0 && y < y1;
    }

    public boolean contains(RectI r) {
        return r != null && !isEmpty() && !r.isEmpty()
                && r.x0 >= x0 && r.x1 <= x1 && r.y0 >= y0 && r.y1 <= y1;
    }

    public boolean intersects(RectI r) {
        return r != null && !isEmpty() && !r.isEmpty()
                && x0 < r.x1 && x1 > r.x0 && y0 < r.y1 && y1 > r.y0;
    }

    public RectI union(RectI r) {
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

    public RectI intersect(RectI r) {
        if (r == null || isEmpty() || r.isEmpty()) {
            x0 = 0;
            y0 = 0;
            x1 = 0;
            y1 = 0;
            return this;
        }
        x0 = Math.max(x0, r.x0);
        y0 = Math.max(y0, r.y0);
        x1 = Math.min(x1, r.x1);
        y1 = Math.min(y1, r.y1);
        if (x0 >= x1 || y0 >= y1) {
            x0 = 0;
            y0 = 0;
            x1 = 0;
            y1 = 0;
        }
        return this;
    }

    public RectI translate(int dx, int dy) {
        if (!isEmpty()) {
            x0 += dx;
            y0 += dy;
            x1 += dx;
            y1 += dy;
        }
        return this;
    }

    public Rect toRect() {
        return new Rect(this);
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof RectI r)) return false;
        return x0 == r.x0 && y0 == r.y0 && x1 == r.x1 && y1 == r.y1;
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
