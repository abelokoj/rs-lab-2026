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
        Assert.Equal("[]", pdf.VerifySignaturesJson());
    }

    [Fact]
    public void FullPdfProtectionAnnotationsFdfLayersAttachmentsInvoiceAndPhotoTools()
    {
        using var pdf = new PdfDocument();
        pdf.InsertBlankPage(0, 300, 200);

        using var annot = pdf.CreateAnnotation(0, "Square", new Rect(10, 10, 90, 60), "Draft", "Alice");
        pdf.SetAnnotationAuthor(annot, "Bob");
        Assert.Equal("Bob", annot.Author);
        pdf.SetAnnotationColor(annot, new float[] { 1f, 0.2f, 0f });
        Assert.Equal(3, annot.Color.Length);
        pdf.SetAnnotationInteriorColor(annot, new float[] { 0.9f, 0.95f, 1f });
        pdf.SetAnnotationOpacity(annot, 0.7f);
        Assert.Equal(0.7f, annot.Opacity, 2);
        pdf.SetAnnotationBorderWidth(annot, 2f);
        Assert.Equal(2f, annot.BorderWidth, 2);
        pdf.SetAnnotationFlags(annot, 4u);
        Assert.Equal(4u, annot.Flags);
        pdf.SetAnnotationRect(annot, new Rect(15, 15, 105, 70));
        pdf.UpdateAnnotation(annot);

        using var field = pdf.CreateWidget(0, "doc.ref", "text", new Rect(20, 120, 200, 146));
        pdf.SetWidgetValue(field, "REF-42");
        string xfdf = pdf.ExportXfdf();
        byte[] fdf = pdf.ExportFdf();
        Assert.NotEmpty(fdf);

        pdf.SetWidgetValue(field, "CHANGED");
        pdf.ImportXfdf(xfdf);
        using (var restored = pdf.FindWidget("doc.ref"))
        {
            Assert.Equal("REF-42", restored.Value);
        }

        pdf.SetWidgetValue(field, "CHANGED-2");
        pdf.ImportFdf(fdf);
        using (var restoredFdf = pdf.FindWidget("doc.ref"))
        {
            Assert.Equal("REF-42", restoredFdf.Value);
        }

        pdf.Bake(annotations: true, forms: true);
        Assert.Equal(0, pdf.GetAnnotationCount(0));
        Assert.Equal(0, pdf.WidgetCount);

        byte[] payload = Encoding.UTF8.GetBytes("portfolio attachment");
        pdf.AddEmbeddedFile("notes.txt", payload, "text/plain", "Test attachment");
        Assert.Equal(1, pdf.EmbeddedFileCount);
        Assert.Equal("notes.txt", pdf.GetEmbeddedFileName(0));
        Assert.Equal(payload, pdf.ExtractEmbeddedFile("notes.txt"));
        pdf.SetCollection("details", "notes.txt");
        pdf.DeleteEmbeddedFile("notes.txt");
        Assert.Equal(0, pdf.EmbeddedFileCount);

        Assert.Null(pdf.ExtractInvoice());
        byte[] invoiceXml = Encoding.UTF8.GetBytes(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>" +
            "<rsm:CrossIndustryInvoice xmlns:rsm=\"urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100\" " +
            "xmlns:ram=\"urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100\">" +
            "<rsm:ExchangedDocument><ram:ID>CS-INV-77</ram:ID></rsm:ExchangedDocument>" +
            "</rsm:CrossIndustryInvoice>");
        pdf.EmbedInvoice(invoiceXml, "factur-x", "EN 16931");
        string? extractedInv = pdf.ExtractInvoice();
        Assert.NotNull(extractedInv);
        Assert.Contains("CS-INV-77", extractedInv);

        pdf.SetOutlineJson("[{\"title\":\"Page One\",\"page\":0,\"open\":true}]");
        pdf.AddOcrLayerJson(0, "[{\"text\":\"CSHARPOCR\",\"rect\":[10,20,120,38]}]");
        using (var snap = pdf.ToDocument())
        {
            Assert.Single(snap.GetOutline());
            Assert.NotEmpty(snap.Search("CSHARPOCR"));
        }

        using var second = new PdfDocument();
        second.InsertBlankPage(0, 200, 200);
        pdf.MergeFrom(second);
        Assert.Equal(2, pdf.PageCount);
        pdf.MovePage(0, 1);
        pdf.Deduplicate();
        pdf.SubsetFonts();
        pdf.RewriteImages(150f, 80);
        pdf.Recolor("gray");
        pdf.Trim("crop");
        pdf.Poster(2, 1);
        Assert.Equal(4, pdf.PageCount);
        Assert.Contains("\"total_objects\":", pdf.AuditJson(5));

        // Redaction verification on SamplePdf
        using var sampleDoc = Document.OpenBytes(SamplePdf, "sample.pdf");
        using var samplePdf = PdfDocument.FromDocument(sampleDoc);
        samplePdf.RedactRects(0, new[] { new Rect(0, 0, 200, 100) }, "REDACTED");
        using (var redactedDoc = samplePdf.ToDocument())
        using (var rPage = redactedDoc.LoadPage(0))
        using (var rText = rPage.ExtractText())
        {
            Assert.DoesNotContain("Hello", rText.ToString());
        }

        // Photo tools: Deskew & Autowarp
        byte[] photoSvg = Encoding.UTF8.GetBytes(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"240\" height=\"160\">" +
            "<rect width=\"240\" height=\"160\" fill=\"#101010\"/>" +
            "<rect x=\"30\" y=\"20\" width=\"180\" height=\"120\" fill=\"#ffffff\"/></svg>");
        using var photoDoc = Document.OpenBytes(photoSvg, "photo.svg");
        using var photoPage = photoDoc.LoadPage(0);
        using var photoPix = photoPage.Render(72f);
        using var deskewed = photoPix.Deskew();
        Assert.True(deskewed.Width > 0);
        using var warped = photoPix.Autowarp();
        Assert.NotNull(warped);
        Assert.True(warped!.Width > 50);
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
