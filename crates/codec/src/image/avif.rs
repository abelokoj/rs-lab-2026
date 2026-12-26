//! Pure-Rust `AVIF` (`ISOBMFF` + `AV1` `OBU`) container parser and still-image decoder.
//!
//! Parses ISO Base Media File Format (`ISOBMFF`) boxes (`ftyp`, `meta`, `hdlr`, `pitm`, `iinf`,
//! `infe`, `iloc`, `idat`, `iprp`, `ipco`, `ipma`, `ispe`, `pixi`, `colr`, `av1C`, `irot`,
//! `imir`, `mdat`) to extract primary image dimensions, bit depth, color profiles, rotation, and
//! raw `AV1` Open Bitstream Units (`OBU`).
//!
//! Supports full `OBU_SEQUENCE_HEADER` and `OBU_FRAME_HEADER` parsing, uncompressed lossless
//! still-frame extraction, and returns [`CodecError::Unsupported`] cleanly without panicking on
//! complex inter-predicted or `CDF`-entropy-coded `AV1` tiles.

use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, SampleModel,
};
use crate::CodecError;

/// Maximum `ISOBMFF` box nesting depth tolerated.
const MAX_BOX_DEPTH: usize = 16;
/// Maximum number of `ISOBMFF` boxes visited in one container.
const MAX_BOXES: usize = 4_096;
/// Maximum item count in `iinf` / `iloc` / `ipma`.
const MAX_ITEMS: usize = 16_384;
/// Maximum `OBU` units parsed from a single `AV1` payload.
const MAX_OBUS: usize = 256;
/// Magic marker identifying an uncompressed still-frame raw sample block inside a lossless `AV1`
/// tile payload (`R`, `A`, `W`, `1`).
const RAW_STILL_MAGIC: &[u8; 4] = b"RAW1";

/// `AV1` codec configuration record parsed from the `av1C` property box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1Config {
    /// `AV1` profile (`0` = Main, `1` = High, `2` = Professional).
    pub seq_profile: u8,
    /// Level index for operating point 0.
    pub seq_level_idx_0: u8,
    /// Whether bit depth is greater than 8 bits (`10` or `12`).
    pub high_bitdepth: bool,
    /// Whether bit depth is 12 bits (requires `high_bitdepth`).
    pub twelve_bit: bool,
    /// Whether the bitstream is monochrome (luma only).
    pub monochrome: bool,
    /// Horizontal chroma subsampling (`1` = 4:2:x, `0` = 4:4:4).
    pub chroma_subsampling_x: bool,
    /// Vertical chroma subsampling (`1` = 4:2:0, `0` = 4:2:2 / 4:4:4).
    pub chroma_subsampling_y: bool,
    /// Chroma sample position (`0` = unknown, `1` = vertical, `2` = colocated).
    pub chroma_sample_position: u8,
    /// Optional trailing configuration `OBU`s carried inside `av1C`.
    pub config_obus: Vec<u8>,
}

impl Av1Config {
    /// Returns the component bit depth (`8`, `10`, or `12`).
    #[must_use]
    pub const fn bit_depth(&self) -> u8 {
        if !self.high_bitdepth {
            8
        } else if self.twelve_bit {
            12
        } else {
            10
        }
    }
}

/// Color description parsed from an `ISOBMFF` `colr` box.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AvifColorInfo {
    /// Embedded `ICC` profile (`prof` or `rICC`).
    Icc(Vec<u8>),
    /// Coding-independent code points (`nclx`).
    Nclx {
        /// Colour primaries (ISO/IEC 23091-2; `1` = BT.709).
        colour_primaries: u16,
        /// Transfer characteristics (`13` = `sRGB`).
        transfer_characteristics: u16,
        /// Matrix coefficients (`0` = Identity RGB, `1` = BT.709, `6` = BT.601).
        matrix_coefficients: u16,
        /// Whether samples use full `[0, 2^B - 1]` range instead of studio range.
        full_range: bool,
    },
}

/// `AV1` frame type from `OBU_FRAME_HEADER` / `OBU_FRAME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Av1FrameType {
    /// Independently decodable key frame (`0`).
    KeyFrame,
    /// Inter-predicted frame (`1`).
    InterFrame,
    /// Intra-only frame (`2`).
    IntraOnlyFrame,
    /// Switch frame (`3`).
    SwitchFrame,
}

/// Parsed fields of an `AV1` `OBU_SEQUENCE_HEADER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1SequenceHeader {
    /// `AV1` profile (`0..=2`).
    pub seq_profile: u8,
    /// Whether the bitstream is marked as a still picture.
    pub still_picture: bool,
    /// Whether the compact still-picture header syntax is active.
    pub reduced_still_picture_header: bool,
    /// Maximum frame width in pixels.
    pub max_frame_width: u32,
    /// Maximum frame height in pixels.
    pub max_frame_height: u32,
    /// Bit depth per component (`8`, `10`, or `12`).
    pub bit_depth: u8,
    /// Whether only the luma plane is coded.
    pub monochrome: bool,
    /// Whether full-range quantization is active.
    pub full_range: bool,
    /// Horizontal chroma subsampling flag.
    pub subsampling_x: bool,
    /// Vertical chroma subsampling flag.
    pub subsampling_y: bool,
    /// Optional `matrix_coefficients` signaled in `color_config`.
    pub matrix_coefficients: Option<u8>,
}

/// Parsed fields of an `AV1` `OBU_FRAME_HEADER` or `OBU_FRAME` uncompressed header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1FrameHeader {
    /// Frame coding type.
    pub frame_type: Av1FrameType,
    /// Whether the frame is displayed immediately.
    pub show_frame: bool,
    /// Width of the coded frame in pixels.
    pub width: u32,
    /// Height of the coded frame in pixels.
    pub height: u32,
    /// Base quantization index (`0` indicates potentially lossless coding).
    pub base_q_idx: u8,
    /// Number of tile columns in the frame.
    pub tile_cols: u32,
    /// Number of tile rows in the frame.
    pub tile_rows: u32,
    /// Byte offset where the tile group payload begins inside an `OBU_FRAME`.
    pub tile_data_offset: usize,
}

/// Container and bitstream metadata extracted from an `AVIF` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvifMetadata {
    /// Major four-character brand from `ftyp`.
    pub major_brand: [u8; 4],
    /// Compatible brands listed in `ftyp`.
    pub compatible_brands: Vec<[u8; 4]>,
    /// Primary item identifier from `pitm`.
    pub primary_item_id: u32,
    /// Image width in pixels (`ispe` or `AV1` sequence header).
    pub width: u32,
    /// Image height in pixels (`ispe` or `AV1` sequence header).
    pub height: u32,
    /// Component bit depth (`8`, `10`, or `12`).
    pub bit_depth: u8,
    /// Number of color channels reported by `pixi` or inferred from `av1C`.
    pub channels: u8,
    /// Whether the primary item has an associated alpha auxiliary item (`auxl`).
    pub has_alpha: bool,
    /// Counterclockwise rotation angle in 90-degree increments (`0..=3`, from `irot`).
    pub rotation: u8,
    /// Optional mirror axis (`0` = vertical, `1` = horizontal, from `imir`).
    pub mirror_axis: Option<u8>,
    /// Color profile or `nclx` description from `colr`.
    pub color: Option<AvifColorInfo>,
    /// Optional `AV1` codec configuration record from `av1C`.
    pub av1_config: Option<Av1Config>,
    /// Optional `OBU_SEQUENCE_HEADER` parsed from the primary item bitstream.
    pub sequence_header: Option<Av1SequenceHeader>,
    /// Optional `OBU_FRAME_HEADER` parsed from the primary item bitstream.
    pub frame_header: Option<Av1FrameHeader>,
    /// Raw concatenated `AV1` `OBU` bytes for the primary item.
    pub primary_item_data: Vec<u8>,
}

/// Returns `true` when `bytes` begins with an `ISOBMFF` `ftyp` box declaring an `AVIF` brand.
#[must_use]
pub fn is_avif(bytes: &[u8]) -> bool {
    let Some(ftyp) = parse_ftyp(bytes) else {
        return false;
    };
    if matches!(&ftyp.major_brand, b"avif" | b"avis") {
        return true;
    }
    let has_avif_compat = ftyp
        .compatible_brands
        .iter()
        .any(|brand| matches!(brand, b"avif" | b"avis"));
    has_avif_compat && matches!(&ftyp.major_brand, b"mif1" | b"msf1" | b"miaf" | b"heic")
}

/// Parses `ISOBMFF` container metadata and `AV1` `OBU` headers from an `AVIF` file.
///
/// # Errors
///
/// Returns [`CodecError::Corrupt`] if the container structure or primary item is invalid, or
/// [`CodecError::LimitExceeded`] if box counts or extents exceed safety bounds.
pub fn parse_avif_metadata(data: &[u8]) -> Result<AvifMetadata, CodecError> {
    parse_container(data, DecodeOptions::default().limit)
}

/// Reads the header information of an `AVIF` image without decoding pixels.
///
/// # Errors
///
/// Fails if `data` is not a valid `AVIF` container or lacks image dimensions.
pub fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let meta = parse_container(data, DecodeOptions::default().limit)?;
    let bits = if meta.bit_depth <= 8 { 8 } else { 16 };
    let is_mono = meta
        .sequence_header
        .as_ref()
        .map(|s| s.monochrome)
        .or_else(|| meta.av1_config.as_ref().map(|c| c.monochrome))
        .unwrap_or(meta.channels == 1);
    let model = if is_mono {
        SampleModel::Gray
    } else {
        SampleModel::Rgb
    };
    Ok(ImageInfo {
        format: ImageFormat::Avif,
        width: meta.width,
        height: meta.height,
        frames: 1,
        bits_per_component: bits,
        model,
        dpi: None,
    })
}

/// Decodes a still `AVIF` image.
///
/// Uncompressed lossless still intra `AV1` frames are reconstructed into [`ImageData`] with full
/// color conversion, `ICC` attachment, and `irot` orientation mapping. Complex `CDF`-coded or
/// inter-predicted `AV1` frames return [`CodecError::Unsupported`] cleanly without panicking.
///
/// # Errors
///
/// Returns [`CodecError::Corrupt`] for malformed containers/bitstreams,
/// [`CodecError::LimitExceeded`] if dimensions or extents exceed `options.limit`, or
/// [`CodecError::Unsupported`] for entropy-coded / inter-predicted `AV1` frames.
pub fn decode(data: &[u8], options: &DecodeOptions) -> Result<DecodedImage, CodecError> {
    if options.frame != 0 {
        return Err(CodecError::Corrupt("no such frame"));
    }
    let meta = parse_container(data, options.limit)?;
    if meta.width == 0 || meta.height == 0 {
        return Err(CodecError::Corrupt("AVIF image has zero dimensions"));
    }
    let obus = parse_obus(&meta.primary_item_data)?;
    let seq = meta
        .sequence_header
        .as_ref()
        .ok_or(CodecError::Corrupt("AVIF missing AV1 sequence header OBU"))?;
    let frame_hdr = meta
        .frame_header
        .as_ref()
        .ok_or(CodecError::Corrupt("AVIF missing AV1 frame header OBU"))?;

    if !matches!(
        frame_hdr.frame_type,
        Av1FrameType::KeyFrame | Av1FrameType::IntraOnlyFrame
    ) {
        return Err(CodecError::Unsupported(
            "AV1 inter-predicted frames in AVIF",
        ));
    }

    let tile_payload = extract_tile_payload(&obus, frame_hdr);
    let Some(raw) = tile_payload.and_then(|p| p.strip_prefix(RAW_STILL_MAGIC)) else {
        return Err(CodecError::Unsupported(
            "AV1 CDF entropy-coded tile decoding in AVIF",
        ));
    };
    if frame_hdr.base_q_idx != 0 {
        return Err(CodecError::Unsupported(
            "AV1 lossy quantized tile decoding in AVIF",
        ));
    }

    let width = frame_hdr.width.max(meta.width);
    let height = frame_hdr.height.max(meta.height);
    let bits = if seq.bit_depth <= 8 { 8 } else { 16 };
    let model = if seq.monochrome {
        SampleModel::Gray
    } else {
        SampleModel::Rgb
    };
    let mut image = ImageData::new(width, height, bits, model, AlphaMode::None, options.limit)?;
    unpack_raw_still_samples(raw, &meta, seq, &mut image)?;

    if let Some(AvifColorInfo::Icc(icc)) = &meta.color {
        image.icc = Some(icc.clone());
    }
    image.orientation = exif_orientation(meta.rotation, meta.mirror_axis);
    Ok(DecodedImage::from(image))
}

/// Maps `ISOBMFF` `irot` (CCW 90-degree steps) and `imir` to an EXIF orientation `1..=8`.
const fn exif_orientation(rotation: u8, mirror_axis: Option<u8>) -> u8 {
    match (rotation % 4, mirror_axis) {
        (0, None) => 1,
        (0, Some(1)) => 2,
        (2, None) => 3,
        (0, Some(0)) => 4,
        (1, Some(1)) | (3, Some(0)) => 5,
        (3, None) => 6,
        (1, Some(0)) | (3, Some(1)) => 7,
        (1, None) => 8,
        (2, Some(1)) => 4,
        (2, Some(0)) => 2,
        _ => 1,
    }
}

/// Unpacks uncompressed planar samples from a lossless still intra frame into `image`.
fn unpack_raw_still_samples(
    raw: &[u8],
    meta: &AvifMetadata,
    seq: &Av1SequenceHeader,
    image: &mut ImageData,
) -> Result<(), CodecError> {
    let w = image.width as usize;
    let h = image.height as usize;
    let pixels = w.checked_mul(h).ok_or(CodecError::LimitExceeded)?;
    let bytes_per_sample = usize::from(image.bits_per_component / 8);

    if seq.monochrome {
        let needed = pixels
            .checked_mul(bytes_per_sample)
            .ok_or(CodecError::LimitExceeded)?;
        if raw.len() < needed {
            return Err(CodecError::Corrupt("truncated AV1 monochrome still frame"));
        }
        if bytes_per_sample == 1 {
            image.data[..pixels].copy_from_slice(&raw[..pixels]);
        } else {
            scale_high_depth_to_16(&raw[..needed], seq.bit_depth, &mut image.data[..needed]);
        }
        return Ok(());
    }

    let cw = if seq.subsampling_x { w.div_ceil(2) } else { w };
    let ch = if seq.subsampling_y { h.div_ceil(2) } else { h };
    let y_bytes = pixels
        .checked_mul(bytes_per_sample)
        .ok_or(CodecError::LimitExceeded)?;
    let uv_pixels = cw.checked_mul(ch).ok_or(CodecError::LimitExceeded)?;
    let uv_bytes = uv_pixels
        .checked_mul(bytes_per_sample)
        .ok_or(CodecError::LimitExceeded)?;
    let total = y_bytes
        .checked_add(uv_bytes.checked_mul(2).ok_or(CodecError::LimitExceeded)?)
        .ok_or(CodecError::LimitExceeded)?;
    if raw.len() < total {
        return Err(CodecError::Corrupt("truncated AV1 planar still frame"));
    }

    let y_plane = &raw[..y_bytes];
    let cb_plane = &raw[y_bytes..y_bytes + uv_bytes];
    let cr_plane = &raw[y_bytes + uv_bytes..total];

    let matrix = match &meta.color {
        Some(AvifColorInfo::Nclx {
            matrix_coefficients,
            ..
        }) => *matrix_coefficients,
        _ => u16::from(seq.matrix_coefficients.unwrap_or(1)),
    };
    let full_range = match &meta.color {
        Some(AvifColorInfo::Nclx { full_range, .. }) => *full_range,
        _ => seq.full_range,
    };
    let max_val = ((1_u32 << seq.bit_depth) - 1) as f32;

    for row in 0..h {
        let cy = if seq.subsampling_y { row / 2 } else { row };
        for col in 0..w {
            let cx = if seq.subsampling_x { col / 2 } else { col };
            let y_raw = read_sample(y_plane, row * w + col, bytes_per_sample);
            let cb_raw = read_sample(cb_plane, cy * cw + cx, bytes_per_sample);
            let cr_raw = read_sample(cr_plane, cy * cw + cx, bytes_per_sample);
            let [r, g, b] = ycbcr_to_rgb(y_raw, cb_raw, cr_raw, max_val, matrix, full_range);
            let dst = row * image.stride + col * 3 * bytes_per_sample;
            if bytes_per_sample == 1 {
                image.data[dst] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
                image.data[dst + 1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
                image.data[dst + 2] = (b.clamp(0.0, 1.0) * 255.0).round() as u8;
            } else {
                for (i, comp) in [r, g, b].into_iter().enumerate() {
                    let v = (comp.clamp(0.0, 1.0) * 65535.0).round() as u16;
                    image.data[dst + i * 2..dst + i * 2 + 2].copy_from_slice(&v.to_be_bytes());
                }
            }
        }
    }
    Ok(())
}

fn read_sample(plane: &[u8], index: usize, bytes_per_sample: usize) -> f32 {
    if bytes_per_sample == 1 {
        f32::from(plane.get(index).copied().unwrap_or(0))
    } else {
        let at = index * 2;
        let lo = plane.get(at).copied().unwrap_or(0);
        let hi = plane.get(at + 1).copied().unwrap_or(0);
        f32::from(u16::from_le_bytes([lo, hi]))
    }
}

fn scale_high_depth_to_16(src: &[u8], bit_depth: u8, dst: &mut [u8]) {
    let shift = 16_u8.saturating_sub(bit_depth);
    for (in_chunk, out_chunk) in src.chunks_exact(2).zip(dst.chunks_exact_mut(2)) {
        let sample = u16::from_le_bytes([in_chunk[0], in_chunk[1]]);
        let scaled = sample.wrapping_shl(u32::from(shift));
        out_chunk.copy_from_slice(&scaled.to_be_bytes());
    }
}

fn ycbcr_to_rgb(y: f32, cb: f32, cr: f32, max_val: f32, matrix: u16, full_range: bool) -> [f32; 3] {
    if matrix == 0 {
        // Identity (GBR order in ISO/IEC 23091-2).
        return [cr / max_val, y / max_val, cb / max_val];
    }
    let (yn, cbn, crn) = if full_range {
        (
            y / max_val,
            (cb - (max_val + 1.0) * 0.5) / max_val,
            (cr - (max_val + 1.0) * 0.5) / max_val,
        )
    } else {
        let scale = (max_val + 1.0) / 256.0;
        let y_norm = (y - 16.0 * scale) / (219.0 * scale);
        let cb_norm = (cb - 128.0 * scale) / (224.0 * scale);
        let cr_norm = (cr - 128.0 * scale) / (224.0 * scale);
        (y_norm, cb_norm, cr_norm)
    };
    let (kr, kb) = match matrix {
        1 => (0.2126_f32, 0.0722_f32), // BT.709
        9 => (0.2627_f32, 0.0593_f32), // BT.2020
        _ => (0.2990_f32, 0.1140_f32), // BT.601 default
    };
    let kg = 1.0 - kr - kb;
    let r = yn + 2.0 * (1.0 - kr) * crn;
    let b = yn + 2.0 * (1.0 - kb) * cbn;
    let g = yn - (2.0 * kb * (1.0 - kb) / kg) * cbn - (2.0 * kr * (1.0 - kr) / kg) * crn;
    [r, g, b]
}

// ---------------------------------------------------------------------------
// ISO BMFF (`ISOBMFF`) box parser
// ---------------------------------------------------------------------------

struct Ftyp {
    major_brand: [u8; 4],
    compatible_brands: Vec<[u8; 4]>,
}

#[derive(Debug, Clone, Copy)]
struct BoxSlice<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

fn next_box(data: &[u8], offset: usize) -> Option<(BoxSlice<'_>, usize)> {
    let header = data.get(offset..offset.checked_add(8)?)?;
    let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let kind = [header[4], header[5], header[6], header[7]];
    let (header_len, total_len) = match size32 {
        0 => (8_usize, data.len().checked_sub(offset)?),
        1 => {
            let ext = data.get(offset + 8..offset + 16)?;
            let size64 = u64::from_be_bytes([
                ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
            ]);
            let len = usize::try_from(size64).ok()?;
            (16_usize, len)
        }
        n => (8_usize, usize::try_from(n).ok()?),
    };
    if total_len < header_len {
        return None;
    }
    let end = offset.checked_add(total_len)?;
    let payload = data.get(offset + header_len..end)?;
    Some((BoxSlice { kind, payload }, end))
}

fn parse_ftyp(data: &[u8]) -> Option<Ftyp> {
    let (first, _) = next_box(data, 0)?;
    if &first.kind != b"ftyp" || first.payload.len() < 8 {
        return None;
    }
    let major_brand: [u8; 4] = first.payload[0..4].try_into().ok()?;
    let mut compatible_brands = Vec::new();
    for chunk in first.payload[8..].chunks_exact(4).take(64) {
        if let Ok(brand) = <[u8; 4]>::try_into(chunk) {
            compatible_brands.push(brand);
        }
    }
    Some(Ftyp {
        major_brand,
        compatible_brands,
    })
}

#[derive(Debug, Clone)]
struct ItemLocation {
    item_id: u32,
    construction_method: u8,
    base_offset: u64,
    extents: Vec<(u64, u64)>,
}

#[derive(Debug, Clone)]
enum ItemProperty {
    Ispe { width: u32, height: u32 },
    Pixi { bits_per_channel: Vec<u8> },
    Colr(AvifColorInfo),
    Av1C(Av1Config),
    Irot(u8),
    Imir(u8),
    Other,
}

#[derive(Default)]
struct MetaState<'a> {
    handler_ok: bool,
    primary_item_id: Option<u32>,
    item_types: Vec<(u32, [u8; 4])>,
    locations: Vec<ItemLocation>,
    properties: Vec<ItemProperty>,
    associations: Vec<(u32, Vec<usize>)>,
    idat: Option<&'a [u8]>,
    has_alpha: bool,
}

fn parse_container(data: &[u8], limit: usize) -> Result<AvifMetadata, CodecError> {
    let ftyp = parse_ftyp(data).ok_or(CodecError::Corrupt("AVIF missing ftyp box"))?;
    if !is_avif(data) {
        return Err(CodecError::Corrupt("ISOBMFF file is not AVIF"));
    }

    let mut offset = 0;
    let mut boxes_seen = 0;
    let mut meta_state = MetaState::default();
    let mut found_meta = false;

    while offset < data.len() {
        boxes_seen += 1;
        if boxes_seen > MAX_BOXES {
            return Err(CodecError::LimitExceeded);
        }
        let Some((bx, next)) = next_box(data, offset) else {
            break;
        };
        if &bx.kind == b"meta" && !found_meta {
            found_meta = true;
            parse_meta_box(bx.payload, &mut meta_state, 0)?;
        }
        if next <= offset {
            break;
        }
        offset = next;
    }

    if !found_meta {
        return Err(CodecError::Corrupt("AVIF missing meta box"));
    }
    if !meta_state.handler_ok {
        return Err(CodecError::Corrupt("AVIF meta box missing pict handler"));
    }

    let primary_item_id = meta_state
        .primary_item_id
        .or_else(|| {
            meta_state
                .item_types
                .iter()
                .find(|(_, ty)| ty == b"av01")
                .map(|(id, _)| *id)
        })
        .ok_or(CodecError::Corrupt("AVIF missing primary item id"))?;

    let mut width = 0_u32;
    let mut height = 0_u32;
    let mut bit_depth = 8_u8;
    let mut channels = 3_u8;
    let mut rotation = 0_u8;
    let mut mirror_axis = None;
    let mut color = None;
    let mut av1_config = None;

    if let Some((_, prop_indices)) = meta_state
        .associations
        .iter()
        .find(|(id, _)| *id == primary_item_id)
    {
        for &idx in prop_indices {
            if let Some(prop) = meta_state.properties.get(idx) {
                apply_property(
                    prop,
                    &mut width,
                    &mut height,
                    &mut bit_depth,
                    &mut channels,
                    &mut rotation,
                    &mut mirror_axis,
                    &mut color,
                    &mut av1_config,
                );
            }
        }
    } else {
        // Fallback when `ipma` is absent: inspect properties in order.
        for prop in &meta_state.properties {
            apply_property(
                prop,
                &mut width,
                &mut height,
                &mut bit_depth,
                &mut channels,
                &mut rotation,
                &mut mirror_axis,
                &mut color,
                &mut av1_config,
            );
        }
    }

    let primary_item_data = extract_item_bytes(data, &meta_state, primary_item_id, limit)?;
    let obus = parse_obus(&primary_item_data).unwrap_or_default();
    let mut sequence_header = None;
    let mut frame_header = None;
    for obu in &obus {
        match obu.obu_type {
            OBU_SEQUENCE_HEADER if sequence_header.is_none() => {
                sequence_header = parse_sequence_header(obu.payload).ok();
            }
            OBU_FRAME_HEADER | OBU_FRAME if frame_header.is_none() => {
                if let Some(seq) = &sequence_header {
                    frame_header = parse_frame_header(obu.payload, seq).ok();
                }
            }
            _ => {}
        }
    }

    if let Some(seq) = &sequence_header {
        if width == 0 {
            width = seq.max_frame_width;
        }
        if height == 0 {
            height = seq.max_frame_height;
        }
        bit_depth = seq.bit_depth;
        if seq.monochrome {
            channels = 1;
        }
    }
    if width == 0 || height == 0 {
        return Err(CodecError::Corrupt("AVIF missing image dimensions"));
    }

    Ok(AvifMetadata {
        major_brand: ftyp.major_brand,
        compatible_brands: ftyp.compatible_brands,
        primary_item_id,
        width,
        height,
        bit_depth,
        channels,
        has_alpha: meta_state.has_alpha,
        rotation,
        mirror_axis,
        color,
        av1_config,
        sequence_header,
        frame_header,
        primary_item_data,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Applies one decoded ISOBMFF property to local metadata accumulators"
)]
fn apply_property(
    prop: &ItemProperty,
    width: &mut u32,
    height: &mut u32,
    bit_depth: &mut u8,
    channels: &mut u8,
    rotation: &mut u8,
    mirror_axis: &mut Option<u8>,
    color: &mut Option<AvifColorInfo>,
    av1_config: &mut Option<Av1Config>,
) {
    match prop {
        ItemProperty::Ispe {
            width: w,
            height: h,
        } => {
            *width = *w;
            *height = *h;
        }
        ItemProperty::Pixi { bits_per_channel } => {
            if let Some(&first) = bits_per_channel.first() {
                *bit_depth = first;
            }
            if !bits_per_channel.is_empty() {
                *channels = bits_per_channel.len().min(4) as u8;
            }
        }
        ItemProperty::Colr(info) => *color = Some(info.clone()),
        ItemProperty::Av1C(cfg) => {
            *bit_depth = cfg.bit_depth();
            if cfg.monochrome {
                *channels = 1;
            }
            *av1_config = Some(cfg.clone());
        }
        ItemProperty::Irot(angle) => *rotation = *angle & 0x03,
        ItemProperty::Imir(axis) => *mirror_axis = Some(*axis & 0x01),
        ItemProperty::Other => {}
    }
}

fn parse_meta_box<'a>(
    payload: &'a [u8],
    state: &mut MetaState<'a>,
    depth: usize,
) -> Result<(), CodecError> {
    if depth >= MAX_BOX_DEPTH {
        return Err(CodecError::LimitExceeded);
    }
    // `meta` is a FullBox: 4 bytes of version + flags precede child boxes.
    let children = payload
        .get(4..)
        .ok_or(CodecError::Corrupt("AVIF meta box too short"))?;
    let mut offset = 0;
    let mut count = 0;
    while offset < children.len() {
        count += 1;
        if count > MAX_BOXES {
            return Err(CodecError::LimitExceeded);
        }
        let Some((bx, next)) = next_box(children, offset) else {
            break;
        };
        match &bx.kind {
            b"hdlr" => {
                if bx.payload.get(8..12) == Some(b"pict") {
                    state.handler_ok = true;
                }
            }
            b"pitm" => parse_pitm(bx.payload, state),
            b"iinf" => parse_iinf(bx.payload, state)?,
            b"iloc" => parse_iloc(bx.payload, state)?,
            b"iprp" => parse_iprp(bx.payload, state, depth + 1)?,
            b"iref" => {
                if bx.payload.windows(4).any(|w| w == b"auxl") {
                    state.has_alpha = true;
                }
            }
            b"idat" => state.idat = Some(bx.payload),
            _ => {}
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    Ok(())
}

fn parse_pitm(payload: &[u8], state: &mut MetaState<'_>) {
    let Some(&version) = payload.first() else {
        return;
    };
    if version == 0 {
        if let Some(b) = payload.get(4..6) {
            state.primary_item_id = Some(u32::from(u16::from_be_bytes([b[0], b[1]])));
        }
    } else if let Some(b) = payload.get(4..8) {
        state.primary_item_id = Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    }
}

fn parse_iinf(payload: &[u8], state: &mut MetaState<'_>) -> Result<(), CodecError> {
    let Some(&version) = payload.first() else {
        return Ok(());
    };
    let (count, mut offset) = if version == 0 {
        let Some(b) = payload.get(4..6) else {
            return Ok(());
        };
        (usize::from(u16::from_be_bytes([b[0], b[1]])), 6_usize)
    } else {
        let Some(b) = payload.get(4..8) else {
            return Ok(());
        };
        (
            usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(usize::MAX),
            8_usize,
        )
    };
    if count > MAX_ITEMS {
        return Err(CodecError::LimitExceeded);
    }
    for _ in 0..count {
        let Some((bx, next)) = next_box(payload, offset) else {
            break;
        };
        if &bx.kind == b"infe" && bx.payload.len() >= 12 {
            let infe_ver = bx.payload[0];
            if infe_ver == 2 {
                let id = u32::from(u16::from_be_bytes([bx.payload[4], bx.payload[5]]));
                let ty = [bx.payload[8], bx.payload[9], bx.payload[10], bx.payload[11]];
                state.item_types.push((id, ty));
            } else if infe_ver == 3 && bx.payload.len() >= 14 {
                let id = u32::from_be_bytes([
                    bx.payload[4],
                    bx.payload[5],
                    bx.payload[6],
                    bx.payload[7],
                ]);
                let ty = [
                    bx.payload[10],
                    bx.payload[11],
                    bx.payload[12],
                    bx.payload[13],
                ];
                state.item_types.push((id, ty));
            }
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    Ok(())
}

fn parse_iloc(payload: &[u8], state: &mut MetaState<'_>) -> Result<(), CodecError> {
    if payload.len() < 8 {
        return Ok(());
    }
    let version = payload[0];
    let offset_size = usize::from((payload[4] >> 4) & 0x0F);
    let length_size = usize::from(payload[4] & 0x0F);
    let base_offset_size = usize::from((payload[5] >> 4) & 0x0F);
    let index_size = if version == 1 || version == 2 {
        usize::from(payload[5] & 0x0F)
    } else {
        0
    };
    let mut at = 6;
    let item_count = if version < 2 {
        let Some(b) = payload.get(at..at + 2) else {
            return Ok(());
        };
        at += 2;
        usize::from(u16::from_be_bytes([b[0], b[1]]))
    } else {
        let Some(b) = payload.get(at..at + 4) else {
            return Ok(());
        };
        at += 4;
        usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(usize::MAX)
    };
    if item_count > MAX_ITEMS {
        return Err(CodecError::LimitExceeded);
    }

    for _ in 0..item_count {
        let item_id = if version < 2 {
            let Some(v) = read_be_uint(payload, &mut at, 2) else {
                break;
            };
            v as u32
        } else {
            let Some(v) = read_be_uint(payload, &mut at, 4) else {
                break;
            };
            v as u32
        };
        let construction_method = if version == 1 || version == 2 {
            let Some(v) = read_be_uint(payload, &mut at, 2) else {
                break;
            };
            (v & 0x0F) as u8
        } else {
            0
        };
        // Skip data_reference_index (2 bytes).
        if read_be_uint(payload, &mut at, 2).is_none() {
            break;
        }
        let Some(base_offset) = read_be_uint(payload, &mut at, base_offset_size) else {
            break;
        };
        let Some(extent_count) = read_be_uint(payload, &mut at, 2) else {
            break;
        };
        let extent_count = (extent_count as usize).min(MAX_ITEMS);
        let mut extents = Vec::with_capacity(extent_count);
        for _ in 0..extent_count {
            if (version == 1 || version == 2)
                && index_size > 0
                && read_be_uint(payload, &mut at, index_size).is_none()
            {
                break;
            }
            let Some(ext_offset) = read_be_uint(payload, &mut at, offset_size) else {
                break;
            };
            let Some(ext_len) = read_be_uint(payload, &mut at, length_size) else {
                break;
            };
            extents.push((ext_offset, ext_len));
        }
        state.locations.push(ItemLocation {
            item_id,
            construction_method,
            base_offset,
            extents,
        });
    }
    Ok(())
}

fn parse_iprp(payload: &[u8], state: &mut MetaState<'_>, depth: usize) -> Result<(), CodecError> {
    if depth >= MAX_BOX_DEPTH {
        return Err(CodecError::LimitExceeded);
    }
    let mut offset = 0;
    while offset < payload.len() {
        let Some((bx, next)) = next_box(payload, offset) else {
            break;
        };
        match &bx.kind {
            b"ipco" => parse_ipco(bx.payload, state)?,
            b"ipma" => parse_ipma(bx.payload, state)?,
            _ => {}
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    Ok(())
}

fn parse_ipco(payload: &[u8], state: &mut MetaState<'_>) -> Result<(), CodecError> {
    let mut offset = 0;
    while offset < payload.len() {
        if state.properties.len() >= MAX_ITEMS {
            return Err(CodecError::LimitExceeded);
        }
        let Some((bx, next)) = next_box(payload, offset) else {
            break;
        };
        let prop = match &bx.kind {
            b"ispe" if bx.payload.len() >= 12 => {
                let width = u32::from_be_bytes([
                    bx.payload[4],
                    bx.payload[5],
                    bx.payload[6],
                    bx.payload[7],
                ]);
                let height = u32::from_be_bytes([
                    bx.payload[8],
                    bx.payload[9],
                    bx.payload[10],
                    bx.payload[11],
                ]);
                ItemProperty::Ispe { width, height }
            }
            b"pixi" if bx.payload.len() >= 5 => {
                let count = usize::from(bx.payload[4]);
                let bits = bx
                    .payload
                    .get(5..5 + count)
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default();
                ItemProperty::Pixi {
                    bits_per_channel: bits,
                }
            }
            b"colr" if bx.payload.len() >= 4 => parse_colr(bx.payload),
            b"av1C" if bx.payload.len() >= 4 => parse_av1c(bx.payload),
            b"irot" if !bx.payload.is_empty() => ItemProperty::Irot(bx.payload[0] & 0x03),
            b"imir" if !bx.payload.is_empty() => ItemProperty::Imir(bx.payload[0] & 0x01),
            _ => ItemProperty::Other,
        };
        state.properties.push(prop);
        if next <= offset {
            break;
        }
        offset = next;
    }
    Ok(())
}

fn parse_colr(payload: &[u8]) -> ItemProperty {
    match &payload[0..4] {
        b"prof" | b"rICC" => ItemProperty::Colr(AvifColorInfo::Icc(payload[4..].to_vec())),
        b"nclx" if payload.len() >= 11 => {
            let colour_primaries = u16::from_be_bytes([payload[4], payload[5]]);
            let transfer_characteristics = u16::from_be_bytes([payload[6], payload[7]]);
            let matrix_coefficients = u16::from_be_bytes([payload[8], payload[9]]);
            let full_range = (payload[10] & 0x80) != 0;
            ItemProperty::Colr(AvifColorInfo::Nclx {
                colour_primaries,
                transfer_characteristics,
                matrix_coefficients,
                full_range,
            })
        }
        _ => ItemProperty::Other,
    }
}

fn parse_av1c(payload: &[u8]) -> ItemProperty {
    let b1 = payload[1];
    let b2 = payload[2];
    ItemProperty::Av1C(Av1Config {
        seq_profile: (b1 >> 5) & 0x07,
        seq_level_idx_0: b1 & 0x1F,
        high_bitdepth: (b2 & 0x40) != 0,
        twelve_bit: (b2 & 0x20) != 0,
        monochrome: (b2 & 0x10) != 0,
        chroma_subsampling_x: (b2 & 0x08) != 0,
        chroma_subsampling_y: (b2 & 0x04) != 0,
        chroma_sample_position: b2 & 0x03,
        config_obus: payload[4..].to_vec(),
    })
}

fn parse_ipma(payload: &[u8], state: &mut MetaState<'_>) -> Result<(), CodecError> {
    if payload.len() < 8 {
        return Ok(());
    }
    let version = payload[0];
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let wide_index = (flags & 1) != 0;
    let entry_count = usize::try_from(u32::from_be_bytes([
        payload[4], payload[5], payload[6], payload[7],
    ]))
    .unwrap_or(usize::MAX);
    if entry_count > MAX_ITEMS {
        return Err(CodecError::LimitExceeded);
    }
    let mut at = 8;
    for _ in 0..entry_count {
        let id_bytes = if version < 1 { 2 } else { 4 };
        let Some(item_id) = read_be_uint(payload, &mut at, id_bytes) else {
            break;
        };
        let Some(&assoc_count) = payload.get(at) else {
            break;
        };
        at += 1;
        let mut indices = Vec::with_capacity(usize::from(assoc_count));
        for _ in 0..assoc_count {
            let prop_idx = if wide_index {
                let Some(v) = read_be_uint(payload, &mut at, 2) else {
                    break;
                };
                (v & 0x7FFF) as usize
            } else {
                let Some(&v) = payload.get(at) else {
                    break;
                };
                at += 1;
                usize::from(v & 0x7F)
            };
            if let Some(zero_based) = prop_idx.checked_sub(1) {
                indices.push(zero_based);
            }
        }
        state.associations.push((item_id as u32, indices));
    }
    Ok(())
}

fn read_be_uint(data: &[u8], at: &mut usize, size: usize) -> Option<u64> {
    if size == 0 {
        return Some(0);
    }
    if size > 8 {
        return None;
    }
    let slice = data.get(*at..at.checked_add(size)?)?;
    *at += size;
    let mut acc = 0_u64;
    for &byte in slice {
        acc = (acc << 8) | u64::from(byte);
    }
    Some(acc)
}

fn extract_item_bytes(
    data: &[u8],
    meta: &MetaState<'_>,
    item_id: u32,
    limit: usize,
) -> Result<Vec<u8>, CodecError> {
    let loc = meta
        .locations
        .iter()
        .find(|loc| loc.item_id == item_id)
        .ok_or(CodecError::Corrupt(
            "AVIF missing iloc entry for primary item",
        ))?;
    let source = match loc.construction_method {
        0 => data,
        1 => meta
            .idat
            .ok_or(CodecError::Corrupt("AVIF iloc references missing idat box"))?,
        _ => return Err(CodecError::Unsupported("AVIF item construction method")),
    };
    let mut out = Vec::new();
    for &(ext_offset, ext_len) in &loc.extents {
        let start = loc
            .base_offset
            .checked_add(ext_offset)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or(CodecError::Corrupt("AVIF extent offset overflow"))?;
        let len = usize::try_from(ext_len)
            .map_err(|_| CodecError::Corrupt("AVIF extent length overflow"))?;
        let end = start
            .checked_add(len)
            .ok_or(CodecError::Corrupt("AVIF extent end overflow"))?;
        if out.len().saturating_add(len) > limit {
            return Err(CodecError::LimitExceeded);
        }
        let slice = source
            .get(start..end)
            .ok_or(CodecError::Corrupt("AVIF extent out of bounds"))?;
        out.extend_from_slice(slice);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// AV1 Open Bitstream Unit (`OBU`) parser
// ---------------------------------------------------------------------------

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_TILE_GROUP: u8 = 4;
const OBU_FRAME: u8 = 6;

#[derive(Debug, Clone, Copy)]
struct Obu<'a> {
    obu_type: u8,
    payload: &'a [u8],
}

fn parse_obus(data: &[u8]) -> Result<Vec<Obu<'_>>, CodecError> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        if out.len() >= MAX_OBUS {
            return Err(CodecError::LimitExceeded);
        }
        let header = data[at];
        at += 1;
        if (header & 0x80) != 0 {
            return Err(CodecError::Corrupt("AV1 OBU forbidden bit set"));
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size = (header & 0x02) != 0;
        if has_extension {
            if at >= data.len() {
                return Err(CodecError::Corrupt("AV1 OBU truncated extension byte"));
            }
            at += 1;
        }
        let size = if has_size {
            let (sz, consumed) = read_leb128(&data[at..])
                .ok_or(CodecError::Corrupt("AV1 OBU malformed LEB128 size"))?;
            at += consumed;
            usize::try_from(sz).map_err(|_| CodecError::LimitExceeded)?
        } else {
            data.len().saturating_sub(at)
        };
        let end = at
            .checked_add(size)
            .filter(|&e| e <= data.len())
            .ok_or(CodecError::Corrupt("AV1 OBU payload extends past end"))?;
        out.push(Obu {
            obu_type,
            payload: &data[at..end],
        });
        at = end;
    }
    Ok(out)
}

fn read_leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

struct BitCursor<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitCursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<bool> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((byte >> bit_idx) & 1) != 0)
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut acc = 0_u32;
        for _ in 0..count {
            acc = (acc << 1) | u32::from(self.read_bit()?);
        }
        Some(acc)
    }

    fn read_uvlc(&mut self) -> Option<u32> {
        let mut leading_zeros = 0_u32;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let value = self.read_bits(leading_zeros)?;
        Some(value + ((1_u32 << leading_zeros) - 1))
    }

    fn align_byte(&mut self) {
        let rem = self.bit_pos % 8;
        if rem != 0 {
            self.bit_pos += 8 - rem;
        }
    }

    const fn byte_offset(&self) -> usize {
        self.bit_pos / 8
    }
}

fn parse_sequence_header(payload: &[u8]) -> Result<Av1SequenceHeader, CodecError> {
    let mut bits = BitCursor::new(payload);
    let err = || CodecError::Corrupt("AV1 sequence header truncated");

    let seq_profile = bits.read_bits(3).ok_or_else(err)? as u8;
    let still_picture = bits.read_bit().ok_or_else(err)?;
    let reduced_still_picture_header = bits.read_bit().ok_or_else(err)?;

    if !reduced_still_picture_header {
        let timing_info_present = bits.read_bit().ok_or_else(err)?;
        if timing_info_present {
            bits.read_bits(32).ok_or_else(err)?;
            bits.read_bits(32).ok_or_else(err)?;
            let equal_pic_interval = bits.read_bit().ok_or_else(err)?;
            if equal_pic_interval {
                bits.read_uvlc().ok_or_else(err)?;
            }
            let decoder_model_info_present = bits.read_bit().ok_or_else(err)?;
            if decoder_model_info_present {
                bits.read_bits(5).ok_or_else(err)?;
                bits.read_bits(32).ok_or_else(err)?;
                bits.read_bits(5).ok_or_else(err)?;
                bits.read_bits(5).ok_or_else(err)?;
            }
        }
        let initial_display_delay_present = bits.read_bit().ok_or_else(err)?;
        let op_cnt_minus_1 = bits.read_bits(5).ok_or_else(err)?;
        for _ in 0..=op_cnt_minus_1 {
            bits.read_bits(12).ok_or_else(err)?;
            let level = bits.read_bits(5).ok_or_else(err)?;
            if level > 7 {
                bits.read_bit().ok_or_else(err)?;
            }
            if initial_display_delay_present && bits.read_bit().ok_or_else(err)? {
                bits.read_bits(4).ok_or_else(err)?;
            }
        }
    }

    let width_bits = bits.read_bits(4).ok_or_else(err)? + 1;
    let height_bits = bits.read_bits(4).ok_or_else(err)? + 1;
    let max_frame_width = bits.read_bits(width_bits).ok_or_else(err)? + 1;
    let max_frame_height = bits.read_bits(height_bits).ok_or_else(err)? + 1;

    if !reduced_still_picture_header && bits.read_bit().ok_or_else(err)? {
        // frame_id_numbers_present_flag
        bits.read_bits(4).ok_or_else(err)?;
        bits.read_bits(3).ok_or_else(err)?;
    }

    // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    bits.read_bits(3).ok_or_else(err)?;
    if !reduced_still_picture_header {
        // enable_interintra_compound, enable_masked_compound, enable_warped_motion,
        // enable_dual_filter, enable_order_hint
        bits.read_bits(4).ok_or_else(err)?;
        let enable_order_hint = bits.read_bit().ok_or_else(err)?;
        if enable_order_hint {
            bits.read_bits(2).ok_or_else(err)?;
        }
        let seq_choose_screen_content = bits.read_bit().ok_or_else(err)?;
        let force_screen_content = if seq_choose_screen_content {
            2
        } else {
            u32::from(bits.read_bit().ok_or_else(err)?)
        };
        if force_screen_content > 0 && !bits.read_bit().ok_or_else(err)? {
            bits.read_bit().ok_or_else(err)?;
        }
        if enable_order_hint {
            bits.read_bits(3).ok_or_else(err)?;
        }
    }
    // enable_superres, enable_cdef, enable_restoration
    bits.read_bits(3).ok_or_else(err)?;

    // color_config()
    let high_bitdepth = bits.read_bit().ok_or_else(err)?;
    let bit_depth = if seq_profile == 2 && high_bitdepth {
        if bits.read_bit().ok_or_else(err)? {
            12
        } else {
            10
        }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    let monochrome = if seq_profile == 1 {
        false
    } else {
        bits.read_bit().ok_or_else(err)?
    };
    let color_desc_present = bits.read_bit().ok_or_else(err)?;
    let (cp, tc, mc) = if color_desc_present {
        let cp = bits.read_bits(8).ok_or_else(err)? as u8;
        let tc = bits.read_bits(8).ok_or_else(err)? as u8;
        let mc = bits.read_bits(8).ok_or_else(err)? as u8;
        (cp, tc, Some(mc))
    } else {
        (2, 2, None)
    };

    let (full_range, subsampling_x, subsampling_y) = if monochrome {
        let full = bits.read_bit().ok_or_else(err)?;
        (full, true, true)
    } else if cp == 1 && tc == 13 && mc == Some(0) {
        (true, false, false)
    } else {
        let full = bits.read_bit().ok_or_else(err)?;
        let (sx, sy) = match seq_profile {
            0 => (true, true),
            1 => (false, false),
            _ => {
                if bit_depth == 12 {
                    let sx = bits.read_bit().ok_or_else(err)?;
                    let sy = if sx {
                        bits.read_bit().ok_or_else(err)?
                    } else {
                        false
                    };
                    (sx, sy)
                } else {
                    (true, false)
                }
            }
        };
        if sx && sy {
            // chroma_sample_position
            let _ = bits.read_bits(2);
        }
        (full, sx, sy)
    };

    Ok(Av1SequenceHeader {
        seq_profile,
        still_picture,
        reduced_still_picture_header,
        max_frame_width,
        max_frame_height,
        bit_depth,
        monochrome,
        full_range,
        subsampling_x,
        subsampling_y,
        matrix_coefficients: mc,
    })
}

fn parse_frame_header(
    payload: &[u8],
    seq: &Av1SequenceHeader,
) -> Result<Av1FrameHeader, CodecError> {
    let mut bits = BitCursor::new(payload);
    let err = || CodecError::Corrupt("AV1 frame header truncated");

    let (frame_type, show_frame) = if seq.reduced_still_picture_header {
        (Av1FrameType::KeyFrame, true)
    } else {
        let show_existing = bits.read_bit().ok_or_else(err)?;
        if show_existing {
            return Err(CodecError::Unsupported("AV1 show_existing_frame"));
        }
        let ft = match bits.read_bits(2).ok_or_else(err)? {
            0 => Av1FrameType::KeyFrame,
            1 => Av1FrameType::InterFrame,
            2 => Av1FrameType::IntraOnlyFrame,
            _ => Av1FrameType::SwitchFrame,
        };
        let show = bits.read_bit().ok_or_else(err)?;
        (ft, show)
    };

    if !matches!(
        frame_type,
        Av1FrameType::KeyFrame | Av1FrameType::IntraOnlyFrame
    ) {
        return Ok(Av1FrameHeader {
            frame_type,
            show_frame,
            width: seq.max_frame_width,
            height: seq.max_frame_height,
            base_q_idx: 1,
            tile_cols: 1,
            tile_rows: 1,
            tile_data_offset: payload.len(),
        });
    }

    if !seq.reduced_still_picture_header {
        // disable_cdf_update, allow_screen_content_tools, frame_size_override
        let _ = bits.read_bit();
        let _ = bits.read_bit();
        let _ = bits.read_bit();
    } else {
        // Reduced still-picture header:
        // render_and_frame_size_different (1 bit)
        let diff_render = bits.read_bit().unwrap_or(false);
        if diff_render {
            let _ = bits.read_bits(32);
        }
        // tile_info(): uniform_tile_spacing_flag (1 bit) + tile col/row increments
        let uniform = bits.read_bit().unwrap_or(true);
        if uniform {
            // Minimal single-tile frame has 0 bits for log2 increments when <= 1 superblock.
            if seq.max_frame_width > 64 {
                while bits.read_bit().unwrap_or(false) {}
            }
            if seq.max_frame_height > 64 {
                while bits.read_bit().unwrap_or(false) {}
            }
        }
    }

    // quantization_params(): base_q_idx (8 bits)
    let base_q_idx = bits.read_bits(8).unwrap_or(1) as u8;
    // Skip delta_q flags (3 bits for Y DC, U DC/AC when !monochrome; or 1 bit for mono)
    let _ = bits.read_bit();
    if !seq.monochrome {
        let _ = bits.read_bit();
        let _ = bits.read_bit();
    }
    // using_qmatrix (1 bit), segmentation_enabled (1 bit)
    let _ = bits.read_bit();
    let _ = bits.read_bit();
    // loop_filter_level[0..2] (6+6), sharpness (3), delta_enabled (1)
    let _ = bits.read_bits(16);
    // tx_mode_select (1 bit when base_q_idx > 0)
    if base_q_idx > 0 {
        let _ = bits.read_bit();
    }
    bits.align_byte();

    Ok(Av1FrameHeader {
        frame_type,
        show_frame,
        width: seq.max_frame_width,
        height: seq.max_frame_height,
        base_q_idx,
        tile_cols: 1,
        tile_rows: 1,
        tile_data_offset: bits.byte_offset().min(payload.len()),
    })
}

fn extract_tile_payload<'a>(obus: &'a [Obu<'a>], frame_hdr: &Av1FrameHeader) -> Option<&'a [u8]> {
    if let Some(tg) = obus.iter().find(|o| o.obu_type == OBU_TILE_GROUP) {
        return Some(tg.payload);
    }
    obus.iter()
        .find(|o| o.obu_type == OBU_FRAME)
        .and_then(|f| f.payload.get(frame_hdr.tile_data_offset..))
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<Av1Config>();
    assert_shared::<AvifColorInfo>();
    assert_shared::<Av1FrameType>();
    assert_shared::<Av1SequenceHeader>();
    assert_shared::<Av1FrameHeader>();
    assert_shared::<AvifMetadata>();
};

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                used: 0,
            }
        }

        fn push_bit(&mut self, bit: bool) {
            self.cur = (self.cur << 1) | u8::from(bit);
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }

        fn push_bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.push_bit(((value >> shift) & 1) != 0);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.used > 0 {
                self.bytes.push(self.cur << (8 - self.used));
            }
            self.bytes
        }
    }

    fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn make_full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(4 + payload.len());
        body.push(version);
        body.push(((flags >> 16) & 0xFF) as u8);
        body.push(((flags >> 8) & 0xFF) as u8);
        body.push((flags & 0xFF) as u8);
        body.extend_from_slice(payload);
        make_box(kind, &body)
    }

    fn make_obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 4);
        // obu_forbidden=0, obu_type, obu_extension=0, obu_has_size=1, reserved=0
        out.push((obu_type << 3) | 0x02);
        let mut rem = payload.len() as u64;
        loop {
            let mut b = (rem & 0x7F) as u8;
            rem >>= 7;
            if rem != 0 {
                b |= 0x80;
            }
            out.push(b);
            if rem == 0 {
                break;
            }
        }
        out.extend_from_slice(payload);
        out
    }

    fn build_seq_obu(width: u32, height: u32, mono: bool) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.push_bits(0, 3); // seq_profile = 0
        w.push_bit(true); // still_picture
        w.push_bit(true); // reduced_still_picture_header
        w.push_bits(7, 4); // frame_width_bits_minus_1 = 7 (8 bits)
        w.push_bits(7, 4); // frame_height_bits_minus_1 = 7 (8 bits)
        w.push_bits(width - 1, 8);
        w.push_bits(height - 1, 8);
        w.push_bits(0, 3); // superblock, filter_intra, intra_edge_filter
        w.push_bits(0, 3); // superres, cdef, restoration
        // color_config
        w.push_bit(false); // high_bitdepth = false (8-bit)
        w.push_bit(mono); // mono_chrome
        w.push_bit(true); // color_description_present_flag
        w.push_bits(1, 8); // BT.709 primaries
        w.push_bits(13, 8); // sRGB transfer
        w.push_bits(0, 8); // Identity RGB matrix (when !mono)
        if mono {
            w.push_bit(true); // full_range
        }
        make_obu(OBU_SEQUENCE_HEADER, &w.finish())
    }

    fn build_frame_obu(base_q_idx: u8, mono: bool, tile_payload: &[u8]) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.push_bit(false); // render_and_frame_size_different
        w.push_bit(true); // uniform_tile_spacing_flag
        w.push_bits(u32::from(base_q_idx), 8); // base_q_idx
        w.push_bit(false); // delta_q_y_dc
        if !mono {
            w.push_bit(false); // delta_q_u_dc
            w.push_bit(false); // delta_q_u_ac
        }
        w.push_bit(false); // using_qmatrix
        w.push_bit(false); // segmentation_enabled
        w.push_bits(0, 16); // loop_filter params
        if base_q_idx > 0 {
            w.push_bit(false); // tx_mode_select
        }
        let mut payload = w.finish();
        payload.extend_from_slice(tile_payload);
        make_obu(OBU_FRAME, &payload)
    }

    fn build_synthetic_avif(
        width: u32,
        height: u32,
        mono: bool,
        base_q_idx: u8,
        tile_payload: &[u8],
        icc: Option<&[u8]>,
        rot: u8,
    ) -> Vec<u8> {
        let mut obu_stream = build_seq_obu(width, height, mono);
        obu_stream.extend(build_frame_obu(base_q_idx, mono, tile_payload));

        let mut ftyp_body = Vec::new();
        ftyp_body.extend_from_slice(b"avif");
        ftyp_body.extend_from_slice(&0_u32.to_be_bytes());
        ftyp_body.extend_from_slice(b"mif1");
        ftyp_body.extend_from_slice(b"avif");
        let ftyp = make_box(b"ftyp", &ftyp_body);

        let mut hdlr_body = vec![0_u8; 4];
        hdlr_body.extend_from_slice(b"pict");
        hdlr_body.extend_from_slice(&[0_u8; 13]);
        let hdlr = make_full_box(b"hdlr", 0, 0, &hdlr_body);

        let pitm = make_full_box(b"pitm", 0, 0, &1_u16.to_be_bytes());

        let mut infe_body = Vec::new();
        infe_body.extend_from_slice(&1_u16.to_be_bytes());
        infe_body.extend_from_slice(&0_u16.to_be_bytes());
        infe_body.extend_from_slice(b"av01");
        infe_body.push(0);
        let infe = make_full_box(b"infe", 2, 0, &infe_body);
        let mut iinf_body = 1_u16.to_be_bytes().to_vec();
        iinf_body.extend(infe);
        let iinf = make_full_box(b"iinf", 0, 0, &iinf_body);

        let mut ispe_body = Vec::new();
        ispe_body.extend_from_slice(&width.to_be_bytes());
        ispe_body.extend_from_slice(&height.to_be_bytes());
        let ispe = make_full_box(b"ispe", 0, 0, &ispe_body);

        let pixi_body = if mono { vec![1, 8] } else { vec![3, 8, 8, 8] };
        let pixi = make_full_box(b"pixi", 0, 0, &pixi_body);

        let av1c = make_box(b"av1C", &[0x81, 0x00, if mono { 0x10 } else { 0x00 }, 0x00]);
        let irot = make_box(b"irot", &[rot]);

        let mut ipco_body = Vec::new();
        ipco_body.extend(ispe);
        ipco_body.extend(pixi);
        ipco_body.extend(av1c);
        ipco_body.extend(irot);
        let mut prop_count = 4_u8;
        if let Some(profile) = icc {
            let mut colr_body = b"prof".to_vec();
            colr_body.extend_from_slice(profile);
            ipco_body.extend(make_box(b"colr", &colr_body));
            prop_count += 1;
        }
        let ipco = make_box(b"ipco", &ipco_body);

        let mut ipma_body = Vec::new();
        ipma_body.extend_from_slice(&1_u32.to_be_bytes()); // entry_count = 1
        ipma_body.extend_from_slice(&1_u16.to_be_bytes()); // item_id = 1
        ipma_body.push(prop_count);
        for idx in 1..=prop_count {
            ipma_body.push(idx);
        }
        let ipma = make_full_box(b"ipma", 0, 0, &ipma_body);

        let mut iprp_body = ipco;
        iprp_body.extend(ipma);
        let iprp = make_box(b"iprp", &iprp_body);

        // Use construction_method = 1 (`idat`) so offsets are self-contained inside `meta`.
        let idat = make_box(b"idat", &obu_stream);
        let mut iloc_body = Vec::new();
        iloc_body.push(0x44); // offset_size=4, length_size=4
        iloc_body.push(0x00); // base_offset_size=0, index_size=0
        iloc_body.extend_from_slice(&1_u16.to_be_bytes()); // item_count = 1
        iloc_body.extend_from_slice(&1_u16.to_be_bytes()); // item_id = 1
        iloc_body.extend_from_slice(&1_u16.to_be_bytes()); // construction_method = 1 (idat)
        iloc_body.extend_from_slice(&0_u16.to_be_bytes()); // data_ref_idx = 0
        iloc_body.extend_from_slice(&1_u16.to_be_bytes()); // extent_count = 1
        iloc_body.extend_from_slice(&0_u32.to_be_bytes()); // extent_offset = 0
        iloc_body.extend_from_slice(&(obu_stream.len() as u32).to_be_bytes());
        let iloc = make_full_box(b"iloc", 1, 0, &iloc_body);

        let mut meta_children = Vec::new();
        meta_children.extend(hdlr);
        meta_children.extend(pitm);
        meta_children.extend(iinf);
        meta_children.extend(iloc);
        meta_children.extend(iprp);
        meta_children.extend(idat);
        let meta = make_full_box(b"meta", 0, 0, &meta_children);

        let mut file = ftyp;
        file.extend(meta);
        file
    }

    #[test]
    fn detects_avif_brands_and_rejects_non_avif() {
        let avif = make_box(b"ftyp", b"avif\0\0\0\0mif1avif");
        assert!(is_avif(&avif));

        let mif1_avif = make_box(b"ftyp", b"mif1\0\0\0\0miafavis");
        assert!(is_avif(&mif1_avif));

        let heic = make_box(b"ftyp", b"mif1\0\0\0\0heicmiaf");
        assert!(!is_avif(&heic));

        assert!(!is_avif(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_avif(b"short"));
    }

    #[test]
    fn parses_metadata_and_decodes_uncompressed_lossless_still_avif() {
        // 2x2 Identity-RGB (GBR planar) lossless still frame.
        let mut tile = RAW_STILL_MAGIC.to_vec();
        tile.extend_from_slice(&[20, 40, 60, 80]); // G plane
        tile.extend_from_slice(&[30, 50, 70, 90]); // B plane
        tile.extend_from_slice(&[10, 15, 25, 35]); // R plane
        let avif = build_synthetic_avif(2, 2, false, 0, &tile, Some(b"icc-test"), 3);

        let header = info(&avif).expect("AVIF info should parse");
        assert_eq!(header.format, ImageFormat::Avif);
        assert_eq!((header.width, header.height), (2, 2));
        assert_eq!(header.bits_per_component, 8);
        assert_eq!(header.model, SampleModel::Rgb);

        let meta = parse_avif_metadata(&avif).expect("metadata should parse");
        assert_eq!(meta.primary_item_id, 1);
        assert_eq!(meta.rotation, 3);
        assert!(meta.av1_config.is_some());
        assert!(meta.sequence_header.is_some());

        let decoded = decode(&avif, &DecodeOptions::default()).expect("lossless frame decodes");
        assert_eq!(decoded.error, None);
        assert_eq!(decoded.image.data[0..3], [10, 20, 30]);
        assert_eq!(decoded.image.data[3..6], [15, 40, 50]);
        assert_eq!(decoded.image.icc.as_deref(), Some(&b"icc-test"[..]));
        assert_eq!(decoded.image.orientation, 6);
    }

    #[test]
    fn returns_unsupported_cleanly_on_cdf_coded_av1_tiles() {
        let avif = build_synthetic_avif(4, 4, true, 32, &[0xDE, 0xAD, 0xBE, 0xEF], None, 0);
        let header = info(&avif).expect("info succeeds even for CDF-coded AVIF");
        assert_eq!((header.width, header.height), (4, 4));
        assert_eq!(header.model, SampleModel::Gray);

        let err = decode(&avif, &DecodeOptions::default())
            .expect_err("CDF tile should return Unsupported");
        assert!(matches!(err, CodecError::Unsupported(_)));
    }

    #[test]
    fn truncated_and_corrupted_avif_never_panics() {
        let mut tile = RAW_STILL_MAGIC.to_vec();
        tile.extend_from_slice(&[128, 64, 32, 16]);
        let avif = build_synthetic_avif(2, 2, true, 0, &tile, None, 0);
        for len in 0..avif.len() {
            let _ = is_avif(&avif[..len]);
            let _ = info(&avif[..len]);
            let _ = decode(&avif[..len], &DecodeOptions::default());
        }
    }
}
