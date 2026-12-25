using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

namespace RuPDF.Native;

internal abstract class RuPdfSafeHandle : SafeHandleZeroOrMinusOneIsInvalid
{
    protected RuPdfSafeHandle(nint handle) : base(ownsHandle: true)
    {
        SetHandle(handle);
    }

    internal nint Raw
    {
        get
        {
            ObjectDisposedException.ThrowIf(IsClosed || IsInvalid, this);
            return handle;
        }
    }
}

internal sealed class SafeContextHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_context_free(handle); return true; }
}

internal sealed class SafeCancelTokenHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_cancel_token_free(handle); return true; }
}

internal sealed class SafeColorSpaceHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_color_space_free(handle); return true; }
}

internal sealed class SafeArchiveHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_archive_free(handle); return true; }
}

internal sealed class SafeDocumentHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_document_free(handle); return true; }
}

internal sealed class SafePageHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_page_free(handle); return true; }
}

internal sealed class SafeDisplayListHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_display_list_free(handle); return true; }
}

internal sealed class SafePixmapHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_pixmap_free(handle); return true; }
}

internal sealed class SafeTextPageHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_text_page_free(handle); return true; }
}

internal sealed class SafeSearchHitHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_search_hit_free(handle); return true; }
}

internal sealed class SafeOutlineHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_outline_free(handle); return true; }
}

internal sealed class SafeLinkHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_link_free(handle); return true; }
}

internal sealed class SafeOfficeDocumentHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_office_document_free(handle); return true; }
}

internal sealed class SafeStoryHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_story_free(handle); return true; }
}

internal sealed class SafeWriterHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_writer_free(handle); return true; }
}

internal sealed class SafeComparisonReportHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_comparison_report_free(handle); return true; }
}

internal sealed class SafeValidationReportHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_validation_report_free(handle); return true; }
}

internal sealed class SafePdfHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_pdf_free(handle); return true; }
}

internal sealed class SafeAnnotHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_annot_free(handle); return true; }
}

internal sealed class SafeWidgetHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_widget_free(handle); return true; }
}

internal sealed class SafeSignatureReportHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_signature_report_free(handle); return true; }
}

internal sealed class SafeBarcodeHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_barcode_free(handle); return true; }
}

internal sealed class SafeBarcodeResultHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_barcode_result_free(handle); return true; }
}

internal sealed class SafeOcrEngineHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_ocr_engine_free(handle); return true; }
}

internal sealed class SafeOcrResultHandle(nint h) : RuPdfSafeHandle(h)
{
    protected override bool ReleaseHandle() { NativeMethods.rupdf_ocr_result_free(handle); return true; }
}

internal static class NativeMarshaling
{
    internal static void ThrowIfError(int code, nint errPtr)
    {
        if (code == 0 && errPtr == 0)
        {
            return;
        }
        Throw(errPtr, (ErrorCode)code);
    }

    internal static nint CheckPtr(nint ptr, nint errPtr)
    {
        if (ptr == 0)
        {
            Throw(errPtr, ErrorCode.Other);
        }
        if (errPtr != 0)
        {
            NativeMethods.rupdf_error_free(errPtr);
        }
        return ptr;
    }

    internal static string TakeString(nint strPtr, nint errPtr)
    {
        if (errPtr != 0)
        {
            if (strPtr != 0)
            {
                NativeMethods.rupdf_string_free(strPtr);
            }
            Throw(errPtr, ErrorCode.Other);
        }
        if (strPtr == 0)
        {
            return string.Empty;
        }
        try
        {
            return Marshal.PtrToStringUTF8(strPtr) ?? string.Empty;
        }
        finally
        {
            NativeMethods.rupdf_string_free(strPtr);
        }
    }

    internal static string? TakeOptionalString(nint strPtr, nint errPtr)
    {
        if (errPtr != 0)
        {
            if (strPtr != 0)
            {
                NativeMethods.rupdf_string_free(strPtr);
            }
            Throw(errPtr, ErrorCode.Other);
        }
        if (strPtr == 0)
        {
            return null;
        }
        try
        {
            return Marshal.PtrToStringUTF8(strPtr);
        }
        finally
        {
            NativeMethods.rupdf_string_free(strPtr);
        }
    }

    internal static unsafe byte[] TakeBytes(nint dataPtr, nuint len)
    {
        if (dataPtr == 0 || len == 0)
        {
            return Array.Empty<byte>();
        }
        try
        {
            int count = checked((int)len);
            byte[] result = new byte[count];
            new ReadOnlySpan<byte>((void*)dataPtr, count).CopyTo(result);
            return result;
        }
        finally
        {
            NativeMethods.rupdf_bytes_free(dataPtr, len);
        }
    }

    private static void Throw(nint errPtr, ErrorCode fallback)
    {
        if (errPtr != 0)
        {
            try
            {
                ErrorCode code = (ErrorCode)NativeMethods.rupdf_error_get_code(errPtr);
                string message = Marshal.PtrToStringUTF8(NativeMethods.rupdf_error_message(errPtr))
                    ?? $"RuPDF error ({code})";
                throw new RuPdfException(code, message);
            }
            finally
            {
                NativeMethods.rupdf_error_free(errPtr);
            }
        }
        ErrorCode lastCode = (ErrorCode)NativeMethods.rupdf_last_error_code();
        string lastMsg = Marshal.PtrToStringUTF8(NativeMethods.rupdf_last_error_message())
            ?? $"RuPDF error ({fallback})";
        throw new RuPdfException(lastCode != ErrorCode.Ok ? lastCode : fallback, lastMsg);
    }
}
