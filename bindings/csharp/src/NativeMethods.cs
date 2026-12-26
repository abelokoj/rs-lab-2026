using System.Runtime.InteropServices;

namespace RuPDF.Native;

[StructLayout(LayoutKind.Sequential)]
internal struct NativePoint
{
    public float X;
    public float Y;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeRect
{
    public float X0;
    public float Y0;
    public float X1;
    public float Y1;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeIRect
{
    public int X0;
    public int Y0;
    public int X1;
    public int Y1;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeQuad
{
    public NativePoint Ul;
    public NativePoint Ur;
    public NativePoint Ll;
    public NativePoint Lr;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeMatrix
{
    public float A;
    public float B;
    public float C;
    public float D;
    public float E;
    public float F;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeLayout
{
    public float Width;
    public float Height;
    public float FontSize;
    public nint UserCss;
    public byte DocumentCss;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeOpenOptions
{
    public nint Password;
    public NativeLayout Layout;
    public nuint MaxBitmapBytes;
    public nuint MaxDecodedStreamBytes;
    public nint Cancel;
    public nint Resources;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativeRenderConfig
{
    public float Dpi;
    public float Rotation;
    public byte HasTransform;
    public NativeMatrix Transform;
    public byte HasArea;
    public NativeIRect Area;
    public nint ColorSpace;
    public byte Alpha;
    public byte TransparentBackground;
    public byte Depth16;
    public int AntiAliasing;
    public int Parts;
    public int Usage;
    public nint Cancel;
}

[StructLayout(LayoutKind.Sequential)]
internal struct NativePlacement
{
    public NativeRect Area;
    public NativeRect Filled;
    public float Scale;
    public byte More;
}

internal static partial class NativeMethods
{
    private const string LibName = "rupdf_c";

    // =========================================================================
    // Version, Geometry, Memory, Errors
    // =========================================================================

    [LibraryImport(LibName)]
    internal static partial nint rupdf_version();

    [LibraryImport(LibName)]
    internal static partial uint rupdf_abi_version();

    [LibraryImport(LibName)]
    internal static partial NativeLayout rupdf_layout_default();

    [LibraryImport(LibName)]
    internal static partial NativeOpenOptions rupdf_open_options_default();

    [LibraryImport(LibName)]
    internal static partial NativeRenderConfig rupdf_render_config_default();

    [LibraryImport(LibName)]
    internal static partial NativeMatrix rupdf_matrix_identity();

    [LibraryImport(LibName)]
    internal static partial NativeMatrix rupdf_matrix_concat(NativeMatrix a, NativeMatrix b);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_matrix_invert(NativeMatrix m, out NativeMatrix inverted);

    [LibraryImport(LibName)]
    internal static partial NativePoint rupdf_matrix_transform_point(NativeMatrix m, NativePoint p);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_matrix_transform_rect(NativeMatrix m, NativeRect r);

    [LibraryImport(LibName)]
    internal static partial void rupdf_string_free(nint ptr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_bytes_free(nint ptr, nuint len);

    [LibraryImport(LibName)]
    internal static partial int rupdf_error_get_code(nint err);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_error_message(nint err);

    [LibraryImport(LibName)]
    internal static partial void rupdf_error_free(nint err);

    [LibraryImport(LibName)]
    internal static partial int rupdf_last_error_code();

    [LibraryImport(LibName)]
    internal static partial nint rupdf_last_error_message();

    [LibraryImport(LibName)]
    internal static partial void rupdf_clear_error();

    // =========================================================================
    // Context, CancelToken, ColorSpace, Archive
    // =========================================================================

    [LibraryImport(LibName)]
    internal static partial nint rupdf_context_new();

    [LibraryImport(LibName)]
    internal static partial void rupdf_context_set_max_bitmap(nint ctx, nuint maxBytes);

    [LibraryImport(LibName)]
    internal static partial void rupdf_context_set_max_decoded_stream(nint ctx, nuint maxBytes);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_context_max_bitmap(nint ctx);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_context_take_warnings(nint ctx, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_context_free(nint ctx);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_cancel_token_new();

    [LibraryImport(LibName)]
    internal static partial nint rupdf_cancel_token_clone(nint token);

    [LibraryImport(LibName)]
    internal static partial void rupdf_cancel_token_cancel(nint token);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_cancel_token_is_cancelled(nint token);

    [LibraryImport(LibName)]
    internal static partial void rupdf_cancel_token_free(nint token);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_color_space_device_gray();

    [LibraryImport(LibName)]
    internal static partial nint rupdf_color_space_device_rgb();

    [LibraryImport(LibName)]
    internal static partial nint rupdf_color_space_device_bgr();

    [LibraryImport(LibName)]
    internal static partial nint rupdf_color_space_device_cmyk();

    [LibraryImport(LibName)]
    internal static unsafe partial nint rupdf_color_space_from_icc(
        byte* data, nuint len, nuint components, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_color_space_components(nint cs);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_color_space_name(nint cs, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_color_space_free(nint cs);

    [LibraryImport(LibName)]
    internal static unsafe partial nint rupdf_archive_open_bytes(byte* data, nuint len, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_archive_open_folder(string path, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_archive_entry_count(nint archive);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_archive_entry_name(nint archive, nuint index, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_archive_contains(nint archive, string name);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_archive_read_entry(
        nint archive, string name, nuint maxBytes, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_archive_free(nint archive);

    // =========================================================================
    // Document, Page, DisplayList, Outline, Link, OfficeDocument
    // =========================================================================

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial nint rupdf_document_open(
        nint ctx, string path, NativeOpenOptions* opts, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial nint rupdf_document_open_bytes(
        nint ctx, byte* data, nuint len, string? hint, NativeOpenOptions* opts, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial nint rupdf_document_open_bytes_as(
        nint ctx, byte* data, nuint len, int format, NativeOpenOptions* opts, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_document_clone(nint doc);

    [LibraryImport(LibName)]
    internal static partial int rupdf_document_format(nint doc);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_document_page_count(nint doc, out nint outErr);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_document_needs_password(nint doc);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_document_authenticate(nint doc, string password, out nint outErr);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_document_is_reflowable(nint doc);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe partial bool rupdf_document_layout(nint doc, NativeLayout* layout, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_document_metadata(nint doc, string key, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_document_page_label(nint doc, nuint pageIndex, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_document_outline(nint doc, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_document_load_page(nint doc, nuint index, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_document_search(nint doc, string needle, string? options, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_document_take_warnings(nint doc, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_document_free(nint doc);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_page_index(nint page);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_page_bounds(nint page);

    [LibraryImport(LibName)]
    internal static unsafe partial nint rupdf_page_render(nint page, NativeRenderConfig* config, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_page_display_list(nint page, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_page_text(nint page, string? options, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_page_search(nint page, string needle, string? options, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_page_links(nint page, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_page_free(nint page);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_display_list_bounds(nint list);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_display_list_len(nint list);

    [LibraryImport(LibName)]
    internal static unsafe partial nint rupdf_display_list_render(nint list, NativeRenderConfig* config, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_display_list_text(nint list, string? options, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_display_list_free(nint list);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_outline_count(nint outline);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_outline_level(nint outline, nuint index);

    [LibraryImport(LibName)]
    internal static partial int rupdf_outline_page(nint outline, nuint index);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_outline_is_open(nint outline, nuint index);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_outline_title(nint outline, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_outline_uri(nint outline, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_outline_free(nint outline);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_link_count(nint links);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_link_rect(nint links, nuint index);

    [LibraryImport(LibName)]
    internal static partial int rupdf_link_dest_page(nint links, nuint index);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_link_uri(nint links, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial NativeQuad rupdf_link_quad(nint links, nuint index);

    [LibraryImport(LibName)]
    internal static partial void rupdf_link_free(nint links);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial nint rupdf_office_document_open(
        nint ctx, string path, NativeLayout* layout, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial nint rupdf_office_document_open_bytes(
        nint ctx, byte* data, nuint len, string? hint, NativeLayout* layout, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_office_document_format(nint office);

    [LibraryImport(LibName)]
    internal static partial int rupdf_office_document_layout(
        nint office, float width, float height, float fontSize, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_office_document_page_count(nint office, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_office_document_page_bounds(
        nint office, nuint pageIndex, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial nint rupdf_office_document_render_page(
        nint office, nuint pageIndex, NativeRenderConfig* config, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_office_document_to_pdf_bytes(
        nint office, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_office_document_convert(
        nint office, string outPath, string? formatName, string? options, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_office_document_as_document(nint office, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_office_document_free(nint office);

    // =========================================================================
    // Pixmap
    // =========================================================================

    [LibraryImport(LibName)]
    internal static partial uint rupdf_pixmap_width(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_pixmap_height(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial NativeIRect rupdf_pixmap_area(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pixmap_channels(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pixmap_stride_bytes(nint pixmap);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_pixmap_has_alpha(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial byte rupdf_pixmap_bits_per_sample(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_samples(nint pixmap, out nuint outLen);

    [LibraryImport(LibName)]
    internal static partial void rupdf_pixmap_resolution(
        nint pixmap, out float outXDpi, out float outYDpi);

    [LibraryImport(LibName)]
    internal static partial void rupdf_pixmap_clear(nint pixmap, [MarshalAs(UnmanagedType.U1)] bool transparent);

    [LibraryImport(LibName)]
    internal static partial void rupdf_pixmap_invert(nint pixmap);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pixmap_invert_luminance(nint pixmap, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_pixmap_gamma(nint pixmap, float power);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pixmap_tint(
        nint pixmap, byte br, byte bg, byte bb, byte wr, byte wg, byte wb, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_convert(nint pixmap, nint cs, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_to_opaque(nint pixmap, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_crop(nint pixmap, NativeIRect area, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_subsample(nint pixmap, byte shift, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_deskew(nint pixmap, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pixmap_autowarp(nint pixmap, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pixmap_encode_png(
        nint pixmap, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pixmap_encode_jpeg(
        nint pixmap, byte quality, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pixmap_save_png(nint pixmap, string path, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pixmap_save_jpeg(nint pixmap, string path, byte quality, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_pixmap_free(nint pixmap);

    // =========================================================================
    // Structured Text & Search
    // =========================================================================

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_text_page_to_string(nint textPage, string? formatName, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_text_page_bounds(nint textPage);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_text_page_block_count(nint textPage);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_text_page_block_bounds(nint textPage, nuint index);

    [LibraryImport(LibName)]
    internal static partial int rupdf_text_page_block_kind(nint textPage, nuint index);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_text_page_line_count(nint textPage);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_text_page_line_bounds(nint textPage, nuint index);

    [LibraryImport(LibName)]
    internal static partial float rupdf_text_page_line_font_size(nint textPage, nuint index);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_text_page_line_text(nint textPage, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_text_page_table_count(nint textPage);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_text_page_table_csv(nint textPage, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_text_page_copy_selection(
        nint textPage, NativePoint a, NativePoint b, int mode, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_text_page_search(
        nint textPage, string needle, string? options, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_text_page_free(nint textPage);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_search_hit_count(nint hits);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_search_hit_page(nint hits, nuint index);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_search_hit_quad_count(nint hits, nuint index);

    [LibraryImport(LibName)]
    internal static partial NativeQuad rupdf_search_hit_quad(nint hits, nuint index, nuint quadIndex);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_search_hit_rect(nint hits, nuint index);

    [LibraryImport(LibName)]
    internal static partial void rupdf_search_hit_free(nint hits);

    // =========================================================================
    // Story, DocumentWriter, Conversion, Comparison, Validation
    // =========================================================================

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_story_new(
        string html, string? userCss, float fontSize, nint archive, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_story_append_element(
        nint story, string tag, string? text, string? styleProp, string? styleVal, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_story_place(
        nint story, NativeRect area, out NativePlacement outPlacement, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_story_place_fitted(
        nint story, NativeRect area, int fitMode, float minVal, float maxVal,
        out NativePlacement outPlacement, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_story_draw_to_display_list(
        nint story, NativeRect bounds, NativeMatrix transform, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_story_draw_to_writer(
        nint story, nint writer, NativeRect pageBounds, NativeMatrix transform, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_story_advance(nint story);

    [LibraryImport(LibName)]
    internal static partial void rupdf_story_restart(nint story);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_story_is_finished(nint story);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_story_cancel_token(nint story, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_story_write_pdf_bytes(
        nint story, NativeRect pageBounds, NativeRect contentRect,
        out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_story_free(nint story);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_writer_new_path(
        string outPath, string? formatName, string? options, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_writer_new_memory(
        string formatName, string? options, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_writer_set_info(
        nint writer, string? title, string? author, string? subject, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_writer_add_page(nint writer, nint displayList, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_writer_finish(nint writer, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_writer_finish_bytes(
        nint writer, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_writer_free(nint writer);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial int rupdf_document_convert_to_path(
        nint doc, string outPath, string? formatName, string? options,
        nuint* pages, nuint pageCount, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial int rupdf_document_convert_to_bytes(
        nint doc, string formatName, string? options,
        nuint* pages, nuint pageCount, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_document_compare(
        nint left, nint right, int mode, float dpi, out nint outErr);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_comparison_report_is_equal(nint report);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_comparison_report_differing_page_count(nint report);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_comparison_report_summary(nint report, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_comparison_report_free(nint report);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_document_validate_pdf(
        nint doc, string? pdfaLevel, string? pdfuaLevel, out nint outErr);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_validation_report_is_valid(nint report);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_validation_report_violation_count(nint report);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_validation_report_violation(
        nint report, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_validation_report_free(nint report);

    // =========================================================================
    // PDF, Annotations, Widgets, Signatures, Barcodes, OCR
    // =========================================================================

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_new();

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_from_document(nint doc, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_to_document(nint pdf, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_pdf_version(nint pdf);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pdf_page_count(nint pdf);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_permissions(nint pdf);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_insert_blank_page(
        nint pdf, nuint at, float width, float height, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_delete_page(nint pdf, nuint at, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_move_page(
        nint pdf, nuint fromIndex, nuint toIndex, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_merge_from(nint dst, nint src, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial int rupdf_pdf_graft_pages(
        nint dst, nint src, nuint* srcPages, nuint srcCount, nuint at, out nint outErr);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_pdf_undo(nint pdf);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_pdf_redo(nint pdf);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_pdf_can_undo(nint pdf);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_pdf_can_redo(nint pdf);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_save_to_bytes(
        nint pdf, [MarshalAs(UnmanagedType.U1)] bool incremental, byte garbage,
        [MarshalAs(UnmanagedType.U1)] bool compress, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_save_to_path(
        nint pdf, string path, [MarshalAs(UnmanagedType.U1)] bool incremental, byte garbage,
        [MarshalAs(UnmanagedType.U1)] bool compress, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_export_xfdf(nint pdf, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_import_xfdf(nint pdf, string xfdfXml, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_export_fdf(
        nint pdf, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial int rupdf_pdf_import_fdf(
        nint pdf, byte* data, nuint len, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_pdf_free(nint pdf);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pdf_annot_count(nint pdf, nuint pageIndex, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_annot_get(
        nint pdf, nuint pageIndex, nuint annotIndex, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_pdf_annot_create(
        nint pdf, nuint pageIndex, string kindName, NativeRect rect,
        string? contents, string? author, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_annot_set_contents(
        nint pdf, nint annot, string contents, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_annot_set_author(
        nint pdf, nint annot, string author, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_annot_set_rect(
        nint pdf, nint annot, NativeRect rect, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial int rupdf_pdf_annot_set_color(
        nint pdf, nint annot, float* components, nuint count, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial int rupdf_pdf_annot_set_interior_color(
        nint pdf, nint annot, float* components, nuint count, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_annot_set_opacity(
        nint pdf, nint annot, float opacity, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_annot_set_flags(
        nint pdf, nint annot, uint flags, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_annot_set_border_width(
        nint pdf, nint annot, float width, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial int rupdf_pdf_annot_set_quad_points(
        nint pdf, nint annot, NativeQuad* quads, nuint count, out nint outErr);

    [LibraryImport(LibName)]
    internal static unsafe partial int rupdf_pdf_annot_set_vertices(
        nint pdf, nint annot, NativePoint* points, nuint count, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_annot_update(nint pdf, nint annot, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_annot_delete(nint pdf, nint annot, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_annot_subtype(nint annot, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_annot_rect(nint annot);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_annot_contents(nint annot, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_annot_author(nint annot, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial float rupdf_annot_opacity(nint annot);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_annot_page(nint annot);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_annot_flags(nint annot);

    [LibraryImport(LibName)]
    internal static partial float rupdf_annot_border_width(nint annot);

    [LibraryImport(LibName)]
    internal static unsafe partial nuint rupdf_annot_color(nint annot, float* outComponents);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_annot_quad_count(nint annot);

    [LibraryImport(LibName)]
    internal static partial NativeQuad rupdf_annot_quad(nint annot, nuint index);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_annot_vertex_count(nint annot);

    [LibraryImport(LibName)]
    internal static partial NativePoint rupdf_annot_vertex(nint annot, nuint index);

    [LibraryImport(LibName)]
    internal static partial void rupdf_annot_free(nint annot);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pdf_widget_count(nint pdf);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_widget_get(nint pdf, nuint index, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_pdf_widget_find(nint pdf, string name, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_pdf_widget_create(
        nint pdf, nuint pageIndex, string name, string kindName, NativeRect rect, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_widget_set_value(
        nint pdf, nint widget, string value, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_widget_name(nint widget, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_widget_kind(nint widget, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_widget_value(nint widget, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial NativeRect rupdf_widget_rect(nint widget);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_widget_is_read_only(nint widget);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_widget_is_checked(nint widget);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_widget_object_number(nint widget);

    [LibraryImport(LibName)]
    internal static partial void rupdf_widget_free(nint widget);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_verify_signatures(nint pdf, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_signature_report_count(nint report);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_signature_report_is_valid(nint report, nuint index);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_signature_report_field_name(nint report, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_signature_report_signer_name(nint report, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial void rupdf_signature_report_free(nint report);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial int rupdf_pdf_sign_pkcs12(
        nint pdf, byte* pkcs12Data, nuint pkcs12Len, string password,
        string? fieldName, string? reason, string? location, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_verify_signatures_json(nint pdf, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_clear_signatures(
        nint pdf, string? fieldName, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_bake(
        nint pdf, [MarshalAs(UnmanagedType.U1)] bool annotations,
        [MarshalAs(UnmanagedType.U1)] bool forms, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial int rupdf_pdf_redact_rects(
        nint pdf, nuint pageIndex, NativeRect* rects, nuint rectCount,
        string? overlayText, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_rewrite_images(
        nint pdf, float targetDpi, byte jpegQuality, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_subset_fonts(nint pdf, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_deduplicate(nint pdf, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_recolor(nint pdf, string targetColors, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_trim(nint pdf, string? boxName, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_poster(nint pdf, uint cols, uint rows, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_audit_json(nint pdf, nuint topN, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pdf_layer_count(nint pdf);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_layer_name(nint pdf, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static partial bool rupdf_pdf_layer_is_visible(nint pdf, nuint index);

    [LibraryImport(LibName)]
    internal static partial int rupdf_pdf_layer_set_visible(
        nint pdf, nuint index, [MarshalAs(UnmanagedType.U1)] bool visible, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_pdf_embedded_file_count(nint pdf);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_embedded_file_name(nint pdf, nuint index, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_embedded_file_extract(
        nint pdf, string name, out nint outData, out nuint outLen, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial int rupdf_pdf_embedded_file_add(
        nint pdf, string name, byte* data, nuint len,
        string? mimeType, string? description, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_embedded_file_delete(
        nint pdf, string name, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_set_collection(
        nint pdf, string? viewMode, string? initialDoc, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_pdf_extract_invoice(nint pdf, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static unsafe partial int rupdf_pdf_embed_invoice(
        nint pdf, byte* xmlData, nuint xmlLen, string? standard, string? profile, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_set_outline_json(
        nint pdf, string outlineJson, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial int rupdf_pdf_add_ocr_layer_json(
        nint pdf, nuint pageIndex, string wordsJson, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_barcode_encode(string formatName, string payload, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_barcode_width(nint barcode);

    [LibraryImport(LibName)]
    internal static partial uint rupdf_barcode_height(nint barcode);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_to_pixmap(nint barcode, uint scale, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_to_svg(nint barcode, float modulePx, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_to_display_list(nint barcode, NativeRect rect, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_decode_pixmap(nint pixmap, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_decode_page(nint page, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_barcode_result_count(nint result);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_result_format(nint result, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_barcode_result_text(nint result, nuint index, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial NativeQuad rupdf_barcode_result_quad(nint result, nuint index);

    [LibraryImport(LibName)]
    internal static partial void rupdf_barcode_free(nint barcode);

    [LibraryImport(LibName)]
    internal static partial void rupdf_barcode_result_free(nint result);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_ocr_engine_new_builtin();

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_ocr_engine_new_neural(string modelDir, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_ocr_engine_name(nint engine, out nint outErr);

    [LibraryImport(LibName, StringMarshalling = StringMarshalling.Utf8)]
    internal static partial nint rupdf_ocr_recognize_pixmap(
        nint engine, nint pixmap, string? language, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial nint rupdf_ocr_result_text(nint result, out nint outErr);

    [LibraryImport(LibName)]
    internal static partial float rupdf_ocr_result_confidence(nint result);

    [LibraryImport(LibName)]
    internal static partial nuint rupdf_ocr_result_block_count(nint result);

    [LibraryImport(LibName)]
    internal static partial void rupdf_ocr_engine_free(nint engine);

    [LibraryImport(LibName)]
    internal static partial void rupdf_ocr_result_free(nint result);
}
