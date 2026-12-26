/**
 * @file rupdf.hpp
 * @brief Idiomatic C++20 header-only RAII wrapper over the RuPDF C11 ABI (`rupdf.h`).
 *
 * Covers every C++ binding class recorded in `parity/api.tsv` (Annotation, CancelToken,
 * ColorSpace, Context, DisplayList, Document, DocumentWriter, Error, Matrix, OfficeDocument,
 * Page, Pixmap, Point, Quad, Rect, Story, TextPage, Widget) plus PdfDocument, Outline, Link,
 * SearchHit, Archive, Barcode, OcrEngine, ComparisonReport, ValidationReport, and SignatureReport.
 */

#ifndef RUPDF_HPP
#define RUPDF_HPP

#include "rupdf.h"

#include <cstddef>
#include <cstdint>
#include <optional>
#include <span>
#include <stdexcept>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace rupdf {

/* =========================================================================
 * Error & Internal Helpers
 * ========================================================================= */

class Error : public std::runtime_error {
public:
    Error(rupdf_error_code code, std::string message)
        : std::runtime_error(std::move(message)), code_(code) {}

    [[nodiscard]] rupdf_error_code code() const noexcept { return code_; }

private:
    rupdf_error_code code_;
};

namespace detail {

[[noreturn]] inline void throw_error(rupdf_error *err, rupdf_error_code fallback = RUPDF_ERR_OTHER) {
    if (err != nullptr) {
        const rupdf_error_code code = rupdf_error_get_code(err);
        const char *msg = rupdf_error_message(err);
        std::string text = msg ? std::string(msg) : std::string("RuPDF error");
        rupdf_error_free(err);
        throw Error(code, std::move(text));
    }
    const rupdf_error_code code = rupdf_last_error_code();
    const char *msg = rupdf_last_error_message();
    throw Error(code != RUPDF_ERR_OK ? code : fallback,
                (msg && *msg) ? std::string(msg) : std::string("RuPDF error"));
}

inline void check(rupdf_error_code code, rupdf_error *err) {
    if (code != RUPDF_ERR_OK || err != nullptr) {
        throw_error(err, code);
    }
}

template <typename T>
inline T *check_ptr(T *ptr, rupdf_error *err) {
    if (ptr == nullptr) {
        throw_error(err);
    }
    if (err != nullptr) {
        rupdf_error_free(err);
    }
    return ptr;
}

inline std::string take_string(char *raw, rupdf_error *err) {
    if (err != nullptr) {
        if (raw != nullptr) {
            rupdf_string_free(raw);
        }
        throw_error(err);
    }
    if (raw == nullptr) {
        return {};
    }
    std::string out(raw);
    rupdf_string_free(raw);
    return out;
}

inline std::optional<std::string> take_optional_string(char *raw, rupdf_error *err) {
    if (err != nullptr) {
        if (raw != nullptr) {
            rupdf_string_free(raw);
        }
        throw_error(err);
    }
    if (raw == nullptr) {
        return std::nullopt;
    }
    std::string out(raw);
    rupdf_string_free(raw);
    return out;
}

inline std::vector<std::uint8_t> take_bytes(uint8_t *raw, size_t len) {
    if (raw == nullptr || len == 0) {
        return {};
    }
    std::vector<std::uint8_t> out(raw, raw + len);
    rupdf_bytes_free(raw, len);
    return out;
}

inline std::string to_zstring(std::string_view sv) { return std::string(sv); }

} // namespace detail

/* =========================================================================
 * Value Geometry Types
 * ========================================================================= */

struct Point {
    float x = 0.0f;
    float y = 0.0f;

    constexpr Point() = default;
    constexpr Point(float x_, float y_) : x(x_), y(y_) {}
    constexpr explicit Point(rupdf_point p) : x(p.x), y(p.y) {}
    [[nodiscard]] constexpr rupdf_point raw() const noexcept { return {x, y}; }
};

struct Rect {
    float x0 = 0.0f;
    float y0 = 0.0f;
    float x1 = 0.0f;
    float y1 = 0.0f;

    constexpr Rect() = default;
    constexpr Rect(float x0_, float y0_, float x1_, float y1_)
        : x0(x0_), y0(y0_), x1(x1_), y1(y1_) {}
    constexpr explicit Rect(rupdf_rect r) : x0(r.x0), y0(r.y0), x1(r.x1), y1(r.y1) {}

    [[nodiscard]] constexpr float width() const noexcept { return x1 > x0 ? x1 - x0 : 0.0f; }
    [[nodiscard]] constexpr float height() const noexcept { return y1 > y0 ? y1 - y0 : 0.0f; }
    [[nodiscard]] constexpr bool empty() const noexcept { return !(x1 > x0 && y1 > y0); }
    [[nodiscard]] constexpr rupdf_rect raw() const noexcept { return {x0, y0, x1, y1}; }
};

struct IRect {
    std::int32_t x0 = 0;
    std::int32_t y0 = 0;
    std::int32_t x1 = 0;
    std::int32_t y1 = 0;

    constexpr IRect() = default;
    constexpr IRect(std::int32_t x0_, std::int32_t y0_, std::int32_t x1_, std::int32_t y1_)
        : x0(x0_), y0(y0_), x1(x1_), y1(y1_) {}
    constexpr explicit IRect(rupdf_irect r) : x0(r.x0), y0(r.y0), x1(r.x1), y1(r.y1) {}

    [[nodiscard]] constexpr std::int32_t width() const noexcept { return x1 > x0 ? x1 - x0 : 0; }
    [[nodiscard]] constexpr std::int32_t height() const noexcept { return y1 > y0 ? y1 - y0 : 0; }
    [[nodiscard]] constexpr rupdf_irect raw() const noexcept { return {x0, y0, x1, y1}; }
};

struct Quad {
    Point ul;
    Point ur;
    Point ll;
    Point lr;

    constexpr Quad() = default;
    constexpr Quad(Point ul_, Point ur_, Point ll_, Point lr_)
        : ul(ul_), ur(ur_), ll(ll_), lr(lr_) {}
    constexpr explicit Quad(rupdf_quad q)
        : ul(q.ul), ur(q.ur), ll(q.ll), lr(q.lr) {}

    [[nodiscard]] constexpr rupdf_quad raw() const noexcept {
        return {ul.raw(), ur.raw(), ll.raw(), lr.raw()};
    }
};

struct Matrix {
    float a = 1.0f;
    float b = 0.0f;
    float c = 0.0f;
    float d = 1.0f;
    float e = 0.0f;
    float f = 0.0f;

    constexpr Matrix() = default;
    constexpr Matrix(float a_, float b_, float c_, float d_, float e_, float f_)
        : a(a_), b(b_), c(c_), d(d_), e(e_), f(f_) {}
    constexpr explicit Matrix(rupdf_matrix m)
        : a(m.a), b(m.b), c(m.c), d(m.d), e(m.e), f(m.f) {}

    [[nodiscard]] static constexpr Matrix identity() noexcept { return {}; }
    [[nodiscard]] static constexpr Matrix scale(float sx, float sy) noexcept {
        return {sx, 0.0f, 0.0f, sy, 0.0f, 0.0f};
    }
    [[nodiscard]] static constexpr Matrix translate(float tx, float ty) noexcept {
        return {1.0f, 0.0f, 0.0f, 1.0f, tx, ty};
    }

    [[nodiscard]] Matrix concat(const Matrix &other) const noexcept {
        return Matrix(rupdf_matrix_concat(raw(), other.raw()));
    }
    [[nodiscard]] std::optional<Matrix> invert() const noexcept {
        rupdf_matrix out{};
        if (!rupdf_matrix_invert(raw(), &out)) {
            return std::nullopt;
        }
        return Matrix(out);
    }
    [[nodiscard]] Point transform(Point p) const noexcept {
        return Point(rupdf_matrix_transform_point(raw(), p.raw()));
    }
    [[nodiscard]] Rect transform(Rect r) const noexcept {
        return Rect(rupdf_matrix_transform_rect(raw(), r.raw()));
    }
    [[nodiscard]] constexpr rupdf_matrix raw() const noexcept { return {a, b, c, d, e, f}; }
};

struct Placement {
    Rect area;
    Rect filled;
    float scale = 1.0f;
    bool more = false;

    constexpr explicit Placement(rupdf_placement p)
        : area(p.area), filled(p.filled), scale(p.scale), more(p.more) {}
};

/* Forward declarations */
class Document;
class Page;
class Pixmap;
class DisplayList;
class TextPage;
class DocumentWriter;
class PdfDocument;

/* =========================================================================
 * CancelToken, ColorSpace, Archive, Context
 * ========================================================================= */

class CancelToken {
public:
    CancelToken() : raw_(rupdf_cancel_token_new()) {
        if (!raw_) {
            throw Error(RUPDF_ERR_OTHER, "failed to allocate cancel token");
        }
    }
    explicit CancelToken(rupdf_cancel_token *raw) noexcept : raw_(raw) {}
    ~CancelToken() { rupdf_cancel_token_free(raw_); }

    CancelToken(CancelToken &&other) noexcept : raw_(std::exchange(other.raw_, nullptr)) {}
    CancelToken &operator=(CancelToken &&other) noexcept {
        if (this != &other) {
            rupdf_cancel_token_free(raw_);
            raw_ = std::exchange(other.raw_, nullptr);
        }
        return *this;
    }
    CancelToken(const CancelToken &other) : raw_(rupdf_cancel_token_clone(other.raw_)) {}
    CancelToken &operator=(const CancelToken &other) {
        if (this != &other) {
            rupdf_cancel_token_free(raw_);
            raw_ = rupdf_cancel_token_clone(other.raw_);
        }
        return *this;
    }

    void cancel() const noexcept { rupdf_cancel_token_cancel(raw_); }
    [[nodiscard]] bool is_cancelled() const noexcept { return rupdf_cancel_token_is_cancelled(raw_); }
    [[nodiscard]] rupdf_cancel_token *raw() const noexcept { return raw_; }

private:
    rupdf_cancel_token *raw_ = nullptr;
};

class ColorSpace {
public:
    explicit ColorSpace(rupdf_color_space *raw) noexcept : raw_(raw) {}
    ~ColorSpace() { rupdf_color_space_free(raw_); }
    ColorSpace(ColorSpace &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    ColorSpace &operator=(ColorSpace &&o) noexcept {
        if (this != &o) {
            rupdf_color_space_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    ColorSpace(const ColorSpace &) = delete;
    ColorSpace &operator=(const ColorSpace &) = delete;

    [[nodiscard]] static ColorSpace device_gray() { return ColorSpace(rupdf_color_space_device_gray()); }
    [[nodiscard]] static ColorSpace device_rgb() { return ColorSpace(rupdf_color_space_device_rgb()); }
    [[nodiscard]] static ColorSpace device_bgr() { return ColorSpace(rupdf_color_space_device_bgr()); }
    [[nodiscard]] static ColorSpace device_cmyk() { return ColorSpace(rupdf_color_space_device_cmyk()); }
    [[nodiscard]] static ColorSpace from_icc(std::span<const std::uint8_t> bytes, std::size_t components) {
        rupdf_error *err = nullptr;
        return ColorSpace(detail::check_ptr(
            rupdf_color_space_from_icc(bytes.data(), bytes.size(), components, &err), err));
    }

    [[nodiscard]] std::size_t components() const noexcept { return rupdf_color_space_components(raw_); }
    [[nodiscard]] std::string name() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_color_space_name(raw_, &err), err);
    }
    [[nodiscard]] rupdf_color_space *raw() const noexcept { return raw_; }

private:
    rupdf_color_space *raw_ = nullptr;
};

class Archive {
public:
    explicit Archive(rupdf_archive *raw) noexcept : raw_(raw) {}
    ~Archive() { rupdf_archive_free(raw_); }
    Archive(Archive &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Archive &operator=(Archive &&o) noexcept {
        if (this != &o) {
            rupdf_archive_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Archive(const Archive &) = delete;
    Archive &operator=(const Archive &) = delete;

    [[nodiscard]] static Archive open_bytes(std::span<const std::uint8_t> bytes) {
        rupdf_error *err = nullptr;
        return Archive(detail::check_ptr(
            rupdf_archive_open_bytes(bytes.data(), bytes.size(), &err), err));
    }
    [[nodiscard]] static Archive open_folder(std::string_view path) {
        auto z = detail::to_zstring(path);
        rupdf_error *err = nullptr;
        return Archive(detail::check_ptr(rupdf_archive_open_folder(z.c_str(), &err), err));
    }

    [[nodiscard]] std::size_t entry_count() const noexcept { return rupdf_archive_entry_count(raw_); }
    [[nodiscard]] std::string entry_name(std::size_t index) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_archive_entry_name(raw_, index, &err), err);
    }
    [[nodiscard]] bool contains(std::string_view name) const {
        auto z = detail::to_zstring(name);
        return rupdf_archive_contains(raw_, z.c_str());
    }
    [[nodiscard]] std::vector<std::uint8_t> read_entry(std::string_view name, std::size_t max_bytes = 0) const {
        auto z = detail::to_zstring(name);
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_archive_read_entry(raw_, z.c_str(), max_bytes, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    [[nodiscard]] rupdf_archive *raw() const noexcept { return raw_; }

private:
    rupdf_archive *raw_ = nullptr;
};

class Context {
public:
    Context() : raw_(rupdf_context_new()) {
        if (!raw_) {
            throw Error(RUPDF_ERR_OTHER, "failed to create RuPDF context");
        }
    }
    ~Context() { rupdf_context_free(raw_); }
    Context(Context &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Context &operator=(Context &&o) noexcept {
        if (this != &o) {
            rupdf_context_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Context(const Context &) = delete;
    Context &operator=(const Context &) = delete;

    void set_max_bitmap(std::size_t bytes) noexcept { rupdf_context_set_max_bitmap(raw_, bytes); }
    void set_max_decoded_stream(std::size_t bytes) noexcept {
        rupdf_context_set_max_decoded_stream(raw_, bytes);
    }
    [[nodiscard]] std::size_t max_bitmap() const noexcept { return rupdf_context_max_bitmap(raw_); }
    [[nodiscard]] std::optional<std::string> take_warnings() const {
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_context_take_warnings(raw_, &err), err);
    }
    [[nodiscard]] rupdf_context *raw() const noexcept { return raw_; }

private:
    rupdf_context *raw_ = nullptr;
};

/* =========================================================================
 * Pixmap, SearchHit, Link, Outline, TextPage, DisplayList
 * ========================================================================= */

class Pixmap {
public:
    explicit Pixmap(rupdf_pixmap *raw) noexcept : raw_(raw) {}
    ~Pixmap() { rupdf_pixmap_free(raw_); }
    Pixmap(Pixmap &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Pixmap &operator=(Pixmap &&o) noexcept {
        if (this != &o) {
            rupdf_pixmap_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Pixmap(const Pixmap &) = delete;
    Pixmap &operator=(const Pixmap &) = delete;

    [[nodiscard]] std::uint32_t width() const noexcept { return rupdf_pixmap_width(raw_); }
    [[nodiscard]] std::uint32_t height() const noexcept { return rupdf_pixmap_height(raw_); }
    [[nodiscard]] IRect area() const noexcept { return IRect(rupdf_pixmap_area(raw_)); }
    [[nodiscard]] std::size_t channels() const noexcept { return rupdf_pixmap_channels(raw_); }
    [[nodiscard]] std::size_t stride_bytes() const noexcept { return rupdf_pixmap_stride_bytes(raw_); }
    [[nodiscard]] bool has_alpha() const noexcept { return rupdf_pixmap_has_alpha(raw_); }
    [[nodiscard]] std::uint8_t bits_per_sample() const noexcept {
        return rupdf_pixmap_bits_per_sample(raw_);
    }

    [[nodiscard]] std::span<const std::uint8_t> samples() const noexcept {
        size_t len = 0;
        const uint8_t *ptr = rupdf_pixmap_samples(raw_, &len);
        return ptr ? std::span<const std::uint8_t>(ptr, len) : std::span<const std::uint8_t>{};
    }

    void clear(bool transparent = false) noexcept { rupdf_pixmap_clear(raw_, transparent); }
    void invert() noexcept { rupdf_pixmap_invert(raw_); }
    void invert_luminance() {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pixmap_invert_luminance(raw_, &err), err);
    }
    void gamma(float power) noexcept { rupdf_pixmap_gamma(raw_, power); }
    void tint(std::uint8_t br, std::uint8_t bg, std::uint8_t bb,
              std::uint8_t wr, std::uint8_t wg, std::uint8_t wb) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pixmap_tint(raw_, br, bg, bb, wr, wg, wb, &err), err);
    }
    [[nodiscard]] Pixmap convert(const ColorSpace &cs) const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_pixmap_convert(raw_, cs.raw(), &err), err));
    }
    [[nodiscard]] Pixmap to_opaque() const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_pixmap_to_opaque(raw_, &err), err));
    }
    [[nodiscard]] Pixmap crop(IRect region) const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_pixmap_crop(raw_, region.raw(), &err), err));
    }
    [[nodiscard]] Pixmap subsample(std::uint8_t shift) const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_pixmap_subsample(raw_, shift, &err), err));
    }
    [[nodiscard]] Pixmap deskew() const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_pixmap_deskew(raw_, &err), err));
    }
    [[nodiscard]] std::optional<Pixmap> autowarp() const {
        rupdf_error *err = nullptr;
        rupdf_pixmap *out = rupdf_pixmap_autowarp(raw_, &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        if (out == nullptr) {
            return std::nullopt;
        }
        return Pixmap(out);
    }
    [[nodiscard]] std::vector<std::uint8_t> to_png() const {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_pixmap_encode_png(raw_, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    [[nodiscard]] std::vector<std::uint8_t> to_jpeg(std::uint8_t quality = 85) const {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_pixmap_encode_jpeg(raw_, quality, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    void save_png(std::string_view path) const {
        auto z = detail::to_zstring(path);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pixmap_save_png(raw_, z.c_str(), &err), err);
    }
    void save_jpeg(std::string_view path, std::uint8_t quality = 85) const {
        auto z = detail::to_zstring(path);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pixmap_save_jpeg(raw_, z.c_str(), quality, &err), err);
    }
    [[nodiscard]] rupdf_pixmap *raw() const noexcept { return raw_; }

private:
    rupdf_pixmap *raw_ = nullptr;
};

class SearchHit {
public:
    explicit SearchHit(rupdf_search_hit *raw) noexcept : raw_(raw) {}
    ~SearchHit() { rupdf_search_hit_free(raw_); }
    SearchHit(SearchHit &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    SearchHit &operator=(SearchHit &&o) noexcept {
        if (this != &o) {
            rupdf_search_hit_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    SearchHit(const SearchHit &) = delete;
    SearchHit &operator=(const SearchHit &) = delete;

    [[nodiscard]] std::size_t count() const noexcept { return rupdf_search_hit_count(raw_); }
    [[nodiscard]] std::size_t page(std::size_t i) const noexcept { return rupdf_search_hit_page(raw_, i); }
    [[nodiscard]] std::size_t quad_count(std::size_t i) const noexcept {
        return rupdf_search_hit_quad_count(raw_, i);
    }
    [[nodiscard]] Quad quad(std::size_t i, std::size_t q) const noexcept {
        return Quad(rupdf_search_hit_quad(raw_, i, q));
    }
    [[nodiscard]] Rect rect(std::size_t i) const noexcept { return Rect(rupdf_search_hit_rect(raw_, i)); }

private:
    rupdf_search_hit *raw_ = nullptr;
};

class Link {
public:
    explicit Link(rupdf_link *raw) noexcept : raw_(raw) {}
    ~Link() { rupdf_link_free(raw_); }
    Link(Link &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Link &operator=(Link &&o) noexcept {
        if (this != &o) {
            rupdf_link_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Link(const Link &) = delete;
    Link &operator=(const Link &) = delete;

    [[nodiscard]] std::size_t count() const noexcept { return rupdf_link_count(raw_); }
    [[nodiscard]] Rect rect(std::size_t i) const noexcept { return Rect(rupdf_link_rect(raw_, i)); }
    [[nodiscard]] Quad quad(std::size_t i) const noexcept { return Quad(rupdf_link_quad(raw_, i)); }
    [[nodiscard]] std::int32_t dest_page(std::size_t i) const noexcept {
        return rupdf_link_dest_page(raw_, i);
    }
    [[nodiscard]] std::optional<std::string> uri(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_link_uri(raw_, i, &err), err);
    }

private:
    rupdf_link *raw_ = nullptr;
};

class Outline {
public:
    explicit Outline(rupdf_outline *raw) noexcept : raw_(raw) {}
    ~Outline() { rupdf_outline_free(raw_); }
    Outline(Outline &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Outline &operator=(Outline &&o) noexcept {
        if (this != &o) {
            rupdf_outline_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Outline(const Outline &) = delete;
    Outline &operator=(const Outline &) = delete;

    [[nodiscard]] std::size_t count() const noexcept { return rupdf_outline_count(raw_); }
    [[nodiscard]] std::uint32_t level(std::size_t i) const noexcept { return rupdf_outline_level(raw_, i); }
    [[nodiscard]] std::int32_t page(std::size_t i) const noexcept { return rupdf_outline_page(raw_, i); }
    [[nodiscard]] bool is_open(std::size_t i) const noexcept { return rupdf_outline_is_open(raw_, i); }
    [[nodiscard]] std::string title(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_outline_title(raw_, i, &err), err);
    }
    [[nodiscard]] std::optional<std::string> uri(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_outline_uri(raw_, i, &err), err);
    }

private:
    rupdf_outline *raw_ = nullptr;
};

class TextPage {
public:
    explicit TextPage(rupdf_text_page *raw) noexcept : raw_(raw) {}
    ~TextPage() { rupdf_text_page_free(raw_); }
    TextPage(TextPage &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    TextPage &operator=(TextPage &&o) noexcept {
        if (this != &o) {
            rupdf_text_page_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    TextPage(const TextPage &) = delete;
    TextPage &operator=(const TextPage &) = delete;

    [[nodiscard]] std::string to_string(std::string_view format = "text") const {
        auto z = detail::to_zstring(format);
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_text_page_to_string(raw_, z.c_str(), &err), err);
    }
    [[nodiscard]] Rect bounds() const noexcept { return Rect(rupdf_text_page_bounds(raw_)); }
    [[nodiscard]] std::size_t block_count() const noexcept { return rupdf_text_page_block_count(raw_); }
    [[nodiscard]] Rect block_bounds(std::size_t i) const noexcept {
        return Rect(rupdf_text_page_block_bounds(raw_, i));
    }
    [[nodiscard]] std::size_t line_count() const noexcept { return rupdf_text_page_line_count(raw_); }
    [[nodiscard]] Rect line_bounds(std::size_t i) const noexcept {
        return Rect(rupdf_text_page_line_bounds(raw_, i));
    }
    [[nodiscard]] std::string line_text(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_text_page_line_text(raw_, i, &err), err);
    }
    [[nodiscard]] std::size_t table_count() const noexcept { return rupdf_text_page_table_count(raw_); }
    [[nodiscard]] std::string table_csv(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_text_page_table_csv(raw_, i, &err), err);
    }
    [[nodiscard]] std::string copy_selection(Point a, Point b, int mode = 0) const {
        rupdf_error *err = nullptr;
        return detail::take_string(
            rupdf_text_page_copy_selection(raw_, a.raw(), b.raw(), mode, &err), err);
    }
    [[nodiscard]] SearchHit search(std::string_view needle, std::string_view options = {}) const {
        auto zn = detail::to_zstring(needle);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return SearchHit(detail::check_ptr(
            rupdf_text_page_search(raw_, zn.c_str(), zo.empty() ? nullptr : zo.c_str(), &err), err));
    }

private:
    rupdf_text_page *raw_ = nullptr;
};

class DisplayList {
public:
    explicit DisplayList(rupdf_display_list *raw) noexcept : raw_(raw) {}
    ~DisplayList() { rupdf_display_list_free(raw_); }
    DisplayList(DisplayList &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    DisplayList &operator=(DisplayList &&o) noexcept {
        if (this != &o) {
            rupdf_display_list_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    DisplayList(const DisplayList &) = delete;
    DisplayList &operator=(const DisplayList &) = delete;

    [[nodiscard]] Rect bounds() const noexcept { return Rect(rupdf_display_list_bounds(raw_)); }
    [[nodiscard]] std::size_t size() const noexcept { return rupdf_display_list_len(raw_); }
    [[nodiscard]] Pixmap render(float dpi = 72.0f) const {
        auto cfg = rupdf_render_config_default();
        cfg.dpi = dpi;
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_display_list_render(raw_, &cfg, &err), err));
    }
    [[nodiscard]] Pixmap render(const rupdf_render_config &cfg) const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_display_list_render(raw_, &cfg, &err), err));
    }
    [[nodiscard]] TextPage text(std::string_view options = {}) const {
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return TextPage(detail::check_ptr(
            rupdf_display_list_text(raw_, zo.empty() ? nullptr : zo.c_str(), &err), err));
    }
    [[nodiscard]] rupdf_display_list *raw() const noexcept { return raw_; }

private:
    rupdf_display_list *raw_ = nullptr;
};

/* =========================================================================
 * ComparisonReport & ValidationReport
 * ========================================================================= */

class ComparisonReport {
public:
    explicit ComparisonReport(rupdf_comparison_report *raw) noexcept : raw_(raw) {}
    ~ComparisonReport() { rupdf_comparison_report_free(raw_); }
    ComparisonReport(ComparisonReport &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    ComparisonReport &operator=(ComparisonReport &&o) noexcept {
        if (this != &o) {
            rupdf_comparison_report_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    ComparisonReport(const ComparisonReport &) = delete;
    ComparisonReport &operator=(const ComparisonReport &) = delete;

    [[nodiscard]] bool is_equal() const noexcept { return rupdf_comparison_report_is_equal(raw_); }
    [[nodiscard]] std::size_t differing_page_count() const noexcept {
        return rupdf_comparison_report_differing_page_count(raw_);
    }
    [[nodiscard]] std::string summary() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_comparison_report_summary(raw_, &err), err);
    }

private:
    rupdf_comparison_report *raw_ = nullptr;
};

class ValidationReport {
public:
    explicit ValidationReport(rupdf_validation_report *raw) noexcept : raw_(raw) {}
    ~ValidationReport() { rupdf_validation_report_free(raw_); }
    ValidationReport(ValidationReport &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    ValidationReport &operator=(ValidationReport &&o) noexcept {
        if (this != &o) {
            rupdf_validation_report_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    ValidationReport(const ValidationReport &) = delete;
    ValidationReport &operator=(const ValidationReport &) = delete;

    [[nodiscard]] bool is_valid() const noexcept { return rupdf_validation_report_is_valid(raw_); }
    [[nodiscard]] std::size_t violation_count() const noexcept {
        return rupdf_validation_report_violation_count(raw_);
    }
    [[nodiscard]] std::string violation(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_validation_report_violation(raw_, i, &err), err);
    }

private:
    rupdf_validation_report *raw_ = nullptr;
};

/* =========================================================================
 * Page & Document
 * ========================================================================= */

class Page {
public:
    explicit Page(rupdf_page *raw) noexcept : raw_(raw) {}
    ~Page() { rupdf_page_free(raw_); }
    Page(Page &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Page &operator=(Page &&o) noexcept {
        if (this != &o) {
            rupdf_page_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Page(const Page &) = delete;
    Page &operator=(const Page &) = delete;

    [[nodiscard]] std::size_t index() const noexcept { return rupdf_page_index(raw_); }
    [[nodiscard]] Rect bounds() const noexcept { return Rect(rupdf_page_bounds(raw_)); }
    [[nodiscard]] Pixmap render(float dpi = 72.0f) const {
        auto cfg = rupdf_render_config_default();
        cfg.dpi = dpi;
        return render(cfg);
    }
    [[nodiscard]] Pixmap render(const rupdf_render_config &cfg) const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_page_render(raw_, &cfg, &err), err));
    }
    [[nodiscard]] DisplayList display_list() const {
        rupdf_error *err = nullptr;
        return DisplayList(detail::check_ptr(rupdf_page_display_list(raw_, &err), err));
    }
    [[nodiscard]] TextPage text(std::string_view options = {}) const {
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return TextPage(detail::check_ptr(
            rupdf_page_text(raw_, zo.empty() ? nullptr : zo.c_str(), &err), err));
    }
    [[nodiscard]] SearchHit search(std::string_view needle, std::string_view options = {}) const {
        auto zn = detail::to_zstring(needle);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return SearchHit(detail::check_ptr(
            rupdf_page_search(raw_, zn.c_str(), zo.empty() ? nullptr : zo.c_str(), &err), err));
    }
    [[nodiscard]] Link links() const {
        rupdf_error *err = nullptr;
        return Link(detail::check_ptr(rupdf_page_links(raw_, &err), err));
    }
    [[nodiscard]] rupdf_page *raw() const noexcept { return raw_; }

private:
    rupdf_page *raw_ = nullptr;
};

class Document {
public:
    class PageIterator {
    public:
        PageIterator(const Document *doc, std::size_t idx) noexcept : doc_(doc), idx_(idx) {}
        Page operator*() const { return doc_->page(idx_); }
        PageIterator &operator++() noexcept {
            ++idx_;
            return *this;
        }
        bool operator!=(const PageIterator &other) const noexcept { return idx_ != other.idx_; }

    private:
        const Document *doc_;
        std::size_t idx_;
    };

    explicit Document(rupdf_document *raw) noexcept : raw_(raw) {}
    ~Document() { rupdf_document_free(raw_); }
    Document(Document &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Document &operator=(Document &&o) noexcept {
        if (this != &o) {
            rupdf_document_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Document(const Document &o) : raw_(rupdf_document_clone(o.raw_)) {}
    Document &operator=(const Document &o) {
        if (this != &o) {
            rupdf_document_free(raw_);
            raw_ = rupdf_document_clone(o.raw_);
        }
        return *this;
    }

    [[nodiscard]] static Document open(std::string_view path, const Context *ctx = nullptr,
                                       const rupdf_open_options *opts = nullptr) {
        auto z = detail::to_zstring(path);
        rupdf_error *err = nullptr;
        return Document(detail::check_ptr(
            rupdf_document_open(ctx ? ctx->raw() : nullptr, z.c_str(), opts, &err), err));
    }

    [[nodiscard]] static Document from_bytes(std::span<const std::uint8_t> bytes,
                                             std::string_view hint = {},
                                             const Context *ctx = nullptr,
                                             const rupdf_open_options *opts = nullptr) {
        auto zh = detail::to_zstring(hint);
        rupdf_error *err = nullptr;
        return Document(detail::check_ptr(
            rupdf_document_open_bytes(ctx ? ctx->raw() : nullptr, bytes.data(), bytes.size(),
                                      zh.empty() ? nullptr : zh.c_str(), opts, &err),
            err));
    }

    [[nodiscard]] rupdf_format format() const noexcept { return rupdf_document_format(raw_); }
    [[nodiscard]] std::size_t page_count() const {
        rupdf_error *err = nullptr;
        const size_t n = rupdf_document_page_count(raw_, &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        return n;
    }
    [[nodiscard]] bool needs_password() const noexcept { return rupdf_document_needs_password(raw_); }
    bool authenticate(std::string_view password) {
        auto z = detail::to_zstring(password);
        rupdf_error *err = nullptr;
        const bool ok = rupdf_document_authenticate(raw_, z.c_str(), &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        return ok;
    }
    [[nodiscard]] bool is_reflowable() const noexcept { return rupdf_document_is_reflowable(raw_); }
    bool layout(float width, float height, float font_size = 12.0f) {
        auto l = rupdf_layout_default();
        l.width = width;
        l.height = height;
        l.font_size = font_size;
        rupdf_error *err = nullptr;
        const bool ok = rupdf_document_layout(raw_, &l, &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        return ok;
    }
    [[nodiscard]] std::optional<std::string> metadata(std::string_view key) const {
        auto z = detail::to_zstring(key);
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_document_metadata(raw_, z.c_str(), &err), err);
    }
    [[nodiscard]] Outline outline() const {
        rupdf_error *err = nullptr;
        return Outline(detail::check_ptr(rupdf_document_outline(raw_, &err), err));
    }
    [[nodiscard]] Page page(std::size_t index) const {
        rupdf_error *err = nullptr;
        return Page(detail::check_ptr(rupdf_document_load_page(raw_, index, &err), err));
    }
    [[nodiscard]] SearchHit search(std::string_view needle, std::string_view options = {}) const {
        auto zn = detail::to_zstring(needle);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return SearchHit(detail::check_ptr(
            rupdf_document_search(raw_, zn.c_str(), zo.empty() ? nullptr : zo.c_str(), &err), err));
    }
    void convert_to_path(std::string_view out_path, std::string_view format = {},
                         std::string_view options = {}) const {
        auto zp = detail::to_zstring(out_path);
        auto zf = detail::to_zstring(format);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        detail::check(rupdf_document_convert_to_path(
                          raw_, zp.c_str(), zf.empty() ? nullptr : zf.c_str(),
                          zo.empty() ? nullptr : zo.c_str(), nullptr, 0, &err),
                      err);
    }
    [[nodiscard]] std::vector<std::uint8_t> convert_to_bytes(std::string_view format,
                                                             std::string_view options = {}) const {
        auto zf = detail::to_zstring(format);
        auto zo = detail::to_zstring(options);
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_document_convert_to_bytes(
                          raw_, zf.c_str(), zo.empty() ? nullptr : zo.c_str(), nullptr, 0, &data,
                          &len, &err),
                      err);
        return detail::take_bytes(data, len);
    }
    [[nodiscard]] ComparisonReport compare(const Document &other, int mode = 2, float dpi = 150.0f) const {
        rupdf_error *err = nullptr;
        return ComparisonReport(detail::check_ptr(
            rupdf_document_compare(raw_, other.raw_, mode, dpi, &err), err));
    }
    [[nodiscard]] ValidationReport validate_pdf(std::string_view pdfa = {},
                                                std::string_view pdfua = {}) const {
        auto za = detail::to_zstring(pdfa);
        auto zu = detail::to_zstring(pdfua);
        rupdf_error *err = nullptr;
        return ValidationReport(detail::check_ptr(
            rupdf_document_validate_pdf(raw_, za.empty() ? nullptr : za.c_str(),
                                        zu.empty() ? nullptr : zu.c_str(), &err),
            err));
    }

    [[nodiscard]] PageIterator begin() const { return PageIterator(this, 0); }
    [[nodiscard]] PageIterator end() const { return PageIterator(this, page_count()); }
    [[nodiscard]] rupdf_document *raw() const noexcept { return raw_; }

private:
    rupdf_document *raw_ = nullptr;
};

/* =========================================================================
 * OfficeDocument (`mu-office-lib` parity)
 * ========================================================================= */

class OfficeDocument {
public:
    explicit OfficeDocument(rupdf_office_document *raw) noexcept : raw_(raw) {}
    ~OfficeDocument() { rupdf_office_document_free(raw_); }
    OfficeDocument(OfficeDocument &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    OfficeDocument &operator=(OfficeDocument &&o) noexcept {
        if (this != &o) {
            rupdf_office_document_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    OfficeDocument(const OfficeDocument &) = delete;
    OfficeDocument &operator=(const OfficeDocument &) = delete;

    [[nodiscard]] static OfficeDocument open(std::string_view path, const Context *ctx = nullptr,
                                             const rupdf_layout *layout = nullptr) {
        auto z = detail::to_zstring(path);
        rupdf_error *err = nullptr;
        return OfficeDocument(detail::check_ptr(
            rupdf_office_document_open(ctx ? ctx->raw() : nullptr, z.c_str(), layout, &err), err));
    }
    [[nodiscard]] static OfficeDocument from_bytes(std::span<const std::uint8_t> bytes,
                                                   std::string_view hint = {},
                                                   const Context *ctx = nullptr,
                                                   const rupdf_layout *layout = nullptr) {
        auto zh = detail::to_zstring(hint);
        rupdf_error *err = nullptr;
        return OfficeDocument(detail::check_ptr(
            rupdf_office_document_open_bytes(ctx ? ctx->raw() : nullptr, bytes.data(), bytes.size(),
                                             zh.empty() ? nullptr : zh.c_str(), layout, &err),
            err));
    }

    [[nodiscard]] rupdf_format format() const noexcept { return rupdf_office_document_format(raw_); }
    void layout(float width, float height, float font_size = 12.0f) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_office_document_layout(raw_, width, height, font_size, &err), err);
    }
    [[nodiscard]] std::size_t page_count() const {
        rupdf_error *err = nullptr;
        const size_t n = rupdf_office_document_page_count(raw_, &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        return n;
    }
    [[nodiscard]] Rect page_bounds(std::size_t index) const {
        rupdf_error *err = nullptr;
        const rupdf_rect r = rupdf_office_document_page_bounds(raw_, index, &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        return Rect(r);
    }
    [[nodiscard]] Pixmap render_page(std::size_t index, float dpi = 72.0f) const {
        auto cfg = rupdf_render_config_default();
        cfg.dpi = dpi;
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(
            rupdf_office_document_render_page(raw_, index, &cfg, &err), err));
    }
    [[nodiscard]] std::vector<std::uint8_t> to_pdf_bytes() const {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_office_document_to_pdf_bytes(raw_, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    void convert(std::string_view out_path, std::string_view format = {},
                 std::string_view options = {}) const {
        auto zp = detail::to_zstring(out_path);
        auto zf = detail::to_zstring(format);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        detail::check(rupdf_office_document_convert(
                          raw_, zp.c_str(), zf.empty() ? nullptr : zf.c_str(),
                          zo.empty() ? nullptr : zo.c_str(), &err),
                      err);
    }
    [[nodiscard]] Document as_document() const {
        rupdf_error *err = nullptr;
        return Document(detail::check_ptr(rupdf_office_document_as_document(raw_, &err), err));
    }

private:
    rupdf_office_document *raw_ = nullptr;
};

/* =========================================================================
 * DocumentWriter & Story
 * ========================================================================= */

class DocumentWriter {
public:
    explicit DocumentWriter(rupdf_writer *raw) noexcept : raw_(raw) {}
    ~DocumentWriter() { rupdf_writer_free(raw_); }
    DocumentWriter(DocumentWriter &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    DocumentWriter &operator=(DocumentWriter &&o) noexcept {
        if (this != &o) {
            rupdf_writer_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    DocumentWriter(const DocumentWriter &) = delete;
    DocumentWriter &operator=(const DocumentWriter &) = delete;

    [[nodiscard]] static DocumentWriter to_path(std::string_view path,
                                                std::string_view format = {},
                                                std::string_view options = {}) {
        auto zp = detail::to_zstring(path);
        auto zf = detail::to_zstring(format);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return DocumentWriter(detail::check_ptr(
            rupdf_writer_new_path(zp.c_str(), zf.empty() ? nullptr : zf.c_str(),
                                  zo.empty() ? nullptr : zo.c_str(), &err),
            err));
    }
    [[nodiscard]] static DocumentWriter to_memory(std::string_view format,
                                                  std::string_view options = {}) {
        auto zf = detail::to_zstring(format);
        auto zo = detail::to_zstring(options);
        rupdf_error *err = nullptr;
        return DocumentWriter(detail::check_ptr(
            rupdf_writer_new_memory(zf.c_str(), zo.empty() ? nullptr : zo.c_str(), &err), err));
    }

    void set_info(std::string_view title, std::string_view author = {},
                  std::string_view subject = {}) {
        auto zt = detail::to_zstring(title);
        auto za = detail::to_zstring(author);
        auto zs = detail::to_zstring(subject);
        rupdf_error *err = nullptr;
        detail::check(rupdf_writer_set_info(raw_, zt.empty() ? nullptr : zt.c_str(),
                                            za.empty() ? nullptr : za.c_str(),
                                            zs.empty() ? nullptr : zs.c_str(), &err),
                      err);
    }
    void add_page(const DisplayList &list) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_writer_add_page(raw_, list.raw(), &err), err);
    }
    void finish() {
        rupdf_error *err = nullptr;
        detail::check(rupdf_writer_finish(raw_, &err), err);
    }
    [[nodiscard]] std::vector<std::uint8_t> finish_bytes() {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_writer_finish_bytes(raw_, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    [[nodiscard]] rupdf_writer *raw() const noexcept { return raw_; }

private:
    rupdf_writer *raw_ = nullptr;
};

using Writer = DocumentWriter;

class Story {
public:
    explicit Story(std::string_view html, std::string_view user_css = {}, float font_size = 12.0f,
                   const Archive *archive = nullptr) {
        auto zh = detail::to_zstring(html);
        auto zc = detail::to_zstring(user_css);
        rupdf_error *err = nullptr;
        raw_ = detail::check_ptr(
            rupdf_story_new(zh.c_str(), zc.empty() ? nullptr : zc.c_str(), font_size,
                            archive ? archive->raw() : nullptr, &err),
            err);
    }
    ~Story() { rupdf_story_free(raw_); }
    Story(Story &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Story &operator=(Story &&o) noexcept {
        if (this != &o) {
            rupdf_story_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Story(const Story &) = delete;
    Story &operator=(const Story &) = delete;

    void append_element(std::string_view tag, std::string_view text = {},
                        std::string_view style_prop = {}, std::string_view style_val = {}) {
        auto ztag = detail::to_zstring(tag);
        auto ztxt = detail::to_zstring(text);
        auto zp = detail::to_zstring(style_prop);
        auto zv = detail::to_zstring(style_val);
        rupdf_error *err = nullptr;
        detail::check(rupdf_story_append_element(
                          raw_, ztag.c_str(), ztxt.empty() ? nullptr : ztxt.c_str(),
                          zp.empty() ? nullptr : zp.c_str(), zv.empty() ? nullptr : zv.c_str(),
                          &err),
                      err);
    }
    [[nodiscard]] Placement place(Rect area) {
        rupdf_placement p{};
        rupdf_error *err = nullptr;
        detail::check(rupdf_story_place(raw_, area.raw(), &p, &err), err);
        return Placement(p);
    }
    [[nodiscard]] Placement place_fitted(Rect area, int fit_mode, float min_val, float max_val) {
        rupdf_placement p{};
        rupdf_error *err = nullptr;
        detail::check(
            rupdf_story_place_fitted(raw_, area.raw(), fit_mode, min_val, max_val, &p, &err), err);
        return Placement(p);
    }
    [[nodiscard]] DisplayList draw_to_display_list(Rect bounds, Matrix transform = {}) const {
        rupdf_error *err = nullptr;
        return DisplayList(detail::check_ptr(
            rupdf_story_draw_to_display_list(raw_, bounds.raw(), transform.raw(), &err), err));
    }
    void draw_to_writer(DocumentWriter &writer, Rect page_bounds, Matrix transform = {}) const {
        rupdf_error *err = nullptr;
        detail::check(
            rupdf_story_draw_to_writer(raw_, writer.raw(), page_bounds.raw(), transform.raw(), &err),
            err);
    }
    void advance() noexcept { rupdf_story_advance(raw_); }
    void restart() noexcept { rupdf_story_restart(raw_); }
    [[nodiscard]] bool is_finished() const noexcept { return rupdf_story_is_finished(raw_); }
    [[nodiscard]] std::vector<std::uint8_t> write_pdf_bytes(Rect page_bounds, Rect content_rect) {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_story_write_pdf_bytes(raw_, page_bounds.raw(), content_rect.raw(),
                                                  &data, &len, &err),
                      err);
        return detail::take_bytes(data, len);
    }

private:
    rupdf_story *raw_ = nullptr;
};

/* =========================================================================
 * PDF Editing: Annotation, Widget (FormField), SignatureReport, PdfDocument
 * ========================================================================= */

class Annotation {
public:
    explicit Annotation(rupdf_annot *raw) noexcept : raw_(raw) {}
    ~Annotation() { rupdf_annot_free(raw_); }
    Annotation(Annotation &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Annotation &operator=(Annotation &&o) noexcept {
        if (this != &o) {
            rupdf_annot_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Annotation(const Annotation &) = delete;
    Annotation &operator=(const Annotation &) = delete;

    [[nodiscard]] std::string subtype() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_annot_subtype(raw_, &err), err);
    }
    [[nodiscard]] Rect rect() const noexcept { return Rect(rupdf_annot_rect(raw_)); }
    [[nodiscard]] std::string contents() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_annot_contents(raw_, &err), err);
    }
    [[nodiscard]] std::optional<std::string> author() const {
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_annot_author(raw_, &err), err);
    }
    [[nodiscard]] float opacity() const noexcept { return rupdf_annot_opacity(raw_); }
    [[nodiscard]] std::size_t page() const noexcept { return rupdf_annot_page(raw_); }
    [[nodiscard]] std::uint32_t flags() const noexcept { return rupdf_annot_flags(raw_); }
    [[nodiscard]] float border_width() const noexcept { return rupdf_annot_border_width(raw_); }
    [[nodiscard]] std::vector<float> color() const {
        float buf[4] = {0.0f, 0.0f, 0.0f, 0.0f};
        const std::size_t n = rupdf_annot_color(raw_, buf);
        return std::vector<float>(buf, buf + (n <= 4 ? n : 4));
    }
    [[nodiscard]] std::vector<Quad> quads() const {
        const std::size_t n = rupdf_annot_quad_count(raw_);
        std::vector<Quad> out;
        out.reserve(n);
        for (std::size_t i = 0; i < n; ++i) {
            out.emplace_back(rupdf_annot_quad(raw_, i));
        }
        return out;
    }
    [[nodiscard]] std::vector<Point> vertices() const {
        const std::size_t n = rupdf_annot_vertex_count(raw_);
        std::vector<Point> out;
        out.reserve(n);
        for (std::size_t i = 0; i < n; ++i) {
            out.emplace_back(rupdf_annot_vertex(raw_, i));
        }
        return out;
    }
    [[nodiscard]] rupdf_annot *raw() const noexcept { return raw_; }

private:
    rupdf_annot *raw_ = nullptr;
};

class Widget {
public:
    explicit Widget(rupdf_widget *raw) noexcept : raw_(raw) {}
    ~Widget() { rupdf_widget_free(raw_); }
    Widget(Widget &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Widget &operator=(Widget &&o) noexcept {
        if (this != &o) {
            rupdf_widget_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Widget(const Widget &) = delete;
    Widget &operator=(const Widget &) = delete;

    [[nodiscard]] std::string name() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_widget_name(raw_, &err), err);
    }
    [[nodiscard]] std::string kind() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_widget_kind(raw_, &err), err);
    }
    [[nodiscard]] std::string value() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_widget_value(raw_, &err), err);
    }
    [[nodiscard]] Rect rect() const noexcept { return Rect(rupdf_widget_rect(raw_)); }
    [[nodiscard]] bool is_read_only() const noexcept { return rupdf_widget_is_read_only(raw_); }
    [[nodiscard]] bool is_checked() const noexcept { return rupdf_widget_is_checked(raw_); }
    [[nodiscard]] rupdf_widget *raw() const noexcept { return raw_; }

private:
    rupdf_widget *raw_ = nullptr;
};

using FormField = Widget;

class SignatureReport {
public:
    explicit SignatureReport(rupdf_signature_report *raw) noexcept : raw_(raw) {}
    ~SignatureReport() { rupdf_signature_report_free(raw_); }
    SignatureReport(SignatureReport &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    SignatureReport &operator=(SignatureReport &&o) noexcept {
        if (this != &o) {
            rupdf_signature_report_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    SignatureReport(const SignatureReport &) = delete;
    SignatureReport &operator=(const SignatureReport &) = delete;

    [[nodiscard]] std::size_t count() const noexcept { return rupdf_signature_report_count(raw_); }
    [[nodiscard]] bool is_valid(std::size_t i) const noexcept {
        return rupdf_signature_report_is_valid(raw_, i);
    }
    [[nodiscard]] std::string field_name(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_signature_report_field_name(raw_, i, &err), err);
    }
    [[nodiscard]] std::optional<std::string> signer_name(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_signature_report_signer_name(raw_, i, &err), err);
    }

private:
    rupdf_signature_report *raw_ = nullptr;
};

class PdfDocument {
public:
    PdfDocument() : raw_(rupdf_pdf_new()) {
        if (!raw_) {
            throw Error(RUPDF_ERR_OTHER, "failed to create empty PDF");
        }
    }
    explicit PdfDocument(rupdf_pdf *raw) noexcept : raw_(raw) {}
    ~PdfDocument() { rupdf_pdf_free(raw_); }
    PdfDocument(PdfDocument &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    PdfDocument &operator=(PdfDocument &&o) noexcept {
        if (this != &o) {
            rupdf_pdf_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    PdfDocument(const PdfDocument &) = delete;
    PdfDocument &operator=(const PdfDocument &) = delete;

    [[nodiscard]] static PdfDocument from_document(const Document &doc) {
        rupdf_error *err = nullptr;
        return PdfDocument(detail::check_ptr(rupdf_pdf_from_document(doc.raw(), &err), err));
    }
    [[nodiscard]] Document to_document() const {
        rupdf_error *err = nullptr;
        return Document(detail::check_ptr(rupdf_pdf_to_document(raw_, &err), err));
    }

    [[nodiscard]] std::uint32_t version() const noexcept { return rupdf_pdf_version(raw_); }
    [[nodiscard]] std::size_t page_count() const noexcept { return rupdf_pdf_page_count(raw_); }
    [[nodiscard]] std::int32_t permissions() const noexcept { return rupdf_pdf_permissions(raw_); }

    void insert_blank_page(std::size_t at, float width = 595.0f, float height = 842.0f) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_insert_blank_page(raw_, at, width, height, &err), err);
    }
    void delete_page(std::size_t at) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_delete_page(raw_, at, &err), err);
    }
    void move_page(std::size_t from_index, std::size_t to_index) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_move_page(raw_, from_index, to_index, &err), err);
    }
    void merge_from(const PdfDocument &src) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_merge_from(raw_, src.raw_, &err), err);
    }
    void graft_pages(const PdfDocument &src, std::span<const std::size_t> pages, std::size_t at) {
        rupdf_error *err = nullptr;
        detail::check(
            rupdf_pdf_graft_pages(raw_, src.raw_, pages.data(), pages.size(), at, &err), err);
    }

    bool undo() noexcept { return rupdf_pdf_undo(raw_); }
    bool redo() noexcept { return rupdf_pdf_redo(raw_); }
    [[nodiscard]] bool can_undo() const noexcept { return rupdf_pdf_can_undo(raw_); }
    [[nodiscard]] bool can_redo() const noexcept { return rupdf_pdf_can_redo(raw_); }

    [[nodiscard]] std::size_t annot_count(std::size_t page_index) const {
        rupdf_error *err = nullptr;
        const size_t n = rupdf_pdf_annot_count(raw_, page_index, &err);
        if (err != nullptr) {
            detail::throw_error(err);
        }
        return n;
    }
    [[nodiscard]] Annotation annot(std::size_t page_index, std::size_t annot_index) const {
        rupdf_error *err = nullptr;
        return Annotation(
            detail::check_ptr(rupdf_pdf_annot_get(raw_, page_index, annot_index, &err), err));
    }
    [[nodiscard]] Annotation create_annot(std::size_t page_index, std::string_view kind, Rect rect,
                                          std::string_view contents = {},
                                          std::string_view author = {}) {
        auto zk = detail::to_zstring(kind);
        auto zc = detail::to_zstring(contents);
        auto za = detail::to_zstring(author);
        rupdf_error *err = nullptr;
        return Annotation(detail::check_ptr(
            rupdf_pdf_annot_create(raw_, page_index, zk.c_str(), rect.raw(),
                                   zc.empty() ? nullptr : zc.c_str(),
                                   za.empty() ? nullptr : za.c_str(), &err),
            err));
    }
    void set_annot_contents(Annotation &annot, std::string_view contents) {
        auto z = detail::to_zstring(contents);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_contents(raw_, annot.raw(), z.c_str(), &err), err);
    }
    void set_annot_author(Annotation &annot, std::string_view author) {
        auto z = detail::to_zstring(author);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_author(raw_, annot.raw(), z.c_str(), &err), err);
    }
    void set_annot_rect(Annotation &annot, Rect rect) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_rect(raw_, annot.raw(), rect.raw(), &err), err);
    }
    void set_annot_color(Annotation &annot, std::span<const float> components) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_color(raw_, annot.raw(), components.data(),
                                                components.size(), &err),
                      err);
    }
    void set_annot_interior_color(Annotation &annot, std::span<const float> components) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_interior_color(raw_, annot.raw(), components.data(),
                                                         components.size(), &err),
                      err);
    }
    void set_annot_opacity(Annotation &annot, float opacity) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_opacity(raw_, annot.raw(), opacity, &err), err);
    }
    void set_annot_flags(Annotation &annot, std::uint32_t flags) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_flags(raw_, annot.raw(), flags, &err), err);
    }
    void set_annot_border_width(Annotation &annot, float width) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_border_width(raw_, annot.raw(), width, &err), err);
    }
    void set_annot_quad_points(Annotation &annot, std::span<const Quad> quads) {
        std::vector<rupdf_quad> raw_quads;
        raw_quads.reserve(quads.size());
        for (const auto &q : quads) {
            raw_quads.push_back(q.raw());
        }
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_quad_points(raw_, annot.raw(), raw_quads.data(),
                                                      raw_quads.size(), &err),
                      err);
    }
    void set_annot_vertices(Annotation &annot, std::span<const Point> points) {
        std::vector<rupdf_point> raw_pts;
        raw_pts.reserve(points.size());
        for (const auto &p : points) {
            raw_pts.push_back(p.raw());
        }
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_set_vertices(raw_, annot.raw(), raw_pts.data(),
                                                   raw_pts.size(), &err),
                      err);
    }
    void update_annot(Annotation &annot) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_update(raw_, annot.raw(), &err), err);
    }
    void delete_annot(const Annotation &annot) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_annot_delete(raw_, annot.raw(), &err), err);
    }

    [[nodiscard]] std::size_t widget_count() const noexcept { return rupdf_pdf_widget_count(raw_); }
    [[nodiscard]] Widget widget(std::size_t index) const {
        rupdf_error *err = nullptr;
        return Widget(detail::check_ptr(rupdf_pdf_widget_get(raw_, index, &err), err));
    }
    [[nodiscard]] Widget find_widget(std::string_view name) const {
        auto z = detail::to_zstring(name);
        rupdf_error *err = nullptr;
        return Widget(detail::check_ptr(rupdf_pdf_widget_find(raw_, z.c_str(), &err), err));
    }
    [[nodiscard]] Widget create_widget(std::size_t page_index, std::string_view name,
                                       std::string_view kind, Rect rect) {
        auto zn = detail::to_zstring(name);
        auto zk = detail::to_zstring(kind);
        rupdf_error *err = nullptr;
        return Widget(detail::check_ptr(
            rupdf_pdf_widget_create(raw_, page_index, zn.c_str(), zk.c_str(), rect.raw(), &err),
            err));
    }
    void set_widget_value(Widget &widget, std::string_view value) {
        auto zv = detail::to_zstring(value);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_widget_set_value(raw_, widget.raw(), zv.c_str(), &err), err);
    }

    [[nodiscard]] SignatureReport verify_signatures() const {
        rupdf_error *err = nullptr;
        return SignatureReport(detail::check_ptr(rupdf_pdf_verify_signatures(raw_, &err), err));
    }
    [[nodiscard]] std::string verify_signatures_json() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_pdf_verify_signatures_json(raw_, &err), err);
    }
    void sign_pkcs12(std::span<const std::uint8_t> pkcs12, std::string_view password,
                     std::string_view field_name = {}, std::string_view reason = {},
                     std::string_view location = {}) {
        auto zp = detail::to_zstring(password);
        auto zf = detail::to_zstring(field_name);
        auto zr = detail::to_zstring(reason);
        auto zl = detail::to_zstring(location);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_sign_pkcs12(raw_, pkcs12.data(), pkcs12.size(), zp.c_str(),
                                            zf.empty() ? nullptr : zf.c_str(),
                                            zr.empty() ? nullptr : zr.c_str(),
                                            zl.empty() ? nullptr : zl.c_str(), &err),
                      err);
    }
    void clear_signatures(std::string_view field_name = {}) {
        auto zf = detail::to_zstring(field_name);
        rupdf_error *err = nullptr;
        detail::check(
            rupdf_pdf_clear_signatures(raw_, zf.empty() ? nullptr : zf.c_str(), &err), err);
    }

    void bake(bool annotations = true, bool forms = true) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_bake(raw_, annotations, forms, &err), err);
    }
    void redact_rects(std::size_t page_index, std::span<const Rect> rects,
                      std::string_view overlay_text = {}) {
        std::vector<rupdf_rect> raw_rects;
        raw_rects.reserve(rects.size());
        for (const auto &r : rects) {
            raw_rects.push_back(r.raw());
        }
        auto zo = detail::to_zstring(overlay_text);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_redact_rects(raw_, page_index, raw_rects.data(), raw_rects.size(),
                                             zo.empty() ? nullptr : zo.c_str(), &err),
                      err);
    }
    void rewrite_images(float target_dpi = 150.0f, std::uint8_t jpeg_quality = 80) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_rewrite_images(raw_, target_dpi, jpeg_quality, &err), err);
    }
    void subset_fonts() {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_subset_fonts(raw_, &err), err);
    }
    void deduplicate() {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_deduplicate(raw_, &err), err);
    }
    void recolor(std::string_view target_colors) {
        auto zt = detail::to_zstring(target_colors);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_recolor(raw_, zt.c_str(), &err), err);
    }
    void trim(std::string_view box_name = "crop") {
        auto zb = detail::to_zstring(box_name);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_trim(raw_, zb.empty() ? nullptr : zb.c_str(), &err), err);
    }
    void poster(std::uint32_t cols, std::uint32_t rows) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_poster(raw_, cols, rows, &err), err);
    }
    [[nodiscard]] std::string audit_json(std::size_t top_n = 10) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_pdf_audit_json(raw_, top_n, &err), err);
    }

    [[nodiscard]] std::size_t layer_count() const noexcept { return rupdf_pdf_layer_count(raw_); }
    [[nodiscard]] std::string layer_name(std::size_t index) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_pdf_layer_name(raw_, index, &err), err);
    }
    [[nodiscard]] bool is_layer_visible(std::size_t index) const noexcept {
        return rupdf_pdf_layer_is_visible(raw_, index);
    }
    void set_layer_visible(std::size_t index, bool visible) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_layer_set_visible(raw_, index, visible, &err), err);
    }

    [[nodiscard]] std::size_t embedded_file_count() const noexcept {
        return rupdf_pdf_embedded_file_count(raw_);
    }
    [[nodiscard]] std::string embedded_file_name(std::size_t index) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_pdf_embedded_file_name(raw_, index, &err), err);
    }
    [[nodiscard]] std::vector<std::uint8_t> extract_embedded_file(std::string_view name) const {
        auto zn = detail::to_zstring(name);
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_embedded_file_extract(raw_, zn.c_str(), &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    void add_embedded_file(std::string_view name, std::span<const std::uint8_t> data,
                           std::string_view mime_type = {}, std::string_view description = {}) {
        auto zn = detail::to_zstring(name);
        auto zm = detail::to_zstring(mime_type);
        auto zd = detail::to_zstring(description);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_embedded_file_add(
                          raw_, zn.c_str(), data.data(), data.size(),
                          zm.empty() ? nullptr : zm.c_str(),
                          zd.empty() ? nullptr : zd.c_str(), &err),
                      err);
    }
    void delete_embedded_file(std::string_view name) {
        auto zn = detail::to_zstring(name);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_embedded_file_delete(raw_, zn.c_str(), &err), err);
    }
    void set_collection(std::string_view view_mode = "details",
                        std::string_view initial_doc = {}) {
        auto zv = detail::to_zstring(view_mode);
        auto zi = detail::to_zstring(initial_doc);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_set_collection(raw_, zv.empty() ? nullptr : zv.c_str(),
                                               zi.empty() ? nullptr : zi.c_str(), &err),
                      err);
    }

    [[nodiscard]] std::string export_xfdf() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_pdf_export_xfdf(raw_, &err), err);
    }
    void import_xfdf(std::string_view xfdf_xml) {
        auto zx = detail::to_zstring(xfdf_xml);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_import_xfdf(raw_, zx.c_str(), &err), err);
    }
    [[nodiscard]] std::vector<std::uint8_t> export_fdf() const {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_export_fdf(raw_, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    void import_fdf(std::span<const std::uint8_t> fdf_bytes) {
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_import_fdf(raw_, fdf_bytes.data(), fdf_bytes.size(), &err), err);
    }

    [[nodiscard]] std::optional<std::string> extract_invoice() const {
        rupdf_error *err = nullptr;
        return detail::take_optional_string(rupdf_pdf_extract_invoice(raw_, &err), err);
    }
    void embed_invoice(std::span<const std::uint8_t> xml,
                       std::string_view standard = "factur-x",
                       std::string_view profile = "EN 16931") {
        auto zs = detail::to_zstring(standard);
        auto zp = detail::to_zstring(profile);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_embed_invoice(raw_, xml.data(), xml.size(),
                                              zs.empty() ? nullptr : zs.c_str(),
                                              zp.empty() ? nullptr : zp.c_str(), &err),
                      err);
    }
    void set_outline_json(std::string_view outline_json) {
        auto zo = detail::to_zstring(outline_json);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_set_outline_json(raw_, zo.c_str(), &err), err);
    }
    void add_ocr_layer_json(std::size_t page_index, std::string_view words_json) {
        auto zw = detail::to_zstring(words_json);
        rupdf_error *err = nullptr;
        detail::check(rupdf_pdf_add_ocr_layer_json(raw_, page_index, zw.c_str(), &err), err);
    }
    [[nodiscard]] std::vector<std::uint8_t> save_bytes(bool incremental = false,
                                                       std::uint8_t garbage = 1,
                                                       bool compress = true) const {
        uint8_t *data = nullptr;
        size_t len = 0;
        rupdf_error *err = nullptr;
        detail::check(
            rupdf_pdf_save_to_bytes(raw_, incremental, garbage, compress, &data, &len, &err), err);
        return detail::take_bytes(data, len);
    }
    void save(std::string_view path, bool incremental = false, std::uint8_t garbage = 1,
              bool compress = true) const {
        auto z = detail::to_zstring(path);
        rupdf_error *err = nullptr;
        detail::check(
            rupdf_pdf_save_to_path(raw_, z.c_str(), incremental, garbage, compress, &err), err);
    }

private:
    rupdf_pdf *raw_ = nullptr;
};

/* =========================================================================
 * Barcode & OcrEngine
 * ========================================================================= */

class BarcodeResult {
public:
    explicit BarcodeResult(rupdf_barcode_result *raw) noexcept : raw_(raw) {}
    ~BarcodeResult() { rupdf_barcode_result_free(raw_); }
    BarcodeResult(BarcodeResult &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    BarcodeResult &operator=(BarcodeResult &&o) noexcept {
        if (this != &o) {
            rupdf_barcode_result_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    BarcodeResult(const BarcodeResult &) = delete;
    BarcodeResult &operator=(const BarcodeResult &) = delete;

    [[nodiscard]] std::size_t count() const noexcept { return rupdf_barcode_result_count(raw_); }
    [[nodiscard]] std::string format(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_barcode_result_format(raw_, i, &err), err);
    }
    [[nodiscard]] std::string text(std::size_t i) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_barcode_result_text(raw_, i, &err), err);
    }
    [[nodiscard]] Quad quad(std::size_t i) const noexcept {
        return Quad(rupdf_barcode_result_quad(raw_, i));
    }

private:
    rupdf_barcode_result *raw_ = nullptr;
};

class Barcode {
public:
    explicit Barcode(rupdf_barcode *raw) noexcept : raw_(raw) {}
    ~Barcode() { rupdf_barcode_free(raw_); }
    Barcode(Barcode &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    Barcode &operator=(Barcode &&o) noexcept {
        if (this != &o) {
            rupdf_barcode_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    Barcode(const Barcode &) = delete;
    Barcode &operator=(const Barcode &) = delete;

    [[nodiscard]] static Barcode encode(std::string_view format, std::string_view payload) {
        auto zf = detail::to_zstring(format);
        auto zp = detail::to_zstring(payload);
        rupdf_error *err = nullptr;
        return Barcode(detail::check_ptr(rupdf_barcode_encode(zf.c_str(), zp.c_str(), &err), err));
    }
    [[nodiscard]] static BarcodeResult decode(const Pixmap &pixmap) {
        rupdf_error *err = nullptr;
        return BarcodeResult(detail::check_ptr(rupdf_barcode_decode_pixmap(pixmap.raw(), &err), err));
    }
    [[nodiscard]] static BarcodeResult decode(const Page &page) {
        rupdf_error *err = nullptr;
        return BarcodeResult(detail::check_ptr(rupdf_barcode_decode_page(page.raw(), &err), err));
    }

    [[nodiscard]] std::uint32_t width() const noexcept { return rupdf_barcode_width(raw_); }
    [[nodiscard]] std::uint32_t height() const noexcept { return rupdf_barcode_height(raw_); }
    [[nodiscard]] Pixmap to_pixmap(std::uint32_t scale = 4) const {
        rupdf_error *err = nullptr;
        return Pixmap(detail::check_ptr(rupdf_barcode_to_pixmap(raw_, scale, &err), err));
    }
    [[nodiscard]] std::string to_svg(float module_px = 4.0f) const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_barcode_to_svg(raw_, module_px, &err), err);
    }
    [[nodiscard]] DisplayList to_display_list(Rect rect) const {
        rupdf_error *err = nullptr;
        return DisplayList(
            detail::check_ptr(rupdf_barcode_to_display_list(raw_, rect.raw(), &err), err));
    }

private:
    rupdf_barcode *raw_ = nullptr;
};

class OcrResult {
public:
    explicit OcrResult(rupdf_ocr_result *raw) noexcept : raw_(raw) {}
    ~OcrResult() { rupdf_ocr_result_free(raw_); }
    OcrResult(OcrResult &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    OcrResult &operator=(OcrResult &&o) noexcept {
        if (this != &o) {
            rupdf_ocr_result_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    OcrResult(const OcrResult &) = delete;
    OcrResult &operator=(const OcrResult &) = delete;

    [[nodiscard]] std::string text() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_ocr_result_text(raw_, &err), err);
    }
    [[nodiscard]] float confidence() const noexcept { return rupdf_ocr_result_confidence(raw_); }
    [[nodiscard]] std::size_t block_count() const noexcept {
        return rupdf_ocr_result_block_count(raw_);
    }

private:
    rupdf_ocr_result *raw_ = nullptr;
};

class OcrEngine {
public:
    explicit OcrEngine(rupdf_ocr_engine *raw) noexcept : raw_(raw) {}
    ~OcrEngine() { rupdf_ocr_engine_free(raw_); }
    OcrEngine(OcrEngine &&o) noexcept : raw_(std::exchange(o.raw_, nullptr)) {}
    OcrEngine &operator=(OcrEngine &&o) noexcept {
        if (this != &o) {
            rupdf_ocr_engine_free(raw_);
            raw_ = std::exchange(o.raw_, nullptr);
        }
        return *this;
    }
    OcrEngine(const OcrEngine &) = delete;
    OcrEngine &operator=(const OcrEngine &) = delete;

    [[nodiscard]] static OcrEngine builtin_latin() {
        return OcrEngine(rupdf_ocr_engine_new_builtin());
    }
    [[nodiscard]] static OcrEngine neural(std::string_view model_dir) {
        auto z = detail::to_zstring(model_dir);
        rupdf_error *err = nullptr;
        return OcrEngine(detail::check_ptr(rupdf_ocr_engine_new_neural(z.c_str(), &err), err));
    }

    [[nodiscard]] std::string name() const {
        rupdf_error *err = nullptr;
        return detail::take_string(rupdf_ocr_engine_name(raw_, &err), err);
    }
    [[nodiscard]] OcrResult recognize(const Pixmap &pixmap, std::string_view language = "eng") const {
        auto zl = detail::to_zstring(language);
        rupdf_error *err = nullptr;
        return OcrResult(detail::check_ptr(
            rupdf_ocr_recognize_pixmap(raw_, pixmap.raw(), zl.empty() ? nullptr : zl.c_str(), &err),
            err));
    }

private:
    rupdf_ocr_engine *raw_ = nullptr;
};

} // namespace rupdf

#endif /* RUPDF_HPP */
