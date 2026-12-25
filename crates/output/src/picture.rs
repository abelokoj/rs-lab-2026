//! Pictures as PNG and JPEG files, which web pages and office documents can show.

use std::sync::Arc;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode, info};
use rupdf_color::ColorSpaceKind;
use rupdf_core::{IntRect, Matrix, Rect};
use rupdf_display::{DisplayList, EncodedKind, Event, Image, Paint};
use rupdf_render::{AlphaChannel, Background, ImageFilter, Renderer};

use crate::OutputError;
use crate::pages::Context;

/// Longest side of a picture that is encoded again.
const MAX_SIDE: f32 = 8192.0;

/// An image file that any reader can show.
#[derive(Debug, Clone)]
pub(crate) struct Picture {
    pub(crate) data: Arc<[u8]>,
    /// `png` or `jpg`.
    pub(crate) extension: &'static str,
}

impl Picture {
    pub(crate) fn media_type(&self) -> &'static str {
        if self.extension == "jpg" {
            "image/jpeg"
        } else {
            "image/png"
        }
    }
}

/// Turns an image into a file. Stencils are painted with `paint`, or black.
pub(crate) fn from_image(
    image: &Image,
    paint: Option<&Paint>,
    context: &Context,
) -> Result<Picture, OutputError> {
    if let Some(picture) = original(image) {
        return Ok(picture);
    }
    // A mask is often sharper than the colors below it.
    let (mut width, mut height) = (image.width(), image.height());
    if let Some(mask) = image.soft_mask() {
        width = width.max(mask.width());
        height = height.max(mask.height());
    }
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (MAX_SIDE / width.max(height)).min(1.0);
    let bounds = Rect::new(0.0, 0.0, (width * scale).ceil(), (height * scale).ceil());
    let mut page = DisplayList::builder(bounds);
    // The top row of an image is at y = 1.
    let transform = Matrix::new(bounds.x1, 0.0, 0.0, -bounds.y1, 0.0, bounds.y1);
    page.push(if image.color_space().is_some() {
        Event::FillImage {
            image: image.clone(),
            transform,
            alpha: 1.0,
            params: Default::default(),
        }
    } else {
        Event::FillStencil {
            image: image.clone(),
            transform,
            paint: paint.cloned().unwrap_or_else(|| Paint::gray(0.0)),
        }
    });
    draw(&page.finish(), 1.0, ImageFilter::Nearest, context).map(|(picture, _)| picture)
}

/// Returns the file that the image came from, if every reader shows it with the same colors.
fn original(image: &Image) -> Option<Picture> {
    let space = image.color_space()?;
    let is_plain = matches!(
        space.kind(),
        ColorSpaceKind::Gray
            | ColorSpaceKind::Rgb
            | ColorSpaceKind::CalGray
            | ColorSpaceKind::CalRgb
            | ColorSpaceKind::Icc
    );
    if !is_plain || image.soft_mask().is_some() {
        return None;
    }
    let encoded = image.encoded()?;
    let extension = match encoded.kind {
        EncodedKind::Jpeg => "jpg",
        EncodedKind::Png => "png",
        _ => return None,
    };
    let is_same = match info(&encoded.data).ok()?.model {
        SampleModel::Gray => space.components() == 1,
        SampleModel::Rgb | SampleModel::Indexed { .. } => space.components() == 3,
        _ => false,
    };
    is_same.then_some(Picture {
        data: encoded.data,
        extension,
    })
}

/// Draws a list on a transparent background, and returns the picture and the area it covers.
pub(crate) fn draw(
    page: &DisplayList,
    scale: f32,
    filter: ImageFilter,
    context: &Context,
) -> Result<(Picture, Rect), OutputError> {
    let mut options = context.render_options();
    options.transform = Matrix::scale(scale, scale);
    options.alpha = AlphaChannel::Premultiplied;
    options.background = Background::Transparent;
    options.image_filter = filter;
    let pixmap = Renderer::new(options).render(page)?;
    let area: IntRect = pixmap.area();
    let mut data = Vec::with_capacity(pixmap.stride().saturating_mul(pixmap.height() as usize));
    for y in area.y0..area.y1 {
        data.extend_from_slice(pixmap.row_8(y).unwrap_or_default());
    }
    let is_opaque = data.iter().skip(3).step_by(4).all(|alpha| *alpha == 255);
    if is_opaque {
        // Opaque pictures are smaller without alpha.
        data = data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| pixel.iter().take(3).copied())
            .collect();
    }
    let (alpha, samples) = if is_opaque {
        (AlphaMode::None, 3)
    } else {
        (AlphaMode::Premultiplied, 4)
    };
    let picture = ImageData {
        width: pixmap.width(),
        height: pixmap.height(),
        bits_per_component: 8,
        model: SampleModel::Rgb,
        alpha,
        stride: pixmap.width() as usize * samples,
        data,
        icc: None,
        dpi: None,
        orientation: 1,
    };
    let file = encode::png(&picture)?;
    let covered = Rect::new(
        area.x0 as f32 / scale,
        area.y0 as f32 / scale,
        area.x1 as f32 / scale,
        area.y1 as f32 / scale,
    );
    let picture = Picture {
        data: file.into(),
        extension: "png",
    };
    Ok((picture, covered))
}

#[cfg(test)]
pub(crate) mod tests {
    use rupdf_codec::image::{DecodeOptions, decode_image};
    use rupdf_color::ColorSpace;
    use rupdf_core::CancelToken;
    use rupdf_display::{
        EncodedImage, ImageKind, ImageRequest, ImageSource, ImageSourceError, Raster, RasterSamples,
    };

    use super::*;
    use crate::raster::tests::context;

    struct Source {
        raster: Raster,
        encoded: Option<EncodedImage>,
    }

    impl ImageSource for Source {
        fn decode(
            &self,
            _request: ImageRequest,
            _cancel: &CancelToken,
        ) -> Result<Arc<Raster>, ImageSourceError> {
            Ok(Arc::new(self.raster.clone()))
        }

        fn encoded(&self) -> Option<EncodedImage> {
            self.encoded.clone()
        }
    }

    /// An image with a red and a blue pixel, or a stencil that covers the left pixel.
    pub(crate) fn two_pixels(is_stencil: bool, encoded: Option<EncodedImage>) -> Image {
        let (kind, components, samples) = if is_stencil {
            (ImageKind::Stencil, 1, vec![255, 0])
        } else {
            let space = ColorSpace::device_rgb();
            (ImageKind::Color(space), 3, vec![255, 0, 0, 0, 0, 255])
        };
        let raster = Raster {
            width: 2,
            height: 1,
            components,
            has_alpha: false,
            samples: RasterSamples::Eight(samples),
        };
        Image::new((2, 1), 8, kind, Arc::new(Source { raster, encoded }))
    }

    #[test]
    fn colors_and_coverage_are_kept() {
        for (is_stencil, want) in [
            (false, vec![255, 0, 0, 0, 0, 255]),
            (true, vec![0, 0, 0, 255, 0, 0, 0, 0]),
        ] {
            let picture =
                from_image(&two_pixels(is_stencil, None), None, &context()).expect("picture");
            assert_eq!(picture.media_type(), "image/png");
            let read = decode_image(&picture.data, &DecodeOptions::default()).expect("PNG");
            assert_eq!((read.width, read.height), (2, 1));
            assert_eq!(read.data, want);
        }
    }

    #[test]
    fn files_that_browsers_know_are_passed_on() {
        let plain = from_image(&two_pixels(false, None), None, &context()).expect("picture");
        let encoded = EncodedImage {
            kind: EncodedKind::Png,
            data: Arc::clone(&plain.data),
        };
        let again = from_image(&two_pixels(false, Some(encoded)), None, &context());
        assert!(Arc::ptr_eq(&again.expect("picture").data, &plain.data));
        let broken = EncodedImage {
            kind: EncodedKind::Jpeg,
            data: Arc::from(&b"not a JPEG file"[..]),
        };
        let image = two_pixels(false, Some(broken));
        assert_eq!(
            from_image(&image, None, &context())
                .ok()
                .map(|p| p.extension),
            Some("png")
        );
    }
}
