//! The parts of EXIF metadata that change how an image is shown.

use super::ImageData;
use super::bytes::Endian;

/// Orientation and resolution from EXIF metadata.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Exif {
    /// 1 to 8, where 1 means upright.
    pub(super) orientation: u8,
    pub(super) dpi: Option<(f32, f32)>,
}

impl Default for Exif {
    fn default() -> Self {
        Self {
            orientation: 1,
            dpi: None,
        }
    }
}

impl Exif {
    /// Reads EXIF data, with or without its `Exif` prefix. Anything unreadable is left out.
    pub(super) fn parse(data: &[u8]) -> Self {
        let data = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
        let mut exif = Self::default();
        let endian = match data.get(..4) {
            Some(b"II\x2a\0") => Endian::Little,
            Some(b"MM\0\x2a") => Endian::Big,
            _ => return exif,
        };
        let offset = |at| usize::try_from(endian.u32(data, at)?).ok();
        let Some(directory) = offset(4) else {
            return exif;
        };
        let count = endian.u16(data, directory).unwrap_or(0);
        let rational = |at: usize| {
            let at = offset(at)?;
            let top = endian.u32(data, at)?;
            let bottom = endian.u32(data, at.checked_add(4)?)?;
            Some(top as f32 / bottom as f32).filter(|n| n.is_finite() && *n > 0.0)
        };
        let (mut x, mut y, mut unit) = (None, None, 2);
        for i in 0..usize::from(count) {
            // `directory` is below the length of the data, so this cannot overflow.
            let entry = directory + 2 + i * 12;
            let Some(tag) = endian.u16(data, entry) else {
                break;
            };
            let short = endian.u16(data, entry + 8);
            match tag {
                0x0112 => {
                    if let Some(value @ 1..=8) = short {
                        exif.orientation = value as u8;
                    }
                }
                0x011a => x = rational(entry + 8),
                0x011b => y = rational(entry + 8),
                0x0128 => unit = short.unwrap_or(2),
                _ => {}
            }
        }
        let scale = match unit {
            2 => 1.0,
            3 => 2.54,
            _ => return exif,
        };
        exif.dpi = x.zip(y).map(|(x, y)| (x * scale, y * scale));
        exif
    }

    /// Copies the values to an image. A resolution that the image already has is kept.
    pub(super) fn apply(self, image: &mut ImageData) {
        image.orientation = self.orientation;
        image.dpi = image.dpi.or(self.dpi);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// EXIF data that says orientation 6 and 72 x 144 dpi.
    pub(in crate::image) fn sample() -> Vec<u8> {
        let mut data = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x03".to_vec();
        data.extend(*b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0");
        data.extend(*b"\x01\x1a\0\x05\0\0\0\x01\0\0\0\x32");
        data.extend(*b"\x01\x1b\0\x05\0\0\0\x01\0\0\0\x3a");
        data.extend(*b"\0\0\0\0");
        data.extend(*b"\0\0\0\x48\0\0\0\x01\0\0\0\x90\0\0\0\x01");
        data
    }

    #[test]
    fn orientation_and_resolution_are_read() {
        let exif = Exif::parse(&sample());
        assert_eq!(exif.orientation, 6);
        assert_eq!(exif.dpi, Some((72.0, 144.0)));
    }

    #[test]
    fn cut_short_data_gives_defaults() {
        let data = sample();
        for end in 0..data.len() {
            let exif = Exif::parse(&data[..end]);
            assert!((1..=8).contains(&exif.orientation));
        }
        assert_eq!(Exif::parse(b"II\x2a\0\xff\xff\xff\xff"), Exif::default());
    }
}
