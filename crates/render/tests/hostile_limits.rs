//! Hostile resource limits tests for rendering, pixmaps, and raster images.

use std::sync::Arc;

use rupdf_codec::CodecError;
use rupdf_codec::image::{AlphaMode, DecodeOptions, ImageData, SampleModel, decode_image};
use rupdf_color::ColorSpace;
use rupdf_core::{IntRect, Limits, Matrix, Path, Rect};
use rupdf_display::{DisplayList, Event, FillRule, Paint};
use rupdf_render::{Depth, PixelFormat, Pixmap, PixmapError, RenderError, RenderOptions, Renderer};

fn huge_page_display_list() -> DisplayList {
    let bounds = Rect::new(0.0, 0.0, 100_000.0, 100_000.0);
    let mut builder = DisplayList::builder(bounds);
    let mut path = Path::new();
    path.rect(Rect::new(0.0, 0.0, 500.0, 500.0));
    builder.push(Event::FillPath {
        path: Arc::new(path),
        rule: FillRule::NonZero,
        transform: Matrix::IDENTITY,
        paint: Paint::rgb(0.2, 0.4, 0.8),
    });
    builder.finish()
}

#[test]
fn huge_page_at_600_dpi_fails_with_limit_exceeded() {
    let list = huge_page_display_list();
    let options = RenderOptions::for_resolution(600.0);
    let renderer = Renderer::new(options);

    let result = renderer.render(&list);
    assert!(
        matches!(result, Err(RenderError::Pixmap(PixmapError::LimitExceeded))),
        "expected LimitExceeded for 100,000pt x 100,000pt page at 600 DPI, got: {result:?}"
    );
}

#[test]
fn huge_page_bands_with_tight_limit_fails_cleanly() {
    let list = huge_page_display_list();
    let mut options = RenderOptions::for_resolution(600.0);
    let mut limits = Limits::default();
    limits.max_bitmap = 1024 * 1024;
    options.limits = limits;
    let renderer = Renderer::new(options);

    let result = renderer.render_bands(&list, 1, |_| Ok(()));
    assert!(
        matches!(result, Err(RenderError::Pixmap(PixmapError::LimitExceeded))),
        "expected LimitExceeded for single 833k-pixel-wide band under 1 MiB limit, got: {result:?}"
    );
}

#[test]
fn huge_page_clipped_viewport_at_600_dpi_succeeds() {
    let list = huge_page_display_list();
    let mut options = RenderOptions::for_resolution(600.0);
    options.area = Some(IntRect::new(0, 0, 64, 64));
    let renderer = Renderer::new(options);

    let pixmap = renderer
        .render(&list)
        .expect("clipped 64x64 viewport of 100,000pt page must render");
    assert_eq!((pixmap.width(), pixmap.height()), (64, 64));
}

#[test]
fn max_u16_dimensions_pixmap_and_image_rejected_before_allocating() {
    let default_limit = Limits::default().max_bitmap;
    let huge_area = IntRect::new(0, 0, 65_535, 65_535);

    for format in [
        PixelFormat::new(ColorSpace::device_gray()),
        PixelFormat::new(ColorSpace::device_rgb()),
        PixelFormat::new(ColorSpace::device_cmyk()),
        PixelFormat::new(ColorSpace::device_rgb()).with_depth(Depth::Sixteen),
    ] {
        let err = Pixmap::new(huge_area, format, default_limit)
            .expect_err("65,535 x 65,535 pixmap must be rejected");
        assert_eq!(err, PixmapError::LimitExceeded);
    }

    for model in [SampleModel::Gray, SampleModel::Rgb, SampleModel::Cmyk] {
        let err = ImageData::new(65_535, 65_535, 8, model, AlphaMode::None, default_limit)
            .expect_err("65,535 x 65,535 ImageData must be rejected");
        assert_eq!(err, CodecError::LimitExceeded);
    }
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[test]
fn hostile_png_header_claiming_65535_square_rejected() {
    // Valid-CRC PNG signature + IHDR chunk claiming 65,535 x 65,535 8-bit RGB pixels.
    let mut ihdr = Vec::with_capacity(17);
    ihdr.extend_from_slice(b"IHDR");
    ihdr.extend_from_slice(&65_535_u32.to_be_bytes());
    ihdr.extend_from_slice(&65_535_u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let ihdr_crc = png_crc32(&ihdr);

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(&ihdr);
    png.extend_from_slice(&ihdr_crc.to_be_bytes());
    png.extend_from_slice(&0_u32.to_be_bytes());
    png.extend_from_slice(b"IEND");
    png.extend_from_slice(&0xAE42_6082_u32.to_be_bytes());

    let opts = DecodeOptions {
        limit: Limits::default().max_bitmap,
        ..DecodeOptions::default()
    };
    let err = decode_image(&png, &opts).expect_err("hostile 65,535 x 65,535 PNG must fail");
    assert!(
        matches!(err, CodecError::LimitExceeded | CodecError::Corrupt(_)),
        "unexpected error for hostile PNG: {err:?}"
    );
}

#[test]
fn invalid_and_overflowing_pixmap_areas_rejected() {
    let rgb = PixelFormat::new(ColorSpace::device_rgb());
    let limit = Limits::default().max_bitmap;

    assert_eq!(
        Pixmap::new(IntRect::default(), rgb.clone(), limit).expect_err("empty area"),
        PixmapError::InvalidArea
    );
    assert_eq!(
        Pixmap::new(IntRect::new(0, 0, i32::MAX, i32::MAX), rgb, limit)
            .expect_err("out of range area"),
        PixmapError::InvalidArea
    );
}
