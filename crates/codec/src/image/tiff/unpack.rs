//! Compression schemes and predictors of TIFF strips and tiles.

use std::borrow::Cow;

use super::directory::Directory;
use super::{Chunk, Colors, Numbers, Page, SHORT, Size, old_jpeg};
use crate::image::bytes::{Bits, Endian};
use crate::image::jpeg::Inks;
use crate::image::{
    DecodeOptions, DecodedImage, checked_size, gif, jpeg, jpeg2000, jxl, packed_stride, webp,
};
use crate::tiff::{SgiLogFormat, decode_sgi_log, decode_thunderscan};
use crate::{CcittParams, CodecError, Decoded, Filter, Predictor, decode, decode_packbits};

const FAX_1D: u32 = 2;
const FAX_3: u32 = 3;
const FAX_4: u32 = 4;
const LZW: u32 = 5;
pub(super) const OLD_JPEG: u32 = 6;
const JPEG: u32 = 7;
const DEFLATE: u32 = 8;
const PACK_BITS: u32 = 32_773;
const THUNDER: u32 = 32_809;
const OLD_DEFLATE: u32 = 32_946;
const SGI_LOG: u32 = 34_676;
pub(super) const SGI_LOG_24: u32 = 34_677;
const JPEG_2000: u32 = 34_712;
const WEBP: u32 = 50_001;
const JPEG_XL: u32 = 50_002;

/// A chunk, and why it is incomplete if it is.
pub(super) type Unpacked = (Chunk, Option<CodecError>);

pub(super) fn is_jpeg(compression: u32) -> bool {
    matches!(compression, OLD_JPEG | JPEG)
}

/// Whether the data is SGI `LogL` or `LogLuv`.
pub(super) fn is_sgi_log(compression: u32) -> bool {
    matches!(compression, SGI_LOG | SGI_LOG_24)
}

/// Unpacks one strip or tile of `size` pixels.
pub(super) fn chunk(
    page: &Page<'_>,
    directory: &Directory<'_>,
    input: &[u8],
    size: Size,
    limit: usize,
) -> Result<Unpacked, CodecError> {
    let options = DecodeOptions {
        limit,
        ..DecodeOptions::default()
    };
    match page.compression {
        JPEG => {
            let file = with_tables(page.jpeg_tables, input);
            return embedded(jpeg::decode_as(
                &file,
                &options,
                page.jpeg_transform,
                Inks::AsStored,
            )?);
        }
        OLD_JPEG => return old_jpeg::strip(page, directory, input, size, limit),
        JPEG_2000 => return embedded(jpeg2000::decode(input, &options)?),
        WEBP => return embedded(webp::decode(input, &options)?),
        JPEG_XL => return embedded(jxl::decode(input, &options)?),
        SGI_LOG | SGI_LOG_24 => return sgi_log(page, input, size, limit),
        _ => {}
    }

    let is_ycc = page.colors == Colors::YCbCr;
    let is_subsampled = is_ycc && page.subsampling != (1, 1);
    let bits = page.bits as u8;
    let stride = if is_subsampled {
        if page.planar || page.bits != 8 || page.samples != 3 {
            return Err(CodecError::Unsupported("TIFF YCbCr layout"));
        }
        // A group of luma samples, then one of each chroma.
        let (across, down) = page.subsampling;
        (size.width.div_ceil(across) as usize)
            .checked_mul((across * down + 2) as usize)
            .ok_or(CodecError::LimitExceeded)?
    } else {
        packed_stride(size.width, page.chunk_samples(), bits)?
    };
    let rows = if is_subsampled {
        size.height.div_ceil(page.subsampling.1)
    } else {
        size.height
    };
    let expected = checked_size(stride, rows, limit)?;
    let input = if page.reversed_bits {
        Cow::Owned(input.iter().map(|byte| byte.reverse_bits()).collect())
    } else {
        Cow::Borrowed(input)
    };
    let plain = Predictor::default();
    let fax = CcittParams {
        columns: size.width,
        rows: size.height,
        // In the file, white runs are 0 bits whatever the colors mean.
        black_is_1: true,
        ..CcittParams::default()
    };
    if matches!(page.compression, FAX_1D | FAX_3 | FAX_4) && page.bits * page.samples as u32 != 1 {
        return Err(CodecError::Corrupt("TIFF fax image with several bits"));
    }
    let unpacked = match page.compression {
        1 => Decoded {
            data: input[..input.len().min(expected)].to_vec(),
            error: None,
        },
        FAX_1D => {
            let params = CcittParams {
                encoded_byte_align: true,
                end_of_block: false,
                ..fax
            };
            decode(&input, &Filter::CcittFax(params), expected)
        }
        FAX_3 => {
            let params = CcittParams {
                k: if page.fax_options & 1 != 0 { 1 } else { 0 },
                end_of_line: true,
                ..fax
            };
            decode(&input, &Filter::CcittFax(params), expected)
        }
        FAX_4 => decode(
            &input,
            &Filter::CcittFax(CcittParams { k: -1, ..fax }),
            expected,
        ),
        LZW => lzw(&input, expected),
        DEFLATE | OLD_DEFLATE => decode(&input, &Filter::Flate(plain), expected),
        PACK_BITS => decode_packbits(&input, expected),
        THUNDER if page.bits == 4 && page.samples == 1 => {
            decode_thunderscan(&input, size.width, expected)
        }
        _ => return Err(CodecError::Unsupported("TIFF compression")),
    };
    let (mut data, error) = settle(unpacked, expected);
    undo_predictor(page, &mut data, stride)?;
    let mut chunk = Chunk {
        data,
        stride,
        bits: page.bits,
        samples: page.chunk_samples(),
    };
    if page.numbers == Numbers::Float && page.bits == 64 {
        chunk.data = chunk
            .data
            .as_chunks::<8>()
            .0
            .iter()
            .flat_map(|bytes| {
                let value = f64::from_bits(Endian::Big.u64(bytes, 0).unwrap_or(0));
                (value as f32).to_be_bytes()
            })
            .collect();
        chunk.stride /= 2;
        chunk.bits = 32;
    }
    if is_subsampled {
        chunk = expand_ycc(&chunk, page.subsampling, size, limit)?;
    }
    Ok((chunk, error))
}

/// Cuts data to the `expected` size, and finds out whether all of it is there.
fn settle(mut unpacked: Decoded, expected: usize) -> (Vec<u8>, Option<CodecError>) {
    unpacked.data.truncate(expected);
    let error = if unpacked.data.len() == expected {
        // Extra data after the last row does no harm.
        None
    } else {
        unpacked.error.or(Some(SHORT))
    };
    (unpacked.data, error)
}

/// Takes the samples of a decoded image file.
pub(super) fn embedded(decoded: DecodedImage) -> Result<Unpacked, CodecError> {
    let image = decoded.image;
    let chunk = Chunk {
        samples: image.samples_per_pixel(),
        stride: image.stride,
        bits: u32::from(image.bits_per_component),
        data: image.data,
    };
    Ok((chunk, decoded.error))
}

/// Puts the shared tables of `JPEGTables` in front of the data of a strip or tile.
fn with_tables<'a>(tables: &[u8], input: &'a [u8]) -> Cow<'a, [u8]> {
    let (Some(tables), Some(body)) = (
        tables.strip_prefix(b"\xff\xd8"),
        input.strip_prefix(b"\xff\xd8"),
    ) else {
        return Cow::Borrowed(input);
    };
    let tables = tables.strip_suffix(b"\xff\xd9").unwrap_or(tables);
    Cow::Owned([&b"\xff\xd8"[..], tables, body].concat())
}

/// LZW in either bit order. The oldest TIFF files start codes at the low end of each byte.
fn lzw(input: &[u8], expected: usize) -> Decoded {
    if let [0, second, ..] = input {
        // This is how a clear code looks in the old order.
        if second & 1 != 0 {
            let mut data = Vec::new();
            gif::lzw(input, 8, expected, &mut data);
            return Decoded { data, error: None };
        }
    }
    let filter = Filter::Lzw {
        early_change: true,
        predictor: Predictor::default(),
    };
    decode(input, &filter, expected)
}

/// Brings samples to big-endian order and undoes the predictor.
fn undo_predictor(page: &Page<'_>, data: &mut [u8], stride: usize) -> Result<(), CodecError> {
    let size = page.bits as usize / 8;
    let samples = page.chunk_samples();
    let whole_bytes = page.bits % 8 == 0;
    let is_floating = page.predictor == 3;
    if whole_bytes && size > 1 && page.file.endian == Endian::Little && !is_floating {
        data.chunks_exact_mut(size).for_each(<[u8]>::reverse);
    }
    match page.predictor {
        // Other compression schemes have no predictor, whatever the tag says.
        _ if !matches!(page.compression, LZW | DEFLATE | OLD_DEFLATE) => Ok(()),
        0 | 1 => Ok(()),
        2 if whole_bytes => {
            let step = size * samples;
            for row in data.chunks_mut(stride) {
                for at in (step..row.len()).step_by(size) {
                    if at + size > row.len() {
                        break;
                    }
                    // Adds the sample to the left, from the last byte to the first.
                    let mut carry = 0;
                    for i in (at..at + size).rev() {
                        let sum = u16::from(row[i]) + u16::from(row[i - step]) + carry;
                        row[i] = sum as u8;
                        carry = sum >> 8;
                    }
                }
            }
            Ok(())
        }
        2 => {
            let bits = page.bits;
            let mask = (1 << bits) - 1;
            for row in data.chunks_mut(stride) {
                let mut left = vec![0; samples];
                let mut reader = Bits::new(row);
                let mut values = Vec::new();
                'row: loop {
                    for left in &mut left {
                        let Some(change) = reader.read(bits) else {
                            break 'row;
                        };
                        *left = (*left + change) & mask;
                        values.push(*left);
                    }
                }
                let (mut buffer, mut used) = (0_u64, 0);
                let mut out = row.iter_mut();
                for value in values {
                    buffer = buffer << bits | u64::from(value);
                    used += bits;
                    while used >= 8 {
                        used -= 8;
                        if let Some(out) = out.next() {
                            *out = (buffer >> used) as u8;
                        }
                    }
                }
                if let Some(out) = out.next().filter(|_| used > 0) {
                    *out = (buffer << (8 - used)) as u8;
                }
            }
            Ok(())
        }
        3 if whole_bytes && page.numbers == Numbers::Float => {
            for row in data.chunks_exact_mut(stride) {
                for i in samples..row.len() {
                    row[i] = row[i].wrapping_add(row[i - samples]);
                }
                // The first bytes of all numbers come first, then all second bytes.
                let planes = row.to_vec();
                let count = row.len() / size;
                for (i, number) in row.chunks_exact_mut(size).enumerate() {
                    for (plane, byte) in number.iter_mut().enumerate() {
                        *byte = planes[plane * count + i];
                    }
                }
            }
            Ok(())
        }
        _ => Err(CodecError::Unsupported("TIFF predictor")),
    }
}

/// Repeats subsampled chroma, which gives three samples for every pixel.
fn expand_ycc(
    chunk: &Chunk,
    (across, down): (u32, u32),
    size: Size,
    limit: usize,
) -> Result<Chunk, CodecError> {
    let (across, down) = (across as usize, down as usize);
    let stride = packed_stride(size.width, 3, 8)?;
    let mut data = vec![0; checked_size(stride, size.height, limit)?];
    for (y, row) in data.chunks_exact_mut(stride).enumerate() {
        let groups = chunk
            .data
            .get(y / down * chunk.stride..)
            .unwrap_or_default();
        for (x, pixel) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let group = groups.chunks_exact(across * down + 2).nth(x / across);
            let Some(group) = group else { break };
            pixel[0] = group[y % down * across + x % across];
            pixel[1..].copy_from_slice(&group[across * down..]);
        }
    }
    Ok(Chunk {
        data,
        stride,
        bits: 8,
        samples: 3,
    })
}

/// SGI `LogL` and `LogLuv` data, turned into 16-bit gray or RGB.
fn sgi_log(
    page: &Page<'_>,
    input: &[u8],
    size: Size,
    limit: usize,
) -> Result<Unpacked, CodecError> {
    let format = match (page.compression, page.samples) {
        (SGI_LOG_24, _) => SgiLogFormat::LogLuv24,
        (_, 3) => SgiLogFormat::LogLuv32,
        _ => SgiLogFormat::LogL16,
    };
    let stride = packed_stride(size.width, page.samples, 16)?;
    let expected = checked_size(stride, size.height, limit)?;
    let decoded = decode_sgi_log(input, size.width, format, expected);
    let (data, error) = settle(decoded, expected);
    let chunk = Chunk {
        data,
        stride,
        bits: 16,
        samples: page.samples,
    };
    Ok((chunk, error))
}
