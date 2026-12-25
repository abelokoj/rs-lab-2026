//! `INDX` records: tables of numbers and strings, used for contents and for the parts of a text.

use std::collections::HashMap;

use rupdf_core::text::{Encoding, decode};

use super::records::{Records, u16_at, u32_at};

/// Most entries of one index.
const MAX_ENTRIES: usize = 1_000_000;
/// Longest string of an index.
const MAX_LABEL: usize = 4096;

/// One row of an index.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Entry {
    pub(super) label: Vec<u8>,
    values: HashMap<u8, Vec<u32>>,
}

impl Entry {
    /// Returns a value of a tag.
    pub(super) fn value(&self, tag: u8, index: usize) -> Option<usize> {
        let value = *self.values.get(&tag)?.get(index)?;
        usize::try_from(value).ok()
    }
}

/// An index with the strings that it refers to.
#[derive(Debug, Clone, Default)]
pub(super) struct Index {
    pub(super) entries: Vec<Entry>,
    /// Records with strings; their positions count 65,536 for each record.
    strings: Vec<Vec<u8>>,
    is_utf8: bool,
}

impl Index {
    /// Reads the index whose first record is `first`. Damaged entries are left out.
    pub(super) fn read(records: &Records, first: usize) -> Option<Self> {
        let main = records
            .get(first)
            .filter(|main| main.starts_with(b"INDX"))?;
        let header = usize::try_from(u32_at(main, 4)?).ok()?;
        let count = usize::try_from(u32_at(main, 24)?).ok()?;
        let string_records = usize::try_from(u32_at(main, 52)?).ok()?;
        let tags = TagTable::parse(main.get(header..)?)?;
        let mut index = Self {
            is_utf8: u32_at(main, 28) == Some(65001),
            ..Self::default()
        };
        // The number of records is at most 65,535, so neither loop runs long.
        for number in 1..=count {
            let Some(record) = first.checked_add(number).and_then(|at| records.get(at)) else {
                break;
            };
            index.add(record, &tags);
        }
        for number in 1..=string_records {
            let at = first
                .checked_add(count)
                .and_then(|at| at.checked_add(number));
            let Some(record) = at.and_then(|at| records.get(at)) else {
                break;
            };
            index.strings.push(record.to_vec());
        }
        Some(index)
    }

    fn add(&mut self, record: &[u8], tags: &TagTable) -> Option<()> {
        let table = usize::try_from(u32_at(record, 20)?).ok()?;
        let count = usize::try_from(u32_at(record, 24)?).ok()?;
        let position = |index: usize| {
            let at = table.checked_add(4)?.checked_add(index.checked_mul(2)?)?;
            u16_at(record, at).map(usize::from)
        };
        for index in 0..count {
            if self.entries.len() >= MAX_ENTRIES {
                return None;
            }
            let start = position(index)?;
            let end = if index + 1 < count {
                position(index + 1)?
            } else {
                table
            };
            let Some(data) = record.get(start..end) else {
                continue;
            };
            let Some((&length, rest)) = data.split_first() else {
                continue;
            };
            let Some((label, values)) = rest.split_at_checked(usize::from(length)) else {
                continue;
            };
            self.entries.push(Entry {
                label: label.to_vec(),
                values: tags.values(values).unwrap_or_default(),
            });
        }
        Some(())
    }

    /// Returns the string at a position.
    pub(super) fn string(&self, position: usize) -> Option<String> {
        let record = self.strings.get(position >> 16)?;
        let data = record.get(position & 0xFFFF..)?;
        let (length, used) = variable(data)?;
        let length = usize::try_from(length).ok()?.min(MAX_LABEL);
        let text = data.get(used..used + length)?;
        let encoding = if self.is_utf8 {
            Encoding::Utf8
        } else {
            Encoding::Windows1252
        };
        Some(decode(text, encoding))
    }
}

/// Reads a number with seven bits in each byte; the last byte has its high bit set. Returns it
/// with its length.
fn variable(data: &[u8]) -> Option<(u32, usize)> {
    let mut value = 0_u32;
    for (index, &byte) in data.iter().take(5).enumerate() {
        value = value << 7 | u32::from(byte & 0x7F);
        if byte & 0x80 != 0 {
            return Some((value, index + 1));
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
struct Tag {
    tag: u8,
    values_per_entry: usize,
    mask: u8,
    ends_byte: bool,
}

/// Says which tags an entry can have, and how its control bytes tell which it does have.
#[derive(Debug)]
struct TagTable {
    control_bytes: usize,
    tags: Vec<Tag>,
}

impl TagTable {
    fn parse(data: &[u8]) -> Option<Self> {
        if !data.starts_with(b"TAGX") {
            return None;
        }
        let end = usize::try_from(u32_at(data, 4)?).ok()?;
        let control_bytes = usize::try_from(u32_at(data, 8)?).ok()?;
        let tags = data
            .get(12..end)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|tag| Tag {
                tag: tag[0],
                values_per_entry: usize::from(tag[1]),
                mask: tag[2],
                ends_byte: tag[3] == 1,
            })
            .collect();
        Some(Self {
            control_bytes,
            tags,
        })
    }

    fn values(&self, data: &[u8]) -> Option<HashMap<u8, Vec<u32>>> {
        /// How long the values of a tag are.
        enum Extent {
            Count(usize),
            Bytes(usize),
        }
        let (control, mut rest) = data.split_at_checked(self.control_bytes)?;
        let mut control = control.iter();
        let mut byte = control.next().copied().unwrap_or(0);
        let mut found = Vec::new();
        let next = |rest: &mut &[u8]| {
            let (value, used) = variable(rest)?;
            *rest = &rest[used..];
            Some(value)
        };
        for tag in &self.tags {
            if tag.ends_byte {
                byte = control.next().copied().unwrap_or(0);
                continue;
            }
            let value = byte & tag.mask;
            if value == 0 {
                continue;
            }
            // All bits set means that the length follows, if there are several bits.
            let extent = if value == tag.mask && tag.mask.count_ones() > 1 {
                Extent::Bytes(usize::try_from(next(&mut rest)?).ok()?)
            } else {
                let count = usize::from(value >> tag.mask.trailing_zeros());
                Extent::Count(count * tag.values_per_entry)
            };
            found.push((tag.tag, extent));
        }
        let mut values = HashMap::new();
        for (tag, extent) in found {
            let list: Option<Vec<u32>> = match extent {
                Extent::Count(count) => (0..count).map(|_| next(&mut rest)).collect(),
                Extent::Bytes(length) => {
                    let (mut own, after) = rest.split_at_checked(length)?;
                    rest = after;
                    let mut list = Vec::new();
                    while !own.is_empty() {
                        list.push(next(&mut own)?);
                    }
                    Some(list)
                }
            };
            values.insert(tag, list?);
        }
        Some(values)
    }
}

#[cfg(test)]
pub(super) mod testing {
    /// Builds the records of an index. Every tag has one mask bit and the given number of values.
    pub(in crate::books::mobi) fn index(
        tags: &[(u8, u8)],
        entries: &[(&[u8], &[u32])],
        strings: &[u8],
    ) -> Vec<Vec<u8>> {
        let mut main = b"INDX".to_vec();
        main.extend(192_u32.to_be_bytes());
        main.resize(192, 0);
        main[24..28].copy_from_slice(&1_u32.to_be_bytes());
        main[28..32].copy_from_slice(&65001_u32.to_be_bytes());
        main[52..56].copy_from_slice(&u32::from(!strings.is_empty()).to_be_bytes());
        main.extend(b"TAGX");
        main.extend((12 + 4 * (tags.len() as u32 + 1)).to_be_bytes());
        main.extend(1_u32.to_be_bytes());
        for (index, (tag, values)) in tags.iter().enumerate() {
            main.extend([*tag, *values, 1 << index, 0]);
        }
        main.extend([0, 0, 0, 1]);

        let mut record = b"INDX".to_vec();
        record.resize(192, 0);
        let mut starts = Vec::new();
        for (label, values) in entries {
            starts.push(record.len() as u16);
            record.push(label.len() as u8);
            record.extend(*label);
            record.push((1 << tags.len()) - 1);
            for value in *values {
                for shift in [28, 21, 14, 7] {
                    record.push((value >> shift) as u8 & 0x7F);
                }
                record.push(*value as u8 & 0x7F | 0x80);
            }
        }
        let table = record.len() as u32;
        record[20..24].copy_from_slice(&table.to_be_bytes());
        record[24..28].copy_from_slice(&(entries.len() as u32).to_be_bytes());
        record.extend(b"IDXT");
        for start in starts {
            record.extend(start.to_be_bytes());
        }
        let mut records = vec![main, record];
        if !strings.is_empty() {
            records.push(strings.to_vec());
        }
        records
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_seven_bits_in_each_byte() {
        assert_eq!(variable(&[0x04, 0x22, 0x91]), Some((0x11111, 3)));
        assert_eq!(variable(&[1, 2]), None);
    }

    #[test]
    fn tags_are_counted_by_bits_or_bytes() {
        let table = TagTable {
            control_bytes: 1,
            tags: vec![
                Tag {
                    tag: 1,
                    values_per_entry: 1,
                    mask: 1,
                    ends_byte: false,
                },
                Tag {
                    tag: 6,
                    values_per_entry: 2,
                    mask: 6,
                    ends_byte: false,
                },
            ],
        };
        let values = table.values(&[3, 0x85, 0x81, 0x82]).expect("valid data");
        assert_eq!((&values[&1], &values[&6]), (&vec![5], &vec![1, 2]));
        // Both bits of the second mask are set, so its values have a length in bytes: 3.
        let values = table
            .values(&[7, 0x83, 0x85, 0x81, 0x82, 0x83])
            .expect("valid data");
        assert_eq!((&values[&1], &values[&6]), (&vec![5], &vec![1, 2, 3]));
        assert!(table.values(&[1]).is_none());
    }
}
