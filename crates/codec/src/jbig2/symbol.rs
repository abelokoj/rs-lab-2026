//! Symbol dictionaries (T.88, 6.5).

use std::sync::Arc;

use super::arith::{ArithmeticDecoder, Context, IntegerDecoder};
use super::bitmap::{Bitmap, Budget, Operator};
use super::generic::{GenericParams, RefinementParams, decode_generic, decode_refinement};
use super::huffman::{HuffmanTable, Standard};
use super::text::{TextIntegers, TextParams, TextSource, TextTables, decode_text, sized_block};
use crate::CodecError;
use crate::bits::Bits;
use crate::ccitt::decode_mmr;

const TRUNCATED: CodecError = CodecError::Corrupt("JBIG2 data ends too soon");
const OUT_OF_RANGE: CodecError = CodecError::Corrupt("JBIG2 number is out of range");
const TOO_MANY: CodecError = CodecError::Corrupt("JBIG2 dictionary has too many symbols");

/// What a dictionary segment says about its symbols.
#[derive(Debug, Clone)]
pub(super) struct DictionaryParams {
    pub(super) exported: u32,
    pub(super) new: u32,
    /// How single symbols are coded.
    pub(super) generic: GenericParams,
    /// Set if symbols are coded as changes to other symbols.
    pub(super) refinement: Option<RefinementParams>,
}

/// Huffman tables for the numbers in a dictionary.
pub(super) struct DictionaryTables {
    pub(super) delta_height: HuffmanTable,
    pub(super) delta_width: HuffmanTable,
    pub(super) bitmap_size: HuffmanTable,
    pub(super) instances: HuffmanTable,
}

/// Probabilities that a later dictionary can go on using.
#[derive(Debug, Clone, Default)]
pub(super) struct Contexts {
    pub(super) generic: Vec<Context>,
    pub(super) refinement: Vec<Context>,
}

/// A decoded dictionary.
#[derive(Debug, Default)]
pub(super) struct SymbolDictionary {
    pub(super) symbols: Vec<Arc<Bitmap>>,
    /// Set if the segment says that its contexts are used again.
    pub(super) contexts: Option<Contexts>,
}

/// Bits needed to number `count` symbols.
pub(super) fn id_length(count: usize) -> u32 {
    count.next_power_of_two().trailing_zeros()
}

/// Decodes the symbols of a dictionary. `inputs` are the symbols of the dictionaries it refers to.
///
/// Returns the exported symbols.
pub(super) fn decode_symbols(
    data: &[u8],
    params: &DictionaryParams,
    tables: Option<&DictionaryTables>,
    contexts: &mut Contexts,
    inputs: Vec<Arc<Bitmap>>,
    budget: &mut Budget,
) -> Result<Vec<Arc<Bitmap>>, CodecError> {
    let input_count = inputs.len();
    let total = (params.new as usize)
        .checked_add(input_count)
        .ok_or(TOO_MANY)?;
    // Room for the list, and for the contexts of symbol numbers.
    let entry = size_of::<Arc<Bitmap>>() + 4 * size_of::<Context>();
    budget.use_memory(total.checked_mul(entry).ok_or(TOO_MANY)?)?;
    let mut builder = Builder {
        params,
        contexts,
        symbols: inputs,
        total,
        budget,
    };
    let flags = match tables {
        Some(tables) => builder.huffman(data, tables)?,
        None => builder.arithmetic(data)?,
    };
    let mut symbols = builder.symbols;
    if flags.len() != symbols.len() {
        return Err(CodecError::Corrupt("JBIG2 dictionary exports are damaged"));
    }
    let mut flags = flags.into_iter();
    symbols.retain(|_| flags.next().unwrap_or(false));
    if symbols.len() != params.exported as usize {
        return Err(CodecError::Corrupt("JBIG2 dictionary exports are damaged"));
    }
    Ok(symbols)
}

struct Builder<'a> {
    params: &'a DictionaryParams,
    contexts: &'a mut Contexts,
    /// Input symbols, then new ones.
    symbols: Vec<Arc<Bitmap>>,
    /// Number of symbols there will be.
    total: usize,
    budget: &'a mut Budget,
}

impl Builder<'_> {
    fn push(&mut self, symbol: Bitmap) -> Result<(), CodecError> {
        if self.symbols.len() >= self.total {
            return Err(TOO_MANY);
        }
        self.symbols.push(Arc::new(symbol));
        Ok(())
    }

    /// Decodes a symbol made of `instances` other symbols.
    fn aggregate(
        &mut self,
        source: &mut TextSource<'_, '_>,
        instances: i32,
        refinement: &RefinementParams,
        (width, height): (u32, u32),
    ) -> Result<Bitmap, CodecError> {
        let text = TextParams {
            instances: u32::try_from(instances).map_err(|_| OUT_OF_RANGE)?,
            strip_bits: 0,
            from_right: false,
            from_bottom: false,
            transposed: false,
            operator: Operator::Or,
            spacing: 0,
            refinement: Some(refinement.clone()),
        };
        let mut symbol = self.budget.bitmap(width, height)?;
        decode_text(
            source,
            &mut self.contexts.refinement,
            &text,
            &self.symbols,
            &mut symbol,
            self.budget,
        )?;
        Ok(symbol)
    }

    /// Decodes a symbol that is a changed copy of symbol `id`.
    fn refine(
        &mut self,
        decoder: &mut ArithmeticDecoder<'_>,
        id: usize,
        shift: (i32, i32),
        refinement: &RefinementParams,
        (width, height): (u32, u32),
    ) -> Result<Bitmap, CodecError> {
        let reference = self
            .symbols
            .get(id)
            .ok_or(CodecError::Corrupt("JBIG2 symbol does not exist"))?;
        let mut symbol = self.budget.bitmap(width, height)?;
        decode_refinement(
            decoder,
            &mut self.contexts.refinement,
            refinement,
            reference,
            shift,
            &mut symbol,
            self.budget,
        )?;
        Ok(symbol)
    }

    /// Decodes all symbols in arithmetic coding. Returns which symbols are exported.
    fn arithmetic(&mut self, data: &[u8]) -> Result<Vec<bool>, CodecError> {
        let params = self.params;
        let mut decoder = ArithmeticDecoder::new(data);
        let mut delta_height = IntegerDecoder::new();
        let mut delta_width = IntegerDecoder::new();
        let mut instances = IntegerDecoder::new();
        let mut export = IntegerDecoder::new();
        let mut text = TextIntegers::new(id_length(self.total));
        let mut height = 0;
        while self.symbols.len() < self.total {
            self.budget.use_work(16)?;
            height = add(height, delta_height.value(&mut decoder)?)?;
            let mut width = 0;
            while let Some(delta) = delta_width.decode(&mut decoder)? {
                width = add(width, delta)?;
                let size = (width, height);
                let symbol = if let Some(refinement) = &params.refinement {
                    let count = instances.value(&mut decoder)?;
                    if count == 1 {
                        let id = text.id.decode(&mut decoder);
                        let [_, _, dx, dy] = &mut text.refinement;
                        let shift = (dx.value(&mut decoder)?, dy.value(&mut decoder)?);
                        self.refine(&mut decoder, id, shift, refinement, size)?
                    } else {
                        let mut source = TextSource::Arithmetic {
                            decoder: &mut decoder,
                            integers: &mut text,
                        };
                        self.aggregate(&mut source, count, refinement, size)?
                    }
                } else {
                    let mut symbol = self.budget.bitmap(width, height)?;
                    decode_generic(
                        &mut decoder,
                        &mut self.contexts.generic,
                        &params.generic,
                        None,
                        &mut symbol,
                        self.budget,
                    )?;
                    symbol
                };
                self.push(symbol)?;
            }
        }
        export_flags(self.total, || export.value(&mut decoder))
    }

    /// Decodes all symbols in Huffman coding. Returns which symbols are exported.
    fn huffman(&mut self, data: &[u8], tables: &DictionaryTables) -> Result<Vec<bool>, CodecError> {
        let params = self.params;
        let mut bits = Bits::new(data);
        let id_length = id_length(self.total).max(1);
        // Symbols in a dictionary are numbered with plain binary numbers.
        let text = params.refinement.is_some().then(|| TextTables {
            first_s: HuffmanTable::standard(Standard::B6),
            delta_s: HuffmanTable::standard(Standard::B8),
            delta_t: HuffmanTable::standard(Standard::B11),
            refinement: std::array::from_fn(|_| HuffmanTable::standard(Standard::B15)),
            refinement_size: HuffmanTable::standard(Standard::B1),
            id: HuffmanTable::binary(id_length as u8),
        });
        let mut height = 0;
        let mut widths = Vec::new();
        while self.symbols.len() < self.total {
            height = add(height, tables.delta_height.value(&mut bits)?)?;
            let mut width = 0;
            let mut total_width = 0_u32;
            widths.clear();
            while let Some(delta) = tables.delta_width.decode(&mut bits)? {
                width = add(width, delta)?;
                if let (Some(refinement), Some(text)) = (&params.refinement, &text) {
                    let count = tables.instances.value(&mut bits)?;
                    let size = (width, height);
                    let symbol = if count == 1 {
                        let id = bits.read(id_length).ok_or(TRUNCATED)? as usize;
                        let [_, _, dx, dy] = &text.refinement;
                        let shift = (dx.value(&mut bits)?, dy.value(&mut bits)?);
                        let block = sized_block(&mut bits, &text.refinement_size)?;
                        let mut decoder = ArithmeticDecoder::new(block);
                        self.refine(&mut decoder, id, shift, refinement, size)?
                    } else {
                        let mut source = TextSource::Huffman {
                            bits: &mut bits,
                            tables: text,
                        };
                        self.aggregate(&mut source, count, refinement, size)?
                    };
                    self.push(symbol)?;
                } else {
                    if self.symbols.len() + widths.len() >= self.total {
                        return Err(TOO_MANY);
                    }
                    total_width = total_width.checked_add(width).ok_or(OUT_OF_RANGE)?;
                    widths.push(width);
                }
            }
            if !widths.is_empty() {
                let sheet = self.sheet(&mut bits, tables, (total_width, height))?;
                let mut x = 0;
                for &width in &widths {
                    let symbol = sheet.crop(x, 0, width, height, self.budget)?;
                    self.push(symbol)?;
                    x += i64::from(width);
                }
                self.budget.release(sheet);
            }
        }
        let runs = HuffmanTable::standard(Standard::B1);
        export_flags(self.total, || runs.value(&mut bits))
    }

    /// Reads a bitmap that holds all symbols of one height side by side.
    fn sheet(
        &mut self,
        bits: &mut Bits<'_>,
        tables: &DictionaryTables,
        (width, height): (u32, u32),
    ) -> Result<Bitmap, CodecError> {
        let size = usize::try_from(tables.bitmap_size.value(bits)?).map_err(|_| OUT_OF_RANGE)?;
        let blank = self.budget.bitmap(width, height)?;
        let rows = if size == 0 {
            // Not compressed.
            let length = blank.into_data().len();
            bits.take_bytes(length).ok_or(TRUNCATED)?.to_vec()
        } else {
            let data = bits.take_bytes(size).ok_or(TRUNCATED)?;
            if width == 0 {
                return Ok(blank);
            }
            let (rows, _, error) = decode_mmr(data, width, height);
            if let Some(error) = error {
                return Err(error);
            }
            rows
        };
        Ok(Bitmap::from_rows(width, height, rows))
    }
}

fn add(size: u32, delta: i32) -> Result<u32, CodecError> {
    size.checked_add_signed(delta).ok_or(OUT_OF_RANGE)
}

/// Reads run lengths of symbols that are left out and exported in turn, until all are covered.
fn export_flags(
    total: usize,
    mut run: impl FnMut() -> Result<i32, CodecError>,
) -> Result<Vec<bool>, CodecError> {
    let mut flags = Vec::new();
    let mut exported = false;
    let mut empty_runs = 0;
    while flags.len() < total {
        let length = usize::try_from(run()?).map_err(|_| OUT_OF_RANGE)?;
        if length > total - flags.len() {
            return Err(OUT_OF_RANGE);
        }
        empty_runs = if length == 0 { empty_runs + 1 } else { 0 };
        if empty_runs > 4 {
            return Err(CodecError::Corrupt("JBIG2 dictionary exports are damaged"));
        }
        flags.resize(flags.len() + length, exported);
        exported = !exported;
    }
    Ok(flags)
}
