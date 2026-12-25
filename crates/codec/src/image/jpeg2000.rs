//! JPEG 2000 decoder.
//!
//! `hayro-jpeg2000` decodes the codestream into one plane per component. This file reads the
//! JP2 boxes around it, which say how the components become colors: palettes, the order of the
//! channels, the color space and the resolution. Keeping the boxes here gives access to
//! premultiplied alpha and to any number of spot colors.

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
        bits_per_component: 8,
        model: colors.model,
        dpi: file.dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    // Boxes the decoder needs around a codestream. The header box is empty, so the decoder
    // hands out every component as it is.
    const WRAPPER: &[u8] = b"\0\0\0\x0cjP  \r\n\x87\n\0\0\0\x14ftypjp2 \0\0\0\0jp2 \
        \0\0\0\x08jp2h\0\0\0\0jp2c";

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
    // The file may hold fewer resolutions than were asked for.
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
    if bytes.is_none_or(|bytes| bytes > options.limit) {
        return Err(CodecError::LimitExceeded);
    }
    let mut image = ImageData::new(
        width,
        height,
        8,
        colors.model.clone(),
        colors.alpha,
        options.limit,
    )?;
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
            // `File::colors` checked the numbers in `order`, and `File::read` the components.
            *to = file.channels[channel].value(from);
        }
        colors.conversion.apply(to);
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
    /// Bits of a palette number, and the palette.
    palette: Option<(u32, Vec<u8>)>,
}

impl Channel {
    /// Picks this channel out of the components of a pixel.
    fn value(&self, components: &[u8]) -> u8 {
        let sample = components[self.component];
        match &self.palette {
            None => sample,
            Some((bits, palette)) => {
                // Undoes the scaling to 8 bits, which is exact for up to 8 bits.
                let max = (1_u32 << bits) - 1;
                let index = (u32::from(sample) * max + 127) / 255;
                let last = palette.last().copied().unwrap_or(0);
                palette.get(index as usize).copied().unwrap_or(last)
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
    fn apply(self, pixel: &mut [u8]) {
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
                    // Float to integer conversion clamps.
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
}

impl<'a> File<'a> {
    fn read(data: &'a [u8]) -> Result<Self, CodecError> {
        if data.starts_with(b"\xff\x4f") {
            let size = Size::read(data).ok_or(DAMAGED)?;
            return Ok(Self {
                stream: data,
                channels: direct(size.precisions.len()),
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
                // Several of these say the same in different ways. The first one that can be
                // understood is used.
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
            None => direct(size.precisions.len()),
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

        let known = self.color.known(self.size.precisions[0]);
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
    // `Size::read` checked that there are 1 to 31 bits.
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

fn direct(components: usize) -> Vec<Channel> {
    (0..components)
        .map(|component| Channel {
            component,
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
    if entries == 0 || row == 0 {
        return Err(DAMAGED);
    }
    let rows = &palette[3 + columns..];
    let column = |wanted: usize| -> Option<Vec<u8>> {
        let start: usize = widths.get(..wanted)?.iter().sum();
        let (width, bits) = (*widths.get(wanted)?, bits(*depths.get(wanted)?));
        let values = rows.chunks_exact(row).take(entries).map(|row| {
            let value = row[start..start + width]
                .iter()
                .fold(0_u64, |value, &byte| value << 8 | u64::from(byte));
            // `bits` is at least 1, and the widest number read here has 64 useful bits.
            let max = u64::MAX >> (64 - bits.min(64));
            (u128::from(value.min(max)) * 255 / u128::from(max)) as u8
        });
        Some(values.collect())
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
            let precision = u32::from(*precisions.get(component).ok_or(DAMAGED)?);
            let palette = if entry[2] == 1 {
                if precision > 8 {
                    return Err(CodecError::Unsupported(
                        "JPEG 2000 palette of over 256 colors",
                    ));
                }
                let column = column(usize::from(entry[3])).ok_or(DAMAGED)?;
                Some((precision, column))
            } else {
                None
            };
            Ok(Channel { component, palette })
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
}

impl Size {
    /// Reads the size, unless it would upset the decoder.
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
        let (&[_, x, y], rest) = parts.split_first()?;
        // Components that are all smaller by the same factor are not enlarged.
        let (x, y) = if rest.iter().all(|&[_, rx, ry]| rx == x && ry == y) {
            (u32::from(x), u32::from(y))
        } else {
            (1, 1)
        };
        let precisions: Vec<u8> = parts.iter().map(|part| (part[0] & 0x7f) + 1).collect();
        let sound = across > 0
            && down > 0
            && x > 0
            && y > 0
            && count <= 255
            && precisions.iter().all(|&bits| bits <= 31);
        sound.then(|| Self {
            width: across.div_ceil(x),
            height: down.div_ceil(y),
            precisions,
        })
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
            // Where the number of wavelet levels is, after which both markers are the same.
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
                .map(|channel| channel.value(&[sample]))
                .collect()
        };
        assert_eq!(color(0), [10, 20, 30]);
        assert_eq!(color(255), [40, 50, 60]);
        assert!(mapped(&palette[..4], None, &[1]).is_err());
        assert!(mapped(&palette, Some(&[0, 9, 1, 0]), &[1]).is_err());
    }

    #[test]
    fn colors_are_converted() {
        let mut gray = [128, 128, 128];
        Conversion::YCbCr.apply(&mut gray);
        assert_eq!(gray, [128, 128, 128]);
        let mut white = [255, 128, 96];
        Conversion::Lab(lab_ranges(&[], 8)).apply(&mut white);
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
}
