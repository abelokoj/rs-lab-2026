using RuPDF.Native;

namespace RuPDF;

/// <summary>Result of placing reflowable HTML/CSS content into a rectangular area.</summary>
public readonly record struct Placement(Rect Area, Rect Filled, float Scale, bool More)
{
    internal static Placement FromNative(NativePlacement p) =>
        new(Rect.FromNative(p.Area), Rect.FromNative(p.Filled), p.Scale, p.More != 0);
}

/// <summary>HTML/CSS reflowable Story engine for laying out dynamic content into arbitrary areas.</summary>
public sealed class Story : IDisposable
{
    private readonly SafeStoryHandle _handle;

    /// <summary>Creates a new Story from HTML markup and optional CSS/archive.</summary>
    public Story(string html, string? userCss = null, float fontSize = 12f, Archive? archive = null)
    {
        nint raw = NativeMethods.rupdf_story_new(html, userCss, fontSize, archive?.RawHandle ?? 0, out nint err);
        _handle = new SafeStoryHandle(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Whether all content has been placed and advanced.</summary>
    public bool IsFinished => NativeMethods.rupdf_story_is_finished(_handle.Raw);

    /// <summary>Appends a DOM element to <c>&lt;body&gt;</c> and restarts layout.</summary>
    public void AppendElement(string tag, string? text = null, string? styleProperty = null, string? styleValue = null)
    {
        int code = NativeMethods.rupdf_story_append_element(_handle.Raw, tag, text, styleProperty, styleValue, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Places remaining content into <paramref name="area"/>.</summary>
    public Placement Place(Rect area)
    {
        int code = NativeMethods.rupdf_story_place(_handle.Raw, area.ToNative(), out var placement, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return Placement.FromNative(placement);
    }

    /// <summary>Fits remaining content into <paramref name="area"/> by scale (0), width (1), or height (2).</summary>
    public Placement PlaceFitted(Rect area, int fitMode, float minValue, float maxValue)
    {
        int code = NativeMethods.rupdf_story_place_fitted(_handle.Raw, area.ToNative(), fitMode, minValue, maxValue, out var placement, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return Placement.FromNative(placement);
    }

    /// <summary>Draws the last placement into a <see cref="DisplayList"/>.</summary>
    public DisplayList DrawToDisplayList(Rect bounds, Matrix? transform = null)
    {
        var m = (transform ?? Matrix.Identity).ToNative();
        nint raw = NativeMethods.rupdf_story_draw_to_display_list(_handle.Raw, bounds.ToNative(), m, out nint err);
        return new DisplayList(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Draws the last placement directly into a <see cref="DocumentWriter"/>.</summary>
    public void DrawToWriter(DocumentWriter writer, Rect pageBounds, Matrix? transform = null)
    {
        var m = (transform ?? Matrix.Identity).ToNative();
        int code = NativeMethods.rupdf_story_draw_to_writer(_handle.Raw, writer.RawHandle, pageBounds.ToNative(), m, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Advances past the last placement.</summary>
    public void Advance() => NativeMethods.rupdf_story_advance(_handle.Raw);

    /// <summary>Restarts pagination from the start of the story.</summary>
    public void Restart() => NativeMethods.rupdf_story_restart(_handle.Raw);

    /// <summary>Paginates the entire story and returns PDF bytes.</summary>
    public byte[] WritePdfBytes(Rect pageBounds, Rect contentRect)
    {
        int code = NativeMethods.rupdf_story_write_pdf_bytes(_handle.Raw, pageBounds.ToNative(), contentRect.ToNative(), out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Streaming multi-format document writer (PDF, PNG, SVG, DOCX, ODT, XLSX, EPUB, Markdown, CBZ, etc.).</summary>
public sealed class DocumentWriter : IDisposable
{
    private readonly SafeWriterHandle _handle;

    private DocumentWriter(nint raw) => _handle = new SafeWriterHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>Creates a writer targeting a filesystem path.</summary>
    public static DocumentWriter ToPath(string path, string? format = null, string? options = null)
    {
        nint raw = NativeMethods.rupdf_writer_new_path(path, format, options, out nint err);
        return new DocumentWriter(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Creates an in-memory writer for <paramref name="format"/>.</summary>
    public static DocumentWriter ToMemory(string format, string? options = null)
    {
        nint raw = NativeMethods.rupdf_writer_new_memory(format, options, out nint err);
        return new DocumentWriter(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Sets document metadata prior to writing pages.</summary>
    public void SetInfo(string? title = null, string? author = null, string? subject = null)
    {
        int code = NativeMethods.rupdf_writer_set_info(_handle.Raw, title, author, subject, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Adds one page represented by <paramref name="displayList"/>.</summary>
    public void AddPage(DisplayList displayList)
    {
        int code = NativeMethods.rupdf_writer_add_page(_handle.Raw, displayList.RawHandle, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Finalizes and flushes the output file.</summary>
    public void Finish()
    {
        int code = NativeMethods.rupdf_writer_finish(_handle.Raw, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Finalizes an in-memory writer and returns all written bytes.</summary>
    public byte[] FinishBytes()
    {
        int code = NativeMethods.rupdf_writer_finish_bytes(_handle.Raw, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Whole-document text and visual comparison report.</summary>
public sealed class ComparisonReport : IDisposable
{
    private readonly SafeComparisonReportHandle _handle;

    internal ComparisonReport(nint raw) => _handle = new SafeComparisonReportHandle(raw);

    /// <summary>Whether the two documents matched on all compared pages.</summary>
    public bool IsEqual => NativeMethods.rupdf_comparison_report_is_equal(_handle.Raw);

    /// <summary>Number of pages with detected differences.</summary>
    public int DifferingPageCount => (int)NativeMethods.rupdf_comparison_report_differing_page_count(_handle.Raw);

    /// <summary>Returns a JSON summary of comparison metrics.</summary>
    public string Summary
    {
        get
        {
            nint raw = NativeMethods.rupdf_comparison_report_summary(_handle.Raw, out nint err);
            return NativeMarshaling.TakeString(raw, err);
        }
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>PDF structural syntax and PDF/A / PDF/UA conformance validation report.</summary>
public sealed class ValidationReport : IDisposable
{
    private readonly SafeValidationReportHandle _handle;

    internal ValidationReport(nint raw) => _handle = new SafeValidationReportHandle(raw);

    /// <summary>Whether zero structural or conformance violations were found.</summary>
    public bool IsValid => NativeMethods.rupdf_validation_report_is_valid(_handle.Raw);

    /// <summary>Number of recorded violations.</summary>
    public int ViolationCount => (int)NativeMethods.rupdf_validation_report_violation_count(_handle.Raw);

    /// <summary>Returns all human-readable conformance violation descriptions.</summary>
    public IReadOnlyList<string> GetViolations()
    {
        int count = ViolationCount;
        var list = new List<string>(count);
        for (int i = 0; i < count; i++)
        {
            nint raw = NativeMethods.rupdf_validation_report_violation(_handle.Raw, (nuint)i, out nint err);
            list.Add(NativeMarshaling.TakeString(raw, err));
        }
        return list;
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}
