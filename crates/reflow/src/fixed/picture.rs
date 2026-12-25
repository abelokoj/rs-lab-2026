//! Image files as [`Image`]s that are decoded only when they are drawn.

use std::sync::Arc;

use rupdf_codec::image::{self, AlphaMode, DecodeOptions, ImageData, ImageFormat, SampleModel};
use rupdf_codec::{CodecError, Filter, Predictor};
use rupdf_color::{ColorParams, ColorSpace, Converter, ExtraChannels};
use rupdf_core::{CancelToken, Diagnostics, Matrix, Rect};
use rupdf_display::{
    DisplayList, EncodedImage, EncodedKind, Event, Image, ImageKind, ImageRequest, ImageSource,
    ImageSourceError, Interpolation, Raster, RasterSamples,
};

/// Resolution of images that do not state one, the size of a CSS pixel.
const DEFAULT_DPI: f32 = 96.0;
/// Resolutions outside this range are mistakes, such as a pixel shape written as 1 x 1.
const PLAUSIBLE_DPI: std::ops::RangeInclusive<f32> = 30.0..=9600.0;
/// Longest side of a page in points, the most that many PDF programs accept.
const MAX_PAGE_SIDE: f32 = 14_400.0;
/// Largest ICC profile that is unpacked.
const MAX_PROFILE: usize = 16 << 20;
/// Lightness and the two color axes of 8-bit L*a*b* images.
const LAB_RANGE: [f32; 4] = [-128.0, 127.0, -128.0, 127.0];
const D50: [f32; 3] = [0.9642, 1.0, 0.8249];

/// One picture of an image file, ready to be drawn upright.
#[derive(Debug, Clone)]
pub(crate) struct Picture {
    image: Image,
    format: ImageFormat,
    frames: usize,
    dpi: Option<(f32, f32)>,
    /// EXIF orientation from 1 to 8.
    orientation: u8,
}

impl Picture {
    /// Reads the headers of an image file.
    ///
    /// `profile` replaces the color profile of the file. `diagnostics` is told about damage that
    /// is found when the picture is decoded.
    pub(crate) fn load(
        data: Arc<[u8]>,
        frame: usize,
        profile: Option<Arc<[u8]>>,
        diagnostics: &Diagnostics,
    ) -> Result<Self, CodecError> {
        let info = image::info(&data)?;
        if frame >= info.frames.max(1) {
            return Err(CodecError::Corrupt("no such frame"));
        }
        let mut facts = Facts {
            width: info.width,
            height: info.height,
            bits: info.bits_per_component,
            model: info.model,
            dpi: info.dpi,
            extras: Extras::read(&data, info.format, frame),
        };
        let tiff_page = match info.format {
            ImageFormat::Tiff => tiff_page(&data, frame),
            _ => None,
        };
        if let Some(page) = tiff_page {
            if frame > 0 {
                facts.model = match (page.number(262), page.number(277).unwrap_or(1)) {
                    (Some(5), _) => SampleModel::Cmyk,
                    (Some(0 | 1), 1) => SampleModel::Gray,
                    _ => SampleModel::Rgb,
                };
                facts.dpi = page.resolution();
            }
            if let (Some(width), Some(height)) = (page.number(256), page.number(257)) {
                (facts.width, facts.height) = (width.max(1), height.max(1));
            }
        } else if frame > 0 {
            match info.format {
                // Every frame covers the whole canvas.
                ImageFormat::Gif | ImageFormat::WebP | ImageFormat::JpegXl => {
                    facts.model = SampleModel::Rgb;
                }
                _ => facts = Facts::by_decoding(&data, frame)?,
            }
        } else if info.format == ImageFormat::JpegXr {
            facts = Facts::by_decoding(&data, frame)?;
        }
        let profile = profile.or_else(|| facts.extras.icc.take().map(Arc::from));
        let space = color_space(&facts.model, profile.as_deref()).unwrap_or_else(|| {
            // Inks without a profile have no known color; decoding reports it.
            ColorSpace::device_gray()
        });
        let source = FileImage {
            space: space.clone(),
            may_store: frame == 0 && facts.extras.orientation == 1,
            format: info.format,
            frame,
            profile,
            data,
            diagnostics: diagnostics.clone(),
        };
        Ok(Self {
            image: Image::new(
                (facts.width, facts.height),
                facts.bits,
                ImageKind::Color(space),
                Arc::new(source),
            ),
            format: info.format,
            frames: info.frames.max(1),
            dpi: facts.dpi,
            orientation: facts.extras.orientation,
        })
    }

    /// Returns the file format.
    pub(crate) const fn format(&self) -> ImageFormat {
        self.format
    }

    /// Returns how many pictures the file holds.
    pub(crate) const fn frames(&self) -> usize {
        self.frames
    }

    /// Returns the picture as it is stored, for formats that ignore the orientation tag.
    pub(crate) fn into_stored(mut self) -> Self {
        self.orientation = 1;
        self
    }

    /// Returns the width and height in pixels of the upright picture.
    pub(crate) fn size(&self) -> (f32, f32) {
        let (width, height) = (self.image.width() as f32, self.image.height() as f32);
        if self.orientation >= 5 {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// Returns the pixels per inch of the upright picture, or 96 if the file states nothing usable.
    pub(crate) fn dpi(&self) -> (f32, f32) {
        let (across, down) = self
            .dpi
            .filter(|(x, y)| PLAUSIBLE_DPI.contains(x) && PLAUSIBLE_DPI.contains(y))
            .unwrap_or((DEFAULT_DPI, DEFAULT_DPI));
        if self.orientation >= 5 {
            (down, across)
        } else {
            (across, down)
        }
    }

    /// Returns the size in points of a page that shows only this picture.
    pub(crate) fn page_size(&self) -> (f32, f32) {
        let ((width, height), (across, down)) = (self.size(), self.dpi());
        let (width, height) = (width * 72.0 / across, height * 72.0 / down);
        let excess = (width.max(height) / MAX_PAGE_SIDE).max(1.0);
        (width / excess, height / excess)
    }

    /// Returns a page that shows only this picture.
    pub(crate) fn page(&self) -> DisplayList {
        let (width, height) = self.page_size();
        let area = Rect::new(0.0, 0.0, width, height);
        let mut list = DisplayList::builder(area);
        list.push(self.event(area, Matrix::IDENTITY, 1.0, Interpolation::Automatic));
        list.finish()
    }

    /// Returns the event that draws the picture into `area`, where y points down.
    pub(crate) fn event(
        &self,
        area: Rect,
        transform: Matrix,
        alpha: f32,
        interpolation: Interpolation,
    ) -> Event {
        let place = Matrix::new(
            area.x1 - area.x0,
            0.0,
            0.0,
            area.y0 - area.y1,
            area.x0,
            area.y1,
        );
        let image = if interpolation == Interpolation::Automatic {
            self.image.clone()
        } else {
            self.image.clone().with_interpolation(interpolation)
        };
        Event::FillImage {
            image,
            transform: upright(self.orientation).concat(place).concat(transform),
            alpha,
            params: ColorParams::default(),
        }
    }
}

/// Maps the unit square of a stored image, with y pointing up, to the upright picture.
const fn upright(orientation: u8) -> Matrix {
    match orientation {
        2 => Matrix::new(-1.0, 0.0, 0.0, 1.0, 1.0, 0.0),
        3 => Matrix::new(-1.0, 0.0, 0.0, -1.0, 1.0, 1.0),
        4 => Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0),
        5 => Matrix::new(0.0, -1.0, -1.0, 0.0, 1.0, 1.0),
        6 => Matrix::new(0.0, -1.0, 1.0, 0.0, 0.0, 1.0),
        7 => Matrix::new(0.0, 1.0, 1.0, 0.0, 0.0, 0.0),
        8 => Matrix::new(0.0, 1.0, -1.0, 0.0, 1.0, 0.0),
        _ => Matrix::IDENTITY,
    }
}

/// What has to be known before a picture is decoded.
struct Facts {
    width: u32,
    height: u32,
    bits: u8,
    model: SampleModel,
    dpi: Option<(f32, f32)>,
    extras: Extras,
}

impl Facts {
    /// Decodes a picture whose headers cannot be read without that.
    fn by_decoding(data: &[u8], frame: usize) -> Result<Self, CodecError> {
        let options = DecodeOptions {
            frame,
            ..DecodeOptions::default()
        };
        let image = image::decode_image(data, &options)?;
        Ok(Self {
            width: image.width,
            height: image.height,
            bits: image.bits_per_component,
            model: image.model,
            dpi: image.dpi,
            extras: Extras {
                orientation: image.orientation,
                icc: image.icc,
            },
        })
    }
}

/// Metadata that [`image::info`] leaves out.
struct Extras {
    orientation: u8,
    icc: Option<Vec<u8>>,
}

impl Extras {
    fn read(data: &[u8], format: ImageFormat, frame: usize) -> Self {
        let mut extras = Self {
            orientation: 1,
            icc: None,
        };
        match format {
            ImageFormat::Jpeg => extras.read_jpeg(data),
            ImageFormat::Png => {
                extras.read_chunks(data.get(8..).unwrap_or_default(), u32::from_be_bytes, 4);
            }
            ImageFormat::WebP => {
                extras.read_chunks(data.get(12..).unwrap_or_default(), u32::from_le_bytes, 0);
            }
            ImageFormat::Tiff => {
                if let Some(page) = tiff_page(data, frame) {
                    extras.orientation = page.orientation();
                    extras.icc = page.bytes(34675).map(<[u8]>::to_vec);
                }
            }
            _ => {}
        }
        extras
    }

    fn read_exif(&mut self, data: &[u8]) {
        let data = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
        if let Some(directory) = tiff_page(data, 0) {
            self.orientation = directory.orientation();
        }
    }

    fn read_jpeg(&mut self, data: &[u8]) {
        let mut profile: Vec<(u8, &[u8])> = Vec::new();
        let mut rest = data.get(2..).unwrap_or_default();
        while let [0xff, marker, tail @ ..] = rest {
            match marker {
                0xff => {
                    rest = &rest[1..];
                    continue;
                }
                // The picture starts, so no metadata follows.
                0xda | 0xd9 => break,
                0x01 | 0xd0..=0xd8 => {
                    rest = tail;
                    continue;
                }
                _ => {}
            }
            let &[high, low, ..] = tail else {
                break;
            };
            let length = usize::from(u16::from_be_bytes([high, low]));
            let Some(body) = tail.get(2..length) else {
                break;
            };
            if *marker == 0xe1 && body.starts_with(b"Exif\0\0") {
                self.read_exif(body);
            } else if *marker == 0xe2
                && let Some([number, _, part @ ..]) = body.strip_prefix(b"ICC_PROFILE\0")
            {
                profile.push((*number, part));
            }
            rest = &tail[length..];
        }
        profile.sort_by_key(|(number, _)| *number);
        let profile: Vec<u8> = profile
            .into_iter()
            .flat_map(|(_, part)| part.to_vec())
            .collect();
        self.icc = Some(profile).filter(|profile| !profile.is_empty());
    }

    /// Reads the chunks of a PNG or WebP file. `after` is the size of the checksum behind each.
    fn read_chunks(&mut self, mut rest: &[u8], size: fn([u8; 4]) -> u32, after: usize) {
        let is_png = after > 0;
        while let Some((header, body)) = rest.split_first_chunk::<8>() {
            let [a, b, c, d, e, f, g, h] = *header;
            let (length, name) = if is_png {
                (size([a, b, c, d]), [e, f, g, h])
            } else {
                (size([e, f, g, h]), [a, b, c, d])
            };
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            let Some(chunk) = body.get(..length) else {
                break;
            };
            match &name {
                b"IDAT" | b"IEND" => break,
                b"eXIf" | b"EXIF" => self.read_exif(chunk),
                b"ICCP" => self.icc = Some(chunk.to_vec()),
                b"iCCP" => {
                    // A name, a zero, the compression method, then the compressed profile.
                    let start = chunk.iter().position(|&byte| byte == 0);
                    let packed = start.and_then(|start| chunk.get(start + 2..));
                    self.icc = packed
                        .map(|packed| {
                            let filter = Filter::Flate(Predictor::default());
                            rupdf_codec::decode(packed, &filter, MAX_PROFILE).data
                        })
                        .filter(|profile| !profile.is_empty());
                }
                _ => {}
            }
            let padding = if is_png { 0 } else { length % 2 };
            rest = body.get(length + padding + after..).unwrap_or_default();
        }
    }
}

/// One directory of a classic TIFF file, or of EXIF data, which has the same form.
#[derive(Clone, Copy)]
struct Directory<'a> {
    data: &'a [u8],
    is_big_endian: bool,
    /// Position of the first entry.
    start: usize,
    count: usize,
}

/// Finds the directory of a page; `None` for `BigTIFF` and for damaged files.
fn tiff_page(data: &[u8], page: usize) -> Option<Directory<'_>> {
    let is_big_endian = match data.get(..4)? {
        b"II\x2a\0" => false,
        b"MM\0\x2a" => true,
        _ => return None,
    };
    let mut directory = Directory {
        data,
        is_big_endian,
        start: 0,
        count: 0,
    };
    // Loops end, because `page` is below the number of pages that were counted before.
    let mut next = 4;
    for _ in 0..=page {
        let at = usize::try_from(directory.u32(next)?)
            .ok()
            .filter(|&at| at > 0)?;
        directory.count = usize::from(directory.u16(at)?);
        directory.start = at + 2;
        next = directory.start + directory.count * 12;
    }
    Some(directory)
}

impl<'a> Directory<'a> {
    fn u16(&self, at: usize) -> Option<u16> {
        let bytes = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.is_big_endian {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let bytes = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.is_big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    /// Finds the position of an entry.
    fn entry(&self, tag: u16) -> Option<usize> {
        (0..self.count)
            .map(|index| self.start + index * 12)
            .find(|&at| self.u16(at) == Some(tag))
    }

    /// Returns a value of one or two bytes, or the first of several.
    fn number(&self, tag: u16) -> Option<u32> {
        let at = self.entry(tag)?;
        match (self.u16(at + 2)?, self.u32(at + 4)?) {
            (3, 1 | 2) => self.u16(at + 8).map(u32::from),
            (3, _) => {
                let list = usize::try_from(self.u32(at + 8)?).ok()?;
                self.u16(list).map(u32::from)
            }
            (4, 1) => self.u32(at + 8),
            _ => None,
        }
    }

    fn orientation(&self) -> u8 {
        match self.number(274) {
            Some(value @ 1..=8) => value as u8,
            _ => 1,
        }
    }

    fn bytes(&self, tag: u16) -> Option<&'a [u8]> {
        let at = self.entry(tag)?;
        let length = usize::try_from(self.u32(at + 4)?).ok()?;
        let start = usize::try_from(self.u32(at + 8)?).ok()?;
        self.data
            .get(start..start.checked_add(length)?)
            .filter(|bytes| bytes.len() > 4)
    }

    /// Returns the pixels per inch.
    fn resolution(&self) -> Option<(f32, f32)> {
        let ratio = |tag| {
            let at = usize::try_from(self.u32(self.entry(tag)? + 8)?).ok()?;
            let ratio = self.u32(at)? as f32 / self.u32(at.checked_add(4)?)? as f32;
            Some(ratio).filter(|ratio| ratio.is_finite() && *ratio > 0.0)
        };
        let scale = match self.number(296).unwrap_or(2) {
            2 => 1.0,
            3 => 2.54,
            _ => return None,
        };
        Some((ratio(282)? * scale, ratio(283)? * scale))
    }
}

/// Returns what the decoded samples mean, or `None` for inks without a usable profile.
fn color_space(model: &SampleModel, profile: Option<&[u8]>) -> Option<ColorSpace> {
    let (device, components) = match model {
        SampleModel::Gray => (Some(ColorSpace::device_gray()), 1),
        SampleModel::Rgb | SampleModel::Indexed { .. } => (Some(ColorSpace::device_rgb()), 3),
        SampleModel::Cmyk => (Some(ColorSpace::device_cmyk()), 4),
        SampleModel::Lab => return Some(ColorSpace::lab(D50, [0.0; 3], LAB_RANGE)),
        other => (None, other.components()),
    };
    profile
        .and_then(|profile| ColorSpace::from_icc(profile, components).ok())
        .or(device)
}

/// Decodes one picture of an image file.
struct FileImage {
    data: Arc<[u8]>,
    format: ImageFormat,
    frame: usize,
    profile: Option<Arc<[u8]>>,
    /// The space that the image was announced with.
    space: ColorSpace,
    /// Whether other programs would show the file just as this one does.
    may_store: bool,
    diagnostics: Diagnostics,
}

impl ImageSource for FileImage {
    fn decode(
        &self,
        request: ImageRequest,
        cancel: &CancelToken,
    ) -> Result<Arc<Raster>, ImageSourceError> {
        cancel.check()?;
        let options = DecodeOptions {
            frame: self.frame,
            reduce: request.reduce,
            limit: request.limit,
            ..DecodeOptions::default()
        };
        let decoded = image::decode_image_checked(&self.data, &options)?;
        cancel.check()?;
        if let Some(error) = decoded.error {
            self.diagnostics.warn(format!("damaged image: {error}"));
        }
        let mut image = decoded.image;
        let own_profile = image.icc.take();
        let profile = self.profile.as_deref().or(own_profile.as_deref());
        let from = color_space(&image.model, profile)
            .ok_or(CodecError::Unsupported("inks without a color profile"))?;
        to_raster(&image, &from, &self.space, request.limit).map(Arc::new)
    }

    fn encoded(&self) -> Option<EncodedImage> {
        let kind = match self.format {
            // Programs disagree about which way around the inks of CMYK files are.
            ImageFormat::Jpeg if !self.space.is_cmyk() => EncodedKind::Jpeg,
            ImageFormat::Png => EncodedKind::Png,
            _ => return None,
        };
        self.may_store.then(|| EncodedImage {
            kind,
            data: Arc::clone(&self.data),
        })
    }
}

/// Converts decoded samples to the layout and the color space that consumers expect.
fn to_raster(
    image: &ImageData,
    from: &ColorSpace,
    to: &ColorSpace,
    limit: usize,
) -> Result<Raster, ImageSourceError> {
    let has_alpha = image.alpha != AlphaMode::None;
    let colors = from.components();
    let bytes = if image.bits_per_component == 16 { 2 } else { 1 };
    let pixels = (image.width as usize).saturating_mul(image.height as usize);
    let largest = colors.max(to.components()) + usize::from(has_alpha);
    if pixels.saturating_mul(largest * bytes) > limit {
        return Err(CodecError::LimitExceeded.into());
    }
    let converter = if from == to {
        None
    } else {
        let converter = Converter::new(from, to, ColorParams::default());
        Some(converter.map_err(|_| ImageSourceError::Invalid("color space"))?)
    };
    let extra = ExtraChannels {
        source: usize::from(has_alpha),
        destination: usize::from(has_alpha),
    };
    let length = pixels * (to.components() + extra.destination);
    let rows = (0..image.height).filter_map(|y| image.row(y));
    let samples = if bytes == 2 {
        let mut samples: Vec<u16> = rows
            .flat_map(|row| row.as_chunks::<2>().0)
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        if image.alpha == AlphaMode::Premultiplied {
            for pixel in samples.chunks_exact_mut(colors + 1) {
                divide_by_alpha(pixel, u32::from(u16::MAX));
            }
        }
        RasterSamples::Sixteen(match converter {
            Some(converter) => {
                let mut converted = vec![0; length];
                converter.convert_pixels_16(&samples, &mut converted, extra);
                converted
            }
            None => samples,
        })
    } else {
        let mut samples = Vec::with_capacity(pixels * (colors + extra.source));
        for row in rows {
            expand(image, row, &mut samples);
        }
        if image.alpha == AlphaMode::Premultiplied {
            for pixel in samples.chunks_exact_mut(colors + 1) {
                divide_by_alpha(pixel, u32::from(u8::MAX));
            }
        }
        RasterSamples::Eight(match converter {
            Some(converter) => {
                let mut converted = vec![0; length];
                converter.convert_pixels_8(&samples, &mut converted, extra);
                converted
            }
            None => samples,
        })
    };
    Ok(Raster {
        width: image.width,
        height: image.height,
        components: u8::try_from(to.components())
            .map_err(|_| ImageSourceError::Invalid("too many color components"))?,
        has_alpha,
        samples,
    })
}

/// Adds one row as 8-bit samples, looking up palette colors.
fn expand(image: &ImageData, row: &[u8], out: &mut Vec<u8>) {
    match &image.model {
        SampleModel::Indexed { palette } => {
            for pixel in row.chunks_exact(image.samples_per_pixel()) {
                let (index, alpha) = pixel.split_at(1);
                let entry = usize::from(index[0]) * 3;
                out.extend_from_slice(palette.get(entry..entry + 3).unwrap_or(&[0; 3]));
                out.extend_from_slice(alpha);
            }
        }
        _ if image.bits_per_component == 1 => {
            out.extend((0..image.width as usize).map(|x| {
                let byte = row.get(x / 8).copied().unwrap_or(0);
                if byte & (0x80 >> (x % 8)) == 0 {
                    0
                } else {
                    255
                }
            }));
        }
        _ => out.extend_from_slice(row),
    }
}

/// Undoes the multiplication by the last sample.
fn divide_by_alpha<S: Copy + Into<u32> + TryFrom<u32>>(pixel: &mut [S], most: u32) {
    let Some((alpha, colors)) = pixel.split_last_mut() else {
        return;
    };
    let alpha: u32 = (*alpha).into();
    if alpha == 0 || alpha == most {
        return;
    }
    for color in colors {
        let value: u32 = (*color).into();
        let straight = ((value * most + alpha / 2) / alpha).min(most);
        if let Ok(straight) = S::try_from(straight) {
            *color = straight;
        }
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Picture>();
    assert_send_sync::<FileImage>();
};

#[cfg(test)]
mod tests {
    use rupdf_core::Point;

    use super::*;

    fn decode(picture: &Picture) -> Arc<Raster> {
        let request = ImageRequest {
            reduce: 0,
            limit: 1 << 20,
        };
        picture
            .image
            .decode(request, &CancelToken::new())
            .expect("a valid image")
    }

    #[test]
    fn pages_of_a_file_differ_in_size_and_color() {
        let file: Arc<[u8]> =
            Arc::from(&b"P5 2 1 255\n\x10\x20P6 1 2 255\n\x01\x02\x03\x04\x05\x06"[..]);
        let first = Picture::load(Arc::clone(&file), 0, None, &Diagnostics::new()).expect("page 1");
        assert_eq!((first.frames(), first.size()), (2, (2.0, 1.0)));
        assert_eq!(
            decode(&first).samples,
            RasterSamples::Eight(vec![0x10, 0x20])
        );
        let second =
            Picture::load(Arc::clone(&file), 1, None, &Diagnostics::new()).expect("page 2");
        assert_eq!(second.size(), (1.0, 2.0));
        assert_eq!(decode(&second).components, 3);
        assert!(Picture::load(file, 2, None, &Diagnostics::new()).is_err());
    }

    #[test]
    fn bits_become_bytes() {
        let file: Arc<[u8]> = Arc::from(&b"P4 3 1\n\xa0"[..]);
        let picture = Picture::load(file, 0, None, &Diagnostics::new()).expect("a bitmap");
        assert_eq!(
            decode(&picture).samples,
            RasterSamples::Eight(vec![0, 255, 0])
        );
        assert_eq!(picture.dpi(), (96.0, 96.0));
    }

    #[test]
    fn orientation_turns_corners_to_their_place() {
        // Where the top left corner of the stored image ends up, with y pointing up.
        let corners = [
            (1, (0.0, 1.0)),
            (2, (1.0, 1.0)),
            (3, (1.0, 0.0)),
            (4, (0.0, 0.0)),
            (5, (0.0, 1.0)),
            (6, (1.0, 1.0)),
            (7, (1.0, 0.0)),
            (8, (0.0, 0.0)),
        ];
        for (orientation, (x, y)) in corners {
            let corner = upright(orientation).transform_point(Point::new(0.0, 1.0));
            assert_eq!(corner, Point::new(x, y), "orientation {orientation}");
        }
    }

    #[test]
    fn exif_and_profiles_are_found_in_jpeg_markers() {
        let mut data = b"\xff\xd8\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01".to_vec();
        data.extend(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
        data.extend(b"\xff\xe2\x00\x14ICC_PROFILE\0\x01\x01abcd\xff\xda");
        let extras = Extras::read(&data, ImageFormat::Jpeg, 0);
        assert_eq!(extras.orientation, 6);
        assert_eq!(extras.icc.as_deref(), Some(&b"abcd"[..]));
    }

    #[test]
    fn premultiplied_colors_are_restored() {
        let mut pixel = [64_u8, 128, 0, 128];
        divide_by_alpha(&mut pixel, 255);
        assert_eq!(pixel, [128, 255, 0, 128]);
    }
}
