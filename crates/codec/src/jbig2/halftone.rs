//! Pattern dictionaries and halftone regions (T.88, 6.6, 6.7 and annex C).

use super::arith::ArithmeticDecoder;
use super::bitmap::{Bitmap, Budget, Operator};
use super::generic::{GenericParams, decode_generic};
use super::symbol::id_length;
use crate::CodecError;
use crate::ccitt::decode_mmr;

/// How the bitmaps of a halftone are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Coding {
    /// Group 4 fax coding.
    Mmr,
    /// Arithmetic coding with a template of 0 to 3.
    Arithmetic(u8),
}

/// Decodes `count` patterns of one size.
pub(super) fn decode_patterns(
    data: &[u8],
    coding: Coding,
    count: u32,
    (width, height): (u8, u8),
    budget: &mut Budget,
) -> Result<Vec<Bitmap>, CodecError> {
    if width == 0 || height == 0 {
        return Err(CodecError::Corrupt("JBIG2 pattern has no pixels"));
    }
    let sheet_width = count
        .checked_mul(width.into())
        .ok_or(CodecError::LimitExceeded)?;
    let mut sheet = budget.bitmap(sheet_width, height.into())?;
    match coding {
        Coding::Mmr => {
            let (rows, _, error) = decode_mmr(data, sheet_width, height.into());
            if let Some(error) = error {
                return Err(error);
            }
            sheet = Bitmap::from_rows(sheet_width, height.into(), rows);
        }
        Coding::Arithmetic(template) => {
            let params = GenericParams {
                template,
                typical: false,
                adaptive: [(-i16::from(width), 0), (-3, -1), (2, -2), (-2, -2)],
            };
            decode_generic(
                &mut ArithmeticDecoder::new(data),
                &mut params.contexts(),
                &params,
                None,
                &mut sheet,
                budget,
            )?;
        }
    }
    let patterns = (0..i64::from(count))
        .map(|i| sheet.crop(i * i64::from(width), 0, width.into(), height.into(), budget))
        .collect::<Result<Vec<_>, _>>()?;
    budget.release(sheet);
    Ok(patterns)
}

/// The grid on which patterns are placed.
#[derive(Debug, Clone)]
pub(super) struct HalftoneParams {
    pub(super) coding: Coding,
    /// Whether cells outside the region are left out of the data.
    pub(super) skips_hidden: bool,
    pub(super) operator: Operator,
    pub(super) columns: u32,
    pub(super) rows: u32,
    /// Position of the first cell, in 1/256 pixel.
    pub(super) origin: (i32, i32),
    /// Step from one cell to the next, in 1/256 pixel.
    pub(super) step: (u16, u16),
}

impl HalftoneParams {
    /// The pixel position of a cell.
    fn position(&self, column: u32, row: u32) -> (i64, i64) {
        let (column, row) = (i64::from(column), i64::from(row));
        let (step_x, step_y) = (i64::from(self.step.0), i64::from(self.step.1));
        // Below 2^50 in size, so the sums cannot overflow.
        let x = i64::from(self.origin.0) + row * step_y + column * step_x;
        let y = i64::from(self.origin.1) + row * step_x - column * step_y;
        (x >> 8, y >> 8)
    }
}

/// Draws the patterns of a halftone on `region`.
pub(super) fn decode_halftone(
    mut data: &[u8],
    params: &HalftoneParams,
    patterns: &[Bitmap],
    region: &mut Bitmap,
    budget: &mut Budget,
) -> Result<(), CodecError> {
    let first = patterns
        .first()
        .ok_or(CodecError::Corrupt("JBIG2 halftone has no patterns"))?;
    let (columns, rows) = (params.columns, params.rows);
    if columns == 0 || rows == 0 {
        return Ok(());
    }
    let cell_count = (columns as usize).saturating_mul(rows as usize);
    budget.use_work(cell_count.saturating_mul(4))?;

    let mut skip = None;
    if params.skips_hidden {
        let mut hidden = budget.bitmap(columns, rows)?;
        let mut line = vec![0; columns as usize];
        for row in 0..rows {
            for (column, pixel) in (0..).zip(&mut line) {
                let (x, y) = params.position(column, row);
                let visible = x + i64::from(first.width()) > 0
                    && x < i64::from(region.width())
                    && y + i64::from(first.height()) > 0
                    && y < i64::from(region.height());
                *pixel = u8::from(!visible);
            }
            hidden.pack(row, &line);
        }
        skip = Some(hidden);
    }

    // Pattern numbers come as bitmaps, one for each bit, in Gray code from the highest bit down.
    let template = match params.coding {
        Coding::Mmr => 0,
        Coding::Arithmetic(template) => template,
    };
    let generic = GenericParams {
        template,
        typical: false,
        adaptive: [
            (if template <= 1 { 3 } else { 2 }, -1),
            (-3, -1),
            (2, -2),
            (-2, -2),
        ],
    };
    let mut decoder = ArithmeticDecoder::new(data);
    let mut contexts = generic.contexts();
    let mut planes: Vec<Bitmap> = Vec::new();
    for _ in 0..id_length(patterns.len()) {
        let mut plane = budget.bitmap(columns, rows)?;
        if params.coding == Coding::Mmr {
            let (bits, used, error) = decode_mmr(data, columns, rows);
            if let Some(error) = error {
                return Err(error);
            }
            data = data.get(used..).unwrap_or_default();
            plane = Bitmap::from_rows(columns, rows, bits);
        } else {
            decode_generic(
                &mut decoder,
                &mut contexts,
                &generic,
                skip.as_ref(),
                &mut plane,
                budget,
            )?;
        }
        if let Some(above) = planes.last() {
            plane.combine(above, 0, 0, Operator::Xor, budget)?;
        }
        planes.push(plane);
    }

    for row in 0..rows {
        for column in 0..columns {
            let number = planes.iter().fold(0_usize, |number, plane| {
                (number << 1) | usize::from(plane.pixel(column.into(), row.into()))
            });
            // Numbers past the last pattern stand for it.
            if let Some(pattern) = patterns.get(number).or(patterns.last()) {
                let (x, y) = params.position(column, row);
                region.combine(pattern, x, y, params.operator, budget)?;
            }
        }
    }
    for bitmap in planes.into_iter().chain(skip) {
        budget.release(bitmap);
    }
    Ok(())
}
