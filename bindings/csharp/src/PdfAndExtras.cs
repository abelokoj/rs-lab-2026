using RuPDF.Native;

namespace RuPDF;

/// <summary>PDF page annotation snapshot.</summary>
public sealed class Annotation : IDisposable
{
    private readonly SafeAnnotHandle _handle;

    internal Annotation(nint raw) => _handle = new SafeAnnotHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>PDF annotation subtype (e.g. <c>"Text"</c>, <c>"Highlight"</c>, <c>"Square"</c>).</summary>
    public string Subtype => NativeMarshaling.TakeString(NativeMethods.rupdf_annot_subtype(_handle.Raw, out nint err), err);

    /// <summary>Annotation rectangle in PDF default user space.</summary>
    public Rect Rect => Rect.FromNative(NativeMethods.rupdf_annot_rect(_handle.Raw));

    /// <summary>Plain-text contents of the annotation.</summary>
    public string Contents => NativeMarshaling.TakeString(NativeMethods.rupdf_annot_contents(_handle.Raw, out nint err), err);

    /// <summary>Annotation author, if set.</summary>
    public string? Author => NativeMarshaling.TakeOptionalString(NativeMethods.rupdf_annot_author(_handle.Raw, out nint err), err);

    /// <summary>Opacity in <c>[0, 1]</c>.</summary>
    public float Opacity => NativeMethods.rupdf_annot_opacity(_handle.Raw);

    /// <summary>0-based page index.</summary>
    public int PageIndex => (int)NativeMethods.rupdf_annot_page(_handle.Raw);

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>PDF interactive form field / widget handle.</summary>
public class Widget : IDisposable
{
    private readonly SafeWidgetHandle _handle;

    internal Widget(nint raw) => _handle = new SafeWidgetHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>Fully qualified dot-separated form field name.</summary>
    public string Name => NativeMarshaling.TakeString(NativeMethods.rupdf_widget_name(_handle.Raw, out nint err), err);

    /// <summary>Field type (<c>"text"</c>, <c>"checkbox"</c>, <c>"radiobutton"</c>, <c>"combobox"</c>, <c>"listbox"</c>, <c>"button"</c>, <c>"signature"</c>).</summary>
    public string Kind => NativeMarshaling.TakeString(NativeMethods.rupdf_widget_kind(_handle.Raw, out nint err), err);

    /// <summary>Current field value formatted as a plain UTF-8 string.</summary>
    public string Value => NativeMarshaling.TakeString(NativeMethods.rupdf_widget_value(_handle.Raw, out nint err), err);

    /// <summary>Widget rectangle in PDF default user space.</summary>
    public Rect Rect => Rect.FromNative(NativeMethods.rupdf_widget_rect(_handle.Raw));

    /// <summary>Whether the field is marked read-only.</summary>
    public bool IsReadOnly => NativeMethods.rupdf_widget_is_read_only(_handle.Raw);

    /// <summary>Whether a checkbox or radio field is currently checked.</summary>
    public bool IsChecked => NativeMethods.rupdf_widget_is_checked(_handle.Raw);

    /// <inheritdoc />
    public void Dispose()
    {
        _handle.Dispose();
        GC.SuppressFinalize(this);
    }
}

/// <summary>Semantic alias for <see cref="Widget"/> representing a PDF interactive form field.</summary>
public sealed class FormField : Widget
{
    internal FormField(nint raw) : base(raw) { }
}

/// <summary>One verified PDF digital signature entry.</summary>
public sealed record SignatureEntry(string FieldName, string? SignerName, bool IsValid);

/// <summary>Verification report for all digital signatures in a PDF.</summary>
public sealed class SignatureReport : IDisposable
{
    private readonly SafeSignatureReportHandle _handle;

    internal SignatureReport(nint raw) => _handle = new SafeSignatureReportHandle(raw);

    /// <summary>Number of signatures inspected.</summary>
    public int Count => (int)NativeMethods.rupdf_signature_report_count(_handle.Raw);

    /// <summary>Returns all signature verification entries.</summary>
    public IReadOnlyList<SignatureEntry> Entries()
    {
        int count = Count;
        var list = new List<SignatureEntry>(count);
        for (int i = 0; i < count; i++)
        {
            string field = NativeMarshaling.TakeString(NativeMethods.rupdf_signature_report_field_name(_handle.Raw, (nuint)i, out nint fErr), fErr);
            string? signer = NativeMarshaling.TakeOptionalString(NativeMethods.rupdf_signature_report_signer_name(_handle.Raw, (nuint)i, out nint sErr), sErr);
            bool valid = NativeMethods.rupdf_signature_report_is_valid(_handle.Raw, (nuint)i);
            list.Add(new SignatureEntry(field, signer, valid));
        }
        return list;
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Mutable PDF editing document with snapshot undo/redo history, annotations, forms, and save.</summary>
public sealed class PdfDocument : IDisposable
{
    private readonly SafePdfHandle _handle;

    /// <summary>Creates a new empty PDF document.</summary>
    public PdfDocument()
    {
        nint raw = NativeMethods.rupdf_pdf_new();
        if (raw == 0) throw new RuPdfException(ErrorCode.Other, "Failed to create empty PDF.");
        _handle = new SafePdfHandle(raw);
    }

    internal PdfDocument(nint raw) => _handle = new SafePdfHandle(raw);

    /// <summary>Creates a PDF editing handle from an unlocked PDF <see cref="Document"/>.</summary>
    public static PdfDocument FromDocument(Document document)
    {
        nint raw = NativeMethods.rupdf_pdf_from_document(document.RawHandle, out nint err);
        return new PdfDocument(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Wraps the current snapshot as a unified <see cref="Document"/> for rendering/text/search.</summary>
    public Document ToDocument()
    {
        nint raw = NativeMethods.rupdf_pdf_to_document(_handle.Raw, out nint err);
        return new Document(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>PDF version encoded as <c>major * 10 + minor</c> (e.g. 17 for PDF 1.7, 20 for PDF 2.0).</summary>
    public uint Version => NativeMethods.rupdf_pdf_version(_handle.Raw);

    /// <summary>Number of pages in this PDF.</summary>
    public int PageCount => (int)NativeMethods.rupdf_pdf_page_count(_handle.Raw);

    /// <summary>Raw PDF permissions bitmask (<c>/P</c>).</summary>
    public int Permissions => NativeMethods.rupdf_pdf_permissions(_handle.Raw);

    /// <summary>Whether an editing step can be undone.</summary>
    public bool CanUndo => NativeMethods.rupdf_pdf_can_undo(_handle.Raw);

    /// <summary>Whether an undone step can be redone.</summary>
    public bool CanRedo => NativeMethods.rupdf_pdf_can_redo(_handle.Raw);

    /// <summary>Inserts a blank page of <paramref name="width"/> by <paramref name="height"/> points at <paramref name="at"/>.</summary>
    public void InsertBlankPage(int at, float width = 595f, float height = 842f)
    {
        int code = NativeMethods.rupdf_pdf_insert_blank_page(_handle.Raw, (nuint)at, width, height, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Deletes 0-based page <paramref name="at"/>.</summary>
    public void DeletePage(int at)
    {
        int code = NativeMethods.rupdf_pdf_delete_page(_handle.Raw, (nuint)at, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Copies selected pages from <paramref name="source"/> into this PDF before index <paramref name="at"/>.</summary>
    public unsafe void GraftPages(PdfDocument source, ReadOnlySpan<int> sourcePages, int at)
    {
        nuint[] converted = new nuint[sourcePages.Length];
        for (int i = 0; i < sourcePages.Length; i++) converted[i] = (nuint)sourcePages[i];
        fixed (nuint* ptr = converted)
        {
            int code = NativeMethods.rupdf_pdf_graft_pages(_handle.Raw, source._handle.Raw, ptr, (nuint)converted.Length, (nuint)at, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Undoes the last editing operation.</summary>
    public bool Undo() => NativeMethods.rupdf_pdf_undo(_handle.Raw);

    /// <summary>Redoes the next editing operation.</summary>
    public bool Redo() => NativeMethods.rupdf_pdf_redo(_handle.Raw);

    /// <summary>Returns the number of annotations on 0-based <paramref name="pageIndex"/>.</summary>
    public int GetAnnotationCount(int pageIndex)
    {
        nuint count = NativeMethods.rupdf_pdf_annot_count(_handle.Raw, (nuint)pageIndex, out nint err);
        NativeMarshaling.ThrowIfError(0, err);
        return (int)count;
    }

    /// <summary>Gets annotation <paramref name="annotIndex"/> on <paramref name="pageIndex"/>.</summary>
    public Annotation GetAnnotation(int pageIndex, int annotIndex)
    {
        nint raw = NativeMethods.rupdf_pdf_annot_get(_handle.Raw, (nuint)pageIndex, (nuint)annotIndex, out nint err);
        return new Annotation(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Creates a new annotation on <paramref name="pageIndex"/>.</summary>
    public Annotation CreateAnnotation(int pageIndex, string kind, Rect rect, string? contents = null, string? author = null)
    {
        nint raw = NativeMethods.rupdf_pdf_annot_create(_handle.Raw, (nuint)pageIndex, kind, rect.ToNative(), contents, author, out nint err);
        return new Annotation(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Updates the plain-text contents of <paramref name="annotation"/>.</summary>
    public void SetAnnotationContents(Annotation annotation, string contents)
    {
        int code = NativeMethods.rupdf_pdf_annot_set_contents(_handle.Raw, annotation.RawHandle, contents, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Deletes <paramref name="annotation"/> from this PDF.</summary>
    public void DeleteAnnotation(Annotation annotation)
    {
        int code = NativeMethods.rupdf_pdf_annot_delete(_handle.Raw, annotation.RawHandle, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Number of terminal form fields in this PDF.</summary>
    public int WidgetCount => (int)NativeMethods.rupdf_pdf_widget_count(_handle.Raw);

    /// <summary>Gets form widget <paramref name="index"/>.</summary>
    public FormField GetWidget(int index)
    {
        nint raw = NativeMethods.rupdf_pdf_widget_get(_handle.Raw, (nuint)index, out nint err);
        return new FormField(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Finds a form field by its fully qualified dot-separated name.</summary>
    public FormField FindWidget(string name)
    {
        nint raw = NativeMethods.rupdf_pdf_widget_find(_handle.Raw, name, out nint err);
        return new FormField(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Creates a new form field and widget on <paramref name="pageIndex"/>.</summary>
    public FormField CreateWidget(int pageIndex, string name, string kind, Rect rect)
    {
        nint raw = NativeMethods.rupdf_pdf_widget_create(_handle.Raw, (nuint)pageIndex, name, kind, rect.ToNative(), out nint err);
        return new FormField(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Sets the value of <paramref name="widget"/>.</summary>
    public void SetWidgetValue(Widget widget, string value)
    {
        int code = NativeMethods.rupdf_pdf_widget_set_value(_handle.Raw, widget.RawHandle, value, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Verifies all digital signatures in this PDF.</summary>
    public SignatureReport VerifySignatures()
    {
        nint raw = NativeMethods.rupdf_pdf_verify_signatures(_handle.Raw, out nint err);
        return new SignatureReport(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Exports annotations and form fields as XFDF XML.</summary>
    public string ExportXfdf()
    {
        nint raw = NativeMethods.rupdf_pdf_export_xfdf(_handle.Raw, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Serializes this PDF to a byte array.</summary>
    public byte[] SaveToBytes(bool incremental = false, byte garbage = 1, bool compress = true)
    {
        int code = NativeMethods.rupdf_pdf_save_to_bytes(_handle.Raw, incremental, garbage, compress, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <summary>Atomically saves this PDF to <paramref name="path"/>.</summary>
    public void Save(string path, bool incremental = false, byte garbage = 1, bool compress = true)
    {
        int code = NativeMethods.rupdf_pdf_save_to_path(_handle.Raw, path, incremental, garbage, compress, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Decoded barcode payload and location.</summary>
public sealed record BarcodeResult(string Format, string Text, Quad Quad);

/// <summary>Pure-Rust barcode encoder and decoder covering all 20 1D and 2D symbologies.</summary>
public sealed class Barcode : IDisposable
{
    private readonly SafeBarcodeHandle _handle;

    private Barcode(nint raw) => _handle = new SafeBarcodeHandle(raw);

    /// <summary>Encodes <paramref name="payload"/> using symbology <paramref name="format"/> (e.g. <c>"qrcode"</c>, <c>"code128"</c>).</summary>
    public static Barcode Encode(string format, string payload)
    {
        nint raw = NativeMethods.rupdf_barcode_encode(format, payload, out nint err);
        return new Barcode(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Decodes all barcodes detected in <paramref name="pixmap"/>.</summary>
    public static IReadOnlyList<BarcodeResult> Decode(Pixmap pixmap)
    {
        nint raw = NativeMethods.rupdf_barcode_decode_pixmap(pixmap.RawHandle, out nint err);
        using var result = new SafeBarcodeResultHandle(NativeMarshaling.CheckPtr(raw, err));
        return ReadResults(result);
    }

    /// <summary>Decodes all barcodes detected on <paramref name="page"/>.</summary>
    public static IReadOnlyList<BarcodeResult> Decode(Page page)
    {
        nint raw = NativeMethods.rupdf_barcode_decode_page(page.RawHandle, out nint err);
        using var result = new SafeBarcodeResultHandle(NativeMarshaling.CheckPtr(raw, err));
        return ReadResults(result);
    }

    private static IReadOnlyList<BarcodeResult> ReadResults(SafeBarcodeResultHandle result)
    {
        int count = (int)NativeMethods.rupdf_barcode_result_count(result.Raw);
        var list = new List<BarcodeResult>(count);
        for (int i = 0; i < count; i++)
        {
            string fmt = NativeMarshaling.TakeString(NativeMethods.rupdf_barcode_result_format(result.Raw, (nuint)i, out nint fErr), fErr);
            string text = NativeMarshaling.TakeString(NativeMethods.rupdf_barcode_result_text(result.Raw, (nuint)i, out nint tErr), tErr);
            var quad = Quad.FromNative(NativeMethods.rupdf_barcode_result_quad(result.Raw, (nuint)i));
            list.Add(new BarcodeResult(fmt, text, quad));
        }
        return list;
    }

    /// <summary>Symbol width in modules (excluding quiet zones).</summary>
    public uint Width => NativeMethods.rupdf_barcode_width(_handle.Raw);

    /// <summary>Symbol height in modules (excluding quiet zones).</summary>
    public uint Height => NativeMethods.rupdf_barcode_height(_handle.Raw);

    /// <summary>Renders this barcode symbol into a <see cref="Pixmap"/>.</summary>
    public Pixmap ToPixmap(uint scale = 4)
    {
        nint raw = NativeMethods.rupdf_barcode_to_pixmap(_handle.Raw, scale, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Exports this barcode symbol as standalone SVG XML.</summary>
    public string ToSvg(float modulePx = 4f)
    {
        nint raw = NativeMethods.rupdf_barcode_to_svg(_handle.Raw, modulePx, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Converts this barcode symbol into a vector <see cref="DisplayList"/>.</summary>
    public DisplayList ToDisplayList(Rect rect)
    {
        nint raw = NativeMethods.rupdf_barcode_to_display_list(_handle.Raw, rect.ToNative(), out nint err);
        return new DisplayList(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Structured OCR recognition result.</summary>
public sealed class OcrResult : IDisposable
{
    private readonly SafeOcrResultHandle _handle;

    internal OcrResult(nint raw) => _handle = new SafeOcrResultHandle(raw);

    /// <summary>Concatenated plain recognized text.</summary>
    public string Text => NativeMarshaling.TakeString(NativeMethods.rupdf_ocr_result_text(_handle.Raw, out nint err), err);

    /// <summary>Mean word confidence in <c>[0, 1]</c>.</summary>
    public float Confidence => NativeMethods.rupdf_ocr_result_confidence(_handle.Raw);

    /// <summary>Number of recognized text blocks.</summary>
    public int BlockCount => (int)NativeMethods.rupdf_ocr_result_block_count(_handle.Raw);

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Pure-Rust OCR engine (built-in Latin template engine or local neural model store).</summary>
public sealed class OcrEngine : IDisposable
{
    private readonly SafeOcrEngineHandle _handle;

    private OcrEngine(nint raw) => _handle = new SafeOcrEngineHandle(raw);

    /// <summary>Creates the zero-download built-in Latin/ASCII template OCR engine.</summary>
    public static OcrEngine BuiltinLatin() => new(NativeMethods.rupdf_ocr_engine_new_builtin());

    /// <summary>Creates a neural OCR engine loading models from <paramref name="modelDirectory"/>.</summary>
    public static OcrEngine Neural(string modelDirectory)
    {
        nint raw = NativeMethods.rupdf_ocr_engine_new_neural(modelDirectory, out nint err);
        return new OcrEngine(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Human-readable engine identifier.</summary>
    public string Name => NativeMarshaling.TakeString(NativeMethods.rupdf_ocr_engine_name(_handle.Raw, out nint err), err);

    /// <summary>Recognizes text in <paramref name="pixmap"/>.</summary>
    public OcrResult Recognize(Pixmap pixmap, string language = "eng")
    {
        nint raw = NativeMethods.rupdf_ocr_recognize_pixmap(_handle.Raw, pixmap.RawHandle, language, out nint err);
        return new OcrResult(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}
