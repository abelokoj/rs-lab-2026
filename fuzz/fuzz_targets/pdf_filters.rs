#![no_main]

use libfuzzer_sys::fuzz_target;
use rupdf_codec::{CcittParams, Filter, Predictor, apply_png_predictor, decode, decode_packbits};

const LIMIT: usize = 256 * 1024;

fuzz_target!(|data: &[u8]| {
    let Some((&tag, payload)) = data.split_first() else {
        return;
    };

    let predictor = Predictor {
        kind: match tag & 0x07 {
            0 => 1,
            1 => 2,
            2 => 10,
            3 => 11,
            4 => 12,
            5 => 13,
            6 => 14,
            _ => 15,
        },
        colors: u32::from((tag >> 3) & 0x03) + 1,
        bits_per_component: match (tag >> 5) & 0x03 {
            0 => 1,
            1 => 4,
            2 => 8,
            _ => 16,
        },
        columns: u32::from(tag).max(1),
    };

    let _ = decode(payload, &Filter::AsciiHex, LIMIT);
    let _ = decode(payload, &Filter::Ascii85, LIMIT);
    let _ = decode(payload, &Filter::RunLength, LIMIT);
    let _ = decode(
        payload,
        &Filter::Lzw {
            early_change: tag & 1 != 0,
            predictor,
        },
        LIMIT,
    );
    let _ = decode(payload, &Filter::Flate(predictor), LIMIT);
    let _ = decode(payload, &Filter::Brotli(predictor), LIMIT);

    let ccitt = CcittParams {
        k: match tag % 3 {
            0 => -1,
            1 => 0,
            _ => 2,
        },
        end_of_line: tag & 4 != 0,
        encoded_byte_align: tag & 8 != 0,
        columns: u32::from(tag).clamp(1, 256),
        rows: 64,
        end_of_block: tag & 16 != 0,
        black_is_1: tag & 32 != 0,
        damaged_rows_before_error: 4,
    };
    let _ = decode(payload, &Filter::CcittFax(ccitt), LIMIT);

    let split = payload.len() / 3;
    let globals = (split > 0 && tag & 64 != 0).then(|| payload[..split].to_vec());
    let jbig_body = if globals.is_some() {
        &payload[split..]
    } else {
        payload
    };
    let _ = decode(jbig_body, &Filter::Jbig2 { globals }, LIMIT);

    let _ = decode_packbits(payload, LIMIT);
    let _ = apply_png_predictor(payload, predictor);
});
