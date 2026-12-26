//! JPEG decoder.
//!
//! `zune-jpeg` does the entropy decoding and the transform for 8-bit images, and [`dct12`]
//! handles 12-bit Extended Sequential DCT (`SOF1`) frames. This file finds out what the samples
//! mean, because that depends on markers and on settings outside the file, and puts metadata
//! together.

mod dct12;

use std::borrow::Cow;

use zune_jpeg::JpegDecoder;
use zune_jpeg::errors::DecodeErrors;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::{DecoderOptions, JpegScale};

use super::bytes::Endian;
use super::exif::Exif;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, only_frame, shrink,
};
use crate::CodecError;

/// When to convert from `YCbCr` or YCCK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Transform {
    /// As the Adobe marker says, else as `DecodeOptions` says, else by number of components.
    FromFile,
    Always,
    Never,
}

/// How a CMYK file with an Adobe marker stores ink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Inks {
    /// 255 is no ink, as Photoshop writes. The result is inverted.
    AdobeInverted,
    /// The result holds the samples as they are.
    AsStored,
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let markers = Markers::read(data)?;
    Ok(ImageInfo {
        format: ImageFormat::Jpeg,
        width: u32::from(markers.width),
        height: u32::from(markers.height),
        frames: 1,
        bits_per_component: if markers.precision > 8 { 16 } else { 8 },
        model: markers.model()?,
        dpi: markers.dpi.or(markers.exif.dpi),
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    only_frame(options)?;
    decode_as(data, options, Transform::FromFile, Inks::AdobeInverted)
}

pub(super) fn decode_as(
    data: &[u8],
    options: &DecodeOptions,
    transform: Transform,
    inks: Inks,
) -> Outcome {
    let markers = Markers::read(data)?;
    let model = markers.model()?;
    let convert = match transform {
        Transform::FromFile => markers.is_transformed(options.color_transform),
        Transform::Always => markers.components.len() >= 3,
        Transform::Never => false,
    };
    if markers.precision == 12 && !markers.lossless {
        return dct12::decode_12bit(data, &markers, model, convert, inks, options);
    }
    if markers.precision != 8 {
        return Err(CodecError::Unsupported(
            "JPEG samples that are not 8 or 12 bits",
        ));
    }
    // A height of 0 means that it comes after the first scan. Putting it where it belongs lets
    // every kind of JPEG be decoded.
    let mut data = Cow::Borrowed(data);
    if let Some(at) = markers.late_height_at {
        data.to_mut()[at..at + 2].copy_from_slice(&markers.height.to_be_bytes());
    }

    let base = DecoderOptions::default()
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        .set_strict_mode(false);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data.as_ref()), base);
    decoder.decode_headers().map_err(|error| reason(&error))?;
    let native = decoder
        .input_colorspace()
        .ok_or(CodecError::Corrupt("JPEG header"))?;
    // Asking for the colors that the file has gives unconverted samples.
    let (output, convert_here) = match native {
        ColorSpace::YCbCr if convert => (ColorSpace::RGB, false),
        ColorSpace::YCCK if convert => (ColorSpace::CMYK, false),
        ColorSpace::MultiBand(_) => (ColorSpace::LumaA, false),
        _ => (native, convert),
    };
    let samples = markers.components.len();
    if output.num_components() != samples {
        return Err(CodecError::Unsupported("JPEG components"));
    }

    let full = usize::from(markers.width) * usize::from(markers.height);
    // The decoder keeps two bytes per coefficient for the whole image in these files.
    if decoder.buffers_all_coefficients() == Some(true)
        && full.saturating_mul(samples) > options.limit
    {
        return Err(CodecError::LimitExceeded);
    }
    let (scale, scaled) = match options.reduce {
        _ if markers.lossless => (None, 0),
        0 => (None, 0),
        1 => (Some(JpegScale::Half), 1),
        2 => (Some(JpegScale::Quarter), 2),
        _ => (Some(JpegScale::Eighth), 3),
    };
    decoder.set_options(base.jpeg_set_out_colorspace(output).jpeg_set_scale(scale));
    let (width, height) = decoder
        .output_dimensions()
        .ok_or(CodecError::Corrupt("JPEG size"))?;
    let side = |side: usize| u32::try_from(side).map_err(|_| CodecError::LimitExceeded);
    let mut image = ImageData::new(
        side(width)?,
        side(height)?,
        8,
        model,
        AlphaMode::None,
        options.limit,
    )?;
    if decoder.output_buffer_size() != Some(image.data.len()) {
        return Err(CodecError::Corrupt("JPEG size"));
    }
    let mut error = None;
    if let Err(damage) = decoder.decode_into(&mut image.data) {
        let rows = decoder.decoded_output_bytes().unwrap_or(0)
            + decoder.decoded_preview_output_bytes().unwrap_or(0);
        if rows == 0 {
            return Err(reason(&damage));
        }
        error = Some(reason(&damage));
    } else if !markers.has_end {
        error = Some(CodecError::Corrupt("JPEG ends too soon"));
    }

    if convert_here {
        convert_ycc(&mut image.data, samples);
    }
    if samples == 4 && inks == Inks::AdobeInverted && markers.adobe.is_some() {
        for sample in &mut image.data {
            *sample = !*sample;
        }
    }
    let mut image = shrink(image, options.reduce - scaled)?;
    // Shrinking divides the resolution, which is why it is set for the final size here.
    let divisor = 2.0_f32.powi(i32::from(options.reduce.min(15)));
    image.dpi = markers.dpi;
    markers.exif.apply(&mut image);
    image.dpi = image.dpi.map(|(x, y)| (x / divisor, y / divisor));
    image.icc = markers.profile();
    Ok(DecodedImage { image, error })
}

/// The closest [`CodecError`] for a decoder error.
fn reason(error: &DecodeErrors) -> CodecError {
    match error {
        DecodeErrors::Unsupported(_) => CodecError::Unsupported("kind of JPEG"),
        DecodeErrors::LargeDimensions(_) => CodecError::LimitExceeded,
        _ => CodecError::Corrupt("JPEG data"),
    }
}

/// Converts `YCbCr` to RGB, or YCCK to CMYK, in place.
fn convert_ycc(data: &mut [u8], samples: usize) {
    for pixel in data.chunks_exact_mut(samples) {
        let [y, cb, cr] = [pixel[0], pixel[1], pixel[2]].map(i32::from);
        let (cb, cr) = (cb - 128, cr - 128);
        // BT.601 factors with 16 fraction bits.
        let y = (y << 16) + (1 << 15);
        let rgb = [
            y + 91_881 * cr,
            y - 22_554 * cb - 46_802 * cr,
            y + 116_130 * cb,
        ];
        for (sample, value) in pixel.iter_mut().zip(rgb) {
            let value = (value >> 16).clamp(0, 255) as u8;
            // In YCCK, the first three values stand for the complements of the inks.
            *sample = if samples == 4 { 255 - value } else { value };
        }
    }
}

/// What the markers before the first scan say.
#[derive(Debug, Clone, Default)]
struct Markers<'a> {
    width: u16,
    height: u16,
    /// Where the height is missing in the frame header, if it came later.
    late_height_at: Option<usize>,
    precision: u8,
    lossless: bool,
    /// Identifiers of the components.
    components: Vec<u8>,
    /// The transform that the Adobe marker names.
    adobe: Option<u8>,
    dpi: Option<(f32, f32)>,
    exif: Exif,
    /// Number and data of each piece of the ICC profile.
    profile: Vec<(u8, &'a [u8])>,
    has_end: bool,
}

impl<'a> Markers<'a> {
    fn read(data: &'a [u8]) -> Result<Self, CodecError> {
        let mut markers = Self::default();
        let mut at = 2;
        let mut scan_at = data.len();
        let mut height_at = 0;
        while let Some(skipped) = data
            .get(at..)
            .and_then(|rest| rest.iter().position(|&byte| byte == 0xff))
        {
            at += skipped;
            // Any number of fill bytes may come before a marker.
            while data.get(at) == Some(&0xff) {
                at += 1;
            }
            let Some(&marker) = data.get(at) else { break };
            at += 1;
            if matches!(marker, 0x00 | 0x01 | 0xd0..=0xd8) {
                continue;
            }
            if matches!(marker, 0xd9 | 0xda) {
                scan_at = at;
                break;
            }
            let Some(size) = Endian::Big.u16(data, at) else {
                break;
            };
            let end = (at + usize::from(size).max(2)).min(data.len());
            let body = data.get(at + 2..end).unwrap_or_default();
            match marker {
                // Start of frame. C4, C8 and CC are other markers.
                0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                    height_at = at + 3;
                    markers.frame(marker, body);
                }
                0xe0 => markers.jfif(body),
                0xe1 if body.starts_with(b"Exif\0\0") => markers.exif = Exif::parse(body),
                0xe2 => {
                    if let Some([number, _count, piece @ ..]) = body.strip_prefix(b"ICC_PROFILE\0")
                    {
                        markers.profile.push((*number, piece));
                    }
                }
                0xee if body.starts_with(b"Adobe") => {
                    markers.adobe = body.get(11).copied().or(markers.adobe);
                }
                _ => {}
            }
            at = end;
        }
        let scans = data.get(scan_at..).unwrap_or_default();
        markers.has_end = scans.windows(2).any(|pair| pair == [0xff, 0xd9]);
        if markers.height == 0 && height_at > 0 {
            // DNL, the "define number of lines" marker.
            if let Some(found) = scans
                .windows(6)
                .find(|bytes| bytes.starts_with(&[0xff, 0xdc, 0, 4]))
            {
                markers.height = u16::from_be_bytes([found[4], found[5]]);
                markers.late_height_at = Some(height_at);
            }
        }
        if markers.width == 0 || markers.height == 0 {
            return Err(CodecError::Corrupt("JPEG has no size"));
        }
        Ok(markers)
    }

    fn frame(&mut self, marker: u8, body: &[u8]) {
        let [precision, h1, h0, w1, w0, count, components @ ..] = body else {
            return;
        };
        self.lossless = matches!(marker, 0xc3 | 0xc7 | 0xcb | 0xcf);
        self.precision = *precision;
        self.height = u16::from_be_bytes([*h1, *h0]);
        self.width = u16::from_be_bytes([*w1, *w0]);
        self.components = components
            .as_chunks::<3>()
            .0
            .iter()
            .take(usize::from(*count))
            .map(|component| component[0])
            .collect();
    }

    fn jfif(&mut self, body: &[u8]) {
        let Some([_, _, unit, x1, x0, y1, y0, ..]) = body.strip_prefix(b"JFIF\0") else {
            return;
        };
        let scale = match unit {
            1 => 1.0,
            2 => 2.54,
            // Only the shape of the pixels is known.
            _ => return,
        };
        let x = u16::from_be_bytes([*x1, *x0]);
        let y = u16::from_be_bytes([*y1, *y0]);
        if x > 0 && y > 0 {
            self.dpi = Some((f32::from(x) * scale, f32::from(y) * scale));
        }
    }

    fn model(&self) -> Result<SampleModel, CodecError> {
        match self.components.len() {
            1 => Ok(SampleModel::Gray),
            2 => Ok(SampleModel::Other(2)),
            3 => Ok(SampleModel::Rgb),
            4 => Ok(SampleModel::Cmyk),
            _ => Err(CodecError::Unsupported("number of JPEG components")),
        }
    }

    /// Whether the samples are `YCbCr` or YCCK. `setting` counts if there is no Adobe marker.
    fn is_transformed(&self, setting: Option<bool>) -> bool {
        match (self.components.len(), self.adobe) {
            (3 | 4, Some(transform)) => transform != 0,
            (3, None) => setting.unwrap_or(self.components != *b"RGB"),
            (4, None) => setting.unwrap_or(false),
            _ => false,
        }
    }

    /// The ICC profile, put together from its pieces.
    fn profile(&self) -> Option<Vec<u8>> {
        let mut pieces = self.profile.clone();
        pieces.sort_by_key(|&(number, _)| number);
        pieces.dedup_by_key(|&mut (number, _)| number);
        let profile: Vec<u8> = pieces
            .into_iter()
            .flat_map(|(_, piece)| piece)
            .copied()
            .collect();
        (!profile.is_empty()).then_some(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::decode_image;
    use crate::image::encode;

    fn picture(model: SampleModel, pixel: &[u8]) -> ImageData {
        let mut image = ImageData::new(32, 24, 8, model, AlphaMode::None, 1 << 20).unwrap();
        for out in image.data.chunks_exact_mut(pixel.len()) {
            out.copy_from_slice(pixel);
        }
        image
    }

    fn close(image: &ImageData, pixel: &[u8]) {
        for found in image.data.chunks_exact(pixel.len()) {
            for (a, b) in found.iter().zip(pixel) {
                assert!(a.abs_diff(*b) <= 4, "{found:?} is not close to {pixel:?}");
            }
        }
    }

    /// Puts a marker segment right after the start of a file.
    fn insert(file: &[u8], marker: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8, 0xff, marker];
        out.extend((body.len() as u16 + 2).to_be_bytes());
        out.extend(body);
        out.extend(&file[2..]);
        out
    }

    #[test]
    fn colors_survive_a_round_trip() {
        let options = DecodeOptions::default();
        for (model, pixel) in [
            (SampleModel::Gray, &[90_u8][..]),
            (SampleModel::Rgb, &[200, 30, 90]),
            (SampleModel::Cmyk, &[10, 200, 90, 30]),
        ] {
            let file = encode::jpeg(&picture(model.clone(), pixel), 95).unwrap();
            let image = decode_image(&file, &options).unwrap();
            assert_eq!((image.width, image.height), (32, 24));
            assert_eq!(image.model, model);
            close(&image, pixel);
        }
    }

    #[test]
    fn a_reduced_image_is_smaller() {
        let file = encode::jpeg(&picture(SampleModel::Rgb, &[200, 30, 90]), 95).unwrap();
        for reduce in 1..=5 {
            let options = DecodeOptions {
                reduce,
                ..DecodeOptions::default()
            };
            let image = decode(&file, &options).unwrap().image;
            assert_eq!(image.width, 32_u32.div_ceil(1 << reduce));
            assert_eq!(image.height, 24_u32.div_ceil(1 << reduce));
            close(&image, &[200, 30, 90]);
        }
    }

    #[test]
    fn the_adobe_marker_wins_over_the_setting() {
        let file = encode::jpeg(&picture(SampleModel::Rgb, &[200, 30, 90]), 95).unwrap();
        let options = DecodeOptions {
            color_transform: Some(false),
            ..DecodeOptions::default()
        };
        let raw = decode(&file, &options).unwrap().image;
        assert!(raw.data[0].abs_diff(200) > 20, "samples were converted");
        let marked = insert(&file, 0xee, b"Adobe\0\x64\0\0\0\0\x01");
        close(&decode(&marked, &options).unwrap().image, &[200, 30, 90]);
    }

    #[test]
    fn inks_can_be_kept_as_stored() {
        let file = encode::jpeg(&picture(SampleModel::Cmyk, &[10, 200, 90, 30]), 95).unwrap();
        let options = DecodeOptions::default();
        let stored = decode_as(&file, &options, Transform::FromFile, Inks::AsStored).unwrap();
        close(&stored.image, &[245, 55, 165, 225]);
    }

    #[test]
    fn metadata_is_found() {
        let file = encode::jpeg(&picture(SampleModel::Gray, &[1]), 50).unwrap();
        let mut file = insert(&file, 0xe1, &crate::image::exif::tests::sample());
        // The pieces are stored in the wrong order.
        file = insert(&file, 0xe2, b"ICC_PROFILE\0\x01\x02first ");
        file = insert(&file, 0xe2, b"ICC_PROFILE\0\x02\x02second");
        let image = decode_image(&file, &DecodeOptions::default()).unwrap();
        assert_eq!(image.orientation, 6);
        assert_eq!(image.icc.as_deref(), Some(&b"first second"[..]));
        assert_eq!(image.dpi, Some((72.0, 144.0)));
    }

    #[test]
    fn damaged_files_do_not_panic() {
        let file = encode::jpeg(&picture(SampleModel::Rgb, &[200, 30, 90]), 95).unwrap();
        for end in 0..file.len() {
            let _ = decode(&file[..end], &DecodeOptions::default());
        }
        let cut = decode(&file[..file.len() - 2], &DecodeOptions::default()).unwrap();
        assert!(cut.error.is_some());
        let small = DecodeOptions {
            limit: 100,
            ..DecodeOptions::default()
        };
        assert_eq!(decode(&file, &small).err(), Some(CodecError::LimitExceeded));
    }

    #[test]
    fn a_late_height_is_used() {
        let mut data = vec![0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 0, 0, 9, 1, 1, 0x11, 0];
        data.extend([0xff, 0xda, 0, 2, 1, 2, 0xff, 0xdc, 0, 4, 0, 7, 0xff, 0xd9]);
        let markers = Markers::read(&data).unwrap();
        assert_eq!((markers.width, markers.height), (9, 7));
        assert_eq!(markers.late_height_at, Some(7));
        assert!(markers.has_end);
    }

    /// Appends a big-endian marker segment (`0xFF`, `marker`, `u16` length, `body`).
    fn push_marker(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
        out.extend([0xff, marker]);
        out.extend((body.len() as u16 + 2).to_be_bytes());
        out.extend_from_slice(body);
    }

    #[derive(Default)]
    struct JpegBits {
        bytes: Vec<u8>,
        buf: u32,
        count: u8,
    }

    impl JpegBits {
        fn put(&mut self, bits: u32, len: u8) {
            for shift in (0..len).rev() {
                self.buf = (self.buf << 1) | ((bits >> shift) & 1);
                self.count += 1;
                if self.count == 8 {
                    let b = self.buf as u8;
                    self.bytes.push(b);
                    if b == 0xff {
                        self.bytes.push(0x00);
                    }
                    self.buf = 0;
                    self.count = 0;
                }
            }
        }

        fn encode_diff(&mut self, category_bits: (u32, u8), diff: i32) {
            self.put(category_bits.0, category_bits.1);
            if diff != 0 {
                let mag = diff.unsigned_abs();
                let cat = (32 - mag.leading_zeros()) as u8;
                let code = if diff > 0 {
                    mag
                } else {
                    mag ^ ((1_u32 << cat) - 1)
                };
                self.put(code, cat);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.count > 0 {
                let pad = 8 - self.count;
                self.put((1_u32 << pad) - 1, pad);
            }
            self.bytes
        }
    }

    /// Builds a minimal 12-bit Extended Sequential (`SOF1`) JPEG with 16-bit quantization (`Pq=1`),
    /// 4:2:0 `YCbCr` subsampling (`Y` 2x2 blocks per 16x16 MCU, `Cb` and `Cr` 1x1), and DC+AC
    /// Huffman tables supporting categories `0..=15`.
    fn sample_12bit_sof1_ycbcr(y_blocks_12: [u16; 4], cb_12: u16, cr_12: u16) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8];

        // 16-bit DQT (`Pq = 1`, `Tq = 0`), every step = 1.
        let mut dqt = vec![0x10];
        for _ in 0..64 {
            dqt.extend(1_u16.to_be_bytes());
        }
        push_marker(&mut out, 0xdb, &dqt);

        // SOF1 (`0xFFC1`): precision = 12, 16x16, 3 components (Y 2x2, Cb 1x1, Cr 1x1).
        push_marker(
            &mut out,
            0xc1,
            &[
                12, 0, 16, 0, 16, 3, // P=12, H=16, W=16, Nf=3
                1, 0x22, 0, // Y: 2x2, Tq=0
                2, 0x11, 0, // Cb: 1x1, Tq=0
                3, 0x11, 0, // Cr: 1x1, Tq=0
            ],
        );

        // DC table 0: 15 symbols (`0..=14`) of length 4 (`0000..1110`) and 1 symbol (`15`) of length 5 (`11110`).
        let mut dc_dht = vec![0x00];
        let mut dc_counts = [0_u8; 16];
        dc_counts[3] = 15;
        dc_counts[4] = 1;
        dc_dht.extend_from_slice(&dc_counts);
        dc_dht.extend(0_u8..=15);
        push_marker(&mut out, 0xc4, &dc_dht);

        // AC table 0: symbol 0x00 (EOB) at length 1 (`0`), symbol 0x0C (run=0, cat=12) at length 2 (`10`).
        let mut ac_dht = vec![0x10];
        let mut ac_counts = [0_u8; 16];
        ac_counts[0] = 1;
        ac_counts[1] = 1;
        ac_dht.extend_from_slice(&ac_counts);
        ac_dht.extend([0x00, 0x0c]);
        push_marker(&mut out, 0xc4, &ac_dht);

        // SOS: 3 interleaved components using DC=0, AC=0.
        push_marker(&mut out, 0xda, &[3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);

        let dc_code = |diff: i32| -> (u32, u8) {
            let cat = if diff == 0 {
                0
            } else {
                (32 - diff.unsigned_abs().leading_zeros()) as u8
            };
            if cat < 15 {
                (u32::from(cat), 4)
            } else {
                (0b11110, 5)
            }
        };

        let mut bits = JpegBits::default();
        // Encode 4 Y blocks in 16x16 MCU (`DC = 8 * (y_12 - 2048)`, testing category > 12 too!).
        let mut prev_y_dc = 0_i32;
        for y12 in y_blocks_12 {
            let dc = (i32::from(y12) - 2048) * 8;
            let diff = dc - prev_y_dc;
            prev_y_dc = dc;
            bits.encode_diff(dc_code(diff), diff);
            bits.put(0, 1); // EOB
        }
        // Cb block (`DC = 8 * (cb_12 - 2048)`).
        let cb_dc = (i32::from(cb_12) - 2048) * 8;
        bits.encode_diff(dc_code(cb_dc), cb_dc);
        bits.put(0, 1); // EOB
        // Cr block (`DC = 8 * (cr_12 - 2048)`).
        let cr_dc = (i32::from(cr_12) - 2048) * 8;
        bits.encode_diff(dc_code(cr_dc), cr_dc);
        bits.put(0, 1); // EOB

        out.extend(bits.finish());
        out.extend([0xff, 0xd9]);
        out
    }

    #[test]
    fn twelve_bit_sof1_jpeg_decodes_to_sixteen_bit_samples() {
        // Quadrant 0: black (Y=0), Quadrant 1: mid-gray (Y=2048), Quadrant 2: bright (Y=4095),
        // Quadrant 3: warm tint when chroma is non-neutral; first test neutral chroma (Cb=Cr=2048).
        let neutral = sample_12bit_sof1_ycbcr([0, 2048, 3072, 4095], 2048, 2048);
        let meta = info(&neutral).expect("12-bit info");
        assert_eq!(meta.bits_per_component, 16);
        assert_eq!(meta.model, SampleModel::Rgb);
        assert_eq!((meta.width, meta.height), (16, 16));

        let image = decode_image(&neutral, &DecodeOptions::default()).expect("12-bit decode");
        assert_eq!(image.bits_per_component, 16);
        assert_eq!(image.model, SampleModel::Rgb);
        let pixel_16 = |img: &ImageData, x: usize, y: usize| -> [u16; 3] {
            let at = y * img.stride + x * 6;
            [
                u16::from_be_bytes([img.data[at], img.data[at + 1]]),
                u16::from_be_bytes([img.data[at + 2], img.data[at + 3]]),
                u16::from_be_bytes([img.data[at + 4], img.data[at + 5]]),
            ]
        };
        assert_eq!(pixel_16(&image, 2, 2), [0, 0, 0]);
        let mid = pixel_16(&image, 12, 2);
        assert!(mid[0].abs_diff(32_776) <= 16 && mid[0] == mid[1] && mid[1] == mid[2]);
        assert_eq!(pixel_16(&image, 12, 12), [65_535, 65_535, 65_535]);

        // Non-neutral chroma: Y = 2048, Cb = 1548 (-500), Cr = 2548 (+500) -> R > G, R > B.
        let colored = sample_12bit_sof1_ycbcr([2048; 4], 1548, 2548);
        let rgb_img = decode_image(&colored, &DecodeOptions::default()).expect("12-bit color");
        let [r, g, b] = pixel_16(&rgb_img, 8, 8);
        let want_r = (((2048.0_f64 + 1.402 * 500.0).round() as u32) * 65_535 + 2047) / 4095;
        let want_g =
            (((2048.0_f64 + 0.344_136 * 500.0 - 0.714_136 * 500.0).round() as u32) * 65_535 + 2047)
                / 4095;
        let want_b = (((2048.0_f64 - 1.772 * 500.0).round() as u32) * 65_535 + 2047) / 4095;
        assert!(r.abs_diff(want_r as u16) <= 32, "r={r} want={want_r}");
        assert!(g.abs_diff(want_g as u16) <= 32, "g={g} want={want_g}");
        assert!(b.abs_diff(want_b as u16) <= 32, "b={b} want={want_b}");

        // Reduced decoding keeps 16-bit depth and shrinks dimensions.
        let small = decode_image(
            &colored,
            &DecodeOptions {
                reduce: 1,
                ..DecodeOptions::default()
            },
        )
        .expect("reduced 12-bit");
        assert_eq!(
            (small.width, small.height, small.bits_per_component),
            (8, 8, 16)
        );
    }
}
