// Checks a few names and results of the `run` command's own functions.
print(JSON.stringify(Matrix.concat(Matrix.scale(2, 3), Matrix.translate(10, 20))))
print(JSON.stringify(Rect.transform([0, 0, 10, 20], Matrix.rotate(90))))
var doc = new PDFDocument()
print(doc.countPages(), doc.isPDF())
