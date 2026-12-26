// C++20 example: RAII document rendering, HTML Story to PDF, QR barcode, and validation.

#include "rupdf.hpp"

#include <iostream>

int main(int argc, char **argv) {
    try {
        rupdf::Context ctx;
        ctx.set_max_bitmap(256ULL * 1024ULL * 1024ULL);

        // 1. Build a multi-page PDF directly from HTML/CSS using Story.
        rupdf::Story story("<h1>RuPDF C++20 Report</h1><p>Generated without C/C++ build deps.</p>");
        story.append_element("p", "Second paragraph appended via DOM API.", "color", "#1a4d8f");
        auto pdf_bytes = story.write_pdf_bytes({0, 0, 595, 842}, {36, 36, 559, 806});
        std::cout << "Story PDF size: " << pdf_bytes.size() << " bytes\n";

        // 2. Open the generated PDF in memory, iterate pages, and validate structure.
        auto doc = rupdf::Document::from_bytes(pdf_bytes, "report.pdf", &ctx);
        for (auto page : doc) {
            auto pix = page.render(144.0f);
            auto text = page.text().to_string("markdown");
            std::cout << "Page " << page.index() << ": " << pix.width() << "x" << pix.height()
                      << " px, " << pix.samples().size() << " sample bytes\n"
                      << text << "\n";
        }
        auto validation = doc.validate_pdf();
        std::cout << "PDF syntax valid: " << (validation.is_valid() ? "yes" : "no") << "\n";

        // 3. Edit PDF annotations, forms, XFDF, attachments, outline, and bake.
        auto pdf = rupdf::PdfDocument::from_document(doc);
        auto note = pdf.create_annot(0, "Square", {36, 700, 180, 740}, "Reviewed", "CI");
        const float orange[3] = {0.95f, 0.45f, 0.10f};
        pdf.set_annot_color(note, orange);
        pdf.set_annot_opacity(note, 0.85f);
        auto field = pdf.create_widget(0, "approval.status", "text", {200, 700, 360, 728});
        pdf.set_widget_value(field, "APPROVED");
        auto xfdf = pdf.export_xfdf();
        pdf.import_xfdf(xfdf);
        pdf.set_outline_json("[{\"title\":\"Summary\",\"page\":0,\"open\":true}]");
        pdf.bake(true, true);
        std::cout << "Baked PDF audit: " << pdf.audit_json(3) << "\n";

        // 4. Encode and decode a QR barcode round-trip, plus Pixmap deskew.
        auto qr = rupdf::Barcode::encode("qrcode", "https://rupdf.dev");
        auto qr_pix = qr.to_pixmap(4).deskew();
        auto decoded = rupdf::Barcode::decode(qr_pix);
        if (decoded.count() > 0) {
            std::cout << "Decoded " << decoded.format(0) << ": " << decoded.text(0) << "\n";
        }

        // 5. Optional command-line Office or PDF input.
        if (argc >= 2) {
            auto user_doc = rupdf::Document::open(argv[1], &ctx);
            std::cout << "Opened " << argv[1] << " with " << user_doc.page_count() << " pages\n";
        }
    } catch (const rupdf::Error &e) {
        std::cerr << "RuPDF error [" << static_cast<int>(e.code()) << "]: " << e.what() << "\n";
        return 1;
    }
    return 0;
}
