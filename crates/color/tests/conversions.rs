//! Conversions with known results, round trips, and hostile input.

use std::sync::Arc;
use std::thread;

use rupdf_color::{
    BlackPoint, ColorParams, ColorSpace, Converter, ExtraChannels, IccVersion, RenderingIntent,
    TintTransform,
};

const D50: [f32; 3] = [0.9642, 1.0, 0.8249];

fn convert(from: &ColorSpace, to: &ColorSpace, color: &[f32]) -> Vec<f32> {
    convert_with(from, to, color, ColorParams::default())
}

fn convert_with(
    from: &ColorSpace,
    to: &ColorSpace,
    color: &[f32],
    params: ColorParams,
) -> Vec<f32> {
    let mut out = vec![0.0; to.components()];
    Converter::new(from, to, params)
        .expect("spaces are not nested deeply")
        .convert(color, &mut out);
    out
}

fn assert_close(got: &[f32], want: &[f32], tolerance: f32) {
    assert_eq!(got.len(), want.len());
    for (a, b) in got.iter().zip(want) {
        assert!((a - b).abs() <= tolerance, "{got:?} should be {want:?}");
    }
}

fn lab() -> ColorSpace {
    ColorSpace::lab(D50, [0.0; 3], [-128.0, 127.0, -128.0, 127.0])
}

struct Darken;

impl TintTransform for Darken {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        output.fill(0.0);
        if let (Some(ink), Some(black)) = (input.first(), output.last_mut()) {
            *black = *ink;
        }
    }
}

/// A version 2 CMYK profile whose only table gives a gray for each corner of the ink cube.
fn cmyk_profile() -> Vec<u8> {
    let mut table = b"mft1\0\0\0\0\x04\x03\x02\0".to_vec();
    table.extend([0; 36]);
    for _ in 0..4 {
        table.extend(0..=255_u8);
    }
    for corner in 0..16_u8 {
        let mut light = 255.0_f32;
        for (bit, passed) in [(8, 0.7), (4, 0.6), (2, 0.9), (1, 0.1)] {
            if corner & bit != 0 {
                light *= passed;
            }
        }
        table.extend([light as u8, 128, 128]);
    }
    for _ in 0..3 {
        table.extend(0..=255_u8);
    }

    let mut profile = vec![0; 128];
    profile[8] = 2;
    profile[12..24].copy_from_slice(b"prtrCMYKLab ");
    profile[36..40].copy_from_slice(b"acsp");
    profile.extend(1_u32.to_be_bytes());
    profile.extend(b"A2B0");
    profile.extend(144_u32.to_be_bytes());
    profile.extend((table.len() as u32).to_be_bytes());
    profile.extend(table);
    profile
}

#[test]
fn srgb_primaries_in_lab() {
    let rgb = ColorSpace::device_rgb();
    // Published D50 values for sRGB red, green and blue.
    let known = [
        ([1.0, 0.0, 0.0], [54.29, 80.81, 69.89]),
        ([0.0, 1.0, 0.0], [87.82, -79.29, 80.99]),
        ([0.0, 0.0, 1.0], [29.57, 68.30, -112.03]),
    ];
    for (color, expected) in known {
        assert_close(&convert(&rgb, &lab(), &color), &expected, 0.1);
    }
}

#[test]
fn mid_gray() {
    let gray = ColorSpace::device_gray();
    assert_close(&convert(&gray, &lab(), &[0.5]), &[53.39, 0.0, 0.0], 0.05);
    let back = convert(&lab(), &gray, &[53.39, 0.0, 0.0]);
    assert_close(&back, &[0.5], 1e-3);
}

#[test]
fn white_and_black_survive_everywhere() {
    let white = [0.9505, 1.0, 1.089];
    let spaces = [
        ColorSpace::device_gray(),
        ColorSpace::device_rgb(),
        ColorSpace::device_bgr(),
        ColorSpace::device_cmyk(),
        lab(),
        ColorSpace::cal_gray(white, [0.0; 3], 1.8),
    ];
    let rgb = ColorSpace::device_rgb();
    for from in [ColorSpace::device_gray(), rgb.clone()] {
        for to in &spaces {
            for level in [0.0, 1.0] {
                let there = convert(&from, to, &vec![level; from.components()]);
                let back = convert(to, &rgb, &there);
                assert_close(&back, &[level; 3], 2e-3);
            }
        }
    }
}

#[test]
fn muted_colors_survive_cmyk() {
    let (rgb, cmyk) = (ColorSpace::device_rgb(), ColorSpace::device_cmyk());
    for color in [
        [0.5, 0.5, 0.5],
        [0.8, 0.6, 0.5],
        [0.4, 0.5, 0.45],
        [0.6, 0.6, 0.7],
    ] {
        let inks = convert(&rgb, &cmyk, &color);
        assert!(inks.iter().all(|v| (0.0..=1.0).contains(v)), "{inks:?}");
        assert_close(&convert(&cmyk, &rgb, &inks), &color, 0.02);
    }
}

#[test]
fn calibrated_srgb_is_close_to_device_rgb() {
    let matrix = [
        0.4124, 0.2126, 0.0193, 0.3576, 0.7152, 0.1192, 0.1805, 0.0722, 0.9505,
    ];
    let cal = ColorSpace::cal_rgb([0.9505, 1.0, 1.089], [0.0; 3], [2.2; 3], matrix);
    let color = [0.7, 0.3, 0.5];
    assert_close(
        &convert(&cal, &ColorSpace::device_rgb(), &color),
        &color,
        0.02,
    );
}

#[test]
fn table_profile_with_and_without_black_point() {
    let cmyk = ColorSpace::from_icc(&cmyk_profile(), 4).expect("valid profile");
    let rgb = ColorSpace::device_rgb();
    assert_close(&convert(&cmyk, &rgb, &[0.0; 4]), &[1.0; 3], 0.01);
    assert_close(&convert(&cmyk, &rgb, &[1.0; 4]), &[0.0; 3], 0.01);
    let plain = ColorParams {
        black_point: BlackPoint::Off,
        ..ColorParams::default()
    };
    let dark = convert_with(&cmyk, &rgb, &[1.0; 4], plain);
    assert!(dark.iter().all(|v| *v > 0.02), "{dark:?}");

    // Black ink alone: L* is a tenth of the scale.
    let black = convert_with(&cmyk, &lab(), &[0.0, 0.0, 0.0, 1.0], plain);
    assert_close(&black, &[9.8, 0.0, 0.0], 0.1);
}

#[test]
fn a_profile_without_an_output_table_can_be_a_destination() {
    let cmyk = ColorSpace::from_icc(&cmyk_profile(), 4).expect("valid profile");
    let plain = ColorParams {
        black_point: BlackPoint::Off,
        ..ColorParams::default()
    };
    let inks = convert_with(&lab(), &cmyk, &[60.0, 0.0, 0.0], plain);
    let back = convert_with(&cmyk, &lab(), &inks, plain);
    assert!((back[0] - 60.0).abs() < 0.5, "{inks:?} gave {back:?}");
}

#[test]
fn damaged_table_profiles_never_panic() {
    let good = cmyk_profile();
    let rgb = ColorSpace::device_rgb();
    for length in (0..good.len()).step_by(7) {
        let result = ColorSpace::from_icc_or_device(&good[..length], 4);
        let (space, warnings) = result.expect("device CMYK is available");
        assert!(!warnings.is_empty());
        convert(&space, &rgb, &[0.5; 4]);
    }
}

#[test]
fn separations_go_through_their_alternate_space() {
    let cmyk = ColorSpace::device_cmyk();
    let spot =
        |name: &str| ColorSpace::separation(vec![name.to_owned()], cmyk.clone(), Arc::new(Darken));
    // Straight to the same space, without losing the choice of ink.
    assert_eq!(convert(&spot("Dark"), &cmyk, &[0.3]), [0.0, 0.0, 0.0, 0.3]);
    let rgb = ColorSpace::device_rgb();
    assert_close(&convert(&spot("All"), &rgb, &[0.25]), &[0.75; 3], 1e-6);
    assert_close(&convert(&spot("None"), &rgb, &[1.0]), &[1.0; 3], 1e-3);
    // Back into the ink.
    let tint = convert(&ColorSpace::device_gray(), &spot("Dark"), &[0.4]);
    assert_close(&tint, &[0.6], 0.01);
}

#[test]
fn rows_match_single_colors() {
    let spaces = [
        ColorSpace::device_gray(),
        ColorSpace::device_rgb(),
        ColorSpace::device_cmyk(),
        lab(),
    ];
    for from in &spaces {
        for to in &spaces {
            let converter =
                Converter::new(from, to, ColorParams::default()).expect("simple spaces");
            let input = vec![0_u8; from.components()];
            let mut row = vec![7; to.components()];
            converter.convert_samples_8(&input, &mut row);
            let wide_input = vec![0_u16; from.components()];
            let mut wide = vec![7; to.components()];
            converter.convert_samples_16(&wide_input, &mut wide);

            let lowest: Vec<f32> = (0..from.components())
                .map(|c| from.component_range(c).0)
                .collect();
            let exact = convert(from, to, &lowest);
            for (c, value) in exact.iter().enumerate() {
                let (lo, hi) = to.component_range(c);
                let fraction = (value - lo) / (hi - lo);
                assert!((f32::from(row[c]) / 255.0 - fraction).abs() < 0.01);
                assert!((f32::from(wide[c]) / 65535.0 - fraction).abs() < 0.01);
            }
        }
    }
}

#[test]
fn alpha_is_kept_added_or_dropped() {
    let (gray, rgb) = (ColorSpace::device_gray(), ColorSpace::device_rgb());
    let converter = Converter::new(&gray, &rgb, ColorParams::default()).expect("simple spaces");
    let extra = |source, destination| ExtraChannels {
        source,
        destination,
    };
    let mut out = [0; 8];
    converter.convert_pixels_8(&[10, 20, 30, 40], &mut out, extra(1, 1));
    assert_eq!(out, [10, 10, 10, 20, 30, 30, 30, 40]);
    converter.convert_pixels_8(&[10, 30], &mut out, extra(0, 1));
    assert_eq!(out, [10, 10, 10, 255, 30, 30, 30, 255]);
    let mut out = [0; 6];
    converter.convert_pixels_8(&[10, 20, 30, 40], &mut out, extra(1, 0));
    assert_eq!(out, [10, 10, 10, 30, 30, 30]);
}

#[test]
fn indexed_rows_use_samples_as_indexes() {
    let table = vec![255, 0, 0, 0, 0, 255];
    let space = ColorSpace::indexed(ColorSpace::device_rgb(), 1, table);
    let rgb = ColorSpace::device_rgb();
    let converter = Converter::new(&space, &rgb, ColorParams::default()).expect("simple spaces");
    let mut out = [0; 9];
    // Indexes past the end mean the last entry.
    converter.convert_samples_8(&[0, 1, 200], &mut out);
    assert_eq!(out, [255, 0, 0, 0, 0, 255, 0, 0, 255]);
}

#[test]
fn bad_numbers_and_lengths_are_harmless() {
    let spaces = [
        ColorSpace::device_gray(),
        ColorSpace::device_rgb(),
        ColorSpace::device_cmyk(),
        lab(),
        ColorSpace::from_icc(&cmyk_profile(), 4).expect("valid profile"),
    ];
    for from in &spaces {
        for to in &spaces {
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30] {
                let out = convert(from, to, &[bad; 4]);
                for (c, value) in out.iter().enumerate() {
                    let (lo, hi) = to.component_range(c);
                    assert!((lo..=hi).contains(value), "{from:?} to {to:?}: {out:?}");
                }
            }
            let converter =
                Converter::new(from, to, ColorParams::default()).expect("simple spaces");
            converter.convert(&[], &mut []);
            converter.convert(&[0.5], &mut [0.0]);
            converter.convert_samples_8(&[1, 2], &mut [0]);
        }
    }
}

#[test]
fn threads_agree() {
    let (cmyk, rgb) = (ColorSpace::device_cmyk(), ColorSpace::device_rgb());
    let params = ColorParams {
        intent: RenderingIntent::Perceptual,
        ..ColorParams::default()
    };
    let converter = Converter::new(&cmyk, &rgb, params).expect("simple spaces");
    let input: Vec<u8> = (0..4000_u32).map(|i| (i * 37 % 251) as u8).collect();
    let run = || {
        let mut out = vec![0; 3000];
        converter.convert_samples_8(&input, &mut out);
        out
    };
    let results: Vec<Vec<u8>> = thread::scope(|scope| {
        let workers: Vec<_> = (0..4).map(|_| scope.spawn(run)).collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("no panic"))
            .collect()
    });
    assert!(results.iter().all(|r| *r == results[0]));
}

#[test]
fn embedded_profiles_mean_the_same_color() {
    let rgb = ColorSpace::device_rgb();
    for version in [IccVersion::V2, IccVersion::V4] {
        let profile = rgb.to_icc(version).expect("sRGB can be described");
        let icc = ColorSpace::from_icc(&profile, 3).expect("our own profile");
        for color in [[0.0; 3], [1.0; 3], [0.2, 0.5, 0.8]] {
            assert_close(&convert(&icc, &rgb, &color), &color, 2e-3);
            assert_close(&convert(&rgb, &icc, &color), &color, 2e-3);
        }
    }
}
