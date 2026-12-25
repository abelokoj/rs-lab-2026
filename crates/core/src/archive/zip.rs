use std::iter;
use std::sync::Arc;

use deflate64::Deflate64Decoder;
use lzma_rust2::LzmaReader;

use super::{
    Archive, ArchiveError, Decoded, NameIndex, available, conclude, copy_limited, crc32,
    decode_name, inflate, read_limited, u16_at, u32_at, u64_at,
};

const LOCAL_HEADER: &[u8] = b"PK\x03\x04";
const CENTRAL_HEADER: &[u8] = b"PK\x01\x02";
const END_RECORD: &[u8] = b"PK\x05\x06";
const ZIP64_END_RECORD: &[u8] = b"PK\x06\x06";
const ZIP64_LOCATOR: &[u8] = b"PK\x06\x07";
const DATA_DESCRIPTOR: &[u8] = b"PK\x07\x08";

const LOCAL_HEADER_SIZE: usize = 30;
const CENTRAL_HEADER_SIZE: usize = 46;
const END_RECORD_SIZE: usize = 22;

/// The end record is followed by a comment of at most 65,535 bytes.
const END_SEARCH: usize = END_RECORD_SIZE + 65_535;

const FLAG_ENCRYPTED: u16 = 1;
/// In LZMA data: an end mark is present, so the size need not be known.
const FLAG_END_MARK: u16 = 1 << 1;
/// The sizes and the checksum come after the data.
const FLAG_DESCRIPTOR: u16 = 1 << 3;

/// A ZIP archive.
///
/// Reads stored, Deflate, Deflate64, and LZMA files. If the directory at the end of the archive
/// is missing or damaged, the files are found by their own headers.
#[derive(Debug)]
pub struct ZipArchive {
    data: Arc<[u8]>,
    index: NameIndex<Entry>,
    was_repaired: bool,
}

#[derive(Debug, Clone)]
struct Entry {
    flags: u16,
    method: u16,
    crc: Option<u32>,
    compressed: u64,
    size: u64,
    /// Offset of the file's local header.
    header: usize,
}

/// The files that one way of reading the archive found.
struct Listing {
    entries: Vec<(String, Entry)>,
    is_complete: bool,
}

impl ZipArchive {
    /// Reads the list of files.
    ///
    /// # Errors
    ///
    /// Fails if no files can be found in data that does not hold an intact, empty archive.
    pub fn new(data: Arc<[u8]>) -> Result<Self, ArchiveError> {
        let directory = read_directory(&data);
        let mut was_repaired = false;
        let entries = match directory {
            Some(Listing {
                entries,
                is_complete: true,
            }) => entries,
            directory => {
                was_repaired = true;
                let found = directory.map_or_else(Vec::new, |listing| listing.entries);
                let scanned = scan_local_headers(&data);
                if scanned.len() >= found.len() {
                    scanned
                } else {
                    found
                }
            }
        };
        if was_repaired && entries.is_empty() {
            return Err(ArchiveError::Malformed {
                reason: "zip archive has no readable files",
            });
        }
        let mut index = NameIndex::default();
        for (name, entry) in entries {
            if !name.ends_with(['/', '\\']) {
                index.insert(&name, entry);
            }
        }
        Ok(Self {
            data,
            index,
            was_repaired,
        })
    }

    /// Returns `true` if the directory was damaged and the files were found by their headers.
    #[must_use]
    pub fn was_repaired(&self) -> bool {
        self.was_repaired
    }
}

impl Archive for ZipArchive {
    fn names(&self) -> Vec<String> {
        self.index.names()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let (name, entry) = self.index.require(name)?;
        if entry.flags & FLAG_ENCRYPTED != 0 {
            return Err(ArchiveError::Encrypted {
                name: Some(name.clone()),
            });
        }
        let Some(start) = data_start(&self.data, entry.header) else {
            let problem = Some("its header is missing".to_owned());
            return conclude(name, (Vec::new(), problem), limit);
        };
        let input = available(&self.data, start, entry.compressed);
        let (data, problem) = match entry.method {
            0 => (copy_limited(input, limit), None),
            8 => inflate(input, limit),
            9 => read_limited(Deflate64Decoder::with_buffer(input), limit),
            14 => decode_lzma(input, entry, limit),
            method => {
                return Err(ArchiveError::unsupported(format!(
                    "zip compression method {method}{}",
                    method_name(method)
                )));
            }
        };
        let problem = problem.or_else(|| {
            let is_wrong = entry.crc.is_some_and(|crc| crc != crc32(&data));
            is_wrong.then(|| "its checksum is wrong".to_owned())
        });
        conclude(name, (data, problem), limit)
    }

    fn contains(&self, name: &str) -> bool {
        self.index.get(name).is_some()
    }
}

/// Returns `true` if the data ends with a ZIP directory.
pub(super) fn has_directory(data: &[u8]) -> bool {
    read_directory(data).is_some_and(|listing| listing.is_complete)
}

/// Reads the central directory, trying each possible end record from the last one backward.
fn read_directory(data: &[u8]) -> Option<Listing> {
    let first = data.len().saturating_sub(END_SEARCH);
    let mut best: Option<Listing> = None;
    for (offset, window) in data[first..].windows(4).enumerate().rev() {
        if window != END_RECORD {
            continue;
        }
        let Some(listing) = read_directory_at(data, first + offset) else {
            continue;
        };
        if listing.is_complete {
            return Some(listing);
        }
        // Each attempt can read the whole file, so a hostile file gets only one more.
        if best.is_some() {
            break;
        }
        best = Some(listing);
    }
    best
}

fn read_directory_at(data: &[u8], end: usize) -> Option<Listing> {
    let mut count = u64::from(u16_at(data, end + 10)?);
    let mut size = u64::from(u32_at(data, end + 12)?);
    let mut offset = u64::from(u32_at(data, end + 16)?);
    let mut directory_end = end;
    let mut count_mask = 0xFFFF;
    if let Some(record) = zip64_end_record(data, end) {
        count = u64_at(data, record + 32)?;
        size = u64_at(data, record + 40)?;
        offset = u64_at(data, record + 48)?;
        directory_end = record;
        count_mask = u64::MAX;
    }

    // Data may have been put in front of the archive, which shifts every offset.
    let size = usize::try_from(size).ok()?;
    let offset = usize::try_from(offset).ok()?;
    let has_header = |at: usize| {
        data.get(at..)
            .is_some_and(|d| d.starts_with(CENTRAL_HEADER))
    };
    let (start, shift) = match directory_end.checked_sub(size) {
        Some(start) if start >= offset && (count == 0 || has_header(start)) => {
            (start, start - offset)
        }
        _ => (offset, 0),
    };

    let mut entries = Vec::new();
    let mut at = start;
    let mut found = 0_u64;
    while has_header(at) {
        let Some((name, mut entry, next)) = read_central_header(data, at) else {
            break;
        };
        entry.header = entry.header.saturating_add(shift);
        entries.push((name, entry));
        found += 1;
        at = next;
    }
    let starts_well = entries.first().is_none_or(|(_, entry)| {
        data.get(entry.header..)
            .is_some_and(|d| d.starts_with(LOCAL_HEADER))
    });
    Some(Listing {
        entries,
        is_complete: found & count_mask == count && starts_well,
    })
}

/// Finds the ZIP64 end record that belongs to the end record at `end`.
fn zip64_end_record(data: &[u8], end: usize) -> Option<usize> {
    let locator = end.checked_sub(20)?;
    if !data.get(locator..)?.starts_with(ZIP64_LOCATOR) {
        return None;
    }
    let declared = usize::try_from(u64_at(data, locator + 8)?).ok()?;
    // The record normally comes just before the locator, even when offsets are shifted.
    [Some(declared), locator.checked_sub(56)]
        .into_iter()
        .flatten()
        .find(|&at| {
            at < locator
                && data
                    .get(at..)
                    .is_some_and(|d| d.starts_with(ZIP64_END_RECORD))
        })
}

/// Reads one directory entry. Returns the name, the entry, and where the next one starts.
fn read_central_header(data: &[u8], at: usize) -> Option<(String, Entry, usize)> {
    let name_start = at + CENTRAL_HEADER_SIZE;
    let extra_start = name_start + usize::from(u16_at(data, at + 28)?);
    let comment_start = extra_start + usize::from(u16_at(data, at + 30)?);
    let next = comment_start + usize::from(u16_at(data, at + 32)?);
    let raw_name = data.get(name_start..extra_start)?;
    let extra = data.get(extra_start..comment_start)?;

    let mut size = u64::from(u32_at(data, at + 24)?);
    let mut compressed = u64::from(u32_at(data, at + 20)?);
    let mut header = u64::from(u32_at(data, at + 42)?);
    read_zip64_extra(extra, [&mut size, &mut compressed, &mut header]);
    let entry = Entry {
        flags: u16_at(data, at + 8)?,
        method: u16_at(data, at + 10)?,
        crc: Some(u32_at(data, at + 16)?),
        compressed,
        size,
        header: usize::try_from(header).ok()?,
    };
    Some((entry_name(raw_name, extra), entry, next))
}

/// Finds files by their local headers, for archives without a usable directory.
fn scan_local_headers(data: &[u8]) -> Vec<(String, Entry)> {
    let mut entries = Vec::new();
    let mut at = 0;
    while let Some(header) = find_signature(data, at, &[LOCAL_HEADER]) {
        match read_local_header(data, header) {
            Some((name, entry, next)) => {
                entries.push((name, entry));
                at = next;
            }
            None => at = header + LOCAL_HEADER.len(),
        }
    }
    entries
}

/// Reads one local header. Returns the name, the entry, and where its data ends.
fn read_local_header(data: &[u8], at: usize) -> Option<(String, Entry, usize)> {
    let name_start = at + LOCAL_HEADER_SIZE;
    let extra_start = name_start + usize::from(u16_at(data, at + 26)?);
    let start = extra_start + usize::from(u16_at(data, at + 28)?);
    let raw_name = data.get(name_start..extra_start)?;
    let extra = data.get(extra_start..start)?;

    let mut size = u64::from(u32_at(data, at + 22)?);
    let mut compressed = u64::from(u32_at(data, at + 18)?);
    read_zip64_extra(extra, [&mut size, &mut compressed]);
    let mut entry = Entry {
        flags: u16_at(data, at + 6)?,
        method: u16_at(data, at + 8)?,
        crc: Some(u32_at(data, at + 14)?),
        compressed,
        size,
        header: at,
    };
    let has_sizes = entry.flags & FLAG_DESCRIPTOR == 0 || compressed != 0;
    let declared_end = usize::try_from(compressed)
        .ok()
        .and_then(|length| start.checked_add(length))
        .filter(|&end| has_sizes && end <= data.len());
    let end = match declared_end {
        Some(end) => end,
        None => {
            // The size is unknown or wrong: take everything up to the next record. The
            // decoders stop by themselves at the end of the compressed data.
            let end = find_signature(
                data,
                start,
                &[LOCAL_HEADER, CENTRAL_HEADER, DATA_DESCRIPTOR, END_RECORD],
            )
            .unwrap_or(data.len());
            entry.compressed = (end - start) as u64;
            if !has_sizes {
                entry.size = u64::MAX;
                let has_descriptor = data[end..].starts_with(DATA_DESCRIPTOR);
                entry.crc = u32_at(data, end + 4).filter(|_| has_descriptor);
            }
            end
        }
    };
    Some((entry_name(raw_name, extra), entry, end))
}

fn find_signature(data: &[u8], from: usize, signatures: &[&[u8]]) -> Option<usize> {
    data.get(from..)?
        .windows(4)
        .position(|window| window[0] == b'P' && signatures.contains(&window))
        .map(|offset| from + offset)
}

/// Returns where a file's data starts, from its local header.
fn data_start(data: &[u8], header: usize) -> Option<usize> {
    if !data.get(header..)?.starts_with(LOCAL_HEADER) {
        return None;
    }
    let name = usize::from(u16_at(data, header + 26)?);
    let extra = usize::from(u16_at(data, header + 28)?);
    Some(header + LOCAL_HEADER_SIZE + name + extra)
}

/// Splits an extra area into its fields: a number and a content each.
fn extra_fields(extra: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut rest = extra;
    iter::from_fn(move || {
        let id = u16_at(rest, 0)?;
        let end = 4 + usize::from(u16_at(rest, 2)?);
        let content = rest.get(4..end)?;
        rest = &rest[end..];
        Some((id, content))
    })
}

/// Replaces the values that did not fit in 32 bits with those of the ZIP64 field, which holds
/// only the missing ones, in this order.
fn read_zip64_extra<const N: usize>(extra: &[u8], values: [&mut u64; N]) {
    let Some((_, content)) = extra_fields(extra).find(|(id, _)| *id == 1) else {
        return;
    };
    let mut at = 0;
    for value in values {
        if *value != u64::from(u32::MAX) {
            continue;
        }
        let Some(large) = u64_at(content, at) else {
            return;
        };
        *value = large;
        at += 8;
    }
}

/// Decodes a file name, using the Unicode name that some programs store beside the plain one.
fn entry_name(raw: &[u8], extra: &[u8]) -> String {
    extra_fields(extra)
        .find(|(id, _)| *id == 0x7075)
        .filter(|(_, content)| u32_at(content, 1) == Some(crc32(raw)))
        .and_then(|(_, content)| std::str::from_utf8(content.get(5..)?).ok())
        .map_or_else(|| decode_name(raw), str::to_owned)
}

/// Splits LZMA data into its properties byte, dictionary size, and compressed bytes.
///
/// The data starts with a version and the size of the properties, two bytes each.
fn split_lzma(input: &[u8]) -> Option<(u8, u32, &[u8])> {
    let start = 4 + usize::from(u16_at(input, 2)?);
    Some((*input.get(4)?, u32_at(input, 5)?, input.get(start..)?))
}

fn decode_lzma(input: &[u8], entry: &Entry, limit: usize) -> Decoded {
    let Some((properties, dictionary, data)) = split_lzma(input) else {
        return (Vec::new(), Some("lzma data ends early".to_owned()));
    };
    let size = if entry.flags & FLAG_END_MARK == 0 {
        entry.size
    } else {
        u64::MAX
    };
    // A dictionary larger than the output is never used, and its size is only a claim.
    let most = u32::try_from(limit.saturating_add(1)).unwrap_or(u32::MAX);
    match LzmaReader::new_with_props(data, size, properties, dictionary.min(most), None) {
        Ok(reader) => read_limited(reader, limit),
        Err(error) => (Vec::new(), Some(error.to_string())),
    }
}

fn method_name(method: u16) -> &'static str {
    match method {
        1 => " (shrink)",
        2..=5 => " (reduce)",
        6 => " (implode)",
        12 => " (bzip2)",
        93 => " (zstandard)",
        94 => " (mp3)",
        95 => " (xz)",
        97 => " (wavpack)",
        98 => " (ppmd)",
        99 => " (aes encryption)",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an archive. Each file has a name, its content, and its method.
    fn build(files: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for &(name, content, method) in files {
            let packed = if method == 8 {
                miniz_oxide::deflate::compress_to_vec(content, 6)
            } else {
                content.to_vec()
            };
            let mut common = Vec::new();
            common.extend_from_slice(&[20, 0, 0, 0]);
            common.extend_from_slice(&method.to_le_bytes());
            common.extend_from_slice(&[0; 4]);
            common.extend_from_slice(&crc32(content).to_le_bytes());
            common.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            common.extend_from_slice(&(content.len() as u32).to_le_bytes());
            common.extend_from_slice(&(name.len() as u16).to_le_bytes());
            common.extend_from_slice(&[0; 2]);
            directory.extend_from_slice(CENTRAL_HEADER);
            directory.extend_from_slice(&[20, 0]);
            directory.extend_from_slice(&common);
            directory.extend_from_slice(&[0; 10]);
            directory.extend_from_slice(&(out.len() as u32).to_le_bytes());
            directory.extend_from_slice(name.as_bytes());
            out.extend_from_slice(LOCAL_HEADER);
            out.extend_from_slice(&common);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&packed);
        }
        let start = out.len() as u32;
        out.extend_from_slice(&directory);
        out.extend_from_slice(END_RECORD);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        out
    }

    fn sample() -> Vec<u8> {
        build(&[
            ("mimetype", b"application/epub+zip", 0),
            ("OEBPS/", b"", 0),
            ("OEBPS/Page.html", &[b'x'; 5000], 8),
        ])
    }

    fn open(data: impl Into<Arc<[u8]>>) -> ZipArchive {
        ZipArchive::new(data.into()).expect("archive can be opened")
    }

    fn check_sample(archive: &ZipArchive) {
        assert_eq!(archive.names(), ["mimetype", "OEBPS/Page.html"]);
        let page = archive.read("oebps/page.HTML", 5000).expect("readable");
        assert_eq!(page, [b'x'; 5000]);
        let kind = archive.read("mimetype", 100).expect("readable");
        assert_eq!(kind, b"application/epub+zip");
    }

    #[test]
    fn reads_an_intact_archive() {
        let archive = open(sample());
        assert!(!archive.was_repaired());
        check_sample(&archive);
        assert!(matches!(
            archive.read("OEBPS/Page.html", 4999),
            Err(ArchiveError::TooLarge { .. })
        ));
        assert!(!archive.contains("OEBPS"));
        assert!(open(build(&[])).names().is_empty());
    }

    #[test]
    fn data_in_front_is_skipped() {
        let mut data = b"#!/bin/sh junk".to_vec();
        data.extend(sample());
        assert!(has_directory(&data));
        let archive = open(data);
        assert!(!archive.was_repaired());
        check_sample(&archive);
    }

    #[test]
    fn a_missing_directory_is_rebuilt() {
        let data = sample();
        let directory = find_signature(&data, 0, &[CENTRAL_HEADER]).expect("directory");
        let archive = open(&data[..directory]);
        assert!(archive.was_repaired());
        check_sample(&archive);

        let mut data = data;
        data[directory + 1] = b'?';
        let archive = open(data);
        assert!(archive.was_repaired());
        check_sample(&archive);
    }

    #[test]
    fn sizes_after_the_data_are_found_when_scanning() {
        let packed = miniz_oxide::deflate::compress_to_vec(b"hello hello hello", 6);
        let mut data = LOCAL_HEADER.to_vec();
        data.extend_from_slice(&[20, 0, 8, 0, 8, 0, 0, 0, 0, 0]);
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(&[1, 0, 0, 0, b'a']);
        data.extend_from_slice(&packed);
        data.extend_from_slice(DATA_DESCRIPTOR);
        data.extend_from_slice(&crc32(b"hello hello hello").to_le_bytes());
        data.extend_from_slice(&[0; 8]);
        let archive = open(data);
        assert_eq!(
            archive.read("a", 99).expect("readable"),
            b"hello hello hello"
        );
    }

    #[test]
    fn damage_encryption_and_methods_are_reported() {
        let mut data = sample();
        let content = data
            .windows(4)
            .position(|window| window == b"appl")
            .expect("stored content");
        data[content] = b'A';
        let error = open(data)
            .read("mimetype", 99)
            .expect_err("checksum is wrong");
        let partial = error.into_partial().expect("content is still there");
        assert_eq!(partial, b"Application/epub+zip");

        let archive = open(build(&[("a", b"zz", 12)]));
        assert!(matches!(
            archive.read("a", 99),
            Err(ArchiveError::Unsupported { .. })
        ));

        let mut data = build(&[("a", b"zz", 0)]);
        let directory = find_signature(&data, 0, &[CENTRAL_HEADER]).expect("directory");
        data[directory + 8] |= 1;
        assert!(matches!(
            open(data).read("a", 99),
            Err(ArchiveError::Encrypted { .. })
        ));
    }

    #[test]
    fn hostile_data_does_not_panic() {
        let data = sample();
        for index in 0..data.len() {
            for value in [0, 0xFF, data[index].wrapping_add(1)] {
                let mut data = data.clone();
                data[index] = value;
                if let Ok(archive) = ZipArchive::new(data.into()) {
                    for name in archive.names() {
                        let _ = archive.read(&name, 10_000);
                    }
                }
            }
        }
        for length in 0..data.len() {
            let _ = ZipArchive::new(Arc::from(&data[..length]));
        }
    }
}
