//! Text regions: symbols placed on a bitmap (T.88, 6.4).

use std::sync::Arc;

use super::arith::{ArithmeticDecoder, Context, IntegerDecoder, SymbolIdDecoder};
use super::bitmap::{Bitmap, Budget, Operator};
use super::generic::{RefinementParams, decode_refinement};
use super::huffman::HuffmanTable;
use crate::CodecError;
use crate::bits::Bits;

const TRUNCATED: CodecError = CodecError::Corrupt("JBIG2 data ends too soon");
const OUT_OF_RANGE: CodecError = CodecError::Corrupt("JBIG2 number is out of range");

/// How symbols are laid out in a text region.
#[derive(Debug, Clone)]
pub(super) struct TextParams {
    pub(super) instances: u32,
    /// Binary logarithm of the strip height.
    pub(super) strip_bits: u32,
    /// Whether the corner of a symbol that is positioned is a right one.
    pub(super) from_right: bool,
    /// Whether the corner of a symbol that is positioned is a bottom one.
    pub(super) from_bottom: bool,
    /// Whether lines run down the page.
    pub(super) transposed: bool,
    pub(super) operator: Operator,
    /// Added to every distance between symbols.
    pub(super) spacing: i32,
    /// How to refine symbols, if they can be refined.
    pub(super) refinement: Option<RefinementParams>,
}

/// Arithmetic decoders for the numbers in a text region.
pub(super) struct TextIntegers {
    delta_t: IntegerDecoder,
    first_s: IntegerDecoder,
    delta_s: IntegerDecoder,
    t_in_strip: IntegerDecoder,
    is_refined: IntegerDecoder,
    /// Change in width, change in height, x offset, y offset.
    pub(super) refinement: [IntegerDecoder; 4],
    pub(super) id: SymbolIdDecoder,
}

impl TextIntegers {
    pub(super) fn new(id_length: u32) -> Self {
        Self {
            delta_t: IntegerDecoder::new(),
            first_s: IntegerDecoder::new(),
            delta_s: IntegerDecoder::new(),
            t_in_strip: IntegerDecoder::new(),
            is_refined: IntegerDecoder::new(),
            refinement: std::array::from_fn(|_| IntegerDecoder::new()),
            id: SymbolIdDecoder::new(id_length),
        }
    }
}

/// Huffman tables for the numbers in a text region.
pub(super) struct TextTables {
    pub(super) first_s: HuffmanTable,
    pub(super) delta_s: HuffmanTable,
    pub(super) delta_t: HuffmanTable,
    /// Change in width, change in height, x offset, y offset.
    pub(super) refinement: [HuffmanTable; 4],
    pub(super) refinement_size: HuffmanTable,
    pub(super) id: HuffmanTable,
}

/// Where the numbers of a text region come from.
pub(super) enum TextSource<'s, 'd> {
    Arithmetic {
        decoder: &'s mut ArithmeticDecoder<'d>,
        integers: &'s mut TextIntegers,
    },
    Huffman {
        bits: &'s mut Bits<'d>,
        tables: &'s TextTables,
    },
}

impl TextSource<'_, '_> {
    fn delta_t(&mut self) -> Result<i32, CodecError> {
        match self {
            Self::Arithmetic { decoder, integers } => integers.delta_t.value(decoder),
            Self::Huffman { bits, tables } => tables.delta_t.value(bits),
        }
    }

    fn first_s(&mut self) -> Result<i32, CodecError> {
        match self {
            Self::Arithmetic { decoder, integers } => integers.first_s.value(decoder),
            Self::Huffman { bits, tables } => tables.first_s.value(bits),
        }
    }

    /// Returns `None` at the end of a strip.
    fn delta_s(&mut self) -> Result<Option<i32>, CodecError> {
        match self {
            Self::Arithmetic { decoder, integers } => integers.delta_s.decode(decoder),
            Self::Huffman { bits, tables } => tables.delta_s.decode(bits),
        }
    }

    fn t_in_strip(&mut self, strip_bits: u32) -> Result<i32, CodecError> {
        if strip_bits == 0 {
            return Ok(0);
        }
        match self {
            Self::Arithmetic { decoder, integers } => integers.t_in_strip.value(decoder),
            Self::Huffman { bits, .. } => Ok(bits.read(strip_bits).ok_or(TRUNCATED)? as i32),
        }
    }

    fn id(&mut self) -> Result<usize, CodecError> {
        match self {
            Self::Arithmetic { decoder, integers } => Ok(integers.id.decode(decoder)),
            Self::Huffman { bits, tables } => {
                usize::try_from(tables.id.value(bits)?).map_err(|_| OUT_OF_RANGE)
            }
        }
    }

    fn is_refined(&mut self) -> Result<bool, CodecError> {
        match self {
            Self::Arithmetic { decoder, integers } => Ok(integers.is_refined.value(decoder)? != 0),
            Self::Huffman { bits, .. } => Ok(bits.read(1).ok_or(TRUNCATED)? != 0),
        }
    }

    fn refinement(&mut self) -> Result<[i32; 4], CodecError> {
        let mut values = [0; 4];
        match self {
            Self::Arithmetic { decoder, integers } => {
                for (value, integer) in values.iter_mut().zip(&mut integers.refinement) {
                    *value = integer.value(decoder)?;
                }
            }
            Self::Huffman { bits, tables } => {
                for (value, table) in values.iter_mut().zip(&tables.refinement) {
                    *value = table.value(bits)?;
                }
            }
        }
        Ok(values)
    }

    /// Reads a refined copy of `symbol`.
    fn refined(
        &mut self,
        symbol: &Bitmap,
        params: &RefinementParams,
        contexts: &mut [Context],
        budget: &mut Budget,
    ) -> Result<Bitmap, CodecError> {
        let [wider, higher, dx, dy] = self.refinement()?;
        let width = symbol.width().checked_add_signed(wider);
        let height = symbol.height().checked_add_signed(higher);
        let mut refined = budget.bitmap(width.ok_or(OUT_OF_RANGE)?, height.ok_or(OUT_OF_RANGE)?)?;
        let shift = (
            (wider >> 1).checked_add(dx).ok_or(OUT_OF_RANGE)?,
            (higher >> 1).checked_add(dy).ok_or(OUT_OF_RANGE)?,
        );
        match self {
            Self::Arithmetic { decoder, .. } => decode_refinement(
                decoder,
                contexts,
                params,
                symbol,
                shift,
                &mut refined,
                budget,
            )?,
            Self::Huffman { bits, tables } => {
                let mut decoder =
                    ArithmeticDecoder::new(sized_block(bits, &tables.refinement_size)?);
                decode_refinement(
                    &mut decoder,
                    contexts,
                    params,
                    symbol,
                    shift,
                    &mut refined,
                    budget,
                )?;
            }
        }
        Ok(refined)
    }
}

/// Reads a byte count, then that many whole bytes.
pub(super) fn sized_block<'d>(
    bits: &mut Bits<'d>,
    sizes: &HuffmanTable,
) -> Result<&'d [u8], CodecError> {
    let size = usize::try_from(sizes.value(bits)?).map_err(|_| OUT_OF_RANGE)?;
    bits.take_bytes(size).ok_or(TRUNCATED)
}

/// Draws the symbols of a text region on `region`. After an error those drawn before it remain.
pub(super) fn decode_text(
    source: &mut TextSource<'_, '_>,
    contexts: &mut [Context],
    params: &TextParams,
    symbols: &[Arc<Bitmap>],
    region: &mut Bitmap,
    budget: &mut Budget,
) -> Result<(), CodecError> {
    let strip = 1_i64 << params.strip_bits;
    // Sums of at most 2^32 numbers of 32 bits, checked against this after each step.
    let in_range = |value: i64| {
        if value.unsigned_abs() < 1 << 40 {
            Ok(value)
        } else {
            Err(OUT_OF_RANGE)
        }
    };
    let mut strip_t = -i64::from(source.delta_t()?) * strip;
    let mut first_s = 0_i64;
    let mut done = 0;
    while done < params.instances {
        strip_t = in_range(strip_t + i64::from(source.delta_t()?) * strip)?;
        first_s = in_range(first_s + i64::from(source.first_s()?))?;
        let mut s = first_s;
        loop {
            // Sound data ends the strip after the last symbol; damaged data may not.
            if done >= params.instances {
                return Ok(());
            }
            budget.use_work(16)?;
            let t = strip_t + i64::from(source.t_in_strip(params.strip_bits)?);
            let id = source.id()?;
            let symbol = symbols
                .get(id)
                .ok_or(CodecError::Corrupt("JBIG2 symbol does not exist"))?;
            let refined = match &params.refinement {
                Some(refinement) if source.is_refined()? => {
                    Some(source.refined(symbol, refinement, contexts, budget)?)
                }
                _ => None,
            };
            let bitmap = refined.as_ref().unwrap_or(symbol);
            let (width, height) = (i64::from(bitmap.width()), i64::from(bitmap.height()));
            let (length, ends_at_corner) = if params.transposed {
                (height, params.from_bottom)
            } else {
                (width, params.from_right)
            };
            if ends_at_corner {
                s += length - 1;
            }
            let (mut x, mut y) = if params.transposed { (t, s) } else { (s, t) };
            if params.from_right {
                x -= width - 1;
            }
            if params.from_bottom {
                y -= height - 1;
            }
            region.combine(bitmap, x, y, params.operator, budget)?;
            if !ends_at_corner {
                s += length - 1;
            }
            if let Some(refined) = refined {
                budget.release(refined);
            }
            done += 1;
            let Some(delta) = source.delta_s()? else {
                break;
            };
            s = in_range(s + i64::from(delta) + i64::from(params.spacing))?;
        }
    }
    Ok(())
}
