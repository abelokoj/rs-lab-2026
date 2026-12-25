package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Pure-Rust OCR engine handle backed by {@code rupdf_ocr::TemplateOcrEngine}.
 */
public class OcrEngine extends NativeHandle {
    /** One recognized word with bounding box and confidence score. */
    public static final class OcrWord {
        public final String text;
        public final Rect bounds;
        public final float confidence;

        public OcrWord(String text, Rect bounds, float confidence) {
            this.text = text;
            this.bounds = bounds;
            this.confidence = confidence;
        }
    }

    /** Complete OCR recognition output for a {@link Pixmap}. */
    public static final class OcrResult {
        public final String text;
        public final float meanConfidence;
        public final float skewDegrees;
        public final List<OcrWord> words;

        public OcrResult(String text, float meanConfidence, float skewDegrees, List<OcrWord> words) {
            this.text = text;
            this.meanConfidence = meanConfidence;
            this.skewDegrees = skewDegrees;
            this.words = words;
        }
    }

    private OcrEngine(long handle) {
        super(handle);
    }

    /** Creates the built-in zero-download Latin OCR engine. */
    public static OcrEngine builtinLatin() {
        return new OcrEngine(NativeBridge.ocrEngineBuiltin());
    }

    /** Runs OCR on {@code pixmap} with optional BCP 47 / Tesseract {@code language} code. */
    public OcrResult recognize(Pixmap pixmap, String language, CancelToken cancel) {
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(NativeBridge.ocrRecognizePixmapJson(
                requireHandle(),
                pixmap.requireHandle(),
                language,
                cancel != null ? cancel.rawHandleOrZero() : 0L)));
        List<Object> rawWords = JsonMini.asArray(m.get("words"));
        List<OcrWord> words = new ArrayList<>(rawWords.size());
        for (Object item : rawWords) {
            Map<String, Object> wm = JsonMini.asObject(item);
            words.add(new OcrWord(
                    JsonMini.asStringOrEmpty(wm.get("text")),
                    JsonMini.asRect(wm.get("bounds")),
                    JsonMini.asFloat(wm.get("confidence"), 0.0f)));
        }
        return new OcrResult(
                JsonMini.asStringOrEmpty(m.get("text")),
                JsonMini.asFloat(m.get("mean_confidence"), 0.0f),
                JsonMini.asFloat(m.get("skew_degrees"), 0.0f),
                words);
    }

    public OcrResult recognize(Pixmap pixmap) {
        return recognize(pixmap, "eng", null);
    }
}
