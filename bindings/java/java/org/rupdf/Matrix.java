package org.rupdf;

import java.util.Objects;

/**
 * 2D affine transformation matrix {@code [a b c d e f]}.
 */
public class Matrix {
    public float a;
    public float b;
    public float c;
    public float d;
    public float e;
    public float f;

    public Matrix() {
        this(1.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f);
    }

    public Matrix(float a, float b, float c, float d, float e, float f) {
        this.a = a;
        this.b = b;
        this.c = c;
        this.d = d;
        this.e = e;
        this.f = f;
    }

    public Matrix(float a, float b, float c, float d) {
        this(a, b, c, d, 0.0f, 0.0f);
    }

    public Matrix(float sx, float sy) {
        this(sx, 0.0f, 0.0f, sy, 0.0f, 0.0f);
    }

    public Matrix(float s) {
        this(s, 0.0f, 0.0f, s, 0.0f, 0.0f);
    }

    public Matrix(Matrix copy) {
        this(copy.a, copy.b, copy.c, copy.d, copy.e, copy.f);
    }

    public static Matrix Identity() {
        return new Matrix(1.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f);
    }

    public static Matrix Scale(float x) {
        return new Matrix(x, 0.0f, 0.0f, x, 0.0f, 0.0f);
    }

    public static Matrix Scale(float sx, float sy) {
        return new Matrix(sx, 0.0f, 0.0f, sy, 0.0f, 0.0f);
    }

    public static Matrix Translate(float tx, float ty) {
        return new Matrix(1.0f, 0.0f, 0.0f, 1.0f, tx, ty);
    }

    public static Matrix Rotate(float degrees) {
        double rad = Math.toRadians(degrees);
        float s = (float) Math.sin(rad);
        float c = (float) Math.cos(rad);
        return new Matrix(c, s, -s, c, 0.0f, 0.0f);
    }

    public Matrix concat(Matrix rhs) {
        float na = a * rhs.a + b * rhs.c;
        float nb = a * rhs.b + b * rhs.d;
        float nc = c * rhs.a + d * rhs.c;
        float nd = c * rhs.b + d * rhs.d;
        float ne = e * rhs.a + f * rhs.c + rhs.e;
        float nf = e * rhs.b + f * rhs.d + rhs.f;
        this.a = na;
        this.b = nb;
        this.c = nc;
        this.d = nd;
        this.e = ne;
        this.f = nf;
        return this;
    }

    public Matrix scale(float sx, float sy) {
        a *= sx;
        b *= sx;
        c *= sy;
        d *= sy;
        return this;
    }

    public Matrix scale(float s) {
        return scale(s, s);
    }

    public Matrix preScale(float sx, float sy) {
        Matrix lhs = Scale(sx, sy).concat(this);
        this.a = lhs.a;
        this.b = lhs.b;
        this.c = lhs.c;
        this.d = lhs.d;
        this.e = lhs.e;
        this.f = lhs.f;
        return this;
    }

    public Matrix translate(float tx, float ty) {
        e += tx * a + ty * c;
        f += tx * b + ty * d;
        return this;
    }

    public Matrix preTranslate(float tx, float ty) {
        this.e += tx;
        this.f += ty;
        return this;
    }

    public Matrix rotate(float degrees) {
        return concat(Rotate(degrees));
    }

    public Matrix preRotate(float degrees) {
        Matrix lhs = Rotate(degrees).concat(this);
        this.a = lhs.a;
        this.b = lhs.b;
        this.c = lhs.c;
        this.d = lhs.d;
        this.e = lhs.e;
        this.f = lhs.f;
        return this;
    }

    public float determinant() {
        return a * d - b * c;
    }

    /** Returns the inverse of this matrix, or {@code null} if singular. */
    public Matrix invert() {
        float det = determinant();
        if (Math.abs(det) < 1e-12f || !Float.isFinite(det)) {
            return null;
        }
        float invDet = 1.0f / det;
        float na = d * invDet;
        float nb = -b * invDet;
        float nc = -c * invDet;
        float nd = a * invDet;
        float ne = -(e * na + f * nc);
        float nf = -(e * nb + f * nd);
        return new Matrix(na, nb, nc, nd, ne, nf);
    }

    public boolean isIdentity() {
        return a == 1.0f && b == 0.0f && c == 0.0f && d == 1.0f && e == 0.0f && f == 0.0f;
    }

    public boolean isRectilinear() {
        return (Math.abs(b) < 1e-6f && Math.abs(c) < 1e-6f)
                || (Math.abs(a) < 1e-6f && Math.abs(d) < 1e-6f);
    }

    public float[] toArray() {
        return new float[] {a, b, c, d, e, f};
    }

    @Override
    public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof Matrix m)) return false;
        return Float.compare(a, m.a) == 0
                && Float.compare(b, m.b) == 0
                && Float.compare(c, m.c) == 0
                && Float.compare(d, m.d) == 0
                && Float.compare(e, m.e) == 0
                && Float.compare(f, m.f) == 0;
    }

    @Override
    public int hashCode() {
        return Objects.hash(a, b, c, d, e, f);
    }

    @Override
    public String toString() {
        return "[" + a + " " + b + " " + c + " " + d + " " + e + " " + f + "]";
    }
}
