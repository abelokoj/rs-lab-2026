//! Recognizing document formats.

/// How much of a text or XML file is searched for its first element.
const TEXT_HEAD: usize = 64 * 1024;

/// A PDF header may follow this much foreign data.
const PDF_HEADER_RANGE: usize = 1024;

/// How much of a ZIP file without a usable directory is searched for file names.
const ZIP_SCAN: usize = 1024 * 1024;

/// Enough names to recognize any ZIP-based format.
const MAX_ZIP_NAMES: usize = 4096;

/// Longer names in a ZIP file are skipped.
const MAX_ZIP_NAME_LENGTH: usize = 1024;

/// The kinds of documents `RuPDF` can tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DocumentFormat {
    /// Portable Document Format (`PDF 1.0` through `PDF 2.0`).
    Pdf,
    /// Electronic Publication archive (`EPUB 2` / `EPUB 3`).
    Epub,
    /// Scalable Vector Graphics (`SVG`).
    Svg,
    /// HTML document.
    Html,
    /// HTML written as XML.
    Xhtml,
    /// `OpenXML` Paper Specification (`XPS` / `OpenXPS`).
    Xps,
    /// Comic book: a ZIP, TAR, RAR, or 7z archive of page images (`CBZ`, `CBT`, `CBR`, `CB7`).
    Cbz,
    /// A single image file; TIFF and some others can hold several pages.
    Image,
    /// `FictionBook` 2 e-book.
    Fb2,
    /// Markdown text.
    Markdown,
    /// Mobipocket or Kindle e-book (`MOBI`, `AZW`, `AZW3`).
    Mobi,
    /// Plain text.
    Text,
    /// Microsoft Word document.
    Docx,
    /// Microsoft Excel workbook.
    Xlsx,
    /// Microsoft `PowerPoint` presentation.
    Pptx,
    /// Hancom Office document.
    Hwpx,
    /// `OpenDocument` text.
    Odt,
    /// `OpenDocument` spreadsheet.
    Ods,
    /// `OpenDocument` presentation.
    Odp,
    /// `DjVu` scanned document (`AT&TFORM` container).
    DjVu,
    /// Open Fixed-layout Document (`OFD`, `GB/T 33190`).
    Ofd,
    /// Microsoft Compiled HTML Help (`CHM` / `ITSF`).
    Chm,
    /// Rich Text Format (`RTF`).
    Rtf,
    /// Internet Message Format email (`EML`, `RFC 5322`).
    Eml,
    /// Legacy binary Microsoft Word document (`.doc`, `CFB`).
    Doc,
    /// Legacy binary Microsoft Excel workbook (`.xls`, `CFB` / `BIFF8`).
    Xls,
    /// Legacy binary Microsoft `PowerPoint` presentation (`.ppt`, `CFB`).
    Ppt,
    /// Gzip data around another document.
    Gzip,
}

impl DocumentFormat {
    /// Recognizes a document by its content, then by a hint, such as a file extension.
    ///
    /// The hint can be anything [`DocumentFormat::from_hint`] understands. It decides when the
    /// content is damaged or has no mark of its own, as with Markdown. Without a usable hint,
    /// readable text counts as [`DocumentFormat::Text`]. Pass the whole file if possible: the
    /// directory of a ZIP file is at its end.
    #[must_use]
    pub fn detect(bytes: &[u8], extension_hint: Option<&str>) -> Option<Self> {
        let hint = extension_hint.and_then(Self::from_hint);
        let hinted_text = hint.is_some_and(Self::is_text);
        if let Some(format) = detect_signature(bytes) {
            return Some(format);
        }
        if is_pnm(bytes) && !hinted_text {
            return Some(Self::Image);
        }
        if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
            return detect_zip(bytes).or(hint);
        }
        let head = bytes.get(..PDF_HEADER_RANGE).unwrap_or(bytes);
        if find(head, b"%PDF-").is_some() && !hinted_text {
            return Some(Self::Pdf);
        }
        let head = text_head(bytes);
        detect_markup(&head)
            .or(hint)
            .or_else(|| looks_like_html_fragment(&head).then_some(Self::Html))
            .or_else(|| looks_like_text(&head).then_some(Self::Text))
    }

    /// Finds the format that a file extension, file name, or MIME type stands for.
    ///
    /// # Examples
    ///
    /// ```
    /// use rupdf_core::DocumentFormat;
    ///
    /// for hint in ["epub", ".EPUB", "books/novel.epub", "application/epub+zip"] {
    ///     assert_eq!(DocumentFormat::from_hint(hint), Some(DocumentFormat::Epub));
    /// }
    /// ```
    #[must_use]
    pub fn from_hint(hint: &str) -> Option<Self> {
        let hint = hint.trim().to_ascii_lowercase();
        // A MIME type can have parameters, as in `text/html; charset=utf-8`.
        let mime = hint.split(';').next().unwrap_or_default().trim_end();
        from_mime_type(mime).or_else(|| from_extension(hint.rsplit('.').next().unwrap_or_default()))
    }

    const fn is_text(self) -> bool {
        matches!(
            self,
            Self::Svg | Self::Html | Self::Xhtml | Self::Fb2 | Self::Markdown | Self::Text
        )
    }
}

fn from_mime_type(mime: &str) -> Option<DocumentFormat> {
    if let Some(kind) = mime.strip_prefix("application/vnd.openxmlformats-officedocument.") {
        return match kind.split('.').next()? {
            "wordprocessingml" => Some(DocumentFormat::Docx),
            "spreadsheetml" => Some(DocumentFormat::Xlsx),
            "presentationml" => Some(DocumentFormat::Pptx),
            _ => None,
        };
    }
    if let Some(kind) = mime.strip_prefix("application/vnd.oasis.opendocument.") {
        return match kind {
            "text" | "text-template" | "text-master" => Some(DocumentFormat::Odt),
            "spreadsheet" | "spreadsheet-template" => Some(DocumentFormat::Ods),
            "presentation" | "presentation-template" => Some(DocumentFormat::Odp),
            _ => None,
        };
    }
    match mime {
        "application/pdf" | "application/x-pdf" => Some(DocumentFormat::Pdf),
        "application/epub+zip" => Some(DocumentFormat::Epub),
        "image/svg+xml" | "image/svg" => Some(DocumentFormat::Svg),
        "text/html" => Some(DocumentFormat::Html),
        "application/xhtml+xml" => Some(DocumentFormat::Xhtml),
        "application/oxps" | "application/vnd.ms-xpsdocument" => Some(DocumentFormat::Xps),
        "application/vnd.comicbook+zip"
        | "application/vnd.comicbook-rar"
        | "application/vnd.ms-cab-compressed"
        | "application/x-cbz"
        | "application/x-cbt"
        | "application/x-cbr"
        | "application/x-cb7" => Some(DocumentFormat::Cbz),
        "application/x-fictionbook+xml"
        | "application/x-fictionbook"
        | "text/fb2+xml"
        | "text/xml+fictionbook" => Some(DocumentFormat::Fb2),
        "text/markdown" | "text/x-markdown" => Some(DocumentFormat::Markdown),
        "application/x-mobipocket-ebook"
        | "application/vnd.amazon.ebook"
        | "application/vnd.amazon.mobi8-ebook"
        | "application/x-mobi8-ebook" => Some(DocumentFormat::Mobi),
        "text/plain" => Some(DocumentFormat::Text),
        "application/hwp+zip" | "application/haansofthwpx" | "application/vnd.hancom.hwpx" => {
            Some(DocumentFormat::Hwpx)
        }
        "image/vnd.djvu" | "image/x-djvu" => Some(DocumentFormat::DjVu),
        "application/ofd" | "application/vnd.ofd" => Some(DocumentFormat::Ofd),
        "application/vnd.ms-htmlhelp" | "application/x-chm" => Some(DocumentFormat::Chm),
        "application/rtf" | "text/rtf" => Some(DocumentFormat::Rtf),
        "message/rfc822" => Some(DocumentFormat::Eml),
        "application/msword" => Some(DocumentFormat::Doc),
        "application/vnd.ms-excel" => Some(DocumentFormat::Xls),
        "application/vnd.ms-powerpoint" => Some(DocumentFormat::Ppt),
        "application/gzip" | "application/x-gzip" => Some(DocumentFormat::Gzip),
        _ => mime.starts_with("image/").then_some(DocumentFormat::Image),
    }
}

fn from_extension(extension: &str) -> Option<DocumentFormat> {
    Some(match extension {
        "pdf" => DocumentFormat::Pdf,
        "epub" => DocumentFormat::Epub,
        "svg" => DocumentFormat::Svg,
        "html" | "htm" => DocumentFormat::Html,
        "xhtml" | "xht" => DocumentFormat::Xhtml,
        "xps" | "oxps" => DocumentFormat::Xps,
        "cbz" | "cbt" | "cbr" | "cb7" | "zip" | "tar" | "rar" | "7z" | "cab" => DocumentFormat::Cbz,
        "fb2" => DocumentFormat::Fb2,
        "md" | "markdown" | "mkd" | "mdown" => DocumentFormat::Markdown,
        "mobi" | "azw" | "azw3" | "prc" | "pdb" => DocumentFormat::Mobi,
        "txt" | "text" | "log" => DocumentFormat::Text,
        "docx" | "docm" | "dotx" | "dotm" => DocumentFormat::Docx,
        "xlsx" | "xlsm" | "xltx" | "xltm" => DocumentFormat::Xlsx,
        "pptx" | "pptm" | "ppsx" | "ppsm" | "potx" | "potm" => DocumentFormat::Pptx,
        "hwpx" => DocumentFormat::Hwpx,
        "odt" | "ott" => DocumentFormat::Odt,
        "ods" | "ots" => DocumentFormat::Ods,
        "odp" | "otp" => DocumentFormat::Odp,
        "djvu" | "djv" => DocumentFormat::DjVu,
        "ofd" => DocumentFormat::Ofd,
        "chm" => DocumentFormat::Chm,
        "rtf" => DocumentFormat::Rtf,
        "eml" => DocumentFormat::Eml,
        "doc" => DocumentFormat::Doc,
        "xls" => DocumentFormat::Xls,
        "ppt" => DocumentFormat::Ppt,
        "gz" | "gzip" | "svgz" | "tgz" => DocumentFormat::Gzip,
        _ if is_image_extension(extension) => DocumentFormat::Image,
        _ => return None,
    })
}

fn is_image_extension(extension: &str) -> bool {
    matches!(
        extension,
        "avif"
            | "bmp"
            | "dib"
            | "gif"
            | "hdp"
            | "j2c"
            | "j2k"
            | "jb2"
            | "jbig2"
            | "jfif"
            | "jp2"
            | "jpc"
            | "jpe"
            | "jpeg"
            | "jpf"
            | "jpg"
            | "jpx"
            | "jxl"
            | "jxr"
            | "pam"
            | "pbm"
            | "pfm"
            | "pgm"
            | "pkm"
            | "png"
            | "pnm"
            | "ppm"
            | "psb"
            | "psd"
            | "tif"
            | "tiff"
            | "wdp"
            | "webp"
    )
}

/// Recognizes the formats that have fixed bytes at a fixed place.
fn detect_signature(bytes: &[u8]) -> Option<DocumentFormat> {
    const IMAGES: [&[u8]; 17] = [
        b"\x89PNG\r\n\x1A\n",
        b"\xFF\xD8\xFF",
        b"GIF87a",
        b"GIF89a",
        b"II*\0",
        b"MM\0*",
        // BigTIFF.
        b"II+\0",
        b"MM\0+",
        // JPEG XR.
        b"II\xBC\x01",
        b"8BPS\0",
        b"\x97JB2\r\n\x1A\n",
        // JPEG 2000: file and bare codestream.
        b"\0\0\0\x0CjP  \r\n\x87\n",
        b"\xFF\x4F\xFF\x51",
        // JPEG XL: file and bare codestream.
        b"\0\0\0\x0CJXL \r\n\x87\n",
        b"\xFF\x0A",
        // Early JPEG XR.
        b"II\xBC\0",
        b"\0\0\0\x0CjP\x1A\x1A\r\n\x87\n",
    ];
    if bytes.starts_with(b"%PDF-") {
        return Some(DocumentFormat::Pdf);
    }
    if bytes.starts_with(b"AT&TFORM") {
        return Some(DocumentFormat::DjVu);
    }
    if bytes.starts_with(b"ITSF") {
        return Some(DocumentFormat::Chm);
    }
    if bytes.trim_ascii_start().starts_with(b"{\\rtf") {
        return Some(DocumentFormat::Rtf);
    }
    if IMAGES.iter().any(|signature| bytes.starts_with(signature))
        || is_webp(bytes)
        || is_bmp(bytes)
        || is_avif_signature(bytes)
    {
        return Some(DocumentFormat::Image);
    }
    if bytes.starts_with(b"\x1F\x8B") {
        return Some(DocumentFormat::Gzip);
    }
    let is_tar = bytes.get(257..262).is_some_and(|tag| tag == b"ustar");
    if is_tar
        || bytes.starts_with(b"Rar!\x1A\x07")
        || bytes.starts_with(b"7z\xBC\xAF\x27\x1C")
        || bytes.starts_with(b"MSCF\0\0\0\0")
    {
        return Some(DocumentFormat::Cbz);
    }
    // The type and creator of a Palm database.
    match bytes.get(60..68) {
        Some(b"BOOKMOBI" | b"TEXtREAd") => Some(DocumentFormat::Mobi),
        _ => None,
    }
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12).is_some_and(|tag| tag == b"WEBP")
}

fn is_avif_signature(bytes: &[u8]) -> bool {
    let Some(size_bytes) = bytes.get(0..4) else {
        return false;
    };
    if bytes.get(4..8) != Some(b"ftyp") {
        return false;
    }
    let box_size =
        u32::from_be_bytes([size_bytes[0], size_bytes[1], size_bytes[2], size_bytes[3]]) as usize;
    let end = box_size.clamp(16, bytes.len().min(64));
    let Some(major) = bytes.get(8..12) else {
        return false;
    };
    if major == b"avif" || major == b"avis" {
        return true;
    }
    if major == b"mif1" || major == b"msf1" {
        let compat = bytes.get(16..end).unwrap_or_default();
        return compat
            .as_chunks::<4>()
            .0
            .iter()
            .any(|b| b == b"avif" || b == b"avis");
    }
    false
}

/// Two letters are a weak signature, so this also checks the size of the second header.
fn is_bmp(bytes: &[u8]) -> bool {
    // OS/2 bitmap arrays put a 14-byte header in front.
    let bitmap = match bytes {
        [b'B', b'A', ..] => bytes.get(14..).unwrap_or_default(),
        _ => bytes,
    };
    bitmap.starts_with(b"BM")
        && matches!(bitmap.get(14..18), Some([size, 0, 0, 0]) if (12..=124).contains(size))
}

/// Netpbm files: `P1` to `P7`, or `PF` and `Pf` for floats, then a size or comment.
fn is_pnm(bytes: &[u8]) -> bool {
    let [b'P', kind, separator, next, ..] = bytes else {
        return false;
    };
    let is_size = next.is_ascii_digit() || next.is_ascii_whitespace() || *next == b'#';
    separator.is_ascii_whitespace()
        && match kind {
            b'1'..=b'6' | b'F' | b'f' => is_size,
            b'7' => is_size || next.is_ascii_uppercase(),
            _ => false,
        }
}

fn detect_zip(bytes: &[u8]) -> Option<DocumentFormat> {
    // EPUB, OpenDocument, and HWPX store their MIME type, uncompressed, as the first file.
    let first_name = zip_name(bytes, 26, 30).unwrap_or_default();
    if first_name == b"mimetype" {
        let extra = little_endian_u16(bytes, 28).unwrap_or(0);
        let start = 30 + first_name.len() + extra;
        let size = little_endian_u16(bytes, 18).unwrap_or(0);
        let content = bytes.get(start..start + size).unwrap_or_default();
        if let Some(format) = std::str::from_utf8(content)
            .ok()
            .and_then(|mime| from_mime_type(mime.trim()))
        {
            return Some(format);
        }
    }

    let names = zip_names(bytes);
    // HWPX also has the container file of EPUB, so it comes first.
    if any(&names, |name| name == "contents/content.hpf") {
        Some(DocumentFormat::Hwpx)
    } else if any(&names, |name| name == "meta-inf/container.xml") {
        Some(DocumentFormat::Epub)
    } else if any(&names, |name| name.starts_with("word/")) {
        Some(DocumentFormat::Docx)
    } else if any(&names, |name| name.starts_with("xl/")) {
        Some(DocumentFormat::Xlsx)
    } else if any(&names, |name| name.starts_with("ppt/")) {
        Some(DocumentFormat::Pptx)
    } else if any(&names, |name| name == "ofd.xml") {
        Some(DocumentFormat::Ofd)
    } else if any(&names, |name| {
        name.ends_with(".fdseq") || name.ends_with(".fpage")
    }) {
        Some(DocumentFormat::Xps)
    } else if any(&names, |name| name == "meta-inf/manifest.xml") {
        // OpenDocument without its type; the hint knows more.
        None
    } else if any(&names, |name| {
        name.rsplit_once('.')
            .is_some_and(|(_, extension)| is_image_extension(extension))
    }) {
        Some(DocumentFormat::Cbz)
    } else {
        None
    }
}

fn any(names: &[String], test: impl Fn(&str) -> bool) -> bool {
    names.iter().any(|name| test(name))
}

/// Names in a ZIP file, in lower case with forward slashes.
fn zip_names(bytes: &[u8]) -> Vec<String> {
    let clean = |name: &[u8]| {
        String::from_utf8_lossy(name)
            .to_ascii_lowercase()
            .replace('\\', "/")
    };
    let mut names = Vec::new();
    let mut position = zip_directory(bytes).unwrap_or(bytes.len());
    while names.len() < MAX_ZIP_NAMES {
        let Some(entry) = bytes
            .get(position..)
            .filter(|e| e.starts_with(b"PK\x01\x02"))
        else {
            break;
        };
        let lengths = [28, 30, 32].map(|offset| little_endian_u16(entry, offset).unwrap_or(0));
        if let Some(name) = zip_name(entry, 28, 46) {
            names.push(clean(name));
        }
        position += 46 + lengths.iter().sum::<usize>();
    }
    if names.is_empty() {
        // Cut short or damaged: look for the header in front of each file.
        let mut rest = bytes.get(..ZIP_SCAN).unwrap_or(bytes);
        while let Some(at) = find(rest, b"PK\x03\x04") {
            if names.len() >= MAX_ZIP_NAMES {
                break;
            }
            if let Some(name) = zip_name(&rest[at..], 26, 30) {
                names.push(clean(name));
            }
            rest = &rest[at + 4..];
        }
    }
    names
}

/// Finds the central directory through the record that ends every ZIP file.
fn zip_directory(bytes: &[u8]) -> Option<usize> {
    // The record has 22 bytes, then a comment of up to 65,535.
    let tail_start = bytes.len().saturating_sub(22 + 0xFFFF);
    let tail = bytes.get(tail_start..)?;
    let end = tail_start + tail.windows(4).rposition(|w| w == b"PK\x05\x06")?;
    // Counting back from the end also works when foreign data precedes the archive.
    let size = bytes.get(end + 12..end + 16)?;
    let size = u32::from_le_bytes(size.try_into().ok()?);
    end.checked_sub(usize::try_from(size).ok()?)
}

fn zip_name(header: &[u8], length_at: usize, name_at: usize) -> Option<&[u8]> {
    let length = little_endian_u16(header, length_at)?;
    if length > MAX_ZIP_NAME_LENGTH {
        return None;
    }
    header.get(name_at..name_at + length)
}

fn little_endian_u16(bytes: &[u8], offset: usize) -> Option<usize> {
    match bytes.get(offset..offset + 2)? {
        [low, high] => Some(usize::from(u16::from_le_bytes([*low, *high]))),
        _ => None,
    }
}

/// The start of a text file as bytes that are ASCII wherever the text is.
fn text_head(bytes: &[u8]) -> Vec<u8> {
    let head = bytes.get(..TEXT_HEAD).unwrap_or(bytes);
    // UTF-16 is known by its byte order mark, or by an opening bracket with half of it empty.
    let decode: fn([u8; 2]) -> u16 = match head {
        [0xFF, 0xFE, ..] | [b'<', 0, ..] => u16::from_le_bytes,
        [0xFE, 0xFF, ..] | [0, b'<', ..] => u16::from_be_bytes,
        _ => return head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head).to_vec(),
    };
    let text = head.as_chunks::<2>().0.iter().copied().map(decode);
    char::decode_utf16(text)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .filter(|&c| c != '\u{FEFF}')
        .collect::<String>()
        .into_bytes()
}

/// Recognizes XML and HTML by the document type or the first element.
fn detect_markup(head: &[u8]) -> Option<DocumentFormat> {
    let mut rest = head.trim_ascii_start();
    let mut is_xml = false;
    loop {
        if let Some(after) = rest.strip_prefix(b"<!--") {
            rest = after.get(find(after, b"-->")? + 3..)?;
        } else if let Some(after) = rest.strip_prefix(b"<?") {
            is_xml |= after.starts_with(b"xml");
            rest = after.get(find(after, b"?>")? + 2..)?;
        } else if starts_with_ignoring_case(rest, b"<!doctype") {
            let (declaration, after) = split_doctype(rest)?;
            let name = declaration
                .get(b"<!doctype".len()..)
                .unwrap_or_default()
                .trim_ascii_start();
            if starts_with_ignoring_case(name, b"html") {
                let is_xhtml = is_xml || find(declaration, b"XHTML").is_some();
                return Some(if is_xhtml {
                    DocumentFormat::Xhtml
                } else {
                    DocumentFormat::Html
                });
            }
            rest = after;
        } else {
            break;
        }
        rest = rest.trim_ascii_start();
    }

    let tag = rest.strip_prefix(b"<")?;
    let name_end = tag
        .iter()
        .position(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        .unwrap_or(tag.len());
    let name = tag.get(..name_end)?;
    // Skip a namespace prefix, as in `svg:svg`.
    let local_name = name.rsplit(|&b| b == b':').next()?;
    if local_name == b"svg" {
        Some(DocumentFormat::Svg)
    } else if local_name == b"FictionBook" {
        Some(DocumentFormat::Fb2)
    } else if local_name.eq_ignore_ascii_case(b"html") {
        let tag_end = find(tag, b">").unwrap_or(tag.len());
        let attributes = tag.get(..tag_end)?;
        if is_xml || find(attributes, b"http://www.w3.org/1999/xhtml").is_some() {
            Some(DocumentFormat::Xhtml)
        } else {
            Some(DocumentFormat::Html)
        }
    } else {
        None
    }
}

/// Splits after a document type declaration, whose `[...]` part can contain `>`.
fn split_doctype(text: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut depth = 0_u32;
    for (index, byte) in text.iter().enumerate() {
        match byte {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b'>' if depth == 0 => return Some(text.split_at(index + 1)),
            _ => {}
        }
    }
    None
}

/// Accepts HTML that starts without its outer element, which browsers accept too.
fn looks_like_html_fragment(head: &[u8]) -> bool {
    const TAGS: [&[u8]; 14] = [
        b"head", b"body", b"title", b"meta", b"link", b"style", b"script", b"div", b"table", b"p",
        b"h1", b"h2", b"h3", b"center",
    ];
    let Some(tag) = head.trim_ascii_start().strip_prefix(b"<") else {
        return false;
    };
    TAGS.iter().any(|name| {
        starts_with_ignoring_case(tag, name)
            && tag
                .get(name.len())
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
    })
}

/// Accepts UTF-8 without control characters, even if the head ends inside a character.
fn looks_like_text(head: &[u8]) -> bool {
    let is_utf8 = match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    };
    is_utf8
        && !head.trim_ascii().is_empty()
        && !head
            .iter()
            .any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C | 0x1B))
}

fn starts_with_ignoring_case(text: &[u8], prefix: &[u8]) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(bytes: &[u8]) -> Option<DocumentFormat> {
        DocumentFormat::detect(bytes, None)
    }

    /// Builds a ZIP file of stored entries, with zero checksums.
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, content) in files {
            let name_length = (name.len() as u16).to_le_bytes();
            let size = (content.len() as u32).to_le_bytes();
            directory.extend_from_slice(b"PK\x01\x02");
            directory.extend_from_slice(&[0; 16]);
            directory.extend_from_slice(&size);
            directory.extend_from_slice(&size);
            directory.extend_from_slice(&name_length);
            directory.extend_from_slice(&[0; 16]);
            directory.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[0; 14]);
            out.extend_from_slice(&size);
            out.extend_from_slice(&size);
            out.extend_from_slice(&name_length);
            out.extend_from_slice(&[0; 2]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(content);
        }
        let directory_size = (directory.len() as u32).to_le_bytes();
        out.extend_from_slice(&directory);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&directory_size);
        out.extend_from_slice(&[0; 6]);
        out
    }

    #[test]
    fn format_detection_recognizes_pdf_and_svg() {
        assert_eq!(detect(b"%PDF-1.7\n1 0 obj"), Some(DocumentFormat::Pdf));
        assert_eq!(
            detect(b"  <svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            Some(DocumentFormat::Svg)
        );
        assert_eq!(
            detect(b"\0junk\0before\n%PDF-1.4"),
            Some(DocumentFormat::Pdf)
        );
        assert_eq!(
            DocumentFormat::detect(b"The header is %PDF-1.4.", Some("txt")),
            Some(DocumentFormat::Text)
        );
    }

    #[test]
    fn zip_formats_are_told_apart_by_content() {
        type ZipEntry = (&'static str, &'static [u8]);
        type ZipCase = (&'static [ZipEntry], DocumentFormat);
        let cases: [ZipCase; 11] = [
            (
                &[("mimetype", b"application/epub+zip")],
                DocumentFormat::Epub,
            ),
            (
                &[("a.txt", b""), ("META-INF/container.xml", b"")],
                DocumentFormat::Epub,
            ),
            (
                &[("mimetype", b"application/vnd.oasis.opendocument.text")],
                DocumentFormat::Odt,
            ),
            (
                &[(
                    "mimetype",
                    b"application/vnd.oasis.opendocument.spreadsheet",
                )],
                DocumentFormat::Ods,
            ),
            (
                &[(
                    "mimetype",
                    b"application/vnd.oasis.opendocument.presentation",
                )],
                DocumentFormat::Odp,
            ),
            (
                &[("mimetype", b"application/hwp+zip")],
                DocumentFormat::Hwpx,
            ),
            (
                &[("[Content_Types].xml", b""), ("word/document.xml", b"")],
                DocumentFormat::Docx,
            ),
            (&[("xl/workbook.xml", b"")], DocumentFormat::Xlsx),
            (&[("ppt/presentation.xml", b"")], DocumentFormat::Pptx),
            (&[("Documents/1/Pages/1.fpage", b"")], DocumentFormat::Xps),
            (&[("Chapter 1/Page 01.JPG", b"")], DocumentFormat::Cbz),
        ];
        for (files, want) in cases {
            let file = zip(files);
            assert_eq!(
                DocumentFormat::detect(&file, Some("bin")),
                Some(want),
                "{files:?}"
            );
            // Without the directory at the end, the headers inside must do.
            let cut = &file[..file.len() - 40];
            assert_eq!(detect(cut), Some(want), "cut {files:?}");
        }
        let unknown = zip(&[("readme", b"")]);
        assert_eq!(detect(&unknown), None);
        assert_eq!(
            DocumentFormat::detect(&unknown, Some("odt")),
            Some(DocumentFormat::Odt)
        );
    }

    #[test]
    fn markup_is_recognized_after_its_prolog() {
        let cases: [(&[u8], DocumentFormat); 9] = [
            (b"<!DOCTYPE html><p>", DocumentFormat::Html),
            (b"<HTML>", DocumentFormat::Html),
            (
                b"<?xml version='1.0'?><!DOCTYPE html PUBLIC 'x'><html/>",
                DocumentFormat::Xhtml,
            ),
            (
                b"<html xmlns=\"http://www.w3.org/1999/xhtml\">",
                DocumentFormat::Xhtml,
            ),
            (
                b"\xEF\xBB\xBF<?xml version='1.0'?><!-- <html> --><FictionBook>",
                DocumentFormat::Fb2,
            ),
            (
                b"<!DOCTYPE svg [<!ENTITY a 'b'>]><svg:svg>",
                DocumentFormat::Svg,
            ),
            (b"<html><body><svg>", DocumentFormat::Html),
            (b"<p>Hello", DocumentFormat::Html),
            (b"<\0s\0v\0g\0>\0", DocumentFormat::Svg),
        ];
        for (text, want) in cases {
            assert_eq!(
                detect(text),
                Some(want),
                "{:?}",
                String::from_utf8_lossy(text)
            );
        }
    }

    #[test]
    fn images_and_binary_books_are_recognized() {
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&[0; 12]);
        bmp.extend_from_slice(&[40, 0, 0, 0]);
        let mut mobi = vec![b'x'; 60];
        mobi.extend_from_slice(b"BOOKMOBI");
        let mut tar = vec![0; 257];
        tar.extend_from_slice(b"ustar\x0000");
        let cases: [(&[u8], DocumentFormat); 9] = [
            (b"\x89PNG\r\n\x1A\n", DocumentFormat::Image),
            (b"RIFF\0\0\0\0WEBPVP8 ", DocumentFormat::Image),
            (b"P6\n1 1\n255\n", DocumentFormat::Image),
            (b"\xFF\x0A\0", DocumentFormat::Image),
            (&bmp, DocumentFormat::Image),
            (&mobi, DocumentFormat::Mobi),
            (&tar, DocumentFormat::Cbz),
            (b"Rar!\x1A\x07\x01\0", DocumentFormat::Cbz),
            (b"\x1F\x8B\x08", DocumentFormat::Gzip),
        ];
        for (bytes, want) in cases {
            assert_eq!(detect(bytes), Some(want), "{want:?}");
        }
    }

    #[test]
    fn text_needs_a_hint_to_be_more_than_text() {
        assert_eq!(detect(b"P1 is urgent"), Some(DocumentFormat::Text));
        assert_eq!(detect(b"BMW and P1 are cars"), Some(DocumentFormat::Text));
        assert_eq!(
            DocumentFormat::detect(b"# Title", Some("md")),
            Some(DocumentFormat::Markdown)
        );
        assert_eq!(
            DocumentFormat::detect(b"<div>centered</div>", Some("README.md")),
            Some(DocumentFormat::Markdown)
        );
        assert_eq!(detect(b"\x01\x02\x03"), None);
        assert_eq!(detect(b""), None);
        assert_eq!(
            DocumentFormat::detect(b"", Some("pdf")),
            Some(DocumentFormat::Pdf)
        );
    }

    #[test]
    fn hints_can_be_names_or_mime_types() {
        let cases = [
            ("PDF", Some(DocumentFormat::Pdf)),
            (".xps", Some(DocumentFormat::Xps)),
            ("C:\\books\\a.b.CBR", Some(DocumentFormat::Cbz)),
            ("text/html; charset=utf-8", Some(DocumentFormat::Html)),
            ("image/webp", Some(DocumentFormat::Image)),
            (
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                Some(DocumentFormat::Docx),
            ),
            ("exe", None),
            ("", None),
        ];
        for (hint, want) in cases {
            assert_eq!(DocumentFormat::from_hint(hint), want, "{hint}");
        }
    }
}
