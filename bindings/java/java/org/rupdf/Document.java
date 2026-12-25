package org.rupdf;

import java.io.IOException;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Unified multi-format document handle supporting PDF, XPS, SVG, CBZ/CBR/CBT, raster images,
 * EPUB, MOBI/KF8, FB2, HTML/XHTML, Markdown, plain text, DOCX/XLSX/PPTX, ODT/ODS/ODP, and HWPX.
 */
public class Document extends NativeHandle {
    public static final String META_FORMAT = "format";
    public static final String META_ENCRYPTION = "encryption";
    public static final String META_INFO_AUTHOR = "info:Author";
    public static final String META_INFO_TITLE = "info:Title";
    public static final String META_INFO_SUBJECT = "info:Subject";
    public static final String META_INFO_KEYWORDS = "info:Keywords";
    public static final String META_INFO_CREATOR = "info:Creator";
    public static final String META_INFO_PRODUCER = "info:Producer";
    public static final String META_INFO_CREATIONDATE = "info:CreationDate";
    public static final String META_INFO_MODIFICATIONDATE = "info:ModDate";

    public static final int PERMISSION_PRINT = 'p';
    public static final int PERMISSION_COPY = 'c';
    public static final int PERMISSION_EDIT = 'm';
    public static final int PERMISSION_ANNOTATE = 'a';
    public static final int PERMISSION_FORM = 'f';
    public static final int PERMISSION_ACCESSIBILITY = 'x';
    public static final int PERMISSION_ASSEMBLE = 's';
    public static final int PERMISSION_PRINT_HQ = 'h';

    /** One document-wide parallel search hit. */
    public static final class SearchHit {
        public final int page;
        public final Quad[] quads;

        public SearchHit(int page, Quad[] quads) {
            this.page = page;
            this.quads = quads;
        }
    }

    /** Summary returned by {@link #compare(Document, Document, float)}. */
    public static final class CompareReport {
        public final boolean equal;
        public final int pageCountA;
        public final int pageCountB;
        public final int[] differingPages;

        public CompareReport(boolean equal, int pageCountA, int pageCountB, int[] differingPages) {
            this.equal = equal;
            this.pageCountA = pageCountA;
            this.pageCountB = pageCountB;
            this.differingPages = differingPages;
        }
    }

    protected Document(long handle) {
        super(handle);
    }

    /** Opens a document from a filesystem path; returns {@link PDFDocument} for PDF files. */
    public static Document openDocument(String filename) {
        long handle = NativeBridge.docOpenPath(filename);
        return wrapHandle(handle);
    }

    /** Opens a document from in-memory bytes and an optional filename/extension/MIME hint. */
    public static Document openDocument(byte[] buffer, String magic) {
        long handle = NativeBridge.docOpenBytes(buffer, magic);
        return wrapHandle(handle);
    }

    /** Opens a document from a {@link SeekableInputStream}. */
    public static Document openDocument(SeekableInputStream stream, String magic) throws IOException {
        return openDocument(stream.readAllBytes(), magic);
    }

    /**
     * Opens a partially downloaded PDF using progressive range tracking. Operations that touch
     * missing byte ranges throw {@link TryLaterException}.
     */
    public static Document openProgressive(byte[] buffer, long totalLength, int[] availableRanges, String magic) {
        long handle = NativeBridge.docOpenProgressive(buffer, totalLength, availableRanges, magic);
        return wrapHandle(handle);
    }

    private static Document wrapHandle(long handle) {
        if (NativeBridge.docIsPdf(handle)) {
            return new PDFDocument(handle);
        }
        return new Document(handle);
    }

    public boolean needsPassword() {
        return NativeBridge.docNeedsPassword(requireHandle());
    }

    public boolean authenticatePassword(String password) {
        return NativeBridge.docAuthenticatePassword(requireHandle(), password);
    }

    public int countPages() {
        return NativeBridge.docCountPages(requireHandle());
    }

    public int countChapters() {
        return 1;
    }

    public int countPages(int chapter) {
        return chapter == 0 ? countPages() : 0;
    }

    public Page loadPage(int number) {
        long h = NativeBridge.docLoadPage(requireHandle(), number);
        return isPDF() ? new PDFPage(h) : new Page(h);
    }

    public Page loadPage(Location loc) {
        return loadPage(loc.page);
    }

    public boolean isReflowable() {
        return NativeBridge.docIsReflowable(requireHandle());
    }

    public void layout(float width, float height, float em) {
        NativeBridge.docLayout(requireHandle(), width, height, em);
    }

    public String getMetaData(String key) {
        return NativeBridge.docGetMetaData(requireHandle(), key);
    }

    public boolean isPDF() {
        return NativeBridge.docIsPdf(requireHandle());
    }

    public boolean hasPermission(int permission) {
        return NativeBridge.docHasPermission(requireHandle(), permission);
    }

    public Outline[] loadOutline() {
        List<Object> arr = JsonMini.asArray(JsonMini.parse(NativeBridge.docLoadOutlineJson(requireHandle())));
        return Outline.fromJsonArray(arr);
    }

    public OutlineIterator outlineIterator() {
        return new OutlineIterator(NativeBridge.docOutlineIterator(requireHandle()));
    }

    public String getPageLabel(int pageNumber) {
        return NativeBridge.docPageLabel(requireHandle(), pageNumber);
    }

    /** Searches all pages in parallel across RuPDF's Rayon worker pool. */
    public List<SearchHit> searchAll(String needle, boolean ignoreCase, boolean wholeWords, CancelToken cancel) {
        List<Object> raw = JsonMini.asArray(JsonMini.parse(NativeBridge.docSearchAllJson(
                requireHandle(),
                needle,
                ignoreCase,
                wholeWords,
                cancel != null ? cancel.rawHandleOrZero() : 0L)));
        List<SearchHit> hits = new ArrayList<>(raw.size());
        for (Object item : raw) {
            Map<String, Object> m = JsonMini.asObject(item);
            int page = JsonMini.asInt(m.get("page"), 0);
            List<Object> qlist = JsonMini.asArray(m.get("quads"));
            Quad[] quads = new Quad[qlist.size()];
            for (int i = 0; i < qlist.size(); i++) {
                quads[i] = JsonMini.asQuad(qlist.get(i));
            }
            hits.add(new SearchHit(page, quads));
        }
        return hits;
    }

    public List<SearchHit> searchAll(String needle) {
        return searchAll(needle, true, false, null);
    }

    /** Drains non-fatal parser/rendering warnings accumulated on this document. */
    public List<String> takeWarnings() {
        List<Object> raw = JsonMini.asArray(JsonMini.parse(NativeBridge.docTakeWarningsJson(requireHandle())));
        List<String> out = new ArrayList<>(raw.size());
        for (Object item : raw) {
            String s = JsonMini.asString(item);
            if (s != null) out.add(s);
        }
        return out;
    }

    /** Compares two documents by structured text and rendered pixel appearance. */
    public static CompareReport compare(Document left, Document right, float dpi) {
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(
                NativeBridge.docCompareJson(left.requireHandle(), right.requireHandle(), dpi)));
        List<Object> pages = JsonMini.asArray(m.get("differing_pages"));
        int[] diff = new int[pages.size()];
        for (int i = 0; i < pages.size(); i++) {
            diff[i] = JsonMini.asInt(pages.get(i), 0);
        }
        return new CompareReport(
                JsonMini.asBoolean(m.get("equal"), false),
                JsonMini.asInt(m.get("page_count_a"), 0),
                JsonMini.asInt(m.get("page_count_b"), 0),
                diff);
    }
}
