//! Compression schemes that only TIFF files use: `ThunderScan` and SGI `LogLuv`.
//!
//! `PackBits` is in [`decode_packbits`](crate::decode_packbits).

use crate::{CodecError, Decoded};

const TRUNCATED: CodecError = CodecError::Corrupt("image data ends too soon");

/// Decodes `ThunderScan` data, TIFF compression 32809.
///
/// The result has 4 bits per pixel, the left one in the high half of each byte, and each row
/// starts on a new byte. Rows are decoded until the data ends or the next one would exceed `limit`
/// bytes. A row cut off by the end of the data is filled up with zeros.
#[must_use]
pub fn decode_thunderscan(data: &[u8], width: u32, limit: usize) -> Decoded {
    /// Changes to the last pixel, or `None` for no pixel.
    const TWO_BITS: [Option<u8>; 4] = [Some(0), Some(1), None, Some(15)];
    const THREE_BITS: [Option<u8>; 8] = [
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        None,
        Some(13),
        Some(14),
        Some(15),
    ];

    if width == 0 {
        return Decoded::failed(CodecError::Corrupt("image has no columns"));
    }
    let width = width as usize;
    let mut out = Vec::new();
    let mut error = None;
    let mut codes = data.iter().copied().peekable();
    while codes.peek().is_some() {
        let start = out.len();
        if limit - start < width.div_ceil(2) {
            error = Some(CodecError::LimitExceeded);
            break;
        }
        out.resize(start + width.div_ceil(2), 0);
        let row = &mut out[start..];
        let mut x = 0;
        let mut last = 0;
        // Pixels past the end of the row are dropped.
        let mut put = |value: u8, count: usize| {
            for x in x..width.min(x + count) {
                row[x / 2] |= if x % 2 == 0 { value << 4 } else { value };
            }
            x += count;
            x < width
        };
        loop {
            let Some(code) = codes.next() else {
                error = Some(TRUNCATED);
                break;
            };
            let mut change = |delta: Option<u8>| match delta {
                Some(delta) => {
                    last = (last + delta) & 15;
                    put(last, 1)
                }
                None => put(last, 0),
            };
            let goes_on = match code >> 6 {
                0 => put(last, usize::from(code & 63)),
                1 => {
                    change(TWO_BITS[usize::from((code >> 4) & 3)]);
                    change(TWO_BITS[usize::from((code >> 2) & 3)]);
                    change(TWO_BITS[usize::from(code & 3)])
                }
                2 => {
                    change(THREE_BITS[usize::from((code >> 3) & 7)]);
                    change(THREE_BITS[usize::from(code & 7)])
                }
                _ => {
                    last = code & 15;
                    put(last, 1)
                }
            };
            if !goes_on {
                break;
            }
        }
    }
    Decoded { data: out, error }
}

/// The kinds of SGI logarithmic data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SgiLogFormat {
    /// Compression 34676 with one sample: luminance in 16 bits.
    LogL16,
    /// Compression 34676 with three samples: luminance and color in 32 bits.
    LogLuv32,
    /// Compression 34677: luminance and color in 24 bits.
    LogLuv24,
}

/// Decodes SGI logarithmic data to sRGB.
///
/// The result is gray for [`SgiLogFormat::LogL16`] and RGB for the others, with 16 bits per sample,
/// high byte first. A luminance of 1 becomes white, and brighter pixels are clipped.
///
/// Rows are decoded until the data ends or the next one would exceed `limit` bytes. Pixels missing
/// at the end of the data are black.
#[must_use]
pub fn decode_sgi_log(data: &[u8], width: u32, format: SgiLogFormat, limit: usize) -> Decoded {
    if width == 0 {
        return Decoded::failed(CodecError::Corrupt("image has no columns"));
    }
    let width = width as usize;
    let samples = if format == SgiLogFormat::LogL16 { 1 } else { 3 };
    let row_bytes = width.saturating_mul(2 * samples);
    let mut out = Vec::new();
    let mut error = None;
    let mut rest = data;
    let mut words = Vec::new();
    while !rest.is_empty() {
        if limit - out.len() < row_bytes {
            error = Some(CodecError::LimitExceeded);
            break;
        }
        words.clear();
        words.resize(width, 0_u32);
        let is_whole = match format {
            SgiLogFormat::LogL16 => read_planes(&mut rest, &mut words, 2),
            SgiLogFormat::LogLuv32 => read_planes(&mut rest, &mut words, 4),
            SgiLogFormat::LogLuv24 => read_words(&mut rest, &mut words),
        };
        for &word in &words {
            let light = match format {
                SgiLogFormat::LogL16 => [luminance_16(word); 3],
                SgiLogFormat::LogLuv32 => {
                    let part = |bits: u32| ((bits & 0xFF) as f32 + 0.5) / 410.0;
                    to_rgb(luminance_16(word >> 16), part(word >> 8), part(word))
                }
                SgiLogFormat::LogLuv24 => {
                    let (u, v) = color_24(word & 0x3FFF);
                    to_rgb(luminance_10(word >> 14), u, v)
                }
            };
            for &light in &light[..samples] {
                out.extend(to_srgb(light).to_be_bytes());
            }
        }
        if !is_whole {
            error = Some(TRUNCATED);
            break;
        }
    }
    Decoded { data: out, error }
}

/// Reads a row whose words are split into planes of bytes, the highest first, each run-length
/// coded. Returns whether the data was complete.
fn read_planes(rest: &mut &[u8], words: &mut [u32], planes: usize) -> bool {
    for plane in (0..planes).rev() {
        let mut x = 0;
        while x < words.len() {
            let Some((&code, after)) = rest.split_first() else {
                return false;
            };
            // From 128 on, a run of one byte; below, bytes to copy.
            let (count, stored) = match usize::from(code) {
                run @ 128.. => (run - 126, 1),
                count => (count, count),
            };
            let bytes = &after[..stored.min(after.len())];
            for (word, &byte) in words[x..].iter_mut().zip(bytes.iter().cycle()).take(count) {
                *word |= u32::from(byte) << (8 * plane);
            }
            x += count;
            *rest = &after[bytes.len()..];
            if bytes.len() < stored {
                return false;
            }
        }
    }
    true
}

/// Reads a row of 3-byte words. Returns whether the data was complete.
fn read_words(rest: &mut &[u8], words: &mut [u32]) -> bool {
    for word in words {
        let Some((&[high, middle, low], after)) = rest.split_first_chunk() else {
            *rest = &[];
            return false;
        };
        *word = u32::from_be_bytes([0, high, middle, low]);
        *rest = after;
    }
    true
}

/// Luminance from a sign and a logarithm of 15 bits. Negative light becomes black.
fn luminance_16(bits: u32) -> f32 {
    match bits {
        1..0x8000 => ((bits as f32 + 0.5) / 256.0 - 64.0).exp2(),
        _ => 0.0,
    }
}

/// Luminance from a logarithm of 10 bits.
fn luminance_10(bits: u32) -> f32 {
    match bits {
        0 => 0.0,
        _ => ((bits as f32 + 0.5) / 64.0 - 12.0).exp2(),
    }
}

/// Linear RGB with the primaries of sRGB, from luminance and CIE 1976 (u', v').
fn to_rgb(luminance: f32, u: f32, v: f32) -> [f32; 3] {
    if luminance <= 0.0 {
        return [0.0; 3];
    }
    let scale = 1.0 / (6.0 * u - 16.0 * v + 12.0);
    let (x, y) = (9.0 * u * scale, 4.0 * v * scale);
    let cie_x = x / y * luminance;
    let cie_z = (1.0 - x - y) / y * luminance;
    // In LogLuv equal energy is white, so the matrix makes it so.
    [
        2.689_655 * cie_x - 1.275_862 * luminance - 0.413_793 * cie_z,
        -1.022_108 * cie_x + 1.978_287 * luminance + 0.043_822 * cie_z,
        0.061_224 * cie_x - 0.224_49 * luminance + 1.163_265 * cie_z,
    ]
}

/// A 16-bit sRGB sample from linear light, where 1 is white. NaN becomes 0.
fn to_srgb(light: f32) -> u16 {
    let light = if light > 0.0 { light.min(1.0) } else { 0.0 };
    let curved = if light <= 0.003_130_8 {
        light * 12.92
    } else {
        1.055 * light.powf(1.0 / 2.4) - 0.055
    };
    (curved * 65_535.0 + 0.5) as u16
}

/// Side of the squares that color space is divided into by [`COLOR_ROWS`].
const COLOR_STEP: f32 = 0.0035;
/// Lower edge of the first row of squares.
const COLOR_FIRST_V: f32 = 0.016_94;

/// The chromaticity (u', v') of a 14-bit color number: the center of its square.
fn color_24(number: u32) -> (f32, f32) {
    let mut place = number as usize;
    for (row, &(start, count)) in COLOR_ROWS.iter().enumerate() {
        let count = usize::from(count);
        if place < count {
            let u = start as f32 / 1e6 + (place as f32 + 0.5) * COLOR_STEP;
            let v = COLOR_FIRST_V + (row as f32 + 0.5) * COLOR_STEP;
            return (u, v);
        }
        place -= count;
    }
    // Numbers past the table are white.
    (0.210_526, 0.473_684)
}

/// Rows of squares that cover the visible colors, from the lowest v' up, for 24-bit `LogLuv`: the
/// left edge in millionths of u', and the number of squares. Colors are numbered along the rows.
#[rustfmt::skip]
const COLOR_ROWS: [(u32, u8); 163] = [
    (247663, 4), (243779, 6), (241684, 7), (237874, 9), (235906, 10), (232153, 12), (228352, 14),
    (226259, 15), (222371, 17), (220410, 18), (214710, 21), (212714, 22), (210721, 23),
    (204976, 26), (202986, 27), (199245, 29), (195525, 31), (193560, 32), (189878, 34),
    (186216, 36), (186216, 36), (182592, 38), (179003, 40), (175466, 42), (172001, 44),
    (172001, 44), (168612, 46), (168612, 46), (163575, 49), (158642, 52), (158642, 52),
    (158642, 52), (153815, 55), (153815, 55), (149097, 58), (149097, 58), (142746, 62),
    (142746, 62), (142746, 62), (138270, 65), (138270, 65), (138270, 65), (132166, 69),
    (132166, 69), (126204, 73), (126204, 73), (126204, 73), (120381, 77), (120381, 77),
    (120381, 77), (120381, 77), (112962, 82), (112962, 82), (112962, 82), (107450, 86),
    (107450, 86), (107450, 86), (107450, 86), (100343, 91), (100343, 91), (100343, 91),
    (95126, 95), (95126, 95), (95126, 95), (95126, 95), (88276, 100), (88276, 100), (88276, 100),
    (88276, 100), (81523, 105), (81523, 105), (81523, 105), (81523, 105), (74861, 110),
    (74861, 110), (74861, 110), (74861, 110), (68290, 115), (68290, 115), (68290, 115),
    (68290, 115), (63573, 119), (63573, 119), (63573, 119), (63573, 119), (57219, 124),
    (57219, 124), (57219, 124), (57219, 124), (50985, 129), (50985, 129), (50985, 129),
    (50985, 129), (50985, 129), (44859, 134), (44859, 134), (44859, 134), (44859, 134),
    (40571, 138), (40571, 138), (40571, 138), (40571, 138), (36339, 142), (36339, 142),
    (36339, 142), (36339, 142), (32139, 146), (32139, 146), (32139, 146), (32139, 146),
    (27947, 150), (27947, 150), (27947, 150), (23739, 154), (23739, 154), (23739, 154),
    (23739, 154), (19504, 158), (19504, 158), (19504, 158), (16976, 161), (16976, 161),
    (16976, 161), (16976, 161), (12639, 165), (12639, 165), (12639, 165), (9991, 168),
    (9991, 168), (9991, 168), (9016, 170), (9016, 170), (9016, 170), (6217, 173), (6217, 173),
    (5097, 175), (5097, 175), (5097, 175), (3909, 177), (3909, 177), (2340, 177), (2389, 170),
    (1068, 164), (1653, 157), (717, 150), (1614, 143), (270, 136), (484, 129), (1103, 123),
    (1242, 115), (1188, 109), (1011, 103), (709, 97), (301, 89), (2416, 82), (3251, 76),
    (3246, 69), (4141, 62), (5963, 55), (8839, 47), (10490, 40), (16994, 31), (23659, 21),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thunderscan_codes() {
        // Raw 5, two more, changes by +1, none, -1, then raw 9.
        let row = [0xC5, 0x02, 0b0101_1011, 0xC9];
        let decoded = decode_thunderscan(&row, 6, 100);
        assert_eq!(
            (&decoded.data[..], decoded.error),
            (&[0x55, 0x56, 0x59][..], None)
        );
        // Changes by +3 and -3; the row then ends inside a code, and the next starts at 0.
        let decoded = decode_thunderscan(&[0b1001_1101, 0x01, 0x03], 3, 100);
        assert_eq!(
            (&decoded.data[..], decoded.error),
            (&[0x30, 0x00, 0x00, 0x00][..], None)
        );
    }

    #[test]
    fn thunderscan_is_bounded() {
        let cut = decode_thunderscan(&[0xC1], 4, 100);
        assert_eq!(
            (&cut.data[..], cut.error),
            (&[0x10, 0x00][..], Some(TRUNCATED))
        );
        let full = decode_thunderscan(&[0x3F; 9], 63, 40);
        assert_eq!(
            (full.data.len(), full.error),
            (32, Some(CodecError::LimitExceeded))
        );
        let wide = decode_thunderscan(&[0x3F; 9], u32::MAX, 40);
        assert!(wide.data.is_empty() && wide.error.is_some());
        assert!(decode_thunderscan(&[1], 0, 40).error.is_some());
        // Codes that never advance end with the data.
        assert!(decode_thunderscan(&[0; 1000], 5, 40).error.is_some());
    }

    /// The first three pixels of this row are, in XYZ and as decoded by other software,
    /// (1.0020, 1.0014, 0.9917), (4.292, 2.0027, 0.2581) and (0.01612, 0.02361, 0.16555).
    const LUV_32: [u8; 20] = [
        0x04, 0x40, 0x41, 0x3A, 0x00, 0x04, 0x00, 0x00, 0x98, 0x00, 0x04, 0x56, 0xC8, 0x1E, 0x00,
        0x04, 0xC2, 0xD2, 0x64, 0x00,
    ];

    #[test]
    fn luv_32_matches_known_colors() {
        let decoded = decode_sgi_log(&LUV_32, 4, SgiLogFormat::LogLuv32, 100);
        assert_eq!((decoded.data.len(), decoded.error), (24, None));
        let samples: Vec<u16> = decoded
            .data
            .chunks(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        let expected = |x: f32, y: f32, z: f32| {
            [
                2.689_655 * x - 1.275_862 * y - 0.413_793 * z,
                -1.022_108 * x + 1.978_287 * y + 0.043_822 * z,
                0.061_224 * x - 0.224_49 * y + 1.163_265 * z,
            ]
            .map(to_srgb)
        };
        let colors = [
            expected(1.0020, 1.0014, 0.9917),
            expected(4.292, 2.0027, 0.2581),
            expected(0.016_12, 0.023_61, 0.165_55),
            [0; 3],
        ];
        for (sample, expected) in samples.iter().zip(colors.concat()) {
            assert!(sample.abs_diff(expected) < 60, "{sample} {expected}");
        }
    }

    #[test]
    fn luminance_alone_is_gray() {
        // Runs: two pixels of 0x4000, which is just above 1, then of 0x8000, which is negative.
        let decoded = decode_sgi_log(&[128, 0x40, 128, 0x00], 2, SgiLogFormat::LogL16, 100);
        assert_eq!((decoded.data, decoded.error), (vec![0xFF; 4], None));
        let decoded = decode_sgi_log(&[128, 0x80, 128, 0x00], 2, SgiLogFormat::LogL16, 100);
        assert_eq!((decoded.data, decoded.error), (vec![0; 4], None));
    }

    #[test]
    fn colors_of_24_bits() {
        let count: u32 = COLOR_ROWS.iter().map(|&(_, count)| u32::from(count)).sum();
        assert_eq!(count, 16_289);
        // Numbers past the table are white, and 768 is just above a luminance of 1.
        let white = ((768 << 14) | 0x3FFF_u32).to_be_bytes();
        let decoded = decode_sgi_log(&white[1..], 1, SgiLogFormat::LogLuv24, 100);
        assert_eq!(decoded.error, None);
        for sample in decoded.data.chunks(2) {
            assert!(u16::from_be_bytes([sample[0], sample[1]]) > 65_400);
        }
        let (u, v) = color_24(0);
        assert!((u - 0.249_413).abs() < 1e-5 && (v - 0.018_69).abs() < 1e-5);
    }

    #[test]
    fn log_data_is_bounded() {
        for format in [
            SgiLogFormat::LogL16,
            SgiLogFormat::LogLuv32,
            SgiLogFormat::LogLuv24,
        ] {
            let full = decode_sgi_log(&[0xFF; 99], 5, format, 64);
            assert!(full.data.len() <= 64 && full.error.is_some());
            let wide = decode_sgi_log(&[0xFF; 99], u32::MAX, format, 64);
            assert_eq!(
                (wide.data.len(), wide.error),
                (0, Some(CodecError::LimitExceeded))
            );
            // Counts of zero do not advance.
            assert!(decode_sgi_log(&[0; 98], 5, format, 1000).data.len() <= 1000);
            assert!(decode_sgi_log(&[7], 5, format, 1000).error.is_some());
            assert!(decode_sgi_log(&[7], 0, format, 1000).error.is_some());
        }
    }
}
