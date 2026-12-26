package org.rupdf;

import java.util.Objects;

/**
 * Mutable 2D floating-point coordinate in PDF/page point space.
 */
public class Point {
    public float x;
    public float y;

    public Point() {
        this(0.0f, 0.0f);
    }

    public Point(float x, float y) {
        this.x = x;
        this.y = y;
    }

    public Point(Point p) {
        this(p.x, p.y);
    }

    public Point offset(float dx, float dy) {
        this.x += dx;
        this.y += dy;
        return this;
    }

    public float distanceTo(Point other) {
        float dx = other.x - x;
        float dy = other.y - y;
        return (float) Math.hypot(dx, dy);
    }

    /** Transforms this point in place by affine matrix {@code tm}. */
    public Point transform(Matrix tm) {
        float nx = x * tm.a + y * tm.c + tm.e;
        float ny = x * tm.b + y * tm.d + tm.f;
        this.x = nx;
        this.y = ny;
        return this;
    }

    /** Returns a new {@code Point} transformed by {@code tm} without mutating this point. */
    public Point transformed(Matrix tm) {
        return new Point(this).transform(tm);
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof Point other)) return false;
        return Float.compare(x, other.x) == 0 && Float.compare(y, other.y) == 0;
    }

    @Override
    public int hashCode() {
        return Objects.hash(x, y);
    }

    @Override
    public String toString() {
        return "[" + x + " " + y + "]";
    }
}
