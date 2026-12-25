//! JPEG compression as TIFF 6.0 first defined it (`Compression` 6).
//!
//! Its rules were unclear, so files differ. Some hold a whole JPEG file that one tag points
//! to. Others have strips that are JPEG files. Others keep only the entropy-coded data in the
//! strips and the tables behind tags, and then a JPEG header is built from the tags here.

use super::directory::{Directory, tag};
use super::unpack::{Unpacked, embedded};
use super::{Chunk, Page, SHORT, Size};
use crate::CodecError;
use crate::image::jpeg::{self, Inks};
use crate::image::{DecodeOptions, DecodedImage};

const START: &[u8] = b"\xff\xd8";
const END: &[u8] = b"\xff\xd9";

/// Decodes the JPEG file that holds the whole page, if there is one.
pub(super) fn whole_image(
    page: &Page<'_>,
    directory: &Directory<'_>,
    limit: usize,
) -> Option<(Chunk, Option<CodecError>)> {
    let start = usize::try_from(directory.number(tag::OLD_JPEG_FILE)?).ok()?;
    let rest = page.file.data.get(start..)?;
    if !rest.starts_with(START) {
        return None;
    }
    let length = directory
        .number(tag::OLD_JPEG_LENGTH)
        .and_then(|length| usize::try_from(length).ok())
        .filter(|&length| length > 0)
        .unwrap_or(rest.len());
    let file = &rest[..length.min(rest.len())];
    let fits = |image: &DecodedImage| {
        image.image.width >= page.size.width && image.image.height >= page.size.height
    };
    let decoded = read(page, file, limit).ok().filter(fits).or_else(|| {
        // The tag may point to the headers only, with the data in the strips.
        let mut joined = file.strip_suffix(END).unwrap_or(file).to_vec();
        for index in 0..page.offsets.len() {
            joined.extend_from_slice(page.input(index)?);
            // Strips that overlap could otherwise add up to far more than the file.
            if joined.len() > page.file.data.len().saturating_mul(2) {
                return None;
            }
        }
        joined.extend_from_slice(END);
        read(page, &joined, limit).ok().filter(fits)
    })?;
    embedded(decoded).ok()
}

/// Decodes one strip or tile.
pub(super) fn strip(
    page: &Page<'_>,
    directory: &Directory<'_>,
    input: &[u8],
    size: Size,
    limit: usize,
) -> Result<Unpacked, CodecError> {
    if input.starts_with(START) {
        return embedded(read(page, input, limit)?);
    }
    let file = with_header(page, directory, input, size)?;
    embedded(read(page, &file, limit)?)
}

fn read(page: &Page<'_>, file: &[u8], limit: usize) -> Result<DecodedImage, CodecError> {
    let options = DecodeOptions {
        limit,
        ..DecodeOptions::default()
    };
    jpeg::decode_as(file, &options, page.jpeg_transform, Inks::AsStored)
}

/// Builds a baseline JPEG file from the tables behind the tags.
fn with_header(
    page: &Page<'_>,
    directory: &Directory<'_>,
    input: &[u8],
    size: Size,
) -> Result<Vec<u8>, CodecError> {
    const NO_TABLES: CodecError = CodecError::Corrupt("TIFF JPEG tables");
    let side = |side: u32| {
        u16::try_from(side).map_err(|_| CodecError::Unsupported("TIFF JPEG strip size"))
    };
    let count = page.chunk_samples();
    if !(1..=4).contains(&count) {
        return Err(CodecError::Unsupported("TIFF JPEG components"));
    }
    // The tables of component `i`, which start at the offset in the tag.
    let table = |tag, i: usize| {
        let offsets = directory.numbers(tag)?;
        let offset = offsets.get(i).or(offsets.last())?;
        page.file.data.get(usize::try_from(*offset).ok()?..)
    };
    let mut file = START.to_vec();
    for i in 0..count {
        let values = table(tag::OLD_JPEG_Q_TABLES, i)
            .and_then(|table| table.get(..64))
            .ok_or(NO_TABLES)?;
        file.extend([0xff, 0xdb, 0, 67, i as u8]);
        file.extend(values);
        for (class, tag) in [
            (0, tag::OLD_JPEG_DC_TABLES),
            (0x10, tag::OLD_JPEG_AC_TABLES),
        ] {
            let table = table(tag, i).ok_or(NO_TABLES)?;
            // 16 counts, then as many values as the counts add up to.
            let counts = table.get(..16).ok_or(NO_TABLES)?;
            let length = 16 + counts.iter().map(|&n| usize::from(n)).sum::<usize>();
            let body = table.get(..length).ok_or(NO_TABLES)?;
            file.extend([0xff, 0xc4]);
            file.extend((length as u16 + 3).to_be_bytes());
            file.push(class | i as u8);
            file.extend(body);
        }
    }
    if let Some(interval) = directory
        .number(tag::OLD_JPEG_RESTART)
        .and_then(|interval| u16::try_from(interval).ok())
    {
        file.extend([0xff, 0xdd, 0, 4]);
        file.extend(interval.to_be_bytes());
    }
    file.extend([0xff, 0xc0, 0, 8 + 3 * count as u8, 8]);
    file.extend(side(size.height)?.to_be_bytes());
    file.extend(side(size.width)?.to_be_bytes());
    file.push(count as u8);
    let (across, down) = if count == 3 { page.subsampling } else { (1, 1) };
    for i in 0..count as u8 {
        let sampling = if i == 0 {
            (across << 4 | down) as u8
        } else {
            0x11
        };
        file.extend([i + 1, sampling, i]);
    }
    file.extend([0xff, 0xda, 0, 6 + 2 * count as u8, count as u8]);
    for i in 0..count as u8 {
        file.extend([i + 1, i << 4 | i]);
    }
    file.extend([0, 63, 0]);
    if input.is_empty() {
        return Err(SHORT);
    }
    file.extend(input);
    file.extend(END);
    Ok(file)
}
