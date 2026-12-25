//! The container that `TrueType` and OpenType fonts share.

use std::borrow::Cow;

use super::{u16_at, u32_at};
use crate::FontError;

/// The value that the checksum of a whole font file must have, from the OpenType specification.
const FILE_CHECKSUM: u32 = 0xB1B0_AFBA;

/// Where the `head` table stores the correction that leads to [`FILE_CHECKSUM`].
const ADJUSTMENT_OFFSET: usize = 8;

/// The name of a table.
pub(super) type Tag = [u8; 4];

/// A table to be written.
pub(super) type Table<'a> = (Tag, Cow<'a, [u8]>);

/// The tables of one font.
pub(super) struct Sfnt<'a> {
    tables: Vec<(Tag, &'a [u8])>,
}

impl<'a> Sfnt<'a> {
    /// Reads the table directory. Tables that run past the end of the file are cut short.
    pub(super) fn parse(data: &'a [u8], index: u32) -> Result<Self, FontError> {
        let start = match data.first_chunk::<4>() {
            Some(b"ttcf") => usize::try_from(index)
                .ok()
                .and_then(|index| index.checked_mul(4)?.checked_add(12))
                .and_then(|offset| usize::try_from(u32_at(data, offset)?).ok())
                .ok_or(FontError::Corrupt("no such font in the collection"))?,
            Some([0, 1, 0, 0] | b"true" | b"typ1" | b"OTTO") => 0,
            Some(b"wOFF" | b"wOF2") => {
                return Err(FontError::Unsupported("WOFF font that is still packed"));
            }
            _ => return Err(FontError::Unsupported("unknown font format")),
        };
        Self::parse_directory(data, start).ok_or(FontError::Corrupt("damaged table directory"))
    }

    fn parse_directory(data: &'a [u8], start: usize) -> Option<Self> {
        let directory = data.get(start..)?;
        let count = usize::from(u16_at(directory, 4)?);
        let records = directory.get(12..)?;
        let mut tables = Vec::new();
        for record in records.as_chunks::<16>().0.iter().take(count) {
            let offset = usize::try_from(u32_at(record, 8)?).ok()?;
            let len = usize::try_from(u32_at(record, 12)?).ok()?;
            if let Some(rest) = data.get(offset..) {
                tables.push((*record.first_chunk()?, rest.get(..len).unwrap_or(rest)));
            }
        }
        Some(Self { tables })
    }

    pub(super) fn table(&self, tag: Tag) -> Option<&'a [u8]> {
        self.tables
            .iter()
            .find(|(name, _)| *name == tag)
            .map(|(_, table)| *table)
    }

    pub(super) fn required(&self, tag: Tag) -> Result<&'a [u8], FontError> {
        self.table(tag)
            .ok_or(FontError::Corrupt("a required font table is missing"))
    }
}

/// Writes a font file, with checksums.
pub(super) fn write(version: Tag, mut tables: Vec<Table<'_>>) -> Result<Vec<u8>, FontError> {
    tables.sort_by_key(|(tag, _)| *tag);
    let count = u16::try_from(tables.len()).map_err(|_| FontError::LimitExceeded)?;
    // The directory repeats its size in a form that helps binary searches.
    let entry_selector = u16::BITS - 1 - count.max(1).leading_zeros();
    let search_range = 16_u16.wrapping_shl(entry_selector);

    let mut directory = Vec::new();
    directory.extend(version);
    directory.extend(count.to_be_bytes());
    directory.extend(search_range.to_be_bytes());
    directory.extend((entry_selector as u16).to_be_bytes());
    directory.extend((count.wrapping_mul(16).wrapping_sub(search_range)).to_be_bytes());

    let body_start = 12 + 16 * tables.len();
    let mut body: Vec<u8> = Vec::new();
    let mut adjustment_at = None;
    for (tag, table) in &tables {
        let start = body.len();
        body.extend_from_slice(table);
        if tag == b"head" {
            let at = start + ADJUSTMENT_OFFSET;
            body.get_mut(at..at + 4)
                .ok_or(FontError::Corrupt("the head table is too short"))?
                .fill(0);
            adjustment_at = Some(body_start + at);
        }
        body.resize(body.len().next_multiple_of(4), 0);
        directory.extend(tag);
        directory.extend(checksum(&body[start..]).to_be_bytes());
        for number in [body_start + start, table.len()] {
            let number = u32::try_from(number).map_err(|_| FontError::LimitExceeded)?;
            directory.extend(number.to_be_bytes());
        }
    }
    let mut file = directory;
    file.append(&mut body);
    if let Some(at) = adjustment_at {
        let adjustment = FILE_CHECKSUM.wrapping_sub(checksum(&file));
        if let Some(bytes) = file.get_mut(at..at + 4) {
            bytes.copy_from_slice(&adjustment.to_be_bytes());
        }
    }
    Ok(file)
}

/// Adds up big-endian words. The caller pads `data` to a multiple of four bytes.
fn checksum(data: &[u8]) -> u32 {
    data.as_chunks::<4>()
        .0
        .iter()
        .filter_map(|word| u32_at(word, 0))
        .fold(0, u32::wrapping_add)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_files_read_back_with_correct_checksums() {
        let head = [7_u8; 54];
        let file = write(
            [0, 1, 0, 0],
            vec![
                (*b"maxp", Cow::Borrowed(&[1, 2, 3][..])),
                (*b"head", Cow::Borrowed(&head[..])),
                (*b"cvt ", Cow::Borrowed(&[9][..])),
            ],
        )
        .unwrap();
        assert_eq!(checksum(&file), FILE_CHECKSUM);
        // searchRange, entrySelector, rangeShift
        assert_eq!(file[6..12], [0, 32, 0, 1, 0, 16]);
        let font = Sfnt::parse(&file, 0).unwrap();
        assert_eq!(font.table(*b"maxp"), Some(&[1, 2, 3][..]));
        assert_eq!(font.table(*b"head").unwrap().len(), 54);
        assert_eq!(font.table(*b"glyf"), None);
    }

    #[test]
    fn damaged_directories_are_errors_or_cut_short() {
        assert!(Sfnt::parse(b"\0\x01\0\0", 0).is_err());
        assert!(Sfnt::parse(b"ttcf\0\x01\0\0\0\0\0\x01\xFF\xFF\xFF\xFF", 0).is_err());
        assert!(Sfnt::parse(b"ttcf\0\x01\0\0\0\0\0\x01\0\0\0\0", u32::MAX).is_err());
        let mut data =
            b"\0\x01\0\0\xFF\xFF\0\0\0\0\0\0glyf\0\0\0\0\0\0\0\x1C\xFF\xFF\xFF\xFF".to_vec();
        data.push(5);
        let font = Sfnt::parse(&data, 0).unwrap();
        assert_eq!(font.table(*b"glyf"), Some(&[5][..]));
    }
}
