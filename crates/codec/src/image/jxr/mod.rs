//! JPEG XR decoder, written from ITU-T T.832 (06/2019).
//!
//! [`header`] reads the codestream headers and [`vlc`] the entropy codes. [`plane`] turns tile
//! packets into coefficients, [`transform`] turns those into samples and [`output`] converts
//! the samples to finished pixels. This file holds the container of Annex A and the order in
//! which tile packets are read.

mod header;
mod output;
mod plane;
mod transform;
mod vlc;

use self::header::{Codestream, TILE_START};
use self::output::{Decoded, Target};
use self::plane::{Place, Plane, Tile};
use self::transform::Region;
use super::bytes::{Bits, Endian};
use super::{DecodeOptions, DecodedImage, ImageFormat, ImageInfo, Outcome, only_frame};
use crate::CodecError;

/// Most images looked for in one file.
const MAX_FRAMES: usize = 4096;

/// One image of a JPEG XR file.
#[derive(Debug, Clone, Default)]
struct Frame<'a> {
    codestream: &'a [u8],
    /// Codestream of a separate alpha plane.
    alpha: Option<&'a [u8]>,
    /// `SPATIAL_XFRM_PRIMARY`, which wins over the codestream's own value.
    transform: Option<u8>,
    dpi: Option<(f32, f32)>,
    icc: Option<&'a [u8]>,
    premultiplied: bool,
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let (frame, frames) = find_frame(data, 0)?;
    let stream = header::parse(frame.codestream)?;
    let has_alpha = stream.alpha.is_some() || frame.alpha.is_some();
    Ok(ImageInfo {
        format: ImageFormat::JpegXr,
        width: stream.header.width,
        height: stream.header.height,
        frames,
        bits_per_component: output::bits(&stream.header, has_alpha),
        model: output::model(&stream.header, &stream.primary),
        dpi: frame.dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let (frame, _) = if data.starts_with(b"WMPHOTO\0") {
        only_frame(options)?;
        find_frame(data, 0)?
    } else {
        find_frame(data, options.frame)?
    };
    let stream = header::parse(frame.codestream)?;
    let (planes, mut error) = decode_planes(&stream, frame.codestream, options.limit)?;
    let mut planes = planes.iter();
    let colors = Decoded {
        header: &stream.header,
        plane_header: &stream.primary,
        plane: planes.next().ok_or(CodecError::Corrupt("JPEG XR planes"))?,
    };
    let interleaved = planes
        .next()
        .zip(stream.alpha.as_ref())
        .map(|(plane, plane_header)| Decoded {
            header: &stream.header,
            plane_header,
            plane,
        });

    let separate = match frame.alpha {
        Some(alpha) if interleaved.is_none() => {
            match decode_separate_alpha(&stream, alpha, options.limit) {
                Ok((alpha, damage)) => {
                    error = error.or(damage);
                    Some(alpha)
                }
                // The colors are still worth showing.
                Err(damage) => {
                    error = error.or(Some(damage));
                    None
                }
            }
        }
        _ => None,
    };
    let alpha = interleaved.or_else(|| {
        separate.as_ref().map(|(stream, plane)| Decoded {
            header: &stream.header,
            plane_header: &stream.primary,
            plane,
        })
    });
    let premultiplied =
        frame.premultiplied || alpha.is_some_and(|alpha| alpha.header.premultiplied);
    let mut image = output::compose(
        colors,
        alpha,
        Target {
            premultiplied,
            to_srgb: frame.icc.is_none(),
            limit: options.limit,
        },
    )?;
    image.icc = frame.icc.map(<[u8]>::to_vec);
    image.dpi = frame.dpi;
    image.orientation = orientation(frame.transform.unwrap_or(stream.header.transform));
    Ok(DecodedImage { image, error })
}

/// The EXIF orientation for a `SPATIAL_XFRM` value.
fn orientation(transform: u8) -> u8 {
    const ORIENTATION: [u8; 8] = [1, 4, 2, 3, 6, 7, 5, 8];
    ORIENTATION
        .get(usize::from(transform))
        .copied()
        .unwrap_or(1)
}

/// A separate alpha codestream, its plane, and any damage.
type SeparateAlpha = ((Codestream, Plane), Option<CodecError>);

fn decode_separate_alpha(
    colors: &Codestream,
    data: &[u8],
    limit: usize,
) -> Result<SeparateAlpha, CodecError> {
    let stream = header::parse(data)?;
    let same_size =
        stream.header.width == colors.header.width && stream.header.height == colors.header.height;
    if !same_size || stream.primary.components != 1 {
        return Err(CodecError::Corrupt("JPEG XR alpha image"));
    }
    let (planes, damage) = decode_planes(&stream, data, limit)?;
    let plane = planes
        .into_iter()
        .next()
        .ok_or(CodecError::Corrupt("JPEG XR planes"))?;
    Ok(((stream, plane), damage))
}

/// Finds image `index` of a file, and how many images there are.
fn find_frame(data: &[u8], index: usize) -> Result<(Frame<'_>, usize), CodecError> {
    if data.starts_with(b"WMPHOTO\0") {
        let frame = Frame {
            codestream: data,
            ..Frame::default()
        };
        return Ok((frame, 1));
    }
    if !data.starts_with(b"II\xbc") {
        return Err(CodecError::Corrupt("JPEG XR signature"));
    }
    let mut directories: Vec<usize> = Vec::new();
    let mut next = le32(data, 4);
    while let Some(at) = next.filter(|&at| at != 0) {
        // A directory that comes twice would loop forever.
        if directories.len() == MAX_FRAMES || directories.contains(&at) {
            break;
        }
        let Some(count) = Endian::Little.u16(data, at) else {
            break;
        };
        directories.push(at);
        next = at
            .checked_add(2 + usize::from(count) * 12)
            .and_then(|end| le32(data, end));
    }
    let directory = *directories
        .get(index)
        .ok_or(CodecError::Corrupt("no such frame"))?;
    Ok((read_directory(data, directory)?, directories.len()))
}

fn le32(data: &[u8], at: usize) -> Option<usize> {
    usize::try_from(Endian::Little.u32(data, at)?).ok()
}

/// Reads an `IFD` of Annex A.
fn read_directory(data: &[u8], directory: usize) -> Result<Frame<'_>, CodecError> {
    /// The first 15 bytes of every pixel format name. The last one tells the format.
    const PIXEL_FORMAT: [u8; 15] = [
        0x24, 0xc3, 0xdd, 0x6f, 0x03, 0x4e, 0xfe, 0x4b, 0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9,
    ];
    /// 32-bit PBGRA, 64-bit PRGBA and 128-bit PRGBA float.
    const PREMULTIPLIED: [u8; 3] = [0x10, 0x17, 0x1a];

    let mut frame = Frame::default();
    let (mut image_at, mut image_size) = (None, None);
    let (mut alpha_at, mut alpha_size) = (None, None);
    let mut resolution = [None; 2];
    let count = usize::from(Endian::Little.u16(data, directory).unwrap_or(0));
    for i in 0..count {
        let entry = directory + 2 + i * 12;
        let (Some(tag), Some(kind), Some(items)) = (
            Endian::Little.u16(data, entry),
            Endian::Little.u16(data, entry + 2),
            le32(data, entry + 4),
        ) else {
            break;
        };
        let item_size = match kind {
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => 1,
        };
        let Some(size) = items.checked_mul(item_size) else {
            continue;
        };
        let value_at = if size <= 4 {
            Some(entry + 8)
        } else {
            le32(data, entry + 8)
        };
        let Some(value) = value_at.and_then(|at| data.get(at..at.checked_add(size)?)) else {
            continue;
        };
        let number = match kind {
            3 => Endian::Little.u16(value, 0).map(usize::from),
            4 => le32(value, 0),
            _ => value.first().copied().map(usize::from),
        };
        match tag {
            0xbc01 => {
                if let Some((&last, rest)) = value.split_last() {
                    frame.premultiplied = rest == PIXEL_FORMAT && PREMULTIPLIED.contains(&last);
                }
            }
            0xbc02 => frame.transform = number.and_then(|n| u8::try_from(n).ok()),
            0xbc82 | 0xbc83 => {
                resolution[usize::from(tag - 0xbc82)] = Endian::Little
                    .u32(value, 0)
                    .map(f32::from_bits)
                    .filter(|dpi| dpi.is_finite() && *dpi > 0.0);
            }
            0xbcc0 => image_at = number,
            0xbcc1 => image_size = number,
            0xbcc2 => alpha_at = number,
            0xbcc3 => alpha_size = number,
            0x8773 => frame.icc = Some(value),
            _ => {}
        }
    }
    // A size of 0 means up to the end of the file. Files that are cut short get what is left.
    let part = |at: Option<usize>, size: Option<usize>| {
        let rest = data.get(at.filter(|&at| at != 0)?..)?;
        Some(match size {
            Some(size) if size != 0 && size < rest.len() => &rest[..size],
            _ => rest,
        })
    };
    frame.codestream =
        part(image_at, image_size).ok_or(CodecError::Corrupt("JPEG XR image offset"))?;
    frame.alpha = part(alpha_at, alpha_size);
    if let [Some(x), Some(y)] = resolution {
        frame.dpi = Some((x, y));
    }
    Ok(frame)
}

/// Decodes the planes of a codestream: colors first, then interleaved alpha.
///
/// Damaged tiles leave zeros and an error.
fn decode_planes(
    stream: &Codestream,
    data: &[u8],
    limit: usize,
) -> Result<(Vec<Plane>, Option<CodecError>), CodecError> {
    let header = &stream.header;
    let (mb_width, mb_height) = (header.mb_width(), header.mb_height());
    let mbs = mb_width
        .checked_mul(mb_height)
        .ok_or(CodecError::LimitExceeded)?;
    // A macroblock takes at least one bit, so this bounds memory by the size of the file.
    if mbs / 8 > data.len() {
        return Err(CodecError::Corrupt(
            "JPEG XR data is too short for its size",
        ));
    }
    let components = stream.primary.components + usize::from(stream.alpha.is_some());
    // 256 samples and up to 16 lowpass values, 4 bytes each, plus what is kept per macroblock.
    let memory = mbs
        .checked_mul(272 * 4 + 16)
        .and_then(|size| size.checked_mul(components))
        .ok_or(CodecError::LimitExceeded)?;
    // Working samples are wider than finished ones, hence twice the limit. Tiny images may need
    // more than that for their margins.
    if memory > limit.saturating_mul(2).max(1 << 20) {
        return Err(CodecError::LimitExceeded);
    }

    let mut planes: Vec<Plane> = std::iter::once(&stream.primary)
        .chain(&stream.alpha)
        .map(|plane| Plane::new(plane, mb_width, mb_height))
        .collect();
    let mut error = None;
    let mut regions = Vec::new();
    for rows in header.tile_rows.windows(2) {
        for columns in header.tile_columns.windows(2) {
            let region = Region {
                x: columns[0]..columns[1],
                y: rows[0]..rows[1],
            };
            let index = regions.len();
            let mut tiles: Vec<Tile> = planes.iter().map(Plane::start_tile).collect();
            let result = if header.frequency_mode {
                frequency_tile(stream, data, index, &region, &mut planes, &mut tiles)
            } else {
                spatial_tile(stream, data, index, &region, &mut planes, &mut tiles)
            };
            error = error.or(result.err());
            for (plane, tile) in planes.iter_mut().zip(&tiles) {
                for y in region.y.clone() {
                    for x in region.x.clone() {
                        plane.finish(tile, x, y);
                    }
                }
            }
            regions.push(region);
        }
    }
    if !header.hard_tiles {
        regions = vec![Region {
            x: 0..mb_width,
            y: 0..mb_height,
        }];
    }
    for plane in &mut planes {
        transform::reconstruct(plane, header.overlap, &regions);
    }
    Ok((planes, error))
}

const DAMAGED: CodecError = CodecError::Corrupt("JPEG XR tile data");

/// Opens tile packet `index` after its start code.
fn open_packet<'a>(
    stream: &Codestream,
    data: &'a [u8],
    index: usize,
) -> Result<Bits<'a>, CodecError> {
    let packet = stream
        .packet(data, index)
        .filter(|packet| packet.starts_with(&TILE_START))
        .ok_or(CodecError::Corrupt("JPEG XR tile start"))?;
    // One byte with no meaning follows the start code.
    Ok(Bits::starting_at(packet, TILE_START.len() + 1))
}

/// `TRIM_FLEXBITS`.
fn read_trim(stream: &Codestream, bits: &mut Bits<'_>) -> Result<u32, CodecError> {
    if stream.header.trim_flexbits {
        bits.read(4).ok_or(DAMAGED)
    } else {
        Ok(0)
    }
}

/// The macroblocks of a tile in coding order.
fn places(region: &Region) -> impl Iterator<Item = Place> + use<> {
    let (columns, rows) = (region.x.clone(), region.y.clone());
    rows.clone().flat_map(move |y| {
        let (columns, rows) = (columns.clone(), rows.clone());
        columns.clone().map(move |x| {
            let reset = (x - columns.start) % 16 == 0;
            Place {
                x,
                y,
                left_edge: x == columns.start,
                top_edge: y == rows.start,
                reset,
                adapt: reset || x + 1 == columns.end,
            }
        })
    })
}

/// `TILE_SPATIAL`.
fn spatial_tile(
    stream: &Codestream,
    data: &[u8],
    index: usize,
    region: &Region,
    planes: &mut [Plane],
    tiles: &mut [Tile],
) -> Result<(), CodecError> {
    let bits = &mut open_packet(stream, data, index)?;
    let trim = read_trim(stream, bits)?;
    for (plane, tile) in planes.iter().zip(tiles.iter_mut()) {
        plane.dc_header(bits, tile)?;
        if plane.bands() > 1 {
            plane.lp_header(bits, tile)?;
        }
        if plane.bands() > 2 {
            plane.hp_header(bits, tile)?;
        }
    }
    for place in places(region) {
        for (plane, tile) in planes.iter_mut().zip(tiles.iter_mut()) {
            spatial_macroblock(plane, tile, bits, place, trim).ok_or(DAMAGED)?;
        }
    }
    Ok(())
}

/// `MACROBLOCK` in spatial mode, for one plane.
fn spatial_macroblock(
    plane: &mut Plane,
    tile: &mut Tile,
    bits: &mut Bits<'_>,
    place: Place,
    trim: u32,
) -> Option<()> {
    let bands = plane.bands();
    if bands > 1 {
        plane.lp_index(bits, tile, place)?;
    }
    if bands > 2 {
        plane.hp_index(bits, tile, place)?;
    }
    plane.dc(bits, tile, place)?;
    if bands > 1 {
        plane.lp(bits, tile, place)?;
    }
    if bands > 2 {
        plane.cbphp(bits, tile, place)?;
        plane.hp(bits, tile, place, (bands > 3).then_some(trim))?;
    }
    Some(())
}

/// The packets of one tile in frequency mode: one per band, from coarse to fine.
///
/// The first damaged packet ends the tile, because finer bands depend on coarser ones.
fn frequency_tile(
    stream: &Codestream,
    data: &[u8],
    index: usize,
    region: &Region,
    planes: &mut [Plane],
    tiles: &mut [Tile],
) -> Result<(), CodecError> {
    let bands = stream.primary.bands;
    for band in 0..bands {
        let bits = &mut open_packet(stream, data, index * bands + band)?;
        let trim = if band == 3 {
            read_trim(stream, bits)?
        } else {
            0
        };
        let present = |plane: &Plane| plane.bands() > band;
        for (plane, tile) in planes.iter().zip(tiles.iter_mut()) {
            match band {
                _ if !present(plane) => {}
                0 => plane.dc_header(bits, tile)?,
                1 => plane.lp_header(bits, tile)?,
                2 => plane.hp_header(bits, tile)?,
                _ => {}
            }
        }
        for place in places(region) {
            for (plane, tile) in planes.iter_mut().zip(tiles.iter_mut()) {
                if present(plane) {
                    band_macroblock(plane, tile, bits, place, band, trim).ok_or(DAMAGED)?;
                }
            }
        }
    }
    Ok(())
}

/// One frequency band of a macroblock.
fn band_macroblock(
    plane: &mut Plane,
    tile: &mut Tile,
    bits: &mut Bits<'_>,
    place: Place,
    band: usize,
    trim: u32,
) -> Option<()> {
    match band {
        0 => plane.dc(bits, tile, place),
        1 => {
            plane.lp_index(bits, tile, place)?;
            plane.lp(bits, tile, place)
        }
        2 => {
            plane.hp_index(bits, tile, place)?;
            plane.cbphp(bits, tile, place)?;
            plane.hp(bits, tile, place, None)
        }
        _ => plane.flex(bits, place, trim),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{AlphaMode, SampleModel, decode_image, decode_image_checked};

    /// Collects bit fields, for building codestreams by hand.
    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        used: usize,
    }

    impl Writer {
        fn put(&mut self, value: u32, count: usize) {
            for i in (0..count).rev() {
                if self.used % 8 == 0 {
                    self.bytes.push(0);
                }
                let bit = (value >> i & 1) as u8;
                if let Some(last) = self.bytes.last_mut() {
                    *last |= bit << (7 - self.used % 8);
                }
                self.used += 1;
            }
        }

        fn align(&mut self) {
            self.used = self.used.next_multiple_of(8);
        }
    }

    /// A gray image of 16 x 16 pixels with only the DC band, whose DC level is `level`.
    fn flat_gray(level: u32) -> Vec<u8> {
        let mut w = Writer::default();
        for &byte in b"WMPHOTO\0" {
            w.put(u32::from(byte), 8);
        }
        w.put(1, 4); // version
        w.put(0, 1); // soft tiles
        w.put(1, 3);
        w.put(0, 1); // not tiled
        w.put(0, 1); // spatial mode
        w.put(0, 3); // not turned
        w.put(0, 1); // no index table
        w.put(0, 2); // no overlap
        w.put(1, 1); // short header
        w.put(1, 1);
        w.put(0, 1); // no window
        w.put(0, 1); // no trimmed flexbits
        w.put(0, 1);
        w.put(0, 1);
        w.put(0, 1); // not premultiplied
        w.put(0, 1); // no alpha
        w.put(0, 4); // gray
        w.put(1, 4); // 8 bits
        w.put(15, 16);
        w.put(15, 16);
        // Plane header.
        w.put(0, 3); // luma only
        w.put(0, 1); // not scaled
        w.put(3, 4); // DC only
        w.put(1, 1); // one quantizer for all tiles
        w.put(1, 8);
        w.align();
        // No profile information.
        w.put(0, 16);
        // Tile.
        w.put(0x0000_0100, 32);
        // DC: a level of 1 above the 8 model bits, if any, then the low bits and the sign.
        if level >= 256 {
            w.put(1, 1);
            w.put(0b01, 2);
        } else {
            w.put(0, 1);
        }
        w.put(level & 0xff, 8);
        if level != 0 {
            w.put(0, 1);
        }
        w.align();
        w.bytes
    }

    #[test]
    fn a_flat_image_has_one_value() {
        // Each of the two transforms divides a lone DC value by 4.
        let image = decode_image(&flat_gray(16 * 20), &DecodeOptions::default()).unwrap();
        assert_eq!((image.width, image.height), (16, 16));
        assert_eq!(image.model, SampleModel::Gray);
        assert!(
            image.data.iter().all(|&v| v == 128 + 20),
            "{:?}",
            image.data
        );

        let middle = decode_image(&flat_gray(0), &DecodeOptions::default()).unwrap();
        assert!(middle.data.iter().all(|&v| v == 128));
    }

    #[test]
    fn the_container_gives_resolution_and_orientation() {
        let codestream = flat_gray(0);
        let mut file = b"II\xbc\x01\x08\0\0\0".to_vec();
        let entries: [(u16, u16, u32, u32); 5] = [
            (0xbc02, 1, 1, 4),
            (0xbc82, 11, 1, 300.0_f32.to_bits()),
            (0xbc83, 11, 1, 150.0_f32.to_bits()),
            (0xbcc0, 4, 1, 8 + 2 + 60 + 4),
            (0xbcc1, 4, 1, codestream.len() as u32),
        ];
        file.extend((entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            file.extend(tag.to_le_bytes());
            file.extend(kind.to_le_bytes());
            file.extend(count.to_le_bytes());
            file.extend(value.to_le_bytes());
        }
        file.extend([0; 4]);
        file.extend(&codestream);
        let image = decode_image(&file, &DecodeOptions::default()).unwrap();
        assert_eq!(image.dpi, Some((300.0, 150.0)));
        assert_eq!(image.orientation, 6);
        assert_eq!(image.alpha, AlphaMode::None);
        assert_eq!(info(&file).unwrap().frames, 1);
        let second = DecodeOptions {
            frame: 1,
            ..DecodeOptions::default()
        };
        assert!(decode(&file, &second).is_err());
    }

    #[test]
    fn a_missing_tile_gives_a_gray_image_and_an_error() {
        let mut data = flat_gray(0);
        let tile = data.len() - 6;
        data[tile] = 9;
        let decoded = decode_image_checked(&data, &DecodeOptions::default()).unwrap();
        assert!(decoded.error.is_some());
        assert!(decoded.image.data.iter().all(|&v| v == 128));
    }

    #[test]
    fn hostile_headers_are_refused() {
        let good = flat_gray(300);
        for end in 0..good.len() {
            // Must not panic, whatever it returns.
            let _ = decode(&good[..end], &DecodeOptions::default());
        }
        for at in 8..good.len() {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[at] ^= 1 << bit;
                let _ = decode(&bad, &DecodeOptions::default());
            }
        }
        // 65,536 x 65,536 pixels in a few bytes.
        let mut huge = good;
        huge[12..16].fill(0xff);
        assert!(decode(&huge, &DecodeOptions::default()).is_err());
        // A directory that points to itself.
        assert!(info(b"II\xbc\x01\x08\0\0\0\0\0\x08\0\0\0").is_err());
    }
}
