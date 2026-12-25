use super::Failure;

/// Reads bits from the highest to the lowest of each byte.
///
/// Reading past the end gives zeros; [`check`](Self::check) tells whether that happened.
pub(super) struct Bits<'data> {
    data: &'data [u8],
    position: u64,
    end: u64,
}

impl<'data> Bits<'data> {
    /// Reads all of `data`.
    pub(super) fn new(data: &'data [u8]) -> Self {
        Self::with_length(data, data.len() as u64 * 8)
    }

    /// Reads the first `length` bits of `data`.
    pub(super) fn with_length(data: &'data [u8], length: u64) -> Self {
        Self {
            data,
            position: 0,
            end: length.min(data.len() as u64 * 8),
        }
    }

    /// Returns the next `count` bits, at most 32, without moving past them.
    pub(super) fn peek(&self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let start = usize::try_from(self.position / 8).unwrap_or(usize::MAX);
        let rest = self.data.get(start..).unwrap_or_default();
        let word = match rest.first_chunk::<8>() {
            Some(bytes) => u64::from_be_bytes(*bytes),
            None => {
                let mut bytes = [0; 8];
                bytes[..rest.len()].copy_from_slice(rest);
                u64::from_be_bytes(bytes)
            }
        };
        ((word << (self.position % 8)) >> (64 - count.min(32))) as u32
    }

    pub(super) fn skip(&mut self, count: u32) {
        self.position += u64::from(count);
    }

    /// Reads `count` bits, at most 32.
    pub(super) fn take(&mut self, count: u32) -> u32 {
        let value = self.peek(count);
        self.skip(count);
        value
    }

    pub(super) fn align_to_byte(&mut self) {
        self.position = self.position.next_multiple_of(8);
    }

    pub(super) fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.position)
    }

    /// Fails if more bits were read than there are.
    pub(super) fn check(&self) -> Result<(), Failure> {
        if self.position > self.end {
            return Err(Failure::Damaged("compressed data ends early"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_across_bytes_and_past_the_end() {
        let mut bits = Bits::new(&[0b1010_0101, 0xFF, 0x01]);
        assert_eq!(bits.take(3), 0b101);
        assert_eq!(bits.take(0), 0);
        assert_eq!(bits.take(9), 0b0_0101_1111);
        bits.align_to_byte();
        assert_eq!(bits.remaining(), 8);
        assert_eq!(bits.take(32), 0x0100_0000);
        assert!(bits.check().is_err());
        assert_eq!(bits.take(5), 0);
    }
}
