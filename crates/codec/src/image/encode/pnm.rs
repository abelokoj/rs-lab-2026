//! PBM, PGM, PPM, PAM and PKM encoder.

use std::io::{self, Write};

use super::{AlphaUse, BandEncoder, Rows, Shape, refuse};
use crate::CodecError;
use crate::image::{ImageData, SampleModel};

/// Order in which the pixels of an 8 by 8 cell turn from black to white.
const BAYER: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// What becomes of the samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Samples {
    /// Whole bytes.
    Bytes,
    /// Packed bits that are 1 for black, while the image has 0 for black.
    InvertedBits,
    /// Gray dithered to such bits.
    DitheredBits,
    /// Bytes that are either 0 or 255.
    DitheredBytes,
}

pub(super) struct Encoder<W> {
    rows: Rows,
    shape: Shape,
    samples: Samples,
    /// The number of the next row.
    y: usize,
    line: Vec<u8>,
    out: W,
}

impl<W: Write> Encoder<W> {
    pub(super) fn pnm(out: W, header: &ImageData) -> io::Result<Self> {
        if header.bits_per_component == 1 {
            return Self::pbm(out, header);
        }
        let mut encoder = Self::new(out, header, AlphaUse::OverWhite, Samples::Bytes)?;
        let kind = match encoder.shape.model() {
            SampleModel::Gray => 5,
            SampleModel::Rgb => 6,
            _ => return Err(refuse(CodecError::Unsupported("PNM colors"))),
        };
        let max = (1_u32 << encoder.shape.bits()) - 1;
        write!(
            encoder.out,
            "P{kind}\n{} {}\n{max}\n",
            header.width, header.height
        )?;
        Ok(encoder)
    }

    pub(super) fn pbm(out: W, header: &ImageData) -> io::Result<Self> {
        let samples = if header.bits_per_component == 1 {
            Samples::InvertedBits
        } else {
            Samples::DitheredBits
        };
        let mut encoder = Self::new(out, header, AlphaUse::OverWhite, samples)?;
        if header.model != SampleModel::Gray {
            return Err(refuse(CodecError::Unsupported("PBM colors")));
        }
        write!(encoder.out, "P4\n{} {}\n", header.width, header.height)?;
        Ok(encoder)
    }

    pub(super) fn pam(out: W, header: &ImageData) -> io::Result<Self> {
        let mut encoder = Self::new(out, header, AlphaUse::Straight, Samples::Bytes)?;
        let kind = match encoder.shape.model() {
            SampleModel::Gray => "GRAYSCALE",
            SampleModel::Rgb => "RGB",
            SampleModel::Cmyk => "CMYK",
            SampleModel::Other(_) => "SPOT",
            _ => return Err(refuse(CodecError::Unsupported("PAM colors"))),
        };
        encoder.pam_header(kind)?;
        Ok(encoder)
    }

    pub(super) fn pkm(out: W, header: &ImageData) -> io::Result<Self> {
        let mut encoder = Self::new(out, header, AlphaUse::OverWhite, Samples::DitheredBytes)?;
        if header.model != SampleModel::Cmyk {
            return Err(refuse(CodecError::Unsupported("PKM colors")));
        }
        encoder.pam_header("CMYK")?;
        Ok(encoder)
    }

    fn new(out: W, header: &ImageData, alpha: AlphaUse, samples: Samples) -> io::Result<Self> {
        Ok(Self {
            rows: Rows::new(header)?,
            shape: Shape::new(header, alpha),
            samples,
            y: 0,
            line: Vec::new(),
            out,
        })
    }

    fn pam_header(&mut self, kind: &str) -> io::Result<()> {
        let ImageData { width, height, .. } = self.shape.header;
        let depth = self.shape.samples();
        let max = match self.samples {
            Samples::DitheredBytes => 255,
            _ => (1_u32 << self.shape.bits()) - 1,
        };
        let alpha = if self.shape.has_alpha() { "_ALPHA" } else { "" };
        write!(
            self.out,
            "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH {depth}\nMAXVAL {max}\n\
             TUPLTYPE {kind}{alpha}\nENDHDR\n"
        )
    }
}

impl<W: Write> BandEncoder for Encoder<W> {
    fn write_rows(&mut self, rows: &[u8]) -> io::Result<()> {
        for row in self.rows.split(rows)? {
            let thresholds = &BAYER[self.y % 8];
            self.y += 1;
            self.line.clear();
            if self.samples == Samples::InvertedBits {
                self.line.extend(row.iter().map(|byte| !byte));
                // Bits past the right edge should be 0.
                let spare = (8 - self.shape.header.width % 8) % 8;
                if let Some(last) = self.line.last_mut() {
                    *last &= 0xff << spare;
                }
                self.out.write_all(&self.line)?;
                continue;
            }
            let samples = self.shape.samples();
            // The first byte of a 16-bit sample is precise enough here.
            let step = usize::from(self.shape.bits() / 8);
            let row = self.shape.row(row);
            let is_full = |(x, pixel): (usize, u8)| pixel > thresholds[x % 8] * 4 + 1;
            match self.samples {
                Samples::DitheredBits => {
                    for (i, cell) in row.chunks(8 * step).enumerate() {
                        let mut byte = 0;
                        for (x, &value) in cell.iter().step_by(step).enumerate() {
                            if !is_full((i * 8 + x, value)) {
                                byte |= 0x80 >> x;
                            }
                        }
                        self.line.push(byte);
                    }
                    self.out.write_all(&self.line)?;
                }
                Samples::DitheredBytes => {
                    let values = row.iter().step_by(step).enumerate();
                    self.line.extend(values.map(|(i, &value)| {
                        if is_full((i / samples, value)) {
                            255
                        } else {
                            0
                        }
                    }));
                    self.out.write_all(&self.line)?;
                }
                _ => self.out.write_all(row)?,
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.rows.finish()?;
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{picture, read};
    use super::super::{pam, pbm, pkm, pnm};
    use super::*;
    use crate::image::AlphaMode;

    #[test]
    fn samples_come_back() {
        for bits in [8, 16] {
            for model in [SampleModel::Gray, SampleModel::Rgb] {
                let image = picture(7, 3, bits, model, AlphaMode::None);
                assert_eq!(read(&pnm(&image).unwrap()), image);
                assert_eq!(read(&pam(&image).unwrap()), image);
            }
            let cmyk = picture(7, 3, bits, SampleModel::Cmyk, AlphaMode::Straight);
            assert_eq!(read(&pam(&cmyk).unwrap()), cmyk);
            assert!(pnm(&cmyk).is_err());
        }
        let bits = picture(16, 3, 1, SampleModel::Gray, AlphaMode::None);
        assert_eq!(read(&pnm(&bits).unwrap()), bits);
    }

    #[test]
    fn dithering_keeps_the_average() {
        let mut gray = picture(64, 64, 8, SampleModel::Gray, AlphaMode::None);
        for (level, white) in [(0, 0), (64, 1024), (128, 2048), (255, 4096)] {
            gray.data.fill(level);
            let count: u32 = read(&pbm(&gray).unwrap())
                .data
                .iter()
                .map(|byte| byte.count_ones())
                .sum();
            assert_eq!(count, white);
        }
        let mut cmyk = picture(8, 8, 8, SampleModel::Cmyk, AlphaMode::None);
        for pixel in cmyk.data.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 255, 0, 128]);
        }
        let back = read(&pkm(&cmyk).unwrap());
        assert!(
            back.data
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[..3] == [0, 255, 0])
        );
        let black = back
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] == 255);
        assert_eq!(black.count(), 32);
    }
}
