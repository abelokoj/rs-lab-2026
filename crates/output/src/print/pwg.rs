//! PWG Raster (PWG 5102.4) and Apple Raster, which printers without drivers read.
//!
//! Apple never published its format. The page header follows what independent readers of the format
//! agree on; see `docs/design/output-formats.md`.

use std::io::Write;

use rupdf_core::options::Options;
use rupdf_display::DisplayList;

use super::{Paper, abilities, size_in_points, to_black_is_one};
use crate::error::invalid;
use crate::pages::{Context, PageExtras, PageWriter};
use crate::params::{take_choice, take_integer};
use crate::raster::{Abilities, Colors, Drawing, Job};
use crate::{OutputError, Sink};

const PWG_HEADER: usize = 1796;
const URF_HEADER: usize = 32;

/// Text fields of a PWG page header: option name, offset, and room.
const TEXTS: [(&str, usize, usize); 6] = [
    ("media_class", 0, 64),
    ("media_color", 64, 64),
    ("media_type", 128, 64),
    ("output_type", 192, 64),
    ("rendering_intent", 1668, 64),
    ("page_size_name", 1732, 64),
];

/// Number fields of a PWG page header: option name and offset.
const NUMBERS: [(&str, usize); 27] = [
    ("advance_distance", 256),
    ("advance_media", 260),
    ("collate", 264),
    ("cut_media", 268),
    ("duplex", 272),
    ("insert_sheet", 300),
    ("jog", 304),
    ("leading_edge", 308),
    ("manual_feed", 320),
    ("media_position", 324),
    ("media_weight", 328),
    ("mirror_print", 332),
    ("negative_print", 336),
    ("num_copies", 340),
    ("orientation", 344),
    ("output_face_up", 348),
    ("page_size_x", 352),
    ("page_size_y", 356),
    ("separations", 360),
    ("tray_switch", 364),
    ("tumble", 368),
    ("media_type_num", 380),
    ("compression", 404),
    ("row_count", 408),
    ("row_feed", 412),
    ("row_step", 416),
    ("print_quality", 484),
];

/// The fields of a page header that the options set.
struct Fields {
    texts: Vec<(usize, usize, String)>,
    numbers: Vec<(usize, u32)>,
}

impl Fields {
    fn take(options: &mut Options) -> Result<Self, OutputError> {
        let mut texts = Vec::new();
        for (name, offset, room) in TEXTS {
            if let Some(text) = options.take_string(name) {
                if text.len() >= room {
                    return Err(invalid(name, text, "at most 63 bytes"));
                }
                texts.push((offset, room, text));
            }
        }
        let mut numbers = Vec::new();
        for (name, offset) in NUMBERS {
            if let Some(number) = take_number(options, name)? {
                numbers.push((offset, number));
            }
        }
        Ok(Self { texts, numbers })
    }
}

/// Takes a whole number, or `yes` and `no` for 1 and 0.
fn take_number(options: &mut Options, name: &str) -> Result<Option<u32>, OutputError> {
    let is_word = options.get(name).is_some_and(|v| v.parse::<u32>().is_err());
    if is_word {
        return Ok(options.take_bool(name)?.map(u32::from));
    }
    take_integer(options, name, 0..=u32::MAX, "a whole number")
}

/// What differs between the two formats.
enum Dialect {
    Pwg(Box<Fields>),
    Urf { duplex: u8, quality: u8 },
}

struct RasterStream {
    drawing: Drawing,
    dialect: Dialect,
    out: Box<dyn Write + Send>,
}

pub(super) fn pwg_writer(
    options: &mut Options,
    context: &Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let colors = &[Colors::Rgb, Colors::Gray, Colors::Cmyk, Colors::Mono];
    let abilities = Abilities {
        deep: true,
        ..abilities(colors, 300.0)
    };
    let drawing = Drawing::take(options, context, abilities)?;
    let dialect = Dialect::Pwg(Box::new(Fields::take(options)?));
    let mut out = sink.into_single()?;
    out.write_all(b"RaS2")?;
    Ok(Box::new(RasterStream {
        drawing,
        dialect,
        out,
    }))
}

pub(super) fn urf_writer(
    options: &mut Options,
    context: &Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let colors = &[Colors::Rgb, Colors::Gray, Colors::Cmyk];
    let drawing = Drawing::take(options, context, abilities(colors, 300.0))?;
    let sides = [("no", 1), ("short", 2), ("long", 3), ("yes", 3)];
    let duplex = take_choice(options, "duplex", &sides, "no, long, or short")?;
    let qualities = [("draft", 3), ("normal", 4), ("high", 5)];
    let quality = take_choice(
        options,
        "print-quality",
        &qualities,
        "draft, normal, or high",
    )?;
    let pages = take_integer(options, "pages", 0..=u32::MAX, "a number of pages")?;
    let mut out = sink.into_single()?;
    out.write_all(b"UNIRAST\0")?;
    // 0 means that the number of pages is not known yet.
    out.write_all(&pages.unwrap_or(0).to_be_bytes())?;
    Ok(Box::new(RasterStream {
        drawing,
        dialect: Dialect::Urf {
            duplex: duplex.unwrap_or(1),
            quality: quality.unwrap_or(4),
        },
        out,
    }))
}

impl PageWriter for RasterStream {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let colors = self.drawing.colors();
        let job = self.drawing.prepare(page)?;
        match &self.dialect {
            Dialect::Pwg(fields) => self.out.write_all(&pwg_header(&job, colors, fields))?,
            Dialect::Urf { duplex, quality } => {
                let header = urf_header(&job, colors, *duplex, *quality)?;
                self.out.write_all(&header)?;
            }
        }
        let pixel = job.header.samples_per_pixel() * usize::from(job.header.bits_per_component);
        let mut coder = LineCoder::new(pixel.div_ceil(8));
        let mut inverted = Vec::new();
        job.run(page, |rows| {
            let rows = if colors == Colors::Mono {
                to_black_is_one(rows, &job.header, &mut inverted);
                inverted.as_slice()
            } else {
                rows
            };
            for row in rows.chunks_exact(job.header.stride) {
                coder.push(row, &mut self.out)?;
            }
            Ok(())
        })?;
        Ok(coder.flush(&mut self.out)?)
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        Ok(self.out.flush()?)
    }
}

fn put(header: &mut [u8], offset: usize, bytes: &[u8]) {
    if let Some(field) = header.get_mut(offset..offset + bytes.len()) {
        field.copy_from_slice(bytes);
    }
}

fn pwg_header(job: &Job, colors: Colors, fields: &Fields) -> Vec<u8> {
    let picture = &job.header;
    let bits = u32::from(picture.bits_per_component);
    let count = picture.samples_per_pixel() as u32;
    let (across, down) = picture.dpi.unwrap_or((72.0, 72.0));
    let (width, height) = size_in_points(picture);
    let mut header = vec![0; PWG_HEADER];
    let numbers = [
        (276, across.round() as u32),
        (280, down.round() as u32),
        (340, 1),
        (352, width.round() as u32),
        (356, height.round() as u32),
        (372, picture.width),
        (376, picture.height),
        (384, bits),
        (388, bits * count),
        (392, picture.stride as u32),
        (
            400,
            match colors {
                Colors::Mono => 3,
                Colors::Cmyk | Colors::MonoInks => 6,
                Colors::Gray => 18,
                Colors::Rgb => 19,
            },
        ),
        (420, count),
        // No mirroring for the back of the sheet.
        (456, 1),
        (460, 1),
        // The picture covers the whole page.
        (472, picture.width),
        (476, picture.height),
        (480, 0x00ff_ffff),
    ];
    for (offset, number) in numbers.iter().chain(&fields.numbers) {
        put(&mut header, *offset, &number.to_be_bytes());
    }
    // The first field says which kind of raster this is, unless an option replaces it.
    put(&mut header, 0, b"PwgRaster");
    if let Some(paper) = Paper::exact(width, height) {
        put(&mut header, 1732, paper.name.as_bytes());
    }
    for (offset, room, text) in &fields.texts {
        put(&mut header, *offset, &vec![0; *room]);
        put(&mut header, *offset, text.as_bytes());
    }
    header
}

fn urf_header(job: &Job, colors: Colors, duplex: u8, quality: u8) -> Result<Vec<u8>, OutputError> {
    let picture = &job.header;
    let (across, down) = picture.dpi.unwrap_or((72.0, 72.0));
    if across.round() != down.round() {
        return Err(OutputError::Unsupported("URF with two resolutions"));
    }
    let mut header = vec![0; URF_HEADER];
    let space = match colors {
        Colors::Rgb => 1,
        Colors::Cmyk | Colors::MonoInks => 6,
        Colors::Gray | Colors::Mono => 0,
    };
    let bits = picture.samples_per_pixel() as u8 * picture.bits_per_component;
    put(&mut header, 0, &[bits, space, duplex, quality]);
    put(&mut header, 12, &picture.width.to_be_bytes());
    put(&mut header, 16, &picture.height.to_be_bytes());
    put(&mut header, 20, &(across.round() as u32).to_be_bytes());
    Ok(header)
}

/// Most equal rows, and most pixels, that one count can stand for.
const MAX_ROWS: usize = 256;
const MAX_PIXELS: usize = 128;

/// Packs equal rows and equal pixels.
struct LineCoder {
    /// Bytes per pixel, at least 1.
    unit: usize,
    row: Vec<u8>,
    /// How many times `row` was seen.
    count: usize,
    packed: Vec<u8>,
}

impl LineCoder {
    fn new(unit: usize) -> Self {
        Self {
            unit: unit.max(1),
            row: Vec::new(),
            count: 0,
            packed: Vec::new(),
        }
    }

    fn push(&mut self, row: &[u8], out: &mut impl Write) -> std::io::Result<()> {
        if self.count > 0 && self.count < MAX_ROWS && self.row == row {
            self.count += 1;
            return Ok(());
        }
        self.flush(out)?;
        self.row.clear();
        self.row.extend_from_slice(row);
        self.count = 1;
        Ok(())
    }

    fn flush(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        self.packed.clear();
        self.packed.push((self.count - 1) as u8);
        let pixels: Vec<&[u8]> = self.row.chunks_exact(self.unit).collect();
        let mut rest = pixels.as_slice();
        while let [first, after @ ..] = rest {
            let equal = 1 + after
                .iter()
                .take(MAX_PIXELS - 1)
                .take_while(|pixel| *pixel == first)
                .count();
            // Pixels up to the next pair of equal ones are written out.
            let mixed = rest
                .windows(2)
                .position(|pair| pair[0] == pair[1])
                .unwrap_or(rest.len())
                .min(MAX_PIXELS);
            let used = if equal > 1 || mixed < 2 {
                self.packed.push((equal - 1) as u8);
                self.packed.extend_from_slice(first);
                equal
            } else {
                self.packed.push((257 - mixed) as u8);
                for pixel in &rest[..mixed] {
                    self.packed.extend_from_slice(pixel);
                }
                mixed
            };
            rest = &rest[used..];
        }
        self.count = 0;
        out.write_all(&self.packed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::tests::half_black;
    use crate::{OutputFormat, WriterOptions, create_writer};

    fn write(format: OutputFormat, options: &str) -> Vec<u8> {
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::parse(options).expect("valid options");
        let mut writer = create_writer(format, options, sink).expect("writer");
        writer.add_page(&half_black(612.0, 792.0)).expect("page");
        writer.finish().expect("end");
        buffer.take()
    }

    /// Unpacks rows the way the standard describes it.
    fn unpack(mut data: &[u8], unit: usize, stride: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while let [repeat, rest @ ..] = data {
            data = rest;
            let mut row = Vec::new();
            while row.len() < stride {
                let code = usize::from(data[0]);
                if code < 128 {
                    row.extend(data[1..=unit].repeat(code + 1));
                    data = &data[1 + unit..];
                } else {
                    let bytes = (257 - code) * unit;
                    row.extend(&data[1..=bytes]);
                    data = &data[1 + bytes..];
                }
            }
            out.extend(row.repeat(usize::from(*repeat) + 1));
        }
        out
    }

    fn number(file: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(file[offset..offset + 4].try_into().expect("four bytes"))
    }

    #[test]
    fn packed_rows_unpack() {
        let mut rows: Vec<u8> = (0..300_u32).map(|i| (i * i) as u8).collect();
        rows.extend([7; 600]);
        rows.extend([7; 600]);
        let mut coder = LineCoder::new(3);
        let mut packed = Vec::new();
        for row in rows.chunks(300) {
            coder.push(row, &mut packed).expect("memory");
        }
        coder.flush(&mut packed).expect("memory");
        assert_eq!(unpack(&packed, 3, 300), rows);
    }

    #[test]
    fn pwg_pages_have_their_header() {
        let file = write(
            OutputFormat::Pwg,
            "resolution=100,colorspace=mono,duplex=yes,media_type=plain",
        );
        assert!(file.starts_with(b"RaS2PwgRaster\0"));
        let page = &file[4..];
        assert!(page[128..].starts_with(b"plain\0"));
        assert!(page[1732..].starts_with(b"na_letter_8.5x11in\0"));
        for (offset, want) in [
            (272, 1),
            (276, 100),
            (352, 612),
            (356, 792),
            (372, 850),
            (376, 1100),
            (384, 1),
            (392, 107),
            (400, 3),
        ] {
            assert_eq!(number(page, offset), want, "offset {offset}");
        }
        let rows = unpack(&page[PWG_HEADER..], 1, 107);
        assert_eq!(rows.len(), 107 * 1100);
        assert_eq!((rows[0], rows[106]), (0xff, 0));
    }

    #[test]
    fn urf_pages_have_their_header() {
        let file = write(OutputFormat::Urf, "resolution=100,colorspace=gray,pages=1");
        assert!(file.starts_with(b"UNIRAST\0\0\0\0\x01"));
        let page = &file[12..];
        assert_eq!(page[..4], [8, 0, 1, 4]);
        assert_eq!((number(page, 12), number(page, 16)), (850, 1100));
        assert_eq!(number(page, 20), 100);
        assert_eq!(unpack(&page[URF_HEADER..], 1, 850).len(), 850 * 1100);
    }
}
