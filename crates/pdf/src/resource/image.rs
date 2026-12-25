//! PDF images and their masks (ISO 32000-2, 8.9).
//!
//! Loading only reads headers. [`PdfImage`] decodes the samples when something draws them.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rupdf_codec::image::{self, AlphaMode, DecodeOptions, ImageFormat, ImageInfo, SampleModel};
use rupdf_codec::{CcittParams, CodecError, Filter, jbig2};
use rupdf_color::{ColorSpace, ColorSpaceKind};
use rupdf_core::{BitReader, Cache, CancelToken};
use rupdf_display::{
    EncodedImage, EncodedKind, Image, ImageKind, ImageRequest, ImageSource, ImageSourceError,
    Interpolation, Raster, RasterSamples,
};

use super::ResourceError;
use super::color::{self, PaintSpace};
use super::loader::{Cached, Kind, Scope, WRONG_KIND};
use crate::syntax::{Dict, File, Object, Stream, StreamFilter};

/// Decoded images by image number and reduction.
pub(super) type RasterCache = Cache<(u64, u8), Raster>;

/// The most samples averaged into one along each side. More would risk overflow.
const MAX_FACTOR: u32 = 256;

/// The junk in front of a JPEG file that is skipped at most.
const MAX_JUNK: usize = 1024;

/// How far a picture is reduced when only its colors are of interest.
const PROBE_REDUCTION: u8 = 5;

/// What an image is used for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Picture,
    /// Marks where to paint: samples of 0 paint, unless the decode array turns them over.
    Stencil,
    /// Samples are opacity.
    SoftMask,
}

/// The last step of decoding, which gives samples.
enum Coding {
    /// Nothing is left to undo once the stream is decoded.
    Raw,
    Ccitt(CcittParams),
    Jbig2 {
        globals: Option<Arc<[u8]>>,
    },
    /// A JPEG or JPEG 2000 file.
    Picture {
        format: ImageFormat,
        color_transform: Option<bool>,
    },
}

/// What to do with alpha inside JPEG 2000 data.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AlphaUse {
    Ignore,
    Straight,
    Premultiplied,
}

/// The image source for the display list.
struct PdfImage {
    file: File,
    /// The stream without the filter that `coding` stands for.
    stream: Stream,
    coding: Coding,
    rasters: Arc<RasterCache>,
    id: u64,
    width: u32,
    height: u32,
    /// Bits of a raw sample.
    bits: u8,
    /// What the smallest and largest sample of each component become: parts of the full range,
    /// or numbers of palette entries.
    maps: Vec<[f32; 2]>,
    /// What takes the place of missing samples, as parts of the full range.
    fill: Vec<f32>,
    is_indexed: bool,
    is_stencil: bool,
    /// The raw samples that are transparent, as the lowest and highest of each component.
    color_key: Option<Vec<[u16; 2]>>,
    alpha: AlphaUse,
}

/// Loads an image with its masks, or takes it from the cache.
pub(super) fn load(
    scope: &Scope<'_>,
    stream: &Arc<Stream>,
    resources: &Dict,
) -> Result<Image, ResourceError> {
    let object = Object::Stream(Arc::clone(stream));
    let loaded = scope.cached(Kind::Image, &object, |scope, _| {
        let image = build(scope, stream, resources)?;
        // The cache keeps the data of inline images alive; other data belongs to the file.
        let data = if stream.dict.contains_key("Length") {
            0
        } else {
            stream.data.len()
        };
        Ok((Cached::Image(image), size_of::<PdfImage>() + data))
    })?;
    match loaded {
        Cached::Image(image) => Ok(image),
        _ => Err(WRONG_KIND),
    }
}

fn build(scope: &Scope<'_>, stream: &Stream, resources: &Dict) -> Result<Image, ResourceError> {
    let dict = &stream.dict;
    if scope.flag(dict, "ImageMask") == Some(true) {
        return Ok(read(scope, stream, resources, Role::Stencil)?.finish(scope, dict));
    }
    let mut picture = read(scope, stream, resources, Role::Picture)?;
    if picture.source.is_jpeg2000() {
        picture.source.alpha = match scope.int(dict, "SMaskInData") {
            Some(1) => AlphaUse::Straight,
            Some(2) => AlphaUse::Premultiplied,
            _ => AlphaUse::Ignore,
        };
    }
    let mut mask = None;
    if picture.source.alpha == AlphaUse::Ignore {
        match (scope.get(dict, "SMask"), scope.get(dict, "Mask")) {
            (Object::Stream(soft), _) => {
                mask = read_mask(scope, &soft, Role::SoftMask).map(|mask| {
                    let matte = scope.numbers(&soft.dict, "Matte");
                    let matte = matte
                        .filter(|matte| matte.len() == picture.source.maps.len())
                        .map(Arc::from);
                    (mask, matte)
                });
            }
            (_, Object::Stream(stencil)) => {
                mask = read_mask(scope, &stencil, Role::Stencil).map(|mask| (mask, None));
            }
            (_, Object::Array(key)) => {
                let key = scope.numbers_of(&key);
                let (key, _) = key.as_chunks::<2>();
                if key.len() == picture.source.maps.len() {
                    // Conversion to integers keeps the numbers in range.
                    let key = key.iter().map(|range| range.map(|end| end as u16));
                    picture.source.color_key = Some(key.collect());
                } else {
                    scope.warn("the color key of an image has the wrong length");
                }
            }
            _ => {}
        }
    }
    let image = picture.finish(scope, dict);
    Ok(match mask {
        Some((mask, matte)) => image.with_soft_mask(mask, matte),
        None => image,
    })
}

/// Reads the mask of an image. Masks have no masks of their own.
fn read_mask(scope: &Scope<'_>, stream: &Stream, role: Role) -> Option<Image> {
    match read(scope, stream, &Dict::new(), role) {
        Ok(mask) if mask.source.maps.len() == 1 && !mask.source.is_indexed => {
            Some(mask.finish(scope, &stream.dict))
        }
        Ok(_) => {
            scope.warn("the soft mask of an image is not gray");
            None
        }
        Err(error) => {
            scope.warn(format!("mask of an image: {error}"));
            None
        }
    }
}

/// An image source before it is shared.
struct Draft {
    source: PdfImage,
    kind: ImageKind,
}

impl Draft {
    fn finish(self, scope: &Scope<'_>, dict: &Dict) -> Image {
        let size = (self.source.width, self.source.height);
        let image = Image::new(size, self.source.bits, self.kind, Arc::new(self.source));
        if scope.flag(dict, "Interpolate") == Some(true) {
            image.with_interpolation(Interpolation::Smooth)
        } else {
            image
        }
    }
}

fn read(
    scope: &Scope<'_>,
    stream: &Stream,
    resources: &Dict,
    role: Role,
) -> Result<Draft, ResourceError> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let dict = &stream.dict;
    scope.note_filters(stream);
    let space = read_space(scope, dict, resources, role);
    let Opened {
        coding,
        stream,
        size,
        bits,
        space,
        is_own_space,
    } = open(scope, stream, space, role)?;
    let (width, height) = size;
    let limits = scope.limits();
    // One bit for each pixel is the least an image needs.
    let max_bytes = limits.max_bitmap.max(limits.max_decoded_stream) as u64;
    let max_pixels = max_bytes.saturating_mul(8);
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(ResourceError::LimitExceeded("size of an image"));
    }

    let is_stencil = role == Role::Stencil;
    let is_indexed = !is_stencil && space.kind() == ColorSpaceKind::Indexed;
    let components = if is_stencil { 1 } else { space.components() };
    let ranges = (0..components).map(|component| {
        if is_indexed {
            [0.0, max_sample(bits) as f32]
        } else if is_stencil {
            [0.0, 1.0]
        } else {
            let (low, high) = space.component_range(component);
            [low, high]
        }
    });
    let ranges: Vec<[f32; 2]> = ranges.collect();
    let is_jpeg2000 = matches!(
        coding,
        Coding::Picture {
            format: ImageFormat::Jpeg2000,
            ..
        }
    );
    // JPEG 2000 data says itself what its samples mean, except for a stencil.
    let decode = if is_own_space || (is_jpeg2000 && !is_stencil) {
        None
    } else {
        scope.numbers(dict, "Decode")
    };
    let decode = decode
        .as_deref()
        .map(|decode| decode.as_chunks::<2>().0)
        .filter(|decode| decode.len() >= components)
        .unwrap_or(&ranges);
    let maps = ranges
        .iter()
        .zip(decode)
        .map(|(range, ends)| {
            if is_indexed {
                *ends
            } else if is_stencil {
                ends.map(|end| 1.0 - end)
            } else {
                ends.map(|end| part_of(end, *range))
            }
        })
        .collect();
    let fill = (0..components)
        .map(|component| {
            if is_stencil || is_indexed {
                0.0
            } else {
                blank(&space, component)
            }
        })
        .collect();
    let source = PdfImage {
        file: scope.file().clone(),
        stream,
        coding,
        rasters: Arc::clone(scope.loader().rasters()),
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        width,
        height,
        bits,
        maps,
        fill,
        is_indexed,
        is_stencil,
        color_key: None,
        alpha: AlphaUse::Ignore,
    };
    let kind = if is_stencil {
        ImageKind::Stencil
    } else {
        ImageKind::Color(space)
    };
    Ok(Draft { source, kind })
}

/// Returns the color space the dictionary names, if it can be used.
fn read_space(scope: &Scope<'_>, dict: &Dict, resources: &Dict, role: Role) -> Option<ColorSpace> {
    if role == Role::Stencil {
        return None;
    }
    match color::load(scope, dict.get("ColorSpace")?, resources) {
        Ok(PaintSpace::Color(space)) => Some(space),
        Ok(PaintSpace::Pattern(_)) => {
            scope.warn("an image has a pattern color space");
            None
        }
        Err(error) => {
            scope.warn(format!("color space of an image: {error}"));
            None
        }
    }
}

/// An image stream whose coding, size, and color space are known.
struct Opened {
    coding: Coding,
    stream: Stream,
    size: (u32, u32),
    bits: u8,
    space: ColorSpace,
    /// Whether the color space comes from the data and not from the dictionary.
    is_own_space: bool,
}

fn open(
    scope: &Scope<'_>,
    stream: &Stream,
    space: Option<ColorSpace>,
    role: Role,
) -> Result<Opened, ResourceError> {
    let dict = &stream.dict;
    let filters = scope.file().stream_filters(stream);
    if let Some(filter) = filters.iter().find(|filter| filter.is_image()) {
        return open_picture(scope, stream, filter, space, role);
    }
    let side = |key: &str| {
        scope
            .int(dict, key)
            .and_then(|side| u32::try_from(side).ok())
            .filter(|side| *side > 0)
            .ok_or(ResourceError::Missing("size of an image"))
    };
    let size = (side("Width")?, side("Height")?);
    let coding = match filters.last() {
        Some(filter) if filter.name == "CCITTFaxDecode" => {
            Coding::Ccitt(ccitt_params(scope, &filter.params))
        }
        Some(filter) if filter.name == "JBIG2Decode" => Coding::Jbig2 {
            globals: match scope.get(&filter.params, "JBIG2Globals") {
                Object::Stream(globals) => Some(scope.stream_bytes(&globals).into()),
                _ => None,
            },
        },
        _ => Coding::Raw,
    };
    let is_raw = matches!(coding, Coding::Raw);
    let bits = if is_raw && role != Role::Stencil {
        read_bits(scope, dict)
    } else if is_raw {
        // Other depths are not allowed for a stencil, but gray images do serve as explicit masks.
        match scope.flag(dict, "ImageMask") {
            Some(true) => 1,
            _ => scope
                .int(dict, "BitsPerComponent")
                .map_or(1, |_| read_bits(scope, dict)),
        }
    } else {
        1
    };
    let (space, is_own_space) = match space {
        Some(space) if is_raw || space.components() == 1 => (space, false),
        Some(_) => {
            scope.warn("a black-and-white image has a color space with several components");
            (ColorSpace::device_gray(), true)
        }
        None => {
            if role == Role::Picture {
                scope.warn("an image has no usable color space");
            }
            (ColorSpace::device_gray(), false)
        }
    };
    Ok(Opened {
        stream: if is_raw {
            stream.clone()
        } else {
            without_last_filter(stream, &filters)
        },
        coding,
        size,
        bits,
        space,
        is_own_space,
    })
}

fn read_bits(scope: &Scope<'_>, dict: &Dict) -> u8 {
    let bits = scope.int(dict, "BitsPerComponent");
    match bits.and_then(|bits| u8::try_from(bits).ok()) {
        Some(bits @ 1..=16) => bits,
        _ => {
            scope.warn("an image does not say how many bits its samples have");
            8
        }
    }
}

/// Opens JPEG or JPEG 2000 data. Its own size counts, because the dictionary may be wrong.
fn open_picture(
    scope: &Scope<'_>,
    stream: &Stream,
    filter: &StreamFilter,
    space: Option<ColorSpace>,
    role: Role,
) -> Result<Opened, ResourceError> {
    let data = picture_bytes(scope.file(), stream);
    let ImageInfo {
        format,
        width,
        height,
        model,
        ..
    } = image::info(&data)?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Jpeg2000) {
        return Err(ResourceError::Unsupported("image format"));
    }
    let is_jpeg = format == ImageFormat::Jpeg;
    let color_transform = scope
        .int(&filter.params, "ColorTransform")
        .map(|transform| transform != 0);
    let coding = Coding::Picture {
        format,
        color_transform,
    };
    let fits = |space: &ColorSpace, samples: usize| {
        // More samples than colors are usual in JPEG 2000 only, where one may be alpha.
        space.components() == samples || (!is_jpeg && space.components() < samples)
    };
    let (space, is_own_space) = match space {
        _ if role == Role::Stencil => (ColorSpace::device_gray(), false),
        Some(space) if fits(&space, model.components()) => (space, false),
        space => {
            let options = DecodeOptions {
                reduce: PROBE_REDUCTION,
                limit: scope.limits().max_bitmap,
                color_transform,
                ..DecodeOptions::default()
            };
            let probe = decode_picture(&data, format, &options)?.image;
            match space {
                Some(space) if fits(&space, probe.samples_per_pixel()) => (space, false),
                space => {
                    if space.is_some() {
                        scope.warn("an image has other components than its color space");
                    }
                    (own_space(&probe.model, probe.icc.as_deref()), true)
                }
            }
        }
    };
    // Palette numbers of fewer than 8 bits were stretched to 8 bits like gray levels.
    let stored_bits = scope.int(&stream.dict, "BitsPerComponent");
    let bits = match stored_bits.and_then(|bits| u8::try_from(bits).ok()) {
        Some(bits @ 1..=7) if !is_jpeg && space.kind() == ColorSpaceKind::Indexed => bits,
        _ => 8,
    };
    Ok(Opened {
        coding,
        stream: stream.clone(),
        size: (width, height),
        bits,
        space,
        is_own_space,
    })
}

/// Returns the JPEG or JPEG 2000 file inside a stream, without junk in front of it.
fn picture_bytes(file: &File, stream: &Stream) -> Vec<u8> {
    let mut data = file.stream_bytes(stream).data;
    if image::detect(&data).is_none() {
        let head = &data[..data.len().min(MAX_JUNK)];
        let start = head.windows(3).position(|bytes| bytes == b"\xff\xd8\xff");
        if let Some(start) = start {
            data.drain(..start);
        }
    }
    data
}

fn decode_picture(
    data: &[u8],
    format: ImageFormat,
    options: &DecodeOptions,
) -> Result<image::DecodedImage, CodecError> {
    if format == ImageFormat::Jpeg {
        image::decode_dct(data, options)
    } else {
        image::decode_image_checked(data, options)
    }
}

/// Returns the color space that JPEG or JPEG 2000 data has itself.
fn own_space(model: &SampleModel, profile: Option<&[u8]>) -> ColorSpace {
    let components = model.components();
    if let Some(space) = profile.and_then(|data| ColorSpace::from_icc(data, components).ok()) {
        return space;
    }
    match model {
        SampleModel::Rgb => ColorSpace::device_rgb(),
        SampleModel::Cmyk => ColorSpace::device_cmyk(),
        // The decoder adds 128 to a* and b*. An impossible white point stands for D50.
        SampleModel::Lab => ColorSpace::lab([0.0; 3], [0.0; 3], [-128.0, 127.0, -128.0, 127.0]),
        _ => color::device_for(components).unwrap_or_else(ColorSpace::device_gray),
    }
}

fn ccitt_params(scope: &Scope<'_>, params: &Dict) -> CcittParams {
    let standard = CcittParams::default();
    let flag = |key: &str, default: bool| scope.flag(params, key).unwrap_or(default);
    let number = |key: &str, default: u32| {
        scope
            .int(params, key)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(default)
    };
    CcittParams {
        // Only the sign matters to the decoder.
        k: scope.int(params, "K").map_or(0, |k| k.signum() as i32),
        end_of_line: flag("EndOfLine", standard.end_of_line),
        encoded_byte_align: flag("EncodedByteAlign", standard.encoded_byte_align),
        columns: number("Columns", standard.columns),
        rows: number("Rows", standard.rows),
        end_of_block: flag("EndOfBlock", standard.end_of_block),
        black_is_1: flag("BlackIs1", standard.black_is_1),
        damaged_rows_before_error: number(
            "DamagedRowsBeforeError",
            standard.damaged_rows_before_error,
        ),
    }
}

/// Returns the same data with one filter less, so that the last one can be undone here, where
/// the size of the picture is known.
fn without_last_filter(stream: &Stream, filters: &[StreamFilter]) -> Stream {
    let mut stream = stream.clone();
    let rest = filters.split_last().map_or(filters, |(_, rest)| rest);
    let names: Vec<Object> = rest
        .iter()
        .map(|filter| Object::Name(filter.name.clone()))
        .collect();
    let params: Vec<Object> = rest
        .iter()
        .map(|filter| filter.params.clone().into())
        .collect();
    stream.dict.set("Filter", names);
    stream.dict.set("DecodeParms", params);
    stream
}

/// Returns where a value lies in a range, from 0 to 1.
fn part_of(value: f32, [low, high]: [f32; 2]) -> f32 {
    if high == low {
        0.0
    } else {
        (value - low) / (high - low)
    }
}

/// Returns what a component of white, or of paper without ink, is, as a part of its range.
fn blank(space: &ColorSpace, component: usize) -> f32 {
    let has_inks = matches!(
        space.kind(),
        ColorSpaceKind::Separation | ColorSpaceKind::DeviceN
    );
    if has_inks || space.is_cmyk() {
        return 0.0;
    }
    match space.component_range(component) {
        // The a* and b* of white are 0.
        (low, high) if low < 0.0 && component > 0 => part_of(0.0, [low, high]),
        _ => 1.0,
    }
}

const fn max_sample(bits: u8) -> u32 {
    (1 << bits) - 1
}

/// Samples as the codec gave them, before the decode array.
struct Samples {
    data: Vec<u8>,
    width: u32,
    height: u32,
    /// Bytes from one row to the next.
    stride: usize,
    bits: u8,
    per_pixel: usize,
    /// Which sample of a pixel is alpha.
    alpha: Option<usize>,
}

impl Samples {
    /// Returns what there is of a row.
    fn row(&self, y: u32) -> &[u8] {
        let start = (y as usize).saturating_mul(self.stride);
        let end = start.saturating_add(self.stride).min(self.data.len());
        self.data.get(start..end).unwrap_or_default()
    }
}

impl ImageSource for PdfImage {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        let key = (self.id, request.reduce);
        if let Some(raster) = self.rasters.get(&key)
            && raster_bytes(&raster) <= request.limit
        {
            return Ok(raster);
        }
        cancel.check()?;
        let samples = self.samples(request.reduce)?;
        cancel.check()?;
        let raster = Arc::new(self.convert(samples, request, cancel)?);
        let cost = raster_bytes(&raster);
        Ok(self.rasters.insert(key, raster, cost))
    }

    /// Returns the stored data if its samples mean colors just as they are.
    fn encoded(&self) -> Option<EncodedImage> {
        // How writers store the polarity of a stencil is up to them.
        if self.is_stencil || self.color_key.is_some() || self.alpha != AlphaUse::Ignore {
            return None;
        }
        let is_plain = self.is_plain(self.bits);
        let colors = self.maps.len();
        let kind = match &self.coding {
            Coding::Picture {
                format: ImageFormat::Jpeg2000,
                ..
            } if is_plain && !self.is_indexed => EncodedKind::Jpeg2000,
            // Programs disagree about the polarity of ink in JPEG files, and about colors where
            // the dictionary overrides the usual transform.
            Coding::Picture {
                format: ImageFormat::Jpeg,
                color_transform,
            } if is_plain && (colors == 1 || (colors == 3 && *color_transform != Some(false))) => {
                EncodedKind::Jpeg
            }
            Coding::Jbig2 { globals } if is_plain => EncodedKind::Jbig2 {
                globals: globals.clone(),
            },
            Coding::Ccitt(params) if params.columns == self.width => {
                let is_inverted = !self.is_indexed && self.maps == [[1.0_f32, 0.0]];
                if !is_plain && !is_inverted {
                    return None;
                }
                EncodedKind::Ccitt(CcittParams {
                    black_is_1: params.black_is_1 != is_inverted,
                    ..*params
                })
            }
            _ => return None,
        };
        let data = match self.coding {
            Coding::Picture { .. } => picture_bytes(&self.file, &self.stream),
            _ => self.file.stream_bytes(&self.stream).data,
        };
        Some(EncodedImage {
            kind,
            data: data.into(),
        })
    }
}

impl PdfImage {
    const fn is_jpeg2000(&self) -> bool {
        matches!(
            self.coding,
            Coding::Picture {
                format: ImageFormat::Jpeg2000,
                ..
            }
        )
    }

    /// Whether samples of `bits` bits need no mapping.
    fn is_plain(&self, bits: u8) -> bool {
        let full = if self.is_indexed {
            [0.0, max_sample(bits) as f32]
        } else {
            [0.0, 1.0]
        };
        self.maps.iter().all(|map| *map == full)
    }

    /// Undoes the compression.
    fn samples(&self, reduce: u8) -> Result<Samples, ImageSourceError> {
        let limits = self.file.limits();
        if let Coding::Picture {
            format,
            color_transform,
        } = &self.coding
        {
            // Mixing colors would hide a color key, and give wrong palette numbers.
            let must_be_full = self.is_indexed || self.color_key.is_some();
            let options = DecodeOptions {
                reduce: if must_be_full { 0 } else { reduce },
                limit: limits.max_bitmap,
                color_transform: *color_transform,
                ..DecodeOptions::default()
            };
            let data = picture_bytes(&self.file, &self.stream);
            let decoded = decode_picture(&data, *format, &options)?;
            if let Some(error) = decoded.error {
                self.warn(&error);
            }
            let image = decoded.image;
            let per_pixel = image.samples_per_pixel();
            return Ok(Samples {
                width: image.width,
                height: image.height,
                stride: image.stride,
                bits: image.bits_per_component,
                per_pixel,
                alpha: (image.alpha != AlphaMode::None).then(|| per_pixel - 1),
                data: image.data,
            });
        }

        let per_pixel = self.maps.len();
        let row_bits = u64::from(self.width) * per_pixel as u64 * u64::from(self.bits);
        let row_bytes =
            usize::try_from(row_bits.div_ceil(8)).map_err(|_| CodecError::LimitExceeded)?;
        let height = self.height as usize;
        let input = self.file.stream_bytes(&self.stream);
        let mut error = input.error;
        let (data, stride) = match &self.coding {
            Coding::Ccitt(params) => {
                let stride = (params.columns as usize).div_ceil(8);
                let limit = stride.saturating_mul(height).min(limits.max_bitmap);
                let decoded = rupdf_codec::decode(&input.data, &Filter::CcittFax(*params), limit);
                error = decoded.error.or(error);
                (decoded.data, stride)
            }
            Coding::Jbig2 { globals } => {
                let mut page =
                    jbig2::decode_embedded(&input.data, globals.as_deref(), limits.max_bitmap);
                error = page.error.take().or(error);
                for byte in &mut page.data {
                    // PDF wants 0 for black.
                    *byte = !*byte;
                }
                (
                    std::mem::take(&mut page.data),
                    (page.width as usize).div_ceil(8),
                )
            }
            _ => (input.data, row_bytes),
        };
        if data.is_empty() {
            let error = error.unwrap_or(CodecError::Corrupt("image without data"));
            return Err(error.into());
        }
        // The last bytes of a row or of the data may be padding that was left out.
        if stride < row_bytes || data.len() < stride.saturating_mul(height) {
            self.warn(&error.unwrap_or(CodecError::Corrupt("too few samples")));
        }
        Ok(Samples {
            data,
            width: self.width,
            height: self.height,
            stride,
            bits: self.bits,
            per_pixel,
            alpha: None,
        })
    }

    fn warn(&self, error: &CodecError) {
        self.file.diagnostics().warn(format!("image: {error}"));
    }

    /// Returns how many samples to average along each side.
    fn factor(&self, samples: &Samples, reduce: u8) -> u32 {
        if self.is_indexed {
            return 1;
        }
        // The codec may already have made the image smaller.
        let enough = |factor: u32| {
            let is_enough =
                |side: u32, full: u32| side.div_ceil(factor) >= full.div_ceil(1 << reduce.min(31));
            is_enough(samples.width, self.width) && is_enough(samples.height, self.height)
        };
        let mut factor = 1;
        while factor < MAX_FACTOR && enough(factor * 2) {
            factor *= 2;
        }
        factor
    }

    /// Returns the output for every possible sample of each component.
    fn tables(&self, bits: u8, full: u16) -> Vec<Vec<u16>> {
        let max = max_sample(bits);
        self.maps
            .iter()
            .map(|[start, end]| {
                (0..=max)
                    .map(|sample| {
                        let value = start + (end - start) * (sample as f32 / max as f32);
                        // Conversion to integers keeps the numbers in range.
                        if self.is_indexed {
                            value.round().min(255.0) as u16
                        } else {
                            (value.clamp(0.0, 1.0) * f32::from(full)).round() as u16
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// Applies the decode array and color key, and averages samples for a smaller image.
    fn convert(
        &self,
        mut samples: Samples,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Raster, ImageSourceError> {
        const TOO_LARGE: ImageSourceError = ImageSourceError::Codec(CodecError::LimitExceeded);
        let colors = self.maps.len();
        let components = u8::try_from(colors).map_err(|_| TOO_LARGE)?;
        if samples.per_pixel < colors || !(1..=16).contains(&samples.bits) {
            return Err(ImageSourceError::Invalid("too few color components"));
        }
        let own_alpha = samples.alpha.filter(|_| self.alpha != AlphaUse::Ignore);
        let has_alpha = own_alpha.is_some() || self.color_key.is_some();
        let channels = colors + usize::from(has_alpha);
        let factor = self.factor(&samples, request.reduce);
        let (width, height) = (
            samples.width.div_ceil(factor),
            samples.height.div_ceil(factor),
        );
        let is_wide = samples.bits > 8 && !self.is_indexed;
        let max_bitmap = self.file.limits().max_bitmap;
        let full_row = (samples.width as usize)
            .checked_mul(channels)
            .filter(|row| *row <= max_bitmap / 2)
            .ok_or(TOO_LARGE)?;
        let count = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(channels))
            .ok_or(TOO_LARGE)?;
        let bytes = count.checked_mul(if is_wide { 2 } else { 1 });
        if bytes.is_none_or(|bytes| bytes > request.limit.min(max_bitmap)) {
            return Err(TOO_LARGE);
        }
        let raster = |samples: RasterSamples| Raster {
            width,
            height,
            components,
            has_alpha,
            samples,
        };
        let is_ready = factor == 1
            && samples.bits == 8
            && !has_alpha
            && samples.per_pixel == colors
            && samples.stride == full_row
            && samples.data.len() >= count
            && self.is_plain(8);
        if is_ready {
            samples.data.truncate(count);
            return Ok(raster(RasterSamples::Eight(samples.data)));
        }

        let full = if is_wide { u16::MAX } else { 255 };
        let tables = self.tables(samples.bits, full);
        let mut blank: Vec<u16> = self
            .fill
            .iter()
            .map(|part| (part * f32::from(full)).round() as u16)
            .collect();
        if has_alpha {
            blank.push(full);
        }
        let mut out = if is_wide {
            RasterSamples::Sixteen(Vec::with_capacity(count))
        } else {
            RasterSamples::Eight(Vec::with_capacity(count))
        };
        let mut average = Average::new(samples.width, factor, channels, has_alpha);
        let mut raw = Vec::new();
        let mut row = Vec::with_capacity(full_row);
        let raw_row = (samples.width as usize).saturating_mul(samples.per_pixel);
        for y in 0..samples.height {
            cancel.check()?;
            read_row(samples.row(y), samples.bits, raw_row, &mut raw);
            row.clear();
            for pixel in raw.chunks_exact(samples.per_pixel) {
                let start = row.len();
                // There are at least as many samples as tables, and tables cover all samples.
                row.extend(
                    pixel
                        .iter()
                        .zip(&tables)
                        .map(|(sample, table)| table[usize::from(*sample)]),
                );
                if let Some(alpha) = own_alpha {
                    let alpha = pixel[alpha];
                    if self.alpha == AlphaUse::Premultiplied && alpha > 0 {
                        for color in &mut row[start..] {
                            let value = u32::from(*color) * u32::from(full) / u32::from(alpha);
                            *color = value.min(u32::from(full)) as u16;
                        }
                    }
                    row.push(alpha);
                } else if let Some(key) = &self.color_key {
                    let is_hidden = pixel
                        .iter()
                        .zip(key)
                        .all(|(sample, [low, high])| (low..=high).contains(&sample));
                    row.push(if is_hidden { 0 } else { full });
                }
            }
            while row.len() < full_row {
                row.extend_from_slice(&blank);
            }
            if factor == 1 {
                append(&mut out, &row);
            } else {
                average.add(&row);
                if (y + 1) % factor == 0 || y + 1 == samples.height {
                    append(&mut out, average.finish());
                }
            }
        }
        Ok(raster(out))
    }
}

/// Splits a row into at most `count` samples.
fn read_row(row: &[u8], bits: u8, count: usize, out: &mut Vec<u16>) {
    out.clear();
    match bits {
        1 | 2 | 4 => {
            let mask = (1_u8 << bits) - 1;
            let needed = count.div_ceil(usize::from(8 / bits));
            for byte in row.iter().take(needed) {
                let mut shift = 8;
                while shift > 0 {
                    shift -= bits;
                    out.push(u16::from((byte >> shift) & mask));
                }
            }
            out.truncate(count);
        }
        8 => out.extend(row.iter().take(count).copied().map(u16::from)),
        16 => {
            let (pairs, _) = row.as_chunks::<2>();
            out.extend(pairs.iter().take(count).copied().map(u16::from_be_bytes));
        }
        _ => {
            let mut reader = BitReader::new(row);
            while out.len() < count
                && let Some(sample) = reader.read_bits(u32::from(bits))
            {
                // At most 16 bits were read.
                out.push(sample as u16);
            }
        }
    }
}

fn append(out: &mut RasterSamples, row: &[u16]) {
    match out {
        // These samples are at most 255.
        RasterSamples::Eight(out) => out.extend(row.iter().map(|sample| *sample as u8)),
        RasterSamples::Sixteen(out) => out.extend_from_slice(row),
    }
}

fn raster_bytes(raster: &Raster) -> usize {
    match &raster.samples {
        RasterSamples::Eight(samples) => samples.len(),
        RasterSamples::Sixteen(samples) => samples.len().saturating_mul(2),
    }
}

/// Averages square blocks of pixels row by row. Colors count as much as they are opaque.
struct Average {
    width: usize,
    factor: usize,
    channels: usize,
    has_alpha: bool,
    /// Rows added since the last result.
    rows: u64,
    sums: Vec<u64>,
    result: Vec<u16>,
}

impl Average {
    fn new(width: u32, factor: u32, channels: usize, has_alpha: bool) -> Self {
        let cells = if factor == 1 {
            0
        } else {
            width.div_ceil(factor) as usize * channels
        };
        Self {
            width: width as usize,
            factor: factor as usize,
            channels,
            has_alpha,
            rows: 0,
            sums: vec![0; cells],
            result: vec![0; cells],
        }
    }

    fn add(&mut self, row: &[u16]) {
        self.rows += 1;
        let blocks = row.chunks(self.factor * self.channels);
        for (sums, block) in self.sums.chunks_exact_mut(self.channels).zip(blocks) {
            for pixel in block.chunks_exact(self.channels) {
                match (sums.split_last_mut(), pixel.split_last()) {
                    (Some((alpha_sum, sums)), Some((alpha, colors))) if self.has_alpha => {
                        *alpha_sum += u64::from(*alpha);
                        for (sum, color) in sums.iter_mut().zip(colors) {
                            *sum += u64::from(*color) * u64::from(*alpha);
                        }
                    }
                    _ => {
                        for (sum, sample) in sums.iter_mut().zip(pixel) {
                            *sum += u64::from(*sample);
                        }
                    }
                }
            }
        }
    }

    /// Returns the averages of the rows added, and starts anew.
    fn finish(&mut self) -> &[u16] {
        let cells = self
            .sums
            .chunks_exact(self.channels)
            .zip(self.result.chunks_exact_mut(self.channels));
        for (cell, (sums, result)) in cells.enumerate() {
            let columns = self.factor.min(self.width - cell * self.factor);
            let pixels = self.rows * columns as u64;
            let alpha = sums.last().copied().filter(|_| self.has_alpha);
            for (index, (sum, value)) in sums.iter().zip(result).enumerate() {
                let count = match alpha {
                    Some(alpha) if index + 1 < self.channels => alpha,
                    _ => pixels,
                };
                // An average is never larger than the largest sample.
                *value = (sum + count / 2).checked_div(count).unwrap_or(0) as u16;
            }
        }
        self.sums.fill(0);
        self.rows = 0;
        &self.result
    }
}

#[cfg(test)]
mod tests {
    use rupdf_codec::image::ImageData;
    use rupdf_codec::image::encode::{self, Jpeg2000Quality};
    use rupdf_codec::{encode_ccitt_g4, encode_flate};

    use super::super::loader::testing::{dict, loader, stream};
    use super::*;

    const FULL: ImageRequest = ImageRequest {
        reduce: 0,
        limit: 1 << 24,
    };

    fn load(entries: &str, data: &[u8]) -> Image {
        loader()
            .image(&stream(&format!("<< {entries} >>"), data), &Dict::new())
            .expect("an image")
    }

    fn eight(raster: &Raster) -> &[u8] {
        match &raster.samples {
            RasterSamples::Eight(samples) => samples,
            RasterSamples::Sixteen(_) => panic!("16 bits"),
        }
    }

    fn decode(image: &Image, request: ImageRequest) -> Arc<Raster> {
        image
            .decode(request, &CancelToken::default())
            .expect("samples")
    }

    fn samples(entries: &str, data: &[u8]) -> Vec<u8> {
        eight(&decode(&load(entries, data), FULL)).to_vec()
    }

    #[test]
    fn samples_of_all_depths() {
        let gray = |width: u32, bits: u32| {
            format!("/Width {width} /Height 1 /ColorSpace /DeviceGray /BitsPerComponent {bits}")
        };
        assert_eq!(samples(&gray(3, 1), &[0b1010_0000]), [255, 0, 255]);
        assert_eq!(samples(&gray(3, 2), &[0b0001_1100]), [0, 85, 255]);
        assert_eq!(samples(&gray(2, 4), &[0x0f]), [0, 255]);
        assert_eq!(samples(&gray(2, 8), &[7, 9]), [7, 9]);
        let wide = |bits, data: &[u8]| decode(&load(&gray(2, bits), data), FULL);
        assert_eq!(
            wide(12, &[0xff, 0xf0, 0x00]).samples,
            RasterSamples::Sixteen(vec![65535, 0])
        );
        assert_eq!(
            wide(16, &[0x12, 0x34, 0xff, 0xff]).samples,
            RasterSamples::Sixteen(vec![0x1234, 0xffff])
        );
    }

    #[test]
    fn decode_arrays_and_palettes() {
        let inverted = "/Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 \
                        /Decode [1 0]";
        assert_eq!(samples(inverted, &[0, 200]), [255, 55]);
        let table = "/Width 3 /Height 1 /BitsPerComponent 2 \
                     /ColorSpace [/Indexed /DeviceRGB 3 <000000 111111 222222 333333>]";
        assert_eq!(samples(table, &[0b0110_1100]), [1, 2, 3]);
        let turned = format!("{table} /Decode [3 0]");
        assert_eq!(samples(&turned, &[0b0110_1100]), [2, 1, 0]);
    }

    #[test]
    fn stencils_paint_where_samples_are_0() {
        let stencil = "/Width 4 /Height 1 /ImageMask true /BitsPerComponent 1";
        let image = load(stencil, &[0b0101_0000]);
        assert!(image.color_space().is_none());
        assert_eq!(eight(&decode(&image, FULL)), [255, 0, 255, 0]);
        let turned = format!("{stencil} /Decode [1 0]");
        assert_eq!(samples(&turned, &[0b0101_0000]), [0, 255, 0, 255]);
    }

    #[test]
    fn missing_samples_are_white() {
        let gray = "/Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8";
        assert_eq!(samples(gray, &[1, 2, 3]), [1, 2, 3, 255]);
        let cmyk = "/Width 1 /Height 2 /ColorSpace /DeviceCMYK /BitsPerComponent 8";
        assert_eq!(samples(cmyk, &[1, 2, 3, 4]), [1, 2, 3, 4, 0, 0, 0, 0]);
        let empty = load(gray, &[]);
        assert!(empty.decode(FULL, &CancelToken::default()).is_err());
    }

    #[test]
    fn a_color_key_becomes_alpha() {
        let raster = decode(
            &load(
                "/Width 2 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 \
                 /Mask [10 20 0 5 7 7]",
                &[15, 5, 7, 15, 6, 7],
            ),
            FULL,
        );
        assert!(raster.has_alpha);
        assert_eq!(eight(&raster), [15, 5, 7, 0, 15, 6, 7, 255]);
    }

    #[test]
    fn soft_and_explicit_masks() {
        let picture = "/Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8";
        let with = |key: &str, mask: Arc<Stream>| {
            let mut entries = dict(&format!("<< {picture} >>"));
            entries.set(key, Object::Stream(mask));
            let stream = Arc::new(Stream::new(entries, vec![1, 2, 3]));
            loader().image(&stream, &Dict::new()).expect("an image")
        };
        let soft = with(
            "SMask",
            stream(
                "<< /Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 \
                 /Matte [1 0 0.5] >>",
                &[10, 20],
            ),
        );
        assert_eq!(soft.matte(), Some(&[1.0, 0.0, 0.5][..]));
        let mask = soft.soft_mask().expect("a mask");
        assert_eq!(eight(&decode(mask, FULL)), [10, 20]);

        let explicit = with(
            "Mask",
            stream(
                "<< /Width 2 /Height 1 /ImageMask true /BitsPerComponent 1 >>",
                &[0b0100_0000],
            ),
        );
        let mask = explicit.soft_mask().expect("a mask");
        assert_eq!(eight(&decode(mask, FULL)), [255, 0]);

        let colored = with("SMask", stream(&format!("<< {picture} >>"), &[1, 2, 3]));
        assert!(colored.soft_mask().is_none());
    }

    #[test]
    fn smaller_sizes_are_averages() {
        let gray = "/Width 3 /Height 3 /ColorSpace /DeviceGray /BitsPerComponent 8";
        let image = load(gray, &[0, 10, 50, 20, 30, 70, 5, 15, 99]);
        let request = ImageRequest { reduce: 1, ..FULL };
        let raster = decode(&image, request);
        assert_eq!((raster.width, raster.height), (2, 2));
        assert_eq!(eight(&raster), [15, 60, 10, 99]);
        // The second request comes from the cache.
        assert!(Arc::ptr_eq(&raster, &decode(&image, request)));
    }

    #[test]
    fn hidden_colors_do_not_bleed_into_averages() {
        let key = "/Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Mask [0 0]";
        let raster = decode(&load(key, &[0, 200]), ImageRequest { reduce: 1, ..FULL });
        assert_eq!(eight(&raster), [200, 128]);
    }

    #[test]
    fn limits_come_before_memory() {
        let gray = "/Width 100000 /Height 30000 /ColorSpace /DeviceGray /BitsPerComponent 8";
        let result = load(gray, &[1]).decode(FULL, &CancelToken::default());
        assert_eq!(
            result.err(),
            Some(ImageSourceError::Codec(CodecError::LimitExceeded))
        );
        let huge = stream(
            "<< /Width 4000000000 /Height 4000000000 /ColorSpace /DeviceGray >>",
            &[],
        );
        assert!(loader().image(&huge, &Dict::new()).is_err());
    }

    #[test]
    fn fax_images() {
        // Two rows of 16 pixels, with 1 for black.
        let bits = [0xf0, 0x0f, 0x00, 0xff];
        let data = encode_ccitt_g4(&bits, 16, 2).expect("fax data");
        let entries = "/Width 16 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 1 \
                       /DecodeParms << /K -1 /Columns 16 /BlackIs1 true >>";
        let image = load(&format!("{entries} /Filter /CCITTFaxDecode"), &data);
        let want: Vec<u8> = bits
            .iter()
            .flat_map(|byte| (0..8).map(move |bit| if byte & (0x80 >> bit) != 0 { 255 } else { 0 }))
            .collect();
        assert_eq!(eight(&decode(&image, FULL)), want);
        let encoded = image.encoded().expect("the fax data");
        assert_eq!(&*encoded.data, &data[..]);
        assert!(matches!(encoded.kind, EncodedKind::Ccitt(params) if params.black_is_1));

        let deflated = encode_flate(&data, 6);
        let chained = format!(
            "/Width 16 /Height 2 /ColorSpace /DeviceGray /Decode [1 0] \
             /Filter [/FlateDecode /CCITTFaxDecode] \
             /DecodeParms [null << /K -1 /Columns 16 /BlackIs1 true >>] /Length {}",
            deflated.len()
        );
        let image = load(&chained, &deflated);
        let turned: Vec<u8> = want.iter().map(|sample| 255 - sample).collect();
        assert_eq!(eight(&decode(&image, FULL)), turned);
        let encoded = image.encoded().expect("the fax data");
        assert!(matches!(encoded.kind, EncodedKind::Ccitt(params) if !params.black_is_1));
    }

    fn picture(model: SampleModel, alpha: AlphaMode, pixel: &[u8]) -> ImageData {
        let mut image = ImageData::new(8, 8, 8, model, alpha, 1 << 20).expect("an image");
        for target in image.data.chunks_exact_mut(pixel.len()) {
            target.copy_from_slice(pixel);
        }
        image
    }

    #[test]
    fn jpeg_images_know_their_size_and_colors() {
        let image = picture(SampleModel::Rgb, AlphaMode::None, &[200, 100, 50]);
        let data = encode::jpeg(&image, 95).expect("a JPEG");
        // The size and color space in the dictionary are wrong.
        let entries = "/Width 80 /Height 1 /ColorSpace /DeviceGray /Filter /DCTDecode";
        let image = load(entries, &data);
        assert_eq!((image.width(), image.height()), (8, 8));
        assert_eq!(image.color_space(), Some(&ColorSpace::device_rgb()));
        let raster = decode(&image, FULL);
        for (got, want) in eight(&raster).iter().zip([200_u8, 100, 50]) {
            assert!(got.abs_diff(want) < 6, "got {got}, want {want}");
        }
        assert!(matches!(
            image.encoded().map(|encoded| encoded.kind),
            Some(EncodedKind::Jpeg)
        ));
        let smaller = decode(&image, ImageRequest { reduce: 2, ..FULL });
        assert_eq!((smaller.width, smaller.height), (2, 2));
    }

    #[test]
    fn jpeg_2000_images_have_colors_and_alpha_of_their_own() {
        let image = picture(SampleModel::Rgb, AlphaMode::Straight, &[10, 20, 30, 128]);
        let data = encode::jpeg2000(&image, Jpeg2000Quality::Lossless).expect("a JP2 file");
        let image = load("/Filter /JPXDecode /SMaskInData 1", &data);
        let raster = decode(&image, FULL);
        assert_eq!((raster.components, raster.has_alpha), (3, true));
        assert_eq!(eight(&raster)[..4], [10, 20, 30, 128]);
        assert!(image.encoded().is_none());

        let image = load("/Filter /JPXDecode", &data);
        let raster = decode(&image, FULL);
        assert!(!raster.has_alpha);
        assert_eq!(eight(&raster)[..3], [10, 20, 30]);
    }
}
