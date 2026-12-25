using System.Runtime.InteropServices;
using RuPDF.Native;

namespace RuPDF;

/// <summary>Error codes surfaced by the native <c>rupdf_c</c> engine.</summary>
public enum ErrorCode
{
    /// <summary>Operation completed without error.</summary>
    Ok = 0,
    /// <summary>Null pointer passed across native boundary.</summary>
    NullPointer = 1,
    /// <summary>Invalid argument or option syntax.</summary>
    InvalidArgument = 2,
    /// <summary>I/O error.</summary>
    Io = 3,
    /// <summary>Input bytes did not match any supported format.</summary>
    UnrecognizedFormat = 4,
    /// <summary>Encrypted document requires a password.</summary>
    PasswordRequired = 5,
    /// <summary>Supplied password was rejected.</summary>
    WrongPassword = 6,
    /// <summary>PDF-only operation called on a non-PDF document.</summary>
    NotPdf = 7,
    /// <summary>Page index out of range.</summary>
    PageOutOfRange = 8,
    /// <summary>Operation cancelled via <see cref="CancelToken"/>.</summary>
    Cancelled = 9,
    /// <summary>Configured memory or nesting limit exceeded.</summary>
    LimitExceeded = 10,
    /// <summary>Progressive loading needs more bytes.</summary>
    MissingData = 11,
    /// <summary>PDF syntax or serialization error.</summary>
    Syntax = 12,
    /// <summary>Rendering or pixmap error.</summary>
    Render = 13,
    /// <summary>Invalid search pattern.</summary>
    Search = 14,
    /// <summary>Output writer error.</summary>
    Output = 15,
    /// <summary>Interactive annotation or form error.</summary>
    Interactive = 16,
    /// <summary>HTML/CSS Story layout error.</summary>
    Story = 17,
    /// <summary>Barcode encoding or decoding error.</summary>
    Barcode = 18,
    /// <summary>OCR recognition or model error.</summary>
    Ocr = 19,
    /// <summary>Archive container error.</summary>
    Archive = 20,
    /// <summary>Color space or ICC profile error.</summary>
    Color = 21,
    /// <summary>Signature or protection error.</summary>
    Protect = 22,
    /// <summary>Internal panic caught at native boundary.</summary>
    Panic = 99,
    /// <summary>Other error.</summary>
    Other = 100,
}

/// <summary>Document formats recognized by RuPDF.</summary>
public enum DocumentFormat
{
    /// <summary>Unknown format.</summary>
    Unknown = 0,
    /// <summary>PDF 1.0–2.0.</summary>
    Pdf = 1,
    /// <summary>EPUB 2/3.</summary>
    Epub = 2,
    /// <summary>SVG.</summary>
    Svg = 3,
    /// <summary>HTML.</summary>
    Html = 4,
    /// <summary>XHTML.</summary>
    Xhtml = 5,
    /// <summary>XPS / OpenXPS.</summary>
    Xps = 6,
    /// <summary>Comic archive (CBZ/CBT/CBR/CB7).</summary>
    Cbz = 7,
    /// <summary>Raster image.</summary>
    Image = 8,
    /// <summary>FictionBook 2.</summary>
    Fb2 = 9,
    /// <summary>Markdown.</summary>
    Markdown = 10,
    /// <summary>MOBI / AZW3.</summary>
    Mobi = 11,
    /// <summary>Plain text.</summary>
    Text = 12,
    /// <summary>Microsoft Word DOCX.</summary>
    Docx = 13,
    /// <summary>Microsoft Excel XLSX.</summary>
    Xlsx = 14,
    /// <summary>Microsoft PowerPoint PPTX.</summary>
    Pptx = 15,
    /// <summary>Hancom Office HWPX.</summary>
    Hwpx = 16,
    /// <summary>OpenDocument Text ODT.</summary>
    Odt = 17,
    /// <summary>OpenDocument Spreadsheet ODS.</summary>
    Ods = 18,
    /// <summary>OpenDocument Presentation ODP.</summary>
    Odp = 19,
    /// <summary>Gzip wrapper.</summary>
    Gzip = 20,
}

/// <summary>Exception thrown by RuPDF operations when the native engine reports an error.</summary>
public sealed class RuPdfException : Exception
{
    /// <summary>Typed native error code.</summary>
    public ErrorCode Code { get; }

    /// <summary>Initializes a new <see cref="RuPdfException"/>.</summary>
    public RuPdfException(ErrorCode code, string message) : base(message)
    {
        Code = code;
    }
}

/// <summary>2D Cartesian point in page points or pixel coordinates.</summary>
public readonly record struct Point(float X, float Y)
{
    internal NativePoint ToNative() => new() { X = X, Y = Y };
    internal static Point FromNative(NativePoint p) => new(p.X, p.Y);
}

/// <summary>Axis-aligned floating-point bounding rectangle.</summary>
public readonly record struct Rect(float X0, float Y0, float X1, float Y1)
{
    /// <summary>Horizontal span.</summary>
    public float Width => MathF.Max(0f, X1 - X0);
    /// <summary>Vertical span.</summary>
    public float Height => MathF.Max(0f, Y1 - Y0);
    /// <summary>Whether the rectangle encloses no area.</summary>
    public bool IsEmpty => !(X1 > X0 && Y1 > Y0);

    internal NativeRect ToNative() => new() { X0 = X0, Y0 = Y0, X1 = X1, Y1 = Y1 };
    internal static Rect FromNative(NativeRect r) => new(r.X0, r.Y0, r.X1, r.Y1);
}

/// <summary>Axis-aligned integer pixel rectangle.</summary>
public readonly record struct IntRect(int X0, int Y0, int X1, int Y1)
{
    /// <summary>Width in pixels.</summary>
    public int Width => Math.Max(0, X1 - X0);
    /// <summary>Height in pixels.</summary>
    public int Height => Math.Max(0, Y1 - Y0);

    internal NativeIRect ToNative() => new() { X0 = X0, Y0 = Y0, X1 = X1, Y1 = Y1 };
    internal static IntRect FromNative(NativeIRect r) => new(r.X0, r.Y0, r.X1, r.Y1);
}

/// <summary>Oriented four-corner quadrilateral in page space.</summary>
public readonly record struct Quad(Point Ul, Point Ur, Point Ll, Point Lr)
{
    internal NativeQuad ToNative() => new()
    {
        Ul = Ul.ToNative(),
        Ur = Ur.ToNative(),
        Ll = Ll.ToNative(),
        Lr = Lr.ToNative(),
    };

    internal static Quad FromNative(NativeQuad q) => new(
        Point.FromNative(q.Ul),
        Point.FromNative(q.Ur),
        Point.FromNative(q.Ll),
        Point.FromNative(q.Lr));
}

/// <summary>2D affine transformation matrix <c>[a b 0; c d 0; e f 1]</c>.</summary>
public readonly record struct Matrix(float A, float B, float C, float D, float E, float F)
{
    /// <summary>Identity transformation matrix.</summary>
    public static Matrix Identity => new(1f, 0f, 0f, 1f, 0f, 0f);

    /// <summary>Creates a scaling matrix.</summary>
    public static Matrix Scale(float sx, float sy) => new(sx, 0f, 0f, sy, 0f, 0f);

    /// <summary>Creates a translation matrix.</summary>
    public static Matrix Translate(float tx, float ty) => new(1f, 0f, 0f, 1f, tx, ty);

    /// <summary>Concatenates this matrix followed by <paramref name="other"/>.</summary>
    public Matrix Concat(Matrix other) => FromNative(NativeMethods.rupdf_matrix_concat(ToNative(), other.ToNative()));

    /// <summary>Inverts this matrix, or returns <see langword="null"/> if singular.</summary>
    public Matrix? Invert() => NativeMethods.rupdf_matrix_invert(ToNative(), out var inv) ? FromNative(inv) : null;

    /// <summary>Transforms a point.</summary>
    public Point Transform(Point point) => Point.FromNative(NativeMethods.rupdf_matrix_transform_point(ToNative(), point.ToNative()));

    /// <summary>Transforms a rectangle into its enclosing axis-aligned bounds.</summary>
    public Rect Transform(Rect rect) => Rect.FromNative(NativeMethods.rupdf_matrix_transform_rect(ToNative(), rect.ToNative()));

    internal NativeMatrix ToNative() => new() { A = A, B = B, C = C, D = D, E = E, F = F };
    internal static Matrix FromNative(NativeMatrix m) => new(m.A, m.B, m.C, m.D, m.E, m.F);
}

/// <summary>Pagination parameters for reflowable documents.</summary>
public sealed class Layout
{
    /// <summary>Page width in points.</summary>
    public float Width { get; set; } = 420f;
    /// <summary>Page height in points.</summary>
    public float Height { get; set; } = 595f;
    /// <summary>Default font size in points.</summary>
    public float FontSize { get; set; } = 12f;
    /// <summary>Optional user CSS rules.</summary>
    public string? UserCss { get; set; }
    /// <summary>Whether document stylesheets are honored.</summary>
    public bool DocumentCss { get; set; } = true;
}

/// <summary>Settings controlling document opening.</summary>
public sealed class OpenOptions
{
    /// <summary>Optional password for encrypted PDFs.</summary>
    public string? Password { get; set; }
    /// <summary>Initial pagination layout for reflowable documents.</summary>
    public Layout Layout { get; set; } = new();
    /// <summary>Maximum bitmap allocation limit in bytes (0 = default).</summary>
    public nuint MaxBitmapBytes { get; set; }
    /// <summary>Maximum decoded stream size limit in bytes (0 = default).</summary>
    public nuint MaxDecodedStreamBytes { get; set; }
    /// <summary>Optional cooperative cancellation token.</summary>
    public CancelToken? Cancel { get; set; }
    /// <summary>Optional external archive for standalone HTML/SVG assets.</summary>
    public Archive? Resources { get; set; }
}

/// <summary>Page rasterization settings.</summary>
public sealed class RenderConfig
{
    /// <summary>Target DPI (default 72).</summary>
    public float Dpi { get; set; } = 72f;
    /// <summary>Additional clockwise rotation in degrees.</summary>
    public float Rotation { get; set; }
    /// <summary>Optional explicit affine transform overriding <see cref="Dpi"/> and <see cref="Rotation"/>.</summary>
    public Matrix? Transform { get; set; }
    /// <summary>Optional pixel clipping region.</summary>
    public IntRect? Area { get; set; }
    /// <summary>Optional target color space (defaults to device sRGB).</summary>
    public ColorSpace? ColorSpace { get; set; }
    /// <summary>Whether to include premultiplied alpha.</summary>
    public bool Alpha { get; set; }
    /// <summary>Whether to start from a transparent backdrop instead of white paper.</summary>
    public bool TransparentBackground { get; set; }
    /// <summary>Whether to render 16-bit samples instead of 8-bit samples.</summary>
    public bool Depth16 { get; set; }
    /// <summary>Whether anti-aliasing is enabled.</summary>
    public bool AntiAliasing { get; set; } = true;
    /// <summary>Page parts: 0 = all, 1 = contents, 2 = annotations.</summary>
    public int Parts { get; set; }
    /// <summary>Usage mode: 0 = view, 1 = print, 2 = export.</summary>
    public int Usage { get; set; }
    /// <summary>Optional cancellation token.</summary>
    public CancelToken? Cancel { get; set; }

    internal NativeRenderConfig ToNative()
    {
        var cfg = NativeMethods.rupdf_render_config_default();
        cfg.Dpi = Dpi;
        cfg.Rotation = Rotation;
        if (Transform is { } m)
        {
            cfg.HasTransform = 1;
            cfg.Transform = m.ToNative();
        }
        if (Area is { } a)
        {
            cfg.HasArea = 1;
            cfg.Area = a.ToNative();
        }
        cfg.ColorSpace = ColorSpace?.RawHandle ?? 0;
        cfg.Alpha = (byte)(Alpha ? 1 : 0);
        cfg.TransparentBackground = (byte)(TransparentBackground ? 1 : 0);
        cfg.Depth16 = (byte)(Depth16 ? 1 : 0);
        cfg.AntiAliasing = AntiAliasing ? 1 : 0;
        cfg.Parts = Parts;
        cfg.Usage = Usage;
        cfg.Cancel = Cancel?.RawHandle ?? 0;
        return cfg;
    }
}

/// <summary>Library version metadata.</summary>
public static class RuPdfInfo
{
    /// <summary>Returns the native library version string.</summary>
    public static string Version => Marshal.PtrToStringUTF8(NativeMethods.rupdf_version()) ?? "0.1.0";

    /// <summary>Returns the native C ABI major version.</summary>
    public static uint AbiVersion => NativeMethods.rupdf_abi_version();
}
