/**
 * @file rupdf.h
 * @brief C11 public ABI for RuPDF (pure-Rust multi-format document engine).
 *
 * Thread safety:
 *   All RuPDF handles backed by immutable snapshots (rupdf_context, rupdf_document,
 *   rupdf_page, rupdf_display_list, rupdf_text_page, rupdf_pixmap, rupdf_cancel_token,
 *   rupdf_color_space, rupdf_archive, rupdf_ocr_engine) may be shared or cloned across
 *   OS threads without external locking. Mutable handles (rupdf_pdf, rupdf_story,
 *   rupdf_writer) require exclusive access during mutation.
 *
 * Ownership & memory:
 *   - Every handle returned by a constructor/loader must be released with its matching
 *     rupdf_*_free() function. Passing NULL to any free function is a safe no-op.
 *   - Strings returned as `char*` must be released with rupdf_string_free().
 *   - Byte buffers returned via `(uint8_t** out_data, size_t* out_len)` must be released
 *     with rupdf_bytes_free(data, len).
 *   - Borrowed pointers (`const char*` from rupdf_version/rupdf_error_message/
 *     rupdf_last_error_message, `const uint8_t*` from rupdf_pixmap_samples) must NOT
 *     be freed by the caller.
 */

#ifndef RUPDF_H
#define RUPDF_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#if defined(_WIN32) || defined(__CYGWIN__)
#  if defined(RUPDF_STATIC)
#    define RUPDF_API
#  elif defined(RUPDF_BUILD_DLL)
#    define RUPDF_API __declspec(dllexport)
#  else
#    define RUPDF_API __declspec(dllimport)
#  endif
#else
#  if defined(__GNUC__) || defined(__clang__)
#    define RUPDF_API __attribute__((visibility("default")))
#  else
#    define RUPDF_API
#  endif
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* =========================================================================
 * Version & Error Codes
 * ========================================================================= */

#define RUPDF_ABI_VERSION 1u

typedef enum rupdf_error_code {
    RUPDF_ERR_OK = 0,
    RUPDF_ERR_NULL_POINTER = 1,
    RUPDF_ERR_INVALID_ARGUMENT = 2,
    RUPDF_ERR_IO = 3,
    RUPDF_ERR_UNRECOGNIZED_FORMAT = 4,
    RUPDF_ERR_PASSWORD_REQUIRED = 5,
    RUPDF_ERR_WRONG_PASSWORD = 6,
    RUPDF_ERR_NOT_PDF = 7,
    RUPDF_ERR_PAGE_OUT_OF_RANGE = 8,
    RUPDF_ERR_CANCELLED = 9,
    RUPDF_ERR_LIMIT_EXCEEDED = 10,
    RUPDF_ERR_MISSING_DATA = 11,
    RUPDF_ERR_SYNTAX = 12,
    RUPDF_ERR_RENDER = 13,
    RUPDF_ERR_SEARCH = 14,
    RUPDF_ERR_OUTPUT = 15,
    RUPDF_ERR_INTERACTIVE = 16,
    RUPDF_ERR_STORY = 17,
    RUPDF_ERR_BARCODE = 18,
    RUPDF_ERR_OCR = 19,
    RUPDF_ERR_ARCHIVE = 20,
    RUPDF_ERR_COLOR = 21,
    RUPDF_ERR_PROTECT = 22,
    RUPDF_ERR_PANIC = 99,
    RUPDF_ERR_OTHER = 100
} rupdf_error_code;

typedef enum rupdf_format {
    RUPDF_FORMAT_UNKNOWN = 0,
    RUPDF_FORMAT_PDF = 1,
    RUPDF_FORMAT_EPUB = 2,
    RUPDF_FORMAT_SVG = 3,
    RUPDF_FORMAT_HTML = 4,
    RUPDF_FORMAT_XHTML = 5,
    RUPDF_FORMAT_XPS = 6,
    RUPDF_FORMAT_CBZ = 7,
    RUPDF_FORMAT_IMAGE = 8,
    RUPDF_FORMAT_FB2 = 9,
    RUPDF_FORMAT_MARKDOWN = 10,
    RUPDF_FORMAT_MOBI = 11,
    RUPDF_FORMAT_TEXT = 12,
    RUPDF_FORMAT_DOCX = 13,
    RUPDF_FORMAT_XLSX = 14,
    RUPDF_FORMAT_PPTX = 15,
    RUPDF_FORMAT_HWPX = 16,
    RUPDF_FORMAT_ODT = 17,
    RUPDF_FORMAT_ODS = 18,
    RUPDF_FORMAT_ODP = 19,
    RUPDF_FORMAT_GZIP = 20
} rupdf_format;

/* =========================================================================
 * Opaque Handles
 * ========================================================================= */

typedef struct rupdf_error rupdf_error;
typedef struct rupdf_context rupdf_context;
typedef struct rupdf_cancel_token rupdf_cancel_token;
typedef struct rupdf_color_space rupdf_color_space;
typedef struct rupdf_archive rupdf_archive;
typedef struct rupdf_document rupdf_document;
typedef struct rupdf_page rupdf_page;
typedef struct rupdf_display_list rupdf_display_list;
typedef struct rupdf_pixmap rupdf_pixmap;
typedef struct rupdf_text_page rupdf_text_page;
typedef struct rupdf_search_hit rupdf_search_hit;
typedef struct rupdf_outline rupdf_outline;
typedef struct rupdf_link rupdf_link;
typedef struct rupdf_office_document rupdf_office_document;
typedef struct rupdf_story rupdf_story;
typedef struct rupdf_writer rupdf_writer;
typedef struct rupdf_pdf rupdf_pdf;
typedef struct rupdf_annot rupdf_annot;
typedef struct rupdf_widget rupdf_widget;
typedef struct rupdf_barcode rupdf_barcode;
typedef struct rupdf_barcode_result rupdf_barcode_result;
typedef struct rupdf_ocr_engine rupdf_ocr_engine;
typedef struct rupdf_ocr_result rupdf_ocr_result;
typedef struct rupdf_comparison_report rupdf_comparison_report;
typedef struct rupdf_validation_report rupdf_validation_report;
typedef struct rupdf_signature_report rupdf_signature_report;

/* Convenient aliases matching descriptive naming conventions */
typedef rupdf_annot rupdf_annotation;
typedef rupdf_widget rupdf_form_field;

/* =========================================================================
 * Value Types (POD)
 * ========================================================================= */

typedef struct rupdf_point {
    float x;
    float y;
} rupdf_point;

typedef struct rupdf_rect {
    float x0;
    float y0;
    float x1;
    float y1;
} rupdf_rect;

typedef struct rupdf_irect {
    int32_t x0;
    int32_t y0;
    int32_t x1;
    int32_t y1;
} rupdf_irect;

typedef struct rupdf_quad {
    rupdf_point ul;
    rupdf_point ur;
    rupdf_point ll;
    rupdf_point lr;
} rupdf_quad;

typedef struct rupdf_matrix {
    float a;
    float b;
    float c;
    float d;
    float e;
    float f;
} rupdf_matrix;

typedef struct rupdf_layout {
    float width;
    float height;
    float font_size;
    const char *user_css;
    bool document_css;
} rupdf_layout;

typedef struct rupdf_open_options {
    const char *password;
    rupdf_layout layout;
    size_t max_bitmap_bytes;
    size_t max_decoded_stream_bytes;
    const rupdf_cancel_token *cancel;
    const rupdf_archive *resources;
} rupdf_open_options;

typedef struct rupdf_render_config {
    float dpi;
    float rotation;
    bool has_transform;
    rupdf_matrix transform;
    bool has_area;
    rupdf_irect area;
    const rupdf_color_space *color_space;
    bool alpha;
    bool transparent_background;
    bool depth_16;
    int32_t anti_aliasing;
    int32_t parts;
    int32_t usage;
    const rupdf_cancel_token *cancel;
} rupdf_render_config;

typedef struct rupdf_placement {
    rupdf_rect area;
    rupdf_rect filled;
    float scale;
    bool more;
} rupdf_placement;

/* =========================================================================
 * Version, Geometry, and Memory Helpers
 * ========================================================================= */

RUPDF_API const char *rupdf_version(void);
RUPDF_API uint32_t rupdf_abi_version(void);

RUPDF_API rupdf_layout rupdf_layout_default(void);
RUPDF_API rupdf_open_options rupdf_open_options_default(void);
RUPDF_API rupdf_render_config rupdf_render_config_default(void);

RUPDF_API rupdf_matrix rupdf_matrix_identity(void);
RUPDF_API rupdf_matrix rupdf_matrix_concat(rupdf_matrix a, rupdf_matrix b);
RUPDF_API bool rupdf_matrix_invert(rupdf_matrix m, rupdf_matrix *out);
RUPDF_API rupdf_point rupdf_matrix_transform_point(rupdf_matrix m, rupdf_point p);
RUPDF_API rupdf_rect rupdf_matrix_transform_rect(rupdf_matrix m, rupdf_rect r);

RUPDF_API void rupdf_string_free(char *ptr);
RUPDF_API void rupdf_bytes_free(uint8_t *ptr, size_t len);

/* =========================================================================
 * Errors
 * ========================================================================= */

RUPDF_API rupdf_error_code rupdf_error_get_code(const rupdf_error *err);
RUPDF_API const char *rupdf_error_message(const rupdf_error *err);
RUPDF_API void rupdf_error_free(rupdf_error *err);

RUPDF_API rupdf_error_code rupdf_last_error_code(void);
RUPDF_API const char *rupdf_last_error_message(void);
RUPDF_API void rupdf_clear_error(void);

/* =========================================================================
 * Context, CancelToken, ColorSpace, Archive
 * ========================================================================= */

RUPDF_API rupdf_context *rupdf_context_new(void);
RUPDF_API void rupdf_context_set_max_bitmap(rupdf_context *ctx, size_t max_bytes);
RUPDF_API void rupdf_context_set_max_decoded_stream(rupdf_context *ctx, size_t max_bytes);
RUPDF_API size_t rupdf_context_max_bitmap(const rupdf_context *ctx);
RUPDF_API char *rupdf_context_take_warnings(const rupdf_context *ctx, rupdf_error **out_err);
RUPDF_API void rupdf_context_free(rupdf_context *ctx);

RUPDF_API rupdf_cancel_token *rupdf_cancel_token_new(void);
RUPDF_API rupdf_cancel_token *rupdf_cancel_token_clone(const rupdf_cancel_token *token);
RUPDF_API void rupdf_cancel_token_cancel(const rupdf_cancel_token *token);
RUPDF_API bool rupdf_cancel_token_is_cancelled(const rupdf_cancel_token *token);
RUPDF_API void rupdf_cancel_token_free(rupdf_cancel_token *token);

RUPDF_API rupdf_color_space *rupdf_color_space_device_gray(void);
RUPDF_API rupdf_color_space *rupdf_color_space_device_rgb(void);
RUPDF_API rupdf_color_space *rupdf_color_space_device_bgr(void);
RUPDF_API rupdf_color_space *rupdf_color_space_device_cmyk(void);
RUPDF_API rupdf_color_space *rupdf_color_space_from_icc(
    const uint8_t *data, size_t len, size_t components, rupdf_error **out_err);
RUPDF_API size_t rupdf_color_space_components(const rupdf_color_space *cs);
RUPDF_API char *rupdf_color_space_name(const rupdf_color_space *cs, rupdf_error **out_err);
RUPDF_API void rupdf_color_space_free(rupdf_color_space *cs);

RUPDF_API rupdf_archive *rupdf_archive_open_bytes(
    const uint8_t *data, size_t len, rupdf_error **out_err);
RUPDF_API rupdf_archive *rupdf_archive_open_folder(const char *path, rupdf_error **out_err);
RUPDF_API size_t rupdf_archive_entry_count(const rupdf_archive *archive);
RUPDF_API char *rupdf_archive_entry_name(
    const rupdf_archive *archive, size_t index, rupdf_error **out_err);
RUPDF_API bool rupdf_archive_contains(const rupdf_archive *archive, const char *name);
RUPDF_API rupdf_error_code rupdf_archive_read_entry(
    const rupdf_archive *archive, const char *name, size_t max_bytes,
    uint8_t **out_data, size_t *out_len, rupdf_error **out_err);
RUPDF_API void rupdf_archive_free(rupdf_archive *archive);

/* =========================================================================
 * Document, Page, DisplayList, Outline, Link
 * ========================================================================= */

RUPDF_API rupdf_document *rupdf_document_open(
    const rupdf_context *ctx, const char *path, const rupdf_open_options *opts,
    rupdf_error **out_err);
RUPDF_API rupdf_document *rupdf_document_open_bytes(
    const rupdf_context *ctx, const uint8_t *data, size_t len, const char *hint,
    const rupdf_open_options *opts, rupdf_error **out_err);
RUPDF_API rupdf_document *rupdf_document_open_bytes_as(
    const rupdf_context *ctx, const uint8_t *data, size_t len, rupdf_format format,
    const rupdf_open_options *opts, rupdf_error **out_err);
RUPDF_API rupdf_document *rupdf_document_clone(const rupdf_document *doc);
RUPDF_API rupdf_format rupdf_document_format(const rupdf_document *doc);
RUPDF_API size_t rupdf_document_page_count(const rupdf_document *doc, rupdf_error **out_err);
RUPDF_API bool rupdf_document_needs_password(const rupdf_document *doc);
RUPDF_API bool rupdf_document_authenticate(
    rupdf_document *doc, const char *password, rupdf_error **out_err);
RUPDF_API bool rupdf_document_is_reflowable(const rupdf_document *doc);
RUPDF_API bool rupdf_document_layout(
    rupdf_document *doc, const rupdf_layout *layout, rupdf_error **out_err);
RUPDF_API char *rupdf_document_metadata(
    const rupdf_document *doc, const char *key, rupdf_error **out_err);
RUPDF_API char *rupdf_document_page_label(
    const rupdf_document *doc, size_t page_index, rupdf_error **out_err);
RUPDF_API rupdf_outline *rupdf_document_outline(const rupdf_document *doc, rupdf_error **out_err);
RUPDF_API rupdf_page *rupdf_document_load_page(
    const rupdf_document *doc, size_t index, rupdf_error **out_err);
RUPDF_API rupdf_search_hit *rupdf_document_search(
    const rupdf_document *doc, const char *needle, const char *options_str,
    rupdf_error **out_err);
RUPDF_API char *rupdf_document_take_warnings(const rupdf_document *doc, rupdf_error **out_err);
RUPDF_API void rupdf_document_free(rupdf_document *doc);

RUPDF_API size_t rupdf_page_index(const rupdf_page *page);
RUPDF_API rupdf_rect rupdf_page_bounds(const rupdf_page *page);
RUPDF_API rupdf_pixmap *rupdf_page_render(
    const rupdf_page *page, const rupdf_render_config *config, rupdf_error **out_err);
RUPDF_API rupdf_display_list *rupdf_page_display_list(
    const rupdf_page *page, rupdf_error **out_err);
RUPDF_API rupdf_text_page *rupdf_page_text(
    const rupdf_page *page, const char *options_str, rupdf_error **out_err);
RUPDF_API rupdf_search_hit *rupdf_page_search(
    const rupdf_page *page, const char *needle, const char *options_str, rupdf_error **out_err);
RUPDF_API rupdf_link *rupdf_page_links(const rupdf_page *page, rupdf_error **out_err);
RUPDF_API void rupdf_page_free(rupdf_page *page);

RUPDF_API rupdf_rect rupdf_display_list_bounds(const rupdf_display_list *list);
RUPDF_API size_t rupdf_display_list_len(const rupdf_display_list *list);
RUPDF_API rupdf_pixmap *rupdf_display_list_render(
    const rupdf_display_list *list, const rupdf_render_config *config, rupdf_error **out_err);
RUPDF_API rupdf_text_page *rupdf_display_list_text(
    const rupdf_display_list *list, const char *options_str, rupdf_error **out_err);
RUPDF_API void rupdf_display_list_free(rupdf_display_list *list);

RUPDF_API size_t rupdf_outline_count(const rupdf_outline *outline);
RUPDF_API uint32_t rupdf_outline_level(const rupdf_outline *outline, size_t index);
RUPDF_API int32_t rupdf_outline_page(const rupdf_outline *outline, size_t index);
RUPDF_API bool rupdf_outline_is_open(const rupdf_outline *outline, size_t index);
RUPDF_API char *rupdf_outline_title(
    const rupdf_outline *outline, size_t index, rupdf_error **out_err);
RUPDF_API char *rupdf_outline_uri(
    const rupdf_outline *outline, size_t index, rupdf_error **out_err);
RUPDF_API void rupdf_outline_free(rupdf_outline *outline);

RUPDF_API size_t rupdf_link_count(const rupdf_link *links);
RUPDF_API rupdf_rect rupdf_link_rect(const rupdf_link *links, size_t index);
RUPDF_API int32_t rupdf_link_dest_page(const rupdf_link *links, size_t index);
RUPDF_API char *rupdf_link_uri(const rupdf_link *links, size_t index, rupdf_error **out_err);
RUPDF_API rupdf_quad rupdf_link_quad(const rupdf_link *links, size_t index);
RUPDF_API void rupdf_link_free(rupdf_link *links);

/* =========================================================================
 * OfficeDocument (`mu-office-lib` parity)
 * ========================================================================= */

RUPDF_API rupdf_office_document *rupdf_office_document_open(
    const rupdf_context *ctx, const char *path, const rupdf_layout *layout,
    rupdf_error **out_err);
RUPDF_API rupdf_office_document *rupdf_office_document_open_bytes(
    const rupdf_context *ctx, const uint8_t *data, size_t len, const char *hint,
    const rupdf_layout *layout, rupdf_error **out_err);
RUPDF_API rupdf_format rupdf_office_document_format(const rupdf_office_document *office);
RUPDF_API rupdf_error_code rupdf_office_document_layout(
    rupdf_office_document *office, float width, float height, float font_size,
    rupdf_error **out_err);
RUPDF_API size_t rupdf_office_document_page_count(
    const rupdf_office_document *office, rupdf_error **out_err);
RUPDF_API rupdf_rect rupdf_office_document_page_bounds(
    const rupdf_office_document *office, size_t page_index, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_office_document_render_page(
    const rupdf_office_document *office, size_t page_index, const rupdf_render_config *config,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_office_document_to_pdf_bytes(
    const rupdf_office_document *office, uint8_t **out_data, size_t *out_len,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_office_document_convert(
    const rupdf_office_document *office, const char *out_path, const char *format_name,
    const char *options_str, rupdf_error **out_err);
RUPDF_API rupdf_document *rupdf_office_document_as_document(
    const rupdf_office_document *office, rupdf_error **out_err);
RUPDF_API void rupdf_office_document_free(rupdf_office_document *office);

/* =========================================================================
 * Pixmap
 * ========================================================================= */

RUPDF_API uint32_t rupdf_pixmap_width(const rupdf_pixmap *pixmap);
RUPDF_API uint32_t rupdf_pixmap_height(const rupdf_pixmap *pixmap);
RUPDF_API rupdf_irect rupdf_pixmap_area(const rupdf_pixmap *pixmap);
RUPDF_API size_t rupdf_pixmap_channels(const rupdf_pixmap *pixmap);
RUPDF_API size_t rupdf_pixmap_stride_bytes(const rupdf_pixmap *pixmap);
RUPDF_API bool rupdf_pixmap_has_alpha(const rupdf_pixmap *pixmap);
RUPDF_API uint8_t rupdf_pixmap_bits_per_sample(const rupdf_pixmap *pixmap);
RUPDF_API const uint8_t *rupdf_pixmap_samples(const rupdf_pixmap *pixmap, size_t *out_len);
RUPDF_API void rupdf_pixmap_resolution(
    const rupdf_pixmap *pixmap, float *out_x_dpi, float *out_y_dpi);
RUPDF_API void rupdf_pixmap_clear(rupdf_pixmap *pixmap, bool transparent);
RUPDF_API void rupdf_pixmap_invert(rupdf_pixmap *pixmap);
RUPDF_API rupdf_error_code rupdf_pixmap_invert_luminance(
    rupdf_pixmap *pixmap, rupdf_error **out_err);
RUPDF_API void rupdf_pixmap_gamma(rupdf_pixmap *pixmap, float power);
RUPDF_API rupdf_error_code rupdf_pixmap_tint(
    rupdf_pixmap *pixmap, uint8_t black_r, uint8_t black_g, uint8_t black_b,
    uint8_t white_r, uint8_t white_g, uint8_t white_b, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_pixmap_convert(
    const rupdf_pixmap *pixmap, const rupdf_color_space *cs, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_pixmap_to_opaque(const rupdf_pixmap *pixmap, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_pixmap_crop(
    const rupdf_pixmap *pixmap, rupdf_irect area, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_pixmap_subsample(
    const rupdf_pixmap *pixmap, uint8_t shift, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_pixmap_deskew(
    const rupdf_pixmap *pixmap, rupdf_error **out_err);
RUPDF_API rupdf_pixmap *rupdf_pixmap_autowarp(
    const rupdf_pixmap *pixmap, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pixmap_encode_png(
    const rupdf_pixmap *pixmap, uint8_t **out_data, size_t *out_len, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pixmap_encode_jpeg(
    const rupdf_pixmap *pixmap, uint8_t quality, uint8_t **out_data, size_t *out_len,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pixmap_save_png(
    const rupdf_pixmap *pixmap, const char *path, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pixmap_save_jpeg(
    const rupdf_pixmap *pixmap, const char *path, uint8_t quality, rupdf_error **out_err);
RUPDF_API void rupdf_pixmap_free(rupdf_pixmap *pixmap);

/* =========================================================================
 * Structured Text & Search
 * ========================================================================= */

RUPDF_API char *rupdf_text_page_to_string(
    const rupdf_text_page *text_page, const char *format_name, rupdf_error **out_err);
RUPDF_API rupdf_rect rupdf_text_page_bounds(const rupdf_text_page *text_page);
RUPDF_API size_t rupdf_text_page_block_count(const rupdf_text_page *text_page);
RUPDF_API rupdf_rect rupdf_text_page_block_bounds(const rupdf_text_page *text_page, size_t index);
RUPDF_API int32_t rupdf_text_page_block_kind(const rupdf_text_page *text_page, size_t index);
RUPDF_API size_t rupdf_text_page_line_count(const rupdf_text_page *text_page);
RUPDF_API rupdf_rect rupdf_text_page_line_bounds(const rupdf_text_page *text_page, size_t index);
RUPDF_API float rupdf_text_page_line_font_size(const rupdf_text_page *text_page, size_t index);
RUPDF_API char *rupdf_text_page_line_text(
    const rupdf_text_page *text_page, size_t index, rupdf_error **out_err);
RUPDF_API size_t rupdf_text_page_table_count(const rupdf_text_page *text_page);
RUPDF_API char *rupdf_text_page_table_csv(
    const rupdf_text_page *text_page, size_t index, rupdf_error **out_err);
RUPDF_API char *rupdf_text_page_copy_selection(
    const rupdf_text_page *text_page, rupdf_point a, rupdf_point b, int32_t mode,
    rupdf_error **out_err);
RUPDF_API rupdf_search_hit *rupdf_text_page_search(
    const rupdf_text_page *text_page, const char *needle, const char *options_str,
    rupdf_error **out_err);
RUPDF_API void rupdf_text_page_free(rupdf_text_page *text_page);

RUPDF_API size_t rupdf_search_hit_count(const rupdf_search_hit *hits);
RUPDF_API size_t rupdf_search_hit_page(const rupdf_search_hit *hits, size_t index);
RUPDF_API size_t rupdf_search_hit_quad_count(const rupdf_search_hit *hits, size_t index);
RUPDF_API rupdf_quad rupdf_search_hit_quad(
    const rupdf_search_hit *hits, size_t index, size_t quad_index);
RUPDF_API rupdf_rect rupdf_search_hit_rect(const rupdf_search_hit *hits, size_t index);
RUPDF_API void rupdf_search_hit_free(rupdf_search_hit *hits);

/* =========================================================================
 * Story (HTML/CSS Layout)
 * ========================================================================= */

RUPDF_API rupdf_story *rupdf_story_new(
    const char *html, const char *user_css, float font_size,
    const rupdf_archive *archive, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_story_append_element(
    rupdf_story *story, const char *tag, const char *text,
    const char *style_prop, const char *style_val, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_story_place(
    rupdf_story *story, rupdf_rect area, rupdf_placement *out_placement, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_story_place_fitted(
    rupdf_story *story, rupdf_rect area, int32_t fit_mode, float min_val, float max_val,
    rupdf_placement *out_placement, rupdf_error **out_err);
RUPDF_API rupdf_display_list *rupdf_story_draw_to_display_list(
    const rupdf_story *story, rupdf_rect bounds, rupdf_matrix transform, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_story_draw_to_writer(
    const rupdf_story *story, rupdf_writer *writer, rupdf_rect page_bounds,
    rupdf_matrix transform, rupdf_error **out_err);
RUPDF_API void rupdf_story_advance(rupdf_story *story);
RUPDF_API void rupdf_story_restart(rupdf_story *story);
RUPDF_API bool rupdf_story_is_finished(const rupdf_story *story);
RUPDF_API rupdf_cancel_token *rupdf_story_cancel_token(
    const rupdf_story *story, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_story_write_pdf_bytes(
    rupdf_story *story, rupdf_rect page_bounds, rupdf_rect content_rect,
    uint8_t **out_data, size_t *out_len, rupdf_error **out_err);
RUPDF_API void rupdf_story_free(rupdf_story *story);

/* =========================================================================
 * DocumentWriter, Conversion, Comparison, Validation
 * ========================================================================= */

RUPDF_API rupdf_writer *rupdf_writer_new_path(
    const char *out_path, const char *format_name, const char *options_str,
    rupdf_error **out_err);
RUPDF_API rupdf_writer *rupdf_writer_new_memory(
    const char *format_name, const char *options_str, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_writer_set_info(
    rupdf_writer *writer, const char *title, const char *author, const char *subject,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_writer_add_page(
    rupdf_writer *writer, const rupdf_display_list *list, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_writer_finish(rupdf_writer *writer, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_writer_finish_bytes(
    rupdf_writer *writer, uint8_t **out_data, size_t *out_len, rupdf_error **out_err);
RUPDF_API void rupdf_writer_free(rupdf_writer *writer);

RUPDF_API rupdf_error_code rupdf_document_convert_to_path(
    const rupdf_document *doc, const char *out_path, const char *format_name,
    const char *options_str, const size_t *pages, size_t page_count, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_document_convert_to_bytes(
    const rupdf_document *doc, const char *format_name, const char *options_str,
    const size_t *pages, size_t page_count, uint8_t **out_data, size_t *out_len,
    rupdf_error **out_err);

RUPDF_API rupdf_comparison_report *rupdf_document_compare(
    const rupdf_document *left, const rupdf_document *right, int32_t mode, float dpi,
    rupdf_error **out_err);
RUPDF_API bool rupdf_comparison_report_is_equal(const rupdf_comparison_report *report);
RUPDF_API size_t rupdf_comparison_report_differing_page_count(
    const rupdf_comparison_report *report);
RUPDF_API char *rupdf_comparison_report_summary(
    const rupdf_comparison_report *report, rupdf_error **out_err);
RUPDF_API void rupdf_comparison_report_free(rupdf_comparison_report *report);

RUPDF_API rupdf_validation_report *rupdf_document_validate_pdf(
    const rupdf_document *doc, const char *pdfa_level, const char *pdfua_level,
    rupdf_error **out_err);
RUPDF_API bool rupdf_validation_report_is_valid(const rupdf_validation_report *report);
RUPDF_API size_t rupdf_validation_report_violation_count(const rupdf_validation_report *report);
RUPDF_API char *rupdf_validation_report_violation(
    const rupdf_validation_report *report, size_t index, rupdf_error **out_err);
RUPDF_API void rupdf_validation_report_free(rupdf_validation_report *report);

/* =========================================================================
 * PDF Editing, Annotations, Forms, Signatures
 * ========================================================================= */

RUPDF_API rupdf_pdf *rupdf_pdf_new(void);
RUPDF_API rupdf_pdf *rupdf_pdf_from_document(const rupdf_document *doc, rupdf_error **out_err);
RUPDF_API rupdf_document *rupdf_pdf_to_document(const rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API uint32_t rupdf_pdf_version(const rupdf_pdf *pdf);
RUPDF_API size_t rupdf_pdf_page_count(const rupdf_pdf *pdf);
RUPDF_API int32_t rupdf_pdf_permissions(const rupdf_pdf *pdf);
RUPDF_API rupdf_error_code rupdf_pdf_insert_blank_page(
    rupdf_pdf *pdf, size_t at, float width, float height, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_delete_page(
    rupdf_pdf *pdf, size_t at, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_move_page(
    rupdf_pdf *pdf, size_t from_index, size_t to_index, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_merge_from(
    rupdf_pdf *dst, const rupdf_pdf *src, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_graft_pages(
    rupdf_pdf *dst, const rupdf_pdf *src, const size_t *src_pages, size_t src_count,
    size_t at, rupdf_error **out_err);
RUPDF_API bool rupdf_pdf_undo(rupdf_pdf *pdf);
RUPDF_API bool rupdf_pdf_redo(rupdf_pdf *pdf);
RUPDF_API bool rupdf_pdf_can_undo(const rupdf_pdf *pdf);
RUPDF_API bool rupdf_pdf_can_redo(const rupdf_pdf *pdf);
RUPDF_API rupdf_error_code rupdf_pdf_save_to_bytes(
    const rupdf_pdf *pdf, bool incremental, uint8_t garbage, bool compress,
    uint8_t **out_data, size_t *out_len, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_save_to_path(
    const rupdf_pdf *pdf, const char *path, bool incremental, uint8_t garbage, bool compress,
    rupdf_error **out_err);
RUPDF_API char *rupdf_pdf_export_xfdf(const rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_import_xfdf(
    rupdf_pdf *pdf, const char *xfdf_xml, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_export_fdf(
    const rupdf_pdf *pdf, uint8_t **out_data, size_t *out_len, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_import_fdf(
    rupdf_pdf *pdf, const uint8_t *data, size_t len, rupdf_error **out_err);
RUPDF_API void rupdf_pdf_free(rupdf_pdf *pdf);

RUPDF_API size_t rupdf_pdf_annot_count(
    const rupdf_pdf *pdf, size_t page_index, rupdf_error **out_err);
RUPDF_API rupdf_annot *rupdf_pdf_annot_get(
    const rupdf_pdf *pdf, size_t page_index, size_t annot_index, rupdf_error **out_err);
RUPDF_API rupdf_annot *rupdf_pdf_annot_create(
    rupdf_pdf *pdf, size_t page_index, const char *kind_name, rupdf_rect rect,
    const char *contents, const char *author, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_contents(
    rupdf_pdf *pdf, rupdf_annot *annot, const char *contents, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_author(
    rupdf_pdf *pdf, rupdf_annot *annot, const char *author, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_rect(
    rupdf_pdf *pdf, rupdf_annot *annot, rupdf_rect rect, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_color(
    rupdf_pdf *pdf, rupdf_annot *annot, const float *components, size_t count,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_interior_color(
    rupdf_pdf *pdf, rupdf_annot *annot, const float *components, size_t count,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_opacity(
    rupdf_pdf *pdf, rupdf_annot *annot, float opacity, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_flags(
    rupdf_pdf *pdf, rupdf_annot *annot, uint32_t flags, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_border_width(
    rupdf_pdf *pdf, rupdf_annot *annot, float width, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_quad_points(
    rupdf_pdf *pdf, rupdf_annot *annot, const rupdf_quad *quads, size_t count,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_set_vertices(
    rupdf_pdf *pdf, rupdf_annot *annot, const rupdf_point *points, size_t count,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_update(
    rupdf_pdf *pdf, rupdf_annot *annot, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_annot_delete(
    rupdf_pdf *pdf, const rupdf_annot *annot, rupdf_error **out_err);
RUPDF_API char *rupdf_annot_subtype(const rupdf_annot *annot, rupdf_error **out_err);
RUPDF_API rupdf_rect rupdf_annot_rect(const rupdf_annot *annot);
RUPDF_API char *rupdf_annot_contents(const rupdf_annot *annot, rupdf_error **out_err);
RUPDF_API char *rupdf_annot_author(const rupdf_annot *annot, rupdf_error **out_err);
RUPDF_API float rupdf_annot_opacity(const rupdf_annot *annot);
RUPDF_API size_t rupdf_annot_page(const rupdf_annot *annot);
RUPDF_API uint32_t rupdf_annot_flags(const rupdf_annot *annot);
RUPDF_API float rupdf_annot_border_width(const rupdf_annot *annot);
RUPDF_API size_t rupdf_annot_color(const rupdf_annot *annot, float *out_components);
RUPDF_API size_t rupdf_annot_quad_count(const rupdf_annot *annot);
RUPDF_API rupdf_quad rupdf_annot_quad(const rupdf_annot *annot, size_t index);
RUPDF_API size_t rupdf_annot_vertex_count(const rupdf_annot *annot);
RUPDF_API rupdf_point rupdf_annot_vertex(const rupdf_annot *annot, size_t index);
RUPDF_API void rupdf_annot_free(rupdf_annot *annot);

RUPDF_API size_t rupdf_pdf_widget_count(const rupdf_pdf *pdf);
RUPDF_API rupdf_widget *rupdf_pdf_widget_get(
    const rupdf_pdf *pdf, size_t index, rupdf_error **out_err);
RUPDF_API rupdf_widget *rupdf_pdf_widget_find(
    const rupdf_pdf *pdf, const char *name, rupdf_error **out_err);
RUPDF_API rupdf_widget *rupdf_pdf_widget_create(
    rupdf_pdf *pdf, size_t page_index, const char *name, const char *kind_name,
    rupdf_rect rect, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_widget_set_value(
    rupdf_pdf *pdf, rupdf_widget *widget, const char *value, rupdf_error **out_err);
RUPDF_API char *rupdf_widget_name(const rupdf_widget *widget, rupdf_error **out_err);
RUPDF_API char *rupdf_widget_kind(const rupdf_widget *widget, rupdf_error **out_err);
RUPDF_API char *rupdf_widget_value(const rupdf_widget *widget, rupdf_error **out_err);
RUPDF_API rupdf_rect rupdf_widget_rect(const rupdf_widget *widget);
RUPDF_API bool rupdf_widget_is_read_only(const rupdf_widget *widget);
RUPDF_API bool rupdf_widget_is_checked(const rupdf_widget *widget);
RUPDF_API uint32_t rupdf_widget_object_number(const rupdf_widget *widget);
RUPDF_API void rupdf_widget_free(rupdf_widget *widget);

RUPDF_API rupdf_signature_report *rupdf_pdf_verify_signatures(
    const rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API size_t rupdf_signature_report_count(const rupdf_signature_report *report);
RUPDF_API bool rupdf_signature_report_is_valid(
    const rupdf_signature_report *report, size_t index);
RUPDF_API char *rupdf_signature_report_field_name(
    const rupdf_signature_report *report, size_t index, rupdf_error **out_err);
RUPDF_API char *rupdf_signature_report_signer_name(
    const rupdf_signature_report *report, size_t index, rupdf_error **out_err);
RUPDF_API void rupdf_signature_report_free(rupdf_signature_report *report);

RUPDF_API rupdf_error_code rupdf_pdf_sign_pkcs12(
    rupdf_pdf *pdf, const uint8_t *pkcs12_data, size_t pkcs12_len, const char *password,
    const char *field_name, const char *reason, const char *location, rupdf_error **out_err);
RUPDF_API char *rupdf_pdf_verify_signatures_json(const rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_clear_signatures(
    rupdf_pdf *pdf, const char *field_name, rupdf_error **out_err);

RUPDF_API rupdf_error_code rupdf_pdf_bake(
    rupdf_pdf *pdf, bool annotations, bool forms, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_redact_rects(
    rupdf_pdf *pdf, size_t page_index, const rupdf_rect *rects, size_t rect_count,
    const char *overlay_text, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_rewrite_images(
    rupdf_pdf *pdf, float target_dpi, uint8_t jpeg_quality, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_subset_fonts(rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_deduplicate(rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_recolor(
    rupdf_pdf *pdf, const char *target_colors, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_trim(
    rupdf_pdf *pdf, const char *box_name, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_poster(
    rupdf_pdf *pdf, uint32_t cols, uint32_t rows, rupdf_error **out_err);
RUPDF_API char *rupdf_pdf_audit_json(const rupdf_pdf *pdf, size_t top_n, rupdf_error **out_err);

RUPDF_API size_t rupdf_pdf_layer_count(const rupdf_pdf *pdf);
RUPDF_API char *rupdf_pdf_layer_name(
    const rupdf_pdf *pdf, size_t index, rupdf_error **out_err);
RUPDF_API bool rupdf_pdf_layer_is_visible(const rupdf_pdf *pdf, size_t index);
RUPDF_API rupdf_error_code rupdf_pdf_layer_set_visible(
    rupdf_pdf *pdf, size_t index, bool visible, rupdf_error **out_err);

RUPDF_API size_t rupdf_pdf_embedded_file_count(const rupdf_pdf *pdf);
RUPDF_API char *rupdf_pdf_embedded_file_name(
    const rupdf_pdf *pdf, size_t index, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_embedded_file_extract(
    const rupdf_pdf *pdf, const char *name, uint8_t **out_data, size_t *out_len,
    rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_embedded_file_add(
    rupdf_pdf *pdf, const char *name, const uint8_t *data, size_t len,
    const char *mime_type, const char *description, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_embedded_file_delete(
    rupdf_pdf *pdf, const char *name, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_set_collection(
    rupdf_pdf *pdf, const char *view_mode, const char *initial_doc, rupdf_error **out_err);

RUPDF_API char *rupdf_pdf_extract_invoice(const rupdf_pdf *pdf, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_embed_invoice(
    rupdf_pdf *pdf, const uint8_t *xml_data, size_t xml_len,
    const char *standard, const char *profile, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_set_outline_json(
    rupdf_pdf *pdf, const char *outline_json, rupdf_error **out_err);
RUPDF_API rupdf_error_code rupdf_pdf_add_ocr_layer_json(
    rupdf_pdf *pdf, size_t page_index, const char *words_json, rupdf_error **out_err);

/* =========================================================================
 * Barcodes & OCR
 * ========================================================================= */

RUPDF_API rupdf_barcode *rupdf_barcode_encode(
    const char *format_name, const char *payload, rupdf_error **out_err);
RUPDF_API uint32_t rupdf_barcode_width(const rupdf_barcode *barcode);
RUPDF_API uint32_t rupdf_barcode_height(const rupdf_barcode *barcode);
RUPDF_API rupdf_pixmap *rupdf_barcode_to_pixmap(
    const rupdf_barcode *barcode, uint32_t scale, rupdf_error **out_err);
RUPDF_API char *rupdf_barcode_to_svg(
    const rupdf_barcode *barcode, float module_px, rupdf_error **out_err);
RUPDF_API rupdf_display_list *rupdf_barcode_to_display_list(
    const rupdf_barcode *barcode, rupdf_rect rect, rupdf_error **out_err);
RUPDF_API rupdf_barcode_result *rupdf_barcode_decode_pixmap(
    const rupdf_pixmap *pixmap, rupdf_error **out_err);
RUPDF_API rupdf_barcode_result *rupdf_barcode_decode_page(
    const rupdf_page *page, rupdf_error **out_err);
RUPDF_API size_t rupdf_barcode_result_count(const rupdf_barcode_result *result);
RUPDF_API char *rupdf_barcode_result_format(
    const rupdf_barcode_result *result, size_t index, rupdf_error **out_err);
RUPDF_API char *rupdf_barcode_result_text(
    const rupdf_barcode_result *result, size_t index, rupdf_error **out_err);
RUPDF_API rupdf_quad rupdf_barcode_result_quad(
    const rupdf_barcode_result *result, size_t index);
RUPDF_API void rupdf_barcode_free(rupdf_barcode *barcode);
RUPDF_API void rupdf_barcode_result_free(rupdf_barcode_result *result);

RUPDF_API rupdf_ocr_engine *rupdf_ocr_engine_new_builtin(void);
RUPDF_API rupdf_ocr_engine *rupdf_ocr_engine_new_neural(
    const char *model_dir, rupdf_error **out_err);
RUPDF_API char *rupdf_ocr_engine_name(const rupdf_ocr_engine *engine, rupdf_error **out_err);
RUPDF_API rupdf_ocr_result *rupdf_ocr_recognize_pixmap(
    const rupdf_ocr_engine *engine, const rupdf_pixmap *pixmap, const char *language,
    rupdf_error **out_err);
RUPDF_API char *rupdf_ocr_result_text(const rupdf_ocr_result *result, rupdf_error **out_err);
RUPDF_API float rupdf_ocr_result_confidence(const rupdf_ocr_result *result);
RUPDF_API size_t rupdf_ocr_result_block_count(const rupdf_ocr_result *result);
RUPDF_API void rupdf_ocr_engine_free(rupdf_ocr_engine *engine);
RUPDF_API void rupdf_ocr_result_free(rupdf_ocr_result *result);

#ifdef __cplusplus
}
#endif

#endif /* RUPDF_H */
