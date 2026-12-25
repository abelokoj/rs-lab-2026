//! JBIG2 bitmaps (ITU-T T.88), as embedded in PDF or in files of their own.

mod arith;
mod bitmap;
mod generic;
mod halftone;
mod huffman;
mod segment;
mod symbol;
#[cfg(test)]
mod tests;
mod text;

use std::collections::HashMap;
use std::sync::Arc;

use arith::ArithmeticDecoder;
use bitmap::{Bitmap, Budget, Operator};
use generic::{
    GenericParams, Offset, REFINEMENT_OFFSETS, RefinementParams, decode_generic, decode_refinement,
};
use halftone::{Coding, HalftoneParams, decode_halftone, decode_patterns};
use huffman::{HuffmanTable, Standard};
use segment::{RegionInfo, SegmentHeader, number, offsets};
use symbol::{
    Contexts, DictionaryParams, DictionaryTables, SymbolDictionary, decode_symbols, id_length,
};
use text::{TextIntegers, TextParams, TextSource, TextTables, decode_text};

use crate::CodecError;
use crate::bits::Bits;
use crate::ccitt::decode_mmr;

const TRUNCATED: CodecError = CodecError::Corrupt("JBIG2 data ends too soon");
const BAD_REFERENCE: CodecError = CodecError::Corrupt("JBIG2 segment refers to a wrong segment");
const BAD_TABLE_CHOICE: CodecError = CodecError::Corrupt("JBIG2 Huffman table does not exist");

/// The first bytes of a JBIG2 file.
const FILE_ID: [u8; 8] = [0x97, 0x4A, 0x42, 0x32, 0x0D, 0x0A, 0x1A, 0x0A];

/// The segment kind that ends a file.
const END_OF_FILE: u32 = 51;
/// The shortest segment header in bytes. PDF streams may end with a few stray bytes.
const SHORTEST_HEADER: usize = 11;

/// A decoded page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Jbig2Page {
    /// Pixels per row.
    pub width: u32,
    /// Number of rows.
    pub height: u32,
    /// One bit per pixel, 1 for black, with the leftmost in the highest bit. Each row starts on a
    /// new byte.
    pub data: Vec<u8>,
    /// The first error found. The page then holds everything that could still be drawn.
    pub error: Option<CodecError>,
}

/// Decodes JBIG2 data embedded in a PDF stream.
///
/// `globals` holds segments shared between streams. The page takes at most `limit` bytes. Note
/// that 1 stands for black, while `JBIG2Decode` as done by [`decode`](crate::decode) gives 0 for
/// black.
#[must_use]
pub fn decode_embedded(data: &[u8], globals: Option<&[u8]>, limit: usize) -> Jbig2Page {
    let mut decoder = Decoder::new(limit);
    for part in globals.into_iter().chain([data]) {
        let result = decoder.sequence(&mut Bits::new(part), None);
        decoder.note(result);
    }
    decoder.finish()
}

/// Decodes one page of a JBIG2 file. Pages usually count from 1.
///
/// The page takes at most `limit` bytes.
#[must_use]
pub fn decode_file(data: &[u8], page: u32, limit: usize) -> Jbig2Page {
    let mut decoder = Decoder::new(limit);
    let result = decoder.file(data, page);
    decoder.note(result);
    decoder.finish()
}

/// What a segment leaves behind for later ones.
enum Stored {
    Symbols(SymbolDictionary),
    Patterns(Vec<Bitmap>),
    Table(Box<HuffmanTable>),
    Region(Bitmap),
}

/// The page being drawn.
struct Page {
    bitmap: Bitmap,
    /// The byte that blank rows are filled with.
    blank: u8,
    /// Whether the height was left open, so that the page grows as needed.
    grows: bool,
}

struct Decoder {
    limit: usize,
    budget: Budget,
    page: Option<Page>,
    stored: HashMap<u32, Stored>,
    error: Option<CodecError>,
}

impl Decoder {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            budget: Budget::new(),
            page: None,
            stored: HashMap::new(),
            error: None,
        }
    }

    /// Keeps the first error.
    fn note(&mut self, result: Result<(), CodecError>) {
        if let Err(error) = result {
            self.error.get_or_insert(error);
        }
    }

    fn finish(self) -> Jbig2Page {
        let Some(page) = self.page else {
            let no_page = CodecError::Corrupt("JBIG2 data has no page");
            return Jbig2Page {
                error: self.error.or(Some(no_page)),
                ..Jbig2Page::default()
            };
        };
        Jbig2Page {
            width: page.bitmap.width(),
            height: page.bitmap.height(),
            data: page.bitmap.into_data(),
            error: self.error,
        }
    }

    fn file(&mut self, data: &[u8], page: u32) -> Result<(), CodecError> {
        let rest = data
            .strip_prefix(&FILE_ID)
            .ok_or(CodecError::Corrupt("not a JBIG2 file"))?;
        let mut bits = Bits::new(rest);
        let flags = number(&mut bits, 1)?;
        if flags & 2 == 0 {
            // The number of pages.
            number(&mut bits, 4)?;
        }
        if flags & 1 != 0 {
            return self.sequence(&mut bits, Some(page));
        }
        // Random access: all headers come first.
        let mut headers: Vec<SegmentHeader> = Vec::new();
        while headers.last().is_none_or(|last| last.kind != END_OF_FILE) {
            match SegmentHeader::parse(&mut bits) {
                Ok(header) => headers.push(header),
                Err(error) => {
                    self.note(Err(error));
                    break;
                }
            }
        }
        for header in &headers {
            self.next_segment(header, &mut bits, Some(page))?;
        }
        Ok(())
    }

    /// Decodes segments that each have their data after their header.
    fn sequence(&mut self, bits: &mut Bits<'_>, page: Option<u32>) -> Result<(), CodecError> {
        while bits.rest().len() >= SHORTEST_HEADER {
            let header = SegmentHeader::parse(bits)?;
            self.next_segment(&header, bits, page)?;
        }
        Ok(())
    }

    /// Takes the data of a segment and decodes it if it belongs to `page`.
    ///
    /// Fails only if the segments after it cannot be found.
    fn next_segment(
        &mut self,
        header: &SegmentHeader,
        bits: &mut Bits<'_>,
        page: Option<u32>,
    ) -> Result<(), CodecError> {
        let data = header.take_data(bits)?;
        if page.is_none_or(|page| header.page == 0 || header.page == page) {
            let result = self.segment(header, data);
            self.note(result);
        }
        if header.length.is_some_and(|length| length > data.len()) {
            return Err(TRUNCATED);
        }
        Ok(())
    }

    fn segment(&mut self, header: &SegmentHeader, data: &[u8]) -> Result<(), CodecError> {
        let mut bits = Bits::new(data);
        let bits = &mut bits;
        match header.kind {
            0 => {
                let dictionary = self.symbol_dictionary(header, bits)?;
                self.store(header, Stored::Symbols(dictionary))
            }
            4 | 6 | 7 => self.region(header, bits, Self::text_region),
            16 => {
                let patterns = self.pattern_dictionary(bits)?;
                self.store(header, Stored::Patterns(patterns))
            }
            20 | 22 | 23 => self.region(header, bits, Self::halftone_region),
            36 | 38 | 39 => self.region(header, bits, Self::generic_region),
            40 | 42 | 43 => self.region(header, bits, Self::refinement_region),
            48 => self.start_page(bits),
            50 => {
                let last_row = number(bits, 4)?;
                self.grow_page(last_row.saturating_add(1))
            }
            53 => {
                self.budget.use_memory(data.len().saturating_mul(16))?;
                let table = HuffmanTable::parse(data)?;
                self.store(header, Stored::Table(Box::new(table)))
            }
            // End of page, end of file, profiles, extensions such as comments.
            49 | END_OF_FILE | 52 | 62 => Ok(()),
            _ => Err(CodecError::Unsupported("JBIG2 segment kind")),
        }
    }

    fn store(&mut self, header: &SegmentHeader, item: Stored) -> Result<(), CodecError> {
        // Each segment may also be empty but for its header.
        self.budget.use_memory(size_of::<Stored>() * 2)?;
        self.stored.insert(header.number, item);
        Ok(())
    }

    fn start_page(&mut self, bits: &mut Bits<'_>) -> Result<(), CodecError> {
        if self.page.is_some() {
            return Err(CodecError::Corrupt("JBIG2 data has more than one page"));
        }
        let width = number(bits, 4)?;
        let height = number(bits, 4)?;
        // The resolution.
        bits.read(32).and(bits.read(32)).ok_or(TRUNCATED)?;
        let flags = number(bits, 1)?;
        // The size of stripes follows, but each of them also says where it ends.
        let is_black = flags & 4 != 0;
        let grows = height == u32::MAX;
        let mut bitmap = Bitmap::new(width, if grows { 0 } else { height }, self.limit)?;
        if is_black {
            bitmap.fill_black();
        }
        self.page = Some(Page {
            bitmap,
            blank: if is_black { 0xFF } else { 0 },
            grows,
        });
        Ok(())
    }

    /// Makes room for rows up to `height` if the page has no fixed height.
    fn grow_page(&mut self, height: u32) -> Result<(), CodecError> {
        match &mut self.page {
            Some(page) if page.grows && height > page.bitmap.height() => {
                page.bitmap.set_height(height, page.blank, self.limit)
            }
            _ => Ok(()),
        }
    }

    /// Decodes a region with `decode`, then draws it, or stores it if it is an intermediate one.
    ///
    /// After an error, what was decoded of the region is still drawn.
    fn region(
        &mut self,
        header: &SegmentHeader,
        bits: &mut Bits<'_>,
        decode: impl FnOnce(
            &mut Self,
            &SegmentHeader,
            &mut Bits<'_>,
            &RegionInfo,
            &mut Bitmap,
        ) -> Result<(), CodecError>,
    ) -> Result<(), CodecError> {
        let mut info = RegionInfo::parse(bits)?;
        if header.length.is_none() {
            // The number of rows was not known until the end of the data.
            let rows = bits.clone().rest().last_chunk().copied();
            info.height = info
                .height
                .min(rows.map_or(info.height, u32::from_be_bytes));
        }
        let mut bitmap = self.budget.bitmap(info.width, info.height)?;
        let result = decode(self, header, bits, &info, &mut bitmap);
        let is_intermediate = matches!(header.kind, 4 | 20 | 36 | 40);
        if is_intermediate {
            self.store(header, Stored::Region(bitmap))?;
            return result;
        }
        let bottom = i64::from(info.y) + i64::from(info.height);
        let grown = self.grow_page(u32::try_from(bottom.max(0)).unwrap_or(u32::MAX));
        if let Some(page) = &mut self.page {
            page.bitmap.combine(
                &bitmap,
                info.x.into(),
                info.y.into(),
                info.operator,
                &mut self.budget,
            )?;
        }
        self.budget.release(bitmap);
        result.and(grown)
    }

    /// The generic region (7.4.6).
    fn generic_region(
        &mut self,
        _header: &SegmentHeader,
        bits: &mut Bits<'_>,
        info: &RegionInfo,
        bitmap: &mut Bitmap,
    ) -> Result<(), CodecError> {
        let flags = number(bits, 1)?;
        if flags & 1 != 0 {
            if info.width == 0 {
                return Ok(());
            }
            let (rows, _, error) = decode_mmr(bits.rest(), info.width, info.height);
            *bitmap = Bitmap::from_rows(info.width, info.height, rows);
            return error.map_or(Ok(()), Err);
        }
        if flags & 0x10 != 0 {
            return Err(CodecError::Unsupported("JBIG2 extended template"));
        }
        let params = generic_params(bits, (flags >> 1) & 3, flags & 8 != 0)?;
        decode_generic(
            &mut ArithmeticDecoder::new(bits.rest()),
            &mut params.contexts(),
            &params,
            None,
            bitmap,
            &mut self.budget,
        )
    }

    /// The generic refinement region (7.4.7).
    fn refinement_region(
        &mut self,
        header: &SegmentHeader,
        bits: &mut Bits<'_>,
        info: &RegionInfo,
        bitmap: &mut Bitmap,
    ) -> Result<(), CodecError> {
        let flags = number(bits, 1)?;
        let params = refinement_params(bits, flags & 1, flags & 2 != 0)?;
        let referred = header.referred.iter().find_map(|number| {
            if let Some(Stored::Region(region)) = self.stored.get(number) {
                Some(region)
            } else {
                None
            }
        });
        let crop;
        let reference = match (referred, &self.page) {
            (Some(region), _) => region,
            (None, Some(page)) if header.referred.is_empty() => {
                crop = page.bitmap.crop(
                    info.x.into(),
                    info.y.into(),
                    info.width,
                    info.height,
                    &mut self.budget,
                )?;
                &crop
            }
            _ => return Err(BAD_REFERENCE),
        };
        decode_refinement(
            &mut ArithmeticDecoder::new(bits.rest()),
            &mut params.contexts(),
            &params,
            reference,
            (0, 0),
            bitmap,
            &mut self.budget,
        )
    }

    /// The pattern dictionary (7.4.4).
    fn pattern_dictionary(&mut self, bits: &mut Bits<'_>) -> Result<Vec<Bitmap>, CodecError> {
        let flags = number(bits, 1)?;
        let size = (number(bits, 1)? as u8, number(bits, 1)? as u8);
        let count = number(bits, 4)?
            .checked_add(1)
            .ok_or(CodecError::LimitExceeded)?;
        decode_patterns(bits.rest(), coding(flags), count, size, &mut self.budget)
    }

    /// The halftone region (7.4.5).
    fn halftone_region(
        &mut self,
        header: &SegmentHeader,
        bits: &mut Bits<'_>,
        _info: &RegionInfo,
        bitmap: &mut Bitmap,
    ) -> Result<(), CodecError> {
        let flags = number(bits, 1)?;
        let params = HalftoneParams {
            coding: coding(flags),
            skips_hidden: flags & 8 != 0,
            operator: Operator::from_bits((flags >> 4) & 7),
            columns: number(bits, 4)?,
            rows: number(bits, 4)?,
            origin: (number(bits, 4)? as i32, number(bits, 4)? as i32),
            step: (number(bits, 2)? as u16, number(bits, 2)? as u16),
        };
        if flags & 0x80 != 0 {
            bitmap.fill_black();
        }
        let patterns = header.referred.iter().find_map(|number| {
            if let Some(Stored::Patterns(patterns)) = self.stored.get(number) {
                Some(patterns)
            } else {
                None
            }
        });
        decode_halftone(
            bits.rest(),
            &params,
            patterns.ok_or(BAD_REFERENCE)?,
            bitmap,
            &mut self.budget,
        )
    }

    /// The symbols of all dictionaries that a segment refers to.
    fn symbols(&mut self, header: &SegmentHeader) -> Result<Vec<Arc<Bitmap>>, CodecError> {
        let mut symbols = Vec::new();
        for number in &header.referred {
            if let Some(Stored::Symbols(dictionary)) = self.stored.get(number) {
                let added = &dictionary.symbols;
                // Room for the list, and for the contexts or codes of symbol numbers.
                self.budget.use_memory(added.len().saturating_mul(32))?;
                symbols.extend_from_slice(added);
            }
        }
        Ok(symbols)
    }

    /// The tables that a segment refers to, in order.
    fn tables(&self, header: &SegmentHeader) -> TableChooser<'_> {
        let tables = header.referred.iter().filter_map(|number| {
            if let Some(Stored::Table(table)) = self.stored.get(number) {
                Some(&**table)
            } else {
                None
            }
        });
        TableChooser {
            custom: tables.collect::<Vec<_>>().into_iter(),
        }
    }

    /// The symbol dictionary (7.4.2).
    fn symbol_dictionary(
        &mut self,
        header: &SegmentHeader,
        bits: &mut Bits<'_>,
    ) -> Result<SymbolDictionary, CodecError> {
        let flags = number(bits, 2)?;
        let uses_huffman = flags & 1 != 0;
        let uses_refinement = flags & 2 != 0;
        let tables = if uses_huffman {
            let mut chooser = self.tables(header);
            Some(DictionaryTables {
                delta_height: chooser.choose((flags >> 2) & 3, &[Standard::B4, Standard::B5])?,
                delta_width: chooser.choose((flags >> 4) & 3, &[Standard::B2, Standard::B3])?,
                bitmap_size: chooser.choose_custom(flags & 0x40 != 0, Standard::B1)?,
                instances: chooser.choose_custom(flags & 0x80 != 0, Standard::B1)?,
            })
        } else {
            None
        };
        let template = (flags >> 10) & 3;
        let generic = if uses_huffman {
            GenericParams {
                template: 0,
                typical: false,
                adaptive: [(0, 0); 4],
            }
        } else {
            generic_params(bits, template, false)?
        };
        let refinement = if uses_refinement {
            Some(refinement_params(bits, (flags >> 12) & 1, false)?)
        } else {
            None
        };
        let params = DictionaryParams {
            exported: number(bits, 4)?,
            new: number(bits, 4)?,
            generic,
            refinement,
        };

        let mut contexts = Contexts {
            generic: params.generic.contexts(),
            refinement: params
                .refinement
                .as_ref()
                .map(RefinementParams::contexts)
                .unwrap_or_default(),
        };
        if flags & 0x100 != 0 {
            let last = header.referred.iter().rev().find_map(|number| {
                if let Some(Stored::Symbols(dictionary)) = self.stored.get(number) {
                    Some(dictionary)
                } else {
                    None
                }
            });
            let kept = last
                .and_then(|dictionary| dictionary.contexts.as_ref())
                .ok_or(BAD_REFERENCE)?;
            // They fit only if both dictionaries use the same templates.
            if !uses_huffman {
                reuse(&mut contexts.generic, &kept.generic)?;
            }
            if uses_refinement {
                reuse(&mut contexts.refinement, &kept.refinement)?;
            }
        }
        let inputs = self.symbols(header)?;
        let symbols = decode_symbols(
            bits.rest(),
            &params,
            tables.as_ref(),
            &mut contexts,
            inputs,
            &mut self.budget,
        )?;
        let contexts = if flags & 0x200 != 0 {
            self.budget
                .use_memory(contexts.generic.len() + contexts.refinement.len())?;
            Some(contexts)
        } else {
            None
        };
        Ok(SymbolDictionary { symbols, contexts })
    }

    /// The text region (7.4.3).
    fn text_region(
        &mut self,
        header: &SegmentHeader,
        bits: &mut Bits<'_>,
        _info: &RegionInfo,
        bitmap: &mut Bitmap,
    ) -> Result<(), CodecError> {
        let flags = number(bits, 2)?;
        let uses_huffman = flags & 1 != 0;
        let huffman_flags = if uses_huffman { number(bits, 2)? } else { 0 };
        let refinement = if flags & 2 != 0 {
            Some(refinement_params(bits, flags >> 15, false)?)
        } else {
            None
        };
        // A signed number of 5 bits.
        let spacing = ((flags >> 10) & 0x1F) as i32;
        let params = TextParams {
            instances: number(bits, 4)?,
            strip_bits: (flags >> 2) & 3,
            from_right: flags & 0x20 != 0,
            from_bottom: flags & 0x10 == 0,
            transposed: flags & 0x40 != 0,
            operator: Operator::from_bits((flags >> 7) & 3),
            spacing: if spacing >= 16 { spacing - 32 } else { spacing },
            refinement,
        };
        if flags & 0x200 != 0 {
            bitmap.fill_black();
        }
        let symbols = self.symbols(header)?;
        let mut contexts = params
            .refinement
            .as_ref()
            .map(RefinementParams::contexts)
            .unwrap_or_default();

        if uses_huffman {
            let tables = self.text_tables(header, huffman_flags, bits, symbols.len())?;
            let mut source = TextSource::Huffman {
                bits,
                tables: &tables,
            };
            decode_text(
                &mut source,
                &mut contexts,
                &params,
                &symbols,
                bitmap,
                &mut self.budget,
            )
        } else {
            let mut decoder = ArithmeticDecoder::new(bits.rest());
            let mut source = TextSource::Arithmetic {
                decoder: &mut decoder,
                integers: &mut TextIntegers::new(id_length(symbols.len())),
            };
            decode_text(
                &mut source,
                &mut contexts,
                &params,
                &symbols,
                bitmap,
                &mut self.budget,
            )
        }
    }

    fn text_tables(
        &self,
        header: &SegmentHeader,
        flags: u32,
        bits: &mut Bits<'_>,
        symbol_count: usize,
    ) -> Result<TextTables, CodecError> {
        const REFINEMENT: &[Standard] = &[Standard::B14, Standard::B15];
        let mut chooser = self.tables(header);
        let mut choose =
            |shift: u32, standard: &[Standard]| chooser.choose((flags >> shift) & 3, standard);
        let first_s = choose(0, &[Standard::B6, Standard::B7])?;
        let delta_s = choose(2, &[Standard::B8, Standard::B9, Standard::B10])?;
        let delta_t = choose(4, &[Standard::B11, Standard::B12, Standard::B13])?;
        let refinement = [
            choose(6, REFINEMENT)?,
            choose(8, REFINEMENT)?,
            choose(10, REFINEMENT)?,
            choose(12, REFINEMENT)?,
        ];
        Ok(TextTables {
            first_s,
            delta_s,
            delta_t,
            refinement,
            refinement_size: chooser.choose_custom(flags & 0x4000 != 0, Standard::B1)?,
            id: symbol_id_table(bits, symbol_count)?,
        })
    }
}

/// Picks Huffman tables, taking custom ones in the order in which a segment refers to them.
struct TableChooser<'a> {
    custom: std::vec::IntoIter<&'a HuffmanTable>,
}

impl TableChooser<'_> {
    /// A choice of 3 stands for the next custom table.
    fn choose(&mut self, choice: u32, standard: &[Standard]) -> Result<HuffmanTable, CodecError> {
        if choice == 3 {
            return self.custom.next().cloned().ok_or(BAD_TABLE_CHOICE);
        }
        let table = standard.get(choice as usize).ok_or(BAD_TABLE_CHOICE)?;
        Ok(HuffmanTable::standard(*table))
    }

    fn choose_custom(
        &mut self,
        is_custom: bool,
        standard: Standard,
    ) -> Result<HuffmanTable, CodecError> {
        self.choose(if is_custom { 3 } else { 0 }, &[standard])
    }
}

fn reuse(contexts: &mut [u8], kept: &[u8]) -> Result<(), CodecError> {
    if contexts.len() != kept.len() {
        return Err(BAD_REFERENCE);
    }
    contexts.copy_from_slice(kept);
    Ok(())
}

fn coding(flags: u32) -> Coding {
    if flags & 1 != 0 {
        Coding::Mmr
    } else {
        Coding::Arithmetic(((flags >> 1) & 3) as u8)
    }
}

/// Reads the adaptive pixels of a generic region.
fn generic_params(
    bits: &mut Bits<'_>,
    template: u32,
    typical: bool,
) -> Result<GenericParams, CodecError> {
    let adaptive: [Offset; 4] = if template == 0 {
        offsets(bits)?
    } else {
        let [first] = offsets(bits)?;
        [first, (0, 0), (0, 0), (0, 0)]
    };
    Ok(GenericParams {
        template: template as u8,
        typical,
        adaptive,
    })
}

/// Reads the adaptive pixels of a refinement, which only template 0 has.
fn refinement_params(
    bits: &mut Bits<'_>,
    template: u32,
    typical: bool,
) -> Result<RefinementParams, CodecError> {
    Ok(RefinementParams {
        template: template as u8,
        typical,
        adaptive: if template == 0 {
            offsets(bits)?
        } else {
            REFINEMENT_OFFSETS
        },
    })
}

/// Reads the codes for symbol numbers in a text region (7.4.3.1.7).
fn symbol_id_table(bits: &mut Bits<'_>, count: usize) -> Result<HuffmanTable, CodecError> {
    let mut run_lengths = [0; 35];
    for length in &mut run_lengths {
        *length = bits.read(4).ok_or(TRUNCATED)? as u8;
    }
    let runs = HuffmanTable::from_lengths(&run_lengths);
    let mut lengths: Vec<u8> = Vec::new();
    while lengths.len() < count {
        let (length, times) = match runs.value(bits)? {
            32 => {
                let last = lengths
                    .last()
                    .ok_or(CodecError::Corrupt("JBIG2 symbol codes"))?;
                (*last, 3 + bits.read(2).ok_or(TRUNCATED)?)
            }
            33 => (0, 3 + bits.read(3).ok_or(TRUNCATED)?),
            34 => (0, 11 + bits.read(7).ok_or(TRUNCATED)?),
            length => (length as u8, 1),
        };
        lengths.resize((lengths.len() + times as usize).min(count), length);
    }
    bits.align();
    Ok(HuffmanTable::from_lengths(&lengths))
}
