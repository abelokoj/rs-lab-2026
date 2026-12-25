package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Editable PDF document supporting page creation/deletion/reordering, low-level {@link PDFObject}
 * inspection and mutation, undo/redo history, redaction, baking, XFDF import/export, embedded
 * attachments, cross-document grafting, digital signatures, and PDF/A / PDF/UA validation.
 */
public class PDFDocument extends Document {
    /**
     * Listener interface invoked for PDF form JavaScript UI actions (alert, beep, print, mail).
     * Mirrors {@code com.artifex.mupdf.fitz.PDFDocument.JsEventListener}.
     */
    public interface JsEventListener {
        /** Result payload returned by {@link #onAlert}. */
        final class AlertResult {
            public int buttonPressed;
            public boolean checkboxChecked;

            public AlertResult(int buttonPressed, boolean checkboxChecked) {
                this.buttonPressed = buttonPressed;
                this.checkboxChecked = checkboxChecked;
            }
        }

        default AlertResult onAlert(String title, String message, int iconType, int buttonGroupType, boolean hasCheckbox, String checkboxMessage) {
            return new AlertResult(1, false);
        }

        default void onBeep() {}

        default void onPrint() {}

        default void onLaunchUrl(String url) {}
    }

    /** One validation issue reported by {@link #validate(String, String)}. */
    public static final class ValidationViolation {
        public final String standard;
        public final String clause;
        public final String message;

        public ValidationViolation(String standard, String clause, String message) {
            this.standard = standard;
            this.clause = clause;
            this.message = message;
        }
    }

    /** Result of {@link #validate(String, String)}. */
    public static final class ValidationReport {
        public final boolean conformant;
        public final List<ValidationViolation> violations;

        public ValidationReport(boolean conformant, List<ValidationViolation> violations) {
            this.conformant = conformant;
            this.violations = violations;
        }
    }

    private JsEventListener jsEventListener;

    /** Creates a brand-new empty PDF document. */
    public PDFDocument() {
        super(NativeBridge.pdfNewDocument());
    }

    PDFDocument(long handle) {
        super(handle);
    }

    @Override
    public PDFPage loadPage(int number) {
        return new PDFPage(NativeBridge.docLoadPage(requireHandle(), number));
    }

    public int countObjects() {
        return NativeBridge.pdfCountObjects(requireHandle());
    }

    public PDFObject getTrailer() {
        return new PDFObject(NativeBridge.pdfGetTrailer(requireHandle()));
    }

    public PDFObject getRoot() {
        return new PDFObject(NativeBridge.pdfGetRoot(requireHandle()));
    }

    /** Inserts a new blank page with dimensions {@code (width, height)} at 0-based index {@code at} ({@code -1} appends). */
    public PDFObject insertPage(int at, float width, float height, int rotate) {
        return new PDFObject(NativeBridge.pdfInsertPage(requireHandle(), at, width, height, rotate));
    }

    public PDFObject insertPage(int at, Rect mediabox) {
        Rect r = mediabox != null ? mediabox : new Rect(0, 0, 595, 842);
        return insertPage(at, r.width(), r.height(), 0);
    }

    public void deletePage(int at) {
        NativeBridge.pdfDeletePage(requireHandle(), at);
    }

    public void rearrangePages(int[] pageIndices) {
        NativeBridge.pdfRearrangePages(requireHandle(), pageIndices);
    }

    public PDFObject newNull() {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_NULL, false, 0, 0.0, null));
    }

    public PDFObject newBoolean(boolean value) {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_BOOL, value, 0, 0.0, null));
    }

    public PDFObject newInteger(long value) {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_INT, false, value, 0.0, null));
    }

    public PDFObject newReal(double value) {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_REAL, false, 0, value, null));
    }

    public PDFObject newString(String value) {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_STRING, false, 0, 0.0, value));
    }

    public PDFObject newName(String value) {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_NAME, false, 0, 0.0, value));
    }

    public PDFObject newArray() {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_ARRAY, false, 0, 0.0, null));
    }

    public PDFObject newDictionary() {
        return new PDFObject(NativeBridge.pdfObjectNew(requireHandle(), PDFObject.KIND_DICT, false, 0, 0.0, null));
    }

    public PDFObject addObject(PDFObject object) {
        return new PDFObject(NativeBridge.pdfAddObject(requireHandle(), object.requireHandle()));
    }

    public PDFObject addStream(byte[] data, PDFObject dict) {
        return new PDFObject(NativeBridge.pdfAddStream(
                requireHandle(), dict != null ? dict.requireHandle() : 0L, data));
    }

    public PDFGraftMap newPDFGraftMap() {
        return new PDFGraftMap(NativeBridge.pdfGraftMapNew(requireHandle()));
    }

    public void save(String filename, String options) {
        NativeBridge.pdfSave(requireHandle(), filename, options);
    }

    public byte[] saveToBytes(String options) {
        return NativeBridge.pdfSaveToBytes(requireHandle(), options);
    }

    public byte[] saveToBytes() {
        return saveToBytes("");
    }

    public boolean canUndo() { return NativeBridge.pdfHistoryOp(requireHandle(), 0); }
    public boolean canRedo() { return NativeBridge.pdfHistoryOp(requireHandle(), 1); }
    public boolean undo() { return NativeBridge.pdfHistoryOp(requireHandle(), 2); }
    public boolean redo() { return NativeBridge.pdfHistoryOp(requireHandle(), 3); }
    public boolean hasUnsavedChanges() { return NativeBridge.pdfHistoryOp(requireHandle(), 4); }
    public boolean canBeSavedIncrementally() { return NativeBridge.pdfHistoryOp(requireHandle(), 5); }

    public void beginOperation(String operationName) {
        NativeBridge.pdfSetOperation(requireHandle(), operationName);
    }

    public void endOperation() {
        NativeBridge.pdfSetOperation(requireHandle(), null);
    }

    /** Flattens annotations and/or form fields permanently into page content streams. */
    public void bake(boolean bakeAnnots, boolean bakeWidgets) {
        NativeBridge.pdfBake(requireHandle(), bakeAnnots, bakeWidgets);
    }

    /** Permanently applies all {@code /Redact} annotations across the document. */
    public void applyRedactions(boolean blackBoxes) {
        NativeBridge.pdfApplyRedactions(requireHandle(), blackBoxes);
    }

    /** Exports all annotations and form field values to XFDF XML. */
    public String exportXfdf() {
        return NativeBridge.pdfExportXfdf(requireHandle());
    }

    /** Imports annotations and form field values from XFDF XML. */
    public void importXfdf(String xfdfXml) {
        NativeBridge.pdfImportXfdf(requireHandle(), xfdfXml);
    }

    /** Embeds and attaches a file described by {@code params}. */
    public void addEmbeddedFile(PDFFilespecParams params, byte[] data) {
        NativeBridge.pdfAttachFile(
                requireHandle(),
                params.filename,
                params.description,
                params.mimeType,
                params.relationship,
                data);
    }

    /** Signs the document incrementally using {@code signer} (PAdES B-B / SHA-256). */
    public void sign(PKCS7Signer signer, String fieldName, String reason, String location) {
        NativeBridge.pdfSign(requireHandle(), signer.requireHandle(), fieldName, reason, location);
    }

    /** Clears an existing digital signature from {@code fieldName}. */
    public void clearSignature(String fieldName) {
        NativeBridge.pdfClearSignature(requireHandle(), fieldName);
    }

    /** Validates PDF structure and optional PDF/A ({@code "1b","2b","2u","3b","4"}) / PDF/UA ({@code "1","2"}) profiles. */
    public ValidationReport validate(String pdfALevel, String pdfUaLevel) {
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(
                NativeBridge.pdfValidateJson(requireHandle(), pdfALevel, pdfUaLevel)));
        boolean ok = JsonMini.asBoolean(m.get("conformant"), false);
        List<Object> raw = JsonMini.asArray(m.get("violations"));
        List<ValidationViolation> list = new ArrayList<>(raw.size());
        for (Object item : raw) {
            Map<String, Object> v = JsonMini.asObject(item);
            list.add(new ValidationViolation(
                    JsonMini.asStringOrEmpty(v.get("standard")),
                    JsonMini.asStringOrEmpty(v.get("clause")),
                    JsonMini.asStringOrEmpty(v.get("message"))));
        }
        return new ValidationReport(ok, list);
    }

    public void enableJs() {
        NativeBridge.pdfSetJsEnabled(requireHandle(), true);
    }

    public void disableJs() {
        NativeBridge.pdfSetJsEnabled(requireHandle(), false);
    }

    public void setJsEventListener(JsEventListener listener) {
        this.jsEventListener = listener;
    }

    public JsEventListener getJsEventListener() {
        return jsEventListener;
    }
}
