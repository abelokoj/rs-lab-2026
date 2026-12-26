using System.Collections;
using System.Runtime.InteropServices;
using RuPDF.Native;

namespace RuPDF;

/// <summary>Single outline (bookmark / table of contents) entry.</summary>
public sealed record OutlineItem(uint Level, string Title, int Page, string? Uri, bool IsOpen);

/// <summary>Interactive hyperlink extracted from a document page.</summary>
public sealed record Link(Rect Bounds, Quad Quad, int DestinationPage, string? Uri);

/// <summary>Recorded, thread-safe vector drawing display list for a page.</summary>
public sealed class DisplayList : IDisposable
{
    private readonly SafeDisplayListHandle _handle;

    internal DisplayList(nint raw) => _handle = new SafeDisplayListHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>Page bounds in points.</summary>
    public Rect Bounds => Rect.FromNative(NativeMethods.rupdf_display_list_bounds(_handle.Raw));

    /// <summary>Number of recorded drawing events.</summary>
    public int EventCount => (int)NativeMethods.rupdf_display_list_len(_handle.Raw);

    /// <summary>Rasterizes this display list into a <see cref="Pixmap"/>.</summary>
    public unsafe Pixmap Render(RenderConfig? config = null)
    {
        var nativeCfg = (config ?? new RenderConfig()).ToNative();
        nint raw = NativeMethods.rupdf_display_list_render(_handle.Raw, &nativeCfg, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Extracts structured text from this display list.</summary>
    public TextPage ExtractText(string? options = null)
    {
        nint raw = NativeMethods.rupdf_display_list_text(_handle.Raw, options, out nint err);
        return new TextPage(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Handle to one 0-based page of a <see cref="Document"/>.</summary>
public sealed class Page : IDisposable
{
    private readonly SafePageHandle _handle;

    internal Page(nint raw) => _handle = new SafePageHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>0-based page index.</summary>
    public int Index => (int)NativeMethods.rupdf_page_index(_handle.Raw);

    /// <summary>Page bounds in points (origin at top-left, y down).</summary>
    public Rect Bounds => Rect.FromNative(NativeMethods.rupdf_page_bounds(_handle.Raw));

    /// <summary>Rasterizes this page into a <see cref="Pixmap"/>.</summary>
    public unsafe Pixmap Render(RenderConfig? config = null)
    {
        var nativeCfg = (config ?? new RenderConfig()).ToNative();
        nint raw = NativeMethods.rupdf_page_render(_handle.Raw, &nativeCfg, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Rasterizes this page at <paramref name="dpi"/> dots per inch.</summary>
    public Pixmap Render(float dpi) => Render(new RenderConfig { Dpi = dpi });

    /// <summary>Builds a reusable <see cref="DisplayList"/> for this page.</summary>
    public DisplayList GetDisplayList()
    {
        nint raw = NativeMethods.rupdf_page_display_list(_handle.Raw, out nint err);
        return new DisplayList(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Extracts structured text, lines, blocks, and tables from this page.</summary>
    public TextPage ExtractText(string? options = null)
    {
        nint raw = NativeMethods.rupdf_page_text(_handle.Raw, options, out nint err);
        return new TextPage(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Searches this page for <paramref name="needle"/>.</summary>
    public IReadOnlyList<SearchHit> Search(string needle, string? options = null)
    {
        nint raw = NativeMethods.rupdf_page_search(_handle.Raw, needle, options, out nint err);
        using var hits = new SafeSearchHitHandle(NativeMarshaling.CheckPtr(raw, err));
        return SearchHit.ReadAll(hits);
    }

    /// <summary>Extracts all interactive links on this page.</summary>
    public IReadOnlyList<Link> GetLinks()
    {
        nint raw = NativeMethods.rupdf_page_links(_handle.Raw, out nint err);
        using var links = new SafeLinkHandle(NativeMarshaling.CheckPtr(raw, err));
        int count = (int)NativeMethods.rupdf_link_count(links.Raw);
        var list = new List<Link>(count);
        for (int i = 0; i < count; i++)
        {
            var rect = Rect.FromNative(NativeMethods.rupdf_link_rect(links.Raw, (nuint)i));
            var quad = Quad.FromNative(NativeMethods.rupdf_link_quad(links.Raw, (nuint)i));
            int dest = NativeMethods.rupdf_link_dest_page(links.Raw, (nuint)i);
            nint uriRaw = NativeMethods.rupdf_link_uri(links.Raw, (nuint)i, out nint uriErr);
            string? uri = NativeMarshaling.TakeOptionalString(uriRaw, uriErr);
            list.Add(new Link(rect, quad, dest, uri));
        }
        return list;
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Unified multi-format document handle supporting <see cref="IEnumerable{Page}"/> iteration.</summary>
public sealed class Document : IDisposable, IEnumerable<Page>
{
    private readonly SafeDocumentHandle _handle;

    internal Document(nint raw) => _handle = new SafeDocumentHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>Opens a document from a filesystem path.</summary>
    public static unsafe Document Open(string path, OpenOptions? options = null, Context? context = null)
    {
        nint ctxRaw = context?.RawHandle ?? 0;
        if (options is null)
        {
            nint raw = NativeMethods.rupdf_document_open(ctxRaw, path, null, out nint err);
            return new Document(NativeMarshaling.CheckPtr(raw, err));
        }

        nint pwPtr = options.Password is not null ? Marshal.StringToCoTaskMemUTF8(options.Password) : 0;
        nint cssPtr = options.Layout.UserCss is not null ? Marshal.StringToCoTaskMemUTF8(options.Layout.UserCss) : 0;
        try
        {
            var nativeOpts = NativeMethods.rupdf_open_options_default();
            nativeOpts.Password = pwPtr;
            nativeOpts.Layout.Width = options.Layout.Width;
            nativeOpts.Layout.Height = options.Layout.Height;
            nativeOpts.Layout.FontSize = options.Layout.FontSize;
            nativeOpts.Layout.UserCss = cssPtr;
            nativeOpts.Layout.DocumentCss = (byte)(options.Layout.DocumentCss ? 1 : 0);
            nativeOpts.MaxBitmapBytes = options.MaxBitmapBytes;
            nativeOpts.MaxDecodedStreamBytes = options.MaxDecodedStreamBytes;
            nativeOpts.Cancel = options.Cancel?.RawHandle ?? 0;
            nativeOpts.Resources = options.Resources?.RawHandle ?? 0;
            nint raw = NativeMethods.rupdf_document_open(ctxRaw, path, &nativeOpts, out nint err);
            return new Document(NativeMarshaling.CheckPtr(raw, err));
        }
        finally
        {
            if (pwPtr != 0) Marshal.ZeroFreeCoTaskMemUTF8(pwPtr);
            if (cssPtr != 0) Marshal.FreeCoTaskMem(cssPtr);
        }
    }

    /// <summary>Opens a document from in-memory bytes with an optional filename/extension/MIME hint.</summary>
    public static unsafe Document OpenBytes(ReadOnlySpan<byte> data, string? hint = null, OpenOptions? options = null, Context? context = null)
    {
        nint ctxRaw = context?.RawHandle ?? 0;
        nint pwPtr = options?.Password is not null ? Marshal.StringToCoTaskMemUTF8(options.Password) : 0;
        nint cssPtr = options?.Layout.UserCss is not null ? Marshal.StringToCoTaskMemUTF8(options.Layout.UserCss) : 0;
        try
        {
            fixed (byte* ptr = data)
            {
                if (options is null)
                {
                    nint rawDefault = NativeMethods.rupdf_document_open_bytes(ctxRaw, ptr, (nuint)data.Length, hint, null, out nint errDefault);
                    return new Document(NativeMarshaling.CheckPtr(rawDefault, errDefault));
                }

                var nativeOpts = NativeMethods.rupdf_open_options_default();
                nativeOpts.Password = pwPtr;
                nativeOpts.Layout.Width = options.Layout.Width;
                nativeOpts.Layout.Height = options.Layout.Height;
                nativeOpts.Layout.FontSize = options.Layout.FontSize;
                nativeOpts.Layout.UserCss = cssPtr;
                nativeOpts.Layout.DocumentCss = (byte)(options.Layout.DocumentCss ? 1 : 0);
                nativeOpts.MaxBitmapBytes = options.MaxBitmapBytes;
                nativeOpts.MaxDecodedStreamBytes = options.MaxDecodedStreamBytes;
                nativeOpts.Cancel = options.Cancel?.RawHandle ?? 0;
                nativeOpts.Resources = options.Resources?.RawHandle ?? 0;
                nint raw = NativeMethods.rupdf_document_open_bytes(ctxRaw, ptr, (nuint)data.Length, hint, &nativeOpts, out nint err);
                return new Document(NativeMarshaling.CheckPtr(raw, err));
            }
        }
        finally
        {
            if (pwPtr != 0) Marshal.ZeroFreeCoTaskMemUTF8(pwPtr);
            if (cssPtr != 0) Marshal.FreeCoTaskMem(cssPtr);
        }
    }

    /// <summary>Returns a thread-safe reference-counted clone of this document handle.</summary>
    public Document Clone() => new(NativeMethods.rupdf_document_clone(_handle.Raw));

    /// <summary>Detected document format.</summary>
    public DocumentFormat Format => (DocumentFormat)NativeMethods.rupdf_document_format(_handle.Raw);

    /// <summary>Number of pages in this document.</summary>
    public int PageCount
    {
        get
        {
            nuint count = NativeMethods.rupdf_document_page_count(_handle.Raw, out nint err);
            NativeMarshaling.ThrowIfError(0, err);
            return checked((int)count);
        }
    }

    /// <summary>Whether this document is a password-locked PDF.</summary>
    public bool NeedsPassword => NativeMethods.rupdf_document_needs_password(_handle.Raw);

    /// <summary>Whether this document supports reflow pagination.</summary>
    public bool IsReflowable => NativeMethods.rupdf_document_is_reflowable(_handle.Raw);

    /// <summary>Authenticates a locked PDF with <paramref name="password"/>.</summary>
    public bool Authenticate(string password)
    {
        bool ok = NativeMethods.rupdf_document_authenticate(_handle.Raw, password, out nint err);
        NativeMarshaling.ThrowIfError(0, err);
        return ok;
    }

    /// <summary>Re-paginates a reflowable document to <paramref name="layout"/>.</summary>
    public unsafe bool Relayout(Layout layout)
    {
        nint cssPtr = layout.UserCss is not null ? Marshal.StringToCoTaskMemUTF8(layout.UserCss) : 0;
        try
        {
            var native = new NativeLayout
            {
                Width = layout.Width,
                Height = layout.Height,
                FontSize = layout.FontSize,
                UserCss = cssPtr,
                DocumentCss = (byte)(layout.DocumentCss ? 1 : 0),
            };
            bool changed = NativeMethods.rupdf_document_layout(_handle.Raw, &native, out nint err);
            NativeMarshaling.ThrowIfError(0, err);
            return changed;
        }
        finally
        {
            if (cssPtr != 0) Marshal.FreeCoTaskMem(cssPtr);
        }
    }

    /// <summary>Reads a metadata value by key name (e.g. <c>"title"</c>, <c>"author"</c>).</summary>
    public string? GetMetadata(string key)
    {
        nint raw = NativeMethods.rupdf_document_metadata(_handle.Raw, key, out nint err);
        return NativeMarshaling.TakeOptionalString(raw, err);
    }

    /// <summary>Loads 0-based page <paramref name="index"/>.</summary>
    public Page LoadPage(int index)
    {
        if (index < 0) throw new ArgumentOutOfRangeException(nameof(index));
        nint raw = NativeMethods.rupdf_document_load_page(_handle.Raw, (nuint)index, out nint err);
        return new Page(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Indexer loading 0-based page <paramref name="index"/>.</summary>
    public Page this[int index] => LoadPage(index);

    /// <summary>Returns the flattened document outline (table of contents).</summary>
    public IReadOnlyList<OutlineItem> GetOutline()
    {
        nint raw = NativeMethods.rupdf_document_outline(_handle.Raw, out nint err);
        using var outline = new SafeOutlineHandle(NativeMarshaling.CheckPtr(raw, err));
        int count = (int)NativeMethods.rupdf_outline_count(outline.Raw);
        var list = new List<OutlineItem>(count);
        for (int i = 0; i < count; i++)
        {
            uint level = NativeMethods.rupdf_outline_level(outline.Raw, (nuint)i);
            int page = NativeMethods.rupdf_outline_page(outline.Raw, (nuint)i);
            bool open = NativeMethods.rupdf_outline_is_open(outline.Raw, (nuint)i);
            string title = NativeMarshaling.TakeString(NativeMethods.rupdf_outline_title(outline.Raw, (nuint)i, out nint tErr), tErr);
            string? uri = NativeMarshaling.TakeOptionalString(NativeMethods.rupdf_outline_uri(outline.Raw, (nuint)i, out nint uErr), uErr);
            list.Add(new OutlineItem(level, title, page, uri, open));
        }
        return list;
    }

    /// <summary>Searches all pages in parallel for <paramref name="needle"/>.</summary>
    public IReadOnlyList<SearchHit> SearchAll(string needle, string? options = null)
    {
        nint raw = NativeMethods.rupdf_document_search(_handle.Raw, needle, options, out nint err);
        using var hits = new SafeSearchHitHandle(NativeMarshaling.CheckPtr(raw, err));
        return SearchHit.ReadAll(hits);
    }

    /// <summary>Alias for <see cref="SearchAll"/> searching all pages in parallel for <paramref name="needle"/>.</summary>
    public IReadOnlyList<SearchHit> Search(string needle, string? options = null) =>
        SearchAll(needle, options);

    /// <summary>Converts this document to <paramref name="outPath"/>.</summary>
    public unsafe void ConvertToPath(string outPath, string? format = null, string? options = null, int[]? pages = null)
    {
        nuint[]? nativePages = pages is not null ? Array.ConvertAll(pages, p => (nuint)p) : null;
        fixed (nuint* pPtr = nativePages)
        {
            int code = NativeMethods.rupdf_document_convert_to_path(
                _handle.Raw, outPath, format, options, pPtr, (nuint)(nativePages?.Length ?? 0), out nint err);
            NativeMarshaling.ThrowIfError(code, err);
        }
    }

    /// <summary>Converts this document into an in-memory byte array in <paramref name="format"/>.</summary>
    public unsafe byte[] ConvertToBytes(string format, string? options = null, int[]? pages = null)
    {
        nuint[]? nativePages = pages is not null ? Array.ConvertAll(pages, p => (nuint)p) : null;
        fixed (nuint* pPtr = nativePages)
        {
            int code = NativeMethods.rupdf_document_convert_to_bytes(
                _handle.Raw, format, options, pPtr, (nuint)(nativePages?.Length ?? 0), out nint data, out nuint len, out nint err);
            NativeMarshaling.ThrowIfError(code, err);
            return NativeMarshaling.TakeBytes(data, len);
        }
    }

    /// <summary>Compares this document against <paramref name="other"/> in parallel.</summary>
    public ComparisonReport Compare(Document other, int mode = 2, float dpi = 150f)
    {
        nint raw = NativeMethods.rupdf_document_compare(_handle.Raw, other.RawHandle, mode, dpi, out nint err);
        return new ComparisonReport(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Validates PDF structure plus optional PDF/A and PDF/UA profiles.</summary>
    public ValidationReport ValidatePdf(string? pdfaLevel = null, string? pdfuaLevel = null)
    {
        nint raw = NativeMethods.rupdf_document_validate_pdf(_handle.Raw, pdfaLevel, pdfuaLevel, out nint err);
        return new ValidationReport(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Iterates over every page in the document. Callers should dispose each yielded <see cref="Page"/>.</summary>
    public IEnumerator<Page> GetEnumerator()
    {
        int count = PageCount;
        for (int i = 0; i < count; i++)
        {
            yield return LoadPage(i);
        }
    }

    IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Dedicated Office document handle (DOCX, XLSX, PPTX, ODT, ODS, ODP, HWPX).</summary>
public sealed class OfficeDocument : IDisposable
{
    private readonly SafeOfficeDocumentHandle _handle;

    internal OfficeDocument(nint raw) => _handle = new SafeOfficeDocumentHandle(raw);

    /// <summary>Opens an Office file from disk.</summary>
    public static unsafe OfficeDocument Open(string path, Context? context = null)
    {
        nint raw = NativeMethods.rupdf_office_document_open(context?.RawHandle ?? 0, path, null, out nint err);
        return new OfficeDocument(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Opens an Office file from memory.</summary>
    public static unsafe OfficeDocument OpenBytes(ReadOnlySpan<byte> data, string? hint = null, Context? context = null)
    {
        fixed (byte* ptr = data)
        {
            nint raw = NativeMethods.rupdf_office_document_open_bytes(context?.RawHandle ?? 0, ptr, (nuint)data.Length, hint, null, out nint err);
            return new OfficeDocument(NativeMarshaling.CheckPtr(raw, err));
        }
    }

    /// <summary>Office document format.</summary>
    public DocumentFormat Format => (DocumentFormat)NativeMethods.rupdf_office_document_format(_handle.Raw);

    /// <summary>Number of paginated pages.</summary>
    public int PageCount
    {
        get
        {
            nuint n = NativeMethods.rupdf_office_document_page_count(_handle.Raw, out nint err);
            NativeMarshaling.ThrowIfError(0, err);
            return checked((int)n);
        }
    }

    /// <summary>Re-paginates the Office document to new page dimensions.</summary>
    public void Relayout(float width, float height, float fontSize = 12f)
    {
        int code = NativeMethods.rupdf_office_document_layout(_handle.Raw, width, height, fontSize, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Renders 0-based page <paramref name="pageIndex"/>.</summary>
    public unsafe Pixmap RenderPage(int pageIndex, RenderConfig? config = null)
    {
        var nativeCfg = (config ?? new RenderConfig()).ToNative();
        nint raw = NativeMethods.rupdf_office_document_render_page(_handle.Raw, (nuint)pageIndex, &nativeCfg, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Exports the Office document to PDF bytes.</summary>
    public byte[] ToPdfBytes()
    {
        int code = NativeMethods.rupdf_office_document_to_pdf_bytes(_handle.Raw, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <summary>Returns a unified <see cref="Document"/> view backed by this Office document.</summary>
    public Document AsDocument()
    {
        nint raw = NativeMethods.rupdf_office_document_as_document(_handle.Raw, out nint err);
        return new Document(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}
