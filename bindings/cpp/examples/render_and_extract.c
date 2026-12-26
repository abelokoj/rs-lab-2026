/* C11 example: open a document, render page 1 to PNG, extract text, and search. */

#include "rupdf.h"

#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "Usage: %s <input-file> <output.png> [search-term]\n", argv[0]);
        return 1;
    }

    rupdf_context *ctx = rupdf_context_new();
    rupdf_error *err = NULL;

    rupdf_document *doc = rupdf_document_open(ctx, argv[1], NULL, &err);
    if (!doc) {
        fprintf(stderr, "Open failed (%d): %s\n", rupdf_error_get_code(err), rupdf_error_message(err));
        rupdf_error_free(err);
        rupdf_context_free(ctx);
        return 1;
    }

    size_t pages = rupdf_document_page_count(doc, &err);
    printf("RuPDF %s opened %s (%zu pages)\n", rupdf_version(), argv[1], pages);

    if (pages > 0) {
        rupdf_page *page = rupdf_document_load_page(doc, 0, &err);
        if (page) {
            rupdf_render_config cfg = rupdf_render_config_default();
            cfg.dpi = 150.0f;
            rupdf_pixmap *pix = rupdf_page_render(page, &cfg, &err);
            if (pix) {
                rupdf_pixmap *deskewed = rupdf_pixmap_deskew(pix, &err);
                const rupdf_pixmap *to_save = deskewed ? deskewed : pix;
                if (rupdf_pixmap_save_png(to_save, argv[2], &err) == RUPDF_ERR_OK) {
                    printf("Saved %ux%u PNG to %s\n",
                           rupdf_pixmap_width(to_save), rupdf_pixmap_height(to_save), argv[2]);
                }
                rupdf_pixmap_free(deskewed);
                rupdf_pixmap_free(pix);
            }

            rupdf_text_page *tp = rupdf_page_text(page, NULL, &err);
            if (tp) {
                char *txt = rupdf_text_page_to_string(tp, "text", &err);
                if (txt) {
                    printf("--- Page 1 Text ---\n%s\n", txt);
                    rupdf_string_free(txt);
                }
                rupdf_text_page_free(tp);
            }
            rupdf_page_free(page);
        }
    }

    if (argc >= 4) {
        rupdf_search_hit *hits = rupdf_document_search(doc, argv[3], "ignore-case", &err);
        if (hits) {
            printf("Found %zu match(es) for '%s'\n", rupdf_search_hit_count(hits), argv[3]);
            rupdf_search_hit_free(hits);
        }
    }

    if (err) {
        fprintf(stderr, "Error (%d): %s\n", rupdf_error_get_code(err), rupdf_error_message(err));
        rupdf_error_free(err);
    }
    rupdf_document_free(doc);
    rupdf_context_free(ctx);
    return 0;
}
