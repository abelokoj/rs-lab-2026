//! Puts images into the file, for stamps and button icons.

use rupdf_codec::encode_flate;
use rupdf_codec::image::{
    AlphaMode, DecodeOptions, ImageData, ImageFormat, SampleModel, decode_image, detect,
};
use rupdf_core::Matrix;

use crate::interactive::error::InteractiveError;
use crate::interactive::read;
use crate::syntax::{Dict, Edit, ObjRef, Object, PdfString, Stream};

const FLATE_LEVEL: u8 = 9;

/// An image in the file.
#[derive(Debug, Clone, Copy)]
pub(in crate::interactive) struct Picture {
    pub(in crate::interactive) id: ObjRef,
    /// The size in pixels, as the image is meant to be seen.
    pub(in crate::interactive) width: f32,
    pub(in crate::interactive) height: f32,
    /// Turns the unit square to how the image is meant to be seen.
    pub(in crate::interactive) turn: Matrix,
}

/// Adds an image in any format that the codecs read.
pub(in crate::interactive) fn embed_image(
    edit: &mut Edit,
    data: &[u8],
) -> Result<Picture, InteractiveError> {
    let options = DecodeOptions {
        limit: edit.file().limits().max_bitmap,
        ..DecodeOptions::default()
    };
    let image = decode_image(data, &options)?;
    let mut dict = Dict::new();
    dict.set("Type", Object::name("XObject"));
    dict.set("Subtype", Object::name("Image"));
    dict.set("Width", image.width);
    dict.set("Height", image.height);
    dict.set("BitsPerComponent", i32::from(image.bits_per_component));
    dict.set("ColorSpace", color_space(edit, &image)?);
    let (colors, alpha) = planes(&image);
    if let Some(alpha) = alpha {
        let mut mask = Dict::new();
        mask.set("Type", Object::name("XObject"));
        mask.set("Subtype", Object::name("Image"));
        mask.set("Width", image.width);
        mask.set("Height", image.height);
        mask.set("BitsPerComponent", i32::from(image.bits_per_component));
        mask.set("ColorSpace", Object::name("DeviceGray"));
        mask.set("Filter", Object::name("FlateDecode"));
        if image.alpha == AlphaMode::Premultiplied {
            mask.set("Matte", vec![Object::Int(0); image.model.components()]);
        }
        dict.set(
            "SMask",
            edit.add(Stream::new(mask, encode_flate(&alpha, FLATE_LEVEL))),
        );
    }
    // Inks in JPEG files are often inverted, which only decoding settles.
    let is_plain_jpeg = detect(data) == Some(ImageFormat::Jpeg)
        && matches!(image.model, SampleModel::Gray | SampleModel::Rgb)
        && image.bits_per_component == 8;
    let stream = if is_plain_jpeg {
        dict.set("Filter", Object::name("DCTDecode"));
        Stream::new(dict, data.to_vec())
    } else {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, encode_flate(&colors, FLATE_LEVEL))
    };
    let (width, height) = (image.width as f32, image.height as f32);
    let is_on_side = (5..=8).contains(&image.orientation);
    Ok(Picture {
        id: edit.add(stream),
        width: if is_on_side { height } else { width },
        height: if is_on_side { width } else { height },
        turn: upright(image.orientation),
    })
}

/// Returns the matrix that shows an image with this EXIF orientation upright.
fn upright(orientation: u8) -> Matrix {
    let [a, b, c, d, e, f] = match orientation {
        2 => [-1.0, 0.0, 0.0, 1.0, 1.0, 0.0],
        3 => [-1.0, 0.0, 0.0, -1.0, 1.0, 1.0],
        4 => [1.0, 0.0, 0.0, -1.0, 0.0, 1.0],
        5 => [0.0, -1.0, -1.0, 0.0, 1.0, 1.0],
        6 => [0.0, -1.0, 1.0, 0.0, 0.0, 1.0],
        7 => [0.0, 1.0, 1.0, 0.0, 0.0, 0.0],
        8 => [0.0, 1.0, -1.0, 0.0, 1.0, 0.0],
        _ => return Matrix::IDENTITY,
    };
    Matrix::new(a, b, c, d, e, f)
}

fn color_space(edit: &mut Edit, image: &ImageData) -> Result<Object, InteractiveError> {
    let name = match &image.model {
        SampleModel::Gray => "DeviceGray",
        SampleModel::Rgb => "DeviceRGB",
        SampleModel::Cmyk => "DeviceCMYK",
        SampleModel::Lab => {
            let mut dict = Dict::new();
            dict.set("WhitePoint", read::array([0.9642, 1.0, 0.8249]));
            dict.set("Range", read::array([-128.0, 127.0, -128.0, 127.0]));
            return Ok(vec![Object::name("Lab"), dict.into()].into());
        }
        SampleModel::Indexed { palette } => {
            let last = (palette.len() / 3).clamp(1, 256) - 1;
            return Ok(vec![
                Object::name("Indexed"),
                Object::name("DeviceRGB"),
                Object::from(last as i32),
                PdfString::new_hex(palette).into(),
            ]
            .into());
        }
        _ => {
            return Err(InteractiveError::InvalidData(
                "the image has unknown colors",
            ));
        }
    };
    let Some(profile) = &image.icc else {
        return Ok(Object::name(name));
    };
    let mut dict = Dict::new();
    dict.set("N", image.model.components() as i32);
    dict.set("Alternate", Object::name(name));
    dict.set("Filter", Object::name("FlateDecode"));
    let profile = edit.add(Stream::new(dict, encode_flate(profile, FLATE_LEVEL)));
    Ok(vec![Object::name("ICCBased"), profile.into()].into())
}

/// Splits the samples into colors and alpha, with rows next to each other.
fn planes(image: &ImageData) -> (Vec<u8>, Option<Vec<u8>>) {
    let rows = (0..image.height).filter_map(|y| image.row(y));
    if image.alpha == AlphaMode::None {
        return (rows.flatten().copied().collect(), None);
    }
    // Images with alpha have whole bytes per sample.
    let sample = usize::from(image.bits_per_component / 8).max(1);
    let colors = image.model.components() * sample;
    let (mut color, mut alpha) = (Vec::new(), Vec::new());
    for pixel in rows.flat_map(|row| row.chunks_exact(colors + sample)) {
        let (left, right) = pixel.split_at(colors);
        color.extend_from_slice(left);
        alpha.extend_from_slice(right);
    }
    (color, Some(alpha))
}

#[cfg(test)]
mod tests {
    use rupdf_core::Point;

    use super::*;
    use crate::syntax::File;

    #[test]
    fn embeds_a_picture() {
        let mut edit = Edit::new(&File::empty());
        let picture =
            embed_image(&mut edit, b"P6 1 2 255\n\x01\x02\x03\x04\x05\x06").expect("pixmap");
        assert_eq!((picture.width, picture.height), (1.0, 2.0));
        let object = edit.file().object(picture.id);
        let stream = object.as_stream().expect("a stream");
        assert_eq!(edit.file().stream_bytes(stream).data, [1, 2, 3, 4, 5, 6]);
        assert!(embed_image(&mut edit, b"no image").is_err());
    }

    #[test]
    fn orientation_six_turns_clockwise() {
        // The upper left corner of the samples is the upper right one of the picture.
        let corner = upright(6).transform_point(Point::new(0.0, 1.0));
        assert_eq!(corner, Point::new(1.0, 1.0));
        let corner = upright(8).transform_point(Point::new(0.0, 1.0));
        assert_eq!(corner, Point::new(0.0, 0.0));
    }
}
