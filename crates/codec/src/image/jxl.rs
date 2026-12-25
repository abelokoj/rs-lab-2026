//! JPEG XL decoder on top of the `jxl-oxide` crate.

use jxl_oxide::image::ExtraChannelInfo;
use jxl_oxide::{AllocTracker, AuxBoxData, InitializeResult, JxlImage, JxlThreadPool, PixelFormat};

use super::exif::Exif;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome, SampleModel,
};
use crate::CodecError;

const DAMAGED: CodecError = CodecError::Corrupt("JPEG XL data");

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let (reader, _) = open(data, DecodeOptions::default().limit)?;
    let (bits_per_component, model, _) = layout(&reader);
    Ok(ImageInfo {
        format: ImageFormat::JpegXl,
        width: reader.width(),
        height: reader.height(),
        frames: reader.num_loaded_keyframes().max(1),
        bits_per_component,
        model,
        dpi: exif(&reader).dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let (mut reader, damage) = open(data, options.limit)?;
    let (bits, model, alpha) = layout(&reader);
    let mut image = ImageData::new(
        reader.width(),
        reader.height(),
        bits,
        model,
        alpha,
        options.limit,
    )?;
    let loaded = reader.num_loaded_keyframes();
    let (frame, error) = if options.frame < loaded {
        let frame = reader.render_frame(options.frame).map_err(|_| DAMAGED)?;
        (frame, None)
    } else if options.frame == loaded && !reader.is_loading_done() {
        // The file ends inside this frame. What is there may still show the whole picture,
        // with less detail.
        let frame = reader.render_loading_frame().map_err(|_| DAMAGED)?;
        (frame, Some(damage.unwrap_or(DAMAGED)))
    } else {
        return Err(damage.unwrap_or(CodecError::Corrupt("no such frame")));
    };

    let mut samples = frame.stream();
    if (samples.width(), samples.height()) != (image.width, image.height)
        || samples.channels() as usize != image.samples_per_pixel()
    {
        return Err(DAMAGED);
    }
    if bits == 8 {
        samples.write_to_buffer(&mut image.data);
    } else {
        let mut row = vec![0_u16; image.row_bytes() / 2];
        for to in image.data.chunks_exact_mut(image.stride) {
            samples.write_to_buffer(&mut row);
            for (to, from) in to.as_chunks_mut::<2>().0.iter_mut().zip(&row) {
                to.copy_from_slice(&from.to_be_bytes());
            }
        }
    }
    if image.model == SampleModel::Cmyk {
        // Here 0 is no ink, there it is full ink.
        let bytes = usize::from(bits / 8);
        let pixel = image.samples_per_pixel() * bytes;
        for pixel in image.data.chunks_exact_mut(pixel) {
            for byte in &mut pixel[..4 * bytes] {
                *byte = !*byte;
            }
        }
    }
    image.icc = Some(reader.rendered_icc()).filter(|icc| !icc.is_empty());
    // The crate has turned the picture already.
    image.dpi = exif(&reader).dpi;
    Ok(DecodedImage { image, error })
}

/// Reads as much of a file as there is. The error says why the rest is missing.
fn open(data: &[u8], limit: usize) -> Result<(JxlImage, Option<CodecError>), CodecError> {
    /// Bytes handed over at a time. An error loses the piece that it is in.
    const PIECE: usize = 1 << 16;

    // The crate works in 32-bit samples and keeps several copies.
    let tracker = AllocTracker::with_limit(limit.saturating_mul(16));
    let mut waiting = JxlImage::builder()
        .pool(JxlThreadPool::none())
        .alloc_tracker(tracker)
        .build_uninit();
    // The crate leaves the end of a piece alone if a header is cut off there.
    let mut rest = data;
    let mut image = loop {
        let piece = &rest[..rest.len().min(PIECE)];
        let used = waiting.feed_bytes(piece).map_err(|_| DAMAGED)?;
        if used == 0 {
            return Err(DAMAGED);
        }
        rest = rest.get(used..).unwrap_or_default();
        match waiting.try_init().map_err(|_| DAMAGED)? {
            InitializeResult::Initialized(image) => break image,
            InitializeResult::NeedMoreData(back) => waiting = back,
        }
    };
    while !rest.is_empty() {
        let piece = &rest[..rest.len().min(PIECE)];
        match image.feed_bytes(piece) {
            Ok(used) if used > 0 => rest = rest.get(used..).unwrap_or_default(),
            _ => return Ok((image, Some(DAMAGED))),
        }
    }
    let end = image.finalize().err().map(|_| DAMAGED);
    Ok((image, end))
}

/// Depth, colors and alpha of the decoded image.
fn layout(reader: &JxlImage) -> (u8, SampleModel, AlphaMode) {
    let metadata = &reader.image_header().metadata;
    let bits = if metadata.bit_depth.bits_per_sample() <= 8 {
        8
    } else {
        16
    };
    let format = reader.pixel_format();
    let model = match format {
        PixelFormat::Gray | PixelFormat::Graya => SampleModel::Gray,
        PixelFormat::Rgb | PixelFormat::Rgba => SampleModel::Rgb,
        PixelFormat::Cmyk | PixelFormat::Cmyka => SampleModel::Cmyk,
    };
    let associated = metadata
        .ec_info
        .iter()
        .find_map(ExtraChannelInfo::alpha_associated);
    let alpha = match associated {
        Some(true) => AlphaMode::Premultiplied,
        Some(false) => AlphaMode::Straight,
        None => AlphaMode::None,
    };
    (bits, model, alpha)
}

fn exif(reader: &JxlImage) -> Exif {
    match reader.aux_boxes().first_exif() {
        Ok(AuxBoxData::Data(exif)) => Exif::parse(exif.payload()),
        _ => Exif::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_files_are_refused() {
        let options = DecodeOptions {
            limit: 1 << 16,
            ..DecodeOptions::default()
        };
        assert!(decode(b"\xff\x0a", &options).is_err());
        assert!(decode(b"\0\0\0\x0cJXL \r\n\x87\n", &options).is_err());
        // The largest size that the header can hold.
        assert!(
            decode(
                &[0xff, 0x0a, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
                &options
            )
            .is_err()
        );
        for first in 0..=255 {
            let _ = decode(&[0xff, 0x0a, first, 0x10, 0, 0x48, 0, 0, 0, 0], &options);
        }
    }
}
