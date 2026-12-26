package org.rupdf;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Editable PDF document supporting page creation/deletion/reordering, low-level {@link PDFObject}
 * inspection and mutation, undo/redo journaling, redaction, baking, image rewriting, font
 * resubsetting, deduplication, recoloring, trimming, poster tiling, byte-budget auditing,
 * XFDF/FDF import/export, embedded attachments, portfolios, electronic invoices, OCR layers,
 * optional-content layers, cross-document grafting, digital signatures, and PDF/A &amp; PDF/UA
 * conformance validation.
 */
public class PDFDocument extends Document {
    public static final int ENCODING_LATIN = 0;
    public static final int ENCODING_GREEK = 1;
    public static final int ENCODING_CYRILLIC = 2;

    public static final int CJK_ORDERING_ADOBE_CNS = 0;
    public static final int CJK_ORDERING_ADOBE_GB = 1;
    public static final int CJK_ORDERING_ADOBE_JAPAN = 2;
    public static final int CJK_ORDERING_ADOBE_KOREA = 3;

    public static final int RECOLOR_GRAY = 0;
    public static final int RECOLOR_RGB = 1;
    public static final int RECOLOR_CMYK = 2;

    public static final int BOX_MEDIA = 0;
    public static final int BOX_CROP = 1;
    public static final int BOX_BLEED = 2;
    public static final int BOX_TRIM = 3;
    public static final int BOX_ART = 4;

    public static final int REDACT_IMAGE_PIXELS = 0;
    public static final int REDACT_IMAGE_REMOVE = 1;
    public static final int REDACT_IMAGE_NONE = 2;

    public static final int COLLECTION_DETAILS = 0;
    public static final int COLLECTION_TILE = 1;
    public static final int COLLECTION_HIDDEN = 2;
    public static final int COLLECTION_CUSTOM = 3;

    public static final int INVOICE_FACTUR_X = 0;
    public static final int INVOICE_ZUGFERD_2 = 1;
    public static final int INVOICE_ZUGFERD_1 = 2;
    public static final int INVOICE_XRECHNUNG = 3;
    public static final int INVOICE_ORDER_X = 4;

    /**
     * Listener interface invoked for PDF form JavaScript UI actions (alert, beep, print, mail).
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

        default AlertResult onAlert(
                String title,
                String message,
                int iconType,
                int buttonGroupType,
                boolean hasCheckbox,
                String checkboxMessage) {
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

    /** Per-category byte breakdown inside an {@link AuditReport}. */
    public static final class AuditCategory {
        public final String category;
        public final int objectCount;
        public final int totalBytes;
        public final double share;

        public AuditCategory(String category, int objectCount, int totalBytes, double share) {
            this.category = category;
            this.objectCount = objectCount;
            this.totalBytes = totalBytes;
            this.share = share;
        }
    }

    /** Structural byte-budget audit summary returned by {@link #audit()}. */
    public static final class AuditReport {
        public final int fileBytes;
        public final int totalObjects;
        public final int reachableObjects;
        public final int unusedObjects;
        public final int unusedBytes;
        public final int xrefAndOverheadBytes;
        public final List<AuditCategory> categories;

        public AuditReport(
                int fileBytes,
                int totalObjects,
                int reachableObjects,
                int unusedObjects,
                int unusedBytes,
                int xrefAndOverheadBytes,
                List<AuditCategory> categories) {
            this.fileBytes = fileBytes;
            this.totalObjects = totalObjects;
            this.reachableObjects = reachableObjects;
            this.unusedObjects = unusedObjects;
            this.unusedBytes = unusedBytes;
            this.xrefAndOverheadBytes = xrefAndOverheadBytes;
            this.categories = categories;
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

    /** Opens a PDF document from {@code path}, throwing if the file is not a PDF. */
    public static PDFDocument openPDF(String path) {
        Document doc = Document.openDocument(path);
        PDFDocument pdf = doc.asPDF();
        if (pdf == null) {
            doc.close();
            throw new RuPdfException("Document is not a PDF: " + path);
        }
        return pdf;
    }

    /** Opens a PDF document from in-memory {@code bytes}, throwing if not a PDF. */
    public static PDFDocument openPDF(byte[] bytes) {
        Document doc = Document.openDocument(bytes, "application/pdf");
        PDFDocument pdf = doc.asPDF();
        if (pdf == null) {
            doc.close();
            throw new RuPdfException("Byte array is not a PDF document");
        }
        return pdf;
    }

    @Override
    public PDFPage loadPage(int number) {
        return new PDFPage(NativeBridge.docLoadPage(requireHandle(), number));
    }

    // --- Indirect object table & root dictionaries ---

    public int countObjects() {
        return NativeBridge.pdfCountObjects(requireHandle());
    }

    /** Allocates a new indirect null object and returns its indirect {@link PDFObject} handle. */
    public PDFObject createObject() {
        return new PDFObject(NativeBridge.pdfCreateObject(requireHandle()));
    }

    public void deleteObject(int objectNumber) {
        NativeBridge.pdfDeleteObject(requireHandle(), objectNumber);
    }

    public void deleteObject(PDFObject indirectObject) {
        deleteObject(indirectObject.asIndirect());
    }

    public PDFObject addObject(PDFObject object) {
        return new PDFObject(NativeBridge.pdfAddObject(requireHandle(), object.requireHandle()));
    }

    public PDFObject addStream(byte[] data, PDFObject dict) {
        return new PDFObject(NativeBridge.pdfAddStream(
                requireHandle(), dict != null ? dict.requireHandle() : 0L, data != null ? data : new byte[0]));
    }

    public PDFObject addStream(Buffer buffer, PDFObject dict) {
        return addStream(buffer != null ? buffer.getBytes() : new byte[0], dict);
    }

    public PDFObject addStream(String content) {
        return addStream(content != null ? content.getBytes(StandardCharsets.UTF_8) : new byte[0], null);
    }

    public PDFObject addRawStream(byte[] rawData, PDFObject dict) {
        return new PDFObject(NativeBridge.pdfAddRawStream(
                requireHandle(), dict != null ? dict.requireHandle() : 0L, rawData != null ? rawData : new byte[0]));
    }

    public PDFObject addRawStream(Buffer rawBuffer, PDFObject dict) {
        return addRawStream(rawBuffer != null ? rawBuffer.getBytes() : new byte[0], dict);
    }

    public PDFObject addImage(Image image) {
        return new PDFObject(NativeBridge.pdfAddImage(requireHandle(), image.requireHandle()));
    }

    public PDFObject addSimpleFont(Font font) {
        return addSimpleFont(font, "WinAnsiEncoding");
    }

    public PDFObject addSimpleFont(Font font, int encoding) {
        String encName = switch (encoding) {
            case ENCODING_GREEK, ENCODING_CYRILLIC -> "WinAnsiEncoding";
            default -> "WinAnsiEncoding";
        };
        return addSimpleFont(font, encName);
    }

    public PDFObject addSimpleFont(Font font, String encodingName) {
        return new PDFObject(NativeBridge.pdfAddFont(
                requireHandle(), font.requireHandle(), 0, encodingName, false));
    }

    public PDFObject addFont(Font font) {
        return new PDFObject(NativeBridge.pdfAddFont(
                requireHandle(), font.requireHandle(), 1, null, false));
    }

    public PDFObject addCJKFont(Font font, int ordering, int writingMode, boolean serif) {
        String ord = switch (ordering) {
            case CJK_ORDERING_ADOBE_CNS -> "CNS1";
            case CJK_ORDERING_ADOBE_GB -> "GB1";
            case CJK_ORDERING_ADOBE_KOREA -> "Korea1";
            default -> "Japan1";
        };
        return addCJKFont(font, ord, writingMode != 0);
    }

    public PDFObject addCJKFont(Font font, String ordering, boolean vertical) {
        return new PDFObject(NativeBridge.pdfAddFont(
                requireHandle(), font.requireHandle(), 2, ordering, vertical));
    }

    public PDFObject getTrailer() {
        return new PDFObject(NativeBridge.pdfGetTrailer(requireHandle()));
    }

    public PDFObject getRoot() {
        return new PDFObject(NativeBridge.pdfGetRoot(requireHandle()));
    }

    // --- Page tree inspection & mutation ---

    @Override
    public int countPages() {
        return super.countPages();
    }

    /** Returns the page dictionary {@link PDFObject} for 0-based {@code pageNumber}. */
    public PDFObject findPage(int pageNumber) {
        return new PDFObject(NativeBridge.pdfFindPage(requireHandle(), pageNumber));
    }

    /** Creates a page dictionary (without inserting it) from {@code mediaBox}, {@code rotate}, {@code resources}, and {@code contents}. */
    public PDFObject addPage(Rect mediaBox, int rotate, PDFObject resources, Buffer contents) {
        Rect r = mediaBox != null ? mediaBox : new Rect(0, 0, 595, 842);
        PDFObject pageDict = newDictionary();
        try (PDFObject typeName = newName("Page");
             PDFObject mb = newArray()) {
            mb.push(r.x0);
            mb.push(r.y0);
            mb.push(r.x1);
            mb.push(r.y1);
            pageDict.put("Type", typeName);
            pageDict.put("MediaBox", mb);
        }
        if (rotate != 0) {
            pageDict.put("Rotate", (long) rotate);
        }
        if (resources != null) {
            pageDict.put("Resources", resources);
        } else {
            try (PDFObject emptyRes = newDictionary()) {
                pageDict.put("Resources", emptyRes);
            }
        }
        if (contents != null) {
            try (PDFObject stream = addStream(contents, null)) {
                pageDict.put("Contents", stream);
            }
        }
        return pageDict;
    }

    public PDFObject addPage(Rect mediaBox, int rotate, PDFObject resources, String contents) {
        try (Buffer buf = new Buffer()) {
            if (contents != null) {
                buf.writeBytes(contents.getBytes(StandardCharsets.ISO_8859_1));
            }
            return addPage(mediaBox, rotate, resources, contents != null ? buf : null);
        }
    }

    /** Appends a blank page of {@code (width, height)} at the end of the document. */
    public PDFObject addPage(float width, float height, int rotate) {
        return insertPage(-1, width, height, rotate);
    }

    /** Appends {@code pageDict} at the end of the document. */
    public PDFObject addPage(PDFObject pageDict) {
        return insertPage(-1, pageDict);
    }

    /** Inserts a new blank page with dimensions {@code (width, height)} at 0-based index {@code at} ({@code -1} appends). */
    public PDFObject insertPage(int at, float width, float height, int rotate) {
        return new PDFObject(NativeBridge.pdfInsertPage(requireHandle(), at, width, height, rotate));
    }

    public PDFObject insertPage(int at, Rect mediabox) {
        Rect r = mediabox != null ? mediabox : new Rect(0, 0, 595, 842);
        return insertPage(at, r.width(), r.height(), 0);
    }

    /** Inserts a prepared page dictionary {@link PDFObject} before 0-based index {@code at} ({@code -1} appends). */
    public PDFObject insertPage(int at, PDFObject pageDict) {
        return new PDFObject(NativeBridge.pdfInsertPageObject(requireHandle(), at, pageDict.requireHandle()));
    }

    public void deletePage(int at) {
        NativeBridge.pdfDeletePage(requireHandle(), at);
    }

    public void movePage(int fromIndex, int toIndex) {
        NativeBridge.pdfMovePage(requireHandle(), fromIndex, toIndex);
    }

    public void rearrangePages(int[] pageIndices) {
        NativeBridge.pdfRearrangePages(requireHandle(), pageIndices);
    }

    // --- PDFObject factories ---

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

    public PDFObject newByteString(byte[] bytes) {
        return new PDFObject(NativeBridge.pdfObjectNewByteString(
                requireHandle(), bytes != null ? bytes : new byte[0]));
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

    public PDFObject newIndirect(int objectNumber, int generation) {
        return new PDFObject(NativeBridge.pdfNewIndirect(requireHandle(), objectNumber, generation));
    }

    // --- Grafting & multi-document merging ---

    public PDFGraftMap newPDFGraftMap() {
        return new PDFGraftMap(NativeBridge.pdfGraftMapNew(requireHandle()), this);
    }

    public PDFGraftMap newGraftMap() {
        return newPDFGraftMap();
    }

    public PDFObject graftObject(PDFObject srcObject) {
        return new PDFObject(NativeBridge.pdfGraftObject(0L, 0L, requireHandle(), srcObject.requireHandle()));
    }

    public void graftPage(int pageTo, PDFDocument src, int pageFrom) {
        NativeBridge.pdfGraftPagesFrom(0L, src.requireHandle(), requireHandle(), pageTo, pageFrom, false);
    }

    /** Appends all pages of {@code src} into this document, preserving forms, outlines, layers, and labels. */
    public void mergePages(PDFDocument src) {
        NativeBridge.pdfGraftPagesFrom(0L, src.requireHandle(), requireHandle(), -1, -1, true);
    }

    /** Merges {@code srcPage} ({@code -1} for all pages) from {@code src} before {@code dstAt} ({@code -1} appends). */
    public void mergePages(int dstAt, PDFDocument src, int srcPage) {
        NativeBridge.pdfGraftPagesFrom(0L, src.requireHandle(), requireHandle(), dstAt, srcPage, true);
    }

    // --- Security, permissions, flags, saving ---

    @Override
    public boolean hasPermission(int permission) {
        return super.hasPermission(permission);
    }

    @Override
    public boolean needsPassword() {
        return super.needsPassword();
    }

    @Override
    public boolean authenticatePassword(String password) {
        return super.authenticatePassword(password);
    }

    public boolean isEncrypted() {
        return NativeBridge.pdfDocFlags(requireHandle())[0] != 0;
    }

    public boolean wasRepaired() {
        return NativeBridge.pdfDocFlags(requireHandle())[1] != 0;
    }

    public boolean hasAcroForm() {
        return NativeBridge.pdfDocFlags(requireHandle())[2] != 0;
    }

    public boolean hasXFA() {
        return NativeBridge.pdfDocFlags(requireHandle())[3] != 0;
    }

    public boolean isJsEnabled() {
        return NativeBridge.pdfDocFlags(requireHandle())[4] != 0;
    }

    public boolean isJournalEnabled() {
        return NativeBridge.pdfDocFlags(requireHandle())[5] != 0;
    }

    public int undoSteps() {
        return NativeBridge.pdfDocFlags(requireHandle())[6];
    }

    public int redoSteps() {
        return NativeBridge.pdfDocFlags(requireHandle())[7];
    }

    public boolean hasUnsavedChanges() { return NativeBridge.pdfHistoryOp(requireHandle(), 4); }
    public boolean canBeSavedIncrementally() { return NativeBridge.pdfHistoryOp(requireHandle(), 5); }

    public void save(String filename) {
        save(filename, "");
    }

    public void save(String filename, String options) {
        NativeBridge.pdfSave(requireHandle(), filename, options);
    }

    public Buffer saveToBuffer() {
        return saveToBuffer("");
    }

    public Buffer saveToBuffer(String options) {
        Buffer buf = new Buffer();
        buf.writeBytes(saveToBytes(options));
        return buf;
    }

    public byte[] saveToBytes(String options) {
        return NativeBridge.pdfSaveToBytes(requireHandle(), options);
    }

    public byte[] saveToBytes() {
        return saveToBytes("");
    }

    // --- Undo / Redo journal ---

    public void enableJournal() {
        NativeBridge.pdfJournalControl(requireHandle(), 0);
    }

    public void disableJournal() {
        NativeBridge.pdfJournalControl(requireHandle(), 1);
    }

    public boolean canUndo() { return NativeBridge.pdfHistoryOp(requireHandle(), 0); }
    public boolean canRedo() { return NativeBridge.pdfHistoryOp(requireHandle(), 1); }
    public boolean undo() { return NativeBridge.pdfHistoryOp(requireHandle(), 2); }
    public boolean redo() { return NativeBridge.pdfHistoryOp(requireHandle(), 3); }

    public String undoOperationName() {
        return NativeBridge.pdfJournalOpName(requireHandle(), false);
    }

    public String redoOperationName() {
        return NativeBridge.pdfJournalOpName(requireHandle(), true);
    }

    public void beginOperation(String operationName) {
        NativeBridge.pdfSetOperation(requireHandle(), operationName);
    }

    public void beginImplicitOperation() {
        NativeBridge.pdfJournalControl(requireHandle(), 2);
    }

    public void endOperation() {
        NativeBridge.pdfJournalControl(requireHandle(), 3);
        NativeBridge.pdfSetOperation(requireHandle(), null);
    }

    // --- Forms, protection, optimization, whole-document transforms ---

    /** Runs form calculation scripts across {@code /AcroForm /CO} fields and updates widget appearances. */
    public void calculate() {
        NativeBridge.pdfCalculate(requireHandle());
    }

    /** Flattens both annotations and interactive form widgets into page content streams. */
    public void bake() {
        bake(true, true);
    }

    /** Flattens annotations and/or form fields permanently into page content streams. */
    public void bake(boolean bakeAnnots, boolean bakeWidgets) {
        NativeBridge.pdfBake(requireHandle(), bakeAnnots, bakeWidgets);
    }

    /** Permanently applies all {@code /Redact} annotations across the document with black boxes. */
    public void redact() {
        redact(true);
    }

    /** Permanently applies all {@code /Redact} annotations across the document. */
    public void redact(boolean blackBoxes) {
        NativeBridge.pdfApplyRedactions(requireHandle(), blackBoxes);
    }

    /** Permanently applies all {@code /Redact} annotations with custom image mode and overlay text. */
    public void redact(boolean blackBoxes, int imageMode, String overlayText, boolean repeatOverlay) {
        NativeBridge.pdfRedactWithOptions(
                requireHandle(), blackBoxes, imageMode, overlayText, repeatOverlay);
    }

    /** Alias for {@link #redact(boolean)}. */
    public void applyRedactions(boolean blackBoxes) {
        redact(blackBoxes);
    }

    /** Downsamples and recompresses embedded images across the document. */
    public void rewriteImages(float targetDpi, int jpegQuality) {
        rewriteImages(targetDpi, targetDpi * 1.5f, jpegQuality);
    }

    /** Downsamples images above {@code thresholdDpi} to {@code targetDpi} and recompresses them. */
    public void rewriteImages(float targetDpi, float thresholdDpi, int jpegQuality) {
        NativeBridge.pdfRewriteImages(requireHandle(), targetDpi, thresholdDpi, jpegQuality);
    }

    /** Subsets embedded fonts to used glyphs (keeping interactive form fonts un-subsetted). */
    public int subsetFonts() {
        return subsetFonts(false);
    }

    /** Subsets embedded fonts to used glyphs and returns the number of fonts resubsetted. */
    public int subsetFonts(boolean subsetFormFonts) {
        int[] stats = NativeBridge.pdfSubsetFonts(requireHandle(), subsetFormFonts);
        return stats.length > 1 ? stats[1] : 0;
    }

    /** Merges identical indirect objects and streams across the document, returning merged object count. */
    public int deduplicate() {
        return deduplicate(true);
    }

    /** Merges identical indirect objects (and optionally streams), returning merged object count. */
    public int deduplicate(boolean includeStreams) {
        int[] stats = NativeBridge.pdfDeduplicate(requireHandle(), includeStreams);
        return stats.length > 0 ? stats[0] : 0;
    }

    /** Recolors all pages to {@link #RECOLOR_GRAY}, {@link #RECOLOR_RGB}, or {@link #RECOLOR_CMYK}. */
    public void recolor(int targetColorSpace) {
        recolor(targetColorSpace, false);
    }

    public void recolor(int targetColorSpace, boolean stripOutputIntents) {
        NativeBridge.pdfRecolor(requireHandle(), targetColorSpace, stripOutputIntents);
    }

    /** Crops pages to {@code /CropBox} and removes content completely outside it. */
    public int trim() {
        return trim(BOX_CROP, false);
    }

    /** Crops pages to {@code boxKind} ({@code BOX_*}) and optionally removes outside content. */
    public int trim(int boxKind, boolean keepOutsideContent) {
        return NativeBridge.pdfTrim(requireHandle(), boxKind, keepOutsideContent);
    }

    /** Splits every page into an {@code xDivisions} by {@code yDivisions} tiled poster grid. */
    public void poster(int xDivisions, int yDivisions) {
        poster(xDivisions, yDivisions, 0.0f, false, false);
    }

    public void poster(int xDivisions, int yDivisions, float overlap, boolean rightToLeft, boolean bottomToTop) {
        NativeBridge.pdfPoster(requireHandle(), xDivisions, yDivisions, overlap, rightToLeft, bottomToTop);
    }

    /** Produces a structural byte-budget audit report by PDF object category. */
    public AuditReport audit() {
        return audit(10);
    }

    public AuditReport audit(int topLargestCount) {
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(
                NativeBridge.pdfAuditJson(requireHandle(), topLargestCount)));
        List<Object> rawCats = JsonMini.asArray(m.get("categories"));
        List<AuditCategory> cats = new ArrayList<>(rawCats.size());
        for (Object item : rawCats) {
            Map<String, Object> c = JsonMini.asObject(item);
            cats.add(new AuditCategory(
                    JsonMini.asStringOrEmpty(c.get("category")),
                    JsonMini.asInt(c.get("object_count"), 0),
                    JsonMini.asInt(c.get("total_bytes"), 0),
                    c.get("share") instanceof Number n ? n.doubleValue() : 0.0));
        }
        return new AuditReport(
                JsonMini.asInt(m.get("file_bytes"), 0),
                JsonMini.asInt(m.get("total_objects"), 0),
                JsonMini.asInt(m.get("reachable_objects"), 0),
                JsonMini.asInt(m.get("unused_objects"), 0),
                JsonMini.asInt(m.get("unused_bytes"), 0),
                JsonMini.asInt(m.get("xref_and_overhead_bytes"), 0),
                cats);
    }

    // --- XFDF & FDF interchange ---

    /** Exports all annotations and form field values to XFDF XML. */
    public String exportXFDF() {
        return NativeBridge.pdfExportXfdf(requireHandle());
    }

    /** Alias for {@link #exportXFDF()}. */
    public String exportXfdf() {
        return exportXFDF();
    }

    /** Imports annotations and form field values from XFDF XML. */
    public void importXFDF(String xfdfXml) {
        NativeBridge.pdfImportXfdf(requireHandle(), xfdfXml);
    }

    /** Alias for {@link #importXFDF(String)}. */
    public void importXfdf(String xfdfXml) {
        importXFDF(xfdfXml);
    }

    /** Exports form field values and annotations as binary FDF bytes. */
    public byte[] exportFDF() {
        return NativeBridge.pdfExportFdf(requireHandle());
    }

    /** Imports form field values and annotations from binary FDF bytes. */
    public void importFDF(byte[] fdfBytes) {
        NativeBridge.pdfImportFdf(requireHandle(), fdfBytes);
    }

    public void importFDF(Buffer fdfBuffer) {
        importFDF(fdfBuffer.getBytes());
    }

    // --- Embedded files, portfolios, electronic invoices ---

    public int countEmbeddedFiles() {
        return getEmbeddedFileNames().length;
    }

    public String[] getEmbeddedFileNames() {
        List<Object> items = JsonMini.asArray(JsonMini.parse(
                NativeBridge.pdfListEmbeddedFilesJson(requireHandle())));
        String[] names = new String[items.size()];
        for (int i = 0; i < items.size(); i++) {
            Map<String, Object> m = JsonMini.asObject(items.get(i));
            String fname = JsonMini.asString(m.get("filename"));
            names[i] = fname != null && !fname.isEmpty() ? fname : JsonMini.asStringOrEmpty(m.get("key"));
        }
        return names;
    }

    public byte[] extractEmbeddedFile(String name) {
        return NativeBridge.pdfExtractEmbeddedFile(requireHandle(), name);
    }

    public void addEmbeddedFile(String filename, byte[] data) {
        addEmbeddedFile(new PDFFilespecParams(filename, "application/octet-stream"), data);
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

    public boolean deleteEmbeddedFile(String name) {
        return NativeBridge.pdfDeleteEmbeddedFile(requireHandle(), name);
    }

    /** Configures {@code /Catalog /Collection} portfolio view ({@code COLLECTION_*}). */
    public void setCollection(int viewMode) {
        setCollection(viewMode, null);
    }

    public void setCollection(int viewMode, String initialDocument) {
        NativeBridge.pdfSetCollection(requireHandle(), viewMode, initialDocument);
    }

    public void clearCollection() {
        NativeBridge.pdfSetCollection(requireHandle(), -1, null);
    }

    /** Embeds a Factur-X / EN 16931 XML electronic invoice into this PDF. */
    public void embedInvoice(byte[] xmlBytes) {
        embedInvoice(INVOICE_FACTUR_X, "EN 16931", xmlBytes, null);
    }

    public void embedInvoice(int standard, String profile, byte[] xmlBytes, String filename) {
        NativeBridge.pdfEmbedInvoice(requireHandle(), standard, profile, xmlBytes, filename);
    }

    // --- OCR text layer, outline writing, optional-content layers ---

    /** Overlays an invisible searchable OCR text layer on {@code pageIndex} using the built-in OCR engine. */
    public void addOcrLayer(int pageIndex) {
        addOcrLayer(pageIndex, null, 150.0f, "eng");
    }

    public void addOcrLayer(int pageIndex, OcrEngine engine, float dpi, String language) {
        long eh = engine != null ? engine.rawHandleOrZero() : 0L;
        NativeBridge.pdfAddOcrLayer(requireHandle(), pageIndex, eh, dpi, language);
    }

    /** Replaces the document's {@code /Outlines} bookmark tree. */
    public void setOutline(Outline[] outlines) {
        NativeBridge.pdfSetOutlineJson(requireHandle(), Outline.toJsonArray(outlines));
    }

    public int countLayers() {
        return readLayersRaw().size();
    }

    public String[] getLayerNames() {
        List<Object> raw = readLayersRaw();
        String[] names = new String[raw.size()];
        for (int i = 0; i < raw.size(); i++) {
            names[i] = JsonMini.asStringOrEmpty(JsonMini.asObject(raw.get(i)).get("name"));
        }
        return names;
    }

    public boolean isLayerVisible(int layerIndex) {
        List<Object> raw = readLayersRaw();
        if (layerIndex < 0 || layerIndex >= raw.size()) {
            throw new IndexOutOfBoundsException("Layer index " + layerIndex + " out of bounds (" + raw.size() + ")");
        }
        return JsonMini.asBoolean(JsonMini.asObject(raw.get(layerIndex)).get("visible"), true);
    }

    public boolean isLayerVisible(String layerName) {
        for (Object item : readLayersRaw()) {
            Map<String, Object> m = JsonMini.asObject(item);
            if (JsonMini.asStringOrEmpty(m.get("name")).equals(layerName)) {
                return JsonMini.asBoolean(m.get("visible"), true);
            }
        }
        return false;
    }

    public void setLayerVisible(int layerIndex, boolean visible) {
        NativeBridge.pdfSetLayerVisible(requireHandle(), layerIndex, null, visible);
    }

    public void setLayerVisible(String layerName, boolean visible) {
        NativeBridge.pdfSetLayerVisible(requireHandle(), -1, layerName, visible);
    }

    private List<Object> readLayersRaw() {
        return JsonMini.asArray(JsonMini.parse(NativeBridge.pdfLayersJson(requireHandle())));
    }

    // --- Signatures & conformance validation ---

    public int countSignatures() {
        return NativeBridge.pdfCountSignatures(requireHandle());
    }

    /** Signs the document incrementally using {@code signer} (PAdES B-B / SHA-256). */
    public void sign(PKCS7Signer signer, String fieldName, String reason, String location) {
        NativeBridge.pdfSign(requireHandle(), signer.requireHandle(), fieldName, reason, location);
    }

    /** Clears an existing digital signature from {@code fieldName}. */
    public void clearSignature(String fieldName) {
        NativeBridge.pdfClearSignature(requireHandle(), fieldName);
    }

    public List<PKCS7Verifier.SignatureReport> verifySignatures() {
        try (PKCS7Verifier v = new PKCS7Verifier()) {
            return v.verifyAll(this);
        }
    }

    public List<PKCS7Verifier.SignatureReport> verifySignatures(PKCS7Verifier verifier) {
        if (verifier == null) {
            return verifySignatures();
        }
        return verifier.verifyAll(this);
    }

    /** Validates basic PDF structure without requiring a specific PDF/A or PDF/UA profile. */
    public ValidationReport validate() {
        return validate(null, null);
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
