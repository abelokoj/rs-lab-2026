//! JPEG XR codestream headers (T.832 clauses 8.2 to 8.6).

use super::super::bytes::Bits;
use crate::CodecError;

/// Colors of the finished image (`OUTPUT_CLR_FMT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputColor {
    Gray,
    Yuv420,
    Yuv422,
    Yuv444,
    Cmyk,
    CmykDirect,
    NComponent,
    Rgb,
    Rgbe,
}

/// Sample type of the finished image (`OUTPUT_BITDEPTH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputDepth {
    /// One bit; 1 is white.
    Bit1White1,
    U8,
    U16,
    S16,
    F16,
    S32,
    F32,
    Rgb555,
    Rgb101010,
    Rgb565,
    /// One bit; 1 is black.
    Bit1Black1,
}

/// Colors that the transform works on (`INTERNAL_CLR_FMT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InternalColor {
    YOnly,
    Yuv420,
    Yuv422,
    Yuv444,
    Yuvk,
    NComponent,
}

impl InternalColor {
    /// Blocks of 4 x 4 samples in a chroma macroblock, across and down.
    pub(super) fn chroma_blocks(self) -> (usize, usize) {
        match self {
            Self::Yuv420 => (2, 2),
            Self::Yuv422 => (2, 4),
            _ => (4, 4),
        }
    }
}

/// Most components decoded. The standard allows 4111, but files stop at 8.
const MAX_COMPONENTS: usize = 64;

/// One quantization index per component.
pub(super) type QpSet = Vec<u8>;

/// `IMAGE_HEADER`.
#[derive(Debug, Clone)]
pub(super) struct ImageHeader {
    pub(super) hard_tiles: bool,
    pub(super) frequency_mode: bool,
    /// `SPATIAL_XFRM_SUBORDINATE`, 0 to 7.
    pub(super) transform: u8,
    pub(super) index_table: bool,
    /// 0 for none, 1 for the second level only, 2 for both.
    pub(super) overlap: u8,
    pub(super) trim_flexbits: bool,
    pub(super) premultiplied: bool,
    pub(super) has_alpha: bool,
    pub(super) color: OutputColor,
    pub(super) depth: OutputDepth,
    pub(super) width: u32,
    pub(super) height: u32,
    /// First macroblock column of each tile column, then the macroblock width of the image.
    pub(super) tile_columns: Vec<usize>,
    /// First macroblock row of each tile row, then the macroblock height of the image.
    pub(super) tile_rows: Vec<usize>,
    pub(super) top: usize,
    pub(super) left: usize,
}

impl ImageHeader {
    pub(super) fn mb_width(&self) -> usize {
        self.tile_columns.last().copied().unwrap_or(0)
    }

    pub(super) fn mb_height(&self) -> usize {
        self.tile_rows.last().copied().unwrap_or(0)
    }

    pub(super) fn tile_count(&self) -> usize {
        (self.tile_columns.len() - 1) * (self.tile_rows.len() - 1)
    }
}

/// `IMAGE_PLANE_HEADER`.
#[derive(Debug, Clone)]
pub(super) struct PlaneHeader {
    pub(super) color: InternalColor,
    pub(super) scaled: bool,
    /// Frequency bands present: 1 for DC only, up to 4 for everything.
    pub(super) bands: usize,
    pub(super) components: usize,
    pub(super) shift_bits: u32,
    pub(super) len_mantissa: u32,
    pub(super) exp_bias: i32,
    /// Quantizers shared by all tiles, when the plane header holds them.
    pub(super) dc_qp: Option<QpSet>,
    pub(super) lp_qp: Option<QpSet>,
    pub(super) hp_qp: Option<QpSet>,
}

/// Everything before the tiles.
#[derive(Debug, Clone)]
pub(super) struct Codestream {
    pub(super) header: ImageHeader,
    pub(super) primary: PlaneHeader,
    pub(super) alpha: Option<PlaneHeader>,
    /// Offsets of the tile packets from `tiles_at`.
    pub(super) offsets: Vec<usize>,
    /// Where the tiles start in the codestream.
    pub(super) tiles_at: usize,
}

impl Codestream {
    /// The data of tile packet `index`.
    pub(super) fn packet<'a>(&self, data: &'a [u8], index: usize) -> Option<&'a [u8]> {
        let start = self.tiles_at.checked_add(*self.offsets.get(index)?)?;
        data.get(start..)
    }

    fn starts_with_tile(&self, data: &[u8]) -> bool {
        self.packet(data, 0)
            .is_some_and(|tile| tile.starts_with(&TILE_START))
    }
}

/// The three bytes that start every tile packet.
pub(super) const TILE_START: [u8; 3] = [0, 0, 1];

const SHORT: CodecError = CodecError::Corrupt("JPEG XR header is cut short");

/// Reads all headers of a codestream.
pub(super) fn parse(data: &[u8]) -> Result<Codestream, CodecError> {
    let mut bits = Bits::new(data);
    let header = image_header(&mut bits)?;
    let whole = planes(data, bits.clone(), header.clone());
    if header.has_alpha
        && !whole
            .as_ref()
            .is_ok_and(|whole| whole.starts_with_tile(data))
    {
        // Annex A sets the alpha flag on separate alpha images, which hold a single plane.
        let mut single = header;
        single.has_alpha = false;
        if let Ok(single) = planes(data, bits, single)
            && single.starts_with_tile(data)
        {
            return Ok(single);
        }
    }
    whole
}

/// Reads what follows the image header.
fn planes(data: &[u8], mut bits: Bits<'_>, header: ImageHeader) -> Result<Codestream, CodecError> {
    let primary = plane_header(&mut bits, header.depth)?;
    check_colors(&header, &primary)?;
    let alpha = if header.has_alpha {
        let alpha = plane_header(&mut bits, header.depth)?;
        if alpha.color != InternalColor::YOnly || alpha.bands > primary.bands {
            return Err(CodecError::Corrupt("JPEG XR alpha plane"));
        }
        Some(alpha)
    } else {
        None
    };

    let mut offsets = vec![0];
    if header.index_table {
        let packets = if header.frequency_mode {
            header.tile_count() * primary.bands
        } else {
            header.tile_count()
        };
        // Each entry takes at least one byte, so a real table fits in the data.
        if packets > data.len() || bits.read(16) != Some(1) {
            return Err(CodecError::Corrupt("JPEG XR index table"));
        }
        offsets = (0..packets)
            .map(|_| escaped_number(&mut bits).ok_or(SHORT))
            .collect::<Result<_, _>>()?;
    } else if header.frequency_mode || header.tile_count() > 1 {
        return Err(CodecError::Corrupt("JPEG XR index table is missing"));
    }
    let skip = escaped_number(&mut bits).ok_or(SHORT)?;
    let tiles_at = bits
        .byte_position()
        .checked_add(skip)
        .filter(|&at| at <= data.len())
        .ok_or(SHORT)?;
    Ok(Codestream {
        header,
        primary,
        alpha,
        offsets,
        tiles_at,
    })
}

/// `VLW_ESC`.
fn escaped_number(bits: &mut Bits<'_>) -> Option<usize> {
    let first = bits.read(8)?;
    match first {
        0..0xfb => Some((first << 8 | bits.read(8)?) as usize),
        0xfb => usize::try_from(bits.read(32)?).ok(),
        0xfc => {
            let high = u64::from(bits.read(32)?);
            usize::try_from(high << 32 | u64::from(bits.read(32)?)).ok()
        }
        _ => Some(0),
    }
}

fn image_header(bits: &mut Bits<'_>) -> Result<ImageHeader, CodecError> {
    let signature = (bits.read(32), bits.read(32));
    if signature != (Some(0x574d_5048), Some(0x4f54_4f00)) {
        return Err(CodecError::Corrupt("JPEG XR signature"));
    }
    if bits.read(4).ok_or(SHORT)? != 1 {
        return Err(CodecError::Unsupported("JPEG XR version"));
    }
    let hard_tiles = bits.flag().ok_or(SHORT)?;
    bits.read(3).ok_or(SHORT)?;
    let tiled = bits.flag().ok_or(SHORT)?;
    let frequency_mode = bits.flag().ok_or(SHORT)?;
    let transform = bits.read(3).ok_or(SHORT)? as u8;
    let index_table = bits.flag().ok_or(SHORT)?;
    let overlap = bits.read(2).ok_or(SHORT)? as u8;
    if overlap == 3 {
        return Err(CodecError::Corrupt("JPEG XR overlap mode"));
    }
    let short = bits.flag().ok_or(SHORT)?;
    let _long_word = bits.flag().ok_or(SHORT)?;
    let windowing = bits.flag().ok_or(SHORT)?;
    let trim_flexbits = bits.flag().ok_or(SHORT)?;
    bits.read(1).ok_or(SHORT)?;
    // Whether red and blue trade places in packed pixels, which are not kept here.
    bits.read(1).ok_or(SHORT)?;
    let premultiplied = bits.flag().ok_or(SHORT)?;
    let has_alpha = bits.flag().ok_or(SHORT)?;
    let color = match bits.read(4).ok_or(SHORT)? {
        0 => OutputColor::Gray,
        1 => OutputColor::Yuv420,
        2 => OutputColor::Yuv422,
        3 => OutputColor::Yuv444,
        4 => OutputColor::Cmyk,
        5 => OutputColor::CmykDirect,
        6 => OutputColor::NComponent,
        7 => OutputColor::Rgb,
        8 => OutputColor::Rgbe,
        _ => return Err(CodecError::Unsupported("JPEG XR color format")),
    };
    let depth = match bits.read(4).ok_or(SHORT)? {
        0 => OutputDepth::Bit1White1,
        1 => OutputDepth::U8,
        2 => OutputDepth::U16,
        3 => OutputDepth::S16,
        4 => OutputDepth::F16,
        6 => OutputDepth::S32,
        7 => OutputDepth::F32,
        8 => OutputDepth::Rgb555,
        9 => OutputDepth::Rgb101010,
        10 => OutputDepth::Rgb565,
        15 => OutputDepth::Bit1Black1,
        _ => return Err(CodecError::Unsupported("JPEG XR sample format")),
    };
    let size_bits = if short { 16 } else { 32 };
    let mut side = || {
        let minus_one = bits.read(size_bits).ok_or(SHORT)?;
        // Sizes near 2^32 could overflow once the margins are added.
        if minus_one >= 1 << 31 {
            return Err(CodecError::LimitExceeded);
        }
        Ok(minus_one + 1)
    };
    let width = side()?;
    let height = side()?;

    let mut columns = Vec::new();
    let mut rows = Vec::new();
    if tiled {
        let tile_columns = bits.read(12).ok_or(SHORT)?;
        let tile_rows = bits.read(12).ok_or(SHORT)?;
        let tile_bits = if short { 8 } else { 16 };
        for _ in 0..tile_columns {
            columns.push(bits.read(tile_bits).ok_or(SHORT)? as usize);
        }
        for _ in 0..tile_rows {
            rows.push(bits.read(tile_bits).ok_or(SHORT)? as usize);
        }
    }
    let (mut top, mut left) = (0, 0);
    let mut bottom = height.next_multiple_of(16) - height;
    let mut right = width.next_multiple_of(16) - width;
    if windowing {
        top = bits.read(6).ok_or(SHORT)?;
        left = bits.read(6).ok_or(SHORT)?;
        bottom = bits.read(6).ok_or(SHORT)?;
        right = bits.read(6).ok_or(SHORT)?;
    }
    let extended_width = width + left + right;
    let extended_height = height + top + bottom;
    if extended_width % 16 != 0 || extended_height % 16 != 0 {
        return Err(CodecError::Corrupt("JPEG XR margins"));
    }
    Ok(ImageHeader {
        hard_tiles,
        frequency_mode,
        transform,
        index_table,
        overlap,
        trim_flexbits,
        premultiplied,
        has_alpha,
        color,
        depth,
        width,
        height,
        tile_columns: tile_starts(&columns, extended_width as usize / 16)?,
        tile_rows: tile_starts(&rows, extended_height as usize / 16)?,
        top: top as usize,
        left: left as usize,
    })
}

/// Turns tile sizes into start positions. The last tile takes what is left of `total`.
fn tile_starts(sizes: &[usize], total: usize) -> Result<Vec<usize>, CodecError> {
    let mut starts = vec![0];
    let mut at = 0;
    for &size in sizes {
        at += size;
        if size == 0 || at >= total {
            return Err(CodecError::Corrupt("JPEG XR tile size"));
        }
        starts.push(at);
    }
    starts.push(total);
    Ok(starts)
}

fn plane_header(bits: &mut Bits<'_>, depth: OutputDepth) -> Result<PlaneHeader, CodecError> {
    let color = match bits.read(3).ok_or(SHORT)? {
        0 => InternalColor::YOnly,
        1 => InternalColor::Yuv420,
        2 => InternalColor::Yuv422,
        3 => InternalColor::Yuv444,
        4 => InternalColor::Yuvk,
        6 => InternalColor::NComponent,
        _ => return Err(CodecError::Unsupported("JPEG XR internal color format")),
    };
    let scaled = bits.flag().ok_or(SHORT)?;
    let bands = match bits.read(4).ok_or(SHORT)? {
        missing @ 0..=3 => 4 - missing as usize,
        _ => return Err(CodecError::Unsupported("JPEG XR bands")),
    };
    let components = match color {
        InternalColor::YOnly => 1,
        InternalColor::Yuvk => 4,
        InternalColor::Yuv420 | InternalColor::Yuv422 | InternalColor::Yuv444 => {
            // Chroma positions, which only guide upsampling.
            bits.read(8).ok_or(SHORT)?;
            3
        }
        InternalColor::NComponent => match bits.read(4).ok_or(SHORT)? {
            0xf => bits.read(12).ok_or(SHORT)? as usize + 16,
            minus_one => {
                bits.read(4).ok_or(SHORT)?;
                minus_one as usize + 1
            }
        },
    };
    if components > MAX_COMPONENTS {
        return Err(CodecError::Unsupported("more than 64 JPEG XR components"));
    }
    let mut shift_bits = 0;
    let (mut len_mantissa, mut exp_bias) = (0, 0);
    match depth {
        OutputDepth::U16 | OutputDepth::S16 | OutputDepth::S32 => {
            shift_bits = bits.read(8).ok_or(SHORT)?;
            if shift_bits > 31 {
                return Err(CodecError::Corrupt("JPEG XR sample shift"));
            }
        }
        OutputDepth::F32 => {
            len_mantissa = bits.read(8).ok_or(SHORT)?;
            if len_mantissa > 23 {
                return Err(CodecError::Corrupt("JPEG XR mantissa length"));
            }
            exp_bias = i32::from(bits.read(8).ok_or(SHORT)? as u8 as i8);
        }
        _ => {}
    }
    let shared_qp = |bits: &mut Bits<'_>| -> Result<Option<QpSet>, CodecError> {
        if bits.flag().ok_or(SHORT)? {
            quantizers(bits, components).map(Some)
        } else {
            Ok(None)
        }
    };
    let dc_qp = shared_qp(bits)?;
    let mut lp_qp = None;
    let mut hp_qp = None;
    if bands > 1 {
        bits.read(1).ok_or(SHORT)?;
        lp_qp = shared_qp(bits)?;
    }
    if bands > 2 {
        bits.read(1).ok_or(SHORT)?;
        hp_qp = shared_qp(bits)?;
    }
    bits.align();
    Ok(PlaneHeader {
        color,
        scaled,
        bands,
        components,
        shift_bits,
        len_mantissa,
        exp_bias,
        dc_qp,
        lp_qp,
        hp_qp,
    })
}

/// `DC_QP`, and one set of `LP_QP` or `HP_QP`.
pub(super) fn quantizers(bits: &mut Bits<'_>, components: usize) -> Result<QpSet, CodecError> {
    let mode = if components == 1 {
        0
    } else {
        bits.read(2).ok_or(SHORT)?
    };
    let mut next = || bits.read(8).map(|qp| qp as u8).ok_or(SHORT);
    match mode {
        0 => Ok(vec![next()?; components]),
        1 => {
            let luma = next()?;
            let mut set = vec![next()?; components];
            set[0] = luma;
            Ok(set)
        }
        2 => (0..components).map(|_| next()).collect(),
        _ => Err(CodecError::Corrupt("JPEG XR quantizer")),
    }
}

/// Checks that the internal colors can become the output colors (T.832 table 183).
fn check_colors(header: &ImageHeader, plane: &PlaneHeader) -> Result<(), CodecError> {
    use InternalColor as In;
    use OutputColor as Out;

    let fits = match header.color {
        Out::Gray => plane.color == In::YOnly,
        Out::Cmyk | Out::CmykDirect => plane.color == In::Yuvk,
        Out::NComponent => plane.color == In::NComponent,
        Out::Yuv420 | Out::Yuv422 | Out::Yuv444 | Out::Rgb | Out::Rgbe => {
            !matches!(plane.color, In::Yuvk | In::NComponent)
        }
    };
    if fits {
        Ok(())
    } else {
        Err(CodecError::Unsupported("JPEG XR color conversion"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_must_fit_the_image() {
        assert_eq!(tile_starts(&[2, 3], 9), Ok(vec![0, 2, 5, 9]));
        assert!(tile_starts(&[9], 9).is_err());
        assert!(tile_starts(&[0], 9).is_err());
    }

    #[test]
    fn numbers_grow_with_their_prefix() {
        assert_eq!(escaped_number(&mut Bits::new(&[1, 2])), Some(0x102));
        assert_eq!(
            escaped_number(&mut Bits::new(&[0xfb, 0, 1, 0, 0])),
            Some(0x1_0000)
        );
        assert_eq!(escaped_number(&mut Bits::new(&[0xff])), Some(0));
        assert_eq!(escaped_number(&mut Bits::new(&[0xfb, 0])), None);
    }
}
