//! Reading values that do not start or end on byte boundaries.

/// Reads bits from a byte slice, most significant bit first.
///
/// A read past the end returns `None` and does not move the position.
///
/// # Examples
///
/// ```
/// use rupdf_core::BitReader;
///
/// let mut bits = BitReader::new(&[0b1010_0000, 0xFF]);
/// assert_eq!(bits.read_bits(3), Some(0b101));
/// bits.align_to_byte();
/// assert_eq!(bits.read_bits(8), Some(0xFF));
/// assert_eq!(bits.read_bits(1), None);
/// ```
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Index of the byte that holds the next bit; never past the end of `data`.
    byte: usize,
    /// Bits of that byte already read, 0 to 7.
    bit: usize,
}

impl<'a> BitReader<'a> {
    /// Creates a reader at the first bit of `data`.
    #[must_use]
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte: 0,
            bit: 0,
        }
    }

    /// Reads the next `count` bits as an unsigned number.
    ///
    /// Returns `None` if fewer remain or `count` is over 32. Reading 0 bits gives 0.
    pub fn read_bits(&mut self, count: u32) -> Option<u32> {
        let value = self.peek_bits(count)?;
        self.advance(count as usize);
        Some(value)
    }

    /// Like [`BitReader::read_bits`], but leaves the position unchanged.
    #[must_use]
    pub fn peek_bits(&self, count: u32) -> Option<u32> {
        if count > 32 {
            return None;
        }
        // At most 7 + 32 bits, so 5 bytes hold them all.
        let end = self.bit + count as usize;
        let bytes = self.data.get(self.byte..self.byte + end.div_ceil(8))?;
        let gathered = bytes
            .iter()
            .fold(0_u64, |acc, &byte| (acc << 8) | u64::from(byte));
        let value = (gathered >> (bytes.len() * 8 - end)) & ((1_u64 << count) - 1);
        Some(value as u32)
    }

    /// Skips `count` bits, or returns `None` and stays put if fewer remain.
    pub fn skip_bits(&mut self, count: usize) -> Option<()> {
        if count > self.remaining_bits() {
            return None;
        }
        self.advance(count);
        Some(())
    }

    /// Moves forward to the next byte boundary, unless already on one.
    pub fn align_to_byte(&mut self) {
        if self.bit > 0 {
            self.bit = 0;
            self.byte += 1;
        }
    }

    /// Returns the number of bits read so far.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.byte.saturating_mul(8).saturating_add(self.bit)
    }

    /// Returns the number of bits left.
    #[must_use]
    pub const fn remaining_bits(&self) -> usize {
        (self.data.len() - self.byte)
            .saturating_mul(8)
            .saturating_sub(self.bit)
    }

    /// Callers have checked that `count` bits remain.
    fn advance(&mut self, count: usize) {
        let bit = self.bit + count % 8;
        self.byte += count / 8 + bit / 8;
        self.bit = bit % 8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_across_byte_boundaries() {
        let data = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
        let mut bits = BitReader::new(&data);
        assert_eq!(bits.read_bits(4), Some(0x1));
        assert_eq!(bits.read_bits(32), Some(0x2345_6789));
        assert_eq!(bits.position(), 36);
        assert_eq!(bits.remaining_bits(), 12);
        assert_eq!(bits.read_bits(12), Some(0xABC));
        assert_eq!(bits.read_bits(0), Some(0));
        assert_eq!(bits.read_bits(1), None);
    }

    #[test]
    fn failed_reads_do_not_move() {
        let mut bits = BitReader::new(&[0b1100_0001]);
        assert_eq!(bits.read_bits(9), None);
        assert_eq!(bits.read_bits(33), None);
        assert_eq!(bits.skip_bits(9), None);
        assert_eq!(bits.position(), 0);
        assert_eq!(bits.skip_bits(7), Some(()));
        assert_eq!(bits.peek_bits(1), Some(1));
        assert_eq!(bits.read_bits(1), Some(1));
    }

    #[test]
    fn aligning_twice_moves_once() {
        let mut bits = BitReader::new(&[0, 0xFF]);
        bits.align_to_byte();
        assert_eq!(bits.position(), 0);
        assert_eq!(bits.read_bits(1), Some(0));
        bits.align_to_byte();
        bits.align_to_byte();
        assert_eq!(bits.position(), 8);
    }
}
