using RuPDF.Native;

namespace RuPDF;

/// <summary>Rendered raster pixel buffer with zero-copy <see cref="ReadOnlySpan{Byte}"/> access.</summary>
public sealed class Pixmap : IDisposable
{
    private readonly SafePixmapHandle _handle;

    internal Pixmap(nint raw) => _handle = new SafePixmapHandle(raw);
    internal nint RawHandle => _handle.Raw;

    /// <summary>Width in pixels.</summary>
    public int Width => (int)NativeMethods.rupdf_pixmap_width(_handle.Raw);

    /// <summary>Height in pixels.</summary>
    public int Height => (int)NativeMethods.rupdf_pixmap_height(_handle.Raw);

    /// <summary>Pixel area in page pixel coordinates.</summary>
    public IntRect Area => IntRect.FromNative(NativeMethods.rupdf_pixmap_area(_handle.Raw));

    /// <summary>Interleaved channels per pixel (colorants + spots + optional alpha).</summary>
    public int Channels => (int)NativeMethods.rupdf_pixmap_channels(_handle.Raw);

    /// <summary>Bytes from one row to the next.</summary>
    public int StrideBytes => (int)NativeMethods.rupdf_pixmap_stride_bytes(_handle.Raw);

    /// <summary>Whether pixels include a premultiplied alpha channel.</summary>
    public bool HasAlpha => NativeMethods.rupdf_pixmap_has_alpha(_handle.Raw);

    /// <summary>Bits per sample (8 or 16).</summary>
    public byte BitsPerSample => NativeMethods.rupdf_pixmap_bits_per_sample(_handle.Raw);

    /// <summary>
    /// Zero-copy read-only span over the underlying sample bytes. Valid while this
    /// <see cref="Pixmap"/> remains alive and unmodified.
    /// </summary>
    public unsafe ReadOnlySpan<byte> Samples
    {
        get
        {
            nint ptr = NativeMethods.rupdf_pixmap_samples(_handle.Raw, out nuint len);
            if (ptr == 0 || len == 0)
            {
                return ReadOnlySpan<byte>.Empty;
            }
            return new ReadOnlySpan<byte>((void*)ptr, checked((int)len));
        }
    }

    /// <summary>Copies the sample buffer into a managed <see cref="byte"/> array.</summary>
    public byte[] ToArray() => Samples.ToArray();

    /// <summary>Clears the pixmap to white paper or transparent pixels.</summary>
    public void Clear(bool transparent = false) =>
        NativeMethods.rupdf_pixmap_clear(_handle.Raw, transparent);

    /// <summary>Inverts every color channel in place.</summary>
    public void Invert() => NativeMethods.rupdf_pixmap_invert(_handle.Raw);

    /// <summary>Inverts luminance while preserving hues.</summary>
    public void InvertLuminance()
    {
        int code = NativeMethods.rupdf_pixmap_invert_luminance(_handle.Raw, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Applies gamma adjustment in place.</summary>
    public void Gamma(float power) => NativeMethods.rupdf_pixmap_gamma(_handle.Raw, power);

    /// <summary>Maps black and white endpoints to RGB tint colors in place.</summary>
    public void Tint(byte blackR, byte blackG, byte blackB, byte whiteR, byte whiteG, byte whiteB)
    {
        int code = NativeMethods.rupdf_pixmap_tint(_handle.Raw, blackR, blackG, blackB, whiteR, whiteG, whiteB, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Returns a copy converted into <paramref name="colorSpace"/>.</summary>
    public Pixmap Convert(ColorSpace colorSpace)
    {
        nint raw = NativeMethods.rupdf_pixmap_convert(_handle.Raw, colorSpace.RawHandle, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Returns an opaque copy composited on white paper.</summary>
    public Pixmap ToOpaque()
    {
        nint raw = NativeMethods.rupdf_pixmap_to_opaque(_handle.Raw, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Returns a cropped copy intersecting <paramref name="area"/>.</summary>
    public Pixmap Crop(IntRect area)
    {
        nint raw = NativeMethods.rupdf_pixmap_crop(_handle.Raw, area.ToNative(), out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Returns a downsampled copy shrinking by 2^<paramref name="shift"/>.</summary>
    public Pixmap Subsample(byte shift)
    {
        nint raw = NativeMethods.rupdf_pixmap_subsample(_handle.Raw, shift, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>Detects scan skew (up to 15 degrees) and returns a straightened copy.</summary>
    public Pixmap Deskew()
    {
        nint raw = NativeMethods.rupdf_pixmap_deskew(_handle.Raw, out nint err);
        return new Pixmap(NativeMarshaling.CheckPtr(raw, err));
    }

    /// <summary>
    /// Detects a photographed page quadrilateral in this pixmap and perspective-rectifies it,
    /// returning <see langword="null"/> when no document quadrilateral is found.
    /// </summary>
    public Pixmap? Autowarp()
    {
        nint raw = NativeMethods.rupdf_pixmap_autowarp(_handle.Raw, out nint err);
        NativeMarshaling.ThrowIfError(0, err);
        return raw == 0 ? null : new Pixmap(raw);
    }

    /// <summary>Encodes this pixmap as PNG bytes.</summary>
    public byte[] ToPng()
    {
        int code = NativeMethods.rupdf_pixmap_encode_png(_handle.Raw, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <summary>Encodes this pixmap as JPEG bytes.</summary>
    public byte[] ToJpeg(byte quality = 85)
    {
        int code = NativeMethods.rupdf_pixmap_encode_jpeg(_handle.Raw, quality, out nint data, out nuint len, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
        return NativeMarshaling.TakeBytes(data, len);
    }

    /// <summary>Saves this pixmap as a PNG file.</summary>
    public void SavePng(string path)
    {
        int code = NativeMethods.rupdf_pixmap_save_png(_handle.Raw, path, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <summary>Saves this pixmap as a JPEG file.</summary>
    public void SaveJpeg(string path, byte quality = 85)
    {
        int code = NativeMethods.rupdf_pixmap_save_jpeg(_handle.Raw, path, quality, out nint err);
        NativeMarshaling.ThrowIfError(code, err);
    }

    /// <inheritdoc />
    public void Dispose() => _handle.Dispose();
}
