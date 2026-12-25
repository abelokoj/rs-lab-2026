//! JPEG encoder on top of the `jpeg-encoder` crate.

use jpeg_encoder::{ColorType, Density, Encoder};

use super::{AlphaUse, MISSING_ROWS, Shape, check};
use crate::CodecError;
use crate::image::{ImageData, SampleModel};

/// Encodes a JPEG file: gray, RGB or CMYK, with resolution and ICC profile.
///
/// `quality` runs from 1 to 100. Samples of 16 bits lose their lower half. CMYK is stored the way
/// Adobe programs do, with 255 for no ink.
///
/// # Errors
///
/// Fails if a side is over 65535 pixels, if the image has other colors, or if rows are missing.
pub fn jpeg(image: &ImageData, quality: u8) -> Result<Vec<u8>, CodecError> {
    check(image)?;
    let mut shape = Shape::new(image, AlphaUse::OverWhite);
    let colors = match shape.model() {
        SampleModel::Gray => ColorType::Luma,
        SampleModel::Rgb => ColorType::Rgb,
        SampleModel::Cmyk => ColorType::Cmyk,
        _ => return Err(CodecError::Unsupported("JPEG colors")),
    };
    let side = |side: u32| u16::try_from(side).map_err(|_| CodecError::Unsupported("JPEG size"));
    let (width, height) = (side(image.width)?, side(image.height)?);

    let step = usize::from(shape.bits() / 8);
    let mut samples = Vec::new();
    for y in 0..image.height {
        let row = shape.row(image.row(y).ok_or(MISSING_ROWS)?);
        samples.extend(row.iter().step_by(step));
    }

    let mut out = Vec::new();
    let mut encoder = Encoder::new(&mut out, quality.clamp(1, 100));
    if let Some((x, y)) = image.dpi {
        // Float to integer conversion clamps.
        encoder.set_density(Density::Inch {
            x: x.round().max(1.0) as u16,
            y: y.round().max(1.0) as u16,
        });
    }
    if let Some(icc) = &image.icc {
        encoder
            .add_icc_profile(icc)
            .map_err(|_| CodecError::Unsupported("JPEG ICC profile size"))?;
    }
    encoder
        .encode(&samples, width, height, colors)
        .map_err(|_| CodecError::Unsupported("JPEG image"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{picture, read};
    use super::*;
    use crate::image::AlphaMode;

    #[test]
    fn colors_and_metadata_come_back() {
        for model in [SampleModel::Gray, SampleModel::Rgb, SampleModel::Cmyk] {
            let mut image = picture(20, 10, 8, model.clone(), AlphaMode::None);
            image.data.fill(90);
            image.dpi = Some((300.0, 200.0));
            // More than one marker can hold.
            image.icc = Some(vec![7; 70_000]);
            let back = read(&jpeg(&image, 90).unwrap());
            assert_eq!(back.model, model);
            assert_eq!(back.dpi, image.dpi);
            assert_eq!(back.icc, image.icc);
            assert!(back.data.iter().all(|value| value.abs_diff(90) < 4));
        }
        let lab = picture(2, 2, 8, SampleModel::Lab, AlphaMode::None);
        assert!(jpeg(&lab, 90).is_err());
    }
}
