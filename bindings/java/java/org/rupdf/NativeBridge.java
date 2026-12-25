package org.rupdf;

import java.nio.ByteBuffer;

/**
 * Package-private JNI entry point declarations matching {@code bindings/java/src/*.rs}.
 *
 * <p>Every method name avoids underscores and overloading so JNI symbol mangling is
 * unambiguously {@code Java_org_rupdf_NativeBridge_<methodName>}.
 */
final class NativeBridge {
    private NativeBridge() {}

    static {
        Context.init();
    }

    // Lifecycle & diagnostics
    static native boolean release(long handle);
    static native String version();
    static native long activeHandleCount();

    // CancelToken / Cookie
    static native long cancelTokenNew();
    static native void cancelTokenAbort(long handle);
    static native boolean cancelTokenIsAborted(long handle);

    // Document
    static native long docOpenPath(String path);
    static native long docOpenBytes(byte[] bytes, String magic);
    static native long docOpenProgressive(byte[] bytes, long totalLen, int[] ranges, String magic);
    static native boolean docNeedsPassword(long handle);
    static native boolean docAuthenticatePassword(long handle, String password);
    static native int docCountPages(long handle);
    static native long docLoadPage(long handle, int pageIndex);
    static native boolean docIsReflowable(long handle);
    static native void docLayout(long handle, float width, float height, float em);
    static native String docGetMetaData(long handle, String key);
    static native boolean docIsPdf(long handle);
    static native boolean docHasPermission(long handle, int permission);
    static native String docLoadOutlineJson(long handle);
    static native String docPageLabel(long handle, int pageIndex);
    static native String docSearchAllJson(long handle, String needle, boolean ignoreCase, boolean wholeWords, long cookieHandle);
    static native String docTakeWarningsJson(long handle);
    static native String docCompareJson(long leftHandle, long rightHandle, float dpi);

    // OutlineIterator
    static native long docOutlineIterator(long docHandle);
    static native String outlineIterItemJson(long handle);
    static native int outlineIterMove(long handle, int direction);
    static native void outlineIterInsert(long handle, String title, String uri, int page, boolean isOpen);
    static native void outlineIterDelete(long handle);

    // Page
    static native float[] pageGetBounds(long handle);
    static native int pageGetIndex(long handle);
    static native long pageToPixmap(
            long pageHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, boolean alpha, boolean annots, long cookieHandle);
    static native long pageToDisplayList(long pageHandle, boolean annots, long cookieHandle);
    static native void pageRun(
            long pageHandle, long deviceHandle,
            float a, float b, float c, float d, float e, float f,
            boolean annots, long cookieHandle);
    static native String pageGetLinksJson(long pageHandle);
    static native String pageSearchJson(long pageHandle, String needle);

    // DisplayList
    static native long displayListNew(float x0, float y0, float x1, float y1);
    static native float[] displayListBounds(long handle);
    static native int displayListEventCount(long handle);
    static native void displayListRun(
            long listHandle, long deviceHandle,
            float a, float b, float c, float d, float e, float f,
            long cookieHandle);
    static native long displayListToPixmap(
            long listHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, boolean alpha, long cookieHandle);

    // Buffer
    static native long bufferNew(int capacity);
    static native void bufferAppend(long handle, byte[] data);
    static native int bufferLength(long handle);
    static native byte[] bufferGetBytes(long handle);
    static native void bufferSave(long handle, String path);

    // Archive & TreeArchive
    static native long archiveOpenPath(String path);
    static native long archiveOpenBytes(byte[] bytes);
    static native long treeArchiveNew();
    static native void treeArchiveAdd(long handle, String name, byte[] data);
    static native boolean archiveHasEntry(long handle, String name);
    static native byte[] archiveReadEntry(long handle, String name);
    static native String[] archiveListEntries(long handle);

    // DocumentWriter
    static native long writerNew(String path, String format, String options);
    static native long writerBeginPage(long writerHandle, float x0, float y0, float x1, float y1);
    static native void writerEndPage(long writerHandle);
    static native void writerAddPage(long writerHandle, long listHandle);
    static native byte[] writerClose(long writerHandle);

    // ColorSpace, DefaultColorSpaces, Separations
    static native long colorSpaceDevice(int code);
    static native long colorSpaceFromIcc(byte[] profile, int components);
    static native int colorSpaceComponents(long handle);
    static native String colorSpaceName(long handle);
    static native long defaultColorSpacesNew(long grayHandle, long rgbHandle, long cmykHandle, long oiHandle);
    static native long separationsNew();
    static native void separationsAdd(long handle, String name, float r, float g, float b, int behavior);

    // Pixmap & Bitmap
    static native long pixmapNew(long csHandle, int x, int y, int w, int h, boolean alpha);
    static native void pixmapClear(long handle, int value);
    static native int[] pixmapMetrics(long handle);
    static native byte[] pixmapSamples(long handle);
    static native int[] pixmapPixelsArgb(long handle);
    static native int pixmapCopyRgbaToDirectBuffer(long handle, ByteBuffer directBuf);
    static native void pixmapGamma(long handle, float gamma);
    static native void pixmapInvert(long handle, boolean luminanceOnly);
    static native void pixmapTint(long handle, int blackRgb, int whiteRgb);
    static native void pixmapSetResolution(long handle, int xres, int yres);
    static native byte[] pixmapAsPng(long handle);
    static native byte[] pixmapAsJpeg(long handle, int quality);
    static native long pixmapToBitmap(long handle);
    static native int[] bitmapMetrics(long handle);
    static native byte[] bitmapData(long handle);

    // Font
    static native long fontNew(String nameOrPath, int index);
    static native long fontFromBytes(byte[] bytes, int index);
    static native String fontInfoJson(long handle);
    static native int fontEncodeCharacter(long handle, int unicode);
    static native float fontAdvanceGlyph(long handle, int glyphId, int wmode);

    // Image & Shade
    static native long imageFromBytes(byte[] bytes);
    static native long imageFromPixmap(long pixmapHandle);
    static native int[] imageMetrics(long handle);
    static native long imageToPixmap(long handle);
    static native long shadeNewAxial(
            long csHandle, float x0, float y0, float x1, float y1,
            float[] startColor, float[] endColor, boolean extendStart, boolean extendEnd);
    static native float[] shadeBounds(long handle);

    // Path, StrokeState, Text
    static native long pathNew();
    static native void pathOp(long handle, int op, float a, float b, float c, float d, float e, float f);
    static native void pathTransform(long handle, float a, float b, float c, float d, float e, float f);
    static native float[] pathBounds(long handle, long strokeHandle);
    static native String pathSegmentsJson(long handle);
    static native long strokeStateNew(
            int startCap, int dashCap, int endCap, int lineJoin,
            float lineWidth, float miterLimit, float dashPhase, float[] dashes);
    static native long textNew();
    static native void textShowString(
            long textHandle, long fontHandle,
            float a, float b, float c, float d, float e, float f,
            String content, int wmode);
    static native float[] textBounds(long handle);
    static native String textWalkJson(long handle);

    // NativeDevice: DrawDevice, DisplayListDevice, BBoxDevice
    static native long drawDeviceNew(long pixmapHandle);
    static native long displayListDeviceNew(float x0, float y0, float x1, float y1);
    static native long displayListDeviceFinish(long deviceHandle);
    static native long bboxDeviceNew();
    static native float[] bboxDeviceRect(long deviceHandle);
    static native void deviceClose(long deviceHandle);
    static native void deviceFillPath(
            long deviceHandle, long pathHandle, boolean evenOdd,
            float a, float b, float c, float d, float e, float f,
            long csHandle, float[] color, float alpha);
    static native void deviceStrokePath(
            long deviceHandle, long pathHandle, long strokeHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, float[] color, float alpha);
    static native void deviceFillText(
            long deviceHandle, long textHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, float[] color, float alpha);
    static native void deviceFillImage(
            long deviceHandle, long imageHandle,
            float a, float b, float c, float d, float e, float f,
            float alpha);
    static native void deviceFillShade(
            long deviceHandle, long shadeHandle,
            float a, float b, float c, float d, float e, float f,
            float alpha);
    static native void deviceScopeOp(
            long deviceHandle, int op,
            float x0, float y0, float x1, float y1,
            boolean isolated, boolean knockout, int blendMode, float alpha);

    // StructuredText
    static native long pageToStructuredText(long pageHandle, String options, long cookieHandle);
    static native long displayListToStructuredText(long listHandle, String options, long cookieHandle);
    static native String stextSearchJson(long handle, String needle);
    static native String stextHighlightJson(long handle, float ax, float ay, float bx, float by);
    static native String stextCopy(long handle, float ax, float ay, float bx, float by, int mode);
    static native String stextCopyArea(long handle, float x0, float y0, float x1, float y1);
    static native String stextFormat(long handle, int formatCode, int pageNumber);
    static native String stextWalkJson(long handle);

    // PDFDocument, PDFObject, PDFGraftMap, PDFPage, PDFAnnotation, PDFWidget
    static native long pdfNewDocument();
    static native int pdfCountObjects(long docHandle);
    static native long pdfGetTrailer(long docHandle);
    static native long pdfGetRoot(long docHandle);
    static native long pdfInsertPage(long docHandle, int at, float width, float height, int rotate);
    static native void pdfDeletePage(long docHandle, int at);
    static native void pdfRearrangePages(long docHandle, int[] order);
    static native void pdfSave(long docHandle, String path, String options);
    static native byte[] pdfSaveToBytes(long docHandle, String options);
    static native boolean pdfHistoryOp(long docHandle, int op);
    static native void pdfSetOperation(long docHandle, String name);
    static native void pdfBake(long docHandle, boolean bakeAnnots, boolean bakeWidgets);
    static native void pdfApplyRedactions(long docHandle, boolean blackBoxes);
    static native void pdfProcessContents(long docHandle, int mode);
    static native String pdfExportXfdf(long docHandle);
    static native void pdfImportXfdf(long docHandle, String xfdfXml);
    static native void pdfAttachFile(
            long docHandle, String filename, String description,
            String mimeType, String relationship, byte[] data);
    static native String pdfValidateJson(long docHandle, String pdfa, String pdfua);
    static native void pdfSetJsEnabled(long docHandle, boolean enabled);

    static native long pdfObjectNew(
            long docHandle, int kind, boolean boolVal, long intVal, double doubleVal, String strVal);
    static native long pdfAddObject(long docHandle, long objHandle);
    static native long pdfAddStream(long docHandle, long dictHandle, byte[] data);
    static native int pdfObjectKind(long handle);
    static native double pdfObjectAsDouble(long handle);
    static native String pdfObjectAsString(long handle);
    static native int pdfObjectSize(long handle);
    static native long pdfObjectGetKey(long handle, String key);
    static native long pdfObjectGetIndex(long handle, int index);
    static native void pdfObjectPutKey(long handle, String key, long valHandle);
    static native void pdfObjectPush(long handle, long valHandle);
    static native byte[] pdfObjectReadStream(long handle, boolean raw);

    static native long pdfGraftMapNew(long srcDocHandle);
    static native void pdfGraftPage(long graftHandle, long dstDocHandle, int dstAt, int srcPage);

    static native long[] pdfPageGetAnnotations(long pageHandle);
    static native long pdfPageCreateAnnotation(long pageHandle, String kindName, float x0, float y0, float x1, float y1);
    static native void pdfPageDeleteAnnotation(long annotHandle);
    static native String pdfAnnotInfoJson(long annotHandle);
    static native void pdfAnnotUpdate(
            long annotHandle, String contents, float[] rectArr,
            int flags, float opacity, float[] colorArr, float borderWidth);
    static native void pdfWidgetSetValue(long annotHandle, String value);
    static native boolean pdfWidgetToggle(long annotHandle);

    // PKCS7 digital signatures
    static native long pkcs7SignerFromPkcs12(byte[] pkcs12Bytes, String password);
    static native String pkcs7SignerNameJson(long signerHandle);
    static native void pdfSign(long docHandle, long signerHandle, String fieldName, String reason, String location);
    static native void pdfClearSignature(long docHandle, String fieldName);
    static native long pkcs7VerifierNew();
    static native void pkcs7VerifierAddRoot(long verifierHandle, byte[] certBytes);
    static native String pkcs7VerifyJson(long verifierHandle, long docHandle, String fieldName);

    // Story
    static native long storyNew(String html, String userCss, long archiveHandle, float em);
    static native float[] storyPlace(long handle, float x0, float y0, float x1, float y1);
    static native float[] storyPlaceFitted(
            long handle, float x0, float y0, float x1, float y1, int fitMode, float least, float most);
    static native void storyDraw(
            long storyHandle, long deviceHandle,
            float a, float b, float c, float d, float e, float f);
    static native boolean storyStep(long handle, int op);
    static native void storyAppendBodyElement(long handle, String tag, String text, String styleProp, String styleVal);

    // Barcode & OCR
    static native long barcodeEncodeToPixmap(String formatName, String payload, int scale);
    static native String barcodeEncodeToSvg(String formatName, String payload, int scale);
    static native String barcodeDecodeJson(long handle, boolean isPage, long cookieHandle);
    static native long ocrEngineBuiltin();
    static native String ocrRecognizePixmapJson(long engineHandle, long pixmapHandle, String language, long cookieHandle);
}
