using System.Text;
using Xunit;

namespace RuPDF.Tests;

public sealed class RuPdfTests
{
    private static readonly byte[] SamplePdf = Encoding.ASCII.GetBytes(
        "%PDF-1.7\n" +
        "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n" +
        "2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >> endobj\n" +
        "3 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >> endobj\n" +
        "4 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n" +
        "5 0 obj << /Length 42 >> stream\n" +
        "BT /F1 18 Tf 10 60 Td (Hello RuPDF C#) Tj ET\n" +
        "endstream endobj\n" +
        "startxref\n0\n%%EOF\n");

    [Fact]
    public void OpenRenderExtractAndSearchPdf()
    {
        using var ctx = new Context();
        using var doc = Document.OpenBytes(SamplePdf, "sample.pdf", context: ctx);

        Assert.Equal(DocumentFormat.Pdf, doc.Format);
        Assert.Equal(1, doc.PageCount);
        Assert.False(doc.NeedsPassword);

        int visited = 0;
        foreach (var page in doc)
        {
            using (page)
            {
                visited++;
                Assert.Equal(200f, page.Bounds.Width, 1);
                Assert.Equal(100f, page.Bounds.Height, 1);

                using var pix = page.Render(72f);
                Assert.Equal(200, pix.Width);
                Assert.Equal(100, pix.Height);
                Assert.True(pix.Samples.Length >= 200 * 100 * 3);

                byte[] png = pix.ToPng();
                Assert.True(png.Length > 8);
                Assert.Equal(0x89, png[0]);
                Assert.Equal((byte)'P', png[1]);

                using var textPage = page.ExtractText();
                Assert.Contains("Hello", textPage.ToString());
                var hits = page.Search("RuPDF");
                Assert.NotEmpty(hits);
            }
        }
        Assert.Equal(1, visited);
    }

    [Fact]
    public void StoryAndDocumentWriterProduceValidPdf()
    {
        using var story = new Story("<h1>Quarterly Report</h1><p>Pure Rust backend.</p>");
        story.AppendElement("p", "Second line.", "color", "#224488");
        byte[] pdfBytes = story.WritePdfBytes(new Rect(0, 0, 595, 842), new Rect(36, 36, 559, 806));
        Assert.True(pdfBytes.Length > 64);

        using var doc = Document.OpenBytes(pdfBytes, "story.pdf");
        using var report = doc.ValidatePdf();
        Assert.True(report.IsValid);

        using var comparison = doc.Compare(doc, mode: 2, dpi: 72f);
        Assert.True(comparison.IsEqual);
        Assert.Equal(0, comparison.DifferingPageCount);
    }

    [Fact]
    public void PdfEditingAnnotationsFormsAndUndoRedo()
    {
        using var pdf = new PdfDocument();
        pdf.InsertBlankPage(0, 595, 842);
        Assert.Equal(1, pdf.PageCount);

        using var annot = pdf.CreateAnnotation(0, "Text", new Rect(20, 20, 60, 60), "Review note", "Bob");
        Assert.Equal("Review note", annot.Contents);
        Assert.Equal("Bob", annot.Author);
        pdf.SetAnnotationContents(annot, "Updated note");
        Assert.Equal("Updated note", annot.Contents);

        using var field = pdf.CreateWidget(0, "invoice.total", "text", new Rect(20, 100, 180, 124));
        pdf.SetWidgetValue(field, "420.00");
        Assert.Equal("420.00", field.Value);

        Assert.True(pdf.CanUndo);
        Assert.True(pdf.Undo());
        Assert.True(pdf.CanRedo);
        Assert.True(pdf.Redo());

        string xfdf = pdf.ExportXfdf();
        Assert.Contains("<field name=\"invoice\">", xfdf);
        Assert.Contains("<field name=\"total\">", xfdf);
        Assert.Contains("420.00", xfdf);

        using var sigs = pdf.VerifySignatures();
        Assert.Equal(0, sigs.Count);
    }

    [Fact]
    public void BarcodeOcrColorSpaceAndCancelToken()
    {
        using var qr = Barcode.Encode("qrcode", "RUPDF-NET8-QR");
        using var pix = qr.ToPixmap(4);
        var decoded = Barcode.Decode(pix);
        Assert.NotEmpty(decoded);
        Assert.Equal("RUPDF-NET8-QR", decoded[0].Text);

        using var gray = ColorSpace.DeviceGray();
        Assert.Equal(1, gray.Components);
        using var grayPix = pix.Convert(gray);
        Assert.Equal(1, grayPix.Channels);

        using var ocr = OcrEngine.BuiltinLatin();
        Assert.Contains("rupdf", ocr.Name);

        using var token = new CancelToken();
        token.Cancel();
        Assert.True(token.IsCancelled);
        var ex = Assert.Throws<RuPdfException>(() =>
            Document.OpenBytes(SamplePdf, "cancelled.pdf", new OpenOptions { Cancel = token }));
        Assert.Equal(ErrorCode.Cancelled, ex.Code);
    }
}
