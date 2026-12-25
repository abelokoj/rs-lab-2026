//! PNG and TIFF prediction, both directions.

use crate::{CodecError, Predictor};

const BAD_OPTIONS: CodecError = CodecError::Corrupt("predictor options");

/// Sizes that follow from a [`Predictor`].
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// Bytes in a row, without the PNG filter byte.
    row: usize,
    /// Bytes from a byte to the one it is predicted from: one whole pixel, but at least 1.
    pixel: usize,
}

impl Layout {
    fn new(predictor: Predictor) -> Option<Self> {
        let Predictor {
            colors,
            bits_per_component: bits,
            columns,
            ..
        } = predictor;
        if colors == 0 || columns == 0 || !matches!(bits, 1 | 2 | 4 | 8 | 16) {
            return None;
        }
        let pixel_bits = u64::from(colors) * u64::from(bits);
        let row_bits = pixel_bits.checked_mul(u64::from(columns))?;
        Some(Self {
            row: usize::try_from(row_bits.div_ceil(8)).ok()?,
            pixel: usize::try_from((pixel_bits / 8).max(1)).ok()?,
        })
    }
}

/// Undoes prediction row by row.
pub(crate) struct RowPredictor {
    predictor: Predictor,
    layout: Layout,
    /// The row being collected; for PNG it starts with the filter byte.
    current: Vec<u8>,
    /// The row above, decoded and without a filter byte. Empty before the first row.
    above: Vec<u8>,
    warning: Option<CodecError>,
}

impl RowPredictor {
    /// Fails if the options make no sense or a row would be longer than `max_row` bytes.
    pub(crate) fn new(predictor: Predictor, max_row: usize) -> Result<Self, CodecError> {
        if !matches!(predictor.kind, 2 | 10..=15) {
            return Err(CodecError::Unsupported("predictor"));
        }
        let layout = Layout::new(predictor).ok_or(BAD_OPTIONS)?;
        if layout.row > max_row {
            return Err(CodecError::LimitExceeded);
        }
        Ok(Self {
            predictor,
            layout,
            current: Vec::new(),
            above: Vec::new(),
            warning: None,
        })
    }

    /// Takes predicted bytes and appends every row they complete to `out`.
    pub(crate) fn push(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        let full = self.layout.row + usize::from(self.predictor.kind >= 10);
        while !data.is_empty() {
            let (head, tail) = data.split_at(data.len().min(full - self.current.len()));
            self.current.extend_from_slice(head);
            data = tail;
            if self.current.len() == full {
                self.finish_row(out);
            }
        }
    }

    /// Appends a last, incomplete row, and returns the first problem met.
    pub(crate) fn finish(&mut self, out: &mut Vec<u8>) -> Option<CodecError> {
        if !self.current.is_empty() {
            self.finish_row(out);
        }
        self.warning.take()
    }

    fn finish_row(&mut self, out: &mut Vec<u8>) {
        if self.predictor.kind == 2 {
            undo_tiff(&mut self.current, self.predictor);
            out.extend_from_slice(&self.current);
        } else if let Some((filter, row)) = self.current.split_first_mut() {
            self.above.resize(row.len(), 0);
            if undo_png(*filter, row, &self.above, self.layout.pixel).is_err() {
                self.warning = Some(CodecError::Corrupt("unknown PNG filter type"));
            }
            out.extend_from_slice(row);
            self.above.copy_from_slice(row);
        }
        self.current.clear();
    }
}

fn paeth(left: u8, above: u8, above_left: u8) -> u8 {
    let (a, b, c) = (i16::from(left), i16::from(above), i16::from(above_left));
    let (to_a, to_b, to_c) = ((b - c).abs(), (a - c).abs(), (a + b - 2 * c).abs());
    if to_a <= to_b && to_a <= to_c {
        left
    } else if to_b <= to_c {
        above
    } else {
        above_left
    }
}

/// Undoes one PNG filter. An unknown filter leaves the row as it is and fails.
fn undo_png(filter: u8, row: &mut [u8], above: &[u8], pixel: usize) -> Result<(), ()> {
    match filter {
        0 => {}
        1 => {
            for i in pixel..row.len() {
                row[i] = row[i].wrapping_add(row[i - pixel]);
            }
        }
        2 => {
            for (byte, above) in row.iter_mut().zip(above) {
                *byte = byte.wrapping_add(*above);
            }
        }
        3 => {
            for (i, &above) in above.iter().enumerate().take(row.len()) {
                let left = if i >= pixel { row[i - pixel] } else { 0 };
                row[i] = row[i].wrapping_add(left.midpoint(above));
            }
        }
        4 => {
            for (i, &up) in above.iter().enumerate().take(row.len()) {
                let (left, up_left) = if i >= pixel {
                    (row[i - pixel], above[i - pixel])
                } else {
                    (0, 0)
                };
                row[i] = row[i].wrapping_add(paeth(left, up, up_left));
            }
        }
        _ => return Err(()),
    }
    Ok(())
}

/// Undoes horizontal differencing: each component was stored as the difference from the same
/// component of the pixel to its left.
fn undo_tiff(row: &mut [u8], predictor: Predictor) {
    let colors = predictor.colors as usize;
    match predictor.bits_per_component {
        8 => {
            for i in colors..row.len() {
                row[i] = row[i].wrapping_add(row[i - colors]);
            }
        }
        16 => {
            let step = colors.saturating_mul(2);
            for i in (step..row.len().saturating_sub(1)).step_by(2) {
                let left = u16::from_be_bytes([row[i - step], row[i - step + 1]]);
                let value = u16::from_be_bytes([row[i], row[i + 1]]).wrapping_add(left);
                row[i..i + 2].copy_from_slice(&value.to_be_bytes());
            }
        }
        bits => {
            let bits = bits as usize;
            let mask = (1_u8 << bits) - 1;
            let shift = |sample: usize| 8 - bits - sample * bits % 8;
            // The last byte may hold padding; differencing it too is harmless.
            for i in colors..row.len() * 8 / bits {
                let left = (row[(i - colors) * bits / 8] >> shift(i - colors)) & mask;
                let byte = &mut row[i * bits / 8];
                let value = (*byte >> shift(i)).wrapping_add(left) & mask;
                *byte = (*byte & !(mask << shift(i))) | (value << shift(i));
            }
        }
    }
}

/// Applies PNG prediction to `data`, to be compressed afterwards.
///
/// Kinds 10 to 14 use one filter for every row: none, sub, up, average and Paeth. Kind 15 picks
/// the filter for each row that leaves the smallest differences. For any other kind, or options
/// that make no sense, the result is `data` unchanged.
#[must_use]
pub fn apply_png_predictor(data: &[u8], predictor: Predictor) -> Vec<u8> {
    let layout = match Layout::new(predictor) {
        Some(layout) if matches!(predictor.kind, 10..=15) => layout,
        _ => return data.to_vec(),
    };
    let mut out = Vec::with_capacity(data.len() + data.len() / layout.row + 1);
    let mut above: &[u8] = &[];
    let mut candidate = Vec::new();
    let mut best = Vec::new();
    for row in data.chunks(layout.row) {
        if predictor.kind < 15 {
            filter_row(predictor.kind - 10, row, above, layout.pixel, &mut out);
        } else {
            let mut best_cost = u64::MAX;
            for filter in 0..=4 {
                candidate.clear();
                filter_row(filter, row, above, layout.pixel, &mut candidate);
                // Sum the differences as signed bytes, the rule of thumb the PNG standard gives.
                let cost: u64 = candidate[1..]
                    .iter()
                    .map(|&b| u64::from((b as i8).unsigned_abs()))
                    .sum();
                if cost < best_cost {
                    best_cost = cost;
                    std::mem::swap(&mut best, &mut candidate);
                }
            }
            out.extend_from_slice(&best);
        }
        above = row;
    }
    out
}

/// Appends the filter byte and the filtered row. Bytes missing from `above` count as 0.
fn filter_row(filter: u8, row: &[u8], above: &[u8], pixel: usize, out: &mut Vec<u8>) {
    out.push(filter);
    out.extend(row.iter().enumerate().map(|(i, &byte)| {
        let before = i.checked_sub(pixel);
        let left = before.map_or(0, |j| row[j]);
        let up = above.get(i).copied().unwrap_or(0);
        let up_left = before.and_then(|j| above.get(j)).copied().unwrap_or(0);
        byte.wrapping_sub(match filter {
            0 => 0,
            1 => left,
            2 => up,
            3 => left.midpoint(up),
            _ => paeth(left, up, up_left),
        })
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decoded, Filter, decode, encode_flate};

    fn undo(data: &[u8], predictor: Predictor) -> (Vec<u8>, Option<CodecError>) {
        let mut rows = RowPredictor::new(predictor, usize::MAX).unwrap();
        let mut out = Vec::new();
        for part in data.chunks(3) {
            rows.push(part, &mut out);
        }
        let warning = rows.finish(&mut out);
        (out, warning)
    }

    fn options(kind: u8, colors: u32, bits_per_component: u32, columns: u32) -> Predictor {
        Predictor {
            kind,
            colors,
            bits_per_component,
            columns,
        }
    }

    #[test]
    fn each_png_filter_known_answer() {
        let rows = [
            0, 1, 2, 3, // none: 1 2 3
            1, 1, 1, 1, // sub: 1 2 3
            2, 1, 1, 1, // up: 2 3 4
            3, 1, 1, 1, // average: 2 3 4
            4, 1, 1, 1, // Paeth: 3 4 5
        ];
        let (out, warning) = undo(&rows, options(12, 1, 8, 3));
        assert_eq!(out, [1, 2, 3, 1, 2, 3, 2, 3, 4, 2, 3, 4, 3, 4, 5]);
        assert_eq!(warning, None);
    }

    #[test]
    fn png_round_trips_for_every_kind_and_depth() {
        let data: Vec<u8> = (0..500_u32).map(|i| (i * i / 7) as u8).collect();
        for kind in 10..=15 {
            for bits in [1, 2, 4, 8, 16] {
                for colors in [1, 3, 4] {
                    let options = options(kind, colors, bits, 13);
                    let (out, warning) = undo(&apply_png_predictor(&data, options), options);
                    assert_eq!((out == data, warning), (true, None), "{options:?}");
                }
            }
        }
    }

    #[test]
    fn unknown_png_filter_leaves_the_row_and_warns() {
        let (out, warning) = undo(&[9, 1, 2, 2, 1], options(15, 1, 8, 2));
        assert_eq!(out, [1, 2, 2]);
        assert!(warning.is_some());
    }

    #[test]
    fn tiff_known_answers_at_every_depth() {
        assert_eq!(
            undo(&[1, 2, 1, 1, 1, 1], options(2, 2, 8, 3)).0,
            [1, 2, 2, 3, 3, 4]
        );
        // 16 bits: 0x00FF + 0x0001 carries into the high byte.
        assert_eq!(
            undo(&[0, 0xFF, 0, 1], options(2, 1, 16, 2)).0,
            [0, 0xFF, 1, 0]
        );
        // 4 bits: 15, then +1 wraps to 0, then +2, +3.
        assert_eq!(undo(&[0xF1, 0x23], options(2, 1, 4, 4)).0, [0xF0, 0x25]);
        // 2 bits: 3, +1 = 0, +1 = 1, +3 = 0.
        assert_eq!(
            undo(&[0b11_01_01_11], options(2, 1, 2, 4)).0,
            [0b11_00_01_00]
        );
        // 1 bit: a running exclusive or.
        assert_eq!(undo(&[0b1000_0001], options(2, 1, 1, 8)).0, [0b1111_1110]);
        // Two components of 1 bit each.
        assert_eq!(undo(&[0b1000_0000], options(2, 2, 1, 4)).0, [0b1010_1010]);
    }

    #[test]
    fn hostile_options_are_refused_without_allocating() {
        let huge = options(12, u32::MAX, 16, u32::MAX);
        assert_eq!(RowPredictor::new(huge, usize::MAX).err(), Some(BAD_OPTIONS));
        let wide = options(12, 1, 8, u32::MAX);
        assert_eq!(
            RowPredictor::new(wide, 1000).err(),
            Some(CodecError::LimitExceeded)
        );
        for bad in [
            options(12, 0, 8, 1),
            options(2, 1, 3, 1),
            options(2, 1, 8, 0),
        ] {
            assert_eq!(RowPredictor::new(bad, 1000).err(), Some(BAD_OPTIONS));
        }
        // Many colors but little data.
        assert_eq!(undo(&[5; 10], options(2, 1 << 30, 1, 1)).0, [5; 10]);
    }

    #[test]
    fn works_inside_a_filter_and_keeps_a_partial_row() {
        let predictor = options(12, 1, 8, 4);
        let encoded = encode_flate(&apply_png_predictor(b"abcdefghij", predictor), 6);
        let decoded = decode(&encoded, &Filter::Flate(predictor), 100);
        let data = b"abcdefghij".to_vec();
        assert_eq!(decoded, Decoded { data, error: None });
    }
}
