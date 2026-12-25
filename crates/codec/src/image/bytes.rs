//! Small readers shared by the image decoders.

/// Byte order of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Endian {
    Little,
    Big,
}

impl Endian {
    /// Reads a 16-bit number at byte `at`.
    pub(super) fn u16(self, data: &[u8], at: usize) -> Option<u16> {
        let bytes = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u16::from_le_bytes(bytes),
            Self::Big => u16::from_be_bytes(bytes),
        })
    }

    /// Reads a 32-bit number at byte `at`.
    pub(super) fn u32(self, data: &[u8], at: usize) -> Option<u32> {
        let bytes = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        })
    }

    /// Reads a 64-bit number at byte `at`.
    pub(super) fn u64(self, data: &[u8], at: usize) -> Option<u64> {
        let bytes = data.get(at..at.checked_add(8)?)?.try_into().ok()?;
        Some(match self {
            Self::Little => u64::from_le_bytes(bytes),
            Self::Big => u64::from_be_bytes(bytes),
        })
    }
}

/// Reads bit fields, most significant bit first.
#[derive(Debug, Clone)]
pub(super) struct Bits<'a> {
    data: &'a [u8],
    /// Position in bits.
    at: usize,
}

impl<'a> Bits<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    /// Starts at byte `at` of `data`.
    pub(super) fn starting_at(data: &'a [u8], at: usize) -> Self {
        Self {
            data,
            at: at.saturating_mul(8),
        }
    }

    /// The next `count` bits, up to 32, without moving. Bits past the end are 0.
    pub(super) fn peek(&self, count: u32) -> u32 {
        let rest = self.data.get(self.at / 8..).unwrap_or_default();
        let word = if let Some(bytes) = rest.first_chunk::<8>() {
            u64::from_be_bytes(*bytes)
        } else {
            let mut bytes = [0; 8];
            bytes[..rest.len()].copy_from_slice(rest);
            u64::from_be_bytes(bytes)
        };
        // At most 7 of the 64 bits are skipped, so the upper 32 are all real.
        ((word << (self.at % 8)) >> 32 >> (32 - count.min(32))) as u32
    }

    /// Moves forward, or returns `None` if that passes the end.
    pub(super) fn skip(&mut self, count: usize) -> Option<()> {
        let at = self.at.checked_add(count)?;
        if at > self.data.len().saturating_mul(8) {
            return None;
        }
        self.at = at;
        Some(())
    }

    /// Reads `count` bits, up to 32.
    pub(super) fn read(&mut self, count: u32) -> Option<u32> {
        let value = self.peek(count);
        self.skip(count as usize)?;
        Some(value)
    }

    /// Reads one bit.
    pub(super) fn flag(&mut self) -> Option<bool> {
        self.read(1).map(|bit| bit != 0)
    }

    /// Moves to the next byte boundary.
    pub(super) fn align(&mut self) {
        self.at = self.at.div_ceil(8) * 8;
    }

    /// The byte that holds the next bit.
    pub(super) fn byte_position(&self) -> usize {
        self.at / 8
    }
}

/// Reads a row of packed samples of 1 to 32 bits.
pub(super) fn samples(row: &[u8], bits: u32) -> impl Iterator<Item = u32> + '_ {
    let mut reader = Bits::new(row);
    std::iter::from_fn(move || reader.read(bits))
}

/// Scales a `bits`-bit sample, up to 16 bits, to 8 bits.
pub(super) fn scale_to_8(value: u32, bits: u32) -> u8 {
    let max = (1_u32 << bits.clamp(1, 16)) - 1;
    ((value.min(max) * 255 + max / 2) / max) as u8
}

/// Converts linear light, where 1 is white, to a 16-bit sRGB sample. NaN becomes 0.
pub(super) fn linear_to_srgb(value: f32) -> u16 {
    let value = if value > 0.0 { value.min(1.0) } else { 0.0 };
    let curved = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (curved * 65_535.0 + 0.5) as u16
}

/// Widens a 16-bit floating-point number.
pub(super) fn half_to_f32(half: u16) -> f32 {
    let mantissa = f32::from(half & 0x3ff);
    let size = match half >> 10 & 0x1f {
        0 => mantissa / 16_777_216.0,
        31 if mantissa > 0.0 => f32::NAN,
        31 => f32::INFINITY,
        exponent => (1024.0 + mantissa) * (f32::from(exponent) - 25.0).exp2(),
    };
    if half & 0x8000 == 0 { size } else { -size }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_are_read_from_the_top() {
        let mut bits = Bits::new(&[0b1010_0101, 0xff, 0x00, 0x12, 0x34]);
        assert_eq!(bits.read(3), Some(0b101));
        assert_eq!(bits.read(32), Some(0x2ff8_0091));
        assert_eq!(bits.read(5), Some(0x14));
        assert_eq!(bits.read(1), None);
    }

    #[test]
    fn numbers_past_the_end_are_none() {
        assert_eq!(Endian::Big.u16(&[1], 0), None);
        assert_eq!(Endian::Little.u32(&[1, 0, 0, 0], 0), Some(1));
        assert_eq!(Endian::Little.u64(&[0; 8], usize::MAX), None);
    }

    #[test]
    fn packed_samples_are_split() {
        assert_eq!(samples(&[0x1b], 2).collect::<Vec<_>>(), [0, 1, 2, 3]);
        assert_eq!(samples(&[1, 2, 3], 16).collect::<Vec<_>>(), [0x102]);
    }

    #[test]
    fn linear_light_is_curved() {
        assert_eq!(linear_to_srgb(0.0), 0);
        assert_eq!(linear_to_srgb(1.0), 65_535);
        assert_eq!(linear_to_srgb(9.0), 65_535);
        assert_eq!(linear_to_srgb(f32::NAN), 0);
        // Middle gray, 18 % of the light, is a little under half.
        assert_eq!(linear_to_srgb(0.18) >> 8, 118);
    }

    #[test]
    fn half_floats_are_widened() {
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0xb800), -0.5);
        assert_eq!(half_to_f32(0x0001), 2.0_f32.powi(-24));
        assert_eq!(half_to_f32(0x7c00), f32::INFINITY);
        assert!(half_to_f32(0x7c01).is_nan());
    }

    #[test]
    fn samples_scale_to_the_full_range() {
        assert_eq!(scale_to_8(3, 2), 255);
        assert_eq!(scale_to_8(1, 4), 17);
        assert_eq!(scale_to_8(65_535, 16), 255);
    }
}
