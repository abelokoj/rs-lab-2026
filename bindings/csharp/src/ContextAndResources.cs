using RuPDF.Native;

namespace RuPDF;

/// <summary>Thread-safe configuration context holding default limits and font libraries.</summary>
public sealed class Context : IDisposable
{
    private readonly SafeContextHandle _handle;

    /// <summary>Creates a new RuPDF context.</summary>
    public Context()
    {
        nint raw = NativeMethods.rupdf_context_new();
        if (raw == 0)
        {
            throw new RuPdfException(ErrorCode.Other, "Failed to allocate RuPDF context.");
        }
        _handle = new SafeContextHandle(raw);
    }

    internal nint RawHandle => _handle.Raw;

    /// <summary>Gets or sets the maximum bitmap allocation limit in bytes.</summary>
    public nuint MaxBitmapBytes
    {
        get => NativeMethods.rupdf_context_max_bitmap(_handle.Raw);
        set => NativeMethods.rupdf_context_set_max_bitmap(_handle.Raw, value);
    }

    /// <summary>Sets the maximum decoded stream size in bytes.</summary>
    public void SetMaxDecodedStreamBytes(nuint maxBytes) =>
        NativeMethods.rupdf_context_set_max_decoded_stream(_handle.Raw, maxBytes);

    /// <summary>Drains non-fatal diagnostic warnings collected on this context.</summary>
    public string? TakeWarnings()
    {
        nint raw = NativeMethods.rupdf_context_take_warnings(_handle.Raw, out nint err);
        return NativeMarshaling.TakeOptionalString(raw, err);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Thread-safe cooperative cancellation token for long RuPDF operations.</summary>
public sealed class CancelToken : IDisposable
{
    private readonly SafeCancelTokenHandle _handle;

    /// <summary>Creates a new uncancelled token.</summary>
    public CancelToken()
    {
        nint raw = NativeMethods.rupdf_cancel_token_new();
        if (raw == 0)
        {
            throw new RuPdfException(ErrorCode.Other, "Failed to allocate CancelToken.");
        }
        _handle = new SafeCancelTokenHandle(raw);
    }

    internal CancelToken(nint raw) => _handle = new SafeCancelTokenHandle(raw);

    internal nint RawHandle => _handle.Raw;

    /// <summary>Returns a clone sharing the same underlying atomic cancellation flag.</summary>
    public CancelToken Clone() => new(NativeMethods.rupdf_cancel_token_clone(_handle.Raw));

    /// <summary>Signals cancellation to all operations sharing this token.</summary>
    public void Cancel() => NativeMethods.rupdf_cancel_token_cancel(_handle.Raw);

    /// <summary>Returns <see langword="true"/> once <see cref="Cancel"/> has been called.</summary>
    public bool IsCancelled => NativeMethods.rupdf_cancel_token_is_cancelled(_handle.Raw);

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Color space definition (Gray, sRGB, BGR, CMYK, or ICC-based).</summary>
public sealed class ColorSpace : IDisposable
{
    private readonly SafeColorSpaceHandle _handle;

    internal ColorSpace(nint raw) => _handle = new SafeColorSpaceHandle(raw);

    internal nint RawHandle => _handle.Raw;

    /// <summary>Device gray color space.</summary>
    public static ColorSpace DeviceGray() => new(NativeMethods.rupdf_color_space_device_gray());

    /// <summary>Device sRGB color space.</summary>
    public static ColorSpace DeviceRgb() => new(NativeMethods.rupdf_color_space_device_rgb());

    /// <summary>Device BGR color space.</summary>
    public static ColorSpace DeviceBgr() => new(NativeMethods.rupdf_color_space_device_bgr());

    /// <summary>Device CMYK color space.</summary>
    public static ColorSpace DeviceCmyk() => new(NativeMethods.rupdf_color_space_device_cmyk());

    /// <summary>Creates an ICC-based color space from raw profile bytes.</summary>
    public static unsafe ColorSpace FromIcc(ReadOnlySpan<byte> iccProfile, int components)
    {
        fixed (byte* ptr = iccProfile)
        {
            nint raw = NativeMethods.rupdf_color_space_from_icc(ptr, (nuint)iccProfile.Length, (nuint)components, out nint err);
            return new ColorSpace(NativeMarshaling.CheckPtr(raw, err));
        }
    }

    /// <summary>Number of color components in this space.</summary>
    public int Components => (int)NativeMethods.rupdf_color_space_components(_handle.Raw);

    /// <summary>Descriptive name of this color space.</summary>
    public string Name
    {
        get
        {
            nint raw = NativeMethods.rupdf_color_space_name(_handle.Raw, out nint err);
            return NativeMarshaling.TakeString(raw, err);
        }
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}

/// <summary>Read-only archive container (ZIP, TAR, CFB, RAR, or filesystem folder).</summary>
public sealed class Archive : IDisposable
{
    private readonly SafeArchiveHandle _handle;

    internal Archive(nint raw) => _handle = new SafeArchiveHandle(raw);

    internal nint RawHandle => _handle.Raw;

    /// <summary>Opens an archive from in-memory bytes.</summary>
    public static unsafe Archive OpenBytes(ReadOnlySpan<byte> data)
    {
        fixed (byte* ptr = data)
        {
            nint raw = NativeMethods.rupdf_archive_open_bytes(ptr, (nuint)data.Length, out nint err);
            return new Archive(NativeMarshaling.CheckPtr(raw, err));
        }
    }

    /// <summary>Opens a filesystem directory as a read-only archive.</summary>
    public static Archive OpenFolder(string path)
    {
        nint raw = NativeMethods.rupdf_archive_open_folder(path, out nint err);
        return new Archive(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Number of file entries in the archive.</summary>
    public int EntryCount => (int)NativeMethods.rupdf_archive_entry_count(_handle.Raw);

    /// <summary>Lists all entry names in the archive.</summary>
    public IReadOnlyList<string> EntryNames()
    {
        int count = EntryCount;
        var list = new List<string>(count);
        for (int i = 0; i < count; i++)
        {
            nint raw = NativeMethods.rupdf_archive_entry_name(_handle.Raw, (nuint)i, out nint err);
            list.Add(NativeMarshaling.TakeString(raw, err));
        }
        return list;
    }

    /// <summary>Returns <see langword="true"/> if an entry named <paramref name="name"/> exists.</summary>
    public bool Contains(string name) => NativeMethods.rupdf_archive_contains(_handle.Raw, name);

    /// <summary>Reads an entry's bytes from the archive.</summary>
    public byte[] ReadEntry(string name, nuint maxBytes = 0)
    {
        int code = NativeMethods.rupdf_archive_read_entry(_handle.Raw, name, maxBytes, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}
