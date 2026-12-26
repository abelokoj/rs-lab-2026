package org.rupdf;

/**
 * Reflowable HTML + CSS layout story for flowing rich markup across arbitrary page rectangles
 * into a {@link Device} or {@link DocumentWriter}.
 */
public class Story extends NativeHandle {
    public static final int FIT_SCALE = 0;
    public static final int FIT_WIDTH = 1;
    public static final int FIT_HEIGHT = 2;

    /** Result of {@link #place(Rect)} or {@link #placeFitted}. */
    public static final class PlaceResult {
        public final boolean more;
        public final Rect filled;
        public final float scale;

        public PlaceResult(boolean more, Rect filled, float scale) {
            this.more = more;
            this.filled = filled;
            this.scale = scale;
        }
    }

    public Story(String html, String userCss, Archive archive, float em) {
        super(NativeBridge.storyNew(html, userCss, archive != null ? archive.rawHandleOrZero() : 0L, em));
    }

    public Story(String html, String userCss, float em) {
        this(html, userCss, null, em);
    }

    public Story(String html) {
        this(html, "", null, 12.0f);
    }

    public Story(Buffer htmlBuffer, String userCss, Archive archive, float em) {
        this(htmlBuffer.asString(), userCss, archive, em);
    }

    public Story(Buffer htmlBuffer, String userCss, float em) {
        this(htmlBuffer.asString(), userCss, null, em);
    }

    /** Returns an editable {@link DOM} snapshot of this story's parsed HTML document tree. */
    public DOM document() {
        return new DOM(NativeBridge.storyGetDom(requireHandle()));
    }

    /** Places the next unlaid slice of the story into {@code where}. */
    public PlaceResult place(Rect where) {
        float[] res = NativeBridge.storyPlace(requireHandle(), where.x0, where.y0, where.x1, where.y1);
        return new PlaceResult(res[0] > 0.5f, new Rect(res[1], res[2], res[3], res[4]), res[5]);
    }

    /** Places the story using an automatic fit strategy ({@code FIT_SCALE}, {@code FIT_WIDTH}, {@code FIT_HEIGHT}). */
    public PlaceResult placeFitted(Rect where, int fitMode, float least, float most) {
        float[] res = NativeBridge.storyPlaceFitted(
                requireHandle(), where.x0, where.y0, where.x1, where.y1, fitMode, least, most);
        return new PlaceResult(res[0] > 0.5f, new Rect(res[1], res[2], res[3], res[4]), res[5]);
    }

    /** Draws the most recently placed slice into {@code dev} with affine transform {@code ctm}. */
    public void draw(Device dev, Matrix ctm) {
        Matrix m = ctm != null ? ctm : Matrix.Identity();
        NativeBridge.storyDraw(requireHandle(), dev.requireHandle(), m.a, m.b, m.c, m.d, m.e, m.f);
    }

    public void draw(Device dev) {
        draw(dev, Matrix.Identity());
    }

    /** Advances past the currently placed slice; returns {@code true} if the story is finished. */
    public boolean advance() {
        return NativeBridge.storyStep(requireHandle(), 0);
    }

    /** Returns {@code true} if all content of the story has been placed and advanced past. */
    public boolean isFinished() {
        return NativeBridge.storyStep(requireHandle(), -1);
    }

    /** Resets layout back to the beginning of the story. */
    public void reset() {
        NativeBridge.storyStep(requireHandle(), 1);
    }

    /** Appends an HTML element to the document {@code <body>} with optional text and inline style. */
    public void appendBodyElement(String tag, String text, String styleProperty, String styleValue) {
        NativeBridge.storyAppendBodyElement(requireHandle(), tag, text, styleProperty, styleValue);
    }
}
