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

    /// <summary>Raw PDF annotation flags bitmask (<c>/F</c>).</summary>
    public uint Flags => NativeMethods.rupdf_annot_flags(_handle.Raw);

    /// <summary>Border stroke width in points.</summary>
    public float BorderWidth => NativeMethods.rupdf_annot_border_width(_handle.Raw);

    /// <summary>Stroke/main color components (<c>0</c>, <c>1</c>, <c>3</c>, or <c>4</c> floats in <c>[0, 1]</c>).</summary>
    public unsafe float[] Color
    {
        get
        {
            float* buf = stackalloc float[4];
            int count = (int)NativeMethods.rupdf_annot_color(_handle.Raw, buf);
            if (count <= 0) return Array.Empty<float>();
            int n = Math.Min(count, 4);
            float[] res = new float[n];
            new ReadOnlySpan<float>(buf, n).CopyTo(res);
            return res;
        }
    }

    /// <summary>Text-markup / link / redaction quadrilaterals (<c>/QuadPoints</c>).</summary>
    public IReadOnlyList<Quad> QuadPoints
    {
        get
        {
            int count = (int)NativeMethods.rupdf_annot_quad_count(_handle.Raw);
            var list = new List<Quad>(count);
            for (int i = 0; i < count; i++)
            {
                list.Add(Quad.FromNative(NativeMethods.rupdf_annot_quad(_handle.Raw, (nuint)i)));
            }
            return list;
        }
    }

    /// <summary>Polygon or polyline vertices (<c>/Vertices</c>).</summary>
    public IReadOnlyList<Point> Vertices
    {
        get
        {
            int count = (int)NativeMethods.rupdf_annot_vertex_count(_handle.Raw);
            var list = new List<Point>(count);
            for (int i = 0; i < count; i++)
            {
                list.Add(Point.FromNative(NativeMethods.rupdf_annot_vertex(_handle.Raw, (nuint)i)));
            }
            return list;
        }
    }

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

    /// <summary>Moves 0-based page <paramref name="fromIndex"/> to <paramref name="toIndex"/>.</summary>
    public void MovePage(int fromIndex, int toIndex)
    {
        int code = NativeMethods.rupdf_pdf_move_page(_handle.Raw, (nuint)fromIndex, (nuint)toIndex, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Appends all pages of <paramref name="source"/> onto the end of this PDF.</summary>
    public void MergeFrom(PdfDocument source)
    {
        int code = NativeMethods.rupdf_pdf_merge_from(_handle.Raw, source._handle.Raw, out nint err);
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

    /// <summary>Updates the author (<c>/T</c>) of <paramref name="annotation"/>.</summary>
    public void SetAnnotationAuthor(Annotation annotation, string author)
    {
        int code = NativeMethods.rupdf_pdf_annot_set_author(_handle.Raw, annotation.RawHandle, author, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Moves and resizes <paramref name="annotation"/> to <paramref name="rect"/>.</summary>
    public void SetAnnotationRect(Annotation annotation, Rect rect)
    {
        int code = NativeMethods.rupdf_pdf_annot_set_rect(_handle.Raw, annotation.RawHandle, rect.ToNative(), out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Updates the main/stroke color (<c>/C</c>) of <paramref name="annotation"/> (0, 1, 3, or 4 components in <c>[0, 1]</c>).</summary>
    public unsafe void SetAnnotationColor(Annotation annotation, ReadOnlySpan<float> components)
    {
        fixed (float* ptr = components)
        {
            int code = NativeMethods.rupdf_pdf_annot_set_color(_handle.Raw, annotation.RawHandle, ptr, (nuint)components.Length, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Updates the interior fill color (<c>/IC</c>) of <paramref name="annotation"/> (0, 1, 3, or 4 components in <c>[0, 1]</c>).</summary>
    public unsafe void SetAnnotationInteriorColor(Annotation annotation, ReadOnlySpan<float> components)
    {
        fixed (float* ptr = components)
        {
            int code = NativeMethods.rupdf_pdf_annot_set_interior_color(_handle.Raw, annotation.RawHandle, ptr, (nuint)components.Length, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Updates the opacity (<c>[0, 1]</c>) of <paramref name="annotation"/>.</summary>
    public void SetAnnotationOpacity(Annotation annotation, float opacity)
    {
        int code = NativeMethods.rupdf_pdf_annot_set_opacity(_handle.Raw, annotation.RawHandle, opacity, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Updates the raw PDF annotation flags (<c>/F</c>) on <paramref name="annotation"/>.</summary>
    public void SetAnnotationFlags(Annotation annotation, uint flags)
    {
        int code = NativeMethods.rupdf_pdf_annot_set_flags(_handle.Raw, annotation.RawHandle, flags, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Updates the border stroke width (in points) on <paramref name="annotation"/>.</summary>
    public void SetAnnotationBorderWidth(Annotation annotation, float width)
    {
        int code = NativeMethods.rupdf_pdf_annot_set_border_width(_handle.Raw, annotation.RawHandle, width, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Updates <c>/QuadPoints</c> on <paramref name="annotation"/>.</summary>
    public unsafe void SetAnnotationQuadPoints(Annotation annotation, ReadOnlySpan<Quad> quads)
    {
        NativeQuad[] native = new NativeQuad[quads.Length];
        for (int i = 0; i < quads.Length; i++) native[i] = quads[i].ToNative();
        fixed (NativeQuad* ptr = native)
        {
            int code = NativeMethods.rupdf_pdf_annot_set_quad_points(_handle.Raw, annotation.RawHandle, ptr, (nuint)native.Length, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Updates <c>/Vertices</c> on <paramref name="annotation"/>.</summary>
    public unsafe void SetAnnotationVertices(Annotation annotation, ReadOnlySpan<Point> points)
    {
        NativePoint[] native = new NativePoint[points.Length];
        for (int i = 0; i < points.Length; i++) native[i] = points[i].ToNative();
        fixed (NativePoint* ptr = native)
        {
            int code = NativeMethods.rupdf_pdf_annot_set_vertices(_handle.Raw, annotation.RawHandle, ptr, (nuint)native.Length, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Rebuilds the normal appearance stream (<c>/AP /N</c>) of <paramref name="annotation"/>.</summary>
    public void UpdateAnnotation(Annotation annotation)
    {
        int code = NativeMethods.rupdf_pdf_annot_update(_handle.Raw, annotation.RawHandle, out nint err);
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

    /// <summary>Verifies all digital signatures in this PDF and returns a JSON report array.</summary>
    public string VerifySignaturesJson()
    {
        nint raw = NativeMethods.rupdf_pdf_verify_signatures_json(_handle.Raw, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Signs this PDF using a PKCS#12 / PFX bundle and password.</summary>
    public unsafe void SignPkcs12(
        ReadOnlySpan<byte> pkcs12,
        string password,
        string? fieldName = null,
        string? reason = null,
        string? location = null)
    {
        fixed (byte* ptr = pkcs12)
        {
            int code = NativeMethods.rupdf_pdf_sign_pkcs12(
                _handle.Raw, ptr, (nuint)pkcs12.Length, password, fieldName, reason, location, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Clears the specified signature field, or all signature fields when <paramref name="fieldName"/> is <see langword="null"/>.</summary>
    public void ClearSignatures(string? fieldName = null)
    {
        int code = NativeMethods.rupdf_pdf_clear_signatures(_handle.Raw, fieldName, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Bakes annotations and/or interactive form widgets permanently into page content streams.</summary>
    public void Bake(bool annotations = true, bool forms = true)
    {
        int code = NativeMethods.rupdf_pdf_bake(_handle.Raw, annotations, forms, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Permanently redacts page-space <paramref name="rects"/> on <paramref name="pageIndex"/> (or applies pending <c>/Redact</c> annotations when empty).</summary>
    public unsafe void RedactRects(int pageIndex, ReadOnlySpan<Rect> rects, string? overlayText = null)
    {
        NativeRect[] native = new NativeRect[rects.Length];
        for (int i = 0; i < rects.Length; i++) native[i] = rects[i].ToNative();
        fixed (NativeRect* ptr = native)
        {
            int code = NativeMethods.rupdf_pdf_redact_rects(
                _handle.Raw, (nuint)pageIndex, ptr, (nuint)native.Length, overlayText, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Rewrites and optionally downsamples images across this PDF.</summary>
    public void RewriteImages(float targetDpi = 150f, byte jpegQuality = 80)
    {
        int code = NativeMethods.rupdf_pdf_rewrite_images(_handle.Raw, targetDpi, jpegQuality, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Subsets embedded fonts down to used glyphs.</summary>
    public void SubsetFonts()
    {
        int code = NativeMethods.rupdf_pdf_subset_fonts(_handle.Raw, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Deduplicates identical indirect objects and streams.</summary>
    public void Deduplicate()
    {
        int code = NativeMethods.rupdf_pdf_deduplicate(_handle.Raw, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Recolors page content and images to <paramref name="targetColors"/> (<c>"gray"</c>, <c>"rgb"</c>, <c>"cmyk"</c>).</summary>
    public void Recolor(string targetColors)
    {
        int code = NativeMethods.rupdf_pdf_recolor(_handle.Raw, targetColors, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Trims pages to <paramref name="boxName"/> (<c>"crop"</c>, <c>"media"</c>, <c>"bleed"</c>, <c>"trim"</c>, <c>"art"</c>).</summary>
    public void Trim(string? boxName = "crop")
    {
        int code = NativeMethods.rupdf_pdf_trim(_handle.Raw, boxName, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Splits each page into a <paramref name="cols"/> by <paramref name="rows"/> poster grid.</summary>
    public void Poster(uint cols, uint rows)
    {
        int code = NativeMethods.rupdf_pdf_poster(_handle.Raw, cols, rows, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Computes a structural byte-budget audit report as JSON.</summary>
    public string AuditJson(int topN = 10)
    {
        nint raw = NativeMethods.rupdf_pdf_audit_json(_handle.Raw, (nuint)Math.Max(0, topN), out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Number of optional-content layers (<c>OCGs</c>) in this PDF.</summary>
    public int LayerCount => (int)NativeMethods.rupdf_pdf_layer_count(_handle.Raw);

    /// <summary>Display name of optional-content layer <paramref name="index"/>.</summary>
    public string GetLayerName(int index)
    {
        nint raw = NativeMethods.rupdf_pdf_layer_name(_handle.Raw, (nuint)index, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Whether optional-content layer <paramref name="index"/> is currently visible.</summary>
    public bool IsLayerVisible(int index) =>
        NativeMethods.rupdf_pdf_layer_is_visible(_handle.Raw, (nuint)index);

    /// <summary>Shows or hides optional-content layer <paramref name="index"/>.</summary>
    public void SetLayerVisible(int index, bool visible)
    {
        int code = NativeMethods.rupdf_pdf_layer_set_visible(_handle.Raw, (nuint)index, visible, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Number of embedded file attachments in this PDF.</summary>
    public int EmbeddedFileCount => (int)NativeMethods.rupdf_pdf_embedded_file_count(_handle.Raw);

    /// <summary>Filename of embedded file attachment <paramref name="index"/>.</summary>
    public string GetEmbeddedFileName(int index)
    {
        nint raw = NativeMethods.rupdf_pdf_embedded_file_name(_handle.Raw, (nuint)index, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Extracts the raw payload bytes of embedded file <paramref name="name"/>.</summary>
    public byte[] ExtractEmbeddedFile(string name)
    {
        int code = NativeMethods.rupdf_pdf_embedded_file_extract(_handle.Raw, name, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <summary>Attaches <paramref name="data"/> under <paramref name="name"/> in <c>/Names /EmbeddedFiles</c>.</summary>
    public unsafe void AddEmbeddedFile(string name, ReadOnlySpan<byte> data, string? mimeType = null, string? description = null)
    {
        fixed (byte* ptr = data)
        {
            int code = NativeMethods.rupdf_pdf_embedded_file_add(
                _handle.Raw, name, ptr, (nuint)data.Length, mimeType, description, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Removes embedded file <paramref name="name"/> from this PDF.</summary>
    public void DeleteEmbeddedFile(string name)
    {
        int code = NativeMethods.rupdf_pdf_embedded_file_delete(_handle.Raw, name, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Configures or removes (<c>"none"</c>) a PDF portfolio (<c>/Collection</c>).</summary>
    public void SetCollection(string? viewMode = "details", string? initialDoc = null)
    {
        int code = NativeMethods.rupdf_pdf_set_collection(_handle.Raw, viewMode, initialDoc, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Exports annotations and form fields as XFDF XML.</summary>
    public string ExportXfdf()
    {
        nint raw = NativeMethods.rupdf_pdf_export_xfdf(_handle.Raw, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Imports XFDF XML into this PDF.</summary>
    public void ImportXfdf(string xfdfXml)
    {
        int code = NativeMethods.rupdf_pdf_import_xfdf(_handle.Raw, xfdfXml, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Exports annotations and form fields as binary FDF.</summary>
    public byte[] ExportFdf()
    {
        int code = NativeMethods.rupdf_pdf_export_fdf(_handle.Raw, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <summary>Imports binary FDF into this PDF.</summary>
    public unsafe void ImportFdf(ReadOnlySpan<byte> fdfBytes)
    {
        fixed (byte* ptr = fdfBytes)
        {
            int code = NativeMethods.rupdf_pdf_import_fdf(_handle.Raw, ptr, (nuint)fdfBytes.Length, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Extracts an embedded Factur-X / ZUGFeRD invoice as JSON, or <see langword="null"/> if none is embedded.</summary>
    public string? ExtractInvoice()
    {
        nint raw = NativeMethods.rupdf_pdf_extract_invoice(_handle.Raw, out nint err);
        return NativeMarshaling.TakeOptionalString(raw, err);
    }

    /// <summary>Embeds Factur-X / ZUGFeRD XML invoice bytes into this PDF.</summary>
    public unsafe void EmbedInvoice(ReadOnlySpan<byte> xmlBytes, string? standard = "factur-x", string? profile = "EN 16931")
    {
        fixed (byte* ptr = xmlBytes)
        {
            int code = NativeMethods.rupdf_pdf_embed_invoice(
                _handle.Raw, ptr, (nuint)xmlBytes.Length, standard, profile, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Replaces the PDF outline (bookmarks) from a JSON item tree.</summary>
    public void SetOutlineJson(string outlineJson)
    {
        int code = NativeMethods.rupdf_pdf_set_outline_json(_handle.Raw, outlineJson, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Adds an invisible searchable OCR text layer (<c>Tr = 3</c>) onto <paramref name="pageIndex"/> from JSON words.</summary>
    public void AddOcrLayerJson(int pageIndex, string wordsJson)
    {
        int code = NativeMethods.rupdf_pdf_add_ocr_layer_json(_handle.Raw, (nuint)pageIndex, wordsJson, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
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
