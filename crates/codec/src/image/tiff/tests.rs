use super::*;
use crate::image::{decode_image, encode, info};
use crate::{encode_ccitt_g4, encode_flate, encode_packbits};

/// A little-endian file with one page and one strip.
fn file(tags: &[(u16, &[u16])], strip: &[u8]) -> Vec<u8> {
    let mut out = b"II\x2a\0".to_vec();
    out.extend((8 + strip.len() as u32).next_multiple_of(2).to_le_bytes());
    out.extend(strip);
    out.resize(out.len().next_multiple_of(2), 0);
    let count = tags.len() + 2;
    let mut extra_at = out.len() + 2 + count * 12 + 4;
    let mut extra = Vec::new();
    out.extend((count as u16).to_le_bytes());
    for (tag, kind, value) in [(273_u16, 4_u16, 8_u32), (279, 4, strip.len() as u32)] {
        out.extend(tag.to_le_bytes());
        out.extend(kind.to_le_bytes());
        out.extend(1_u32.to_le_bytes());
        out.extend(value.to_le_bytes());
    }
    for (tag, values) in tags {
        out.extend(tag.to_le_bytes());
        out.extend(3_u16.to_le_bytes());
        out.extend((values.len() as u32).to_le_bytes());
        let mut bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        if bytes.len() > 4 {
            out.extend((extra_at as u32).to_le_bytes());
            extra_at += bytes.len();
            extra.extend(bytes);
        } else {
            bytes.resize(4, 0);
            out.extend(bytes);
        }
    }
    out.extend([0; 4]);
    out.extend(extra);
    out
}

fn read(file: &[u8]) -> ImageData {
    decode_image(file, &DecodeOptions::default()).unwrap()
}

#[test]
fn plain_samples_are_read_in_both_byte_orders() {
    let rgb = file(
        &[
            (256, &[1]),
            (257, &[2]),
            (258, &[8, 8, 8]),
            (262, &[2]),
            (277, &[3]),
        ],
        &[1, 2, 3, 4, 5, 6],
    );
    assert_eq!(read(&rgb).data, [1, 2, 3, 4, 5, 6]);
    let gray = file(
        &[(256, &[2]), (257, &[1]), (258, &[16]), (262, &[1])],
        &[0x34, 0x12, 0x78, 0x56],
    );
    assert_eq!(read(&gray).data, [0x12, 0x34, 0x56, 0x78]);
}

#[test]
fn small_samples_and_palettes() {
    let gray = file(
        &[(256, &[3]), (257, &[1]), (258, &[4]), (262, &[0])],
        &[0x0f, 0x50],
    );
    assert_eq!(read(&gray).data, [255, 0, 170]);
    let map = [0x0100, 0x0200, 0x0300, 0x0400, 0x0500, 0x0600];
    let palette = file(
        &[
            (256, &[2]),
            (257, &[1]),
            (258, &[1]),
            (262, &[3]),
            (320, &map),
        ],
        &[0x40],
    );
    let image = read(&palette);
    assert_eq!(image.data, [0, 1]);
    let palette = std::sync::Arc::from(&[1, 3, 5, 2, 4, 6][..]);
    assert_eq!(image.model, SampleModel::Indexed { palette });
}

#[test]
fn logarithmic_colors_are_decoded() {
    // Equal energy, u' = 4/19 and v' = 9/19, at a luminance close to 1.
    let luv_32 = [1, 64, 1, 0, 1, 86, 1, 194];
    // A number past the end of the table also stands for white.
    let luv_24 = [0xc0, 0x3f, 0xff];
    for (compression, strip) in [(34_676, &luv_32[..]), (34_677, &luv_24[..])] {
        let data = file(
            &[
                (256, &[1]),
                (257, &[1]),
                (258, &[16, 16, 16]),
                (259, &[compression]),
                (262, &[32_845]),
                (277, &[3]),
            ],
            strip,
        );
        let image = read(&data);
        assert_eq!(image.bits_per_component, 16);
        for high in image.data.iter().step_by(2) {
            assert!(*high > 245, "{:?}", image.data);
        }
    }
}

#[test]
fn thunderscan_runs_are_expanded() {
    // Raw 5, then two more of it, then raw 9.
    let data = file(
        &[
            (256, &[4]),
            (257, &[1]),
            (258, &[4]),
            (259, &[32_809]),
            (262, &[1]),
        ],
        &[0xc5, 0x02, 0xc9],
    );
    assert_eq!(read(&data).data, [85, 85, 85, 153]);
}

#[test]
fn planes_are_joined() {
    let mut data = file(
        &[
            (256, &[2]),
            (257, &[1]),
            (258, &[8, 8, 8]),
            (262, &[2]),
            (277, &[3]),
            (284, &[2]),
        ],
        &[1, 2, 3, 4, 5, 6],
    );
    // Points the strip tags at three offsets and three sizes.
    let lists_at = data.len() as u32;
    for value in [8_u32, 10, 12, 2, 2, 2] {
        data.extend(value.to_le_bytes());
    }
    let entries = 8 + 6 + 2;
    for (i, at) in [lists_at, lists_at + 12].into_iter().enumerate() {
        let entry = entries + i * 12;
        data[entry + 4..entry + 8].copy_from_slice(&3_u32.to_le_bytes());
        data[entry + 8..entry + 12].copy_from_slice(&at.to_le_bytes());
    }
    assert_eq!(read(&data).data, [1, 3, 5, 2, 4, 6]);
}

#[test]
fn compressed_strips_are_unpacked() {
    let tags =
        |compression: &'static [u16], predictor: &'static [u16]| -> [(u16, &'static [u16]); 6] {
            [
                (256, &[4]),
                (257, &[1]),
                (258, &[8]),
                (259, compression),
                (262, &[1]),
                (317, predictor),
            ]
        };
    let packed = encode_packbits(&[9, 9, 9, 7]);
    assert_eq!(
        read(&file(&tags(&[32_773], &[1]), &packed)).data,
        [9, 9, 9, 7]
    );
    let deflated = encode_flate(&[9, 1, 1, 254], 6);
    assert_eq!(
        read(&file(&tags(&[8], &[2]), &deflated)).data,
        [9, 10, 11, 9]
    );
}

#[test]
fn fax_strips_have_one_bit() {
    // White is 0 in TIFF fax data, and the photometric tag says so too.
    let bits = [0b0011_0000_u8, 0b1111_0000];
    let strip = encode_ccitt_g4(&bits, 8, 2).unwrap();
    let data = file(
        &[
            (256, &[8]),
            (257, &[2]),
            (258, &[1]),
            (259, &[4]),
            (262, &[0]),
        ],
        &strip,
    );
    let image = read(&data);
    assert_eq!(image.bits_per_component, 1);
    assert_eq!(image.data, bits.map(|byte| !byte));
}

#[test]
fn jpeg_strips_are_decoded() {
    let mut picture =
        ImageData::new(16, 16, 8, SampleModel::Rgb, AlphaMode::None, 1 << 20).unwrap();
    for pixel in picture.data.as_chunks_mut::<3>().0 {
        pixel.copy_from_slice(&[200, 30, 90]);
    }
    let strip = encode::jpeg(&picture, 95).unwrap();
    for compression in [&[7_u16], &[6]] {
        let data = file(
            &[
                (256, &[16]),
                (257, &[16]),
                (258, &[8, 8, 8]),
                (259, compression),
                (262, &[6]),
                (277, &[3]),
            ],
            &strip,
        );
        let image = read(&data);
        assert!(image.data[0].abs_diff(200) < 5 && image.data[1].abs_diff(30) < 5);
    }
}

#[test]
fn subsampled_chroma_is_spread() {
    let data = file(
        &[
            (256, &[2]),
            (257, &[2]),
            (258, &[8, 8, 8]),
            (262, &[6]),
            (277, &[3]),
            (530, &[2, 2]),
        ],
        &[10, 20, 30, 40, 128, 128],
    );
    assert_eq!(
        read(&data).data,
        [10, 10, 10, 20, 20, 20, 30, 30, 30, 40, 40, 40]
    );
}

#[test]
fn signed_lab_is_offset() {
    let data = file(
        &[
            (256, &[1]),
            (257, &[1]),
            (258, &[8, 8, 8]),
            (262, &[8]),
            (277, &[3]),
        ],
        &[255, 0, 0xff],
    );
    let image = read(&data);
    assert_eq!(image.model, SampleModel::Lab);
    assert_eq!(image.data, [255, 128, 127]);
}

#[test]
fn floating_point_differences_are_undone() {
    // One 32-bit number, 1.0, in the byte order of predictor 3.
    let one = 1.0_f32.to_be_bytes();
    let mut strip = one;
    for i in 1..4 {
        strip[i] = one[i].wrapping_sub(one[i - 1]);
    }
    let data = file(
        &[
            (256, &[1]),
            (257, &[1]),
            (258, &[32]),
            (259, &[8]),
            (262, &[1]),
            (317, &[3]),
            (339, &[3]),
        ],
        &encode_flate(&strip, 6),
    );
    assert_eq!(read(&data).data, [255, 255]);
}

#[test]
fn damaged_files_do_not_panic() {
    let good = file(
        &[
            (256, &[4]),
            (257, &[4]),
            (258, &[8, 8, 8]),
            (259, &[5]),
            (262, &[6]),
            (277, &[3]),
            (278, &[2]),
        ],
        &[1, 2, 3, 4, 5, 6],
    );
    let options = DecodeOptions {
        limit: 1 << 16,
        ..DecodeOptions::default()
    };
    for at in 0..good.len() {
        let _ = decode(&good[..at], &options);
        for value in [0, 1, 2, 6, 7, 0x80, 0xff] {
            let mut bad = good.clone();
            bad[at] = value;
            let _ = decode(&bad, &options);
        }
    }
    // A directory whose next directory is itself.
    let mut looping = good;
    let end = looping.len() - 6 - 4;
    let start = looping[4..8].to_vec();
    looping[end..end + 4].copy_from_slice(&start);
    assert_eq!(info(&looping).unwrap().frames, 1);
}
