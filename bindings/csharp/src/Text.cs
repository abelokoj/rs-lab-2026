using RuPDF.Native;

namespace RuPDF;

/// <summary>Kind of content block inside a <see cref="TextPage"/>.</summary>
public enum TextBlockKind
{
    /// <summary>Text block containing lines.</summary>
    Text = 0,
    /// <summary>Image block.</summary>
    Image = 1,
    /// <summary>Painted vector block.</summary>
    Vector = 2,
    /// <summary>Logical structure container block.</summary>
    Structure = 3,
    /// <summary>Detected table grid block.</summary>
    Grid = 4,
}

/// <summary>Top-level extracted block on a <see cref="TextPage"/>.</summary>
public sealed record TextBlock(int Index, TextBlockKind Kind, Rect Bounds);

/// <summary>Single reading-order line of extracted text.</summary>
public sealed record TextLine(int Index, Rect Bounds, float FontSize, string Text);

/// <summary>Text search match with page index, enclosing rectangle, and per-line quads.</summary>
public sealed record SearchHit(int PageIndex, Rect Bounds, IReadOnlyList<Quad> Quads)
{
    internal static IReadOnlyList<SearchHit> ReadAll(SafeSearchHitHandle handle)
    {
        int count = (int)NativeMethods.rupdf_search_hit_count(handle.Raw);
        var list = new List<SearchHit>(count);
        for (int i = 0; i < count; i++)
        {
            int page = (int)NativeMethods.rupdf_search_hit_page(handle.Raw, (nuint)i);
            var rect = Rect.FromNative(NativeMethods.rupdf_search_hit_rect(handle.Raw, (nuint)i));
            int qCount = (int)NativeMethods.rupdf_search_hit_quad_count(handle.Raw, (nuint)i);
            var quads = new Quad[qCount];
            for (int q = 0; q < qCount; q++)
            {
                quads[q] = Quad.FromNative(NativeMethods.rupdf_search_hit_quad(handle.Raw, (nuint)i, (nuint)q));
            }
            list.Add(new SearchHit(page, rect, quads));
        }
        return list;
    }
}

/// <summary>Structured reading-order text, blocks, lines, and tables extracted from a page.</summary>
public sealed class TextPage : IDisposable
{
    private readonly SafeTextPageHandle _handle;

    internal TextPage(nint raw) => _handle = new SafeTextPageHandle(raw);

    /// <summary>Bounding box of the text page in page points.</summary>
    public Rect Bounds => Rect.FromNative(NativeMethods.rupdf_text_page_bounds(_handle.Raw));

    /// <summary>Number of top-level blocks.</summary>
    public int BlockCount => (int)NativeMethods.rupdf_text_page_block_count(_handle.Raw);

    /// <summary>Number of reading-order lines.</summary>
    public int LineCount => (int)NativeMethods.rupdf_text_page_line_count(_handle.Raw);

    /// <summary>Number of detected tables.</summary>
    public int TableCount => (int)NativeMethods.rupdf_text_page_table_count(_handle.Raw);

    /// <summary>Formats the extracted page as <c>"text"</c>, <c>"flat"</c>, <c>"html"</c>,
    /// <c>"xhtml"</c>, <c>"xml"</c>, <c>"json"</c>, <c>"markdown"</c>, or <c>"csv"</c>.</summary>
    public string ToFormat(string format = "text")
    {
        nint raw = NativeMethods.rupdf_text_page_to_string(_handle.Raw, format, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Returns plain UTF-8 text of the page.</summary>
    public override string ToString() => ToFormat("text");

    /// <summary>Returns all top-level blocks in reading order.</summary>
    public IReadOnlyList<TextBlock> GetBlocks()
    {
        int count = BlockCount;
        var blocks = new List<TextBlock>(count);
        for (int i = 0; i < count; i++)
        {
            var bounds = Rect.FromNative(NativeMethods.rupdf_text_page_block_bounds(_handle.Raw, (nuint)i));
            var kind = (TextBlockKind)NativeMethods.rupdf_text_page_block_kind(_handle.Raw, (nuint)i);
            blocks.Add(new TextBlock(i, kind, bounds));
        }
        return blocks;
    }

    /// <summary>Returns all lines in reading order.</summary>
    public IReadOnlyList<TextLine> GetLines()
    {
        int count = LineCount;
        var lines = new List<TextLine>(count);
        for (int i = 0; i < count; i++)
        {
            var bounds = Rect.FromNative(NativeMethods.rupdf_text_page_line_bounds(_handle.Raw, (nuint)i));
            float size = NativeMethods.rupdf_text_page_line_font_size(_handle.Raw, (nuint)i);
            nint raw = NativeMethods.rupdf_text_page_line_text(_handle.Raw, (nuint)i, out nint err);
            string text = NativeMarshaling.TakeString(raw, err);
            lines.Add(new TextLine(i, bounds, size, text));
        }
        return lines;
    }

    /// <summary>Exports table <paramref name="index"/> as CSV.</summary>
    public string GetTableCsv(int index)
    {
        nint raw = NativeMethods.rupdf_text_page_table_csv(_handle.Raw, (nuint)index, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Copies text between two page-space points.</summary>
    public string CopySelection(Point start, Point end, int mode = 0)
    {
        nint raw = NativeMethods.rupdf_text_page_copy_selection(_handle.Raw, start.ToNative(), end.ToNative(), mode, out nint err);
        return NativeMarshaling.TakeString(raw, err);
    }

    /// <summary>Searches this extracted text page for <paramref name="needle"/>.</summary>
    public IReadOnlyList<SearchHit> Search(string needle, string? options = null)
    {
        nint raw = NativeMethods.rupdf_text_page_search(_handle.Raw, needle, options, out nint err);
        using var hits = new SafeSearchHitHandle(NativeMarshaling.CheckPtr(raw, err));
        return SearchHit.ReadAll(hits);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}
