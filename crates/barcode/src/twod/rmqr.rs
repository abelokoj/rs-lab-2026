//! Rectangular Micro QR Code (`rMQR`, ISO/IEC 23941) encoder and decoder for all 32 sizes.

use rupdf_core::Quad;

use crate::gf::Gf2m;
use crate::image::{BitMatrix, PerspectiveTransform};
use crate::rs::{gf256_decode, gf256_encode};
use crate::twod::qr::{ALNUM_TABLE, find_qr_finders, push_bits, quad_from_homography};
use crate::{
    BarcodeError, BarcodeFormat, BarcodeSymbol, DecodeOptions, DecodedBarcode, EccLevel,
    EncodeOptions, SymbolGeometry, SymbolOrientation,
};

/// ISO/IEC 23941 format information XOR masks (18-bit BCH(18,6)).
const RMQR_MASK_FINDER: u32 = 0x1FAB2;
const RMQR_MASK_SUBFINDER: u32 = 0x20A7B;

/// All 32 valid ISO/IEC 23941 symbol sizes `(version_index, rows, cols)`.
const RMQR_SIZES: [(u8, u32, u32); 32] = [
    (0, 7, 43),
    (1, 7, 59),
    (2, 7, 77),
    (3, 7, 99),
    (4, 7, 139),
    (5, 9, 43),
    (6, 9, 59),
    (7, 9, 77),
    (8, 9, 99),
    (9, 9, 139),
    (10, 11, 27),
    (11, 11, 43),
    (12, 11, 59),
    (13, 11, 77),
    (14, 11, 99),
    (15, 11, 139),
    (16, 13, 27),
    (17, 13, 43),
    (18, 13, 59),
    (19, 13, 77),
    (20, 13, 99),
    (21, 13, 139),
    (22, 15, 43),
    (23, 15, 59),
    (24, 15, 77),
    (25, 15, 99),
    (26, 15, 139),
    (27, 17, 43),
    (28, 17, 59),
    (29, 17, 77),
    (30, 17, 99),
    (31, 17, 139),
];

/// ISO/IEC 23941 alignment pattern X center columns by symbol width.
fn align_cols(cols: u32) -> &'static [u32] {
    match cols {
        43 => &[21],
        59 => &[19, 39],
        77 => &[25, 51],
        99 => &[23, 49, 75],
        139 => &[27, 55, 83, 111],
        _ => &[],
    }
}

/// ISO/IEC 23941 single fixed data mask `(r / 2 + c / 3) % 2 == 0`.
#[inline]
const fn rmqr_mask(r: u32, c: u32) -> bool {
    ((r / 2) + (c / 3)) % 2 == 0
}

/// Computes 18-bit BCH(18,6) format information for `version_idx` (`0..=31`) and `high_ecc`.
fn encode_rmqr_format(version_idx: u8, high_ecc: bool, xor_mask: u32) -> u32 {
    let data = (u32::from(high_ecc) << 5) | u32::from(version_idx & 0x1F);
    let mut rem = data << 12;
    for bit in (12..=17).rev() {
        if ((rem >> bit) & 1) != 0 {
            rem ^= 0x1F25 << (bit - 12);
        }
    }
    ((data << 12) | rem) ^ xor_mask
}

fn decode_rmqr_format(raw_left: u32, raw_right: u32) -> Option<(u8, bool)> {
    let mut best_dist = 4_u32;
    let mut best = None;
    for v in 0..32_u8 {
        for high in [false, true] {
            let c_l = encode_rmqr_format(v, high, RMQR_MASK_FINDER);
            let c_r = encode_rmqr_format(v, high, RMQR_MASK_SUBFINDER);
            let d = (c_l ^ raw_left)
                .count_ones()
                .min((c_r ^ raw_right).count_ones());
            if d < best_dist {
                best_dist = d;
                best = Some((v, high));
            }
        }
    }
    best
}

/// Builds the ISO/IEC 23941 function pattern matrix for `(rows, cols)`:
/// - 7×7 top-left finder + 1-module separator
/// - 5×5 bottom-right finder sub-pattern
/// - 3×3 top-right and bottom-left corner finders
/// - top/bottom/left/right border timing patterns
/// - vertical alignment tracks and 3×3 border alignment patterns
/// - reserved format information cells
fn build_rmqr_function_grid(rows: u32, cols: u32) -> (BitMatrix, BitMatrix) {
    let mut grid = BitMatrix::new(cols, rows);
    let mut is_func = BitMatrix::new(cols, rows);

    let set_fn = |g: &mut BitMatrix, f: &mut BitMatrix, x: u32, y: u32, dark: bool| {
        if x < cols && y < rows {
            g.set(x, y, dark);
            f.set(x, y, true);
        }
    };

    // Border timing patterns along row 0, row rows-1, col 0, col cols-1.
    for x in 0..cols {
        set_fn(&mut grid, &mut is_func, x, 0, x % 2 == 0);
        set_fn(&mut grid, &mut is_func, x, rows - 1, x % 2 == 0);
    }
    for y in 0..rows {
        set_fn(&mut grid, &mut is_func, 0, y, y % 2 == 0);
        set_fn(&mut grid, &mut is_func, cols - 1, y, y % 2 == 0);
    }

    // Internal vertical timing tracks + 3×3 top/bottom alignment patterns at each alignment column.
    for &ax in align_cols(cols) {
        for y in 0..rows {
            set_fn(&mut grid, &mut is_func, ax, y, y % 2 == 0);
        }
        for dy in 0..3_u32 {
            for dx in 0..3_u32 {
                let x = ax - 1 + dx;
                let top_dark = dx != 1 || dy != 1;
                set_fn(&mut grid, &mut is_func, x, dy, top_dark);
                let bot_y = rows - 3 + dy;
                set_fn(&mut grid, &mut is_func, x, bot_y, top_dark);
            }
        }
    }

    // Top-left 7×7 finder pattern + separator (0..8 × 0..min(8, rows)).
    for y in 0..8_u32.min(rows) {
        for x in 0..8_u32 {
            let dark = x < 7
                && y < 7
                && (x == 0
                    || x == 6
                    || y == 0
                    || y == 6
                    || ((2..=4).contains(&x) && (2..=4).contains(&y)));
            set_fn(&mut grid, &mut is_func, x, y, dark);
        }
    }

    // Bottom-right 5×5 finder sub-pattern at (cols-5..cols, rows-5..rows).
    for dy in 0..5_u32 {
        for dx in 0..5_u32 {
            let dark = dx == 0 || dx == 4 || dy == 0 || dy == 4 || (dx == 2 && dy == 2);
            set_fn(&mut grid, &mut is_func, cols - 5 + dx, rows - 5 + dy, dark);
        }
    }

    // Top-right 3×3 corner finder: outer dark L on top and right edges.
    for dy in 0..3_u32 {
        for dx in 0..3_u32 {
            let x = cols - 3 + dx;
            let dark = dy == 0 || dx == 2;
            set_fn(&mut grid, &mut is_func, x, dy, dark);
        }
    }

    // Bottom-left 3×3 corner finder (for rows >= 11; for rows 7/9 it touches the finder separator).
    if rows >= 11 {
        for dy in 0..3_u32 {
            for dx in 0..3_u32 {
                let y = rows - 3 + dy;
                let dark = dx == 0 || dy == 2;
                set_fn(&mut grid, &mut is_func, dx, y, dark);
            }
        }
    }

    // Reserve format information cells (18 near finder, 18 near sub-finder).
    for &(x, y) in &finder_format_coords(rows) {
        is_func.set(x, y, true);
    }
    for &(x, y) in &subfinder_format_coords(rows, cols) {
        is_func.set(x, y, true);
    }

    (grid, is_func)
}

/// Coordinates of the 18 format bits adjacent to the top-left finder (`x = 8..11`, `y = 1..=5`).
fn finder_format_coords(rows: u32) -> [(u32, u32); 18] {
    let mut coords = [(0_u32, 0_u32); 18];
    let mut idx = 0_usize;
    let max_y = (rows - 1).min(6);
    'outer: for x in 8..14_u32 {
        for y in 1..max_y {
            coords[idx] = (x, y);
            idx += 1;
            if idx == 18 {
                break 'outer;
            }
        }
    }
    coords
}

/// Coordinates of the 18 format bits adjacent to the bottom-right sub-finder.
fn subfinder_format_coords(rows: u32, cols: u32) -> [(u32, u32); 18] {
    let mut coords = [(0_u32, 0_u32); 18];
    let mut idx = 0_usize;
    let min_y = rows.saturating_sub(6).max(1);
    'outer: for dx in 6..12_u32 {
        let x = cols - dx;
        for y in min_y..(rows - 1) {
            coords[idx] = (x, y);
            idx += 1;
            if idx == 18 {
                break 'outer;
            }
        }
    }
    coords
}

fn write_rmqr_format(grid: &mut BitMatrix, version_idx: u8, high_ecc: bool) {
    let rows = grid.height;
    let cols = grid.width;
    let left_bits = encode_rmqr_format(version_idx, high_ecc, RMQR_MASK_FINDER);
    let right_bits = encode_rmqr_format(version_idx, high_ecc, RMQR_MASK_SUBFINDER);
    for (i, &(x, y)) in finder_format_coords(rows).iter().enumerate() {
        grid.set(x, y, ((left_bits >> i) & 1) != 0);
    }
    for (i, &(x, y)) in subfinder_format_coords(rows, cols).iter().enumerate() {
        grid.set(x, y, ((right_bits >> i) & 1) != 0);
    }
}

fn read_rmqr_format(grid: &BitMatrix) -> (u32, u32) {
    let rows = grid.height;
    let cols = grid.width;
    let mut left_bits = 0_u32;
    for (i, &(x, y)) in finder_format_coords(rows).iter().enumerate() {
        left_bits |= u32::from(grid.get(x, y)) << i;
    }
    let mut right_bits = 0_u32;
    for (i, &(x, y)) in subfinder_format_coords(rows, cols).iter().enumerate() {
        right_bits |= u32::from(grid.get(x, y)) << i;
    }
    (left_bits, right_bits)
}

/// Computes `(total_cw, data_cw, ec_per_block, num_blocks)` for `(version_idx, high_ecc)`.
fn rmqr_capacity(version_idx: u8, high_ecc: bool) -> (usize, usize, usize, usize) {
    let (_, rows, cols) = RMQR_SIZES[usize::from(version_idx)];
    let (_, is_func) = build_rmqr_function_grid(rows, cols);
    let free_bits = is_func.bits.iter().filter(|&&b| b == 0).count();
    let total_cw = free_bits / 8;
    // Target ~30% EC codewords for M (~15% error recovery), ~55% EC codewords for H (~27-30% recovery),
    // split into blocks <= 128 codewords so RS(GF(256)) stays fast and balanced.
    let num_blocks = total_cw.div_ceil(96).max(1);
    let target_ec_total = if high_ecc {
        ((total_cw * 55) / 100).max(num_blocks * 6)
    } else {
        ((total_cw * 32) / 100).max(num_blocks * 4)
    };
    let ec_per = (target_ec_total / num_blocks).clamp(4, 30);
    let ec_total = (ec_per * num_blocks).min(total_cw.saturating_sub(num_blocks * 2));
    let ec_per = (ec_total / num_blocks).max(2);
    let data_cw = total_cw - ec_per * num_blocks;
    (total_cw, data_cw, ec_per, num_blocks)
}

/// `rMQR` 3-bit mode indicators per ISO/IEC 23941 Table 2 (`001` Num, `010` Alnum, `011` Byte, `111` ECI).
fn rmqr_count_bits(data_cw: usize, mode: u8) -> usize {
    if data_cw <= 24 {
        match mode {
            1 => 6,
            2 => 5,
            _ => 5,
        }
    } else if data_cw <= 96 {
        match mode {
            1 => 8,
            2 => 7,
            _ => 7,
        }
    } else {
        match mode {
            1 => 9,
            2 => 8,
            _ => 8,
        }
    }
}

fn encode_rmqr_bits(payload: &[u8], data_cw: usize, eci: Option<u32>) -> Option<Vec<u8>> {
    let mut bits = Vec::with_capacity(payload.len() * 8 + 16);
    if let Some(eci_val) = eci {
        push_bits(&mut bits, 0b111, 3);
        if eci_val < 128 {
            push_bits(&mut bits, eci_val, 8);
        } else if eci_val < 16_384 {
            push_bits(&mut bits, 0x8000 | eci_val, 16);
        } else {
            push_bits(&mut bits, 0xC0_0000 | (eci_val & 0x1F_FFFF), 24);
        }
    }
    let is_num = !payload.is_empty() && payload.iter().all(u8::is_ascii_digit);
    let is_alnum =
        !payload.is_empty() && !is_num && payload.iter().all(|b| ALNUM_TABLE.contains(b));
    let mode: u8 = if is_num {
        1
    } else if is_alnum {
        2
    } else {
        3
    };
    let cbits = rmqr_count_bits(data_cw, mode);
    if payload.len() >= (1_usize << cbits) {
        return None;
    }
    push_bits(&mut bits, u32::from(mode), 3);
    push_bits(&mut bits, payload.len() as u32, cbits);
    match mode {
        1 => {
            for chunk in payload.chunks(3) {
                let mut val = 0_u32;
                for &b in chunk {
                    val = val * 10 + u32::from(b - b'0');
                }
                let w = match chunk.len() {
                    3 => 10,
                    2 => 7,
                    _ => 4,
                };
                push_bits(&mut bits, val, w);
            }
        }
        2 => {
            for chunk in payload.chunks(2) {
                let v0 = ALNUM_TABLE.iter().position(|&c| c == chunk[0]).unwrap_or(0) as u32;
                if chunk.len() == 2 {
                    let v1 = ALNUM_TABLE.iter().position(|&c| c == chunk[1]).unwrap_or(0) as u32;
                    push_bits(&mut bits, v0 * 45 + v1, 11);
                } else {
                    push_bits(&mut bits, v0, 6);
                }
            }
        }
        _ => {
            for &b in payload {
                push_bits(&mut bits, u32::from(b), 8);
            }
        }
    }
    Some(bits)
}

fn decode_rmqr_bits(data: &[u8], data_cw: usize) -> Option<(Vec<u8>, Option<u32>)> {
    let total_bits = data.len() * 8;
    let mut pos = 0_usize;
    let read = |pos: &mut usize, count: usize| -> Option<u32> {
        if *pos + count > total_bits {
            return None;
        }
        let mut val = 0_u32;
        for _ in 0..count {
            let b = (data[*pos / 8] >> (7 - (*pos % 8))) & 1;
            val = (val << 1) | u32::from(b);
            *pos += 1;
        }
        Some(val)
    };
    let mut out = Vec::new();
    let mut eci = None;
    while pos + 3 <= total_bits {
        let mode = read(&mut pos, 3)? as u8;
        match mode {
            0 => break,
            1 => {
                let count = read(&mut pos, rmqr_count_bits(data_cw, 1))? as usize;
                let mut rem = count;
                while rem >= 3 {
                    let v = read(&mut pos, 10)?;
                    if v >= 1000 {
                        return None;
                    }
                    out.push(b'0' + (v / 100) as u8);
                    out.push(b'0' + ((v / 10) % 10) as u8);
                    out.push(b'0' + (v % 10) as u8);
                    rem -= 3;
                }
                if rem == 2 {
                    let v = read(&mut pos, 7)?;
                    if v >= 100 {
                        return None;
                    }
                    out.push(b'0' + (v / 10) as u8);
                    out.push(b'0' + (v % 10) as u8);
                } else if rem == 1 {
                    let v = read(&mut pos, 4)?;
                    if v >= 10 {
                        return None;
                    }
                    out.push(b'0' + v as u8);
                }
            }
            2 => {
                let count = read(&mut pos, rmqr_count_bits(data_cw, 2))? as usize;
                let mut rem = count;
                while rem >= 2 {
                    let v = read(&mut pos, 11)? as usize;
                    out.push(*ALNUM_TABLE.get(v / 45)?);
                    out.push(*ALNUM_TABLE.get(v % 45)?);
                    rem -= 2;
                }
                if rem == 1 {
                    let v = read(&mut pos, 6)? as usize;
                    out.push(*ALNUM_TABLE.get(v)?);
                }
            }
            3 => {
                let count = read(&mut pos, rmqr_count_bits(data_cw, 3))? as usize;
                for _ in 0..count {
                    out.push(read(&mut pos, 8)? as u8);
                }
            }
            7 => {
                let first = read(&mut pos, 8)?;
                let val = if (first & 0x80) == 0 {
                    first
                } else if (first & 0xC0) == 0x80 {
                    ((first & 0x3F) << 8) | read(&mut pos, 8)?
                } else {
                    ((first & 0x1F) << 16) | read(&mut pos, 16)?
                };
                eci = Some(val);
            }
            _ => return None,
        }
    }
    Some((out, eci))
}

/// Encodes `payload` into a Rectangular Micro QR Code (`rMQR`, ISO/IEC 23941).
pub(crate) fn encode(
    payload: &[u8],
    options: &EncodeOptions,
) -> Result<BarcodeSymbol, BarcodeError> {
    let high_ecc = matches!(options.ecc, EccLevel::High | EccLevel::Quartile);
    // Pick smallest-area rMQR size that fits.
    let mut candidates: Vec<(u8, u32, u32, u32)> = RMQR_SIZES
        .iter()
        .map(|&(v, r, c)| (v, r, c, r * c))
        .collect();
    candidates.sort_by_key(|&(_, _, _, area)| area);

    let mut chosen = None;
    for (v_idx, rows, cols, _) in candidates {
        let (_, data_cw, ec_per, num_blocks) = rmqr_capacity(v_idx, high_ecc);
        if let Some(bits) = encode_rmqr_bits(payload, data_cw, options.eci)
            && bits.len() <= data_cw * 8
        {
            chosen = Some((v_idx, rows, cols, data_cw, ec_per, num_blocks, bits));
            break;
        }
    }
    let Some((v_idx, rows, cols, data_cw, ec_per, num_blocks, mut bits)) = chosen else {
        return Err(BarcodeError::capacity(
            BarcodeFormat::RmQrCode,
            "payload exceeds rMQR R17x139 capacity",
        ));
    };

    let cap_bits = data_cw * 8;
    let term = (cap_bits - bits.len()).min(3);
    bits.resize(bits.len() + term, 0);
    while bits.len() % 8 != 0 {
        bits.push(0);
    }
    let mut data_bytes = Vec::with_capacity(data_cw);
    for chunk in bits.as_chunks::<8>().0 {
        let mut b = 0_u8;
        for &bit in chunk {
            b = (b << 1) | bit;
        }
        data_bytes.push(b);
    }
    let pad = [0xEC_u8, 0x11_u8];
    let mut pi = 0;
    while data_bytes.len() < data_cw {
        data_bytes.push(pad[pi % 2]);
        pi += 1;
    }

    // Split into blocks, RS encode over GF(256) poly 0x11D, and interleave.
    let field = Gf2m::qr_256();
    let short_len = data_cw / num_blocks;
    let num_long = data_cw % num_blocks;
    let num_short = num_blocks - num_long;
    let mut d_blocks: Vec<&[u8]> = Vec::with_capacity(num_blocks);
    let mut e_blocks: Vec<Vec<u8>> = Vec::with_capacity(num_blocks);
    let mut pos = 0;
    for b in 0..num_blocks {
        let len = if b < num_short {
            short_len
        } else {
            short_len + 1
        };
        let slice = &data_bytes[pos..pos + len];
        pos += len;
        d_blocks.push(slice);
        e_blocks.push(gf256_encode(&field, slice, ec_per));
    }
    let mut codewords = Vec::with_capacity(data_cw + num_blocks * ec_per);
    let max_d = short_len + usize::from(num_long > 0);
    for col in 0..max_d {
        for blk in &d_blocks {
            if let Some(&byte) = blk.get(col) {
                codewords.push(byte);
            }
        }
    }
    for col in 0..ec_per {
        for blk in &e_blocks {
            codewords.push(blk[col]);
        }
    }

    let (mut grid, is_func) = build_rmqr_function_grid(rows, cols);
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0_usize;
    let mut up = true;
    let mut right = (cols as i32) - 2; // rightmost column cols-1 is timing border
    while right >= 1 {
        for step in 0..rows {
            let y = if up { rows - 1 - step } else { step };
            for dx in 0..2_i32 {
                let x = (right - dx) as u32;
                if is_func.get(x, y) {
                    continue;
                }
                let bit = if bit_idx < total_bits {
                    ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                } else {
                    false
                };
                bit_idx += 1;
                grid.set(x, y, bit ^ rmqr_mask(y, x));
            }
        }
        up = !up;
        right -= 2;
    }
    write_rmqr_format(&mut grid, v_idx, high_ecc);

    let hri = String::from_utf8_lossy(payload).into_owned();
    let ecc = if high_ecc {
        EccLevel::High
    } else {
        EccLevel::Medium
    };
    BarcodeSymbol::new(
        BarcodeFormat::RmQrCode,
        cols,
        rows,
        SymbolGeometry::SquareModules,
        grid.bits,
        hri,
        Some(ecc),
        Some(format!("R{rows}x{cols}")),
        options,
    )
}

fn decode_rmqr_grid(
    grid: &BitMatrix,
    quad: Quad,
    orientation: SymbolOrientation,
) -> Option<DecodedBarcode> {
    let (raw_l, raw_r) = read_rmqr_format(grid);
    let (v_idx, high_ecc) = decode_rmqr_format(raw_l, raw_r)?;
    let (_, rows, cols) = RMQR_SIZES[usize::from(v_idx)];
    if grid.height != rows || grid.width != cols {
        return None;
    }
    // Check bottom-right 5×5 sub-finder center and perimeter.
    if !grid.get(cols - 3, rows - 3)
        || grid.get(cols - 4, rows - 3)
        || !grid.get(cols - 5, rows - 5)
    {
        return None;
    }

    let (total_cw, data_cw, ec_per, num_blocks) = rmqr_capacity(v_idx, high_ecc);
    let (_, is_func) = build_rmqr_function_grid(rows, cols);
    let mut raw_cw = vec![0_u8; total_cw];
    let total_bits = total_cw * 8;
    let mut bit_idx = 0_usize;
    let mut up = true;
    let mut right = (cols as i32) - 2;
    while right >= 1 {
        for step in 0..rows {
            let y = if up { rows - 1 - step } else { step };
            for dx in 0..2_i32 {
                let x = (right - dx) as u32;
                if is_func.get(x, y) {
                    continue;
                }
                if bit_idx < total_bits {
                    let bit = grid.get(x, y) ^ rmqr_mask(y, x);
                    if bit {
                        raw_cw[bit_idx / 8] |= 1 << (7 - (bit_idx % 8));
                    }
                    bit_idx += 1;
                }
            }
        }
        up = !up;
        right -= 2;
    }

    let field = Gf2m::qr_256();
    let short_len = data_cw / num_blocks;
    let num_long = data_cw % num_blocks;
    let num_short = num_blocks - num_long;
    let mut block_bufs: Vec<Vec<u8>> = (0..num_blocks)
        .map(|b| {
            let dlen = if b < num_short {
                short_len
            } else {
                short_len + 1
            };
            vec![0_u8; dlen + ec_per]
        })
        .collect();
    let mut pos = 0;
    let max_d = short_len + usize::from(num_long > 0);
    for col in 0..max_d {
        for (b, buf) in block_bufs.iter_mut().enumerate() {
            let dlen = if b < num_short {
                short_len
            } else {
                short_len + 1
            };
            if let Some(slot) = buf[..dlen].get_mut(col) {
                *slot = *raw_cw.get(pos)?;
                pos += 1;
            }
        }
    }
    for col in 0..ec_per {
        for (b, buf) in block_bufs.iter_mut().enumerate() {
            let dlen = if b < num_short {
                short_len
            } else {
                short_len + 1
            };
            buf[dlen + col] = *raw_cw.get(pos)?;
            pos += 1;
        }
    }

    let mut data_stream = Vec::with_capacity(data_cw);
    let mut errors_corrected = 0_usize;
    for (b, buf) in block_bufs.iter_mut().enumerate() {
        errors_corrected += gf256_decode(&field, buf, ec_per).ok()?;
        let dlen = if b < num_short {
            short_len
        } else {
            short_len + 1
        };
        data_stream.extend_from_slice(&buf[..dlen]);
    }
    let (raw_bytes, eci) = decode_rmqr_bits(&data_stream, data_cw)?;
    let text = String::from_utf8_lossy(&raw_bytes).into_owned();
    let ecc = if high_ecc {
        EccLevel::High
    } else {
        EccLevel::Medium
    };
    Some(DecodedBarcode {
        format: BarcodeFormat::RmQrCode,
        text,
        raw_bytes,
        quad,
        orientation,
        ecc_level: Some(ecc),
        version: Some(format!("R{rows}x{cols}")),
        eci,
        addon: None,
        errors_corrected,
    })
}

/// Detects and decodes `rMQR` symbols by pairing each top-left 7×7 finder with the
/// bottom-right 5×5 sub-finder (1:1:1:1:1 dark-light-dark-light-dark).
pub(crate) fn detect_and_decode(
    matrix: &BitMatrix,
    options: &DecodeOptions,
) -> Result<Vec<DecodedBarcode>, BarcodeError> {
    let finders = find_qr_finders(matrix);
    let mut results = Vec::new();
    for f in finders.into_iter().take(16) {
        options.cancel.check()?;
        let u = f.module_size;
        if u < 0.8 {
            continue;
        }
        let x0 = f.x - 3.5 * u;
        let y0 = f.y - 3.5 * u;
        for &(_, rows, cols) in &RMQR_SIZES {
            let w_f = f64::from(cols);
            let h_f = f64::from(rows);
            let x1 = x0 + w_f * u;
            let y1 = y0 + h_f * u;
            if x0 < -u * 2.0
                || y0 < -u * 2.0
                || x1 > f64::from(matrix.width) + u * 2.0
                || y1 > f64::from(matrix.height) + u * 2.0
            {
                continue;
            }
            // Quick sub-finder center dark check before sampling entire grid.
            let sub_x = (x0 + (w_f - 2.5) * u).round() as i32;
            let sub_y = (y0 + (h_f - 2.5) * u).round() as i32;
            if !matrix.get_i32(sub_x, sub_y) {
                continue;
            }
            let Some(h) = PerspectiveTransform::quad_to_quad(
                [(0.0, 0.0), (w_f, 0.0), (w_f, h_f), (0.0, h_f)],
                [(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
            ) else {
                continue;
            };
            let Some(grid) = matrix.sample_grid(cols, rows, &h) else {
                continue;
            };
            let Some(quad) = quad_from_homography(&h, w_f, h_f) else {
                continue;
            };
            if let Some(decoded) = decode_rmqr_grid(&grid, quad, SymbolOrientation::Deg0) {
                results.push(decoded);
                break;
            }
        }
        if results.len() >= options.max_results {
            break;
        }
    }
    Ok(results)
}
