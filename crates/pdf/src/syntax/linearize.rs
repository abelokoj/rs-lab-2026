//! Linearized files (ISO 32000-2, annex F): writing them, and reading their page hints.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rupdf_core::BitReader;

use super::edit::Edit;
use super::error::SyntaxError;
use super::file::{File, check_cancel};
use super::object::{Dict, ObjRef, Object, Stream, int};
use super::serialize::write_dict;
use super::write::{BodyWriter, for_each_reference, plain_body, table_line};

/// Entries that lead from a page's objects back to the page or to the whole document.
const UPWARD_KEYS: [&str; 3] = ["Parent", "P", "StructParent"];

/// Objects counted over all pages. Pages that share very many objects make the hints huge.
const MAX_USES: usize = 50_000_000;

/// The bytes before the first item of the page hints that has one entry per page.
const PAGE_HINT_HEADER: usize = 36;

/// Rebuilds the page tree so that every page is an object that inherits nothing.
pub(crate) fn flatten_pages(file: &File) -> Result<File, SyntaxError> {
    let count = file.page_count();
    if count == 0 {
        return Err(SyntaxError::InvalidOption(
            "a file without pages cannot be linearized",
        ));
    }
    let mut edit = Edit::new(file);
    let order: Vec<usize> = (0..count).collect();
    edit.rearrange_pages(&order)?;
    Ok(edit.commit())
}

/// The objects of a file by their place in a linearized one. All numbers are the old ones.
pub(crate) struct Arrangement {
    /// The catalog and what a reader needs before the first page (part 4).
    document: Vec<u32>,
    /// The first page and everything it uses (part 6).
    first_page: Vec<u32>,
    /// For each later page, the page and what only it uses (part 7).
    pages: Vec<Vec<u32>>,
    /// What several later pages use (part 8).
    shared: Vec<u32>,
    /// Everything else (part 9).
    other: Vec<u32>,
    /// For each later page, the positions of its shared objects in `first_page`, counting on
    /// into `shared`.
    uses: Vec<Vec<u32>>,
}

/// Sorts objects into the parts of a linearized file.
pub(crate) fn arrange(
    file: &File,
    objects: &BTreeMap<u32, Object>,
    aliases: &HashMap<u32, u32>,
) -> Result<Arrangement, SyntaxError> {
    let index = file.page_index()?;
    let page_numbers: Vec<u32> = index
        .entries
        .iter()
        .filter_map(|entry| entry.kid.as_reference())
        .map(|id| id.number)
        .collect();
    let page_set: HashSet<u32> = page_numbers.iter().copied().collect();
    let real = |number: u32| aliases.get(&number).copied().unwrap_or(number);

    let mut document = Vec::new();
    let mut placed = HashSet::new();
    let mut place = |number: u32| {
        let number = real(number);
        if objects.contains_key(&number) && !page_set.contains(&number) && placed.insert(number) {
            document.push(number);
        }
    };
    if let Some(id) = file.trailer().get("Root").and_then(Object::as_reference) {
        place(id.number);
    }
    let root = file.root();
    for key in ["ViewerPreferences", "OpenAction", "AcroForm"] {
        if let Some(id) = root.get(key).and_then(Object::as_reference) {
            place(id.number);
        }
    }
    // The way from the catalog to the first page.
    let mut node = index
        .entries
        .first()
        .and_then(|entry| entry.parent.as_deref());
    while let Some(found) = node {
        if let Some(id) = found.id {
            place(id.number);
        }
        node = found.parent.as_deref();
    }

    let closures: Vec<Vec<u32>> = page_numbers
        .par_iter()
        .map(|page| {
            check_cancel(file.cancel_token())?;
            let mut found = vec![*page];
            let mut seen = HashSet::from([*page]);
            let mut next = 0;
            while let Some(object) = found.get(next).map(|number| objects.get(number)) {
                next += 1;
                let Some(object) = object else {
                    continue;
                };
                for_each_reference(object, &UPWARD_KEYS, &mut |number| {
                    let number = real(number);
                    let elsewhere = page_set.contains(&number) || placed.contains(&number);
                    if !elsewhere && objects.contains_key(&number) && seen.insert(number) {
                        found.push(number);
                    }
                });
            }
            Ok(found)
        })
        .collect::<Result<_, SyntaxError>>()?;
    if closures.iter().map(Vec::len).sum::<usize>() > MAX_USES {
        return Err(SyntaxError::LimitExceeded(
            "the pages share too many objects to linearize the file",
        ));
    }

    let mut closures = closures.into_iter();
    let first_page = closures.next().unwrap_or_default();
    let later: Vec<Vec<u32>> = closures.collect();
    // Where each object that is not private to a page has its hint.
    let mut hints: HashMap<u32, u32> = (0..)
        .zip(&first_page)
        .map(|(position, number)| (*number, position))
        .collect();
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for number in later.iter().flatten() {
        *counts.entry(*number).or_default() += 1;
    }
    let mut shared = Vec::new();
    let mut next = u32::try_from(first_page.len()).unwrap_or(u32::MAX);
    for number in later.iter().flatten() {
        if counts.get(number).is_some_and(|count| *count > 1) && !hints.contains_key(number) {
            hints.insert(*number, next);
            next = next.saturating_add(1);
            shared.push(*number);
        }
    }
    let mut pages = Vec::with_capacity(later.len());
    let mut uses = Vec::with_capacity(later.len());
    for closure in &later {
        uses.push(
            closure
                .iter()
                .filter_map(|number| hints.get(number).copied())
                .collect(),
        );
        let own = closure.iter().filter(|number| !hints.contains_key(number));
        pages.push(own.copied().collect::<Vec<u32>>());
    }
    placed.extend(hints.keys());
    placed.extend(pages.iter().flatten());
    let other = objects
        .keys()
        .filter(|number| !placed.contains(number))
        .copied()
        .collect();
    Ok(Arrangement {
        document,
        first_page,
        pages,
        shared,
        other,
        uses,
    })
}

impl Arrangement {
    /// Lists the objects after the first page, in the order written.
    fn rest(&self) -> impl Iterator<Item = &u32> {
        self.pages
            .iter()
            .flatten()
            .chain(&self.shared)
            .chain(&self.other)
    }

    /// Gives every object its new number, and returns the first number that is left.
    ///
    /// The objects after the first page come first, because the table for them does.
    pub(crate) fn number(&self, is_encrypted: bool, map: &mut HashMap<u32, ObjRef>) -> u32 {
        fn assign<'n>(
            map: &mut HashMap<u32, ObjRef>,
            numbers: impl Iterator<Item = &'n u32>,
            mut next: u32,
        ) -> u32 {
            for number in numbers {
                map.insert(*number, ObjRef::new(next, 0));
                next = next.saturating_add(1);
            }
            next
        }
        let next = assign(map, self.rest(), 1);
        // One number is for the linearization dictionary.
        let next = assign(map, self.document.iter(), next.saturating_add(1));
        // The encryption dictionary and the hint stream come next.
        let next = next.saturating_add(u32::from(is_encrypted) + 1);
        assign(map, self.first_page.iter(), next)
    }

    /// Writes the file after its header, which `out` already holds.
    pub(crate) fn lay_out(
        &self,
        writer: &BodyWriter<'_>,
        objects: &BTreeMap<u32, Object>,
        mut trailer: Dict,
        encryption: Option<&Dict>,
        mut out: Vec<u8>,
    ) -> Result<Vec<u8>, SyntaxError> {
        let bodies = |numbers: &[&u32]| -> Result<Vec<Vec<u8>>, SyntaxError> {
            numbers
                .par_iter()
                .map(|&number| {
                    let found = writer.map.get(number).zip(objects.get(number));
                    // Every number placed is both mapped and present.
                    let (id, object) =
                        found.ok_or(SyntaxError::Damaged("an object went missing"))?;
                    writer.body(*id, object)
                })
                .collect()
        };
        let rest = bodies(&self.rest().collect::<Vec<_>>())?;
        let mut document = bodies(&self.document.iter().collect::<Vec<_>>())?;
        let first_page = bodies(&self.first_page.iter().collect::<Vec<_>>())?;

        let main_size = number_after(rest.len())?;
        let dict_id = ObjRef::new(main_size, 0);
        if let Some(dict) = encryption {
            let id = ObjRef::new(number_after(rest.len() + document.len() + 1)?, 0);
            document.push(plain_body(id, &dict.clone().into(), &writer.style()));
            trailer.set("Encrypt", id);
        }
        let hint_id = ObjRef::new(number_after(rest.len() + document.len() + 1)?, 0);
        let first_page_number = hint_id.number + 1;
        let size = number_after(rest.len() + document.len() + first_page.len() + 2)?;
        trailer.set("Size", size);

        // Everything before the hint stream has a fixed length, whatever the values in it.
        let dict_at = out.len();
        let first_table_at = dict_at + parameters(dict_id, [0; 7]).len();
        let first_count = document.len() + first_page.len() + 2;
        let first_table_len =
            first_section(&trailer, main_size, &vec![0; first_count], 0, writer)?.len();
        let document_at = first_table_at + first_table_len;
        let hints_at = document_at + total(&document);

        let hints = self.hints(hints_at, &first_page, &rest)?;
        let mut dict = Dict::new();
        dict.set("S", int(hints.shared_at));
        let (dict, data) = writer.pack(dict, hints.data);
        let hint_stream = writer.body(hint_id, &Stream::new(dict, data).into())?;

        let first_page_at = hints_at + hint_stream.len();
        let rest_at = first_page_at + total(&first_page);
        let main_table_at = rest_at + total(&rest);
        let mut offsets = vec![dict_at];
        offsets.extend(starts(document_at, &document));
        offsets.push(hints_at);
        offsets.extend(starts(first_page_at, &first_page));

        let table_head = format!("xref\n0 {main_size}");
        let mut main_table = format!("{table_head}\n").into_bytes();
        main_table.extend(table_line(0, u16::MAX, false)?);
        for offset in starts(rest_at, &rest) {
            main_table.extend(table_line(offset as u64, 0, true)?);
        }
        main_table.extend(
            format!("trailer\n<</Size {main_size}>>\nstartxref\n{first_table_at}\n%%EOF\n").bytes(),
        );

        let length = main_table_at + main_table.len();
        if length as u64 > 9_999_999_999 {
            return Err(SyntaxError::LimitExceeded("linearized files end at 10 GB"));
        }
        out.extend(parameters(
            dict_id,
            [
                length,
                hints_at,
                hint_stream.len(),
                first_page_number as usize,
                rest_at,
                self.pages.len() + 1,
                // The white space before the first entry.
                main_table_at + table_head.len(),
            ],
        ));
        out.extend(first_section(
            &trailer,
            main_size,
            &offsets,
            main_table_at,
            writer,
        )?);
        for body in document
            .iter()
            .chain([&hint_stream])
            .chain(&first_page)
            .chain(&rest)
        {
            out.extend_from_slice(body);
        }
        out.extend(main_table);
        Ok(out)
    }

    /// Builds the hint tables (annex F.4). Offsets in them do not count the hint stream itself.
    fn hints(
        &self,
        first_page_at: usize,
        first_page: &[Vec<u8>],
        rest: &[Vec<u8>],
    ) -> Result<Hints, SyntaxError> {
        // For each page, the number of its objects and their length together.
        let mut rest = rest.iter().map(Vec::len);
        let mut counts = vec![first_page.len()];
        let mut lengths = vec![total(first_page)];
        for page in &self.pages {
            counts.push(page.len());
            lengths.push(rest.by_ref().take(page.len()).sum());
        }
        let shared_at = first_page_at + lengths.iter().sum::<usize>();
        let shared_lengths: Vec<usize> = first_page
            .iter()
            .map(Vec::len)
            .chain(rest.take(self.shared.len()))
            .collect();

        let mut bits = BitWriter::default();
        let (least_count, count_bits) = spread(&counts);
        let (least_length, length_bits) = spread(&lengths);
        let most_uses = self.uses.iter().map(Vec::len).max().unwrap_or(0);
        let use_bits = bits_for(most_uses);
        let greatest_use = self.uses.iter().flatten().max().copied().unwrap_or(0);
        let position_bits = bits_for(greatest_use as usize);
        bits.put_32(least_count)?;
        bits.put_32(first_page_at)?;
        bits.put(u64::from(count_bits), 16);
        bits.put_32(least_length)?;
        bits.put(u64::from(length_bits), 16);
        // Contents are not told apart from the other objects of a page: they start with the page
        // and are as long as it.
        bits.put_32(0)?;
        bits.put(0, 16);
        bits.put_32(least_length)?;
        bits.put(u64::from(length_bits), 16);
        bits.put(u64::from(use_bits), 16);
        bits.put(u64::from(position_bits), 16);
        // Where in the page's contents each shared object is needed is not recorded: the
        // numerators take no bits, and the denominator only must not be 0.
        bits.put(0, 16);
        bits.put(1, 16);
        bits.put_column(counts.iter().map(|count| count - least_count), count_bits);
        bits.put_column(
            lengths.iter().map(|length| length - least_length),
            length_bits,
        );
        // The first page's section already holds all that it shares.
        let use_counts = [0].into_iter().chain(self.uses.iter().map(Vec::len));
        bits.put_column(use_counts, use_bits);
        bits.put_column(
            self.uses.iter().flatten().map(|at| *at as usize),
            position_bits,
        );
        bits.put_column(
            lengths.iter().map(|length| length - least_length),
            length_bits,
        );

        let shared_table = bits.bytes.len();
        let first_shared = self.pages.iter().map(Vec::len).sum::<usize>();
        let (least_length, length_bits) = spread(&shared_lengths);
        if self.shared.is_empty() {
            bits.put_32(0)?;
            bits.put_32(0)?;
        } else {
            bits.put_32(first_shared + 1)?;
            bits.put_32(shared_at)?;
        }
        bits.put_32(first_page.len())?;
        bits.put_32(shared_lengths.len())?;
        // Every group is one object, so the number of objects takes no bits.
        bits.put(0, 16);
        bits.put_32(least_length)?;
        bits.put(u64::from(length_bits), 16);
        bits.put_column(
            shared_lengths.iter().map(|length| length - least_length),
            length_bits,
        );
        // No group has a signature.
        bits.put_column(shared_lengths.iter().map(|_| 0), 1);
        Ok(Hints {
            data: bits.bytes,
            shared_at: shared_table,
        })
    }
}

struct Hints {
    data: Vec<u8>,
    /// Where in `data` the shared object table starts.
    shared_at: usize,
}

/// Returns the object number `count` places after 0, plus one.
fn number_after(count: usize) -> Result<u32, SyntaxError> {
    u32::try_from(count)
        .ok()
        .and_then(|count| count.checked_add(1))
        .ok_or(SyntaxError::LimitExceeded("too many objects"))
}

fn total(bodies: &[Vec<u8>]) -> usize {
    bodies.iter().map(Vec::len).sum()
}

/// Returns where each body starts when the first one is at `start`.
fn starts(start: usize, bodies: &[Vec<u8>]) -> impl Iterator<Item = usize> {
    bodies.iter().scan(start, |next, body| {
        let at = *next;
        *next += body.len();
        Some(at)
    })
}

/// Writes the linearization dictionary, always at the same length.
fn parameters(id: ObjRef, values: [usize; 7]) -> Vec<u8> {
    let [length, hints, hints_len, page, page_end, count, table] = values;
    format!(
        "{} 0 obj\n<</Linearized 1/L {length:<10}/H[{hints:<10} {hints_len:<10}]/O {page:<10}\
         /E {page_end:<10}/N {count:<10}/T {table:<10}>>\nendobj\n",
        id.number
    )
    .into_bytes()
}

/// Writes the cross-reference table for the front of the file, always at the same length.
fn first_section(
    trailer: &Dict,
    first: u32,
    offsets: &[usize],
    previous: usize,
    writer: &BodyWriter<'_>,
) -> Result<Vec<u8>, SyntaxError> {
    let mut out = format!("xref\n{first} {}\n", offsets.len()).into_bytes();
    for offset in offsets {
        out.extend(table_line(*offset as u64, 0, true)?);
    }
    out.extend_from_slice(b"trailer\n");
    write_dict(&mut out, trailer, &writer.style());
    // Reopen the dictionary for an entry whose length does not depend on its value.
    out.truncate(out.len() - b">>".len());
    out.extend(format!("/Prev {previous:<10}>>\nstartxref\n0\n%%EOF\n").bytes());
    Ok(out)
}

/// Returns the least value, and the bits needed for the difference to the greatest.
fn spread(values: &[usize]) -> (usize, u32) {
    let least = values.iter().min().copied().unwrap_or(0);
    let greatest = values.iter().max().copied().unwrap_or(0);
    (least, bits_for(greatest - least))
}

const fn bits_for(value: usize) -> u32 {
    usize::BITS - value.leading_zeros()
}

/// Packs numbers of any width, highest bit first.
#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    /// Bits still free in the last byte.
    free: u32,
}

impl BitWriter {
    fn put(&mut self, value: u64, bits: u32) {
        for at in (0..bits).rev() {
            if self.free == 0 {
                self.bytes.push(0);
                self.free = 8;
            }
            self.free -= 1;
            if let Some(last) = self.bytes.last_mut() {
                *last |= ((value >> at & 1) as u8) << self.free;
            }
        }
    }

    fn put_32(&mut self, value: usize) -> Result<(), SyntaxError> {
        let value = u32::try_from(value)
            .map_err(|_| SyntaxError::LimitExceeded("linearized files end at 4 GB"))?;
        self.put(u64::from(value), 32);
        Ok(())
    }

    /// Writes one item for every page or object, then fills up the last byte.
    fn put_column(&mut self, values: impl Iterator<Item = usize>, bits: u32) {
        for value in values {
            self.put(value as u64, bits);
        }
        self.free = 0;
    }
}

impl File {
    /// Returns where the objects of page `index` are in a linearized file, from its hints.
    ///
    /// Fetching these bytes first saves a program that shows a file while it downloads from
    /// asking for one object after another. Objects that several pages share may lie elsewhere.
    /// Returns `None` if the file has no usable hints.
    ///
    /// # Errors
    ///
    /// Returns [`SyntaxError::MissingData`] if the hints themselves have not arrived.
    pub fn page_byte_range(&self, index: usize) -> Result<Option<Range<usize>>, SyntaxError> {
        let Some(linearization) = self.linearization() else {
            return Ok(None);
        };
        // Hints for files that open at another page count pages in a different order.
        if linearization.first_page != 0 || index >= linearization.page_count {
            return Ok(None);
        }
        let hints = linearization.hints.clone();
        self.source_range(hints.clone())?;
        let object = self.object_at(hints.start)?;
        let Some(stream) = object.as_stream() else {
            return Ok(None);
        };
        let data = self.stream_bytes(stream).data;
        let range = read_page_range(
            &data,
            index,
            linearization.page_count,
            linearization.first_page_end,
            &hints,
        );
        Ok(range.filter(|range| range.end <= linearization.length))
    }
}

fn read_page_range(
    data: &[u8],
    index: usize,
    page_count: usize,
    first_page_end: usize,
    hints: &Range<usize>,
) -> Option<Range<usize>> {
    let mut bits = BitReader::new(data);
    bits.skip_bits(32)?;
    let mut first_page_at = usize::try_from(bits.read_bits(32)?).ok()?;
    let count_bits = usize::try_from(bits.read_bits(16)?).ok()?;
    let least_length = usize::try_from(bits.read_bits(32)?).ok()?;
    let length_bits = bits.read_bits(16)?;
    if first_page_at >= hints.start {
        first_page_at = first_page_at.checked_add(hints.len())?;
    }

    let mut bits = BitReader::new(data);
    let counts_len = page_count.checked_mul(count_bits)?.div_ceil(8);
    bits.skip_bits(counts_len.checked_add(PAGE_HINT_HEADER)?.checked_mul(8)?)?;
    let mut read_length =
        || least_length.checked_add(usize::try_from(bits.read_bits(length_bits)?).ok()?);
    let first_length = read_length()?;
    if index == 0 {
        return Some(first_page_at..first_page_at.checked_add(first_length)?);
    }
    let mut start = first_page_end;
    for _ in 1..index {
        start = start.checked_add(read_length()?)?;
    }
    Some(start..start.checked_add(read_length()?)?)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::syntax::write::{WriteOptions, write};
    use crate::syntax::{Available, EncryptionChange, EncryptionSettings, OpenOptions};

    /// Pages with contents of their own, a font on all pages, and one on the later pages.
    fn document(pages: usize) -> File {
        let mut edit = Edit::new(&File::empty());
        let font = edit.add(Object::name("Font1"));
        let later_font = edit.add(Object::name("Font2"));
        for number in 0..pages {
            let text = format!("contents of page {number}").repeat(number + 1);
            let contents = edit.add(Stream::new(Dict::new(), text.into_bytes()));
            let mut page = Dict::new();
            page.set("Contents", contents);
            page.set("Font", font);
            if number > 0 {
                page.set("Later", later_font);
            }
            edit.insert_page(number, page).expect("inserts");
        }
        edit.commit()
    }

    fn linearized(file: &File, encryption: EncryptionChange) -> Vec<u8> {
        let options = WriteOptions {
            linearize: true,
            encryption,
            ..WriteOptions::default()
        };
        write(file, &options).expect("writes")
    }

    fn contents(file: &File, page: usize) -> Result<Vec<u8>, SyntaxError> {
        let page = file.page(page)?;
        let contents = page.dict().get("Contents").cloned().unwrap_or_default();
        let contents = file.try_resolve(&contents)?;
        let stream = contents.as_stream().expect("a stream");
        Ok(file.stream_bytes(stream).data)
    }

    #[test]
    fn the_first_page_needs_only_the_front_of_the_file() {
        for encryption in [
            EncryptionChange::Keep,
            EncryptionChange::Set(EncryptionSettings::default()),
        ] {
            let bytes = linearized(&document(40), encryption);
            let whole = File::open(Arc::from(&bytes[..]), &OpenOptions::default()).expect("opens");
            assert!(!whole.was_repaired());
            assert_eq!(whole.page_count(), 40);
            let parameters = whole.linearization().expect("linearized").clone();
            assert_eq!(parameters.length, bytes.len());

            let options = OpenOptions {
                available: Some(Available::prefix(
                    parameters.first_page_end.max(2048),
                    bytes.len(),
                )),
                ..OpenOptions::default()
            };
            let front = File::open(Arc::from(&bytes[..]), &options).expect("opens");
            assert_eq!(front.page_count(), 40);
            assert_eq!(contents(&front, 0).expect("page 1"), b"contents of page 0");
            let missing = contents(&front, 39);
            assert!(matches!(missing, Err(SyntaxError::MissingData { .. })));
        }
    }

    #[test]
    fn hints_lead_to_every_page() {
        let bytes = linearized(&document(30), EncryptionChange::Keep);
        let file = File::open(Arc::from(&bytes[..]), &OpenOptions::default()).expect("opens");
        for index in 0..30 {
            let range = file
                .page_byte_range(index)
                .expect("the file is complete")
                .expect("hints");
            let part = &bytes[range];
            let id = file.page(index).expect("a page").id().expect("an object");
            assert!(part.starts_with(format!("{} 0 obj\n", id.number).as_bytes()));
            assert!(part.ends_with(b"endobj\n"));
            let text = format!("contents of page {index}");
            assert!(part.windows(text.len()).any(|word| word == text.as_bytes()));
        }
        assert_eq!(file.page_byte_range(30), Ok(None));
    }

    #[test]
    fn a_single_page_and_no_page() {
        let bytes = linearized(&document(1), EncryptionChange::Keep);
        let file = File::open(Arc::from(&bytes[..]), &OpenOptions::default()).expect("opens");
        assert_eq!(contents(&file, 0).expect("page 1"), b"contents of page 0");
        assert!(flatten_pages(&File::empty()).is_err());
    }

    #[test]
    fn damaged_hints_give_nothing() {
        assert_eq!(
            read_page_range(&[0xFF; 64], 3, usize::MAX, 9, &(0..5)),
            None
        );
        assert_eq!(read_page_range(&[], 0, 1, 9, &(0..5)), None);
    }

    #[test]
    fn bits_pack_from_the_top() {
        let mut bits = BitWriter::default();
        bits.put_column([1, 2, 3].into_iter(), 3);
        bits.put(0x8001, 16);
        assert_eq!(bits.bytes, [0b0010_1001, 0b1000_0000, 0x80, 0x01]);
        assert_eq!((bits_for(0), bits_for(1), bits_for(256)), (0, 1, 9));
    }
}
