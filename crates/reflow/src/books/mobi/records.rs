//! The records of a Palm database, and the images, fonts, and style sheets among them.

use std::sync::Arc;

use rupdf_core::archive::{Archive, ArchiveError, normalize_name};

use crate::books::inflate;
use crate::books::package::{Scramble, unscramble};

/// Reads a big-endian number.
pub(super) fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}

/// Reads a big-endian number.
pub(super) fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// The records of a file, in order.
#[derive(Debug, Clone)]
pub(super) struct Records {
    data: Arc<[u8]>,
    /// Where each record starts.
    starts: Arc<[usize]>,
}

impl Records {
    pub(super) fn parse(data: Arc<[u8]>) -> Option<Self> {
        let count = usize::from(u16_at(&data, 76)?);
        let starts: Vec<usize> = (0..count)
            .map_while(|index| usize::try_from(u32_at(&data, 78 + index * 8)?).ok())
            .collect();
        (!starts.is_empty()).then(|| Self {
            data,
            starts: starts.into(),
        })
    }

    pub(super) fn len(&self) -> usize {
        self.starts.len()
    }

    /// Returns a record; the last one of a file that is cut short may be shorter than it was.
    pub(super) fn get(&self, index: usize) -> Option<&[u8]> {
        let start = *self.starts.get(index)?;
        let end = self.starts.get(index + 1).copied();
        let end = end.unwrap_or(self.data.len()).min(self.data.len());
        self.data.get(start..end)
    }
}

/// The files that the text refers to, under names that this reader gives them: `embed/7` for the
/// seventh image or font and `flow/2` for the second style sheet or drawing.
#[derive(Debug)]
pub(super) struct Resources {
    pub(super) records: Records,
    /// Record of the first image or font.
    pub(super) first: usize,
    /// Parts of the text that are not pages. The first one is the text itself and is empty here.
    pub(super) flows: Vec<Vec<u8>>,
}

impl Resources {
    /// Returns the name of an image or font, counted from 1.
    pub(super) fn embed_name(number: usize) -> String {
        format!("embed/{number}")
    }

    pub(super) fn flow_name(number: usize) -> String {
        format!("flow/{number}")
    }

    fn find(&self, name: &str, limit: usize) -> Option<Vec<u8>> {
        let name = normalize_name(name);
        let (kind, number) = name.split_once('/')?;
        let number: usize = number.parse().ok()?;
        match kind {
            "embed" => {
                let index = self.first.checked_add(number.checked_sub(1)?)?;
                let record = self.records.get(index)?;
                Some(match font(record, limit) {
                    Some(font) => font,
                    None => record.to_vec(),
                })
            }
            "flow" => self.flows.get(number).cloned(),
            _ => None,
        }
    }
}

impl Archive for Resources {
    fn names(&self) -> Vec<String> {
        let embedded = 1..=self.records.len().saturating_sub(self.first);
        embedded
            .map(Self::embed_name)
            .chain((1..self.flows.len()).map(Self::flow_name))
            .collect()
    }

    fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>, ArchiveError> {
        let name = name.to_owned();
        match self.find(&name, limit) {
            Some(data) if data.len() > limit => Err(ArchiveError::TooLarge { name, limit }),
            Some(data) => Ok(data),
            None => Err(ArchiveError::NotFound { name }),
        }
    }

    fn contains(&self, name: &str) -> bool {
        // Nothing needs to be unpacked to know this.
        self.find(name, 0).is_some()
    }
}

/// Unpacks a record that holds a font; `None` for other records.
fn font(record: &[u8], limit: usize) -> Option<Vec<u8>> {
    const IS_COMPRESSED: u32 = 1;
    const IS_SCRAMBLED: u32 = 2;
    /// Only this much of a font is scrambled.
    const SCRAMBLED_LENGTH: usize = 1040;
    if !record.starts_with(b"FONT") {
        return None;
    }
    let field = |at| usize::try_from(u32_at(record, at)?).ok();
    let flags = u32_at(record, 8)?;
    let mut data = record.get(field(12)?..)?.to_vec();
    if flags & IS_SCRAMBLED != 0 {
        let start = field(20)?;
        let key = record.get(start..start.checked_add(field(16)?)?)?;
        let scramble = Scramble {
            key: key.to_vec(),
            length: SCRAMBLED_LENGTH,
        };
        unscramble(&mut data, &scramble);
    }
    if flags & IS_COMPRESSED != 0 {
        data = inflate(&data, limit)?;
    }
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrambled_fonts_are_restored() {
        let mut record = b"FONT".to_vec();
        for value in [3_u32, 2, 26, 2, 24] {
            record.extend(value.to_be_bytes());
        }
        record.extend([1, 2]);
        record.extend([b'a' ^ 1, b'b' ^ 2, b'c' ^ 1]);
        assert_eq!(font(&record, 100).as_deref(), Some(&b"abc"[..]));
        assert_eq!(font(b"GIF89a", 100), None);
    }
}
