// Creates test files with `mutool run make.js FOLDER`: long documents, and every annotation type.

var folder = scriptArgs[0]

function newDocument(pageCount) {
	var doc = new PDFDocument()
	var font = doc.addSimpleFont(new Font("Helvetica"))
	var resources = doc.addObject({ Font: { F1: font } })
	for (var i = 1; i <= pageCount; ++i) {
		var text = "BT /F1 24 Tf 72 740 Td (Page " + i + " of " + pageCount + ") Tj /F1 11 Tf 0 -36 Td 14 TL\n"
		for (var line = 1; line <= 40; ++line)
			text += "(Line " + line + ": the quick brown fox jumps over the lazy dog, " + i * line + " times.) '\n"
		text += "ET 0.2 0.4 0.8 rg 72 60 " + (i % 40) * 10 + " 20 re f"
		doc.insertPage(-1, doc.addPage([0, 0, 595, 842], 0, resources, text))
	}
	return doc
}

newDocument(100).save(folder + "/hundred.pdf", "compress")
newDocument(1000).save(folder + "/thousand.pdf", "compress")

// Not every type can be created this way, and not every type has every property.
var types = [
	"Text", "Link", "FreeText", "Line", "Square", "Circle", "Polygon", "PolyLine", "Highlight",
	"Underline", "Squiggly", "StrikeOut", "Redact", "Stamp", "Caret", "Ink", "Popup",
	"FileAttachment", "Sound", "Movie", "RichMedia", "Widget", "Screen", "PrinterMark", "TrapNet",
	"Watermark", "3D", "Projection"
]

function attempt(change) {
	try {
		change()
	} catch (error) {
		// The type does not have this property.
	}
}

var doc = newDocument(types.length)
var missing = []
types.forEach(function (type, index) {
	var page = doc.loadPage(index)
	var annot
	try {
		annot = page.createAnnotation(type)
	} catch (error) {
		missing.push(type)
		return
	}
	attempt(function () { annot.setRect([100, 200, 300, 280]) })
	attempt(function () { annot.setContents("A " + type + " annotation") })
	attempt(function () { annot.setAuthor("RuPDF") })
	attempt(function () { annot.setColor([0.9, 0.3, 0.1]) })
	attempt(function () { annot.setInteriorColor([1, 0.9, 0.5]) })
	attempt(function () { annot.setBorderWidth(3) })
	attempt(function () { annot.setOpacity(0.7) })
	attempt(function () { annot.setLine([100, 200], [300, 280]) })
	attempt(function () { annot.setLineEndingStyles("OpenArrow", "Diamond") })
	attempt(function () { annot.setVertices([[100, 200], [300, 220], [200, 280]]) })
	attempt(function () { annot.setInkList([[[100, 200], [180, 280], [300, 210]]]) })
	attempt(function () { annot.setQuadPoints([[100, 200, 300, 200, 100, 220, 300, 220]]) })
	attempt(function () { annot.setDefaultAppearance("Helv", 12, [0, 0, 0.6]) })
	attempt(function () { annot.setCreationDate(new Date(0)) })
	attempt(function () { annot.setModificationDate(new Date(0)) })
	annot.update()
})
doc.save(folder + "/annotations.pdf", "compress")
if (missing.length > 0)
	print("mutool run cannot create these annotation types: " + missing.join(", "))
