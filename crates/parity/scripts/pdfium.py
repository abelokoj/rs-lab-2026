"""Draws one PDF page with PDFium: pdfium.py INPUT PAGE DPI OUTPUT (a PGM or PPM file)."""

import sys

import pypdfium2


def main(source, page, dpi, output):
    document = pypdfium2.PdfDocument(source)
    document.init_forms()
    bitmap = document[int(page) - 1].render(scale=int(dpi) / 72, rev_byteorder=True)
    width, height, channels = bitmap.width, bitmap.height, bitmap.n_channels
    samples = bytes(bitmap.buffer)
    with open(output, "wb") as file:
        file.write(b"P%d\n%d %d\n255\n" % (5 if channels == 1 else 6, width, height))
        for y in range(height):
            row = samples[y * bitmap.stride : y * bitmap.stride + width * channels]
            if channels == 4:
                rgb = bytearray(width * 3)
                rgb[0::3], rgb[1::3], rgb[2::3] = row[0::4], row[1::4], row[2::4]
                row = rgb
            file.write(row)


if sys.argv[1:] != ["--check"]:
    main(*sys.argv[1:])
