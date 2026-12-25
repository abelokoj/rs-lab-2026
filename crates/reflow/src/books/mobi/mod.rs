//! Mobipocket and Kindle books: MOBI, AZW, and AZW3 (KF8).
//!
//! Files that hold a book in both forms are read as KF8, which keeps more of the design.

mod classic;
mod compression;
mod index;
mod kf8;
mod records;
mod tags;

use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::text::{Encoding, decode, detect_encoding};
use rupdf_core::xml::escape_attribute;
use rupdf_display::{MetadataKey, PagedDocument};

use super::PageProgression;
use super::markup::{self, squeeze};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};
use compression::Huffman;
use index::Index;
use records::{Records, Resources, u16_at, u32_at};

/// Stands for "none" where a record number is expected.
const NO_RECORD: u32 = u32::MAX;
/// Points in a CSS pixel.
const PIXEL: f32 = 0.75;
/// Deepest nesting of a table of contents.
const MAX_TOC_DEPTH: usize = 32;

/// Kinds of the extra fields in the header.
mod field {
    pub(super) const AUTHOR: u32 = 100;
    pub(super) const PUBLISHER: u32 = 101;
    pub(super) const DESCRIPTION: u32 = 103;
    pub(super) const SUBJECT: u32 = 105;
    pub(super) const DATE: u32 = 106;
    /// Record of the KF8 header in a file that holds both forms.
    pub(super) const KF8_HEADER: u32 = 121;
    pub(super) const IS_FIXED: u32 = 122;
    pub(super) const RESOLUTION: u32 = 126;
    pub(super) const COVER: u32 = 201;
    pub(super) const TITLE: u32 = 503;
    pub(super) const LANGUAGE: u32 = 524;
    pub(super) const PAGE_PROGRESSION: u32 = 527;
}

/// Opens a Mobipocket or Kindle book.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for books with copy protection, and fails for the newer
/// KFX and the Topaz format, and for files too damaged to find the text.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let records = read_records(data)?;
    let main = Header::read(&records, 0).ok_or(ReflowError::Corrupt("header of the book"))?;
    if main.is_encrypted {
        return Err(ReflowError::Encrypted);
    }
    let limit = options.limits.max_decoded_stream;
    let content = match kf8_header(&records, &main) {
        Some(header) if header.is_encrypted => return Err(ReflowError::Encrypted),
        Some(header) => match kf8::read(&records, &header, main.first_image, limit) {
            Err(error) if header.start > 0 => {
                options
                    .diagnostics
                    .warn(format!("the KF8 part is unreadable: {error}"));
                classic::read(&records, &main, limit)?
            }
            content => content?,
        },
        None => classic::read(&records, &main, limit)?,
    };
    let Content {
        mut chapters,
        toc,
        flows,
    } = content;

    let cover = main
        .number(field::COVER)
        .and_then(|offset| offset.checked_add(1));
    if let Some(name) = cover.map(Resources::embed_name) {
        let is_shown = chapters
            .iter()
            .take(2)
            .any(|chapter| chapter.html.contains(&format!("/{name}\"")));
        let number = main.first_image.saturating_add(cover.unwrap_or(0));
        if !is_shown && records.get(number.saturating_sub(1)).is_some_and(is_image) {
            chapters.insert(0, cover_page(&name));
        }
    }
    let resources = Resources {
        first: main.first_image,
        flows,
        records,
    };
    let mut builder = Book::builder(DocumentFormat::Mobi)
        .chapters(chapters.into_iter().map(Chapter::new))
        .resources(Arc::new(resources))
        .toc(toc);
    for (key, value) in main.metadata() {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

/// Returns the direction in which the pages are turned.
///
/// # Errors
///
/// Fails if the header of the book cannot be read.
pub fn page_progression(data: Arc<[u8]>) -> Result<PageProgression, ReflowError> {
    let records = read_records(data)?;
    let main = Header::read(&records, 0).ok_or(ReflowError::Corrupt("header of the book"))?;
    let header = kf8_header(&records, &main).unwrap_or(main);
    Ok(match header.text(field::PAGE_PROGRESSION).as_deref() {
        Some("rtl") => PageProgression::RightToLeft,
        _ => PageProgression::LeftToRight,
    })
}

fn read_records(data: Arc<[u8]>) -> Result<Records, ReflowError> {
    if data.starts_with(b"TPZ") {
        return Err(ReflowError::Unsupported("Topaz books"));
    }
    if data.starts_with(b"CONT") || data.starts_with(b"\xEADRMION\xEE") {
        return Err(ReflowError::Unsupported("KFX books"));
    }
    Records::parse(data).ok_or(ReflowError::Corrupt("list of the records"))
}

/// Finds the header of the KF8 form, which may be the only one.
fn kf8_header(records: &Records, main: &Header) -> Option<Header> {
    if main.version == 8 {
        return Header::read(records, 0);
    }
    let start = main.number(field::KF8_HEADER)?;
    let before = records.get(start.checked_sub(1)?)?;
    if !before.starts_with(b"BOUNDARY") {
        return None;
    }
    Header::read(records, start).filter(|header| header.version == 8)
}

fn is_image(record: &[u8]) -> bool {
    rupdf_codec::image::detect(record).is_some()
}

fn cover_page(name: &str) -> HtmlSource {
    let content = format!(
        "<div style=\"text-align:center\"><img src=\"/{}\" alt=\"\" \
         style=\"max-width:100%;max-height:100%\"/></div>",
        escape_attribute(name)
    );
    HtmlSource::xhtml(markup::document("", None, "", &content), "text/cover.html")
}

/// The text of a book as chapters.
#[derive(Debug, Default)]
struct Content {
    chapters: Vec<HtmlSource>,
    toc: Vec<TocEntry>,
    /// Style sheets and drawings; the first one is unused.
    flows: Vec<Vec<u8>>,
}

/// The first record of a book, or of its KF8 part.
#[derive(Debug, Clone)]
struct Header {
    /// Its own record number, from which those in a KF8 part count.
    start: usize,
    compression: u16,
    text_records: usize,
    is_encrypted: bool,
    /// Whether there is more than the 16 bytes of a plain `PalmDOC` file.
    is_mobi: bool,
    encoding: Option<Encoding>,
    version: u32,
    /// Record of the first image, which a KF8 part shares with the other form.
    first_image: usize,
    /// First record of the Huffman tables, and their number.
    huffman: Option<(usize, usize)>,
    /// Says which data follows the text in each record.
    trailing: u16,
    contents: Option<usize>,
    fragments: Option<usize>,
    skeletons: Option<usize>,
    flows: Option<usize>,
    name: Vec<u8>,
    fields: Vec<(u32, Vec<u8>)>,
}

impl Header {
    fn read(records: &Records, start: usize) -> Option<Self> {
        let data = records.get(start)?;
        let has_mobi = data.get(16..20) == Some(&b"MOBI"[..]);
        let length = u32_at(data, 20).and_then(|length| usize::try_from(length).ok());
        let length = length.filter(|_| has_mobi).unwrap_or(0);
        // Fields past the end of the header hold something else.
        let field = |at: usize| u32_at(data, at).filter(|_| at + 4 <= 16 + length);
        let record = |at: usize| {
            let number = field(at).filter(|number| *number != NO_RECORD && *number != 0)?;
            start.checked_add(usize::try_from(number).ok()?)
        };
        let version = field(36).unwrap_or(0);
        let is_kf8 = version == 8;
        let has_fields = field(128).is_some_and(|flags| flags & 0x40 != 0);
        let name = field(84).zip(field(88)).and_then(|(at, length)| {
            let at = usize::try_from(at).ok()?;
            data.get(at..at.checked_add(usize::try_from(length).ok()?)?)
        });
        Some(Self {
            start,
            compression: u16_at(data, 0)?,
            text_records: usize::from(u16_at(data, 8)?),
            is_encrypted: u16_at(data, 12)? != 0,
            is_mobi: has_mobi,
            encoding: match field(28) {
                Some(65001) => Some(Encoding::Utf8),
                Some(1252) => Some(Encoding::Windows1252),
                _ => None,
            },
            version,
            first_image: record(108).unwrap_or(records.len()),
            huffman: record(112).zip(field(116).and_then(|count| usize::try_from(count).ok())),
            trailing: field(240).map_or(0, |flags| flags as u16),
            contents: record(244),
            fragments: record(248).filter(|_| is_kf8),
            skeletons: record(252).filter(|_| is_kf8),
            flows: record(192).filter(|_| is_kf8),
            name: name.unwrap_or_default().to_vec(),
            fields: if has_fields {
                data.get(16 + length..)
                    .and_then(read_fields)
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
        })
    }

    fn decode(&self, data: &[u8]) -> String {
        decode(data, self.encoding.unwrap_or_else(|| detect_encoding(data)))
    }

    fn all(&self, kind: u32) -> impl Iterator<Item = String> {
        self.fields
            .iter()
            .filter(move |(own, _)| *own == kind)
            .map(|(_, value)| squeeze(&self.decode(value)))
            .filter(|text| !text.is_empty())
    }

    fn text(&self, kind: u32) -> Option<String> {
        self.all(kind).next()
    }

    fn number(&self, kind: u32) -> Option<usize> {
        let (_, value) = self.fields.iter().find(|(own, _)| *own == kind)?;
        let number = u32_at(value, 0).filter(|number| *number != NO_RECORD)?;
        usize::try_from(number).ok()
    }

    /// Returns the size of the pages in points if the layout is fixed.
    fn fixed_page(&self) -> PageSizing {
        if self.text(field::IS_FIXED).as_deref() != Some("true") {
            return PageSizing::Layout;
        }
        let resolution = self.text(field::RESOLUTION).unwrap_or_default();
        let (width, height) = resolution
            .split_once(['x', 'X'])
            .and_then(|(width, height)| Some((markup::number(width)?, markup::number(height)?)))
            .filter(|(width, height)| *width > 0.0 && *height > 0.0)
            .unwrap_or((600.0, 800.0));
        PageSizing::Fixed {
            width: width * PIXEL,
            height: height * PIXEL,
        }
    }

    fn metadata(&self) -> Vec<(MetadataKey, String)> {
        let name = || Some(squeeze(&self.decode(&self.name))).filter(|name| !name.is_empty());
        let joined = |kind| {
            let all: Vec<String> = self.all(kind).collect();
            (!all.is_empty()).then(|| all.join(", "))
        };
        [
            (MetadataKey::Title, self.text(field::TITLE).or_else(name)),
            (MetadataKey::Author, joined(field::AUTHOR)),
            (MetadataKey::Subject, self.text(field::DESCRIPTION)),
            (MetadataKey::Keywords, joined(field::SUBJECT)),
            (MetadataKey::Producer, self.text(field::PUBLISHER)),
            (MetadataKey::CreationDate, self.text(field::DATE)),
            (MetadataKey::Language, self.text(field::LANGUAGE)),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key, value?)))
        .collect()
    }

    /// Unpacks the text of all records.
    fn unpack(&self, records: &Records, limit: usize) -> Result<Vec<u8>, ReflowError> {
        const NONE: u16 = 1;
        const PALMDOC: u16 = 2;
        const HUFFMAN: u16 = 0x4448;
        let mut huffman = if self.compression == HUFFMAN {
            let (first, count) = self
                .huffman
                .ok_or(ReflowError::Corrupt("no huffman tables"))?;
            Some(Huffman::new(records, first, count)?)
        } else {
            None
        };
        let mut text = Vec::new();
        for number in 1..=self.text_records {
            let Some(record) = records.get(self.start + number) else {
                break;
            };
            let record = without_trailing_data(record, self.trailing);
            match (self.compression, &mut huffman) {
                (_, Some(huffman)) => huffman.unpack(record, &mut text, limit)?,
                (NONE, _) => text.extend_from_slice(record),
                (PALMDOC, _) => compression::palmdoc(record, &mut text),
                _ => return Err(ReflowError::Unsupported("compression of the book")),
            }
            if text.len() > limit {
                return Err(ReflowError::LimitExceeded("text of the book"));
            }
        }
        if text.is_empty() {
            return Err(ReflowError::Corrupt("the book has no text"));
        }
        Ok(text)
    }

    /// Reads the table of contents. `link` turns an entry into the address that it leads to.
    fn contents(
        &self,
        records: &Records,
        link: impl Fn(&index::Entry) -> Option<String>,
    ) -> Vec<TocEntry> {
        let Some(index) = self.contents.and_then(|first| Index::read(records, first)) else {
            return Vec::new();
        };
        let mut left = index.entries.len();
        let mut top = (0..index.entries.len()).filter(|&at| entry_level(&index, at) == 0);
        contents_level(&index, &mut top, &link, 0, &mut left)
    }
}

fn entry_level(index: &Index, at: usize) -> usize {
    /// Tag for the nesting of an entry.
    const LEVEL: u8 = 4;
    index
        .entries
        .get(at)
        .and_then(|entry| entry.value(LEVEL, 0))
        .unwrap_or(0)
}

fn contents_level(
    index: &Index,
    rows: &mut dyn Iterator<Item = usize>,
    link: &impl Fn(&index::Entry) -> Option<String>,
    depth: usize,
    left: &mut usize,
) -> Vec<TocEntry> {
    /// Tags for the title and for the first and last entry below.
    const TITLE: u8 = 3;
    const FIRST_CHILD: u8 = 22;
    const LAST_CHILD: u8 = 23;
    let mut entries = Vec::new();
    for row in rows {
        let Some(entry) = index.entries.get(row).filter(|_| *left > 0) else {
            break;
        };
        *left -= 1;
        let title = entry.value(TITLE, 0).and_then(|at| index.string(at));
        let range = entry.value(FIRST_CHILD, 0).zip(entry.value(LAST_CHILD, 0));
        let children = match range {
            // Children come later, so entries cannot contain themselves.
            Some((first, last)) if first > row && depth < MAX_TOC_DEPTH => {
                contents_level(index, &mut (first..=last), link, depth + 1, left)
            }
            _ => Vec::new(),
        };
        entries.push(TocEntry {
            title: squeeze(&title.unwrap_or_default()),
            href: link(entry),
            collapsed: depth > 0,
            children,
        });
    }
    entries
}

/// Reads the list of extra fields after the header.
fn read_fields(data: &[u8]) -> Option<Vec<(u32, Vec<u8>)>> {
    if !data.starts_with(b"EXTH") {
        return None;
    }
    let count = u32_at(data, 8)?;
    let mut fields = Vec::new();
    let mut at = 12;
    for _ in 0..count {
        let Some((kind, length)) = u32_at(data, at).zip(u32_at(data, at + 4)) else {
            break;
        };
        let length = usize::try_from(length).ok().filter(|length| *length >= 8);
        let Some(value) = length.and_then(|length| data.get(at + 8..at.checked_add(length)?))
        else {
            break;
        };
        fields.push((kind, value.to_vec()));
        at += 8 + value.len();
    }
    Some(fields)
}

/// Removes what follows the text in a record. Each bit of `flags` but the lowest stands for a
/// piece of data that ends with its own length.
fn without_trailing_data(record: &[u8], flags: u16) -> &[u8] {
    let mut end = record.len();
    for _ in 0..(flags >> 1).count_ones() {
        // The length is written backward, seven bits in each byte.
        let mut length = 0_usize;
        for (index, &byte) in record[..end].iter().rev().take(4).enumerate() {
            length |= usize::from(byte & 0x7F) << (7 * index);
            if byte & 0x80 != 0 {
                break;
            }
        }
        end = end.saturating_sub(length);
    }
    if flags & 1 != 0 {
        // The rest of a character that the next record starts with.
        if let Some(&last) = record[..end].last() {
            end = end.saturating_sub(usize::from(last & 3) + 1);
        }
    }
    &record[..end]
}

#[cfg(test)]
mod testing {
    /// Builds the first record of a book. `numbers` are header fields by offset.
    pub(super) fn header(
        text_records: u16,
        numbers: &[(usize, u32)],
        fields: &[(u32, &[u8])],
    ) -> Vec<u8> {
        let mut data = vec![0; 16 + 264];
        data[1] = 1;
        data[8..10].copy_from_slice(&text_records.to_be_bytes());
        data[16..20].copy_from_slice(b"MOBI");
        let mut set = |at: usize, value: u32| {
            data[at..at + 4].copy_from_slice(&value.to_be_bytes());
        };
        set(20, 264);
        set(28, 65001);
        set(36, 6);
        set(128, 0x40);
        for &(at, value) in numbers {
            set(at, value);
        }
        data.extend(b"EXTH\0\0\0\0");
        data.extend((fields.len() as u32).to_be_bytes());
        for (kind, value) in fields {
            data.extend(kind.to_be_bytes());
            data.extend((value.len() as u32 + 8).to_be_bytes());
            data.extend(*value);
        }
        data
    }

    /// Builds a file from its records.
    pub(super) fn database(records: &[Vec<u8>]) -> std::sync::Arc<[u8]> {
        let mut data = vec![0; 76];
        data[60..68].copy_from_slice(b"BOOKMOBI");
        data.extend((records.len() as u16).to_be_bytes());
        let mut at = 78 + 8 * records.len();
        for record in records {
            data.extend((at as u32).to_be_bytes());
            data.extend([0; 4]);
            at += record.len();
        }
        data.extend(records.concat());
        data.into()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{database, header};
    use super::*;

    #[test]
    fn trailing_data_is_removed() {
        // Text, one piece of three bytes with its length, and two bytes of a character.
        assert_eq!(without_trailing_data(b"text\0\0\x83", 0b10), b"text");
        assert_eq!(without_trailing_data(b"textab\x02", 1), b"text");
        assert_eq!(without_trailing_data(b"", 0xFFFF), b"");
        assert_eq!(without_trailing_data(b"\xFF", 0b110), b"");
    }

    #[test]
    fn a_book_opens_with_its_metadata() {
        let fields: [(u32, &[u8]); 4] = [
            (field::TITLE, b"A title"),
            (field::AUTHOR, b"Ann"),
            (field::AUTHOR, b"Bob"),
            (field::PAGE_PROGRESSION, b"rtl"),
        ];
        let file = database(&[
            header(1, &[], &fields),
            b"<html><p>Hello</p></html>".to_vec(),
        ]);
        let book = open(Arc::clone(&file), &OpenOptions::default()).expect("it opens");
        assert_eq!(
            book.metadata(MetadataKey::Title).as_deref(),
            Some("A title")
        );
        assert_eq!(
            book.metadata(MetadataKey::Author).as_deref(),
            Some("Ann, Bob")
        );
        assert_eq!(
            page_progression(file).expect("a valid header"),
            PageProgression::RightToLeft
        );
    }

    #[test]
    fn protected_and_foreign_books_are_refused() {
        let mut first = header(1, &[], &[]);
        first[13] = 2;
        let file = database(&[first, b"xxxx".to_vec()]);
        let options = OpenOptions::default();
        assert!(matches!(open(file, &options), Err(ReflowError::Encrypted)));
        let topaz = open(b"TPZ0".as_slice().into(), &options);
        assert!(matches!(topaz, Err(ReflowError::Unsupported(_))));
        assert!(open(b"short".as_slice().into(), &options).is_err());
    }
}
