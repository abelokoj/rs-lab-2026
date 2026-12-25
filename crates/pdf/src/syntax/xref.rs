//! Cross-reference tables and streams (ISO 32000-2, 7.5.4 to 7.5.8), and linearization
//! dictionaries (annex F).

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use rupdf_core::{Diagnostics, Limits};

use super::error::SyntaxError;
use super::filters::{NoReferences, decode_stream};
use super::lexer::{Lexer, Token};
use super::object::{Dict, MAX_OBJECT_NUMBER, Object, Stream, StreamData};
use super::parser::{Parser, parse_indirect};
use super::stream_end::find_stream_end;

/// Sections followed through `/Prev`. Real files have at most a few thousand.
const MAX_SECTIONS: usize = 10_000;

/// Trailer keys that describe one section, not the whole file.
pub(crate) const SECTION_KEYS: [&str; 11] = [
    "Prev",
    "XRefStm",
    "Size",
    "Type",
    "W",
    "Index",
    "Length",
    "Filter",
    "DecodeParms",
    "DL",
    "F",
];

/// Which bytes of a file have arrived, for reading it while it downloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    /// The length of the complete file.
    pub total_len: usize,
    /// The parts present in the buffer, at the same offsets as in the file. Bytes elsewhere in
    /// the buffer are ignored, and the buffer may end early.
    pub ranges: Vec<Range<usize>>,
}

impl Available {
    /// Describes a file whose first `len` bytes have arrived.
    #[must_use]
    pub fn prefix(len: usize, total_len: usize) -> Self {
        Self {
            total_len,
            ranges: std::iter::once(0..len).collect(),
        }
    }

    /// Sorts and joins the ranges, cutting them to the buffer.
    pub(crate) fn normalized(mut self, buffer_len: usize) -> Self {
        for range in &mut self.ranges {
            range.end = range.end.min(buffer_len).min(self.total_len);
        }
        self.ranges.retain(|range| range.start < range.end);
        self.ranges.sort_by_key(|range| range.start);
        let mut joined: Vec<Range<usize>> = Vec::with_capacity(self.ranges.len());
        for range in self.ranges {
            match joined.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => joined.push(range),
            }
        }
        Self {
            total_len: self.total_len,
            ranges: joined,
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        matches!(&self.ranges[..], [only] if *only == (0..self.total_len))
    }

    /// Returns the end of the present part that contains `offset`.
    pub(crate) fn end_from(&self, offset: usize) -> Option<usize> {
        self.ranges
            .iter()
            .find(|range| range.contains(&offset))
            .map(|range| range.end)
    }

    /// Fails with the first gap in `wanted`, if there is one.
    pub(crate) fn require(&self, wanted: Range<usize>) -> Result<(), SyntaxError> {
        let end = wanted.end.min(self.total_len);
        let from = match self.end_from(wanted.start) {
            Some(present) if present >= end => return Ok(()),
            Some(present) => present,
            None => wanted.start,
        };
        if from >= end {
            return Ok(());
        }
        Err(SyntaxError::missing(from..end))
    }
}

/// Where an object is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Location {
    Free,
    /// At this offset in the file.
    Offset(usize),
    /// Inside an object stream.
    Compressed {
        container: u32,
        index: u32,
    },
}

/// One object in the cross-reference table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) generation: u16,
    pub(crate) location: Location,
}

pub(crate) type Entries = BTreeMap<u32, Entry>;

/// The form of the newest cross-reference section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XrefKind {
    Table,
    Stream,
}

/// The merged cross-reference information of a file.
#[derive(Debug, Clone)]
pub(crate) struct Xref {
    pub(crate) entries: Entries,
    pub(crate) trailer: Dict,
    pub(crate) kind: XrefKind,
    /// Offset of the newest section, as the file states it.
    pub(crate) start: usize,
    /// What to add to stated offsets, when they do not count junk before the header.
    pub(crate) bias: usize,
    /// Bytes still to arrive before older sections can be read.
    pub(crate) pending: Option<Range<usize>>,
}

/// The parameters of a linearized file (ISO 32000-2, annex F.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linearization {
    /// The length of the file.
    pub length: usize,
    /// The object number of the first page to show.
    pub first_page_object: u32,
    /// The offset of the end of the first page.
    pub first_page_end: usize,
    /// The number of pages.
    pub page_count: usize,
    /// The index of the first page to show.
    pub first_page: usize,
    /// Where the primary hint stream object is.
    pub hints: Range<usize>,
    /// Just past the linearization dictionary, where the first cross-reference section is.
    pub(crate) end: usize,
}

/// Reads the linearization dictionary, which is the first object of the file.
pub(crate) fn read_linearization(
    data: &[u8],
    header: usize,
    total_len: usize,
) -> Option<Linearization> {
    // The dictionary lies within the first 1024 bytes.
    let head = &data[..data.len().min(header.saturating_add(2048))];
    let mut lexer = Lexer::new(head, header);
    lexer.skip_whitespace();
    let found = parse_indirect(head, lexer.position(), 8)?;
    let dict = found.object.as_dict()?;
    dict.get("Linearized")?.as_f64()?;
    let number = |key: &str| usize::try_from(dict.get(key)?.as_int()?).ok();
    let hints = dict.get("H")?.as_array()?;
    let hint = |at: usize| usize::try_from(hints.get(at)?.as_int()?).ok();
    let length = number("L")?;
    if length != total_len {
        // The file was changed after it was linearized.
        return None;
    }
    let rest = head.get(found.end..)?;
    let end = found.end + rest.windows(6).position(|word| word == b"endobj")? + 6;
    Some(Linearization {
        length,
        first_page_object: u32::try_from(number("O")?).ok()?,
        first_page_end: number("E")?,
        page_count: number("N")?,
        first_page: number("P").unwrap_or(0),
        hints: hint(0)?..hint(0)?.checked_add(hint(1)?)?,
        end,
    })
}

/// What [`load`] reads from.
pub(crate) struct Source<'a> {
    pub(crate) data: &'a [u8],
    /// Offset of `%PDF-`.
    pub(crate) header: usize,
    /// `None` when the whole file is here.
    pub(crate) available: Option<&'a Available>,
    pub(crate) limits: &'a Limits,
    pub(crate) diagnostics: &'a Diagnostics,
}

impl Source<'_> {
    /// Returns the data up to the end of the part that contains `offset`.
    fn view(&self, offset: usize) -> Result<&[u8], SyntaxError> {
        let end = match self.available {
            None => self.data.len(),
            Some(available) => match available.end_from(offset) {
                Some(end) => end,
                None => {
                    available.require(offset..available.total_len)?;
                    return Err(SyntaxError::Damaged("offset past the end of the file"));
                }
            },
        };
        Ok(self.data.get(..end).unwrap_or(self.data))
    }

    /// Turns a failure to read at `offset` into a request for more data, if some is missing.
    fn failed(&self, offset: usize, what: &'static str) -> SyntaxError {
        self.available
            .and_then(|available| available.require(offset..available.total_len).err())
            .unwrap_or(SyntaxError::Damaged(what))
    }
}

/// Reads every cross-reference section, starting with the newest.
pub(crate) fn load(
    source: &Source<'_>,
    linearization: Option<&Linearization>,
) -> Result<Xref, SyntaxError> {
    let (stated, bias) = match (source.available, linearization) {
        // The first-page section is near the front, so nothing at the end is needed yet.
        (Some(_), Some(linearization)) => (linearization.end, 0),
        _ => find_start(source)?,
    };
    let mut entries = Entries::new();
    let mut trailer: Option<Dict> = None;
    let mut kind = XrefKind::Table;
    let mut pending = None;
    let mut visited = HashSet::new();
    let mut next = Some(stated);
    while let Some(offset) = next {
        if !visited.insert(offset) || visited.len() > MAX_SECTIONS {
            source
                .diagnostics
                .warn("cross-reference sections form a loop");
            break;
        }
        let section = match read_section(source, offset.saturating_add(bias), bias) {
            Ok(section) => section,
            Err(SyntaxError::MissingData { start, end }) if trailer.is_some() => {
                pending = Some(start..end);
                break;
            }
            Err(error) => return Err(error),
        };
        let own: HashSet<u32> = section
            .entries
            .iter()
            .filter(|(number, _)| !entries.contains_key(number))
            .map(|(number, _)| *number)
            .collect();
        for (number, entry) in &section.entries {
            // Within one section the last mention wins; between sections the newest does.
            if own.contains(number) {
                entries.insert(*number, *entry);
            }
        }
        if let Some(extra) = section_offset(&section.trailer, "XRefStm") {
            // A hybrid file marks its hidden objects as free in the table.
            match read_section(source, extra.saturating_add(bias), bias) {
                Ok(hidden) => {
                    for (number, entry) in hidden.entries {
                        let free = entries
                            .get(&number)
                            .is_none_or(|e| own.contains(&number) && e.location == Location::Free);
                        if free {
                            entries.insert(number, entry);
                        }
                    }
                }
                Err(error) => source
                    .diagnostics
                    .warn(format!("hybrid cross-reference stream ignored: {error}")),
            }
        }
        next = section_offset(&section.trailer, "Prev");
        match &mut trailer {
            None => {
                kind = section.kind;
                trailer = Some(section.trailer);
            }
            Some(newest) => {
                // Damaged updates leave out entries that older trailers have.
                for (key, value) in section.trailer {
                    if newest.get_bytes(key.as_bytes()).is_none() {
                        newest.insert(key, value);
                    }
                }
            }
        }
    }
    let mut trailer = trailer.ok_or(SyntaxError::Damaged("no trailer"))?;
    for key in SECTION_KEYS {
        trailer.remove(key);
    }
    Ok(Xref {
        entries,
        trailer,
        kind,
        start: stated,
        bias,
        pending,
    })
}

/// Reads a positive offset from a trailer. Zero, which some writers store, means none.
fn section_offset(trailer: &Dict, key: &str) -> Option<usize> {
    usize::try_from(trailer.get(key)?.as_int()?)
        .ok()
        .filter(|offset| *offset > 0)
}

/// Finds the newest section through `startxref`. Returns its stated offset and the bias.
fn find_start(source: &Source<'_>) -> Result<(usize, usize), SyntaxError> {
    const KEYWORD: &[u8] = b"startxref";
    let data = source.data;
    if let Some(available) = source.available {
        let tail = available.total_len.saturating_sub(1024);
        available.require(tail..available.total_len)?;
    }
    let at = data
        .windows(KEYWORD.len())
        .rposition(|word| word == KEYWORD)
        .ok_or(SyntaxError::Damaged("no startxref"))?;
    let Token::Int(stated) = Lexer::new(data, at + KEYWORD.len()).next_token() else {
        return Err(SyntaxError::Damaged("startxref has no offset"));
    };
    let stated =
        usize::try_from(stated).map_err(|_| SyntaxError::Damaged("startxref is negative"))?;
    if let Some(available) = source.available
        && available.end_from(stated).is_none()
    {
        available.require(stated..at)?;
    }
    [0, source.header]
        .into_iter()
        .find(|bias| {
            stated
                .checked_add(*bias)
                .is_some_and(|offset| section_starts_at(data, offset))
        })
        .map(|bias| (stated, bias))
        .ok_or(SyntaxError::Damaged("startxref points nowhere"))
}

fn section_starts_at(data: &[u8], offset: usize) -> bool {
    if offset >= data.len() {
        return false;
    }
    let mut lexer = Lexer::new(data, offset);
    match lexer.next_token() {
        Token::Keyword(word) => word == b"xref",
        Token::Int(_) => {
            matches!(lexer.next_token(), Token::Int(_))
                && matches!(lexer.next_token(), Token::Keyword(word) if word.starts_with(b"obj"))
        }
        _ => false,
    }
}

struct Section {
    /// In file order; a number may appear more than once.
    entries: Vec<(u32, Entry)>,
    trailer: Dict,
    kind: XrefKind,
    end: usize,
}

fn read_section(source: &Source<'_>, offset: usize, bias: usize) -> Result<Section, SyntaxError> {
    let view = source.view(offset)?;
    let mut lexer = Lexer::new(view, offset);
    let section = if lexer.next_token() == Token::Keyword(b"xref") {
        read_table(view, lexer.position(), bias, source.limits.max_depth)
    } else {
        read_stream(source, view, offset, bias)
    };
    let cut_short = |section: &Section| {
        let total = source
            .available
            .map_or(view.len(), |available| available.total_len);
        section.end >= view.len() && view.len() < total
    };
    section
        .filter(|section| !cut_short(section))
        .ok_or_else(|| source.failed(offset, "unreadable cross-reference section"))
}

/// Reads a table after its `xref` keyword, relying on the entries more than on their counts.
fn read_table(data: &[u8], position: usize, bias: usize, max_depth: usize) -> Option<Section> {
    let mut lexer = Lexer::new(data, position);
    let mut entries = Vec::new();
    let mut number = 0u32;
    let mut first_in_subsection = false;
    loop {
        let first = match lexer.next_token() {
            Token::Keyword(b"trailer") => break,
            Token::Int(first) => first,
            _ => return None,
        };
        let Token::Int(second) = lexer.next_token() else {
            return None;
        };
        let before = lexer.position();
        let in_use = match lexer.next_token() {
            Token::Keyword(b"n") => true,
            Token::Keyword(b"f") => false,
            _ => {
                // Two numbers without a letter start a subsection.
                lexer.seek(before);
                number = u32::try_from(first).ok()?;
                first_in_subsection = true;
                continue;
            }
        };
        if first_in_subsection && !in_use && number == 1 && first == 0 && second == 65_535 {
            // The head of the free list is object 0; this writer counted from 1.
            number = 0;
        }
        first_in_subsection = false;
        if number <= MAX_OBJECT_NUMBER {
            let offset = usize::try_from(first).ok().filter(|offset| *offset > 0);
            let location = match offset {
                Some(offset) if in_use => Location::Offset(offset.saturating_add(bias)),
                _ => Location::Free,
            };
            let generation = u16::try_from(second).unwrap_or(u16::MAX);
            entries.push((
                number,
                Entry {
                    generation,
                    location,
                },
            ));
        }
        number = number.saturating_add(1);
    }
    let mut parser = Parser::new(data, lexer.position(), max_depth);
    let object = parser.parse_object()?;
    Some(Section {
        entries,
        trailer: object.as_dict()?.clone(),
        kind: XrefKind::Table,
        end: parser.position(),
    })
}

/// Upper bound on upfront capacity reserved before reading cross-reference stream rows.
const MAX_XREF_INITIAL_CAPACITY: usize = 4096;

/// Maximum `/Index` subsection pairs accepted in a single cross-reference stream.
const MAX_XREF_SUBSECTIONS: usize = 65_536;

fn stream_widths(dict: &Dict) -> Option<[usize; 3]> {
    let widths: Vec<usize> = dict
        .get("W")?
        .as_array()?
        .iter()
        .take(3)
        .map(|width| usize::try_from(width.as_int()?).ok().filter(|w| *w <= 8))
        .collect::<Option<_>>()?;
    let [kind_width, second_width, third_width] = widths[..] else {
        return None;
    };
    (kind_width + second_width + third_width > 0).then_some([kind_width, second_width, third_width])
}

fn read_stream(source: &Source<'_>, view: &[u8], offset: usize, bias: usize) -> Option<Section> {
    let found = parse_indirect(view, offset, source.limits.max_depth)?;
    let start = found.stream_start?;
    let dict = found.object.as_dict()?;
    let [w0, w1, w2] = stream_widths(dict)?;
    let row = w0 + w1 + w2;
    let length = dict
        .get("Length")
        .and_then(Object::as_int)
        .and_then(|length| usize::try_from(length).ok());
    if source.available.is_some() && start.checked_add(length?)? > view.len() {
        return None;
    }
    let (end, _) = find_stream_end(view, start, length, None);
    let stream = Stream {
        dict: dict.clone(),
        data: StreamData::new(&view[start..end]),
    };
    let file_len = source.available.map_or(view.len(), |a| a.total_len);
    let max_entries = file_len
        .saturating_mul(4)
        .max(MAX_XREF_INITIAL_CAPACITY)
        .min((MAX_OBJECT_NUMBER as usize) + 1);
    let limit = source
        .limits
        .max_decoded_stream
        .min(max_entries.saturating_mul(row));
    let decoded = decode_stream(&stream, &NoReferences, limit).decoded;
    if let Some(error) = &decoded.error {
        source
            .diagnostics
            .warn(format!("cross-reference stream is damaged: {error}"));
    }
    Some(Section {
        entries: read_stream_entries_bounded(dict, &decoded.data, bias, max_entries)?,
        trailer: stream.dict,
        kind: XrefKind::Stream,
        end,
    })
}

/// Reads the entries of a decoded cross-reference stream (ISO 32000-2, 7.5.8.3).
#[cfg(test)]
fn read_stream_entries(dict: &Dict, data: &[u8], bias: usize) -> Option<Vec<(u32, Entry)>> {
    read_stream_entries_bounded(dict, data, bias, (MAX_OBJECT_NUMBER as usize) + 1)
}

fn read_stream_entries_bounded(
    dict: &Dict,
    data: &[u8],
    bias: usize,
    max_entries: usize,
) -> Option<Vec<(u32, Entry)>> {
    let [kind_width, second_width, third_width] = stream_widths(dict)?;
    let row = kind_width + second_width + third_width;
    let integer = |object: &Object| u32::try_from(object.as_int()?).ok();
    let size = dict.get("Size").and_then(integer).unwrap_or(u32::MAX);
    let sections: Vec<(u32, u32)> = match dict.get("Index").and_then(Object::as_array) {
        Some(index) => {
            let pairs = index.as_chunks::<2>().0;
            if pairs.len() > MAX_XREF_SUBSECTIONS {
                return None;
            }
            pairs
                .iter()
                .map(|pair| Some((integer(&pair[0])?, integer(&pair[1])?)))
                .collect::<Option<_>>()?
        }
        None => vec![(0, size)],
    };

    let section_total = sections
        .iter()
        .fold(0usize, |acc, &(_, c)| acc.saturating_add(c as usize));
    let hard_cap = max_entries.min((MAX_OBJECT_NUMBER as usize) + 1);
    let initial_cap = (data.len() / row)
        .min(section_total)
        .min(size as usize)
        .min(hard_cap)
        .min(MAX_XREF_INITIAL_CAPACITY);

    let mut rows = data.chunks_exact(row);
    let mut entries = Vec::with_capacity(initial_cap);
    for (first, count) in sections {
        if rows.len() == 0 || entries.len() >= hard_cap {
            break;
        }
        for (at, fields) in (0..count).zip(&mut rows) {
            if entries.len() >= hard_cap {
                break;
            }
            let (kind, rest) = fields.split_at(kind_width);
            let (second, third) = rest.split_at(second_width);
            let (second, third) = (big_endian(second), big_endian(third));
            let kind = if kind_width == 0 { 1 } else { big_endian(kind) };
            let Some(number) = first.checked_add(at).filter(|n| *n <= MAX_OBJECT_NUMBER) else {
                continue;
            };
            let entry = match kind {
                0 => Entry {
                    generation: u16::try_from(third).unwrap_or(u16::MAX),
                    location: Location::Free,
                },
                1 => Entry {
                    generation: u16::try_from(third).unwrap_or(u16::MAX),
                    location: Location::Offset(
                        usize::try_from(second)
                            .unwrap_or(usize::MAX)
                            .saturating_add(bias),
                    ),
                },
                2 => Entry {
                    generation: 0,
                    location: Location::Compressed {
                        container: u32::try_from(second).unwrap_or(u32::MAX),
                        index: u32::try_from(third).unwrap_or(u32::MAX),
                    },
                },
                // Unknown kinds mean null.
                _ => continue,
            };
            entries.push((number, entry));
        }
    }
    Some(entries)
}

/// Reads up to 8 bytes as one number.
fn big_endian(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |value, byte| value << 8 | u64::from(*byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(data: &[u8]) -> Section {
        read_table(data, 0, 0, 16).expect("a table")
    }

    #[test]
    fn tables_with_wrong_counts_and_first_numbers() {
        let section = table(
            b"1 9\n0000000000 65535 f \n0000000017 00000 n\n0 0 n 5 1\n33 2 n trailer<</Size 6>>",
        );
        let found: Vec<(u32, Location)> = section
            .entries
            .iter()
            .map(|(number, entry)| (*number, entry.location))
            .collect();
        let want = [
            (0, Location::Free),
            (1, Location::Offset(17)),
            (2, Location::Free),
            (5, Location::Offset(33)),
        ];
        assert_eq!(found, want);
        assert_eq!(section.entries[3].1.generation, 2);
        assert!(read_table(b"0 1 junk", 0, 0, 16).is_none());
    }

    #[test]
    fn stream_entries_follow_widths_and_index() {
        let mut dict = Dict::new();
        dict.set("W", [1, 2, 1].map(Object::from).to_vec());
        dict.set("Index", [3, 1, 7, 9].map(Object::from).to_vec());
        let data = [1, 1, 0, 0, 2, 0, 5, 4, 9, 0, 0, 0, 1];
        let entries = read_stream_entries(&dict, &data, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].0, entries[0].1.location),
            (3, Location::Offset(266))
        );
        let compressed = Location::Compressed {
            container: 5,
            index: 4,
        };
        assert_eq!((entries[1].0, entries[1].1.location), (7, compressed));
        dict.set("W", [9, 2, 1].map(Object::from).to_vec());
        assert!(read_stream_entries(&dict, &data, 0).is_none());
    }

    #[test]
    fn availability_names_the_first_gap() {
        let available = Available {
            total_len: 100,
            ranges: vec![50..60, 0..10, 10..20, 90..400],
        }
        .normalized(100);
        assert_eq!(available.ranges, [0..20, 50..60, 90..100]);
        assert_eq!(available.require(5..15), Ok(()));
        assert_eq!(available.require(5..55), Err(SyntaxError::missing(20..55)));
        assert_eq!(available.require(95..300), Ok(()));
        assert!(Available::prefix(5, 5).normalized(5).is_complete());
    }

    #[test]
    fn huge_subsection_and_one_byte_widths_do_not_overallocate() {
        let mut dict = Dict::new();
        dict.set("W", [1, 0, 0].map(Object::from).to_vec());
        dict.set("Size", i64::from(u32::MAX));
        dict.set(
            "Index",
            [0_i64, 2_000_000_000, 500, 1_000_000_000]
                .map(Object::from)
                .to_vec(),
        );
        let data = [0_u8, 1_u8, 1_u8];
        let entries = read_stream_entries_bounded(&dict, &data, 0, 16).expect("bounded entries");
        assert_eq!(entries.len(), 3);
        assert!(entries.capacity() <= MAX_XREF_INITIAL_CAPACITY);
        assert_eq!(entries[0].1.location, Location::Free);
        assert_eq!(entries[1].1.location, Location::Offset(0));

        // Also test a compressed Flate stream with /W [1 0 0] in a small file slice.
        let big_zeros = vec![1_u8; 200_000];
        let compressed = rupdf_codec::encode_flate(&big_zeros, 6);
        let mut raw = b"%PDF-1.7\n".to_vec();
        let xref_offset = raw.len();
        raw.extend_from_slice(
            format!(
                "1 0 obj<</Type/XRef/W[1 0 0]/Size 200000/Filter/FlateDecode/Length {}>>stream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&compressed);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let limits = Limits::default();
        let diagnostics = Diagnostics::new();
        let src = Source {
            data: &raw,
            header: 0,
            available: None,
            limits: &limits,
            diagnostics: &diagnostics,
        };
        let section = read_stream(&src, &raw, xref_offset, 0).expect("reads bounded stream");
        assert!(
            section.entries.len() <= raw.len() * 4 + MAX_XREF_INITIAL_CAPACITY,
            "entries should be capped to file bounds, got {}",
            section.entries.len()
        );
    }
}
