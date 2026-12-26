//! 1D linear barcode encoding, scanline run-length extraction, and decoding.

pub(crate) mod codabar;
pub(crate) mod code128;
pub(crate) mod code39;
pub(crate) mod code93;
pub(crate) mod databar;
pub(crate) mod dx_film_edge;
pub(crate) mod ean_upc;
pub(crate) mod itf;

use std::cmp::Reverse;
use std::str;

use rupdf_core::{Point, Quad};

use crate::image::BitMatrix;
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
    ScanEffort, SymbolGeometry, SymbolOrientation,
};

/// A single dark or light horizontal run along a scanline.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    /// Starting x pixel coordinate (inclusive).
    pub(crate) start: u32,
    /// Width in pixels.
    pub(crate) len: u32,
    /// `true` for a dark bar, `false` for a light space.
    pub(crate) dark: bool,
}

/// Decoded 1D candidate from a single horizontal scanline.
#[derive(Debug, Clone)]
pub(crate) struct RowDecode {
    pub(crate) format: BarcodeFormat,
    pub(crate) text: String,
    pub(crate) raw_bytes: Vec<u8>,
    pub(crate) start_x: f32,
    pub(crate) end_x: f32,
    pub(crate) reversed: bool,
    pub(crate) addon: Option<String>,
}

/// Dispatches 1D linear encoding for all 13 linear symbologies.
pub(crate) fn encode_linear(
    format: BarcodeFormat,
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let text = str::from_utf8(payload).map_err(|_| {
        BarcodeError::invalid_input(format, "linear symbology requires UTF-8/ASCII text")
    })?;
    match format {
        BarcodeFormat::Codabar => codabar::encode(text, options),
        BarcodeFormat::Code39 => code39::encode(text, options),
        BarcodeFormat::Code93 => code93::encode(text, options),
        BarcodeFormat::Code128 => code128::encode(text, options),
        BarcodeFormat::Itf => itf::encode(text, options),
        BarcodeFormat::Ean8 => ean_upc::encode_ean8(text, options),
        BarcodeFormat::Ean13 => ean_upc::encode_ean13(text, options),
        BarcodeFormat::UpcA => ean_upc::encode_upca(text, options),
        BarcodeFormat::UpcE => ean_upc::encode_upce(text, options),
        BarcodeFormat::DataBar => databar::encode_databar(text, options),
        BarcodeFormat::DataBarLimited => databar::encode_databar_limited(text, options),
        BarcodeFormat::DataBarExpanded => databar::encode_databar_expanded(text, options),
        BarcodeFormat::DxFilmEdge => dx_film_edge::encode(text, options),
        _ => Err(BarcodeError::InvalidOptions(format!(
            "{} is not a 1D linear symbology",
            format.canonical_name()
        ))),
    }
}

/// Builds a 1-row [`BarcodeSymbol`] from a sequence of `0`/`1` bar modules.
pub(crate) fn linear_symbol(
    format: BarcodeFormat,
    modules: Vec<u8>,
    hri_text: String,
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let width = u32::try_from(modules.len())
        .map_err(|_| BarcodeError::LimitExceeded("linear symbol width"))?;
    let bar_h = options.bar_height.max(1);
    BarcodeSymbol::new(
        format,
        width,
        1,
        SymbolGeometry::LinearBars {
            bar_height_modules: bar_h,
        },
        modules,
        hri_text,
        None,
        None,
        options,
    )
}

/// Appends `widths` (alternating bar/space widths starting with `start_dark`) into `out`.
pub(crate) fn push_widths(out: &mut Vec<u8>, widths: &[u8], start_dark: bool) {
    let mut dark = start_dark;
    for &w in widths {
        for _ in 0..w {
            out.push(u8::from(dark));
        }
        dark = !dark;
    }
}

/// Extracts all alternating dark/light runs from row `y` of `matrix`.
pub(crate) fn extract_runs(matrix: &BitMatrix, y: u32) -> Vec<Run> {
    let w = matrix.width;
    if w == 0 || y >= matrix.height {
        return Vec::new();
    }
    let mut runs = Vec::new();
    let mut cur_dark = matrix.get(0, y);
    let mut start = 0_u32;
    for x in 1..w {
        let dark = matrix.get(x, y);
        if dark != cur_dark {
            runs.push(Run {
                start,
                len: x - start,
                dark: cur_dark,
            });
            start = x;
            cur_dark = dark;
        }
    }
    runs.push(Run {
        start,
        len: w - start,
        dark: cur_dark,
    });
    runs
}

/// Normalizes a slice of `runs` whose module widths should sum to `total_modules`.
///
/// Returns `Some(widths)` if every scaled element is within `max_err` of its integer width
/// and the rounded widths sum exactly to `total_modules`.
pub(crate) fn normalize_fixed_widths<const N: usize>(
    runs: &[Run],
    total_modules: u32,
    max_err: f32,
) -> Option<[u8; N]> {
    if runs.len() < N {
        return None;
    }
    let pixel_sum: u32 = runs[..N].iter().map(|r| r.len).sum();
    if pixel_sum < total_modules {
        return None;
    }
    let unit = pixel_sum as f32 / total_modules as f32;
    let mut out = [0_u8; N];
    let mut sum = 0_u32;
    for i in 0..N {
        let exact = runs[i].len as f32 / unit;
        let rounded = exact.round().max(1.0);
        if (exact - rounded).abs() > max_err {
            return None;
        }
        let val = rounded as u8;
        out[i] = val;
        sum += u32::from(val);
    }
    if sum == total_modules {
        Some(out)
    } else {
        None
    }
}

/// Checks whether a quiet zone of at least `min_px` light pixels exists before `bar_run_idx`.
pub(crate) fn has_quiet_zone_before(runs: &[Run], bar_run_idx: usize, min_px: f32) -> bool {
    if bar_run_idx == 0 {
        return min_px <= 1.0;
    }
    let prev = runs[bar_run_idx - 1];
    !prev.dark && prev.len as f32 >= min_px
}

/// Checks whether a quiet zone of at least `min_px` light pixels exists after `end_run_idx`.
pub(crate) fn has_quiet_zone_after(runs: &[Run], end_run_idx: usize, min_px: f32) -> bool {
    if end_run_idx >= runs.len() {
        return min_px <= 1.0;
    }
    let next = runs[end_run_idx];
    !next.dark && next.len as f32 >= min_px
}

/// Scans an upright binary image across horizontal scanlines for all enabled 1D formats,
/// aggregating multi-row detections into tight bounding [`Quad`]s.
pub(crate) fn decode_matrix_1d(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    let any_1d = BarcodeFormat::SUPPORTED
        .iter()
        .any(|&f| f.is_linear() && options.allows(f));
    if !any_1d || matrix.width < 16 || matrix.height < 1 {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    if options.allows(BarcodeFormat::DxFilmEdge) {
        for item in dx_film_edge::detect_and_decode(matrix, options)? {
            if results.len() >= options.max_results {
                return Ok(results);
            }
            results.push(item);
        }
    }

    let step: u32 = match options.effort {
        ScanEffort::Fast => (matrix.height / 15).max(1),
        ScanEffort::Normal => (matrix.height / 35).max(1),
        ScanEffort::TryHarder => (matrix.height / 80).max(1),
    };

    // Track detections across scanlines to merge into tight vertical bounds.
    struct Track {
        format: BarcodeFormat,
        text: String,
        raw_bytes: Vec<u8>,
        min_x: f32,
        max_x: f32,
        min_y: f32,
        max_y: f32,
        reversed: bool,
        addon: Option<String>,
        hits: u32,
    }
    let mut tracks: Vec<Track> = Vec::new();

    let mut y = step / 2;
    if y >= matrix.height {
        y = matrix.height / 2;
    }
    let mut scan_idx = 0_usize;
    while y < matrix.height {
        if scan_idx % 8 == 0 {
            options.cancel.check()?;
        }
        scan_idx += 1;
        let runs = extract_runs(matrix, y);
        if runs.len() >= 11 {
            let row_hits = decode_scanline(&runs, matrix.width, options);
            for hit in row_hits {
                let yf = y as f32;
                let merged = tracks.iter_mut().find(|t| {
                    t.format == hit.format
                        && t.text == hit.text
                        && t.addon == hit.addon
                        && (t.min_x - hit.start_x).abs() <= 24.0
                        && (t.max_x - hit.end_x).abs() <= 24.0
                        && yf - t.max_y <= (step * 4 + 8) as f32
                });
                if let Some(track) = merged {
                    track.min_x = track.min_x.min(hit.start_x);
                    track.max_x = track.max_x.max(hit.end_x);
                    track.min_y = track.min_y.min(yf);
                    track.max_y = track.max_y.max(yf);
                    track.hits += 1;
                } else if tracks.len() < options.max_results.saturating_mul(4).max(16) {
                    tracks.push(Track {
                        format: hit.format,
                        text: hit.text,
                        raw_bytes: hit.raw_bytes,
                        min_x: hit.start_x,
                        max_x: hit.end_x,
                        min_y: yf,
                        max_y: yf,
                        reversed: hit.reversed,
                        addon: hit.addon,
                        hits: 1,
                    });
                }
            }
        }
        y = y.saturating_add(step);
    }

    // Prefer higher-confidence tracks (more scanline hits, stronger checksum symbologies).
    tracks.sort_by_key(|track| Reverse(track.hits));
    for track in tracks {
        let y0 = track.min_y;
        let y1 = (track.max_y + 1.0).min(matrix.height as f32);
        let quad = Quad {
            ul: Point::new(track.min_x, y0),
            ur: Point::new(track.max_x, y0),
            ll: Point::new(track.min_x, y1),
            lr: Point::new(track.max_x, y1),
        };
        let orientation = if track.reversed {
            SymbolOrientation::Deg180
        } else {
            SymbolOrientation::Deg0
        };
        results.push(DecodedBarcode {
            format: track.format,
            text: track.text,
            raw_bytes: track.raw_bytes,
            quad,
            orientation,
            ecc_level: None,
            version: None,
            eci: None,
            addon: track.addon,
            errors_corrected: 0,
        });
        if results.len() >= options.max_results {
            break;
        }
    }

    // Multi-row stacked GS1 DataBar variants when single-row scan did not already hit.
    if results.len() < options.max_results
        && options.allows(BarcodeFormat::DataBar)
        && !results.iter().any(|r| r.format == BarcodeFormat::DataBar)
        && let Some(hit) = databar::decode_stacked_databar(matrix, options)?
    {
        results.push(hit);
    }
    if results.len() < options.max_results
        && options.allows(BarcodeFormat::DataBarExpanded)
        && !results
            .iter()
            .any(|r| r.format == BarcodeFormat::DataBarExpanded)
        && let Some(hit) = databar::decode_stacked_expanded(matrix, options)?
    {
        results.push(hit);
    }

    Ok(results)
}

/// Runs all enabled 1D format decoders on a single scanline (both forward and reversed).
fn decode_scanline(runs: &[Run], width: u32, options: &DecodeOptions) -> Vec<RowDecode> {
    let mut out = Vec::new();
    let try_dir = |slice: &[Run], reversed: bool, out: &mut Vec<RowDecode>| {
        let fix_coords = |mut hit: RowDecode| -> RowDecode {
            if reversed {
                let w = width as f32;
                let s = w - hit.end_x;
                let e = w - hit.start_x;
                hit.start_x = s.max(0.0);
                hit.end_x = e.min(w);
                hit.reversed = true;
            }
            hit
        };

        // Strong checksummed symbologies first to prevent false positives on subsets.
        if options.allows(BarcodeFormat::Code128)
            && let Some(hit) = code128::decode_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::Code93)
            && let Some(hit) = code93::decode_row(slice, options.ascii)
        {
            out.push(fix_coords(hit));
        }
        if (options.allows(BarcodeFormat::Ean13) || options.allows(BarcodeFormat::UpcA))
            && let Some(hit) = ean_upc::decode_ean13_or_upca_row(slice, options)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::Ean8)
            && let Some(hit) = ean_upc::decode_ean8_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::UpcE)
            && let Some(hit) = ean_upc::decode_upce_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::DataBar)
            && let Some(hit) = databar::decode_databar_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::DataBarLimited)
            && let Some(hit) = databar::decode_databar_limited_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::DataBarExpanded)
            && let Some(hit) = databar::decode_databar_expanded_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::Code39)
            && let Some(hit) =
                code39::decode_row(slice, options.verify_code39_checksum, options.ascii)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::Codabar)
            && let Some(hit) = codabar::decode_row(slice)
        {
            out.push(fix_coords(hit));
        }
        if options.allows(BarcodeFormat::Itf)
            && let Some(hit) = itf::decode_row(slice)
        {
            out.push(fix_coords(hit));
        }
    };

    try_dir(runs, false, &mut out);
    if out.is_empty() {
        let rev: Vec<Run> = runs
            .iter()
            .rev()
            .map(|r| Run {
                start: width.saturating_sub(r.start + r.len),
                len: r.len,
                dark: r.dark,
            })
            .collect();
        try_dir(&rev, true, &mut out);
    }
    out
}
