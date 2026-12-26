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

    // Lifecycle & diagnostics (doc.rs)
    static native boolean release(long handle);
    static native String version();
    static native long activeHandleCount();

    // CancelToken / Cookie (doc.rs)
    static native long cancelTokenNew();
    static native void cancelTokenAbort(long handle);
    static native boolean cancelTokenIsAborted(long handle);
    static native int[] cookieMetrics(long handle);
    static native void cookieUpdate(long handle, int op, int value);

    // Document (doc.rs)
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
    static native void docSetMetaData(long handle, String key, String value);
    static native String docResolveLinkJson(long handle, String uri);
    static native boolean docIsPdf(long handle);
    static native boolean docHasPermission(long handle, int permission);
    static native String docLoadOutlineJson(long handle);
    static native String docPageLabel(long handle, int pageIndex);
    static native String docSearchAllJson(long handle, String needle, boolean ignoreCase, boolean wholeWords, long cookieHandle);
    static native String docTakeWarningsJson(long handle);
    static native String docCompareJson(long leftHandle, long rightHandle, float dpi);

    // OutlineIterator (doc.rs)
    static native long docOutlineIterator(long docHandle);
    static native String outlineIterItemJson(long handle);
    static native int outlineIterMove(long handle, int direction);
    static native void outlineIterInsert(long handle, String title, String uri, int page, boolean isOpen);
    static native void outlineIterDelete(long handle);

    // Page (doc.rs)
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

    // DisplayList (doc.rs)
    static native long displayListNew(float x0, float y0, float x1, float y1);
    static native float[] displayListBounds(long handle);
    static native int displayListEventCount(long handle);
    static native String displayListSearchJson(long handle, String needle);
    static native void displayListRun(
            long listHandle, long deviceHandle,
            float a, float b, float c, float d, float e, float f,
            long cookieHandle);
    static native long displayListToPixmap(
            long listHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, boolean alpha, long cookieHandle);

    // Buffer (doc.rs)
    static native long bufferNew(int capacity);
    static native void bufferAppend(long handle, byte[] data);
    static native int bufferLength(long handle);
    static native byte[] bufferGetBytes(long handle);
    static native void bufferSave(long handle, String path);
    static native int bufferReadByte(long handle, int offset);
    static native byte[] bufferReadSlice(long handle, int offset, int length);
    static native void bufferTruncate(long handle, int newLength);

    // Archive, TreeArchive, MultiArchive (doc.rs)
    static native long archiveOpenPath(String path);
    static native long archiveOpenBytes(byte[] bytes);
    static native long treeArchiveNew();
    static native void treeArchiveAdd(long handle, String name, byte[] data);
    static native boolean archiveHasEntry(long handle, String name);
    static native byte[] archiveReadEntry(long handle, String name);
    static native String[] archiveListEntries(long handle);
    static native int archiveCountEntries(long handle);
    static native long multiArchiveNew();
    static native void multiArchiveMount(long multiHandle, long subArchiveHandle, String prefix);

    // DocumentWriter (doc.rs)
    static native long writerNew(String path, String format, String options);
    static native long writerBeginPage(long writerHandle, float x0, float y0, float x1, float y1);
    static native void writerEndPage(long writerHandle);
    static native void writerAddPage(long writerHandle, long listHandle);
    static native byte[] writerClose(long writerHandle);

    // DOM & BarcodeInfo (dom_ext.rs)
    static native long domParse(byte[] bytes, boolean strictXml);
    static native long storyGetDom(long storyHandle);
    static native int domNavigate(long handle, int nodeId, int op);
    static native int domFind(long handle, int nodeId, boolean isNext, String tag, String attr, String val);
    static native int domNodeKind(long handle, int nodeId);
    static native String domGetTag(long handle, int nodeId);
    static native String domGetText(long handle, int nodeId);
    static native void domSetText(long handle, int nodeId, String text);
    static native String domGetAttribute(long handle, int nodeId, String name);
    static native String domGetAttributesJson(long handle, int nodeId);
    static native void domSetAttribute(long handle, int nodeId, String name, String value, boolean isStyle);
    static native String domRemoveAttribute(long handle, int nodeId, String name);
    static native int domCreateNode(long handle, String tagOrText, boolean isText);
    static native int domMutate(long handle, int targetId, int otherId, int op);
    static native String domSerialize(long handle, int nodeId);
    static native String barcodeEncodeInfoJson(String formatName, byte[] payloadBytes, int scale);
    static native long barcodeEncodeBytesToPixmap(String formatName, byte[] payloadBytes, int scale);
    static native String barcodeEncodeBytesToSvg(String formatName, byte[] payloadBytes, int scale);
    static native long barcodeEncodeToDisplayList(
            String formatName, byte[] payloadBytes, float x0, float y0, float x1, float y1);
    static native String barcodeDecodeFullJson(long handle, int sourceKind, long cookieHandle);

    // ColorSpace, DefaultColorSpaces, Separations (graphics.rs)
    static native long colorSpaceDevice(int code);
    static native long colorSpaceFromIcc(byte[] profile, int components);
    static native int colorSpaceComponents(long handle);
    static native String colorSpaceName(long handle);
    static native float[] colorSpaceConvert(long srcCsHandle, float[] srcValues, long dstCsHandle);
    static native long defaultColorSpacesNew(long grayHandle, long rgbHandle, long cmykHandle, long oiHandle);
    static native long separationsNew();
    static native void separationsAdd(long handle, String name, float r, float g, float b, int behavior);

    // Pixmap & Bitmap (graphics.rs)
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
    static native int[] pixmapResolution(long handle);
    static native long pixmapColorSpace(long handle);
    static native int pixmapGetSample(long handle, int x, int y, int channel);
    static native void pixmapSetSample(long handle, int x, int y, int channel, int value);
    static native float pixmapDetectSkew(long handle);
    static native long pixmapDeskew(long handle);
    static native float[] pixmapDetectDocument(long handle);
    static native long pixmapWarp(long handle, float[] quadArr, int width, int height);
    static native long pixmapAutowarp(long handle);
    static native long pixmapScale(long handle, int width, int height);
    static native long pixmapConvert(long handle, long dstCsHandle, int intent, boolean blackPoint, int overprint);
    static native long pixmapCrop(long handle, int x0, int y0, int x1, int y1);
    static native long pixmapSubsample(long handle, int shift);
    static native long pixmapToOpaque(long handle);
    static native byte[] pixmapDigest(long handle);
    static native byte[] pixmapAsPnm(long handle);
    static native byte[] pixmapAsPam(long handle);
    static native int[] bitmapMetrics(long handle);
    static native byte[] bitmapData(long handle);

    // Font (graphics.rs)
    static native long fontNew(String nameOrPath, int index);
    static native long fontFromBytes(byte[] bytes, int index);
    static native String fontInfoJson(long handle);
    static native int fontEncodeCharacter(long handle, int unicode);
    static native float fontAdvanceGlyph(long handle, int glyphId, int wmode);
    static native float[] fontGlyphBBox(long handle, int glyphId);
    static native long fontGlyphOutline(long handle, int glyphId);
    static native int[] fontShapeGlyphs(long handle, String text);

    // Image & Shade (graphics.rs)
    static native long imageFromBytes(byte[] bytes);
    static native long imageOpenPath(String path);
    static native long imageColorSpace(long handle);
    static native long imageFromPixmap(long pixmapHandle);
    static native int[] imageMetrics(long handle);
    static native long imageToPixmap(long handle);
    static native long shadeNewAxial(
            long csHandle, float x0, float y0, float x1, float y1,
            float[] startColor, float[] endColor, boolean extendStart, boolean extendEnd);
    static native float[] shadeBounds(long handle);
    static native long shadeNewRadial(
            long csHandle, float x0, float y0, float r0, float x1, float y1, float r1,
            float[] startColor, float[] endColor, boolean extendStart, boolean extendEnd);
    static native long shadeColorSpace(long handle);

    // Path, StrokeState, Text (graphics.rs)
    static native long pathNew();
    static native long pathClone(long handle);
    static native int pathCountSegments(long handle);
    static native void pathOp(long handle, int op, float a, float b, float c, float d, float e, float f);
    static native void pathTransform(long handle, float a, float b, float c, float d, float e, float f);
    static native float[] pathBounds(long handle, long strokeHandle);
    static native String pathSegmentsJson(long handle);
    static native long strokeStateNew(
            int startCap, int dashCap, int endCap, int lineJoin,
            float lineWidth, float miterLimit, float dashPhase, float[] dashes);
    static native int[] strokeStateCapsJoin(long handle);
    static native float[] strokeStateFloats(long handle);
    static native long textNew();
    static native void textShowString(
            long textHandle, long fontHandle,
            float a, float b, float c, float d, float e, float f,
            String content, int wmode);
    static native float[] textBounds(long handle);
    static native String textWalkJson(long handle);

    // NativeDevice: DrawDevice, DisplayListDevice, BBoxDevice (graphics.rs)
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
    static native void deviceClipPath(
            long deviceHandle, long pathHandle, long strokeHandle, boolean evenOdd,
            float a, float b, float c, float d, float e, float f);
    static native void deviceTextOp(
            long deviceHandle, int op, long textHandle, long strokeHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, float[] color, float alpha);
    static native void deviceImageMaskOp(
            long deviceHandle, int op, long imageHandle,
            float a, float b, float c, float d, float e, float f,
            long csHandle, float[] color, float alpha);
    static native void deviceBeginMask(
            long deviceHandle, float x0, float y0, float x1, float y1,
            boolean luminosity, long csHandle, float[] backdropColor);
    static native void deviceBeginTile(
            long deviceHandle,
            float ax0, float ay0, float ax1, float ay1,
            float vx0, float vy0, float vx1, float vy1,
            float xStep, float yStep,
            float a, float b, float c, float d, float e, float f,
            int tileId);
    static native void deviceBeginNamed(long deviceHandle, boolean isStructure, String name, int index);
    static native void deviceSetDefaultColorSpaces(long deviceHandle, long dcsHandle);

    // StructuredText (stext.rs)
    static native long pageToStructuredText(long pageHandle, String options, long cookieHandle);
    static native long displayListToStructuredText(long listHandle, String options, long cookieHandle);
    static native String stextSearchJson(long handle, String needle);
    static native String stextHighlightJson(long handle, float ax, float ay, float bx, float by);
    static native String stextCopy(long handle, float ax, float ay, float bx, float by, int mode);
    static native String stextCopyArea(long handle, float x0, float y0, float x1, float y1);
    static native String stextFormat(long handle, int formatCode, int pageNumber);
    static native String stextWalkJson(long handle);
    static native float[] stextBounds(long handle);
    static native int[] stextStats(long handle);

    // PDFDocument, PDFObject, PDFGraftMap, PDFPage, PDFProcessor (pdf.rs)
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

    static native long pdfGraftMapNew(long ownerDocHandle);
    static native void pdfGraftPage(long graftHandle, long dstDocHandle, int dstAt, int srcPage);
    static native long pdfGraftObject(long graftHandle, long srcDocHandle, long dstDocHandle, long objHandle);
    static native void pdfGraftPagesFrom(
            long graftHandle, long srcDocHandle, long dstDocHandle, int dstAt, int srcPage, boolean mergeStructures);

    static native long[] pdfPageGetAnnotations(long pageHandle);
    static native long pdfPageCreateAnnotation(long pageHandle, String kindName, float x0, float y0, float x1, float y1);
    static native void pdfPageDeleteAnnotation(long annotHandle);
    static native String pdfAnnotInfoJson(long annotHandle);
    static native void pdfAnnotUpdate(
            long annotHandle, String contents, float[] rectArr,
            int flags, float opacity, float[] colorArr, float borderWidth);
    static native void pdfWidgetSetValue(long annotHandle, String value);
    static native boolean pdfWidgetToggle(long annotHandle);

    // PKCS7 digital signatures (pdf.rs)
    static native long pkcs7SignerFromPkcs12(byte[] pkcs12Bytes, String password);
    static native String pkcs7SignerNameJson(long signerHandle);
    static native void pdfSign(long docHandle, long signerHandle, String fieldName, String reason, String location);
    static native void pdfClearSignature(long docHandle, String fieldName);
    static native long pkcs7VerifierNew();
    static native void pkcs7VerifierAddRoot(long verifierHandle, byte[] certBytes);
    static native String pkcs7VerifyJson(long verifierHandle, long docHandle, String fieldName);

    // Story (pdf.rs)
    static native long storyNew(String html, String userCss, long archiveHandle, float em);
    static native float[] storyPlace(long handle, float x0, float y0, float x1, float y1);
    static native float[] storyPlaceFitted(
            long handle, float x0, float y0, float x1, float y1, int fitMode, float least, float most);
    static native void storyDraw(
            long storyHandle, long deviceHandle,
            float a, float b, float c, float d, float e, float f);
    static native boolean storyStep(long handle, int op);
    static native void storyAppendBodyElement(long handle, String tag, String text, String styleProp, String styleVal);

    // Barcode & OCR (pdf.rs)
    static native long barcodeEncodeToPixmap(String formatName, String payload, int scale);
    static native String barcodeEncodeToSvg(String formatName, String payload, int scale);
    static native String barcodeDecodeJson(long handle, boolean isPage, long cookieHandle);
    static native long ocrEngineBuiltin();
    static native String ocrRecognizePixmapJson(long engineHandle, long pixmapHandle, String language, long cookieHandle);

    // Extended PDFDocument, PDFObject, PDFPage, PDFProcessor (pdf.rs)
    static native long pdfCreateObject(long docHandle);
    static native void pdfDeleteObject(long docHandle, int objNum);
    static native long pdfNewIndirect(long docHandle, int objNum, int objGen);
    static native long pdfFindPage(long docHandle, int pageIndex);
    static native long pdfInsertPageObject(long docHandle, int at, long pageObjHandle);
    static native void pdfMovePage(long docHandle, int from, int to);
    static native long pdfAddRawStream(long docHandle, long dictHandle, byte[] rawData);
    static native long pdfAddImage(long docHandle, long imageHandle);
    static native long pdfAddFont(
            long docHandle, long fontHandle, int mode, String encodingOrOrdering, boolean vertical);
    static native int[] pdfDocFlags(long docHandle);
    static native void pdfJournalControl(long docHandle, int op);
    static native String pdfJournalOpName(long docHandle, boolean redo);
    static native void pdfCalculate(long docHandle);
    static native void pdfRedactWithOptions(
            long docHandle, boolean blackBoxes, int imageMode, String overlayText, boolean repeatOverlay);
    static native void pdfRewriteImages(long docHandle, float targetDpi, float thresholdDpi, int jpegQuality);
    static native int[] pdfSubsetFonts(long docHandle, boolean subsetFormFonts);
    static native int[] pdfDeduplicate(long docHandle, boolean includeStreams);
    static native void pdfRecolor(long docHandle, int targetMode, boolean stripOutputIntents);
    static native int pdfTrim(long docHandle, int boxKind, boolean keepOutsideContent);
    static native void pdfPoster(
            long docHandle, int xDivs, int yDivs, float overlap, boolean rtl, boolean bottomToTop);
    static native String pdfAuditJson(long docHandle, int topN);
    static native byte[] pdfExportFdf(long docHandle);
    static native void pdfImportFdf(long docHandle, byte[] fdfBytes);
    static native String pdfListEmbeddedFilesJson(long docHandle);
    static native byte[] pdfExtractEmbeddedFile(long docHandle, String name);
    static native boolean pdfDeleteEmbeddedFile(long docHandle, String name);
    static native void pdfSetCollection(long docHandle, int viewMode, String initialDoc);
    static native void pdfEmbedInvoice(
            long docHandle, int standardCode, String profileName, byte[] xmlBytes, String filename);
    static native void pdfAddOcrLayer(
            long docHandle, int pageIndex, long engineHandle, float dpi, String language);
    static native void pdfSetOutlineJson(long docHandle, String outlineJson);
    static native String pdfLayersJson(long docHandle);
    static native void pdfSetLayerVisible(long docHandle, int layerIndex, String layerName, boolean visible);
    static native int pdfCountSignatures(long docHandle);

    static native int[] pdfObjectInfo(long handle);
    static native long pdfObjectResolve(long handle);
    static native long pdfObjectNewByteString(long docHandle, byte[] bytes);
    static native byte[] pdfObjectAsBytes(long handle);
    static native String[] pdfObjectKeys(long handle);
    static native boolean pdfObjectContainsKey(long handle, String key);
    static native void pdfObjectDeleteKey(long handle, String key);
    static native void pdfObjectPutIndex(long handle, int index, long valHandle);
    static native void pdfObjectInsertIndex(long handle, int index, long valHandle);
    static native void pdfObjectDeleteIndex(long handle, int index);
    static native void pdfObjectClear(long handle);
    static native void pdfObjectWriteStream(long handle, byte[] data, boolean raw);

    static native long pdfPageObject(long pageHandle);
    static native int pdfPageGetRotation(long pageHandle);
    static native void pdfPageSetRotation(long pageHandle, int rotation);
    static native float[] pdfPageGetBox(long pageHandle, String boxName);
    static native void pdfPageSetBox(long pageHandle, String boxName, float x0, float y0, float x1, float y1);
    static native long pdfPageCreateWidget(
            long pageHandle, int kindCode, String fieldName, float x0, float y0, float x1, float y1);
    static native long pdfPageCreateLink(
            long pageHandle, float x0, float y0, float x1, float y1, String uri, int targetPage);
    static native boolean pdfPageUpdate(long pageHandle);
    static native String pdfParseOperationsJson(long docHandle, int pageIndex, byte[] streamBytes);
    static native void pdfSetPageContentBytes(long docHandle, int pageIndex, byte[] contentBytes);

    // Extended PDFAnnotation & PDFWidget (pdf_annot.rs)
    static native String pdfAnnotFullJson(long annotHandle);
    static native long pdfAnnotGetObject(long annotHandle, int targetKind);
    static native void pdfAnnotSetStringProp(long annotHandle, int prop, String val);
    static native void pdfAnnotSetNumProp(long annotHandle, int prop, int intVal, float floatVal);
    static native void pdfAnnotSetFloatsProp(long annotHandle, int prop, float[] values);
    static native void pdfAnnotSetInkList(long annotHandle, int[] strokePointCounts, float[] coords);
    static native void pdfAnnotSetLineEndings(long annotHandle, String startStyle, String endStyle);
    static native void pdfAnnotSetLinkDest(
            long annotHandle, String uri, int pageIndex, float x, float y, float zoom);
    static native void pdfAnnotSetFilespec(long annotHandle, String filename, byte[] data, String mimeType);
    static native byte[] pdfAnnotExtractFilespec(long annotHandle);
    static native void pdfAnnotTransform(
            long annotHandle, float a, float b, float c, float d, float e, float f);
    static native boolean pdfAnnotTriggerEvent(long annotHandle, int eventCode);
    static native void pdfAnnotApplyRedaction(long annotHandle, boolean blackBox);
    static native boolean pdfAnnotUpdateAppearance(long annotHandle);
    static native long pdfAnnotToDisplayList(long annotHandle);
    static native boolean pdfWidgetSetTextValue(long annotHandle, String value);
    static native boolean pdfWidgetSetChoiceValue(long annotHandle, String value, int index);
    static native boolean pdfWidgetSign(long annotHandle, long signerHandle, String reason, String location);
    static native void pdfWidgetClearSignature(long annotHandle);
    static native String pdfWidgetVerifyJson(long annotHandle, long verifierHandle);
    static native String pdfWidgetLayoutJson(long annotHandle);
}
