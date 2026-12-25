//! Images as `data:` addresses.

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode};
use rupdf_color::{ColorParams, ColorSpace, Converter};
use rupdf_core::{CancelToken, ColorRgba8};
use rupdf_display::{EncodedKind, Image, ImageKind, ImageRequest, Raster, RasterSamples};

/// Returns an address that holds the image, or `None` if it is damaged or too large.
pub(super) fn data_uri(
    image: &Image,
    stencil_color: Option<ColorRgba8>,
    limit: usize,
) -> Option<String> {
    if let Some(encoded) = image.encoded().filter(|_| image.soft_mask().is_none()) {
        let kind = match (&encoded.kind, image.color_space()) {
            // Browsers do not agree about the inks of a JPEG file with four colors.
            (EncodedKind::Jpeg, Some(space)) if matches!(space.components(), 1 | 3) => Some("jpeg"),
            (EncodedKind::Png, Some(_)) => Some("png"),
            _ => None,
        };
        if let Some(kind) = kind {
            return Some(uri(kind, &encoded.data));
        }
    }
    Some(uri("png", &png(image, stencil_color, limit)?))
}

fn uri(kind: &str, data: &[u8]) -> String {
    format!("data:image/{kind};base64,{}", base64(data))
}

fn png(image: &Image, stencil_color: Option<ColorRgba8>, limit: usize) -> Option<Vec<u8>> {
    let request = ImageRequest { reduce: 0, limit };
    let cancel = CancelToken::new();
    let raster = image.decode(request, &cancel).ok()?;
    let pixels = (raster.width as usize).checked_mul(raster.height as usize)?;
    let (colors, own_alpha) = planes(&raster);
    let (model, colors, alpha) = match image.kind() {
        ImageKind::Stencil => {
            let color = stencil_color.unwrap_or(ColorRgba8::BLACK);
            let alpha: Vec<u8> = if color.a == u8::MAX {
                colors
            } else {
                colors
                    .into_iter()
                    .map(|sample| ((u16::from(sample) * u16::from(color.a) + 127) / 255) as u8)
                    .collect()
            };
            if color.r == color.g && color.g == color.b {
                if pixels > limit {
                    return None;
                }
                (SampleModel::Gray, vec![color.r; pixels], Some(alpha))
            } else {
                let size = pixels.checked_mul(3).filter(|size| *size <= limit)?;
                let mut rgb = Vec::with_capacity(size);
                for _ in 0..pixels {
                    rgb.extend_from_slice(&[color.r, color.g, color.b]);
                }
                (SampleModel::Rgb, rgb, Some(alpha))
            }
        }
        ImageKind::Color(space) => {
            let mut rgb = vec![0; pixels.checked_mul(3).filter(|size| *size <= limit)?];
            Converter::new(space, &ColorSpace::device_rgb(), ColorParams::default())
                .ok()?
                .convert_samples_8(&colors, &mut rgb);
            let mask = image
                .soft_mask()
                .and_then(|mask| mask.decode(request, &cancel).ok())
                .and_then(|mask| resized(&mask, &raster));
            (SampleModel::Rgb, rgb, mask.or(own_alpha))
        }
    };
    let mode = if alpha.is_some() {
        AlphaMode::Straight
    } else {
        AlphaMode::None
    };
    let count = model.components();
    let (width, height) = (raster.width, raster.height);
    let mut output = ImageData::new(width, height, 8, model, mode, limit).ok()?;
    match alpha {
        Some(alpha) => {
            let source = colors.chunks_exact(count).zip(&alpha);
            for (pixel, (color, alpha)) in output.data.chunks_exact_mut(count + 1).zip(source) {
                let (own, last) = pixel.split_at_mut(count);
                own.copy_from_slice(color);
                last.fill(*alpha);
            }
        }
        None => output.data = colors,
    }
    encode::png(&output).ok()
}

/// Separates colors from alpha, as 8-bit samples.
fn planes(raster: &Raster) -> (Vec<u8>, Option<Vec<u8>>) {
    let samples: Vec<u8> = match &raster.samples {
        RasterSamples::Eight(samples) => samples.clone(),
        RasterSamples::Sixteen(samples) => samples.iter().map(|v| (v >> 8) as u8).collect(),
    };
    if !raster.has_alpha {
        return (samples, None);
    }
    let count = usize::from(raster.components);
    let pixels = || samples.chunks_exact(count + 1);
    (
        pixels()
            .flat_map(|pixel| pixel.iter().take(count))
            .copied()
            .collect(),
        Some(pixels().filter_map(|pixel| pixel.last()).copied().collect()),
    )
}

/// Returns the first component of a mask at the size of another image.
fn resized(mask: &Raster, target: &Raster) -> Option<Vec<u8>> {
    let (samples, _) = planes(mask);
    let count = usize::from(mask.components).max(1);
    let scaled = |index: u32, from: u32, to: u32| {
        (u64::from(index) * u64::from(to) / u64::from(from.max(1))) as usize
    };
    let mut alpha = Vec::with_capacity(target.width as usize * target.height as usize);
    for y in 0..target.height {
        let row = scaled(y, target.height, mask.height).checked_mul(mask.width as usize)?;
        for x in 0..target.width {
            let index = row.checked_add(scaled(x, target.width, mask.width))?;
            alpha.push(*samples.get(index.checked_mul(count)?)?);
        }
    }
    Some(alpha)
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(data.len().div_ceil(3) * 4);
    for group in data.chunks(3) {
        let byte = |index: usize| u32::from(group.get(index).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for digit in 0..4 {
            text.push(if digit <= group.len() {
                char::from(DIGITS[(bits >> (18 - 6 * digit) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads_the_last_group() {
        for (data, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foob", "Zm9vYg=="),
        ] {
            assert_eq!(base64(data.as_bytes()), want);
        }
    }

    #[test]
    fn masks_take_the_size_of_their_image() {
        let raster = |width, height, samples| Raster {
            width,
            height,
            components: 1,
            has_alpha: false,
            samples: RasterSamples::Eight(samples),
        };
        let mask = raster(2, 1, vec![10, 20]);
        let target = raster(4, 2, vec![0; 8]);
        let want = [10, 10, 20, 20, 10, 10, 20, 20];
        assert_eq!(resized(&mask, &target).as_deref(), Some(&want[..]));
    }

    #[test]
    fn stencils_keep_their_paint_color() {
        use std::sync::Arc;

        use rupdf_codec::image::{DecodeOptions, decode_image};
        use rupdf_display::{ImageSource, ImageSourceError};

        struct SolidMask;

        impl ImageSource for SolidMask {
            fn decode(
                &self,
                _: ImageRequest,
                _: &CancelToken,
            ) -> Result<Arc<Raster>, ImageSourceError> {
                Ok(Arc::new(Raster {
                    width: 1,
                    height: 1,
                    components: 1,
                    has_alpha: false,
                    samples: RasterSamples::Eight(vec![255]),
                }))
            }
        }

        let stencil = Image::new((1, 1), 8, ImageKind::Stencil, Arc::new(SolidMask));
        let red_png = png(&stencil, Some(ColorRgba8::rgba(255, 0, 0, 128)), 1024)
            .expect("encoded red stencil");
        let red = decode_image(&red_png, &DecodeOptions::default()).expect("decoded red PNG");
        assert_eq!(red.model, SampleModel::Rgb);
        assert_eq!(red.alpha, AlphaMode::Straight);
        assert_eq!(red.data, [255, 0, 0, 128]);

        let black_png = png(&stencil, None, 1024).expect("encoded default stencil");
        let black = decode_image(&black_png, &DecodeOptions::default()).expect("decoded black PNG");
        assert_eq!(black.model, SampleModel::Gray);
        assert_eq!(black.alpha, AlphaMode::Straight);
        assert_eq!(black.data, [0, 255]);
    }
}
