//! JPEG 2000 decoder.
//!
//! [`codestream`] and [`tier1`] decode the J2K codestream at full sample precision (`1..=31` bits)
//! with exact T.800 Annex B subsampling (`XRsiz` / `YRsiz` >= 1), reference-grid offsets
//! (`XOsiz` / `YOsiz`), upsampling before `RCT`/`ICT`, and signed/unsigned DC level shifting.
//! This file reads the JP2 boxes around the codestream (palettes, channel ordering, color space,
//! and resolution) and outputs 8-bit or 16-bit [`ImageData`].

mod codestream;
mod tier1;

use hayro_jpeg2000::{DecodeSettings, Image};

use super::bytes::Endian;
use super::{
    AlphaMode, DecodeOptions, ImageData, ImageFormat, ImageInfo, Outcome, SampleModel, only_frame,
    shrink,
};
use crate::CodecError;

const BE: Endian = Endian::Big;
const DAMAGED: CodecError = CodecError::Corrupt("JPEG 2000 header");
/// Bytes of memory to expect for each code-block and precinct.
const BLOCK_COST: usize = 256;

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let file = File::read(data)?;
    let colors = file.colors()?;
    Ok(ImageInfo {
        format: ImageFormat::Jpeg2000,
        width: file.size.width,
        height: file.size.height,
        frames: 1,
        bits_per_component: file.output_bits(&colors),
        model: colors.model,
        dpi: file.dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    only_frame(options)?;
    let file = File::read(data)?;
    let colors = file.colors()?;
    file.size.check_blocks(file.stream, options.limit)?;

    // Averaging palette numbers would give wrong colors.
    let mixes = file
        .channels
        .iter()
        .all(|channel| channel.palette.is_none());
    let reduce = options.reduce.min(31);
    let max_reduce = if mixes { reduce } else { 0 };
    let out_bits = file.output_bits(&colors);

    match codestream::decode_codestream(file.stream, max_reduce, options.limit) {
        Ok(decoded) => assemble_decoded(&file, &colors, &decoded, out_bits, reduce, options.limit),
        Err(CodecError::Unsupported(_)) if out_bits == 8 && !file.size.needs_direct_decoder() => {
            decode_fallback_8bit(&file, &colors, mixes, reduce, options.limit)
        }
        Err(err) => Err(err),
    }
}

fn assemble_decoded(
    file: &File<'_>,
    colors: &Colors<'_>,
    decoded: &codestream::DecodedCodestream,
    out_bits: u8,
    reduce: u8,
    limit: usize,
) -> Outcome {
    let components = decoded.components.len();
    if components != file.size.precisions.len() {
        return Err(DAMAGED);
    }
    let pixel_count = (decoded.width as usize)
        .checked_mul(decoded.height as usize)
        .ok_or(CodecError::LimitExceeded)?;
    if decoded
        .components
        .iter()
        .any(|c| c.samples.len() != pixel_count)
    {
        return Err(DAMAGED);
    }

    let mut image = ImageData::new(
        decoded.width,
        decoded.height,
        out_bits,
        colors.model.clone(),
        colors.alpha,
        limit,
    )?;
    let samples_per_pixel = image.samples_per_pixel();
    let mut raw_pixel = vec![0_u32; components];

    if out_bits == 16 {
        let chroma_bits = [
            colors.order.get(1).map_or(16, |&ch| file.channels[ch].bits),
            colors.order.get(2).map_or(16, |&ch| file.channels[ch].bits),
        ];
        let mut pixel_16 = vec![0_u16; samples_per_pixel];
        for (idx, dst_bytes) in image
            .data
            .chunks_exact_mut(samples_per_pixel * 2)
            .enumerate()
        {
            for (c, comp) in decoded.components.iter().enumerate() {
                raw_pixel[c] = comp.samples[idx];
            }
            for (dst, &ch_idx) in pixel_16.iter_mut().zip(&colors.order) {
                *dst = file.channels[ch_idx].value_16(&raw_pixel);
            }
            colors.conversion.apply_16(&mut pixel_16, chroma_bits);
            for (pair, &val) in dst_bytes.as_chunks_mut::<2>().0.iter_mut().zip(&pixel_16) {
                pair.copy_from_slice(&val.to_be_bytes());
            }
        }
    } else {
        for (idx, dst) in image.data.chunks_exact_mut(samples_per_pixel).enumerate() {
            for (c, comp) in decoded.components.iter().enumerate() {
                raw_pixel[c] = comp.samples[idx];
            }
            for (to, &ch_idx) in dst.iter_mut().zip(&colors.order) {
                *to = file.channels[ch_idx].value_8(&raw_pixel);
            }
            colors.conversion.apply_8(dst);
        }
    }

    image.icc = colors.icc.map(<[u8]>::to_vec);
    let done = decoded.skipped_levels;
    let scale = |n: f32| n / (1_u32 << done) as f32;
    image.dpi = file.dpi.map(|(x, y)| (scale(x), scale(y)));
    Ok(shrink(image, reduce.saturating_sub(done))?.into())
}

fn decode_fallback_8bit(
    file: &File<'_>,
    colors: &Colors<'_>,
    mixes: bool,
    reduce: u8,
    limit: usize,
) -> Outcome {
    const WRAPPER: &[u8] = b"\0\0\0\x0cjP  \r\n\x87\n\0\0\0\x14ftypjp2 \0\0\0\0jp2 \
        \0\0\0\x08jp2h\0\0\0\0jp2c";

    let target = |side: u32| (side >> reduce).max(1);
    let settings = DecodeSettings {
        resolve_palette_indices: false,
        strict: false,
        target_resolution: (mixes && reduce > 0)
            .then(|| (target(file.size.width), target(file.size.height))),
    };
    let wrapped = [WRAPPER, file.stream].concat();
    let reader =
        Image::new(&wrapped, &settings).map_err(|_| CodecError::Corrupt("JPEG 2000 codestream"))?;
    let (width, height) = (reader.width(), reader.height());
    let done = (0..=reduce)
        .rev()
        .find(|&shift| {
            file.size.width.div_ceil(1 << shift) == width
                && file.size.height.div_ceil(1 << shift) == height
        })
        .ok_or(DAMAGED)?;
    let components = file.size.precisions.len();
    if reader.has_alpha() || usize::from(reader.color_space().num_channels()) != components {
        return Err(DAMAGED);
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(components));
    if bytes.is_none_or(|bytes| bytes > limit) {
        return Err(CodecError::LimitExceeded);
    }
    let mut image = ImageData::new(width, height, 8, colors.model.clone(), colors.alpha, limit)?;
    let planes = reader
        .decode()
        .map_err(|_| CodecError::Corrupt("JPEG 2000 codestream"))?;
    let samples = image.samples_per_pixel();
    for (to, from) in image
        .data
        .chunks_exact_mut(samples)
        .zip(planes.chunks_exact(components))
    {
        for (to, &channel) in to.iter_mut().zip(&colors.order) {
            *to = file.channels[channel].value_from_scaled_u8(from);
        }
        colors.conversion.apply_8(to);
    }
    image.icc = colors.icc.map(<[u8]>::to_vec);
    let scale = |n: f32| n / (1_u32 << done) as f32;
    image.dpi = file.dpi.map(|(x, y)| (scale(x), scale(y)));
    Ok(shrink(image, reduce - done)?.into())
}

/// The parts of a file that matter here.
#[derive(Debug)]
struct File<'a> {
    stream: &'a [u8],
    size: Size,
    color: Color<'a>,
    channels: Vec<Channel>,
    /// The channel definition box: type and associated color of each channel.
    definitions: Vec<(u16, u16)>,
    dpi: Option<(f32, f32)>,
}

/// The color specification box.
#[derive(Debug, Clone, Copy)]
enum Color<'a> {
    /// A number from the standard.
    Enumerated {
        space: u32,
        /// What follows the number.
        settings: &'a [u8],
    },
    Icc(&'a [u8]),
    Unknown,
}

/// Where the samples of a channel come from.
#[derive(Debug)]
struct Channel {
    component: usize,
    /// Native sample precision of this channel (`1..=31`).
    bits: u8,
    /// Index bit-depth and 16-bit-scaled palette column entries.
    palette: Option<(u32, Vec<u16>)>,
}

impl Channel {
    /// Picks this channel out of unscaled decoded component samples as an 8-bit sample.
    fn value_8(&self, components: &[u32]) -> u8 {
        let sample = components[self.component];
        match &self.palette {
            None => {
                if self.bits == 8 {
                    return sample as u8;
                }
                let max = (1_u64 << self.bits) - 1;
                ((u64::from(sample).min(max) * 255 + max / 2) / max) as u8
            }
            Some((_, palette)) => {
                let last = palette.last().copied().unwrap_or(0);
                let val_16 = palette.get(sample as usize).copied().unwrap_or(last);
                ((u32::from(val_16) * 255 + 32_767) / 65_535) as u8
            }
        }
    }

    /// Picks this channel out of unscaled decoded component samples as a 16-bit sample.
    fn value_16(&self, components: &[u32]) -> u16 {
        let sample = components[self.component];
        match &self.palette {
            None => {
                if self.bits == 16 {
                    return sample as u16;
                }
                let max = (1_u64 << self.bits) - 1;
                ((u64::from(sample).min(max) * 65_535 + max / 2) / max) as u16
            }
            Some((_, palette)) => {
                let last = palette.last().copied().unwrap_or(0);
                palette.get(sample as usize).copied().unwrap_or(last)
            }
        }
    }

    /// Picks this channel out of 8-bit-scaled component samples (fallback path and 8-bit tests).
    fn value_from_scaled_u8(&self, components: &[u8]) -> u8 {
        let sample = components[self.component];
        match &self.palette {
            None => sample,
            Some((index_bits, palette)) => {
                let max = (1_u32 << index_bits) - 1;
                let index = (u32::from(sample) * max + 127) / 255;
                let last = palette.last().copied().unwrap_or(0);
                let val_16 = palette.get(index as usize).copied().unwrap_or(last);
                ((u32::from(val_16) * 255 + 32_767) / 65_535) as u8
            }
        }
    }
}

/// How the channels become the samples of an image.
#[derive(Debug)]
struct Colors<'a> {
    model: SampleModel,
    alpha: AlphaMode,
    /// Which channel each sample takes.
    order: Vec<usize>,
    conversion: Conversion,
    icc: Option<&'a [u8]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Conversion {
    None,
    /// Gray where 1 is black, or inks as RGB.
    Invert,
    YCbCr,
    YCck,
    /// Range and offset of L, a and b, as parts of the largest sample.
    Lab([(f32, f32); 3]),
}

impl Conversion {
    fn apply_8(self, pixel: &mut [u8]) {
        match self {
            Self::None => {}
            Self::Invert => {
                if let Some(first) = pixel.first_chunk_mut::<3>() {
                    *first = first.map(|value| !value);
                } else if let Some(gray) = pixel.first_mut() {
                    *gray = !*gray;
                }
            }
            Self::YCbCr | Self::YCck => {
                if let Some(first) = pixel.first_chunk_mut::<3>() {
                    let [y, cb, cr] = first.map(f32::from);
                    let (cb, cr) = (cb - 128.0, cr - 128.0);
                    let rgb = [
                        y + 1.402 * cr,
                        y - 0.344_136 * cb - 0.714_136 * cr,
                        y + 1.772 * cb,
                    ];
                    *first = rgb.map(|value| (value + 0.5) as u8);
                    if self == Self::YCck {
                        *first = first.map(|value| !value);
                    }
                }
            }
            Self::Lab(ranges) => {
                if let Some(first) = pixel.first_chunk_mut::<3>() {
                    let mut lab = [0.0; 3];
                    for ((to, &from), (range, offset)) in lab.iter_mut().zip(&*first).zip(ranges) {
                        *to = (f32::from(from) / 255.0 - offset) * range;
                    }
                    let [l, a, b] = lab;
                    *first = [l * 2.55, a + 128.0, b + 128.0].map(|value| (value + 0.5) as u8);
                }
            }
        }
    }

    fn apply_16(self, pixel: &mut [u16], chroma_bits: [u8; 2]) {
        match self {
            Self::None => {}
            Self::Invert => {
                if let Some(first) = pixel.first_chunk_mut::<3>() {
                    *first = first.map(|value| !value);
                } else if let Some(gray) = pixel.first_mut() {
                    *gray = !*gray;
                }
            }
            Self::YCbCr | Self::YCck => {
                if let Some(first) = pixel.first_chunk_mut::<3>() {
                    let neutral = |bits: u8| -> f32 {
                        let b = bits.clamp(1, 31);
                        let max = (1_u64 << b) - 1;
                        let mid = 1_u64 << (b - 1);
                        ((mid * 65_535 + max / 2) / max) as f32
                    };
                    let [y, cb, cr] = first.map(f32::from);
                    let cb = cb - neutral(chroma_bits[0]);
                    let cr = cr - neutral(chroma_bits[1]);
                    let rgb = [
                        y + 1.402 * cr,
                        y - 0.344_136 * cb - 0.714_136 * cr,
                        y + 1.772 * cb,
                    ];
                    *first = rgb.map(|value| (value + 0.5).clamp(0.0, 65_535.0) as u16);
                    if self == Self::YCck {
                        *first = first.map(|value| !value);
                    }
                }
            }
            Self::Lab(ranges) => {
                if let Some(first) = pixel.first_chunk_mut::<3>() {
                    let mut lab = [0.0; 3];
                    for ((to, &from), (range, offset)) in lab.iter_mut().zip(&*first).zip(ranges) {
                        *to = (f32::from(from) / 65_535.0 - offset) * range;
                    }
                    let [l, a, b] = lab;
                    *first = [l * 655.35, (a + 128.0) * 257.0, (b + 128.0) * 257.0]
                        .map(|value| (value + 0.5).clamp(0.0, 65_535.0) as u16);
                }
            }
        }
    }
}

impl<'a> File<'a> {
    fn read(data: &'a [u8]) -> Result<Self, CodecError> {
        if data.starts_with(b"\xff\x4f") {
            let size = Size::read(data).ok_or(DAMAGED)?;
            let channels = direct(&size.precisions);
            return Ok(Self {
                stream: data,
                channels,
                size,
                color: Color::Unknown,
                definitions: Vec::new(),
                dpi: None,
            });
        }
        let mut header = None;
        let mut stream = None;
        for (kind, body) in boxes(data) {
            match kind {
                b"jp2h" => header = header.or(Some(body)),
                b"jp2c" => {
                    stream = Some(body);
                    break;
                }
                _ => {}
            }
        }
        let stream = stream.ok_or(CodecError::Corrupt("JPEG 2000 without a codestream"))?;
        let size = Size::read(stream).ok_or(DAMAGED)?;
        let mut color = Color::Unknown;
        let mut definitions = Vec::new();
        let mut dpi = None;
        let mut palette = None;
        let mut mapping = None;
        for (kind, body) in boxes(header.unwrap_or_default()) {
            match kind {
                b"colr" if matches!(color, Color::Unknown) => {
                    color = match (body.first(), body.get(3..)) {
                        (Some(1), Some(rest)) => match BE.u32(rest, 0) {
                            Some(space) => Color::Enumerated {
                                space,
                                settings: &rest[4..],
                            },
                            None => Color::Unknown,
                        },
                        (Some(2 | 3), Some(profile)) => Color::Icc(profile),
                        _ => Color::Unknown,
                    };
                }
                b"cdef" => definitions = channel_definitions(body),
                b"pclr" => palette = Some(body),
                b"cmap" => mapping = Some(body),
                b"res " => dpi = resolution(body),
                _ => {}
            }
        }
        let channels = match palette {
            Some(palette) => mapped(palette, mapping, &size.precisions)?,
            None => direct(&size.precisions),
        };
        Ok(Self {
            stream,
            size,
            color,
            channels,
            definitions,
            dpi,
        })
    }

    fn output_bits(&self, colors: &Colors<'_>) -> u8 {
        let max_bits = colors
            .order
            .iter()
            .filter_map(|&ch| self.channels.get(ch))
            .map(|ch| ch.bits)
            .max()
            .unwrap_or(8);
        if max_bits > 8 { 16 } else { 8 }
    }

    /// Works out what the channels mean.
    fn colors(&self) -> Result<Colors<'a>, CodecError> {
        const COLOR: u16 = 0;
        const OPACITY: u16 = 1;
        const PREMULTIPLIED: u16 = 2;

        let count = self.channels.len();
        let kinds = || {
            let kinds = self.definitions.iter().copied().take(count);
            kinds.enumerate()
        };
        let mut order: Vec<(u16, usize)> = kinds()
            .filter(|(_, (kind, association))| *kind == COLOR && (1..0xffff).contains(association))
            .map(|(channel, (_, association))| (association, channel))
            .collect();
        order.sort_unstable();
        let mut order: Vec<usize> = order.into_iter().map(|(_, channel)| channel).collect();
        let mut alpha = kinds().find_map(|(channel, (kind, _))| match kind {
            OPACITY => Some((channel, AlphaMode::Straight)),
            PREMULTIPLIED => Some((channel, AlphaMode::Premultiplied)),
            _ => None,
        });
        if order.is_empty() {
            let alpha = alpha.map(|(channel, _)| channel);
            order = (0..count)
                .filter(|&channel| Some(channel) != alpha)
                .collect();
        }

        let first_bits = self
            .order_first_bits(&order)
            .unwrap_or(self.size.precisions[0]);
        let known = self.color.known(first_bits);
        let expected = known.as_ref().map_or(1, |(_, model, _)| model.components());
        // Writers often leave the definition of an alpha channel out.
        if self.definitions.is_empty() && order.len() == expected + 1 {
            alpha = order.pop().map(|channel| (channel, AlphaMode::Straight));
        }
        let known = known.filter(|(_, model, _)| model.components() == order.len());
        let (conversion, model, icc) = match known {
            Some(known) => known,
            None => {
                let model = match order.len() {
                    1 => SampleModel::Gray,
                    3 => SampleModel::Rgb,
                    4 => SampleModel::Cmyk,
                    n => SampleModel::Other(u8::try_from(n).map_err(|_| DAMAGED)?),
                };
                (Conversion::None, model, None)
            }
        };
        let alpha = match alpha {
            Some((channel, mode)) => {
                order.push(channel);
                mode
            }
            None => AlphaMode::None,
        };
        Ok(Colors {
            model,
            alpha,
            order,
            conversion,
            icc,
        })
    }

    fn order_first_bits(&self, order: &[usize]) -> Option<u8> {
        let &first = order.first()?;
        self.channels.get(first).map(|ch| ch.bits)
    }
}

impl<'a> Color<'a> {
    /// The colors of a color space that is supported. `precision` is the depth of its samples.
    fn known(self, precision: u8) -> Option<(Conversion, SampleModel, Option<&'a [u8]>)> {
        let (conversion, model) = match self {
            Self::Unknown => return None,
            Self::Icc(profile) => {
                let model = match profile.get(16..20)? {
                    b"GRAY" => SampleModel::Gray,
                    b"RGB " => SampleModel::Rgb,
                    b"CMYK" => SampleModel::Cmyk,
                    b"Lab " => SampleModel::Lab,
                    _ => return None,
                };
                return Some((Conversion::None, model, Some(profile)));
            }
            Self::Enumerated { space, settings } => match space {
                0 => (Conversion::Invert, SampleModel::Gray),
                15 | 17 => (Conversion::None, SampleModel::Gray),
                11 => (Conversion::Invert, SampleModel::Rgb),
                12 => (Conversion::None, SampleModel::Cmyk),
                13 => (Conversion::YCck, SampleModel::Cmyk),
                14 => (
                    Conversion::Lab(lab_ranges(settings, precision)),
                    SampleModel::Lab,
                ),
                16 | 20 => (Conversion::None, SampleModel::Rgb),
                18 | 24 => (Conversion::YCbCr, SampleModel::Rgb),
                _ => return None,
            },
        };
        Some((conversion, model, None))
    }
}

/// Reads the range and offset of L, a and b, or takes the usual ones.
fn lab_ranges(settings: &[u8], precision: u8) -> [(f32, f32); 3] {
    let values = (1_u32 << precision) as f32;
    let mut ranges = [
        (100.0, 0.0),
        (170.0, values / 2.0),
        (200.0, values * 3.0 / 8.0),
    ];
    if settings.len() >= 24 {
        for ((range, offset), pair) in ranges.iter_mut().zip(settings.as_chunks::<8>().0) {
            *range = u32::from_be_bytes([pair[0], pair[1], pair[2], pair[3]]) as f32;
            *offset = u32::from_be_bytes([pair[4], pair[5], pair[6], pair[7]]) as f32;
        }
    }
    ranges.map(|(range, offset)| (range, offset / (values - 1.0)))
}

/// Goes through the boxes in `data`. A box that is cut off ends with the data.
fn boxes(mut data: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let kind = data.get(4..)?.first_chunk::<4>()?;
        let (header, length) = match BE.u32(data, 0)? {
            0 => (8, data.len()),
            1 => (16, usize::try_from(BE.u64(data, 8)?).ok()?),
            length => (8, length as usize),
        };
        let end = length.min(data.len());
        let body = data.get(header..end)?;
        data = &data[end..];
        Some((kind, body))
    })
}

fn direct(precisions: &[u8]) -> Vec<Channel> {
    precisions
        .iter()
        .enumerate()
        .map(|(component, &bits)| Channel {
            component,
            bits,
            palette: None,
        })
        .collect()
}

/// Reads the palette and component mapping boxes.
fn mapped(
    palette: &[u8],
    mapping: Option<&[u8]>,
    precisions: &[u8],
) -> Result<Vec<Channel>, CodecError> {
    const DAMAGED: CodecError = CodecError::Corrupt("JPEG 2000 palette");
    let entries = usize::from(BE.u16(palette, 0).ok_or(DAMAGED)?);
    let columns = usize::from(*palette.get(2).ok_or(DAMAGED)?);
    let depths = palette.get(3..3 + columns).ok_or(DAMAGED)?;
    let bits = |depth: u8| u32::from(depth & 0x7f) + 1;
    let widths: Vec<usize> = depths
        .iter()
        .map(|&depth| bits(depth).div_ceil(8) as usize)
        .collect();
    let row: usize = widths.iter().sum();
    if entries == 0 || row == 0 || depths.iter().any(|&d| bits(d) > 31) {
        return Err(DAMAGED);
    }
    let rows = &palette[3 + columns..];
    let column = |wanted: usize| -> Option<(u8, Vec<u16>)> {
        let start: usize = widths.get(..wanted)?.iter().sum();
        let depth_raw = *depths.get(wanted)?;
        let col_bits = bits(depth_raw);
        let is_signed = (depth_raw & 0x80) != 0;
        let width = *widths.get(wanted)?;
        let mask = u64::MAX >> (64 - col_bits.min(64));
        let sign_bit = 1_u64 << (col_bits - 1);
        let values = rows.chunks_exact(row).take(entries).map(|row| {
            let mut value = row[start..start + width]
                .iter()
                .fold(0_u64, |value, &byte| (value << 8) | u64::from(byte))
                & mask;
            if is_signed {
                value ^= sign_bit;
            }
            ((u128::from(value.min(mask)) * 65_535 + u128::from(mask / 2)) / u128::from(mask))
                as u16
        });
        Some((col_bits as u8, values.collect()))
    };
    // Without a mapping, every column makes a channel out of the first component.
    let usual: Vec<u8>;
    let mapping = match mapping {
        Some(mapping) if mapping.len() >= 4 => mapping,
        _ => {
            usual = (0..columns).flat_map(|i| [0, 0, 1, i as u8]).collect();
            &usual
        }
    };
    if mapping.len() / 4 > 256 {
        return Err(DAMAGED);
    }
    mapping
        .as_chunks::<4>()
        .0
        .iter()
        .map(|entry| {
            let component = usize::from(u16::from_be_bytes([entry[0], entry[1]]));
            let precision = *precisions.get(component).ok_or(DAMAGED)?;
            if entry[2] == 1 {
                if precision > 16 {
                    return Err(CodecError::Unsupported(
                        "JPEG 2000 palette of over 65536 colors",
                    ));
                }
                let (col_bits, col_values) = column(usize::from(entry[3])).ok_or(DAMAGED)?;
                Ok(Channel {
                    component,
                    bits: col_bits,
                    palette: Some((u32::from(precision), col_values)),
                })
            } else {
                Ok(Channel {
                    component,
                    bits: precision,
                    palette: None,
                })
            }
        })
        .collect()
}

/// Reads the type and association of each channel, in channel order.
fn channel_definitions(body: &[u8]) -> Vec<(u16, u16)> {
    const UNSPECIFIED: (u16, u16) = (0xffff, 0xffff);
    let mut definitions = Vec::new();
    for entry in body.get(2..).unwrap_or_default().as_chunks::<6>().0 {
        let number = |at| u16::from_be_bytes([entry[at], entry[at + 1]]);
        let channel = usize::from(number(0));
        if definitions.len() <= channel {
            definitions.resize(channel + 1, UNSPECIFIED);
        }
        definitions[channel] = (number(2), number(4));
    }
    definitions
}

/// Reads the capture resolution, or else the display resolution.
fn resolution(body: &[u8]) -> Option<(f32, f32)> {
    let find =
        |wanted: &[u8; 4]| boxes(body).find_map(|(kind, body)| (kind == wanted).then_some(body));
    let body = find(b"resc").or_else(|| find(b"resd"))?;
    let per_inch = |top: usize, exponent: usize| {
        let part = f32::from(BE.u16(body, top)?) / f32::from(BE.u16(body, top + 2)?);
        let exponent = i32::from(i8::from_be_bytes([*body.get(exponent)?]));
        // Resolutions are per meter.
        let dpi = part * 10_f32.powi(exponent) * 0.0254;
        (dpi.is_finite() && dpi > 0.0).then_some(dpi)
    };
    let down = per_inch(0, 8)?;
    Some((per_inch(4, 9)?, down))
}

/// The SIZ marker segment.
#[derive(Debug, PartialEq, Eq)]
struct Size {
    width: u32,
    height: u32,
    /// Bits of each component.
    precisions: Vec<u8>,
    has_subsampling: bool,
    has_signed: bool,
}

impl Size {
    /// Reads the size on the full reference grid `[XOsiz, Xsiz) x [YOsiz, Ysiz)`.
    fn read(stream: &[u8]) -> Option<Self> {
        if !stream.starts_with(b"\xff\x4f\xff\x51") {
            return None;
        }
        let number = |i: usize| BE.u32(stream, 8 + i * 4);
        let across = number(0)?.checked_sub(number(2)?)?;
        let down = number(1)?.checked_sub(number(3)?)?;
        let tiles = |size: usize, side: usize, start: usize| {
            let rest = number(size)?.checked_sub(number(start)?)?;
            (number(side)? > 0).then_some(())?;
            Some(u64::from(rest.div_ceil(number(side)?)))
        };
        if tiles(0, 4, 6)? * tiles(1, 5, 7)? > 65_535 {
            return None;
        }
        let count = usize::from(BE.u16(stream, 40)?);
        let components = stream.get(42..42 + count * 3)?;
        let (parts, _) = components.as_chunks::<3>();
        if parts.is_empty() || parts.iter().any(|&[_, rx, ry]| rx == 0 || ry == 0) {
            return None;
        }
        let precisions: Vec<u8> = parts.iter().map(|part| (part[0] & 0x7f) + 1).collect();
        let has_subsampling = parts.iter().any(|&[_, rx, ry]| rx != 1 || ry != 1);
        let has_signed = parts.iter().any(|&[ssiz, _, _]| (ssiz & 0x80) != 0);
        let sound =
            across > 0 && down > 0 && count <= 255 && precisions.iter().all(|&bits| bits <= 31);
        sound.then_some(Self {
            width: across,
            height: down,
            precisions,
            has_subsampling,
            has_signed,
        })
    }

    const fn needs_direct_decoder(&self) -> bool {
        self.has_subsampling || self.has_signed
    }

    /// Checks that code-blocks and precincts are not so small that keeping track of them would
    /// take far more memory than the image.
    // shortcut: looks at the main header only, look at tile headers when a file abuses them
    fn check_blocks(&self, stream: &[u8], limit: usize) -> Result<(), CodecError> {
        const COD: u16 = 0xff52;
        const COC: u16 = 0xff53;
        const SOT: u16 = 0xff90;

        let samples = (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(self.precisions.len());
        let mut at = 2;
        while let (Some(marker), Some(length)) = (BE.u16(stream, at), BE.u16(stream, at + 2)) {
            if marker == SOT {
                break;
            }
            let body = stream
                .get(at + 4..at + 2 + usize::from(length))
                .unwrap_or_default();
            let levels = match marker {
                COD => 5,
                COC if self.precisions.len() < 257 => 2,
                _ => usize::MAX,
            };
            if let Some(&[_, x, y, _, _, ref precincts @ ..]) = body.get(levels..) {
                let block = usize::from(x & 15) + usize::from(y & 15) + 4;
                let smallest = precincts
                    .iter()
                    .map(|size| usize::from(size >> 4) + usize::from(size & 15))
                    .fold(block.min(31), usize::min);
                if samples >> smallest > limit / BLOCK_COST {
                    return Err(CodecError::LimitExceeded);
                }
            }
            at += 2 + usize::from(length.max(2));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::encode::jpeg2000::{Block, Packet, SubBandKind};
    use crate::image::encode::{self, Jpeg2000Quality};

    fn wrap(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let length = (body.len() as u32 + 8).to_be_bytes();
        [&length[..], &kind[..], body].concat()
    }

    /// The start of a codestream with components of 8 bits.
    fn stream(width: u32, height: u32, components: u8) -> Vec<u8> {
        let mut out = b"\xff\x4f\xff\x51".to_vec();
        out.extend((38 + 3 * u16::from(components)).to_be_bytes());
        out.extend([0, 0]);
        for number in [width, height, 0, 0, width, height, 0, 0] {
            out.extend(number.to_be_bytes());
        }
        out.extend([0, components]);
        for _ in 0..components {
            out.extend([7, 1, 1]);
        }
        out
    }

    /// A file with these boxes in its header.
    fn file(components: u8, header: &[u8]) -> Vec<u8> {
        [
            wrap(b"jP  ", b"\r\n\x87\n"),
            wrap(b"ftyp", b"jp2 \0\0\0\0jp2 "),
            wrap(b"jp2h", header),
            wrap(b"jp2c", &stream(5, 4, components)),
        ]
        .concat()
    }

    type TestComponent<'a> = ((u8, u8, u8), &'a [i32]);

    /// Builds a valid 0-level reversible J2K codestream with arbitrary `(Ssiz, XRsiz, YRsiz)`,
    /// reference-grid origin `(xosiz, yosiz)`, `mct` flag, and level-shifted integer component planes.
    fn build_custom_j2k(
        (xosiz, yosiz, xsiz, ysiz): (u32, u32, u32, u32),
        comps: &[TestComponent<'_>],
        mct: bool,
    ) -> Vec<u8> {
        let guard_bits = 2_u32;
        let max_bits = comps
            .iter()
            .map(|&((ssiz, _, _), _)| u32::from(ssiz & 0x7f) + 1)
            .max()
            .unwrap_or(8);
        let exponent = max_bits + u32::from(mct);
        let bit_planes = guard_bits + exponent - 1;

        let mut out = b"\xff\x4f\xff\x51".to_vec();
        out.extend((38 + 3 * comps.len() as u16).to_be_bytes());
        out.extend([0, 0]);
        for n in [xsiz, ysiz, xosiz, yosiz, xsiz, ysiz, 0, 0] {
            out.extend(n.to_be_bytes());
        }
        out.extend((comps.len() as u16).to_be_bytes());
        for &((ssiz, dx, dy), _) in comps {
            out.extend([ssiz, dx, dy]);
        }

        // COD: LRCP, 1 layer, optional MCT, 0 decomposition levels, 64x64 code-blocks, 5/3 reversible.
        out.extend(b"\xff\x52\0\x0c\0\0\0\x01");
        out.push(u8::from(mct));
        out.extend([0, 4, 4, 0, 1]);

        // QCD: NoQuantization, guard_bits = 2, 1 LL subband step.
        out.extend([
            0xff,
            0x5c,
            0,
            4,
            (guard_bits << 5) as u8,
            (exponent << 3) as u8,
        ]);

        let mut tile_data = Vec::new();
        for &((_, dx, dy), samples) in comps {
            let cw = (xsiz.div_ceil(u32::from(dx)) - xosiz.div_ceil(u32::from(dx))) as usize;
            let block = Block::code(samples, cw, SubBandKind::LowLow);
            let mut packet = Packet::default();
            packet.add(&[block], 1, bit_planes);
            packet.write(&mut tile_data);
            let _ = dy;
        }

        let psot = (tile_data.len() + 14) as u32;
        out.extend(b"\xff\x90\0\x0a\0\0");
        out.extend(psot.to_be_bytes());
        out.extend(b"\0\x01\xff\x93");
        out.extend(tile_data);
        out.extend(b"\xff\xd9");
        out
    }

    #[test]
    fn headers_say_what_channels_mean() {
        let color = wrap(b"colr", b"\x01\0\0\0\0\0\x10");
        let resolution = wrap(
            b"res ",
            &wrap(b"resc", &[0x1c, 0x4c, 0, 1, 0x0e, 0x26, 0, 1, 0, 0]),
        );
        let data = file(3, &[color.clone(), resolution].concat());
        let info = info(&data).unwrap();
        assert_eq!((info.width, info.height), (5, 4));
        assert_eq!(info.model, SampleModel::Rgb);
        let (x, y) = info.dpi.unwrap();
        assert!((x - 92.0).abs() < 0.1 && (y - 184.0).abs() < 0.1);

        // Blue first, then alpha that is already multiplied in, then green and red.
        let order = b"\0\x04\0\0\0\0\0\x03\0\x01\0\x02\0\0\0\x02\0\0\0\x02\0\x03\0\0\0\x01";
        let data = file(4, &[color, wrap(b"cdef", order)].concat());
        let file = File::read(&data).unwrap();
        let colors = file.colors().unwrap();
        assert_eq!(colors.order, [3, 2, 0, 1]);
        assert_eq!(colors.alpha, AlphaMode::Premultiplied);
    }

    #[test]
    fn palettes_become_channels() {
        let palette = [0, 2, 3, 7, 7, 7, 10, 20, 30, 40, 50, 60];
        let channels = mapped(&palette, None, &[1]).unwrap();
        let color = |sample| -> Vec<u8> {
            channels
                .iter()
                .map(|channel| channel.value_8(&[sample]))
                .collect()
        };
        assert_eq!(color(0), [10, 20, 30]);
        assert_eq!(color(1), [40, 50, 60]);
        assert!(mapped(&palette[..4], None, &[1]).is_err());
        assert!(mapped(&palette, Some(&[0, 9, 1, 0]), &[1]).is_err());
    }

    #[test]
    fn colors_are_converted() {
        let mut gray = [128, 128, 128];
        Conversion::YCbCr.apply_8(&mut gray);
        assert_eq!(gray, [128, 128, 128]);
        let mut white = [255, 128, 96];
        Conversion::Lab(lab_ranges(&[], 8)).apply_8(&mut white);
        assert_eq!(white, [255, 128, 128]);
    }

    #[test]
    fn hostile_headers_are_refused() {
        let options = DecodeOptions {
            limit: 1 << 16,
            ..DecodeOptions::default()
        };
        assert!(decode(&stream(0, 5, 3), &options).is_err());
        assert!(decode(&stream(5, 5, 0), &options).is_err());
        assert!(decode(&stream(60_000, 60_000, 3), &options).is_err());
        let mut tiny_tiles = stream(60_000, 60_000, 1);
        tiny_tiles[24..32].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1]);
        assert_eq!(Size::read(&tiny_tiles), None);
        let mut tiny_blocks = stream(1000, 1000, 1);
        tiny_blocks.extend([0xff, 0x52, 0, 13, 1, 0, 0, 1, 0, 0, 4, 4, 0, 0, 0]);
        let size = Size::read(&tiny_blocks).unwrap();
        assert_eq!(
            size.check_blocks(&tiny_blocks, 1 << 20),
            Err(CodecError::LimitExceeded)
        );
        assert!(decode(b"\0\0\0\x0cjP  \r\n\x87\n", &options).is_err());
    }

    #[test]
    fn images_can_be_read_smaller() {
        let mut image =
            ImageData::new(33, 20, 8, SampleModel::Gray, AlphaMode::None, 1 << 16).unwrap();
        image.data.fill(77);
        let data = encode::jpeg2000(&image, Jpeg2000Quality::Lossless).unwrap();
        let options = DecodeOptions {
            reduce: 2,
            ..DecodeOptions::default()
        };
        let small = decode(&data, &options).unwrap().image;
        assert_eq!((small.width, small.height), (9, 5));
        assert!(small.data.iter().all(|&gray| gray == 77));
    }

    #[test]
    fn subsampled_420_jpx_upsamples_chroma_and_handles_grid_offsets() {
        // 4x4 Y plane (level-shifted by -128): top-left 100, top-right 180, bottom-left 60, bottom-right 220.
        let y_plane: [i32; 16] = [
            100 - 128,
            100 - 128,
            180 - 128,
            180 - 128,
            100 - 128,
            100 - 128,
            180 - 128,
            180 - 128,
            60 - 128,
            60 - 128,
            220 - 128,
            220 - 128,
            60 - 128,
            60 - 128,
            220 - 128,
            220 - 128,
        ];
        // 2x2 Cb and Cr planes (`XRsiz=2, YRsiz=2`), level-shifted by -128:
        // Quadrant (0,0): neutral (0, 0) -> gray 100
        // Quadrant (1,0): red-ish (Cb=-30, Cr=+60)
        // Quadrant (0,1): blue-ish (Cb=+50, Cr=-20)
        // Quadrant (1,1): green-ish (Cb=-40, Cr=-40)
        let cb_plane: [i32; 4] = [0, -30, 50, -40];
        let cr_plane: [i32; 4] = [0, 60, -20, -40];

        // Wrap in JP2 with enumerated sYCC (`colr` space 18) for both `(0, 0)..(4, 4)` and offset `(1, 1)..(5, 5)`.
        let sycc_colr = wrap(b"colr", &[1, 0, 0, 0, 0, 0, 18]);
        for (xosiz, yosiz, xsiz, ysiz) in [(0, 0, 4, 4), (1, 1, 5, 5)] {
            let j2k = build_custom_j2k(
                (xosiz, yosiz, xsiz, ysiz),
                &[
                    ((7, 1, 1), &y_plane),
                    ((7, 2, 2), &cb_plane),
                    ((7, 2, 2), &cr_plane),
                ],
                false,
            );
            let jp2 = [
                wrap(b"jP  ", b"\r\n\x87\n"),
                wrap(b"ftyp", b"jp2 \0\0\0\0jp2 "),
                wrap(b"jp2h", &sycc_colr),
                wrap(b"jp2c", &j2k),
            ]
            .concat();

            let img = decode(&jp2, &DecodeOptions::default())
                .expect("4:2:0 sYCC JP2")
                .image;
            assert_eq!((img.width, img.height), (4, 4));
            assert_eq!(img.bits_per_component, 8);
            assert_eq!(img.model, SampleModel::Rgb);

            let expect_rgb = |y: f32, cb_diff: f32, cr_diff: f32| -> [u8; 3] {
                [
                    (y + 1.402 * cr_diff + 0.5).clamp(0.0, 255.0) as u8,
                    (y - 0.344_136 * cb_diff - 0.714_136 * cr_diff + 0.5).clamp(0.0, 255.0) as u8,
                    (y + 1.772 * cb_diff + 0.5).clamp(0.0, 255.0) as u8,
                ]
            };
            let quadrants = [
                ((0, 0), expect_rgb(100.0, 0.0, 0.0)),
                ((1, 0), expect_rgb(180.0, -30.0, 60.0)),
                ((0, 1), expect_rgb(60.0, 50.0, -20.0)),
                ((1, 1), expect_rgb(220.0, -40.0, -40.0)),
            ];
            for ((qx, qy), want) in quadrants {
                for dy in 0..2_usize {
                    for dx in 0..2_usize {
                        let px = qx * 2 + dx;
                        let py = qy * 2 + dy;
                        let at = (py * 4 + px) * 3;
                        assert_eq!(
                            &img.data[at..at + 3],
                            &want,
                            "offset=({xosiz},{yosiz}) pixel=({px},{py})"
                        );
                    }
                }
            }
        }

        // Single-component subsampled codestream (`XRsiz=2, YRsiz=2`) keeps full 4x4 reference-grid dimensions.
        let single_sub = build_custom_j2k(
            (0, 0, 4, 4),
            &[((7, 2, 2), &[10 - 128, 20 - 128, 30 - 128, 40 - 128])],
            false,
        );
        let gray_img = decode(&single_sub, &DecodeOptions::default())
            .expect("1-comp subsampled")
            .image;
        assert_eq!((gray_img.width, gray_img.height), (4, 4));
        assert_eq!(gray_img.data[0], 10);
        assert_eq!(gray_img.data[1], 10);
        assert_eq!(gray_img.data[2], 20);
        assert_eq!(gray_img.data[15], 40);

        // Subsampled 4:2:0 with `mct = true` (RCT) upsamples chroma before inverse RCT.
        let rct_j2k = build_custom_j2k(
            (0, 0, 4, 4),
            &[
                ((7, 1, 1), &[0_i32; 16]),
                ((7, 2, 2), &[20, -20, 40, -40]),
                ((7, 2, 2), &[40, -40, -20, 20]),
            ],
            true,
        );
        let rct_img = decode(&rct_j2k, &DecodeOptions::default())
            .expect("4:2:0 RCT")
            .image;
        assert_eq!((rct_img.width, rct_img.height), (4, 4));
        // At (0, 0): Y=0, Cb=20, Cr=40 -> G = 0 - ((20+40)>>2) = -15 -> 113, R = 40 - 15 = 25 -> 153, B = 20 - 15 = 5 -> 133.
        assert_eq!(&rct_img.data[0..3], &[153, 113, 133]);
    }

    #[test]
    fn twelve_bit_jpx_outputs_sixteen_bit_samples() {
        // 2x2 12-bit (`Ssiz = 11`, unsigned level shift 2048) grayscale codestream: [0, 1024, 2048, 4095].
        let samples = [0 - 2048, 1024 - 2048, 2048 - 2048, 4095 - 2048];
        let j2k = build_custom_j2k((0, 0, 2, 2), &[((11, 1, 1), &samples)], false);
        let meta = info(&j2k).expect("12-bit JPX info");
        assert_eq!(meta.bits_per_component, 16);

        let img = decode(&j2k, &DecodeOptions::default())
            .expect("12-bit JPX decode")
            .image;
        assert_eq!(img.bits_per_component, 16);
        let got: Vec<u16> = img
            .data
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        assert_eq!(got[0], 0);
        assert_eq!(got[1], ((1024_u32 * 65_535 + 2047) / 4095) as u16);
        assert_eq!(got[2], ((2048_u32 * 65_535 + 2047) / 4095) as u16);
        assert_eq!(got[3], 65_535);
    }
}
