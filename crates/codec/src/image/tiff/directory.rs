//! Tags of TIFF pages.

use crate::CodecError;
use crate::image::bytes::Endian;

/// Most pages looked for in a file.
const MAX_PAGES: usize = 1 << 16;

/// Tag numbers.
pub(super) mod tag {
    pub(in super::super) const WIDTH: u16 = 256;
    pub(in super::super) const HEIGHT: u16 = 257;
    pub(in super::super) const BITS_PER_SAMPLE: u16 = 258;
    pub(in super::super) const COMPRESSION: u16 = 259;
    pub(in super::super) const PHOTOMETRIC: u16 = 262;
    pub(in super::super) const FILL_ORDER: u16 = 266;
    pub(in super::super) const STRIP_OFFSETS: u16 = 273;
    pub(in super::super) const ORIENTATION: u16 = 274;
    pub(in super::super) const SAMPLES_PER_PIXEL: u16 = 277;
    pub(in super::super) const ROWS_PER_STRIP: u16 = 278;
    pub(in super::super) const STRIP_BYTE_COUNTS: u16 = 279;
    pub(in super::super) const X_RESOLUTION: u16 = 282;
    pub(in super::super) const Y_RESOLUTION: u16 = 283;
    pub(in super::super) const PLANAR: u16 = 284;
    pub(in super::super) const T4_OPTIONS: u16 = 292;
    pub(in super::super) const RESOLUTION_UNIT: u16 = 296;
    pub(in super::super) const PREDICTOR: u16 = 317;
    pub(in super::super) const COLOR_MAP: u16 = 320;
    pub(in super::super) const TILE_WIDTH: u16 = 322;
    pub(in super::super) const TILE_HEIGHT: u16 = 323;
    pub(in super::super) const TILE_OFFSETS: u16 = 324;
    pub(in super::super) const TILE_BYTE_COUNTS: u16 = 325;
    pub(in super::super) const INK_SET: u16 = 332;
    pub(in super::super) const EXTRA_SAMPLES: u16 = 338;
    pub(in super::super) const SAMPLE_FORMAT: u16 = 339;
    pub(in super::super) const JPEG_TABLES: u16 = 347;
    pub(in super::super) const OLD_JPEG_FILE: u16 = 513;
    pub(in super::super) const OLD_JPEG_LENGTH: u16 = 514;
    pub(in super::super) const OLD_JPEG_RESTART: u16 = 515;
    pub(in super::super) const OLD_JPEG_Q_TABLES: u16 = 519;
    pub(in super::super) const OLD_JPEG_DC_TABLES: u16 = 520;
    pub(in super::super) const OLD_JPEG_AC_TABLES: u16 = 521;
    pub(in super::super) const YCBCR_COEFFICIENTS: u16 = 529;
    pub(in super::super) const YCBCR_SUBSAMPLING: u16 = 530;
    pub(in super::super) const REFERENCE_BLACK_WHITE: u16 = 532;
    pub(in super::super) const ICC_PROFILE: u16 = 34_675;
}

/// A TIFF file.
#[derive(Debug, Clone, Copy)]
pub(super) struct File<'a> {
    pub(super) data: &'a [u8],
    pub(super) endian: Endian,
    /// Whether offsets have 64 bits.
    big: bool,
}

impl<'a> File<'a> {
    pub(super) fn open(data: &'a [u8]) -> Result<Self, CodecError> {
        let endian = match data.get(..2) {
            Some(b"II") => Endian::Little,
            Some(b"MM") => Endian::Big,
            _ => return Err(CodecError::Corrupt("TIFF signature")),
        };
        let big = match endian.u16(data, 2) {
            Some(42) => false,
            Some(43) => true,
            _ => return Err(CodecError::Corrupt("TIFF signature")),
        };
        Ok(Self { data, endian, big })
    }

    /// Reads an offset or a count, whose size depends on the kind of file.
    fn word(self, at: usize) -> Option<u64> {
        if self.big {
            self.endian.u64(self.data, at)
        } else {
            self.endian.u32(self.data, at).map(u64::from)
        }
    }

    /// Where the entries of a directory start, and how many there are.
    fn entries(self, at: usize) -> Option<(usize, usize)> {
        if self.big {
            let count = self.endian.u64(self.data, at)?;
            Some((at + 8, usize::try_from(count).ok()?))
        } else {
            Some((at + 2, usize::from(self.endian.u16(self.data, at)?)))
        }
    }

    fn entry_size(self) -> usize {
        if self.big { 20 } else { 12 }
    }

    /// Where the directory of each page is.
    pub(super) fn pages(self) -> Vec<usize> {
        let mut pages = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut next = self.word(if self.big { 8 } else { 4 });
        while let Some(at) = next
            .and_then(|at| usize::try_from(at).ok())
            .filter(|&at| at != 0)
        {
            // A directory that comes twice would loop forever.
            if pages.len() == MAX_PAGES || !seen.insert(at) {
                break;
            }
            let Some((entries, count)) = self.entries(at) else {
                break;
            };
            pages.push(at);
            next = count
                .checked_mul(self.entry_size())
                .and_then(|size| self.word(entries.checked_add(size)?));
        }
        pages
    }
}

/// One tag with its value.
#[derive(Debug, Clone, Copy)]
struct Entry<'a> {
    tag: u16,
    kind: u16,
    value: &'a [u8],
}

/// The tags of one page.
#[derive(Debug, Clone)]
pub(super) struct Directory<'a> {
    pub(super) file: File<'a>,
    entries: Vec<Entry<'a>>,
}

/// Bytes per value of each field type, or 0 for unknown types.
fn size_of(kind: u16) -> usize {
    match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 | 16..=18 => 8,
        _ => 0,
    }
}

impl<'a> Directory<'a> {
    /// Reads the directory at `at`. Tags whose values are missing are left out.
    pub(super) fn read(file: File<'a>, at: usize) -> Result<Self, CodecError> {
        const BAD: CodecError = CodecError::Corrupt("TIFF directory");
        let (start, count) = file.entries(at).ok_or(BAD)?;
        let rest = file.data.get(start..).ok_or(BAD)?;
        let mut entries = Vec::new();
        for i in 0..count.min(rest.len() / file.entry_size()) {
            let at = start + i * file.entry_size();
            let (Some(tag), Some(kind), Some(count)) = (
                file.endian.u16(file.data, at),
                file.endian.u16(file.data, at + 2),
                file.word(at + 4),
            ) else {
                break;
            };
            let word = if file.big { 8 } else { 4 };
            let Some(size) = usize::try_from(count)
                .ok()
                .and_then(|count| count.checked_mul(size_of(kind)))
            else {
                continue;
            };
            let value_at = if size <= word {
                Some(at + 4 + word)
            } else {
                file.word(at + 4 + word)
                    .and_then(|at| usize::try_from(at).ok())
            };
            let Some(value) = value_at.and_then(|at| file.data.get(at..at.checked_add(size)?))
            else {
                continue;
            };
            if !value.is_empty() {
                entries.push(Entry { tag, kind, value });
            }
        }
        Ok(Self { file, entries })
    }

    fn entry(&self, tag: u16) -> Option<Entry<'a>> {
        self.entries.iter().copied().find(|entry| entry.tag == tag)
    }

    /// The value of a tag as it is stored.
    pub(super) fn bytes(&self, tag: u16) -> Option<&'a [u8]> {
        self.entry(tag).map(|entry| entry.value)
    }

    /// The first value of a tag of whole numbers.
    pub(super) fn number(&self, tag: u16) -> Option<u64> {
        let entry = self.entry(tag)?;
        self.whole(entry, 0)
    }

    /// All values of a tag of whole numbers.
    pub(super) fn numbers(&self, tag: u16) -> Option<Vec<u64>> {
        let entry = self.entry(tag)?;
        let count = entry.value.len() / size_of(entry.kind).max(1);
        (0..count).map(|i| self.whole(entry, i)).collect()
    }

    fn whole(&self, entry: Entry<'_>, i: usize) -> Option<u64> {
        let endian = self.file.endian;
        match entry.kind {
            1 | 7 => entry.value.get(i).copied().map(u64::from),
            3 => endian.u16(entry.value, i * 2).map(u64::from),
            4 | 13 => endian.u32(entry.value, i * 4).map(u64::from),
            16 | 18 => endian.u64(entry.value, i * 8),
            _ => None,
        }
    }

    /// All values of a tag of fractions or floating-point numbers.
    pub(super) fn fractions(&self, tag: u16) -> Option<Vec<f32>> {
        let entry = self.entry(tag)?;
        let endian = self.file.endian;
        let values: Vec<f32> = match entry.kind {
            5 | 10 => entry
                .value
                .as_chunks::<8>()
                .0
                .iter()
                .map(|pair| {
                    let top = endian.u32(pair, 0).unwrap_or(0);
                    let bottom = endian.u32(pair, 4).unwrap_or(0);
                    if entry.kind == 10 {
                        top as i32 as f32 / bottom as i32 as f32
                    } else {
                        top as f32 / bottom as f32
                    }
                })
                .collect(),
            11 => entry
                .value
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_bits(endian.u32(bytes, 0).unwrap_or(0)))
                .collect(),
            12 => entry
                .value
                .as_chunks::<8>()
                .0
                .iter()
                .map(|bytes| f64::from_bits(endian.u64(bytes, 0).unwrap_or(0)) as f32)
                .collect(),
            _ => self
                .numbers(tag)?
                .into_iter()
                .map(|value| value as f32)
                .collect(),
        };
        values
            .iter()
            .all(|value| value.is_finite())
            .then_some(values)
    }

    /// The color map as RGB bytes.
    pub(super) fn palette(&self, bits: u32) -> Vec<u8> {
        let map = self.numbers(tag::COLOR_MAP).unwrap_or_default();
        let entries = (map.len() / 3).min(1 << bits.min(8));
        // The values have 16 bits, but some writers fill in 8-bit ones.
        let shift = if map.iter().any(|&value| value > 255) {
            8
        } else {
            0
        };
        (0..entries)
            .flat_map(|i| [i, i + entries, i + entries * 2])
            .map(|i| (map[i] >> shift) as u8)
            .collect()
    }

    /// Pixels per inch, across and down.
    pub(super) fn dpi(&self) -> Option<(f32, f32)> {
        let scale = match self.number(tag::RESOLUTION_UNIT).unwrap_or(2) {
            2 => 1.0,
            3 => 2.54,
            _ => return None,
        };
        let read = |tag| {
            let value = self.fractions(tag)?.first()? * scale;
            (value > 0.0).then_some(value)
        };
        Some((read(tag::X_RESOLUTION)?, read(tag::Y_RESOLUTION)?))
    }
}
