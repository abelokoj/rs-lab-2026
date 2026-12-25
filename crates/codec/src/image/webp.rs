//! WebP decoder on top of the `image-webp` crate.

use std::io::Cursor;

use image_webp::{DecodingError, WebPDecoder};

use super::exif::Exif;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome, SampleModel,
};
use crate::CodecError;

type Reader<'a> = WebPDecoder<Cursor<&'a [u8]>>;

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let mut reader = open(data, DecodeOptions::default().limit)?;
    let (width, height) = reader.dimensions();
    Ok(ImageInfo {
        format: ImageFormat::WebP,
        width,
        height,
        frames: frames(&reader),
        bits_per_component: 8,
        model: SampleModel::Rgb,
        dpi: exif(&mut reader).dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let mut reader = open(data, options.limit)?;
    if options.frame >= frames(&reader) {
        return Err(CodecError::Corrupt("no such frame"));
    }
    let (width, height) = reader.dimensions();
    let alpha = if reader.has_alpha() {
        AlphaMode::Straight
    } else {
        AlphaMode::None
    };
    let mut image = ImageData::new(width, height, 8, SampleModel::Rgb, alpha, options.limit)?;
    let result = if reader.is_animated() {
        // The crate keeps a canvas of four bytes per pixel, and counts them in 32 bits.
        if u64::from(width) * u64::from(height) * 4 > u64::from(u32::MAX) {
            return Err(CodecError::LimitExceeded);
        }
        // Each frame is drawn over the ones before it.
        (0..=options.frame).try_for_each(|_| reader.read_frame(&mut image.data).map(drop))
    } else {
        reader.read_image(&mut image.data)
    };
    let error = match result {
        Ok(()) => None,
        Err(damage) if image.data.iter().all(|&byte| byte == 0) => return Err(reason(&damage)),
        Err(damage) => Some(reason(&damage)),
    };
    image.icc = reader.icc_profile().ok().flatten();
    exif(&mut reader).apply(&mut image);
    Ok(DecodedImage { image, error })
}

fn open(data: &[u8], limit: usize) -> Result<Reader<'_>, CodecError> {
    let mut reader = WebPDecoder::new(Cursor::new(data)).map_err(|error| reason(&error))?;
    reader.set_memory_limit(limit);
    Ok(reader)
}

fn frames(reader: &Reader<'_>) -> usize {
    if reader.is_animated() {
        reader.num_frames() as usize
    } else {
        1
    }
}

fn exif(reader: &mut Reader<'_>) -> Exif {
    match reader.exif_metadata() {
        Ok(Some(metadata)) => Exif::parse(&metadata),
        _ => Exif::default(),
    }
}

fn reason(error: &DecodingError) -> CodecError {
    match error {
        DecodingError::ImageTooLarge | DecodingError::MemoryLimitExceeded => {
            CodecError::LimitExceeded
        }
        _ => CodecError::Corrupt("WebP data"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::exif;

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = kind.to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(body);
        out.resize(out.len().next_multiple_of(2), 0);
        out
    }

    /// Lossless data for one pixel. Each of its five codes has a single symbol, so the pixel
    /// itself takes no bits.
    fn pixel([r, g, b, a]: [u8; 4]) -> Vec<u8> {
        let mut bits: Vec<bool> = Vec::new();
        let mut put = |value: u32, count: u32| bits.extend((0..count).map(|i| value >> i & 1 != 0));
        put(0x2f, 8);
        put(0, 14); // width - 1
        put(0, 14); // height - 1
        put(1, 1); // alpha is used
        put(0, 3); // version
        put(0, 1); // no transforms
        put(0, 1); // no color cache
        put(0, 1); // one group of codes
        for symbol in [g, r, b, a, 0] {
            put(1, 1); // simple code
            put(0, 1); // one symbol
            put(1, 1); // of 8 bits
            put(u32::from(symbol), 8);
        }
        bits.chunks(8)
            .map(|byte| {
                byte.iter()
                    .rev()
                    .fold(0, |value, &bit| value << 1 | u8::from(bit))
            })
            .collect()
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = [b"WEBP".to_vec(), chunks.concat()].concat();
        chunk(b"RIFF", &body)
    }

    #[test]
    fn lossless_pixels_and_metadata_are_read() {
        let plain = riff(&[chunk(b"VP8L", &pixel([10, 20, 30, 128]))]);
        let image = decode(&plain, &DecodeOptions::default()).unwrap().image;
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.data, [10, 20, 30, 128]);

        let extended = riff(&[
            // ICC, alpha and EXIF, then a canvas of one pixel.
            chunk(b"VP8X", &[0x38, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            chunk(b"ICCP", b"profile!"),
            chunk(b"VP8L", &pixel([1, 2, 3, 255])),
            chunk(b"EXIF", &exif::tests::sample()),
        ]);
        let image = decode(&extended, &DecodeOptions::default()).unwrap().image;
        assert_eq!(image.icc.as_deref(), Some(&b"profile!"[..]));
        assert_ne!(image.orientation, 1);
        assert_eq!(info(&extended).unwrap().frames, 1);
    }

    #[test]
    fn animations_have_frames() {
        let frame = |pixel_data: &[u8]| {
            let mut body = vec![0; 16];
            body.extend(chunk(b"VP8L", pixel_data));
            chunk(b"ANMF", &body)
        };
        let file = riff(&[
            chunk(b"VP8X", &[0x12, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            chunk(b"ANIM", &[0; 6]),
            frame(&pixel([1, 2, 3, 255])),
            frame(&pixel([4, 5, 6, 255])),
        ]);
        assert_eq!(info(&file).unwrap().frames, 2);
        let options = DecodeOptions::default();
        let second = decode(
            &file,
            &DecodeOptions {
                frame: 1,
                ..options
            },
        )
        .unwrap();
        assert_eq!(second.image.data, [4, 5, 6, 255]);
        assert!(
            decode(
                &file,
                &DecodeOptions {
                    frame: 2,
                    ..options
                }
            )
            .is_err()
        );
    }

    #[test]
    fn damaged_files_do_not_panic() {
        let good = riff(&[chunk(b"VP8L", &pixel([10, 20, 30, 128]))]);
        for at in 0..good.len() {
            let _ = decode(&good[..at], &DecodeOptions::default());
            let mut bad = good.clone();
            bad[at] ^= 0xff;
            let options = DecodeOptions {
                limit: 1 << 16,
                ..DecodeOptions::default()
            };
            let _ = decode(&bad, &options);
        }
    }
}
