package org.rupdf;

/**
 * Native-backed {@link Device} forwarding drawing events directly to Rust ({@link DrawDevice},
 * {@link DisplayListDevice}, {@link BBoxDevice}, and {@link DocumentWriter} page devices).
 */
public class NativeDevice extends Device {
    protected NativeDevice(long handle) {
        super(handle);
    }

    @Override
    public void fillPath(
            Path path, boolean evenOdd, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceFillPath(
                requireHandle(),
                path.requireHandle(),
                evenOdd,
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                color,
                alpha);
    }

    @Override
    public void strokePath(
            Path path, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceStrokePath(
                requireHandle(),
                path.requireHandle(),
                stroke.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                color,
                alpha);
    }

    @Override
    public void fillText(
            Text text, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceFillText(
                requireHandle(),
                text.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                color,
                alpha);
    }

    @Override
    public void fillImage(Image img, Matrix ctm, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceFillImage(
                requireHandle(), img.requireHandle(), m.a, m.b, m.c, m.d, m.e, m.f, alpha);
    }

    @Override
    public void fillShade(Shade shd, Matrix ctm, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceFillShade(
                requireHandle(), shd.requireHandle(), m.a, m.b, m.c, m.d, m.e, m.f, alpha);
    }

    @Override
    public void popClip() {
        NativeBridge.deviceScopeOp(requireHandle(), 0, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void beginGroup(
            Rect area, ColorSpace cs, boolean isolated, boolean knockout, int blendmode, float alpha) {
        Rect r = area != null ? area : new Rect();
        NativeBridge.deviceScopeOp(
                requireHandle(), 1, r.x0, r.y0, r.x1, r.y1, isolated, knockout, blendmode, alpha);
    }

    @Override
    public void endGroup() {
        NativeBridge.deviceScopeOp(requireHandle(), 2, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void endMask() {
        NativeBridge.deviceScopeOp(requireHandle(), 3, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void endTile() {
        NativeBridge.deviceScopeOp(requireHandle(), 4, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void endLayer() {
        NativeBridge.deviceScopeOp(requireHandle(), 5, 0, 0, 0, 0, false, false, 0, 1.0f);
    }
}
