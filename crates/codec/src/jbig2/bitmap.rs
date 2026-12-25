//! Bitmaps with one bit per pixel, and the limits on making them.

use crate::CodecError;

/// Memory for symbols, regions and other working data besides the page itself.
const MAX_MEMORY: usize = 512 * 1024 * 1024;
/// Pixels decoded plus bytes combined, in total.
const MAX_WORK: u64 = 1 << 32;

/// What decoding one page may still use.
pub(super) struct Budget {
    memory: usize,
    work: u64,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            memory: MAX_MEMORY,
            work: MAX_WORK,
        }
    }

    pub(super) fn use_memory(&mut self, bytes: usize) -> Result<(), CodecError> {
        self.memory = self
            .memory
            .checked_sub(bytes)
            .ok_or(CodecError::LimitExceeded)?;
        Ok(())
    }

    pub(super) fn use_work(&mut self, units: usize) -> Result<(), CodecError> {
        self.work = self
            .work
            .checked_sub(units as u64)
            .ok_or(CodecError::LimitExceeded)?;
        Ok(())
    }

    /// Makes a bitmap of white pixels.
    pub(super) fn bitmap(&mut self, width: u32, height: u32) -> Result<Bitmap, CodecError> {
        self.use_memory(size_of::<Bitmap>())?;
        let bitmap = Bitmap::new(width, height, self.memory)?;
        self.memory -= bitmap.data.len();
        Ok(bitmap)
    }

    /// Drops a bitmap that this budget made.
    pub(super) fn release(&mut self, bitmap: Bitmap) {
        self.memory += size_of::<Bitmap>() + bitmap.data.len();
    }
}

/// How pixels join those already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operator {
    Or,
    And,
    Xor,
    Xnor,
    Replace,
}

impl Operator {
    pub(super) fn from_bits(bits: u32) -> Self {
        match bits {
            0 => Self::Or,
            1 => Self::And,
            2 => Self::Xor,
            3 => Self::Xnor,
            _ => Self::Replace,
        }
    }

    fn apply(self, below: u8, above: u8) -> u8 {
        match self {
            Self::Or => below | above,
            Self::And => below & above,
            Self::Xor => below ^ above,
            Self::Xnor => !(below ^ above),
            Self::Replace => above,
        }
    }
}

/// A bitmap with 1 for black, the leftmost pixel in the highest bit, and rows of whole bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Bitmap {
    width: u32,
    height: u32,
    stride: usize,
    data: Vec<u8>,
}

impl Bitmap {
    /// Makes a white bitmap of at most `limit` bytes.
    pub(super) fn new(width: u32, height: u32, limit: usize) -> Result<Self, CodecError> {
        let stride = width.div_ceil(8) as usize;
        let size = stride
            .checked_mul(height as usize)
            .filter(|&size| size <= limit)
            .ok_or(CodecError::LimitExceeded)?;
        Ok(Self {
            width,
            height,
            stride,
            data: vec![0; size],
        })
    }

    /// Wraps rows that already have the right layout; missing bytes are white.
    pub(super) fn from_rows(width: u32, height: u32, mut data: Vec<u8>) -> Self {
        let stride = width.div_ceil(8) as usize;
        data.resize(stride * height as usize, 0);
        Self {
            width,
            height,
            stride,
            data,
        }
    }

    pub(super) fn width(&self) -> u32 {
        self.width
    }

    pub(super) fn height(&self) -> u32 {
        self.height
    }

    pub(super) fn into_data(self) -> Vec<u8> {
        self.data
    }

    pub(super) fn fill_black(&mut self) {
        self.data.fill(0xFF);
    }

    /// Changes the height. New rows hold `fill` in each byte.
    pub(super) fn set_height(
        &mut self,
        height: u32,
        fill: u8,
        limit: usize,
    ) -> Result<(), CodecError> {
        let size = self
            .stride
            .checked_mul(height as usize)
            .filter(|&size| size <= limit)
            .ok_or(CodecError::LimitExceeded)?;
        self.data.resize(size, fill);
        self.height = height;
        Ok(())
    }

    /// The bytes of a row, or nothing if it lies outside.
    fn row(&self, y: i64) -> &[u8] {
        usize::try_from(y)
            .ok()
            .filter(|_| y < i64::from(self.height))
            .and_then(|y| self.data.get(y * self.stride..(y + 1) * self.stride))
            .unwrap_or_default()
    }

    /// The pixel at (x, y): 1 for black, 0 for white or outside.
    pub(super) fn pixel(&self, x: i64, y: i64) -> u8 {
        if x < 0 || x >= i64::from(self.width) {
            return 0;
        }
        let byte = self.row(y).get((x / 8) as usize).copied().unwrap_or(0);
        (byte >> (7 - x % 8)) & 1
    }

    /// Copies part of row `y`, from `x` on, into `pixels`, one byte for each pixel.
    pub(super) fn unpack(&self, x: i64, y: i64, pixels: &mut [u8]) {
        for (x, pixel) in (x..).zip(pixels) {
            *pixel = self.pixel(x, y);
        }
    }

    /// Stores row `y` from one byte for each pixel, 0 or 1.
    pub(super) fn pack(&mut self, y: u32, pixels: &[u8]) {
        let start = y as usize * self.stride;
        let row = self.data.get_mut(start..start + self.stride);
        for (byte, group) in row.unwrap_or_default().iter_mut().zip(pixels.chunks(8)) {
            let bits = group.iter().fold(0_u8, |bits, &pixel| (bits << 1) | pixel);
            *byte = bits << (8 - group.len());
        }
    }

    /// Draws `source` with its top left pixel at (x, y), leaving out what falls outside.
    pub(super) fn combine(
        &mut self,
        source: &Self,
        x: i64,
        y: i64,
        operator: Operator,
        budget: &mut Budget,
    ) -> Result<(), CodecError> {
        let left = x.max(0);
        let right = (x + i64::from(source.width)).min(self.width.into());
        let top = y.max(0);
        let bottom = (y + i64::from(source.height)).min(self.height.into());
        if left >= right || top >= bottom {
            return Ok(());
        }
        let (first, last) = ((left / 8) as usize, ((right - 1) / 8) as usize);
        budget.use_work((last - first + 1).saturating_mul((bottom - top) as usize))?;
        for row_y in top..bottom {
            let from = source.row(row_y - y);
            let start = row_y as usize * self.stride;
            let Some(to) = self.data.get_mut(start + first..=start + last) else {
                break;
            };
            for (place, byte) in (first as i64..).zip(to) {
                // The source bits that line up with this byte may span two bytes.
                let offset = place * 8 - x;
                let at = |i: i64| {
                    let byte = usize::try_from(i).ok().and_then(|i| from.get(i));
                    u16::from(byte.copied().unwrap_or(0))
                };
                let pair = (at(offset.div_euclid(8)) << 8) | at(offset.div_euclid(8) + 1);
                let above = (pair >> (8 - offset.rem_euclid(8))) as u8;
                let mut mask = 0xFF_u8;
                if place * 8 < left {
                    mask &= 0xFF_u8 >> (left % 8);
                }
                if place * 8 + 8 > right {
                    mask &= 0xFF_u8 << (8 - right % 8);
                }
                *byte = (*byte & !mask) | (operator.apply(*byte, above) & mask);
            }
        }
        Ok(())
    }

    /// Copies row `y - 1` to row `y`, or whitens row 0.
    pub(super) fn repeat_row(&mut self, y: u32) {
        let start = y as usize * self.stride;
        match start.checked_sub(self.stride) {
            Some(above) if start < self.data.len() => self.data.copy_within(above..start, start),
            Some(_) => {}
            None => self.data.iter_mut().take(self.stride).for_each(|b| *b = 0),
        }
    }

    /// Copies a rectangle; what lies outside this bitmap is white.
    pub(super) fn crop(
        &self,
        x: i64,
        y: i64,
        width: u32,
        height: u32,
        budget: &mut Budget,
    ) -> Result<Self, CodecError> {
        let mut part = budget.bitmap(width, height)?;
        part.combine(self, -x, -y, Operator::Replace, budget)?;
        Ok(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(rows: &[&str]) -> Bitmap {
        let width = rows[0].len() as u32;
        let mut bitmap = Bitmap::new(width, rows.len() as u32, 1000).unwrap();
        for (y, row) in (0..).zip(rows) {
            let pixels: Vec<u8> = row.bytes().map(|b| u8::from(b == b'#')).collect();
            bitmap.pack(y, &pixels);
        }
        bitmap
    }

    #[test]
    fn combining_matches_a_pixel_by_pixel_model() {
        let source = bitmap(&["##.#..##.#.", ".#.##.#...#", "###...#.#.#"]);
        let page = bitmap(&["#.#.#.#.#.#.#.#.#.#."; 6]);
        let operators = [
            Operator::Or,
            Operator::And,
            Operator::Xor,
            Operator::Xnor,
            Operator::Replace,
        ];
        for operator in operators {
            for (x, y) in [(0, 0), (3, 1), (-4, -1), (12, 4), (8, 2), (-20, 0), (0, 9)] {
                let mut result = page.clone();
                let mut budget = Budget::new();
                result
                    .combine(&source, x, y, operator, &mut budget)
                    .unwrap();
                for (px, py) in (0..20).flat_map(|px| (0..6).map(move |py| (px, py))) {
                    let inside = (0..11).contains(&(px - x)) && (0..3).contains(&(py - y));
                    let below = page.pixel(px, py);
                    let expected = if inside {
                        operator.apply(below, source.pixel(px - x, py - y)) & 1
                    } else {
                        below
                    };
                    let place = (operator, x, y, px, py);
                    assert_eq!(result.pixel(px, py), expected, "{place:?}");
                }
            }
        }
    }

    #[test]
    fn sizes_are_limited() {
        let mut budget = Budget::new();
        assert!(budget.bitmap(u32::MAX, u32::MAX).is_err());
        let bitmap = budget.bitmap(1 << 16, 1 << 15).unwrap();
        assert!(budget.bitmap(1 << 16, 1 << 16).is_err());
        budget.release(bitmap);
        assert!(budget.bitmap(1 << 16, (1 << 16) - 1).is_ok());
    }
}
