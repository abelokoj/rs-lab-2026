//! Bitmaps coded pixel by pixel (T.88, 6.2 and 6.3).
//!
//! The probability of each pixel depends on pixels decoded before it, its *context*. A few of
//! those, the adaptive pixels, can be placed anywhere by the file.

use super::arith::{ArithmeticDecoder, Context};
use super::bitmap::{Bitmap, Budget};
use crate::CodecError;

/// Position of an adaptive pixel relative to the pixel being decoded.
pub(super) type Offset = (i16, i16);

/// Blank pixels at each side of a row buffer. No offset reaches further.
const MARGIN: usize = 256;

/// The pixels that make up a context, apart from the adaptive ones that were moved.
///
/// The context number holds the pixels of row y - 2, then of row y - 1, then those to the left,
/// with the rightmost of each in the lowest bit.
struct Template {
    /// Pixels in the row two above, and how far the last lies to the right.
    above_2: (u32, usize),
    /// Pixels in the row above, and how far the last lies to the right.
    above_1: (u32, usize),
    /// Pixels to the left.
    left: u32,
    /// Context bit and usual position of each adaptive pixel.
    adaptive: &'static [(u32, Offset)],
    /// Context that decodes whether a row equals the one above.
    typical: usize,
}

const TEMPLATES: [Template; 4] = [
    Template {
        above_2: (5, 2),
        above_1: (7, 3),
        left: 4,
        adaptive: &[(4, (3, -1)), (10, (-3, -1)), (11, (2, -2)), (15, (-2, -2))],
        typical: 0x9B25,
    },
    Template {
        above_2: (4, 2),
        above_1: (6, 3),
        left: 3,
        adaptive: &[(3, (3, -1))],
        typical: 0x0795,
    },
    Template {
        above_2: (3, 1),
        above_1: (5, 2),
        left: 2,
        adaptive: &[(2, (2, -1))],
        typical: 0x00E5,
    },
    Template {
        above_2: (0, 0),
        above_1: (6, 2),
        left: 4,
        adaptive: &[(4, (2, -1))],
        typical: 0x0195,
    },
];

/// How to decode a generic region.
#[derive(Debug, Clone)]
pub(super) struct GenericParams {
    /// 0 to 3.
    pub(super) template: u8,
    /// Whether rows can be marked as equal to the one above.
    pub(super) typical: bool,
    /// Positions of the adaptive pixels; only template 0 uses the last three.
    pub(super) adaptive: [Offset; 4],
}

impl GenericParams {
    fn template(&self) -> &'static Template {
        &TEMPLATES[usize::from(self.template % 4)]
    }

    /// Fresh contexts for this template.
    pub(super) fn contexts(&self) -> Vec<Context> {
        let template = self.template();
        vec![0; 1 << (template.above_2.0 + template.above_1.0 + template.left)]
    }
}

/// Decodes a bitmap into `bitmap`, which is white at first. Pixels black in `skip` stay white.
///
/// After an error the rows decoded before it remain. `contexts` must come from
/// [`GenericParams::contexts`] with the same template.
pub(super) fn decode_generic(
    decoder: &mut ArithmeticDecoder<'_>,
    contexts: &mut [Context],
    params: &GenericParams,
    skip: Option<&Bitmap>,
    bitmap: &mut Bitmap,
    budget: &mut Budget,
) -> Result<(), CodecError> {
    let template = params.template();
    let width = bitmap.width() as usize;
    let moved: Vec<(u32, Offset)> = template
        .adaptive
        .iter()
        .zip(params.adaptive)
        .filter(|((_, usual), actual)| usual != actual)
        .map(|(&(bit, _), actual)| (bit, actual))
        .collect();
    let mut moved_rows = vec![vec![0_u8; width + 2 * MARGIN]; moved.len()];
    let fixed_mask = moved
        .iter()
        .fold(usize::MAX, |mask, &(bit, _)| mask & !(1_usize << bit));

    let mut above_2 = vec![0_u8; width + 2 * MARGIN];
    let mut above_1 = above_2.clone();
    let mut current = above_2.clone();
    let (count_2, right_2) = template.above_2;
    let (count_1, right_1) = template.above_1;
    let (mask_2, mask_1) = ((1_usize << count_2) - 1, (1_usize << count_1) - 1);
    let left_mask = (1_usize << template.left) - 1;

    let mut repeats = false;
    for y in 0..bitmap.height() {
        decoder.check()?;
        budget.use_work(width + 1)?;
        if params.typical {
            let context = contexts
                .get_mut(template.typical)
                .ok_or(CodecError::Corrupt("JBIG2 template"))?;
            repeats ^= decoder.bit(context) == 1;
            if repeats {
                bitmap.repeat_row(y);
                above_2.copy_from_slice(&above_1);
                continue;
            }
        }
        for ((_, (_, dy)), row) in moved.iter().zip(&mut moved_rows) {
            if *dy < 0 {
                bitmap.unpack(-(MARGIN as i64), i64::from(y) + i64::from(*dy), row);
            }
        }
        // The windows start with the pixels to the right that the first shift does not bring in.
        let window = |row: &[u8], right: usize| {
            let start = &row[MARGIN..MARGIN + right];
            start
                .iter()
                .fold(0_usize, |bits, &p| (bits << 1) | usize::from(p))
        };
        let mut bits_2 = window(&above_2, right_2);
        let mut bits_1 = window(&above_1, right_1);
        let mut left = 0_usize;
        current.fill(0);
        for x in MARGIN..MARGIN + width {
            bits_2 = ((bits_2 << 1) | usize::from(above_2[x + right_2])) & mask_2;
            bits_1 = ((bits_1 << 1) | usize::from(above_1[x + right_1])) & mask_1;
            let mut pixel = 0;
            if skip.is_none_or(|skip| skip.pixel((x - MARGIN) as i64, y.into()) == 0) {
                let mut number = (((bits_2 << count_1) | bits_1) << template.left) | left;
                number &= fixed_mask;
                for ((bit, (dx, dy)), row) in moved.iter().zip(&moved_rows) {
                    let row = if *dy == 0 { &current } else { row };
                    let value = row.get(x.wrapping_add_signed((*dx).into()));
                    number |= usize::from(value.copied().unwrap_or(0)) << bit;
                }
                pixel = decoder.bit(&mut contexts[number]) as u8;
            }
            current[x] = pixel;
            left = ((left << 1) | usize::from(pixel)) & left_mask;
        }
        bitmap.pack(y, &current[MARGIN..MARGIN + width]);
        std::mem::swap(&mut above_2, &mut above_1);
        std::mem::swap(&mut above_1, &mut current);
    }
    Ok(())
}

/// How to refine a bitmap.
#[derive(Debug, Clone)]
pub(super) struct RefinementParams {
    /// 0 or 1.
    pub(super) template: u8,
    /// Whether rows can be marked as predictable from the reference.
    pub(super) typical: bool,
    /// Positions of the adaptive pixels of template 0: one in the new bitmap, one in the reference.
    pub(super) adaptive: [Offset; 2],
}

/// Usual positions of the adaptive pixels of [`RefinementParams`].
pub(super) const REFINEMENT_OFFSETS: [Offset; 2] = [(-1, -1), (-1, -1)];

impl RefinementParams {
    /// Fresh contexts for this template.
    pub(super) fn contexts(&self) -> Vec<Context> {
        vec![0; if self.template == 0 { 1 << 13 } else { 1 << 10 }]
    }
}

/// Decodes `bitmap`, white at first, as a changed copy of `reference` moved by `shift`.
///
/// After an error the rows decoded before it remain. `contexts` must come from
/// [`RefinementParams::contexts`] with the same template.
pub(super) fn decode_refinement(
    decoder: &mut ArithmeticDecoder<'_>,
    contexts: &mut [Context],
    params: &RefinementParams,
    reference: &Bitmap,
    shift: (i32, i32),
    bitmap: &mut Bitmap,
    budget: &mut Budget,
) -> Result<(), CodecError> {
    /// Places in the row buffers below.
    const ABOVE: usize = 0;
    const CURRENT: usize = 1;
    const REFERENCE: usize = 2;
    const NEW_ADAPTIVE: usize = 5;
    const REFERENCE_ADAPTIVE: usize = 6;
    /// The context with only the center of the reference set.
    const PREDICTABLE: usize = 1;

    // Row buffer and horizontal offset of each context pixel. The center of the reference is
    // always in place 0, because it alone is set in the context for predictable rows.
    let [(new_dx, new_dy), (reference_dx, reference_dy)] = params.adaptive;
    let template_0: [(usize, i16); 13] = [
        (REFERENCE + 1, 0),
        (REFERENCE, 0),
        (REFERENCE, 1),
        (REFERENCE + 1, -1),
        (REFERENCE + 1, 1),
        (REFERENCE + 2, -1),
        (REFERENCE + 2, 0),
        (REFERENCE + 2, 1),
        (REFERENCE_ADAPTIVE, reference_dx),
        (if new_dy == 0 { CURRENT } else { NEW_ADAPTIVE }, new_dx),
        (ABOVE, 0),
        (ABOVE, 1),
        (CURRENT, -1),
    ];
    let template_1: [(usize, i16); 10] = [
        (REFERENCE + 1, 0),
        (REFERENCE, 0),
        (REFERENCE + 1, -1),
        (REFERENCE + 1, 1),
        (REFERENCE + 2, 0),
        (REFERENCE + 2, 1),
        (ABOVE, -1),
        (ABOVE, 0),
        (ABOVE, 1),
        (CURRENT, -1),
    ];
    let pixels = if params.template == 0 {
        &template_0[..]
    } else {
        &template_1[..]
    };

    let width = bitmap.width() as usize;
    let mut rows: [Vec<u8>; 7] = std::array::from_fn(|_| vec![0; width + 2 * MARGIN]);
    let reference_x = -(MARGIN as i64) - i64::from(shift.0);
    let mut predictable = false;
    for y in 0..bitmap.height() {
        decoder.check()?;
        budget.use_work((width + 1).saturating_mul(4))?;
        if params.typical {
            predictable ^= decoder.bit(&mut contexts[PREDICTABLE]) == 1;
        }
        let new_y = i64::from(y);
        let reference_y = new_y - i64::from(shift.1);
        for (row, dy) in rows[REFERENCE..].iter_mut().zip([-1, 0, 1]) {
            reference.unpack(reference_x, reference_y + dy, row);
        }
        if params.template == 0 {
            let new_y = new_y + i64::from(new_dy);
            bitmap.unpack(-(MARGIN as i64), new_y, &mut rows[NEW_ADAPTIVE]);
            let reference_y = reference_y + i64::from(reference_dy);
            reference.unpack(reference_x, reference_y, &mut rows[REFERENCE_ADAPTIVE]);
        }
        rows[CURRENT].fill(0);
        for x in MARGIN..MARGIN + width {
            let center = rows[REFERENCE + 1][x];
            let is_flat = |row: &Vec<u8>| row[x - 1..=x + 1].iter().all(|&p| p == center);
            let pixel = if predictable && rows[REFERENCE..REFERENCE + 3].iter().all(is_flat) {
                center
            } else {
                let number = pixels
                    .iter()
                    .zip(0..)
                    .fold(0_usize, |number, (&(row, dx), bit)| {
                        let pixel = rows[row].get(x.wrapping_add_signed(dx.into()));
                        number | (usize::from(pixel.copied().unwrap_or(0)) << bit)
                    });
                decoder.bit(&mut contexts[number]) as u8
            };
            rows[CURRENT][x] = pixel;
        }
        bitmap.pack(y, &rows[CURRENT][MARGIN..MARGIN + width]);
        rows.swap(ABOVE, CURRENT);
    }
    Ok(())
}
