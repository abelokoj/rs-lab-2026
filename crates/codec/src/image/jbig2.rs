//! JBIG2 files as images, one page each.
//!
//! [`crate::jbig2`] draws the pages. This file finds them and reads their size and resolution.

use super::bytes::Endian;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome, SampleModel,
};
use crate::CodecError;
use crate::jbig2::decode_file;

const BE: Endian = Endian::Big;
/// A length that the writer did not know, or the height of a page that grows.
const UNKNOWN: u32 = u32::MAX;

/// The page information segment (T.88, 7.4.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Page {
    number: u32,
    width: u32,
    height: u32,
    /// Pixels per meter, across and down, or 0.
    resolution: (u32, u32),
}

impl Page {
    fn dpi(&self) -> Option<(f32, f32)> {
        let (x, y) = self.resolution;
        let inch = |meter: u32| (f64::from(meter) * 0.0254) as f32;
        (x > 0 && y > 0).then(|| (inch(x), inch(y)))
    }
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let pages = pages(data);
    let page = pages.first().ok_or(CodecError::Corrupt("JBIG2 page"))?;
    let height = if page.height == UNKNOWN {
        // Only drawing the page shows how far it grows.
        decode_file(data, page.number, DecodeOptions::default().limit).height
    } else {
        page.height
    };
    Ok(ImageInfo {
        format: ImageFormat::Jbig2,
        width: page.width,
        height,
        frames: pages.len(),
        bits_per_component: 1,
        model: SampleModel::Gray,
        dpi: page.dpi(),
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let pages = pages(data);
    let page = pages
        .get(options.frame)
        .ok_or(CodecError::Corrupt("no such frame"))?;
    let drawn = decode_file(data, page.number, options.limit);
    if drawn.width == 0 || drawn.height == 0 {
        return Err(drawn.error.unwrap_or(CodecError::Corrupt("JBIG2 page")));
    }
    let mut image = ImageData::new(
        drawn.width,
        drawn.height,
        1,
        SampleModel::Gray,
        AlphaMode::None,
        options.limit,
    )?;
    // There 1 is black, here 0 is.
    for (to, from) in image.data.iter_mut().zip(drawn.data) {
        *to = !from;
    }
    image.dpi = page.dpi();
    Ok(DecodedImage {
        image,
        error: drawn.error,
    })
}

/// Lists the pages in the order of the file.
fn pages(data: &[u8]) -> Vec<Page> {
    let mut pages = Vec::new();
    // Damage ends the list; the pages before it are still good.
    let _ = find_pages(data, &mut pages);
    pages
}

fn find_pages(data: &[u8], pages: &mut Vec<Page>) -> Option<()> {
    const PAGE_INFORMATION: u8 = 48;
    const END_OF_FILE: u8 = 51;

    let flags = *data.get(8)?;
    let sequential = flags & 1 != 0;
    let mut at = if flags & 2 == 0 { 13 } else { 9 };
    if sequential {
        loop {
            let segment = Segment::read(data, &mut at)?;
            if segment.kind == PAGE_INFORMATION {
                pages.push(page(&segment, data, at)?);
            }
            at = at.checked_add(segment.length(data, at)?)?;
        }
    }
    // All headers come first, then the data of all segments.
    let mut segments = Vec::new();
    while let Some(segment) = Segment::read(data, &mut at) {
        let last = segment.kind == END_OF_FILE;
        segments.push(segment);
        if last {
            break;
        }
    }
    for segment in segments {
        if segment.kind == PAGE_INFORMATION {
            pages.push(page(&segment, data, at)?);
        }
        at = at.checked_add(segment.length(data, at)?)?;
    }
    Some(())
}

fn page(segment: &Segment, data: &[u8], at: usize) -> Option<Page> {
    Some(Page {
        number: segment.page,
        width: BE.u32(data, at)?,
        height: BE.u32(data, at + 4)?,
        resolution: (BE.u32(data, at + 8)?, BE.u32(data, at + 12)?),
    })
}

/// The parts of a segment header (T.88, 7.2) that matter here.
#[derive(Debug, Clone, Copy)]
struct Segment {
    kind: u8,
    page: u32,
    length: u32,
}

impl Segment {
    /// Reads the header at `at` and moves past it.
    fn read(data: &[u8], at: &mut usize) -> Option<Self> {
        let number = BE.u32(data, *at)?;
        let flags = *data.get(*at + 4)?;
        let short_count = *data.get(*at + 5)? >> 5;
        let mut next = *at + 6;
        let count = if short_count == 7 {
            let count = BE.u32(data, *at + 5)? as usize & 0x1fff_ffff;
            next = *at + 9 + count / 8 + 1;
            count
        } else {
            usize::from(short_count)
        };
        let reference = match number {
            0..=256 => 1,
            257..=65_536 => 2,
            _ => 4,
        };
        next = next.checked_add(count.checked_mul(reference)?)?;
        let page = if flags & 0x40 == 0 {
            next += 1;
            u32::from(*data.get(next - 1)?)
        } else {
            next += 4;
            BE.u32(data, next - 4)?
        };
        let length = BE.u32(data, next)?;
        *at = next + 4;
        Some(Self {
            kind: flags & 0x3f,
            page,
            length,
        })
    }

    /// Bytes of data, which start at `at`.
    fn length(&self, data: &[u8], at: usize) -> Option<usize> {
        if self.length != UNKNOWN {
            return Some(self.length as usize);
        }
        // A generic region whose end is marked (7.2.7): 18 bytes, coded data, a marker, and
        // the number of rows.
        let region = data.get(at..)?;
        let marker = if region.get(17)? & 1 != 0 {
            [0, 0]
        } else {
            [0xff, 0xac]
        };
        let end = region
            .get(18..)?
            .windows(2)
            .position(|pair| pair == marker)?;
        Some(18 + end + 2 + 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(number: u32, kind: u8, page: u8, body: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut header = number.to_be_bytes().to_vec();
        header.extend([kind, 0, page]);
        header.extend((body.len() as u32).to_be_bytes());
        (header, body.to_vec())
    }

    /// Two blank pages, the second one filled with black.
    fn segments() -> Vec<(Vec<u8>, Vec<u8>)> {
        let page = |width: u8, resolution: u8, flags: u8| {
            let mut body = vec![0, 0, 0, width, 0, 0, 0, 2, 0, 0, resolution, 0, 0, 0];
            body.extend([resolution, 0, flags, 0, 0]);
            body
        };
        vec![
            segment(0, 48, 1, &page(9, 0, 0)),
            segment(1, 49, 1, &[]),
            segment(2, 48, 2, &page(3, 0x10, 4)),
            segment(3, 49, 2, &[]),
            segment(4, 51, 0, &[]),
        ]
    }

    fn start(flags: u8) -> Vec<u8> {
        let mut file = b"\x97JB2\r\n\x1a\n".to_vec();
        file.extend([flags, 0, 0, 0, 2]);
        file
    }

    #[test]
    fn both_orders_of_segments_are_read() {
        let mut sequential = start(1);
        for (header, body) in segments() {
            sequential.extend(header);
            sequential.extend(body);
        }
        let mut random = start(0);
        random.extend(segments().into_iter().flat_map(|(header, _)| header));
        random.extend(segments().into_iter().flat_map(|(_, body)| body));
        for file in [sequential, random] {
            let info = info(&file).unwrap();
            assert_eq!((info.width, info.height, info.frames), (9, 2, 2));
            assert_eq!(info.dpi, None);
            let options = DecodeOptions::default();
            let first = decode(&file, &options).unwrap().image;
            assert_eq!(first.data, [0xff; 4]);
            let second = decode(
                &file,
                &DecodeOptions {
                    frame: 1,
                    ..options
                },
            );
            let second = second.unwrap().image;
            assert_eq!((second.width, second.height), (3, 2));
            assert!(second.data.iter().all(|byte| byte & 0xe0 == 0));
            assert!((second.dpi.unwrap().0 - 104.0).abs() < 0.1);
            for end in 0..file.len() {
                let _ = decode(&file[..end], &options);
            }
        }
    }
}
