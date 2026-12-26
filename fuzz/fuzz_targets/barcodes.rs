#![no_main]

use libfuzzer_sys::fuzz_target;
use rupdf_barcode::{
    BarcodeFormat, DecodeOptions, EncodeOptions, RotationMode, ScanEffort, decode_image,
    decode_pixmap, encode_bytes,
};
use rupdf_codec::image::{
    AlphaMode, DecodeOptions as ImageDecodeOptions, ImageData, SampleModel,
    decode_image as decode_img,
};
use rupdf_core::{Limits, Rect};

fn fuzz_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_bitmap = 2 * 1024 * 1024;
    limits.max_decoded_stream = 1024 * 1024;
    limits.max_depth = 32;
    limits
}

fuzz_target!(|data: &[u8]| {
    let Some((&tag, rest)) = data.split_first() else {
        return;
    };

    let limits = fuzz_limits();
    let mut decode_opts = DecodeOptions::default();
    decode_opts.effort = ScanEffort::Fast;
    decode_opts.rotation = RotationMode::UprightOnly;
    decode_opts.max_results = 4;
    decode_opts.limits = limits;

    if tag & 1 == 0 {
        let format = BarcodeFormat::ALL[usize::from(tag >> 1) % BarcodeFormat::ALL.len()];
        let payload = rest.get(..256).unwrap_or(rest);
        let mut encode_opts = EncodeOptions::default();
        encode_opts.limits = limits;
        if let Ok(symbol) = encode_bytes(format, payload, &encode_opts) {
            let _ = symbol.to_svg(2.0);
            let _ = symbol.to_display_list(Rect::new(0.0, 0.0, 120.0, 60.0));
            if let Ok(pixmap) = symbol.to_pixmap(2) {
                let _ = decode_pixmap(&pixmap, &decode_opts);
            }
        }
    } else {
        let img_opts = ImageDecodeOptions {
            limit: limits.max_bitmap,
            ..ImageDecodeOptions::default()
        };
        if let Ok(img) = decode_img(rest, &img_opts) {
            let _ = decode_image(&img, &decode_opts);
            return;
        }
        if rest.len() >= 2 {
            let width = u32::from(rest[0]).clamp(8, 96);
            let height = u32::from(rest[1]).clamp(8, 96);
            if let Ok(mut img) = ImageData::new(
                width,
                height,
                8,
                SampleModel::Gray,
                AlphaMode::None,
                limits.max_bitmap,
            ) {
                let pixels = &rest[2..];
                if !pixels.is_empty() {
                    for (idx, dst) in img.data.iter_mut().enumerate() {
                        *dst = pixels[idx % pixels.len()];
                    }
                }
                let _ = decode_image(&img, &decode_opts);
            }
        }
    }
});
