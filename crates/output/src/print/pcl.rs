//! PCL 5 for laser and inkjet printers, as raster graphics.
//!
//! Commands are those of HP's PCL 5 Printer Language Technical Reference Manual. Each page is sent
//! row by row in the shortest of the codings that the printer knows.

use std::io::Write;

use rupdf_codec::encode_packbits;
use rupdf_core::options::Options;
use rupdf_display::DisplayList;

use super::{Paper, abilities, size_in_points, to_black_is_one};
use crate::error::invalid;
use crate::pages::{Context, PageExtras, PageWriter};
use crate::params::{take_choice, take_integer};
use crate::raster::{Colors, Drawing};
use crate::{OutputError, Sink};

/// Leaves PCL and starts the job language of the printer.
const EXIT_LANGUAGE: &[u8] = b"\x1b%-12345X";
/// Most bytes in one raster transfer command.
const MAX_ROW: usize = 32_767;
/// Resolutions that PCL 5 printers have.
const RESOLUTIONS: [u32; 8] = [75, 100, 150, 200, 300, 400, 600, 1200];
/// Units per inch in which these printers count unless told otherwise.
const DEFAULT_UNITS: u32 = 300;

/// How a printer moves past blank rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skip {
    /// It cannot, so blank rows are sent.
    None,
    /// By moving the cursor.
    Cursor,
    /// By an offset within raster graphics.
    Offset,
    /// By an offset that also blanks the row that delta coding starts from.
    OffsetAndClear,
}

/// What a printer can do.
#[derive(Debug, Clone, Copy)]
struct Printer {
    skip: Skip,
    /// `PackBits` rows.
    has_mode_2: bool,
    /// Rows as changes to the row before.
    has_mode_3: bool,
    has_duplex: bool,
    has_paper_size: bool,
    has_copies: bool,
    /// Accepts job language commands.
    has_job_language: bool,
    /// Prints on rolls up to the edge.
    is_roll: bool,
    resolution: f32,
}

const PCL_5: Printer = Printer {
    skip: Skip::OffsetAndClear,
    has_mode_2: true,
    has_mode_3: true,
    has_duplex: true,
    has_paper_size: true,
    has_copies: true,
    has_job_language: false,
    is_roll: false,
    resolution: 300.0,
};

const LASERJET_4: Printer = Printer {
    has_job_language: true,
    resolution: 600.0,
    ..PCL_5
};

const LASERJET_2: Printer = Printer {
    skip: Skip::Cursor,
    has_mode_2: false,
    has_mode_3: false,
    has_duplex: false,
    ..PCL_5
};

/// Raster graphics without anything else.
const PLAIN: Printer = Printer {
    skip: Skip::None,
    has_paper_size: false,
    has_copies: false,
    ..LASERJET_2
};

const PRESETS: [(&str, Printer); 13] = [
    ("generic", PCL_5),
    ("ljet4", LASERJET_4),
    (
        "dj500",
        Printer {
            has_duplex: false,
            has_copies: false,
            ..PCL_5
        },
    ),
    (
        "fs600",
        Printer {
            resolution: 600.0,
            ..PCL_5
        },
    ),
    ("lj", PLAIN),
    ("lj2", LASERJET_2),
    (
        "lj3",
        Printer {
            has_duplex: false,
            ..PCL_5
        },
    ),
    ("lj3d", PCL_5),
    (
        "lj4",
        Printer {
            has_duplex: false,
            ..LASERJET_4
        },
    ),
    (
        "lj4pl",
        Printer {
            has_duplex: false,
            ..LASERJET_4
        },
    ),
    ("lj4d", LASERJET_4),
    ("lp2563b", PLAIN),
    (
        "oce9050",
        Printer {
            has_duplex: false,
            is_roll: true,
            ..PCL_5
        },
    ),
];

impl Printer {
    fn take(options: &mut Options) -> Result<Self, OutputError> {
        let names = "generic, ljet4, dj500, fs600, lj, lj2, lj3, lj3d, lj4, lj4pl, lj4d, lp2563b, \
                     or oce9050";
        let mut printer = take_choice(options, "preset", &PRESETS, names)?.unwrap_or(PCL_5);
        let skips = [
            ("0", Skip::None),
            ("1", Skip::Cursor),
            ("2", Skip::Offset),
            ("3", Skip::OffsetAndClear),
        ];
        if let Some(skip) = take_choice(options, "spacing", &skips, "0, 1, 2, or 3")? {
            printer.skip = skip;
        }
        // Each page sends every setting again, so it makes no difference what the end of a page
        // resets.
        options.take_bool("eog_reset")?;
        for (name, ability) in [
            ("mode2", &mut printer.has_mode_2),
            ("mode3", &mut printer.has_mode_3),
            ("has_duplex", &mut printer.has_duplex),
            ("has_papersize", &mut printer.has_paper_size),
            ("has_copies", &mut printer.has_copies),
            ("is_ljet4pjl", &mut printer.has_job_language),
            ("is_oce9050", &mut printer.is_roll),
        ] {
            if let Some(value) = options.take_bool(name)? {
                *ability = value;
            }
        }
        Ok(printer)
    }
}

struct PclWriter {
    drawing: Drawing,
    printer: Printer,
    /// Value for the duplex command.
    duplex: Option<u8>,
    copies: Option<u32>,
    /// Paper of the page before.
    paper: Option<Paper>,
    is_started: bool,
    out: Box<dyn Write + Send>,
}

pub(super) fn writer(
    options: &mut Options,
    context: &Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let printer = Printer::take(options)?;
    let abilities = abilities(&[Colors::Mono, Colors::Rgb], printer.resolution);
    let mut drawing = Drawing::take(options, context, abilities)?;
    if !printer.is_roll {
        drawing.set_upright();
    }
    let sides = [("no", 0), ("long", 1), ("yes", 1), ("short", 2)];
    let duplex = take_choice(options, "duplex", &sides, "no, long, or short")?;
    let copies = take_integer(options, "copies", 1..=32_767, "a number from 1 to 32767")?;
    if duplex.is_some_and(|side| side > 0) && !printer.has_duplex {
        let expected = "no; this printer prints on one side";
        return Err(invalid("duplex", "yes", expected));
    }
    if copies.is_some_and(|copies| copies > 1) && !printer.has_copies {
        let expected = "1; this printer makes no copies by itself";
        return Err(invalid("copies", "more", expected));
    }
    Ok(Box::new(PclWriter {
        drawing,
        printer,
        duplex: duplex.filter(|_| printer.has_duplex),
        copies: copies.filter(|_| printer.has_copies),
        paper: None,
        is_started: false,
        out: sink.into_single()?,
    }))
}

impl PageWriter for PclWriter {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let job = self.drawing.prepare(page)?;
        let resolution = resolution(job.header.dpi)?;
        let (width, height) = size_in_points(&job.header);
        let paper = Paper::for_page(width, height);
        if !self.is_started {
            self.start(resolution)?;
        }
        let out = &mut self.out;
        if self.printer.has_paper_size && !self.printer.is_roll && self.paper != Some(paper) {
            // Portrait, without margins at the top and bottom.
            write!(out, "\x1b&l{}a0o0e0L", paper.pcl)?;
            self.paper = Some(paper);
        }

        let units = resolution.max(DEFAULT_UNITS);
        if resolution > DEFAULT_UNITS {
            write!(out, "\x1b&u{units}D")?;
        }
        // Rows start this far to the right of the edge of the paper. What lies before cannot be
        // printed, so it is left out.
        let edge = if self.printer.is_roll {
            0.0
        } else if paper.name.starts_with("na_") {
            0.25
        } else {
            0.2367
        };
        let is_color = self.drawing.colors() == Colors::Rgb;
        let edge = edge * resolution as f32;
        // In color, a pixel takes three bytes; in black, a byte holds eight pixels.
        let (hidden_bytes, hidden_pixels) = if is_color {
            (edge.round() * 3.0, edge.round())
        } else {
            ((edge / 8.0).ceil(), (edge / 8.0).ceil() * 8.0)
        };
        let hidden_bytes = hidden_bytes as usize;
        let start = (hidden_pixels - edge) * units as f32 / resolution as f32;
        write!(out, "\x1b*t{resolution}R")?;
        if is_color {
            // Device RGB, whole pixels, eight bits for each color.
            out.write_all(b"\x1b*v6W\x00\x03\x00\x08\x08\x08")?;
        }
        if self.printer.skip == Skip::OffsetAndClear {
            let columns = job.header.width.saturating_sub(hidden_pixels as u32).max(1);
            write!(out, "\x1b*r0f{columns}s{}T", job.header.height)?;
        }
        write!(out, "\x1b*p{}x0Y\x1b*r1A\x1b*b0M", start.max(0.0).round())?;

        let mut rows = RowWriter {
            printer: self.printer,
            paper: if is_color { 0xff } else { 0 },
            units_per_row: f64::from(units) / f64::from(resolution),
            seed: Some(Vec::new()),
            mode: 0,
            blank: 0,
            skipped: 0,
        };
        let mut inverted = Vec::new();
        job.run(page, |band| {
            let band = if is_color {
                band
            } else {
                to_black_is_one(band, &job.header, &mut inverted);
                inverted.as_slice()
            };
            for row in band.chunks_exact(job.header.stride) {
                rows.push(row.get(hidden_bytes..).unwrap_or_default(), out)?;
            }
            Ok(())
        })?;
        let end = if self.printer.skip == Skip::OffsetAndClear {
            "\x1b*rC"
        } else {
            "\x1b*rB"
        };
        write!(out, "{end}\x0c")?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        if self.is_started {
            self.out.write_all(b"\x1bE")?;
            if self.printer.has_job_language {
                self.out.write_all(EXIT_LANGUAGE)?;
            }
        }
        Ok(self.out.flush()?)
    }
}

impl PclWriter {
    fn start(&mut self, resolution: u32) -> Result<(), OutputError> {
        let out = &mut self.out;
        if self.printer.has_job_language {
            out.write_all(EXIT_LANGUAGE)?;
            write!(
                out,
                "@PJL\r\n@PJL SET RESOLUTION={resolution}\r\n@PJL ENTER LANGUAGE=PCL\r\n"
            )?;
        }
        out.write_all(b"\x1bE")?;
        if let Some(duplex) = self.duplex {
            write!(out, "\x1b&l{duplex}S")?;
        }
        if let Some(copies) = self.copies {
            write!(out, "\x1b&l{copies}X")?;
        }
        self.is_started = true;
        Ok(())
    }
}

fn resolution(dpi: Option<(f32, f32)>) -> Result<u32, OutputError> {
    let (across, down) = dpi.unwrap_or((300.0, 300.0));
    RESOLUTIONS
        .into_iter()
        .find(|known| *known as f32 == across && *known as f32 == down)
        .ok_or(OutputError::Unsupported(
            "PCL resolutions other than 75, 100, 150, 200, 300, 400, 600, and 1200",
        ))
}

/// Sends rows of one page.
struct RowWriter {
    printer: Printer,
    /// Byte of blank paper.
    paper: u8,
    units_per_row: f64,
    /// The row that delta coding starts from; an empty one stands for zeros. `None` if unknown.
    seed: Option<Vec<u8>>,
    /// Current coding.
    mode: u8,
    /// Blank rows that were not sent yet.
    blank: u32,
    /// All rows that the cursor was moved past.
    skipped: u32,
}

impl RowWriter {
    fn push(&mut self, row: &[u8], out: &mut impl Write) -> Result<(), OutputError> {
        // Printers add zeros to short rows, which are paper only in black and white.
        let ink = if self.paper == 0 {
            let end = row.iter().rposition(|byte| *byte != 0);
            &row[..end.map_or(0, |end| end + 1)]
        } else if row.iter().all(|byte| *byte == self.paper) {
            &[]
        } else {
            row
        };
        if ink.is_empty() {
            self.blank += 1;
            return Ok(());
        }
        self.skip(row.len(), out)?;

        let mut best = (0, ink.to_vec());
        let mut consider = |mode: u8, data: Vec<u8>, current: u8| {
            // Changing the coding takes two bytes.
            let cost = |mode, len: usize| len + if mode == current { 0 } else { 2 };
            if cost(mode, data.len()) < cost(best.0, best.1.len()) {
                best = (mode, data);
            }
        };
        if self.printer.has_mode_2 {
            consider(2, encode_packbits(ink), self.mode);
        }
        if let Some(seed) = self.seed.as_ref().filter(|_| self.printer.has_mode_3) {
            consider(3, encode_delta(row, seed), self.mode);
        }
        let (mode, data) = best;
        if data.len() > MAX_ROW {
            return Err(OutputError::Unsupported("PCL pages of this width"));
        }
        self.send(mode, &data, out)?;
        let seed = self.seed.get_or_insert_default();
        seed.clear();
        seed.extend_from_slice(row);
        Ok(())
    }

    fn send(&mut self, mode: u8, data: &[u8], out: &mut impl Write) -> Result<(), OutputError> {
        if mode == self.mode {
            write!(out, "\x1b*b{}W", data.len())?;
        } else {
            write!(out, "\x1b*b{mode}m{}W", data.len())?;
            self.mode = mode;
        }
        Ok(out.write_all(data)?)
    }

    /// Moves past the blank rows before a row of `len` bytes.
    fn skip(&mut self, len: usize, out: &mut impl Write) -> Result<(), OutputError> {
        let rows = std::mem::take(&mut self.blank);
        if rows == 0 {
            return Ok(());
        }
        match self.printer.skip {
            Skip::None => {
                // Without a length, a row in this coding is all zeros.
                let blank = if self.paper == 0 {
                    Vec::new()
                } else {
                    vec![self.paper; len.min(MAX_ROW)]
                };
                for _ in 0..rows {
                    self.send(0, &blank, out)?;
                }
                self.seed = Some(blank);
            }
            Skip::Cursor => {
                // Steps are rounded from the top of the page, so that errors do not add up.
                let units = |rows: u32| (f64::from(rows) * self.units_per_row).round() as u64;
                let step = units(self.skipped + rows) - units(self.skipped);
                self.skipped += rows;
                write!(out, "\x1b*p+{step}Y")?;
                self.seed = None;
            }
            Skip::Offset => {
                write!(out, "\x1b*b{rows}Y")?;
                self.seed = None;
            }
            Skip::OffsetAndClear => {
                write!(out, "\x1b*b{rows}Y")?;
                self.seed = Some(Vec::new());
            }
        }
        Ok(())
    }
}

/// Codes a row as changes to the row before. Bytes that `seed` lacks count as 0.
fn encode_delta(row: &[u8], seed: &[u8]) -> Vec<u8> {
    const MAX_CHANGE: usize = 8;
    const LONG_OFFSET: usize = 31;
    let differs = |index: usize| match row.get(index) {
        Some(byte) => *byte != seed.get(index).copied().unwrap_or(0),
        None => false,
    };
    let mut out = Vec::new();
    let (mut index, mut done) = (0, 0);
    while index < row.len() {
        if !differs(index) {
            index += 1;
            continue;
        }
        let count = (1..MAX_CHANGE)
            .take_while(|more| differs(index + more))
            .count()
            + 1;
        let mut offset = index - done;
        out.push(((count - 1) << 5 | offset.min(LONG_OFFSET)) as u8);
        if offset >= LONG_OFFSET {
            offset -= LONG_OFFSET;
            while offset >= 255 {
                out.push(255);
                offset -= 255;
            }
            out.push(offset as u8);
        }
        out.extend_from_slice(&row[index..index + count]);
        index += count;
        done = index;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::tests::half_black;
    use crate::{OutputFormat, WriterOptions, create_writer};

    fn write(options: &str) -> Vec<u8> {
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::parse(options).expect("valid options");
        let mut writer = create_writer(OutputFormat::Pcl, options, sink).expect("writer");
        for _ in 0..2 {
            writer.add_page(&half_black(612.0, 792.0)).expect("page");
        }
        writer.finish().expect("end");
        buffer.take()
    }

    fn apply_delta(mut data: &[u8], seed: &[u8]) -> Vec<u8> {
        let mut row = seed.to_vec();
        let mut at = 0;
        while let [command, rest @ ..] = data {
            data = rest;
            at += usize::from(command & 31);
            if command & 31 == 31 {
                loop {
                    let more = data[0];
                    data = &data[1..];
                    at += usize::from(more);
                    if more < 255 {
                        break;
                    }
                }
            }
            let count = usize::from(command >> 5) + 1;
            row[at..at + count].copy_from_slice(&data[..count]);
            data = &data[count..];
            at += count;
        }
        row
    }

    #[test]
    fn deltas_rebuild_the_row() {
        let seed: Vec<u8> = (0..2000_u32).map(|i| (i / 7) as u8).collect();
        for changes in [vec![], vec![0], vec![31, 32, 33], vec![317, 1999]] {
            let mut row = seed.clone();
            for change in &changes {
                row[*change] ^= 0x55;
            }
            assert_eq!(apply_delta(&encode_delta(&row, &seed), &seed), row);
        }
        let all: Vec<u8> = seed.iter().map(|byte| !byte).collect();
        assert_eq!(apply_delta(&encode_delta(&all, &seed), &seed), all);
        assert_eq!(encode_delta(&seed, &seed), b"");
    }

    #[test]
    fn jobs_set_up_the_printer_once() {
        let file = write("preset=ljet4,duplex=long,copies=2");
        let count = |part: &[u8]| file.windows(part.len()).filter(|w| *w == part).count();
        assert!(file.starts_with(EXIT_LANGUAGE) && file.ends_with(EXIT_LANGUAGE));
        assert_eq!(count(b"\x1b&l1S\x1b&l2X"), 1);
        assert_eq!(count(b"\x1b&l2a0o0e0L"), 1);
        assert_eq!(count(b"\x1b*t600R"), 2);
        assert_eq!(count(b"\x1b*rC\x0c"), 2);
        // Rows after the first repeat it.
        assert!(count(b"\x1b*b0W") > 10_000);
    }

    #[test]
    fn color_pages_say_so() {
        let file = write("colorspace=rgb,resolution=75");
        let part = b"\x1b*v6W\x00\x03\x00\x08\x08\x08";
        assert!(file.windows(part.len()).any(|w| w == part));
    }

    #[test]
    fn abilities_limit_the_options() {
        for (options, fits) in [
            ("preset=lj,duplex=long", false),
            ("resolution=99", false),
            ("preset=lj3,mode3=no", true),
        ] {
            let options = WriterOptions::parse(options).expect("valid syntax");
            let (sink, _) = Sink::memory();
            let result = create_writer(OutputFormat::Pcl, options, sink)
                .and_then(|mut writer| writer.add_page(&half_black(612.0, 792.0)));
            assert_eq!(result.is_ok(), fits);
        }
    }
}
