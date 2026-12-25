//! Reads the portable image formats (PBM, PGM, PPM, PAM) that every reference program can write.

use std::fmt;

/// How the samples of one pixel are to be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Color {
    Gray,
    Rgb,
    Cmyk,
}

/// One page, with 8-bit samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Image {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Samples for each pixel, at least 1.
    pub(crate) channels: usize,
    color: Color,
    /// `width * height * channels` bytes.
    pub(crate) samples: Vec<u8>,
}

impl Image {
    /// Creates an RGB image; `samples` holds three bytes for each pixel.
    #[cfg(test)]
    fn rgb(width: u32, height: u32, samples: Vec<u8>) -> Self {
        Self {
            width,
            height,
            channels: 3,
            color: Color::Rgb,
            samples,
        }
    }

    /// Returns three bytes for each pixel, for showing the page. Alpha is left out.
    pub(crate) fn to_rgb(&self) -> Vec<u8> {
        self.samples
            .chunks_exact(self.channels)
            .flat_map(|pixel| match (self.color, pixel) {
                (Color::Rgb, [r, g, b, ..]) => [*r, *g, *b],
                (Color::Cmyk, [c, m, y, k, ..]) => {
                    [c, m, y].map(|ink| 255 - ink.saturating_add(*k))
                }
                (_, [gray, ..]) => [*gray; 3],
                (_, []) => [0; 3],
            })
            .collect()
    }
}

/// Why a page image cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadImageError(&'static str);

impl fmt::Display for ReadImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ReadImageError {}

/// Iterates over the images that follow one another in a file. Stops after an error.
#[derive(Debug)]
pub(crate) struct Pages<'a> {
    rest: &'a [u8],
}

impl<'a> Pages<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }
}

impl Iterator for Pages<'_> {
    type Item = Result<Image, ReadImageError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rest = self.rest.trim_ascii_start();
        if self.rest.is_empty() {
            return None;
        }
        let mut reader = Reader { rest: self.rest };
        let page = reader.image();
        self.rest = if page.is_ok() { reader.rest } else { &[] };
        Some(page)
    }
}

const CUT_SHORT: ReadImageError = ReadImageError("the image is cut short");
const BAD_HEADER: ReadImageError = ReadImageError("the image header is damaged");

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], ReadImageError> {
        let (taken, rest) = self.rest.split_at_checked(length).ok_or(CUT_SHORT)?;
        self.rest = rest;
        Ok(taken)
    }

    /// Reads up to the next white space, after skipping white space and comments.
    fn token(&mut self) -> Result<&'a [u8], ReadImageError> {
        loop {
            self.rest = self.rest.trim_ascii_start();
            if self.rest.first() != Some(&b'#') {
                break;
            }
            self.line();
        }
        let end = self
            .rest
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(self.rest.len());
        if end == 0 {
            return Err(CUT_SHORT);
        }
        self.take(end)
    }

    fn line(&mut self) -> &'a [u8] {
        let end = self.rest.iter().position(|byte| *byte == b'\n');
        let line = &self.rest[..end.unwrap_or(self.rest.len())];
        self.rest = end
            .and_then(|end| self.rest.get(end + 1..))
            .unwrap_or_default();
        line
    }

    fn number(&mut self) -> Result<u32, ReadImageError> {
        number(self.token()?)
    }

    fn image(&mut self) -> Result<Image, ReadImageError> {
        let magic = self.take(2)?;
        if magic == b"P7" {
            return self.pam();
        }
        let color = match magic {
            b"P1" | b"P2" | b"P4" | b"P5" => Color::Gray,
            b"P3" | b"P6" => Color::Rgb,
            _ => return Err(ReadImageError("not a PBM, PGM, PPM, or PAM image")),
        };
        let channels = if color == Color::Rgb { 3 } else { 1 };
        let (width, height) = (self.number()?, self.number()?);
        let is_bitmap = matches!(magic, b"P1" | b"P4");
        let max = if is_bitmap { 1 } else { self.number()? };
        let count = sample_count(width, height, channels)?;
        let samples = match magic {
            b"P1" => self.text_bits(count)?,
            b"P2" | b"P3" => self.text_samples(count, max)?,
            _ => {
                self.take(1)?; // the single white space that ends the header
                if is_bitmap {
                    self.packed_bits(width, height)?
                } else {
                    self.binary_samples(count, max)?
                }
            }
        };
        Ok(Image {
            width,
            height,
            channels,
            color,
            samples,
        })
    }

    fn pam(&mut self) -> Result<Image, ReadImageError> {
        let (mut width, mut height, mut depth, mut max) = (0, 0, 0, 0);
        let mut color = None;
        loop {
            if self.rest.is_empty() {
                return Err(CUT_SHORT);
            }
            let line = self.line().trim_ascii();
            let split = line.iter().position(u8::is_ascii_whitespace);
            let (key, value) = line.split_at(split.unwrap_or(line.len()));
            let value = value.trim_ascii();
            match key {
                b"ENDHDR" => break,
                b"WIDTH" => width = number(value)?,
                b"HEIGHT" => height = number(value)?,
                b"DEPTH" => depth = number(value)?,
                b"MAXVAL" => max = number(value)?,
                b"TUPLTYPE" => {
                    color = Some(if value.starts_with(b"RGB") {
                        Color::Rgb
                    } else if value.starts_with(b"CMYK") {
                        Color::Cmyk
                    } else {
                        Color::Gray
                    });
                }
                _ => {} // comments and blank lines
            }
        }
        let channels = usize::try_from(depth).map_err(|_| BAD_HEADER)?;
        let count = sample_count(width, height, channels)?;
        Ok(Image {
            width,
            height,
            channels,
            color: color.unwrap_or(match depth {
                0..=2 => Color::Gray,
                3 => Color::Rgb,
                _ => Color::Cmyk,
            }),
            samples: self.binary_samples(count, max)?,
        })
    }

    fn text_bits(&mut self, count: usize) -> Result<Vec<u8>, ReadImageError> {
        // Every sample takes a byte or more, so a false size fails before it allocates.
        if count > self.rest.len() {
            return Err(CUT_SHORT);
        }
        let mut samples = Vec::with_capacity(count);
        while samples.len() < count {
            match self.take(1)? {
                b"0" => samples.push(255),
                b"1" => samples.push(0),
                b"#" => {
                    self.line();
                }
                byte if byte.is_ascii() && byte.trim_ascii().is_empty() => {}
                _ => return Err(ReadImageError("a bitmap sample is not 0 or 1")),
            }
        }
        Ok(samples)
    }

    fn text_samples(&mut self, count: usize, max: u32) -> Result<Vec<u8>, ReadImageError> {
        if count > self.rest.len() {
            return Err(CUT_SHORT);
        }
        let scale = Scale::new(max)?;
        (0..count)
            .map(|_| Ok(scale.to_byte(self.number()?)))
            .collect()
    }

    fn binary_samples(&mut self, count: usize, max: u32) -> Result<Vec<u8>, ReadImageError> {
        let scale = Scale::new(max)?;
        if max > 255 {
            let bytes = self.take(count.checked_mul(2).ok_or(CUT_SHORT)?)?;
            Ok(bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&[high, low]| scale.to_byte((u32::from(high) << 8) | u32::from(low)))
                .collect())
        } else {
            let bytes = self.take(count)?;
            Ok(if max == 255 {
                bytes.to_vec()
            } else {
                bytes
                    .iter()
                    .map(|byte| scale.to_byte(u32::from(*byte)))
                    .collect()
            })
        }
    }

    /// Reads rows of bits, each padded to a whole byte; 1 is black.
    fn packed_bits(&mut self, width: u32, height: u32) -> Result<Vec<u8>, ReadImageError> {
        let columns = usize::try_from(width).map_err(|_| CUT_SHORT)?;
        let rows = usize::try_from(height).map_err(|_| CUT_SHORT)?;
        let stride = columns.div_ceil(8);
        let bytes = self.take(stride.checked_mul(rows).ok_or(CUT_SHORT)?)?;
        Ok(bytes
            .chunks_exact(stride)
            .flat_map(|row| {
                row.iter()
                    .flat_map(|byte| (0..8_u32).map(move |bit| (*byte >> (7 - bit)) & 1))
                    .take(columns)
            })
            .map(|bit| if bit == 1 { 0 } else { 255 })
            .collect())
    }
}

fn number(token: &[u8]) -> Result<u32, ReadImageError> {
    std::str::from_utf8(token)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(BAD_HEADER)
}

fn sample_count(width: u32, height: u32, channels: usize) -> Result<usize, ReadImageError> {
    if width == 0 || height == 0 || channels == 0 {
        return Err(ReadImageError("the image has no pixels"));
    }
    usize::try_from(u64::from(width) * u64::from(height))
        .ok()
        .and_then(|pixels| pixels.checked_mul(channels))
        .ok_or(CUT_SHORT)
}

/// Converts samples from `0..=max` to `0..=255`.
struct Scale {
    max: u32,
}

impl Scale {
    fn new(max: u32) -> Result<Self, ReadImageError> {
        if (1..=65_535).contains(&max) {
            Ok(Self { max })
        } else {
            Err(ReadImageError("the largest sample value is not 1 to 65535"))
        }
    }

    fn to_byte(&self, sample: u32) -> u8 {
        let scaled = (sample.min(self.max) * 255 + self.max / 2) / self.max;
        u8::try_from(scaled).unwrap_or(u8::MAX)
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Image>();
    assert_send_sync::<ReadImageError>();
    assert_send_sync::<Pages<'static>>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn one(bytes: &[u8]) -> Image {
        let mut pages = Pages::new(bytes);
        let image = pages.next().unwrap().unwrap();
        assert!(pages.next().is_none());
        image
    }

    #[test]
    fn reads_every_format() {
        assert_eq!(one(b"P1\n# note\n3 1\n1 01").samples, [0, 255, 0]);
        assert_eq!(one(b"P2 2 1 15 0 15\n").samples, [0, 255]);
        assert_eq!(one(b"P3 1 1 255 1 2 3").samples, [1, 2, 3]);
        assert_eq!(one(b"P4\n9 1\n\x80\x80").samples[..2], [0, 255]);
        assert_eq!(one(b"P4\n9 1\n\x80\x80").samples[8], 0);
        assert_eq!(one(b"P5 2 1 65535\n\xff\xff\x00\x00").samples, [255, 0]);
        assert_eq!(
            one(b"P6 1 1 255\n\x01\x02\x03"),
            Image::rgb(1, 1, vec![1, 2, 3])
        );
        let pam =
            b"P7\nWIDTH 1\nHEIGHT 1\nDEPTH 4\nMAXVAL 255\nTUPLTYPE CMYK\nENDHDR\n\x00\xff\x00\x00";
        assert_eq!(one(pam).to_rgb(), [255, 0, 255]);
    }

    #[test]
    fn reads_pages_that_follow_one_another() {
        let pages: Vec<_> = Pages::new(b"P5 1 1 255\n\x20P5 1 1 255\n\x30").collect();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[1].as_ref().unwrap().samples, [0x30]);
    }

    #[test]
    fn false_sizes_fail_without_allocating() {
        for bytes in [
            &b"P5 4294967295 4294967295 255\n"[..],
            b"P2 4294967295 65535 255\n1",
            b"P4 4294967295 4294967295\n\x00",
            b"P7\nWIDTH 9\nHEIGHT 9\nDEPTH 4294967295\nMAXVAL 255\nENDHDR\n",
            b"P5 0 1 255\n",
            b"P5 1 1 0\n\x00",
            b"P9 1 1",
            b"P7\nWIDTH 1",
        ] {
            assert!(Pages::new(bytes).next().unwrap().is_err(), "{bytes:?}");
        }
    }
}
