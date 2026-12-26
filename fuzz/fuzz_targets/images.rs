#![no_main]

use libfuzzer_sys::fuzz_target;
use rupdf_codec::image::{DecodeOptions, decode_dct, decode_image_checked, detect, info};

fuzz_target!(|data: &[u8]| {
    let _ = detect(data);
    let _ = info(data);

    let options = DecodeOptions {
        limit: 2 * 1024 * 1024,
        ..DecodeOptions::default()
    };
    let _ = decode_image_checked(data, &options);
    let _ = decode_dct(data, &options);
});
