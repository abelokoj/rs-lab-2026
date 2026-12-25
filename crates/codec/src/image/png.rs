//! PNG decoder on top of the `png` crate.

use std::io::Cursor;
use std::sync::Arc;

use ::png::{BitDepth, ColorType, Decoder, DecodingError, Info, Limits, Reader, Unit};

use super::bytes::{samples, scale_to_8};
use super::exif::Exif;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, checked_size, only_frame,
};
use crate::CodecError;

const METERS_PER_INCH: f32 = 0.0254;

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let reader = open(data, Limits::default().bytes)?;
    let info = reader.info();
    let (bits_per_component, model, _) = layout(info);
    Ok(ImageInfo {
        format: ImageFormat::Png,
        width: info.width,
        height: info.height,
        // An animation counts as its still image.
        frames: 1,
        bits_per_component,
        model,
        dpi: dpi(info),
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    only_frame(options)?;
    let mut reader = open(data, options.limit)?;
    let info = reader.info().clone();
    let (bits, model, alpha) = layout(&info);
    let mut image = ImageData::new(info.width, info.height, bits, model, alpha, options.limit)?;

    let raw_stride = reader
        .output_line_size(info.width)
        .ok_or(CodecError::LimitExceeded)?;
    let same_layout =
        raw_stride == image.stride && info.trns.is_none() && u8_depth(info.bit_depth) == bits;
    let result = if same_layout {
        reader.next_frame(&mut image.data)
    } else {
        let mut raw = vec![0; checked_size(raw_stride, info.height, options.limit)?];
        let result = reader.next_frame(&mut raw);
        for (from, to) in raw
            .chunks_exact(raw_stride)
            .zip(image.data.chunks_exact_mut(image.stride))
        {
            convert_row(&info, from, to);
        }
        result
    };
    let error = match result {
        Ok(_) => None,
        // Rows before the damage are in place. An image with none of them is not worth showing.
        Err(damage) if image.data.iter().all(|&byte| byte == 0) => return Err(reason(&damage)),
        Err(damage) => Some(reason(&damage)),
    };
    image.icc = info.icc_profile.as_ref().map(|icc| icc.to_vec());
    image.dpi = dpi(&info);
    if let Some(exif) = &info.exif_metadata {
        Exif::parse(exif).apply(&mut image);
    }
    Ok(DecodedImage { image, error })
}

fn open(data: &[u8], limit: usize) -> Result<Reader<Cursor<&[u8]>>, CodecError> {
    let mut decoder = Decoder::new_with_limits(Cursor::new(data), Limits { bytes: limit });
    decoder.ignore_checksums(true);
    decoder.set_ignore_text_chunk(true);
    decoder.read_info().map_err(|error| reason(&error))
}

fn reason(error: &DecodingError) -> CodecError {
    match error {
        DecodingError::LimitsExceeded => CodecError::LimitExceeded,
        _ => CodecError::Corrupt("PNG data"),
    }
}

fn u8_depth(depth: BitDepth) -> u8 {
    match depth {
        BitDepth::One => 1,
        BitDepth::Two => 2,
        BitDepth::Four => 4,
        BitDepth::Eight => 8,
        BitDepth::Sixteen => 16,
    }
}

fn dpi(info: &Info<'_>) -> Option<(f32, f32)> {
    let size = info.pixel_dims?;
    (size.unit == Unit::Meter && size.xppu > 0 && size.yppu > 0).then_some((
        size.xppu as f32 * METERS_PER_INCH,
        size.yppu as f32 * METERS_PER_INCH,
    ))
}

/// Depth, colors and alpha of the decoded image.
fn layout(info: &Info<'_>) -> (u8, SampleModel, AlphaMode) {
    let depth = u8_depth(info.bit_depth);
    let keyed = if info.trns.is_some() {
        AlphaMode::Straight
    } else {
        AlphaMode::None
    };
    match info.color_type {
        ColorType::Grayscale if depth == 1 && info.trns.is_none() => {
            (1, SampleModel::Gray, AlphaMode::None)
        }
        ColorType::Grayscale => (depth.max(8), SampleModel::Gray, keyed),
        ColorType::GrayscaleAlpha => (depth, SampleModel::Gray, AlphaMode::Straight),
        ColorType::Rgb => (depth, SampleModel::Rgb, keyed),
        ColorType::Rgba => (depth, SampleModel::Rgb, AlphaMode::Straight),
        ColorType::Indexed if info.trns.is_some() => (8, SampleModel::Rgb, AlphaMode::Straight),
        ColorType::Indexed => {
            let palette = Arc::from(info.palette.as_deref().unwrap_or_default());
            (8, SampleModel::Indexed { palette }, AlphaMode::None)
        }
    }
}

/// Unpacks palette indices and small gray samples, and applies `tRNS`.
fn convert_row(info: &Info<'_>, from: &[u8], to: &mut [u8]) {
    let depth = u32::from(u8_depth(info.bit_depth));
    let trns = info.trns.as_deref();
    match (info.color_type, trns) {
        (ColorType::Indexed, Some(trns)) => {
            let palette = info.palette.as_deref().unwrap_or_default();
            for (pixel, index) in to
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(samples(from, depth))
            {
                let index = index as usize;
                if let Some(rgb) = palette.get(index * 3..index * 3 + 3) {
                    pixel[..3].copy_from_slice(rgb);
                }
                // The table may leave out opaque entries at its end.
                pixel[3] = trns.get(index).copied().unwrap_or(255);
            }
        }
        (ColorType::Indexed, None) => {
            for (sample, index) in to.iter_mut().zip(samples(from, depth)) {
                *sample = index as u8;
            }
        }
        (_, None) => {
            for (sample, value) in to.iter_mut().zip(samples(from, depth)) {
                *sample = scale_to_8(value, depth);
            }
        }
        (color, Some(trns)) => {
            // The `png` crate narrows `tRNS` samples to 1 byte per channel below 16-bit depth.
            let colors = color.samples();
            let mut values = samples(from, depth);
            let bytes = if depth == 16 { 2 } else { 1 };
            for pixel in to.chunks_exact_mut((colors + 1) * bytes) {
                let mut is_key = trns.len() >= colors * bytes;
                let (color_out, alpha_out) = pixel.split_at_mut(colors * bytes);
                for (index, out) in color_out.chunks_exact_mut(bytes).enumerate() {
                    let value = values.next().unwrap_or(0);
                    let key = match trns.get(index * bytes..(index + 1) * bytes) {
                        Some(&[high, low]) => Some(u32::from(u16::from_be_bytes([high, low]))),
                        Some(&[low]) => Some(u32::from(low)),
                        _ => None,
                    };
                    is_key &= key == Some(value);
                    if let [high, low] = out {
                        [*high, *low] = (value as u16).to_be_bytes();
                    } else {
                        out[0] = scale_to_8(value, depth);
                    }
                }
                alpha_out.fill(if is_key { 0 } else { 255 });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{decode_image, encode};

    /// Encodes with the `png` crate, to reach layouts that this crate's encoder never writes.
    fn file(info: Info<'_>, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut writer = ::png::Encoder::with_info(&mut out, info)
            .unwrap()
            .write_header()
            .unwrap();
        writer.write_image_data(data).unwrap();
        writer.finish().unwrap();
        out
    }

    #[test]
    fn a_palette_with_transparency_becomes_rgba() {
        let mut info = Info::with_size(3, 1);
        info.color_type = ColorType::Indexed;
        info.bit_depth = BitDepth::Two;
        info.palette = Some((&[1, 2, 3, 4, 5, 6, 7, 8, 9][..]).into());
        let plain = decode_image(
            &file(info.clone(), &[0b0001_1000]),
            &DecodeOptions::default(),
        );
        let plain = plain.unwrap();
        assert_eq!(plain.data, [0, 1, 2]);
        assert!(matches!(plain.model, SampleModel::Indexed { .. }));

        info.trns = Some((&[0, 128][..]).into());
        let image = decode_image(&file(info, &[0b0001_1000]), &DecodeOptions::default()).unwrap();
        assert_eq!(image.data, [1, 2, 3, 0, 4, 5, 6, 128, 7, 8, 9, 255]);
        assert_eq!(image.alpha, AlphaMode::Straight);
    }

    #[test]
    fn one_gray_level_can_be_transparent() {
        let mut info = Info::with_size(2, 1);
        info.color_type = ColorType::Grayscale;
        info.bit_depth = BitDepth::Four;
        info.trns = Some((&[0, 5][..]).into());
        let image = decode_image(&file(info, &[0x5f]), &DecodeOptions::default()).unwrap();
        assert_eq!(image.data, [85, 0, 255, 255]);
    }

    #[test]
    fn a_truncated_file_keeps_its_first_rows() {
        let mut image =
            ImageData::new(64, 64, 8, SampleModel::Rgb, AlphaMode::None, 1 << 20).unwrap();
        let mut value = 7_u32;
        for sample in &mut image.data {
            value = value.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *sample = (value >> 16) as u8 | 1;
        }
        let file = encode::png(&image).unwrap();
        let cut = decode(&file[..file.len() / 2], &DecodeOptions::default()).unwrap();
        assert!(cut.error.is_some());
        assert_eq!(cut.image.data[..image.stride], image.data[..image.stride]);
        for end in 0..100 {
            let _ = decode(&file[..end], &DecodeOptions::default());
        }
    }
}
