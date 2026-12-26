//! 12-bit Extended Sequential DCT JPEG decoder (`SOF1`, ITU-T T.81).
//!
//! `zune-jpeg` parses 12-bit headers for metadata only and rejects 12-bit entropy decoding. This
//! module decodes 12-bit Huffman-coded sequential DCT frames (interleaved and multi-scan, 8-bit
//! and 16-bit quantization tables, DC categories `0..=15` and AC categories `1..=14`, restart
//! markers, chroma upsampling, and 12-bit `YCbCr`/`YCCK` conversion), scaling `0..=4095` samples
//! into 16-bit [`ImageData`].

use std::f64::consts::PI;

use super::super::bytes::Endian;
use super::super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, Outcome, SampleModel, shrink,
};
use super::{Inks, Markers};
use crate::CodecError;

/// Natural raster index (`row * 8 + col`) for each zigzag position `0..64` (ITU-T T.81 Figure A.6).
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Maximum 12-bit sample value (`2^12 - 1`).
const MAX_12BIT: i32 = 4095;
/// Level shift applied after 12-bit IDCT (`2^11`).
const LEVEL_SHIFT_12BIT: f64 = 2048.0;

#[derive(Clone, Copy)]
struct ComponentSpec {
    id: u8,
    h_samp: usize,
    v_samp: usize,
    q_table: usize,
    blocks_y: usize,
    width: usize,
    height: usize,
    stride: usize,
}

#[derive(Clone)]
struct HuffTable {
    min_code: [i32; 17],
    max_code: [i32; 17],
    val_ptr: [usize; 17],
    values: Vec<u8>,
}

impl HuffTable {
    fn build(counts: &[u8; 16], values: Vec<u8>) -> Self {
        let mut min_code = [0_i32; 17];
        let mut max_code = [-1_i32; 17];
        let mut val_ptr = [0_usize; 17];
        let mut code = 0_i32;
        let mut idx = 0_usize;
        for len in 1..=16 {
            let count = usize::from(counts[len - 1]);
            if count > 0 {
                val_ptr[len] = idx;
                min_code[len] = code;
                max_code[len] = code + count as i32 - 1;
                idx += count;
                code += count as i32;
            }
            code <<= 1;
        }
        Self {
            min_code,
            max_code,
            val_ptr,
            values,
        }
    }

    fn decode(&self, reader: &mut EntropyReader<'_>) -> Option<u8> {
        let mut code = 0_i32;
        for len in 1..=16 {
            code = (code << 1) | i32::from(reader.read_bit()?);
            if code <= self.max_code[len] {
                let idx = self.val_ptr[len] + (code - self.min_code[len]) as usize;
                return self.values.get(idx).copied();
            }
        }
        None
    }
}

/// Bit reader over a JPEG entropy-coded segment with `0xFF 0x00` byte unstuffing.
struct EntropyReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u32,
    bit_count: u8,
    hit_marker: bool,
}

impl<'a> EntropyReader<'a> {
    const fn new(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos,
            bit_buf: 0,
            bit_count: 0,
            hit_marker: false,
        }
    }

    fn next_unstuffed_byte(&mut self) -> Option<u8> {
        if self.hit_marker {
            return None;
        }
        let byte = *self.data.get(self.pos)?;
        if byte != 0xff {
            self.pos += 1;
            return Some(byte);
        }
        let mut look = self.pos + 1;
        while self.data.get(look) == Some(&0xff) {
            look += 1;
        }
        match self.data.get(look).copied() {
            Some(0x00) => {
                self.pos = look + 1;
                Some(0xff)
            }
            _ => {
                // Leave `pos` at the start of the marker (`0xFF <marker>`).
                self.pos = look - 1;
                self.hit_marker = true;
                None
            }
        }
    }

    fn read_bit(&mut self) -> Option<u8> {
        if self.bit_count == 0 {
            let byte = self.next_unstuffed_byte()?;
            self.bit_buf = u32::from(byte);
            self.bit_count = 8;
        }
        self.bit_count -= 1;
        Some(((self.bit_buf >> self.bit_count) & 1) as u8)
    }

    fn read_bits(&mut self, count: u8) -> Option<i32> {
        let mut val = 0_i32;
        for _ in 0..count {
            val = (val << 1) | i32::from(self.read_bit()?);
        }
        Some(val)
    }

    /// Reads `SSSS` amplitude bits and maps them to a signed difference (ITU-T T.81 Figure F.12).
    fn receive_extend(&mut self, category: u8) -> Option<i32> {
        if category == 0 {
            return Some(0);
        }
        if category > 15 {
            return None;
        }
        let raw = self.read_bits(category)?;
        let half = 1_i32 << (category - 1);
        Some(if raw < half {
            raw - ((1_i32 << category) - 1)
        } else {
            raw
        })
    }

    fn consume_restart(&mut self) {
        self.bit_buf = 0;
        self.bit_count = 0;
        self.hit_marker = false;
        let mut look = self.pos;
        if self.data.get(look) == Some(&0xff) {
            while self.data.get(look) == Some(&0xff) {
                look += 1;
            }
            if let Some(0xd0..=0xd7) = self.data.get(look).copied() {
                self.pos = look + 1;
            }
        }
    }
}

pub(super) fn decode_12bit(
    data: &[u8],
    markers: &Markers<'_>,
    model: SampleModel,
    convert: bool,
    inks: Inks,
    options: &DecodeOptions,
) -> Outcome {
    if !data.starts_with(b"\xff\xd8") {
        return Err(CodecError::Corrupt("JPEG SOI marker"));
    }

    let width = usize::from(markers.width);
    let height = usize::from(markers.height);
    let mut image = ImageData::new(
        u32::from(markers.width),
        u32::from(markers.height),
        16,
        model,
        AlphaMode::None,
        options.limit,
    )?;

    let cosines = build_idct_table();
    let mut qtables: [Option<[u16; 64]>; 4] = [None; 4];
    let mut dc_tables: [Option<HuffTable>; 4] = [const { None }; 4];
    let mut ac_tables: [Option<HuffTable>; 4] = [const { None }; 4];
    let mut specs: Vec<ComponentSpec> = Vec::new();
    let mut planes: Vec<Vec<u16>> = Vec::new();
    let mut h_max = 1_usize;
    let mut v_max = 1_usize;
    let mut restart_interval = 0_usize;
    let mut decoded_any_scan = false;
    let mut scan_error: Option<CodecError> = None;

    let mut at = 2_usize;
    while let Some(rel) = data
        .get(at..)
        .and_then(|rest| rest.iter().position(|&b| b == 0xff))
    {
        at += rel;
        while data.get(at) == Some(&0xff) {
            at += 1;
        }
        let Some(&marker) = data.get(at) else {
            break;
        };
        at += 1;

        match marker {
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            0xd9 => break,
            _ => {}
        }

        let Some(seg_len) = Endian::Big.u16(data, at).map(usize::from) else {
            scan_error = Some(CodecError::Corrupt("JPEG marker length"));
            break;
        };
        if seg_len < 2 {
            return Err(CodecError::Corrupt("JPEG marker length"));
        }
        let seg_end = at.saturating_add(seg_len);
        let Some(body) = data.get(at + 2..seg_end) else {
            if decoded_any_scan {
                scan_error = Some(CodecError::Corrupt("JPEG truncated marker"));
                break;
            }
            return Err(CodecError::Corrupt("JPEG truncated marker"));
        };
        at = seg_end;

        match marker {
            0xc0 | 0xc1 => {
                let (parsed_specs, hm, vm) = parse_sof_12bit(body, width, height, options.limit)?;
                h_max = hm;
                v_max = vm;
                planes = parsed_specs
                    .iter()
                    .map(|spec| vec![2048_u16; spec.stride * spec.blocks_y * 8])
                    .collect();
                specs = parsed_specs;
            }
            0xc2 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                return Err(CodecError::Unsupported("kind of 12-bit JPEG"));
            }
            0xdb => parse_dqt(body, &mut qtables)?,
            0xc4 => parse_dht(body, &mut dc_tables, &mut ac_tables)?,
            0xdd => {
                if body.len() != 2 {
                    return Err(CodecError::Corrupt("JPEG DRI segment"));
                }
                restart_interval = usize::from(u16::from_be_bytes([body[0], body[1]]));
            }
            0xda => {
                if specs.is_empty() {
                    return Err(CodecError::Corrupt("JPEG scan before SOF"));
                }
                let scan_specs = parse_sos(body)?;
                let mut reader = EntropyReader::new(data, at);
                let result = decode_scan(
                    &scan_specs,
                    &specs,
                    (width, height, h_max, v_max),
                    restart_interval,
                    &qtables,
                    (&dc_tables, &ac_tables),
                    &cosines,
                    &mut reader,
                    &mut planes,
                );
                at = reader.pos;
                match result {
                    Ok(()) => decoded_any_scan = true,
                    Err((done_blocks, err)) => {
                        if !decoded_any_scan && done_blocks == 0 {
                            return Err(err);
                        }
                        decoded_any_scan = true;
                        scan_error = Some(err);
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    if !decoded_any_scan {
        return Err(CodecError::Corrupt("JPEG has no scan data"));
    }
    if scan_error.is_none() && !markers.has_end {
        scan_error = Some(CodecError::Corrupt("JPEG ends too soon"));
    }

    compose_12bit_output(
        &specs,
        &planes,
        (h_max, v_max),
        convert,
        inks == Inks::AdobeInverted && markers.adobe.is_some(),
        &mut image,
    );

    let mut image = shrink(image, options.reduce)?;
    let divisor = 2.0_f32.powi(i32::from(options.reduce.min(15)));
    image.dpi = markers.dpi;
    markers.exif.apply(&mut image);
    image.dpi = image.dpi.map(|(x, y)| (x / divisor, y / divisor));
    image.icc = markers.profile();
    Ok(DecodedImage {
        image,
        error: scan_error,
    })
}

fn parse_sof_12bit(
    body: &[u8],
    width: usize,
    height: usize,
    limit: usize,
) -> Result<(Vec<ComponentSpec>, usize, usize), CodecError> {
    let Some(&[precision, _, _, _, _, count, ref rest @ ..]) = body.get(..) else {
        return Err(CodecError::Corrupt("JPEG SOF header"));
    };
    if precision != 12 {
        return Err(CodecError::Unsupported("JPEG sample precision"));
    }
    let count = usize::from(count);
    if !(1..=4).contains(&count) || rest.len() < count * 3 {
        return Err(CodecError::Corrupt("JPEG SOF components"));
    }
    let (entries, _) = rest[..count * 3].as_chunks::<3>();
    let mut h_max = 1_usize;
    let mut v_max = 1_usize;
    let mut mcu_blocks = 0_usize;
    for &[_, hv, tq] in entries {
        let h = usize::from(hv >> 4);
        let v = usize::from(hv & 0x0f);
        if !(1..=4).contains(&h) || !(1..=4).contains(&v) || tq > 3 {
            return Err(CodecError::Corrupt("JPEG sampling factors"));
        }
        h_max = h_max.max(h);
        v_max = v_max.max(v);
        mcu_blocks += h * v;
    }
    if mcu_blocks > 10 {
        return Err(CodecError::Unsupported("JPEG MCU size"));
    }

    let mcu_cols = width.div_ceil(h_max * 8);
    let mcu_rows = height.div_ceil(v_max * 8);
    let mut total_working_bytes = 0_usize;
    let mut specs = Vec::with_capacity(count);
    for &[id, hv, tq] in entries {
        if specs.iter().any(|s: &ComponentSpec| s.id == id) {
            return Err(CodecError::Corrupt("duplicate JPEG component ID"));
        }
        let h_samp = usize::from(hv >> 4);
        let v_samp = usize::from(hv & 0x0f);
        let comp_w = (width * h_samp).div_ceil(h_max);
        let comp_h = (height * v_samp).div_ceil(v_max);
        let blocks_x = (mcu_cols * h_samp).max(comp_w.div_ceil(8));
        let blocks_y = (mcu_rows * v_samp).max(comp_h.div_ceil(8));
        let stride = blocks_x.checked_mul(8).ok_or(CodecError::LimitExceeded)?;
        let plane_samples = stride
            .checked_mul(blocks_y)
            .and_then(|n| n.checked_mul(8))
            .ok_or(CodecError::LimitExceeded)?;
        total_working_bytes = total_working_bytes
            .checked_add(plane_samples.saturating_mul(2))
            .ok_or(CodecError::LimitExceeded)?;
        specs.push(ComponentSpec {
            id,
            h_samp,
            v_samp,
            q_table: usize::from(tq),
            blocks_y,
            width: comp_w,
            height: comp_h,
            stride,
        });
    }
    if total_working_bytes > limit.saturating_mul(2).max(1 << 20) {
        return Err(CodecError::LimitExceeded);
    }
    Ok((specs, h_max, v_max))
}

fn parse_dqt(body: &[u8], qtables: &mut [Option<[u16; 64]>; 4]) -> Result<(), CodecError> {
    let mut pos = 0;
    while pos < body.len() {
        let info = body[pos];
        pos += 1;
        let pq = info >> 4;
        let tq = usize::from(info & 0x0f);
        if tq >= 4 || pq > 1 {
            return Err(CodecError::Corrupt("JPEG quantization table"));
        }
        let mut table = [0_u16; 64];
        if pq == 0 {
            let Some(bytes) = body.get(pos..pos + 64) else {
                return Err(CodecError::Corrupt("JPEG quantization table"));
            };
            for (dst, &src) in table.iter_mut().zip(bytes) {
                *dst = u16::from(src);
            }
            pos += 64;
        } else {
            let Some(bytes) = body.get(pos..pos + 128) else {
                return Err(CodecError::Corrupt("JPEG quantization table"));
            };
            for (dst, &pair) in table.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *dst = u16::from_be_bytes(pair);
            }
            pos += 128;
        }
        qtables[tq] = Some(table);
    }
    Ok(())
}

fn parse_dht(
    body: &[u8],
    dc_tables: &mut [Option<HuffTable>; 4],
    ac_tables: &mut [Option<HuffTable>; 4],
) -> Result<(), CodecError> {
    let mut pos = 0;
    while pos < body.len() {
        let info = body[pos];
        let tc = info >> 4;
        let th = usize::from(info & 0x0f);
        if tc > 1 || th >= 4 {
            return Err(CodecError::Corrupt("JPEG Huffman table"));
        }
        let Some(counts) = body
            .get(pos + 1..pos + 17)
            .and_then(|s| s.first_chunk::<16>())
        else {
            return Err(CodecError::Corrupt("JPEG Huffman table"));
        };
        pos += 17;
        let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
        if total > 256 {
            return Err(CodecError::Corrupt("JPEG Huffman table"));
        }
        let Some(values) = body.get(pos..pos + total) else {
            return Err(CodecError::Corrupt("JPEG Huffman table"));
        };
        pos += total;
        let table = HuffTable::build(counts, values.to_vec());
        if tc == 0 {
            dc_tables[th] = Some(table);
        } else {
            ac_tables[th] = Some(table);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct ScanComponent {
    id: u8,
    dc_table: usize,
    ac_table: usize,
}

struct ScanHeader {
    components: Vec<ScanComponent>,
    se: usize,
}

fn parse_sos(body: &[u8]) -> Result<ScanHeader, CodecError> {
    let Some(&ns) = body.first() else {
        return Err(CodecError::Corrupt("JPEG SOS header"));
    };
    let count = usize::from(ns);
    if !(1..=4).contains(&count) || body.len() != 1 + count * 2 + 3 {
        return Err(CodecError::Corrupt("JPEG SOS header"));
    }
    let mut components = Vec::with_capacity(count);
    for pair in body[1..1 + count * 2].as_chunks::<2>().0 {
        let id = pair[0];
        let dc_table = usize::from(pair[1] >> 4);
        let ac_table = usize::from(pair[1] & 0x0f);
        if dc_table >= 4 || ac_table >= 4 {
            return Err(CodecError::Corrupt("JPEG SOS table selector"));
        }
        components.push(ScanComponent {
            id,
            dc_table,
            ac_table,
        });
    }
    let tail = &body[1 + count * 2..];
    let (ss, se, ah_al) = (tail[0], tail[1], tail[2]);
    if ss != 0 || se > 63 || ah_al != 0 {
        return Err(CodecError::Unsupported(
            "progressive or spectral-selected 12-bit JPEG",
        ));
    }
    Ok(ScanHeader {
        components,
        se: usize::from(se),
    })
}

#[expect(clippy::too_many_arguments, reason = "JPEG scan state and tables")]
fn decode_scan(
    scan: &ScanHeader,
    specs: &[ComponentSpec],
    (_width, _height, h_max, v_max): (usize, usize, usize, usize),
    restart_interval: usize,
    qtables: &[Option<[u16; 64]>; 4],
    (dc_tables, ac_tables): (&[Option<HuffTable>; 4], &[Option<HuffTable>; 4]),
    cosines: &[[f64; 8]; 8],
    reader: &mut EntropyReader<'_>,
    planes: &mut [Vec<u16>],
) -> Result<(), (usize, CodecError)> {
    let mut active = Vec::with_capacity(scan.components.len());
    for sc in &scan.components {
        let Some(comp_idx) = specs.iter().position(|s| s.id == sc.id) else {
            return Err((0, CodecError::Corrupt("unknown JPEG scan component")));
        };
        let Some(qtable) = qtables[specs[comp_idx].q_table].as_ref() else {
            return Err((0, CodecError::Corrupt("missing JPEG quantization table")));
        };
        let Some(dc) = dc_tables[sc.dc_table].as_ref() else {
            return Err((0, CodecError::Corrupt("missing JPEG DC Huffman table")));
        };
        let ac = if scan.se > 0 {
            let Some(table) = ac_tables[sc.ac_table].as_ref() else {
                return Err((0, CodecError::Corrupt("missing JPEG AC Huffman table")));
            };
            Some(table)
        } else {
            None
        };
        active.push((comp_idx, qtable, dc, ac));
    }

    let mut dc_pred = [0_i32; 4];
    let mut mcu_index = 0_usize;
    let mut blocks_done = 0_usize;

    if active.len() == 1 {
        let (comp_idx, qtable, dc, ac) = active[0];
        let spec = specs[comp_idx];
        let blocks_x = spec.width.div_ceil(8);
        let blocks_y = spec.height.div_ceil(8);
        for by in 0..blocks_y {
            for bx in 0..blocks_x {
                if restart_interval > 0
                    && mcu_index > 0
                    && mcu_index.is_multiple_of(restart_interval)
                {
                    reader.consume_restart();
                    dc_pred = [0; 4];
                }
                decode_one_block(
                    reader,
                    dc,
                    ac,
                    scan.se,
                    qtable,
                    cosines,
                    &mut dc_pred[0],
                    &mut planes[comp_idx],
                    spec.stride,
                    (bx * 8, by * 8),
                )
                .ok_or((blocks_done, CodecError::Corrupt("12-bit JPEG entropy data")))?;
                mcu_index += 1;
                blocks_done += 1;
            }
        }
    } else {
        let mcu_cols = specs
            .iter()
            .map(|s| s.width.div_ceil(s.h_samp * 8))
            .max()
            .unwrap_or_else(|| _width.div_ceil(h_max * 8));
        let mcu_rows = specs
            .iter()
            .map(|s| s.height.div_ceil(s.v_samp * 8))
            .max()
            .unwrap_or_else(|| _height.div_ceil(v_max * 8));
        for my in 0..mcu_rows {
            for mx in 0..mcu_cols {
                if restart_interval > 0
                    && mcu_index > 0
                    && mcu_index.is_multiple_of(restart_interval)
                {
                    reader.consume_restart();
                    dc_pred = [0; 4];
                }
                for (slot, &(comp_idx, qtable, dc, ac)) in active.iter().enumerate() {
                    let spec = specs[comp_idx];
                    for vy in 0..spec.v_samp {
                        for hx in 0..spec.h_samp {
                            let bx = mx * spec.h_samp + hx;
                            let by = my * spec.v_samp + vy;
                            decode_one_block(
                                reader,
                                dc,
                                ac,
                                scan.se,
                                qtable,
                                cosines,
                                &mut dc_pred[slot],
                                &mut planes[comp_idx],
                                spec.stride,
                                (bx * 8, by * 8),
                            )
                            .ok_or((
                                blocks_done,
                                CodecError::Corrupt("12-bit JPEG entropy data"),
                            ))?;
                            blocks_done += 1;
                        }
                    }
                }
                mcu_index += 1;
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "8x8 DCT block decode into component plane"
)]
fn decode_one_block(
    reader: &mut EntropyReader<'_>,
    dc_table: &HuffTable,
    ac_table: Option<&HuffTable>,
    se: usize,
    qtable: &[u16; 64],
    cosines: &[[f64; 8]; 8],
    dc_pred: &mut i32,
    plane: &mut [u16],
    stride: usize,
    (origin_x, origin_y): (usize, usize),
) -> Option<()> {
    let mut zz = [0_i32; 64];
    let dc_cat = dc_table.decode(reader)?;
    let diff = reader.receive_extend(dc_cat)?;
    *dc_pred = dc_pred.wrapping_add(diff);
    zz[0] = *dc_pred;

    if let Some(ac) = ac_table {
        let mut k = 1_usize;
        while k <= se {
            let rs = ac.decode(reader)?;
            let run = usize::from(rs >> 4);
            let cat = rs & 0x0f;
            if cat == 0 {
                if run == 15 {
                    k += 16;
                    continue;
                }
                break;
            }
            k += run;
            if k > se {
                return None;
            }
            zz[k] = reader.receive_extend(cat)?;
            k += 1;
        }
    }

    let mut dequant = [0.0_f64; 64];
    for i in 0..64 {
        if zz[i] != 0 {
            dequant[ZIGZAG[i]] = f64::from(zz[i]) * f64::from(qtable[i]);
        }
    }

    let mut rows_out = [0.0_f64; 64];
    for row in 0..8 {
        let src = &dequant[row * 8..row * 8 + 8];
        for x in 0..8 {
            let mut sum = 0.0_f64;
            for u in 0..8 {
                sum += src[u] * cosines[u][x];
            }
            rows_out[row * 8 + x] = sum;
        }
    }

    let mut block_out = [[0_u16; 8]; 8];
    for (y, out_row) in block_out.iter_mut().enumerate() {
        for (x, out_sample) in out_row.iter_mut().enumerate() {
            let mut sum = 0.0_f64;
            for (v, cos_row) in cosines.iter().enumerate() {
                sum += rows_out[v * 8 + x] * cos_row[y];
            }
            let shifted = (sum + LEVEL_SHIFT_12BIT).round() as i32;
            *out_sample = shifted.clamp(0, MAX_12BIT) as u16;
        }
        let dst_row = (origin_y + y) * stride + origin_x;
        if let Some(dst) = plane.get_mut(dst_row..dst_row + 8) {
            dst.copy_from_slice(out_row);
        }
    }
    Some(())
}

/// Precomputes `0.5 * C(u) * cos((2x + 1) * u * pi / 16)` for `u, x in 0..8`.
fn build_idct_table() -> [[f64; 8]; 8] {
    let mut table = [[0.0_f64; 8]; 8];
    let inv_sqrt2 = 0.5_f64.sqrt();
    for (u, row) in table.iter_mut().enumerate() {
        let cu = if u == 0 { 0.5 * inv_sqrt2 } else { 0.5 };
        for (x, cell) in row.iter_mut().enumerate() {
            *cell = cu * (((2 * x + 1) * u) as f64 * PI / 16.0).cos();
        }
    }
    table
}

fn sample_component(
    spec: &ComponentSpec,
    plane: &[u16],
    (x, y): (usize, usize),
    (h_max, v_max): (usize, usize),
) -> u16 {
    if spec.h_samp == h_max && spec.v_samp == v_max {
        return plane[y * spec.stride + x];
    }
    let fx = ((x as f64 + 0.5) * spec.h_samp as f64 / h_max as f64 - 0.5)
        .clamp(0.0, spec.width.saturating_sub(1) as f64);
    let fy = ((y as f64 + 0.5) * spec.v_samp as f64 / v_max as f64 - 0.5)
        .clamp(0.0, spec.height.saturating_sub(1) as f64);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(spec.width.saturating_sub(1));
    let y1 = (y0 + 1).min(spec.height.saturating_sub(1));
    let tx = fx - x0 as f64;
    let ty = fy - y0 as f64;
    let s00 = f64::from(plane[y0 * spec.stride + x0]);
    let s10 = f64::from(plane[y0 * spec.stride + x1]);
    let s01 = f64::from(plane[y1 * spec.stride + x0]);
    let s11 = f64::from(plane[y1 * spec.stride + x1]);
    let top = s00 + (s10 - s00) * tx;
    let bot = s01 + (s11 - s01) * tx;
    (top + (bot - top) * ty)
        .round()
        .clamp(0.0, MAX_12BIT as f64) as u16
}

#[inline]
const fn scale_12_to_16(sample_12: u16) -> u16 {
    ((sample_12 as u32 * 65_535 + 2047) / 4095) as u16
}

fn compose_12bit_output(
    specs: &[ComponentSpec],
    planes: &[Vec<u16>],
    (h_max, v_max): (usize, usize),
    convert_ycc: bool,
    adobe_invert_cmyk: bool,
    image: &mut ImageData,
) {
    let width = image.width as usize;
    let height = image.height as usize;
    let samples = specs.len();
    let stride = image.stride;

    for y in 0..height {
        let row_bytes = &mut image.data[y * stride..y * stride + width * samples * 2];
        for (x, pixel_bytes) in row_bytes.chunks_exact_mut(samples * 2).enumerate() {
            let mut p = [0_u16; 4];
            for (c, (spec, plane)) in specs.iter().zip(planes).enumerate() {
                p[c] = sample_component(spec, plane, (x, y), (h_max, v_max));
            }
            if convert_ycc && samples >= 3 {
                let luma = f64::from(p[0]);
                let cb = f64::from(p[1]) - LEVEL_SHIFT_12BIT;
                let cr = f64::from(p[2]) - LEVEL_SHIFT_12BIT;
                let rgb = [
                    luma + 1.402 * cr,
                    luma - 0.344_136 * cb - 0.714_136 * cr,
                    luma + 1.772 * cb,
                ]
                .map(|v| v.round().clamp(0.0, MAX_12BIT as f64) as u16);
                if samples == 4 {
                    p[0] = MAX_12BIT as u16 - rgb[0];
                    p[1] = MAX_12BIT as u16 - rgb[1];
                    p[2] = MAX_12BIT as u16 - rgb[2];
                } else {
                    p[..3].copy_from_slice(&rgb);
                }
            }
            if samples == 4 && adobe_invert_cmyk {
                for s in &mut p[..4] {
                    *s = MAX_12BIT as u16 - *s;
                }
            }
            for (dst, &s12) in pixel_bytes
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&p[..samples])
            {
                dst.copy_from_slice(&scale_12_to_16(s12).to_be_bytes());
            }
        }
    }
}
