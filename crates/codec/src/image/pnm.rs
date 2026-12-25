//! PBM, PGM, PPM, PAM and PFM decoder.

use super::bytes::{Endian, linear_to_srgb};
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, packed_stride,
};
use crate::CodecError;

const SHORT: CodecError = CodecError::Corrupt("PNM data ends too soon");

/// How samples are stored.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Storage {
    /// Digits 0 and 1, where 1 is black.
    BitText,
    /// Decimal numbers.
    Text,
    /// Packed bits, where 1 is black.
    Bits,
    /// One byte per sample, or two big-endian ones if the largest value needs them.
    Bytes,
    /// Floating point, bottom row first.
    Floats(Endian),
}

/// The header of one image.
#[derive(Debug, Clone)]
struct Header {
    storage: Storage,
    width: u32,
    height: u32,
    /// Largest sample value.
    max: u32,
    model: SampleModel,
    alpha: AlphaMode,
    /// Where the samples start.
    data_at: usize,
}

/// Whether the data starts like a PNM file.
pub(super) fn is_pnm(data: &[u8]) -> bool {
    matches!(
        data,
        [
            b'P',
            b'1'..=b'7' | b'F' | b'f',
            b' ' | b'\t' | b'\r' | b'\n' | b'#',
            ..
        ]
    )
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let first = Header::read(data, 0)?;
    let mut frames = 1;
    let mut at = first.end(data);
    while let Some(next) = next_image(data, at) {
        frames += 1;
        at = next.end(data);
    }
    Ok(ImageInfo {
        format: ImageFormat::Pnm,
        width: first.width,
        height: first.height,
        frames,
        bits_per_component: first.depth(),
        model: first.model,
        dpi: None,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let mut header = Header::read(data, 0)?;
    for _ in 0..options.frame {
        header = next_image(data, header.end(data)).ok_or(CodecError::Corrupt("no such frame"))?;
    }
    let mut image = ImageData::new(
        header.width,
        header.height,
        header.depth(),
        header.model.clone(),
        header.alpha,
        options.limit,
    )?;
    let error = header.fill(data, &mut image).err();
    Ok(DecodedImage { image, error })
}

/// Reads the header at or after `at`, if another image follows there.
fn next_image(data: &[u8], at: usize) -> Option<Header> {
    let rest = data.get(at..)?;
    let at = at + rest.iter().position(|byte| !byte.is_ascii_whitespace())?;
    if is_pnm(&data[at..]) {
        Header::read(data, at).ok()
    } else {
        None
    }
}

/// Splits text into words. Comments run from `#` to the end of the line.
#[derive(Debug, Clone)]
struct Words<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Words<'a> {
    fn skip_space(&mut self) {
        while let Some(&byte) = self.data.get(self.at) {
            if byte == b'#' {
                while self.data.get(self.at).is_some_and(|&byte| byte != b'\n') {
                    self.at += 1;
                }
            } else if byte.is_ascii_whitespace() {
                self.at += 1;
            } else {
                break;
            }
        }
    }

    fn next(&mut self) -> Option<&'a [u8]> {
        self.skip_space();
        let start = self.at;
        while self
            .data
            .get(self.at)
            .is_some_and(|&byte| !byte.is_ascii_whitespace() && byte != b'#')
        {
            self.at += 1;
        }
        (self.at > start).then(|| &self.data[start..self.at])
    }

    fn number(&mut self) -> Option<u32> {
        std::str::from_utf8(self.next()?).ok()?.parse().ok()
    }

    /// A digit of a plain PBM image. Spaces between them are optional.
    fn bit(&mut self) -> Option<bool> {
        self.skip_space();
        let byte = *self.data.get(self.at)?;
        self.at += 1;
        match byte {
            b'0' => Some(false),
            b'1' => Some(true),
            _ => None,
        }
    }
}

impl Header {
    /// Reads the header that starts at `at`.
    fn read(data: &[u8], at: usize) -> Result<Self, CodecError> {
        const BAD: CodecError = CodecError::Corrupt("PNM header");

        let kind = *data.get(at + 1).ok_or(BAD)?;
        let mut words = Words { data, at: at + 2 };
        if kind == b'7' {
            return Self::read_pam(words).ok_or(BAD);
        }
        let (Some(width), Some(height)) = (words.number(), words.number()) else {
            return Err(BAD);
        };
        let model = match kind {
            b'3' | b'6' | b'F' => SampleModel::Rgb,
            _ => SampleModel::Gray,
        };
        let mut max = 1;
        let storage = match kind {
            b'1' => Storage::BitText,
            b'4' => Storage::Bits,
            b'F' | b'f' => {
                let scale: f32 = words
                    .next()
                    .and_then(|word| std::str::from_utf8(word).ok()?.parse().ok())
                    .ok_or(BAD)?;
                Storage::Floats(if scale < 0.0 {
                    Endian::Little
                } else {
                    Endian::Big
                })
            }
            _ => {
                max = words.number().ok_or(BAD)?;
                if matches!(kind, b'2' | b'3') {
                    Storage::Text
                } else {
                    Storage::Bytes
                }
            }
        };
        if !(1..=65_535).contains(&max) {
            return Err(BAD);
        }
        Ok(Self {
            storage,
            width,
            height,
            max,
            model,
            alpha: AlphaMode::None,
            // One white space character ends the header.
            data_at: words.at + 1,
        })
    }

    fn read_pam(mut words: Words<'_>) -> Option<Self> {
        let (mut width, mut height, mut depth, mut max) = (None, None, None, None);
        let mut kind: &[u8] = b"";
        loop {
            match words.next()? {
                b"WIDTH" => width = words.number(),
                b"HEIGHT" => height = words.number(),
                b"DEPTH" => depth = words.number(),
                b"MAXVAL" => max = words.number(),
                b"TUPLTYPE" => kind = words.next()?,
                b"ENDHDR" => break,
                _ => return None,
            }
        }
        let depth = u8::try_from(depth?).ok().filter(|&depth| depth > 0)?;
        let max = max.filter(|max| (1..=65_535).contains(max))?;
        let (model, has_alpha) = match (kind, depth) {
            (b"CMYK", 4) => (SampleModel::Cmyk, false),
            (b"CMYK_ALPHA", 5) => (SampleModel::Cmyk, true),
            (_, 1) => (SampleModel::Gray, false),
            (_, 2) => (SampleModel::Gray, true),
            (_, 3) => (SampleModel::Rgb, false),
            (_, 4) => (SampleModel::Rgb, true),
            (kind, _) if kind.ends_with(b"_ALPHA") => (SampleModel::Other(depth - 1), true),
            _ => (SampleModel::Other(depth), false),
        };
        Some(Self {
            storage: Storage::Bytes,
            width: width?,
            height: height?,
            max,
            model,
            alpha: if has_alpha {
                AlphaMode::Straight
            } else {
                AlphaMode::None
            },
            data_at: words.at + 1,
        })
    }

    /// Bits per sample of the decoded image.
    fn depth(&self) -> u8 {
        match self.storage {
            Storage::BitText | Storage::Bits => 1,
            Storage::Floats(_) => 16,
            Storage::Text | Storage::Bytes if self.max > 255 => 16,
            Storage::Text | Storage::Bytes => 8,
        }
    }

    fn samples(&self) -> usize {
        self.model.components() + usize::from(self.alpha != AlphaMode::None)
    }

    /// Bytes per row in the file, for binary formats.
    fn stride(&self) -> Result<usize, CodecError> {
        let bits = match self.storage {
            Storage::Floats(_) => 32,
            _ => self.depth(),
        };
        packed_stride(self.width, self.samples(), bits)
    }

    /// The position after the samples, or past the end of the data if they are incomplete.
    fn end(&self, data: &[u8]) -> usize {
        let rows = self.height as usize;
        let count = (self.width as usize)
            .saturating_mul(rows)
            .saturating_mul(self.samples());
        let mut words = Words {
            data,
            at: self.data_at,
        };
        match self.storage {
            // Counting up to the end of the data at most.
            Storage::BitText => {
                if (0..count).all(|_| words.bit().is_some()) {
                    words.at
                } else {
                    usize::MAX
                }
            }
            Storage::Text => {
                if (0..count).all(|_| words.next().is_some()) {
                    words.at
                } else {
                    usize::MAX
                }
            }
            _ => self.stride().map_or(usize::MAX, |stride| {
                stride.saturating_mul(rows).saturating_add(self.data_at)
            }),
        }
    }

    /// Reads the samples into `image`, stopping at the first that is missing.
    fn fill(&self, data: &[u8], image: &mut ImageData) -> Result<(), CodecError> {
        let mut words = Words {
            data,
            at: self.data_at,
        };
        let stride = self.stride()?;
        let height = self.height as usize;
        let mut file_rows = data
            .get(self.data_at..)
            .unwrap_or_default()
            .chunks(stride)
            .take(height);
        for y in 0..height {
            let y = match self.storage {
                Storage::Floats(_) => height - 1 - y,
                _ => y,
            };
            let start = y * image.stride;
            let out = &mut image.data[start..start + image.stride];
            match self.storage {
                Storage::BitText => {
                    out.fill(0xff);
                    for x in 0..self.width as usize {
                        if words.bit().ok_or(SHORT)? {
                            out[x / 8] &= !(0x80 >> (x % 8));
                        }
                    }
                }
                Storage::Text => {
                    let bytes = if self.max > 255 { 2 } else { 1 };
                    for sample in out.chunks_exact_mut(bytes) {
                        self.store(words.number().ok_or(SHORT)?, sample);
                    }
                }
                Storage::Bits => {
                    let row = file_rows.next().ok_or(SHORT)?;
                    for (to, &from) in out.iter_mut().zip(row) {
                        *to = !from;
                    }
                    check_row(row, stride)?;
                }
                Storage::Bytes => {
                    let row = file_rows.next().ok_or(SHORT)?;
                    if matches!(self.max, 255 | 65_535) {
                        out[..row.len()].copy_from_slice(row);
                    } else {
                        let bytes = if self.max > 255 { 2 } else { 1 };
                        for (to, from) in out.chunks_exact_mut(bytes).zip(row.chunks_exact(bytes)) {
                            let value = from
                                .iter()
                                .fold(0, |value, &byte| value << 8 | u32::from(byte));
                            self.store(value, to);
                        }
                    }
                    check_row(row, stride)?;
                }
                Storage::Floats(endian) => {
                    let row = file_rows.next().ok_or(SHORT)?;
                    for (i, to) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let bits = endian.u32(row, i * 4).ok_or(SHORT)?;
                        // PFM holds linear light.
                        let sample = linear_to_srgb(f32::from_bits(bits));
                        to.copy_from_slice(&sample.to_be_bytes());
                    }
                }
            }
        }
        Ok(())
    }

    /// Scales a value to the full range of an 8-bit or 16-bit sample.
    fn store(&self, value: u32, to: &mut [u8]) {
        let value = value.min(self.max);
        if let [high, low] = to {
            let scaled = (value * 65_535 + self.max / 2) / self.max;
            [*high, *low] = (scaled as u16).to_be_bytes();
        } else {
            to[0] = ((value * 255 + self.max / 2) / self.max) as u8;
        }
    }
}

/// Fails for a last row that is cut short.
fn check_row(row: &[u8], stride: usize) -> Result<(), CodecError> {
    if row.len() == stride {
        Ok(())
    } else {
        Err(SHORT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{decode_image, detect, info};

    fn read(file: &[u8]) -> ImageData {
        decode_image(file, &DecodeOptions::default()).unwrap()
    }

    #[test]
    fn text_and_binary_files_agree() {
        let text = read(b"P2 # a comment\n2 2\n15\n0 15 5\n10");
        assert_eq!(text.data, [0, 255, 85, 170]);
        assert_eq!(read(b"P5 2 2 15\n\x00\x0f\x05\x0a"), text);
        let bits = read(b"P1\n3 2\n1 0 1\n010");
        assert_eq!(bits.bits_per_component, 1);
        assert_eq!(bits.data, [0b0101_1111, 0b1011_1111]);
        let packed = read(b"P4 3 2 \xa0\x40");
        assert_eq!(packed.data, bits.data);
    }

    #[test]
    fn wide_samples_stay_wide() {
        let image = read(b"P6 1 1 65535\n\x01\x02\x03\x04\x05\x06");
        assert_eq!(image.bits_per_component, 16);
        assert_eq!(image.data, [1, 2, 3, 4, 5, 6]);
        assert_eq!(read(b"P2 1 1 1000 500").data, 32_768_u16.to_be_bytes());
    }

    #[test]
    fn pam_names_its_colors() {
        let header = b"P7\nWIDTH 1\nHEIGHT 1\nDEPTH 4\nMAXVAL 255\n";
        let mut file = header.to_vec();
        file.extend(b"TUPLTYPE CMYK\nENDHDR\n\x01\x02\x03\x04");
        assert_eq!(read(&file).model, SampleModel::Cmyk);
        let mut file = header.to_vec();
        file.extend(b"TUPLTYPE RGB_ALPHA\nENDHDR\n\x01\x02\x03\x04");
        assert_eq!(read(&file).alpha, AlphaMode::Straight);
        assert_eq!(read(&file).data, [1, 2, 3, 4]);
    }

    #[test]
    fn floats_start_at_the_bottom() {
        let mut file = b"Pf 1 2 -1.0\n".to_vec();
        file.extend(1.0_f32.to_le_bytes());
        file.extend(0.0_f32.to_le_bytes());
        assert_eq!(detect(&file), Some(ImageFormat::Pnm));
        assert_eq!(read(&file).data, [0, 0, 255, 255]);
    }

    #[test]
    fn files_can_hold_several_images() {
        let file = b"P5 1 1 255\n\x07\nP2 1 1 255 8\nP5 1 1 255\n\x09";
        assert_eq!(info(file).unwrap().frames, 3);
        for (frame, value) in [7, 8, 9].into_iter().enumerate() {
            let options = DecodeOptions {
                frame,
                ..DecodeOptions::default()
            };
            assert_eq!(decode_image(file, &options).unwrap().data, [value]);
        }
    }

    #[test]
    fn short_and_huge_files_are_handled() {
        let cut = decode(b"P5 2 2 255\n\x07\x08\x09", &DecodeOptions::default()).unwrap();
        assert_eq!(cut.image.data, [7, 8, 9, 0]);
        assert!(cut.error.is_some());
        let huge = decode(b"P5 4000000000 4000000000 255\n", &DecodeOptions::default());
        assert_eq!(huge.err(), Some(CodecError::LimitExceeded));
        assert!(info(b"P1 4000000000 4000000000\n1").is_ok());
        assert!(info(b"P7\nWIDTH 1\n").is_err());
        assert!(info(b"P2 1 1 0 1").is_err());
    }
}
