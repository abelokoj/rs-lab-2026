//! SMPTE 254M 35mm `DX Film Edge` 2-track clock and data barcode encoder and decoder.
//!
//! Encodes product (`0..=127`), generation/specifier (`0..=15`), and optional 6-bit frame number
//! (`0..=63`) with half-frame `A` offset flag into two vertically stacked horizontal tracks:
//! - **Clock track:** 5-module lead bar, alternating 1-module spaces and bars, and 3-module end
//!   bar (31 modules when frame number is present, 23 modules without frame number).
//! - **Data track:** 5-module `[1, 1, 1, 1, 1]` start pattern, 23 or 15 binary data/separator/even-parity
//!   modules aligned 1:1 with the clock track, and 3-module `[1, 1, 1]` stop pattern.

use rupdf_core::{Point, Quad};

use crate::image::BitMatrix;
use crate::oned::{
    Run, extract_runs, has_quiet_zone_after, has_quiet_zone_before, normalize_fixed_widths,
    push_widths,
};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EncodeOptions,
    ScanEffort, SymbolGeometry, SymbolOrientation,
};

/// Clock track pattern with frame number (25 alternating elements, 31 modules total).
const CLOCK_FN: [u8; 25] = [
    5, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3,
];

/// Clock track pattern without frame number (17 alternating elements, 23 modules total).
const CLOCK_NO_FN: [u8; 17] = [5, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3];

/// Data track start pattern (`B, S, B, S, B`, 5 modules).
const DATA_START: [u8; 5] = [1, 1, 1, 1, 1];

/// Data track stop pattern (`B, S, B`, 3 modules).
const DATA_STOP: [u8; 3] = [1, 1, 1];

/// Parsed SMPTE 254M DX Film Edge payload fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DxPayload {
    product: u8,
    generation: u8,
    frame: Option<(u8, bool)>,
}

impl DxPayload {
    fn parse(text: &str) -> Result<Self, BarcodeError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::DxFilmEdge,
                "DX Film Edge payload cannot be empty",
            ));
        }
        let (prod_gen, frame_part) = match trimmed.split_once('/') {
            Some((left, right)) => (left, Some(right)),
            None => (trimmed, None),
        };
        let Some((prod_str, gen_str)) = prod_gen.split_once('-') else {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::DxFilmEdge,
                "expected '<product>-<generation>' or '<product>-<generation>/<frame>[A]'",
            ));
        };
        let product: u8 = prod_str.parse().map_err(|_| {
            BarcodeError::invalid_input(
                BarcodeFormat::DxFilmEdge,
                "product number must be an integer in 0..=127",
            )
        })?;
        if product > 127 {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::DxFilmEdge,
                "product number exceeds 7-bit maximum (127)",
            ));
        }
        let generation: u8 = gen_str.parse().map_err(|_| {
            BarcodeError::invalid_input(
                BarcodeFormat::DxFilmEdge,
                "generation number must be an integer in 0..=15",
            )
        })?;
        if generation > 15 {
            return Err(BarcodeError::invalid_input(
                BarcodeFormat::DxFilmEdge,
                "generation number exceeds 4-bit maximum (15)",
            ));
        }
        let frame = if let Some(raw_frame) = frame_part {
            let (digits, half_a) = if let Some(stripped) = raw_frame
                .strip_suffix('A')
                .or_else(|| raw_frame.strip_suffix('a'))
            {
                (stripped, true)
            } else {
                (raw_frame, false)
            };
            let frame_nr: u8 = digits.parse().map_err(|_| {
                BarcodeError::invalid_input(
                    BarcodeFormat::DxFilmEdge,
                    "frame number must be an integer in 0..=63 optionally suffixed with 'A'",
                )
            })?;
            if frame_nr > 63 {
                return Err(BarcodeError::invalid_input(
                    BarcodeFormat::DxFilmEdge,
                    "frame number exceeds 6-bit maximum (63)",
                ));
            }
            Some((frame_nr, half_a))
        } else {
            None
        };
        Ok(Self {
            product,
            generation,
            frame,
        })
    }

    fn format_canonical(self) -> String {
        match self.frame {
            Some((frame_nr, true)) => format!("{}-{}/{frame_nr}A", self.product, self.generation),
            Some((frame_nr, false)) => format!("{}-{}/{frame_nr}", self.product, self.generation),
            None => format!("{}-{}", self.product, self.generation),
        }
    }
}

/// Encodes `text` (`"<product>-<gen>"` or `"<product>-<gen>/<frame>[A]"`) as a 2-track
/// SMPTE 254M `DX Film Edge` [`BarcodeSymbol`].
pub(crate) fn encode(text: &str, options: &EncodeOptions) -> Result<BarcodeSymbol, BarcodeError> {
    let parsed = DxPayload::parse(text)?;
    let has_frame = parsed.frame.is_some();
    let width = if has_frame { 31_usize } else { 23_usize };

    let mut clock_row = Vec::with_capacity(width);
    if has_frame {
        push_widths(&mut clock_row, &CLOCK_FN, true);
    } else {
        push_widths(&mut clock_row, &CLOCK_NO_FN, true);
    }

    let mut data_row = Vec::with_capacity(width);
    push_widths(&mut data_row, &DATA_START, true);

    let data_len = if has_frame { 23_usize } else { 15_usize };
    let mut data_bits = Vec::with_capacity(data_len);
    // Bit 0: white separator.
    data_bits.push(0_u8);
    // Bits 1..=7: 7-bit product number MSB-first.
    for shift in (0..7).rev() {
        data_bits.push((parsed.product >> shift) & 1);
    }
    // Bit 8: white separator.
    data_bits.push(0_u8);
    // Bits 9..=12: 4-bit generation number MSB-first.
    for shift in (0..4).rev() {
        data_bits.push((parsed.generation >> shift) & 1);
    }
    if let Some((frame_nr, half_a)) = parsed.frame {
        // Bits 13..=18: 6-bit frame number MSB-first.
        for shift in (0..6).rev() {
            data_bits.push((frame_nr >> shift) & 1);
        }
        // Bit 19: half-frame 'A' offset flag.
        data_bits.push(u8::from(half_a));
        // Bit 20: white separator.
        data_bits.push(0_u8);
    }
    // Even parity over data_bits[0..data_len - 2].
    let signal_sum: u8 = data_bits.iter().copied().sum();
    data_bits.push(signal_sum & 1);
    // Trailing white separator before stop pattern.
    data_bits.push(0_u8);
    debug_assert_eq!(data_bits.len(), data_len);

    data_row.extend_from_slice(&data_bits);
    push_widths(&mut data_row, &DATA_STOP, true);
    debug_assert_eq!(data_row.len(), width);

    // 2-row clock track + 1-row white separator + 2-row data track = 5 module rows total,
    // keeping vertical separation <= 3.5 modules so multi-row scanners pair clock and data tracks.
    let clock_h = 2_usize;
    let gap_h = 1_usize;
    let data_h = 2_usize;
    let total_h = clock_h + gap_h + data_h;
    let mut modules = vec![0_u8; width * total_h];
    for r in 0..clock_h {
        modules[r * width..(r + 1) * width].copy_from_slice(&clock_row);
    }
    for r in (clock_h + gap_h)..total_h {
        modules[r * width..(r + 1) * width].copy_from_slice(&data_row);
    }

    let hri = parsed.format_canonical();
    BarcodeSymbol::new(
        BarcodeFormat::DxFilmEdge,
        width as u32,
        total_h as u32,
        SymbolGeometry::SquareModules,
        modules,
        hri,
        None,
        Some(if has_frame {
            String::from("31-module")
        } else {
            String::from("23-module")
        }),
        options,
    )
}

#[derive(Debug, Clone, Copy)]
struct ClockCandidate {
    has_frame: bool,
    y: f32,
    x_start: f32,
    x_end: f32,
    module_size: f32,
    reversed: bool,
}

fn find_clocks_on_row(runs: &[Run], y: u32, width: u32) -> Vec<ClockCandidate> {
    let mut out = Vec::new();
    let scan_dir = |slice: &[Run], reversed: bool, out: &mut Vec<ClockCandidate>| {
        for idx in 0..slice.len() {
            if !slice[idx].dark {
                continue;
            }
            if slice.len() >= idx + 25
                && let Some(w) = normalize_fixed_widths::<25>(&slice[idx..], 31, 0.45)
                && w == CLOCK_FN
            {
                let px_start = slice[idx].start as f32;
                let last = slice[idx + 24];
                let px_end = (last.start + last.len) as f32;
                let unit = (px_end - px_start) / 31.0;
                if has_quiet_zone_before(slice, idx, unit * 0.5)
                    && has_quiet_zone_after(slice, idx + 25, unit * 0.5)
                {
                    let (x_start, x_end) = if reversed {
                        (width as f32 - px_end, width as f32 - px_start)
                    } else {
                        (px_start, px_end)
                    };
                    out.push(ClockCandidate {
                        has_frame: true,
                        y: y as f32,
                        x_start,
                        x_end,
                        module_size: unit,
                        reversed,
                    });
                }
            }
            if slice.len() >= idx + 17
                && let Some(w) = normalize_fixed_widths::<17>(&slice[idx..], 23, 0.45)
                && w == CLOCK_NO_FN
            {
                let px_start = slice[idx].start as f32;
                let last = slice[idx + 16];
                let px_end = (last.start + last.len) as f32;
                let unit = (px_end - px_start) / 23.0;
                if has_quiet_zone_before(slice, idx, unit * 1.5)
                    && has_quiet_zone_after(slice, idx + 17, unit * 1.5)
                {
                    let (x_start, x_end) = if reversed {
                        (width as f32 - px_end, width as f32 - px_start)
                    } else {
                        (px_start, px_end)
                    };
                    out.push(ClockCandidate {
                        has_frame: false,
                        y: y as f32,
                        x_start,
                        x_end,
                        module_size: unit,
                        reversed,
                    });
                }
            }
        }
    };

    scan_dir(runs, false, &mut out);
    let rev: Vec<Run> = runs
        .iter()
        .rev()
        .map(|r| Run {
            start: width.saturating_sub(r.start + r.len),
            len: r.len,
            dark: r.dark,
        })
        .collect();
    scan_dir(&rev, true, &mut out);
    out
}

fn try_decode_data_for_clock(
    runs: &[Run],
    width: u32,
    clock: &ClockCandidate,
) -> Option<(String, Vec<u8>, f32, f32)> {
    let work_runs: Vec<Run> = if clock.reversed {
        runs.iter()
            .rev()
            .map(|r| Run {
                start: width.saturating_sub(r.start + r.len),
                len: r.len,
                dark: r.dark,
            })
            .collect()
    } else {
        runs.to_vec()
    };

    let expected_start = if clock.reversed {
        width as f32 - clock.x_end
    } else {
        clock.x_start
    };
    let expected_end = if clock.reversed {
        width as f32 - clock.x_start
    } else {
        clock.x_end
    };
    let unit = clock.module_size;
    let data_len = if clock.has_frame { 23_usize } else { 15_usize };

    for idx in 0..work_runs.len().saturating_sub(8) {
        if !work_runs[idx].dark {
            continue;
        }
        let sx = work_runs[idx].start as f32;
        if (sx - expected_start).abs() > unit * 1.25 {
            continue;
        }
        if normalize_fixed_widths::<5>(&work_runs[idx..], 5, 0.45) != Some(DATA_START) {
            continue;
        }
        let start_px: u32 = work_runs[idx..idx + 5].iter().map(|r| r.len).sum();
        if ((start_px as f32) / unit - 5.0).abs() > 1.0 {
            continue;
        }
        let mut pos = idx + 5;
        let mut data_bits = Vec::with_capacity(data_len);
        let mut valid_runs = true;
        while pos < work_runs.len() && data_bits.len() < data_len {
            let modules = ((work_runs[pos].len as f32) / unit).round() as isize;
            if !(1..=20).contains(&modules) || data_bits.len() + (modules as usize) > data_len {
                valid_runs = false;
                break;
            }
            let bit = u8::from(work_runs[pos].dark);
            data_bits.resize(data_bits.len() + (modules as usize), bit);
            pos += 1;
        }
        if !valid_runs || data_bits.len() != data_len || pos + 3 > work_runs.len() {
            continue;
        }
        if normalize_fixed_widths::<3>(&work_runs[pos..], 3, 0.45) != Some(DATA_STOP) {
            continue;
        }
        let last = work_runs[pos + 2];
        let ex = (last.start + last.len) as f32;
        if (ex - expected_end).abs() > unit * 1.25 {
            continue;
        }
        if !has_quiet_zone_after(&work_runs, pos + 3, unit * 0.5) {
            continue;
        }

        // Validate mandatory white separators and even parity bit.
        let sep_bad = data_bits[0] != 0
            || data_bits[8] != 0
            || if clock.has_frame {
                data_bits[20] != 0 || data_bits[22] != 0
            } else {
                data_bits[14] != 0
            };
        if sep_bad {
            continue;
        }
        let signal_sum: u8 = data_bits[..data_len - 2].iter().copied().sum();
        if (signal_sum & 1) != data_bits[data_len - 2] {
            continue;
        }

        let read_bits = |offset: usize, count: usize| -> u8 {
            let mut v = 0_u8;
            for &b in &data_bits[offset..offset + count] {
                v = (v << 1) | b;
            }
            v
        };
        let product = read_bits(1, 7);
        let generation = read_bits(9, 4);
        let frame = if clock.has_frame {
            Some((read_bits(13, 6), data_bits[19] != 0))
        } else {
            None
        };
        let payload = DxPayload {
            product,
            generation,
            frame,
        };
        let text = payload.format_canonical();
        let (x0, x1) = if clock.reversed {
            (width as f32 - ex, width as f32 - sx)
        } else {
            (sx, ex)
        };
        return Some((text, data_bits, x0, x1));
    }
    None
}

/// Detects and decodes 2-track SMPTE 254M `DX Film Edge` barcodes in `matrix`.
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    if matrix.width < 23 || matrix.height < 3 {
        return Ok(Vec::new());
    }
    let step: u32 = match options.effort {
        ScanEffort::Fast => (matrix.height / 24).max(1),
        ScanEffort::Normal => (matrix.height / 48).max(1),
        ScanEffort::TryHarder => 1,
    };

    let mut scanned_rows: Vec<(u32, Vec<Run>)> = Vec::new();
    let mut clocks: Vec<ClockCandidate> = Vec::new();

    let mut y = 0_u32;
    while y < matrix.height {
        if scanned_rows.len().is_multiple_of(16) {
            options.cancel.check()?;
        }
        let runs = extract_runs(matrix, y);
        if runs.len() >= 9 {
            for cand in find_clocks_on_row(&runs, y, matrix.width) {
                let dup = clocks.iter_mut().find(|c| {
                    c.has_frame == cand.has_frame
                        && c.reversed == cand.reversed
                        && (c.x_start - cand.x_start).abs() <= cand.module_size * 0.75
                        && (cand.y - c.y).abs() <= cand.module_size * 2.5
                });
                if let Some(existing) = dup {
                    existing.y = (existing.y + cand.y) * 0.5;
                } else {
                    clocks.push(cand);
                }
            }
            scanned_rows.push((y, runs));
        }
        y = y.saturating_add(step);
    }

    if clocks.is_empty() {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    for clock in &clocks {
        let max_dy = (clock.module_size * 5.0).max(4.0);
        let mut best: Option<(String, Vec<u8>, f32, f32, f32, f32)> = None;
        for (ry, runs) in &scanned_rows {
            let yf = *ry as f32;
            let dy = (yf - clock.y).abs();
            if dy < clock.module_size * 0.5 || dy > max_dy {
                continue;
            }
            if let Some((text, raw_bits, x0, x1)) =
                try_decode_data_for_clock(runs, matrix.width, clock)
            {
                if let Some(cur) = &mut best {
                    if cur.0 == text {
                        cur.2 = cur.2.min(x0);
                        cur.3 = cur.3.max(x1);
                        cur.4 = cur.4.min(yf.min(clock.y));
                        cur.5 = cur.5.max(yf.max(clock.y) + 1.0);
                    }
                } else {
                    let y0 = yf.min(clock.y);
                    let y1 = (yf.max(clock.y) + 1.0).min(matrix.height as f32);
                    best = Some((
                        text,
                        raw_bits,
                        x0.min(clock.x_start),
                        x1.max(clock.x_end),
                        y0,
                        y1,
                    ));
                }
            }
        }
        if let Some((text, raw_bytes, x0, x1, y0, y1)) = best {
            let orientation = if clock.reversed {
                SymbolOrientation::Deg180
            } else {
                SymbolOrientation::Deg0
            };
            results.push(DecodedBarcode {
                format: BarcodeFormat::DxFilmEdge,
                text,
                raw_bytes,
                quad: Quad {
                    ul: Point::new(x0, y0),
                    ur: Point::new(x1, y0),
                    ll: Point::new(x0, y1),
                    lr: Point::new(x1, y1),
                },
                orientation,
                ecc_level: None,
                version: Some(if clock.has_frame {
                    String::from("31-module")
                } else {
                    String::from("23-module")
                }),
                eci: None,
                addon: None,
                errors_corrected: 0,
            });
            if results.len() >= options.max_results {
                break;
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dx_payload_parses_all_smpte_254m_forms() {
        assert_eq!(
            DxPayload::parse("115-10/11A")
                .expect("valid")
                .format_canonical(),
            "115-10/11A"
        );
        assert_eq!(
            DxPayload::parse("64-3/0")
                .expect("valid")
                .format_canonical(),
            "64-3/0"
        );
        assert_eq!(
            DxPayload::parse("127-15")
                .expect("valid")
                .format_canonical(),
            "127-15"
        );
        assert!(DxPayload::parse("128-0").is_err());
        assert!(DxPayload::parse("10-16").is_err());
        assert!(DxPayload::parse("10-2/64").is_err());
    }
}
