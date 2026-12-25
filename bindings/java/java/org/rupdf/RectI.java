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
        this((int) Math.floor(r.x0), (int) Math.floor(r.y0), (int) Math.ceil(r.x1), (int) Math.ceil(r.y1));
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

    public RectI union(RectI r) {
        if (r.isEmpty()) return this;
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
