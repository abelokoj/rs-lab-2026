//! Bit reader, most significant bit first, for the fax and JBIG2 decoders.

/// Reads bits from a byte slice. Bits past the end read as zero in [`Bits::peek`].
#[derive(Debug, Clone)]
pub(crate) struct Bits<'a> {
    data: &'a [u8],
    /// Position in bits; never past the end of `data`.
    pos: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bits left to read.
    pub(crate) fn remaining(&self) -> usize {
        self.data.len() * 8 - self.pos
    }

    /// The next `n` bits, at most 32, without consuming them.
    pub(crate) fn peek(&self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let tail = self.data.get(self.pos / 8..).unwrap_or_default();
        let bytes = tail.first_chunk::<8>().copied().unwrap_or_else(|| {
            let mut padded = [0; 8];
            padded[..tail.len()].copy_from_slice(tail);
            padded
        });
        let window = u64::from_be_bytes(bytes) << (self.pos % 8);
        (window >> (64 - n.min(32))) as u32
    }

    /// Skips `n` bits, stopping at the end of the data.
    pub(crate) fn skip(&mut self, n: usize) {
        self.pos += n.min(self.remaining());
    }

    /// Reads `n` bits, at most 32, or `None` when fewer are left.
    pub(crate) fn read(&mut self, n: u32) -> Option<u32> {
        if self.remaining() < n as usize {
            return None;
        }
        let value = self.peek(n);
        self.skip(n as usize);
        Some(value)
    }

    /// Moves forward to the next byte boundary, unless already on one.
    pub(crate) fn align(&mut self) {
        self.pos = self.pos.next_multiple_of(8);
    }

    /// Bytes read so far, counting a partly read byte as read.
    pub(crate) fn byte_position(&self) -> usize {
        self.pos.div_ceil(8)
    }

    /// Aligns, then takes the next `n` bytes, or `None` when fewer are left.
    pub(crate) fn take_bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        self.align();
        let start = self.pos / 8;
        let bytes = self.data.get(start..start.checked_add(n)?)?;
        self.pos += n * 8;
        Some(bytes)
    }

    /// Aligns, then returns everything not yet read.
    pub(crate) fn rest(&mut self) -> &'a [u8] {
        self.align();
        self.data.get(self.pos / 8..).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_across_bytes_and_pads_with_zeros() {
        let mut bits = Bits::new(&[0b1010_0101, 0xFF]);
        assert_eq!(bits.read(3), Some(0b101));
        assert_eq!(bits.peek(32), 0b0010_1111_1111_1000 << 16);
        assert_eq!(bits.read(14), None);
        assert_eq!(bits.read(13), Some(0b0_0101_1111_1111));
        assert_eq!((bits.remaining(), bits.peek(8)), (0, 0));
    }

    #[test]
    fn takes_whole_bytes_after_aligning() {
        let mut bits = Bits::new(&[1, 2, 3]);
        bits.skip(1);
        assert_eq!(bits.take_bytes(usize::MAX), None);
        assert_eq!(bits.take_bytes(1), Some(&[2][..]));
        assert_eq!(bits.byte_position(), 2);
        assert_eq!(bits.rest(), &[3]);
    }
}
