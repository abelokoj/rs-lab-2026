//! The formats that can be written.

use std::path::Path;

use crate::OutputError;

/// A file format for output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OutputFormat {
    /// PDF, which `rupdf-pdf` writes; [`create_writer`](crate::create_writer) refuses it.
    Pdf,
    /// PNG, one page per file.
    Png,
    /// JPEG, one page per file.
    Jpeg,
    /// JPEG 2000, one page per file.
    Jpeg2000,
    /// TIFF, one page per file.
    Tiff,
    /// Photoshop document, one page per file.
    Psd,
    /// PGM or PPM, whichever fits the color space.
    Pnm,
    /// Gray PNM.
    Pgm,
    /// RGB PNM.
    Ppm,
    /// PAM: any color space, with alpha and spot colors.
    Pam,
    /// Black and white PNM.
    Pbm,
    /// CMYK with one bit per ink.
    Pkm,
    /// PWG Raster.
    Pwg,
    /// Apple Raster.
    Urf,
    /// PCL 5.
    Pcl,
    /// `PCLm`, a subset of PDF that printers read.
    Pclm,
    /// PostScript with each page as an image.
    PostScript,
    /// Comic book archive with an image of each page.
    Cbz,
    /// SVG.
    Svg,
    /// Plain text.
    Text,
    /// Plain text without line breaks, one line per page.
    FlatText,
    /// HTML with every line in its place.
    Html,
    /// XHTML with paragraphs, lists, and tables.
    Xhtml,
    /// Structured text as XML.
    StextXml,
    /// Structured text as JSON.
    StextJson,
    /// Markdown.
    Markdown,
    /// The tables as comma-separated values.
    Csv,
    /// The drawing events as XML.
    Trace,
    /// Word document.
    Docx,
    /// `OpenDocument` text.
    Odt,
    /// Excel workbook of the tables.
    Xlsx,
    /// `OpenDocument` spreadsheet of the tables.
    Ods,
    /// `PowerPoint` presentation with a slide for each page.
    Pptx,
    /// Electronic book.
    Epub,
}

/// What a format is called.
struct Names {
    format: OutputFormat,
    /// The name, then other names and file name extensions.
    names: &'static [&'static str],
    media_type: &'static str,
}

const fn names(
    format: OutputFormat,
    names: &'static [&'static str],
    media_type: &'static str,
) -> Names {
    Names {
        format,
        names,
        media_type,
    }
}

static FORMATS: [Names; 34] = [
    names(OutputFormat::Pdf, &["pdf"], "application/pdf"),
    names(OutputFormat::Png, &["png"], "image/png"),
    names(OutputFormat::Jpeg, &["jpeg", "jpg", "jpe"], "image/jpeg"),
    names(
        OutputFormat::Jpeg2000,
        &["jp2", "jpeg2000", "jpx"],
        "image/jp2",
    ),
    names(OutputFormat::Tiff, &["tiff", "tif"], "image/tiff"),
    names(OutputFormat::Psd, &["psd"], "image/vnd.adobe.photoshop"),
    names(OutputFormat::Pnm, &["pnm"], "image/x-portable-anymap"),
    names(OutputFormat::Pgm, &["pgm"], "image/x-portable-graymap"),
    names(OutputFormat::Ppm, &["ppm"], "image/x-portable-pixmap"),
    names(OutputFormat::Pam, &["pam"], "image/x-portable-arbitrarymap"),
    names(OutputFormat::Pbm, &["pbm"], "image/x-portable-bitmap"),
    names(OutputFormat::Pkm, &["pkm"], "image/x-portable-arbitrarymap"),
    names(OutputFormat::Pwg, &["pwg"], "image/pwg-raster"),
    names(OutputFormat::Urf, &["urf"], "image/urf"),
    names(OutputFormat::Pcl, &["pcl"], "application/vnd.hp-PCL"),
    names(OutputFormat::Pclm, &["pclm"], "application/PCLm"),
    names(
        OutputFormat::PostScript,
        &["ps", "postscript"],
        "application/postscript",
    ),
    names(OutputFormat::Cbz, &["cbz"], "application/vnd.comicbook+zip"),
    names(OutputFormat::Svg, &["svg"], "image/svg+xml"),
    names(OutputFormat::Text, &["text", "txt"], "text/plain"),
    names(
        OutputFormat::FlatText,
        &["flat", "flat-text", "flattext"],
        "text/plain",
    ),
    names(OutputFormat::Html, &["html", "htm"], "text/html"),
    names(OutputFormat::Xhtml, &["xhtml"], "application/xhtml+xml"),
    names(
        OutputFormat::StextXml,
        &["stext", "stext.xml", "xml"],
        "application/xml",
    ),
    names(
        OutputFormat::StextJson,
        &["stext.json", "json"],
        "application/json",
    ),
    names(OutputFormat::Markdown, &["md", "markdown"], "text/markdown"),
    names(OutputFormat::Csv, &["csv"], "text/csv"),
    names(OutputFormat::Trace, &["trace"], "application/xml"),
    names(
        OutputFormat::Docx,
        &["docx"],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    names(
        OutputFormat::Odt,
        &["odt"],
        "application/vnd.oasis.opendocument.text",
    ),
    names(
        OutputFormat::Xlsx,
        &["xlsx"],
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    names(
        OutputFormat::Ods,
        &["ods"],
        "application/vnd.oasis.opendocument.spreadsheet",
    ),
    names(
        OutputFormat::Pptx,
        &["pptx"],
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    names(OutputFormat::Epub, &["epub"], "application/epub+zip"),
];

impl OutputFormat {
    /// Returns every format.
    pub fn all() -> impl Iterator<Item = Self> {
        FORMATS.iter().map(|entry| entry.format)
    }

    /// Finds a format by its name or file name extension, in any case.
    ///
    /// # Errors
    ///
    /// Returns [`OutputError::UnknownFormat`] for other names.
    pub fn from_name(name: &str) -> Result<Self, OutputError> {
        let wanted = name.trim().trim_start_matches('.').to_ascii_lowercase();
        FORMATS
            .iter()
            .find(|entry| entry.names.contains(&wanted.as_str()))
            .map(|entry| entry.format)
            .ok_or_else(|| OutputError::UnknownFormat(name.to_owned()))
    }

    /// Finds the format that a file name asks for.
    ///
    /// # Errors
    ///
    /// Returns [`OutputError::UnknownFormat`] if the extension is missing or unknown.
    ///
    /// # Examples
    ///
    /// ```
    /// use rupdf_output::OutputFormat;
    ///
    /// # fn main() -> Result<(), rupdf_output::OutputError> {
    /// assert_eq!(OutputFormat::from_path("out/page-%d.PNG")?, OutputFormat::Png);
    /// assert!(OutputFormat::from_path("page").is_err());
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, OutputError> {
        let path = path.as_ref();
        let extension = path
            .extension()
            .map(|extension| extension.to_string_lossy());
        match extension {
            Some(extension) => Self::from_name(&extension),
            None => Err(OutputError::UnknownFormat(path.display().to_string())),
        }
    }

    /// Returns the usual name, which is also a file name extension except for structured text.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.entry().names[0]
    }

    /// Returns the media type.
    #[must_use]
    pub fn media_type(self) -> &'static str {
        self.entry().media_type
    }

    fn entry(self) -> &'static Names {
        FORMATS
            .iter()
            .find(|entry| entry.format == self)
            .expect("every format is in the table")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_finds_its_own_format() {
        for entry in &FORMATS {
            for name in entry.names {
                let found = OutputFormat::from_name(name).expect("known name");
                assert_eq!(found, entry.format, "name {name}");
            }
            assert!(!entry.format.media_type().is_empty());
        }
    }

    #[test]
    fn file_names_are_matched_by_extension() {
        let format = |path: &str| OutputFormat::from_path(path).ok();
        assert_eq!(format("a.b/report.DOCX"), Some(OutputFormat::Docx));
        assert_eq!(format("page.stext.json"), Some(OutputFormat::StextJson));
        assert_eq!(format("page.doc"), None);
        assert_eq!(format("png"), None);
    }
}
