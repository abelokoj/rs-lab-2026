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
    public void clipPath(Path path, boolean evenOdd, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceClipPath(
                requireHandle(), path.requireHandle(), 0L, evenOdd, m.a, m.b, m.c, m.d, m.e, m.f);
    }

    @Override
    public void clipStrokePath(Path path, StrokeState stroke, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceClipPath(
                requireHandle(),
                path.requireHandle(),
                stroke.requireHandle(),
                false,
                m.a, m.b, m.c, m.d, m.e, m.f);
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
    public void strokeText(
            Text text, StrokeState stroke, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceTextOp(
                requireHandle(),
                0,
                text.requireHandle(),
                stroke.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                color,
                alpha);
    }

    @Override
    public void clipText(Text text, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceTextOp(
                requireHandle(), 1, text.requireHandle(), 0L, m.a, m.b, m.c, m.d, m.e, m.f, 0L, null, 1.0f);
    }

    @Override
    public void clipStrokeText(Text text, StrokeState stroke, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceTextOp(
                requireHandle(),
                2,
                text.requireHandle(),
                stroke.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                0L,
                null,
                1.0f);
    }

    @Override
    public void ignoreText(Text text, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceTextOp(
                requireHandle(), 3, text.requireHandle(), 0L, m.a, m.b, m.c, m.d, m.e, m.f, 0L, null, 1.0f);
    }

    @Override
    public void fillImage(Image img, Matrix ctm, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceFillImage(
                requireHandle(), img.requireHandle(), m.a, m.b, m.c, m.d, m.e, m.f, alpha);
    }

    @Override
    public void fillImageMask(
            Image img, Matrix ctm, ColorSpace cs, float[] color, float alpha, int colorProof) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceImageMaskOp(
                requireHandle(),
                0,
                img.requireHandle(),
                m.a, m.b, m.c, m.d, m.e, m.f,
                cs != null ? cs.requireHandle() : 0L,
                color,
                alpha);
    }

    @Override
    public void clipImageMask(Image img, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceImageMaskOp(
                requireHandle(), 1, img.requireHandle(), m.a, m.b, m.c, m.d, m.e, m.f, 0L, null, 1.0f);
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
    public void beginMask(Rect area, boolean luminosity, ColorSpace cs, float[] backdropColor, int colorProof) {
        Rect r = area != null ? area : new Rect();
        NativeBridge.deviceBeginMask(
                requireHandle(),
                r.x0, r.y0, r.x1, r.y1,
                luminosity,
                cs != null ? cs.requireHandle() : 0L,
                backdropColor);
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
    public int beginTile(Rect area, Rect view, float xstep, float ystep, Matrix ctm, int id) {
        Rect a = area != null ? area : new Rect();
        Rect v = view != null ? view : a;
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.deviceBeginTile(
                requireHandle(),
                a.x0, a.y0, a.x1, a.y1,
                v.x0, v.y0, v.x1, v.y1,
                xstep, ystep,
                m.a, m.b, m.c, m.d, m.e, m.f,
                id);
        return 0;
    }

    @Override
    public void endTile() {
        NativeBridge.deviceScopeOp(requireHandle(), 4, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void beginLayer(String layerName) {
        NativeBridge.deviceBeginNamed(requireHandle(), false, layerName, 0);
    }

    @Override
    public void endLayer() {
        NativeBridge.deviceScopeOp(requireHandle(), 5, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void beginStructure(String standardRole, String rawRole, int index) {
        String label = rawRole != null && !rawRole.isEmpty() ? rawRole : standardRole;
        NativeBridge.deviceBeginNamed(requireHandle(), true, label, index);
    }

    @Override
    public void endStructure() {
        NativeBridge.deviceScopeOp(requireHandle(), 6, 0, 0, 0, 0, false, false, 0, 1.0f);
    }

    @Override
    public void setDefaultColorSpaces(DefaultColorSpaces defaultColorSpaces) {
        if (defaultColorSpaces != null) {
            NativeBridge.deviceSetDefaultColorSpaces(requireHandle(), defaultColorSpaces.requireHandle());
        }
    }
}
