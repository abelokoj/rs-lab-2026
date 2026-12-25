//! Decides whether two results are the same, under the thresholds in section 3 of the plan.

use std::fmt;
use std::str::FromStr;

use crate::objects;
use crate::pnm::{Image, Pages};

/// Default resolution (in DPI) for visual page comparisons.
///
/// At 72 dpi (~1 px per glyph stroke), a 4-pixel cluster rule cannot always distinguish narrow
/// glyph pairs such as `T` vs `I` or `E` vs `S`. Comparing at 150 dpi (or pairing raster checks
/// with text extraction) closes that gap.
pub(crate) const DEFAULT_COMPARE_DPI: u32 = 150;

/// Largest difference of one sample, out of 255, that does not matter.
const SAMPLE_TOLERANCE: u8 = 16;
/// Number of touching pixels from which a difference matters.
const GROUP_SIZE: usize = 4;
/// How far around a pixel two images must agree, once shifted, for the pixel to be excused.
const SHIFT_REACH: usize = 2;
/// Largest distance between two positions of a text box, in points.
const BOX_TOLERANCE: f64 = 0.5;

/// Whether a pixel whose 5x5 neighborhood matches after a 1-pixel shift is excused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShiftAllowance {
    /// Excuse pixels matching under a single 1-pixel shift in their 5x5 neighborhood.
    OnePixel,
    /// Require pixels to match in place without shift excusal (used for strict low-DPI checks).
    Exact,
}

/// Configurable thresholds for raster page comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RasterOptions {
    /// Largest per-channel sample difference excused out of 255.
    pub(crate) sample_tolerance: u8,
    /// Minimum connected differing pixel cluster size that triggers a difference.
    pub(crate) group_size: usize,
    /// Single-pixel shift excusal policy.
    pub(crate) shift_allowance: ShiftAllowance,
}

impl Default for RasterOptions {
    fn default() -> Self {
        Self {
            sample_tolerance: SAMPLE_TOLERANCE,
            group_size: GROUP_SIZE,
            shift_allowance: ShiftAllowance::OnePixel,
        }
    }
}

impl RasterOptions {
    /// Returns options tuned for `dpi`.
    ///
    /// Below [`DEFAULT_COMPARE_DPI`] (150 dpi), glyphs can be 1 pixel per dot so disconnected
    /// stroke differences (such as `T` vs `I` and `E` vs `S`) have clusters smaller than 4 pixels;
    /// strict mode (`group_size = 1`, [`ShiftAllowance::Exact`]) catches them without relying on
    /// higher DPI. At 150 dpi and above, the standard thresholds apply.
    #[must_use]
    pub(crate) fn strict_for_dpi(dpi: u32) -> Self {
        if dpi < DEFAULT_COMPARE_DPI {
            Self {
                sample_tolerance: SAMPLE_TOLERANCE,
                group_size: 1,
                shift_allowance: ShiftAllowance::Exact,
            }
        } else {
            Self::default()
        }
    }
}

/// Difference reported by paired raster + text verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairedDifference {
    /// The rendered images differ.
    Raster(Difference),
    /// The rendered images passed tolerance, but extracted text differs.
    Text(Difference),
}

/// What kind of result a case produces, which decides how it is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// PBM, PGM, PPM, or PAM pages.
    Raster,
    /// Text, or structured text as XML or JSON.
    Text,
    /// A list of PDF objects, one on each line.
    Pdf,
    /// Only whether the command succeeded.
    Outcome,
}

impl FromStr for Rule {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "raster" => Ok(Self::Raster),
            "text" => Ok(Self::Text),
            "pdf" => Ok(Self::Pdf),
            "outcome" => Ok(Self::Outcome),
            _ => Err(format!("unknown rule '{text}'")),
        }
    }
}

/// What a person, or the thresholds, decided about a difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Same,
    Better,
    Equal,
    Worse,
}

impl FromStr for Verdict {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "same" => Ok(Self::Same),
            "better" => Ok(Self::Better),
            "equal" => Ok(Self::Equal),
            "worse" => Ok(Self::Worse),
            _ => Err(format!("unknown verdict '{text}'")),
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Same => "same",
            Self::Better => "better",
            Self::Equal => "equal",
            Self::Worse => "worse",
        })
    }
}

/// Where two results differ first, and by how much.
///
/// For text, `x` is the column, `y` the line, and `pixels` the number of characters. For PDF
/// objects, `x` is the object number and `pixels` the number of objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Difference {
    /// Counted from 1; 0 when the difference is not on a page.
    pub(crate) page: u32,
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) pixels: u32,
    /// Largest difference of one sample.
    pub(crate) max: u8,
}

/// Compares our result with the oracle's.
///
/// # Errors
///
/// Returns the first difference that matters.
pub(crate) fn compare(rule: Rule, ours: &[u8], oracle: &[u8]) -> Result<(), Difference> {
    if ours == oracle {
        return Ok(());
    }
    match rule {
        Rule::Raster => compare_pages(ours, oracle, RasterOptions::default()),
        Rule::Text => compare_text(ours, oracle),
        Rule::Pdf => objects::compare(ours, oracle),
        Rule::Outcome => Err(Difference::default()),
    }
}

/// Compares rendered pages using explicit [`RasterOptions`].
///
/// # Errors
///
/// Returns the first difference exceeding `options`.
pub(crate) fn compare_raster_with(
    ours: &[u8],
    oracle: &[u8],
    options: RasterOptions,
) -> Result<(), Difference> {
    if ours == oracle {
        return Ok(());
    }
    compare_pages(ours, oracle, options)
}

/// Verifies both rendered images and paired extracted text so low-DPI glyph confusions
/// (such as `T` vs `I` or `E` vs `S` at 72 dpi) cannot pass unnoticed.
///
/// # Errors
///
/// Returns [`PairedDifference::Raster`] if pixels differ, or [`PairedDifference::Text`] if
/// extracted text differs.
pub(crate) fn compare_paired(
    ours_raster: &[u8],
    oracle_raster: &[u8],
    ours_text: &[u8],
    oracle_text: &[u8],
    options: RasterOptions,
) -> Result<(), PairedDifference> {
    compare_raster_with(ours_raster, oracle_raster, options).map_err(PairedDifference::Raster)?;
    compare(Rule::Text, ours_text, oracle_text).map_err(PairedDifference::Text)
}

fn compare_pages(ours: &[u8], oracle: &[u8], options: RasterOptions) -> Result<(), Difference> {
    let (mut ours, mut oracle) = (Pages::new(ours), Pages::new(oracle));
    for page in 1.. {
        match (ours.next(), oracle.next()) {
            (None, None) => break,
            (Some(Ok(ours)), Some(Ok(oracle))) => compare_page(page, &ours, &oracle, options)?,
            // One page is missing or cannot be read, so all of the other one differs.
            (ours, oracle) => {
                let area = [ours, oracle]
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|image| area(&image))
                    .max();
                return Err(Difference {
                    page,
                    pixels: area.unwrap_or(0),
                    max: 255,
                    ..Difference::default()
                });
            }
        }
    }
    Ok(())
}

fn area(image: &Image) -> u32 {
    image.width.saturating_mul(image.height)
}

fn compare_page(
    page: u32,
    ours: &Image,
    oracle: &Image,
    options: RasterOptions,
) -> Result<(), Difference> {
    if (ours.width, ours.height, ours.channels) != (oracle.width, oracle.height, oracle.channels) {
        return Err(Difference {
            page,
            x: ours.width.min(oracle.width),
            y: ours.height.min(oracle.height),
            pixels: area(ours).abs_diff(area(oracle)),
            max: 255,
        });
    }
    let (ours, oracle) = (Grid::new(ours), Grid::new(oracle));
    let mut differs = vec![false; ours.width * ours.height];
    for y in 0..ours.height {
        if ours.row(y) == oracle.row(y) {
            continue;
        }
        for x in 0..ours.width {
            let (a, b) = (ours.pixel(x, y), oracle.pixel(x, y));
            let shifted = options.shift_allowance == ShiftAllowance::OnePixel
                && is_shifted(&ours, &oracle, x, y, options.sample_tolerance);
            differs[y * ours.width + x] = distance(a, b) > options.sample_tolerance && !shifted;
        }
    }
    largest_group(&mut differs, &ours, &oracle, options.group_size.max(1)).map_or(Ok(()), |group| {
        Err(Difference {
            page,
            x: to_u32(group.x),
            y: to_u32(group.y),
            pixels: to_u32(group.size),
            max: group.max,
        })
    })
}

fn to_u32(number: usize) -> u32 {
    u32::try_from(number).unwrap_or(u32::MAX)
}

/// Largest difference between two samples of the same channel.
fn distance(a: &[u8], b: &[u8]) -> u8 {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0)
}

/// An image with its dimensions as `usize`, for indexing.
struct Grid<'a> {
    width: usize,
    height: usize,
    channels: usize,
    samples: &'a [u8],
}

impl<'a> Grid<'a> {
    fn new(image: &'a Image) -> Self {
        Self {
            width: image.width as usize,
            height: image.height as usize,
            channels: image.channels,
            samples: &image.samples,
        }
    }

    fn row(&self, y: usize) -> &'a [u8] {
        let stride = self.width * self.channels;
        &self.samples[y * stride..(y + 1) * stride]
    }

    fn pixel(&self, x: usize, y: usize) -> &'a [u8] {
        let start = (y * self.width + x) * self.channels;
        &self.samples[start..start + self.channels]
    }

    /// The pixel `dx` and `dy` away from (x, y), if it is inside the image.
    fn offset(&self, x: usize, y: usize, (dx, dy): (isize, isize)) -> Option<&'a [u8]> {
        let x = x.checked_add_signed(dx).filter(|x| *x < self.width)?;
        let y = y.checked_add_signed(dy).filter(|y| *y < self.height)?;
        Some(self.pixel(x, y))
    }
}

/// Whether everything around (x, y) is the same after one shift by a single pixel.
///
/// Finding each color somewhere next door is not enough: the strokes of small letters are so close
/// together that a T could pass for an I.
fn is_shifted(
    ours: &Grid<'_>,
    oracle: &Grid<'_>,
    x: usize,
    y: usize,
    sample_tolerance: u8,
) -> bool {
    let shifts = (-1..=1).flat_map(|dy| (-1..=1).map(move |dx| (dx, dy)));
    shifts.filter(|shift| *shift != (0, 0)).any(|shift| {
        oracle.offset(x, y, shift).is_some()
            && (y.saturating_sub(SHIFT_REACH)..ours.height.min(y + SHIFT_REACH + 1)).all(|row| {
                (x.saturating_sub(SHIFT_REACH)..ours.width.min(x + SHIFT_REACH + 1)).all(|column| {
                    oracle.offset(column, row, shift).is_none_or(|moved| {
                        distance(ours.pixel(column, row), moved) <= sample_tolerance
                    })
                })
            })
    })
}

struct Group {
    /// The first pixel, reading row by row.
    x: usize,
    y: usize,
    size: usize,
    max: u8,
}

/// Finds the largest group of touching pixels, corners included, and clears `differs`.
fn largest_group(
    differs: &mut [bool],
    ours: &Grid<'_>,
    oracle: &Grid<'_>,
    min_group_size: usize,
) -> Option<Group> {
    let (width, height) = (ours.width, ours.height);
    let mut largest: Option<Group> = None;
    let mut waiting = Vec::new();
    for start in 0..differs.len() {
        if !std::mem::take(&mut differs[start]) {
            continue;
        }
        let (mut size, mut max) = (0, 0);
        waiting.push(start);
        while let Some(at) = waiting.pop() {
            let (x, y) = (at % width, at / width);
            size += 1;
            max = max.max(distance(ours.pixel(x, y), oracle.pixel(x, y)));
            for row in y.saturating_sub(1)..height.min(y + 2) {
                for column in x.saturating_sub(1)..width.min(x + 2) {
                    let next = row * width + column;
                    if std::mem::take(&mut differs[next]) {
                        waiting.push(next);
                    }
                }
            }
        }
        if size >= min_group_size && largest.as_ref().is_none_or(|group| size > group.size) {
            largest = Some(Group {
                x: start % width,
                y: start / width,
                size,
                max,
            });
        }
    }
    largest
}

/// One character and where it was.
#[derive(Debug, Clone, Copy)]
struct Cell {
    ch: char,
    page: u32,
    line: u32,
    column: u32,
}

/// Splits text into characters, with each run of white space as one space.
///
/// Page breaks (form feeds) stay, except at the end.
fn cells(bytes: &[u8]) -> Vec<Cell> {
    let mut cells: Vec<Cell> = Vec::new();
    let (mut page, mut line, mut column) = (1, 0, 0);
    let mut after_space = false;
    for ch in String::from_utf8_lossy(bytes).chars() {
        let cell = Cell {
            ch,
            page,
            line,
            column,
        };
        match ch {
            '\u{c}' => {
                cells.push(cell);
                (page, line, column) = (page + 1, 0, 0);
                after_space = false;
            }
            '\n' => {
                (line, column) = (line + 1, 0);
                after_space = true;
            }
            _ if ch.is_whitespace() => {
                column += 1;
                after_space = true;
            }
            _ => {
                if after_space && cells.last().is_some_and(|last| last.ch != '\u{c}') {
                    cells.push(Cell { ch: ' ', ..cell });
                }
                cells.push(cell);
                column += 1;
                after_space = false;
            }
        }
    }
    while cells.last().is_some_and(|last| last.ch == '\u{c}') {
        cells.pop();
    }
    cells
}

fn compare_text(ours: &[u8], oracle: &[u8]) -> Result<(), Difference> {
    let (ours, our_numbers) = split_boxes(cells(ours));
    let (oracle, oracle_numbers) = split_boxes(cells(oracle));
    let alike = |(a, b): &(&Cell, &Cell)| a.ch == b.ch;
    let same = ours.iter().zip(&oracle).take_while(alike).count();
    let longest = ours.len().max(oracle.len());
    if let Some(at) = oracle.get(same).or_else(|| ours.get(same)) {
        let tail = ours[same..]
            .iter()
            .rev()
            .zip(oracle[same..].iter().rev())
            .take_while(alike)
            .count();
        return Err(Difference {
            page: at.page,
            x: at.column,
            y: at.line,
            pixels: to_u32(longest - same - tail),
            max: 0,
        });
    }
    for ((a, _), (b, at)) in our_numbers.iter().zip(&oracle_numbers) {
        if (a - b).abs() > BOX_TOLERANCE {
            return Err(Difference {
                page: at.page,
                x: at.column,
                y: at.line,
                pixels: 1,
                max: 0,
            });
        }
    }
    Ok(())
}

/// Attribute and key names that hold positions on the page.
const BOX_NAMES: [&str; 8] = ["bbox", "quad", "x", "y", "w", "h", "width", "height"];

/// Stands for a position that was taken out of the text.
const POSITION: char = '\u{1}';

/// Takes the positions out of XML and JSON, so they can be compared with a tolerance.
fn split_boxes(input: Vec<Cell>) -> (Vec<Cell>, Vec<(f64, Cell)>) {
    let first = input.first().map(|cell| cell.ch);
    let mut splitter = BoxSplitter {
        input,
        at: 0,
        kept: Vec::new(),
        numbers: Vec::new(),
    };
    match first {
        Some('<') => splitter.split_xml(),
        Some('{' | '[') => splitter.split_json(),
        _ => return (splitter.input, Vec::new()),
    }
    (splitter.kept, splitter.numbers)
}

struct BoxSplitter {
    input: Vec<Cell>,
    at: usize,
    kept: Vec<Cell>,
    numbers: Vec<(f64, Cell)>,
}

impl BoxSplitter {
    fn peek(&self) -> Option<char> {
        self.input.get(self.at).map(|cell| cell.ch)
    }

    fn keep(&mut self) -> Option<char> {
        let cell = *self.input.get(self.at)?;
        self.at += 1;
        self.kept.push(cell);
        Some(cell.ch)
    }

    /// Keeps the rest of a quoted string and returns it without the closing quote.
    fn keep_string(&mut self, escape: Option<char>) -> String {
        let mut text = String::new();
        while let Some(ch) = self.keep() {
            if ch == '"' {
                break;
            }
            text.push(ch);
            if Some(ch) == escape {
                text.extend(self.keep());
            }
        }
        text
    }

    /// Moves a number to `numbers`. Keeps whatever is not a number.
    fn take_number(&mut self) {
        let rest = &self.input[self.at..];
        let length = rest
            .iter()
            .take_while(|cell| is_number_start(cell.ch) || matches!(cell.ch, 'e' | 'E'))
            .count();
        let text: String = rest[..length].iter().map(|cell| cell.ch).collect();
        if let (Ok(number), Some(cell)) = (text.parse::<f64>(), rest.first()) {
            self.numbers.push((number, *cell));
            self.kept.push(Cell {
                ch: POSITION,
                ..*cell
            });
        } else {
            self.kept.extend_from_slice(&rest[..length]);
        }
        self.at += length;
    }

    fn split_xml(&mut self) {
        let mut in_tag = false;
        while let Some(ch) = self.keep() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                '"' if in_tag => {
                    if BOX_NAMES.contains(&self.attribute_name().as_str()) {
                        while let Some(ch) = self.peek() {
                            if is_number_start(ch) {
                                self.take_number();
                            } else if self.keep() == Some('"') {
                                break;
                            }
                        }
                    } else {
                        self.keep_string(None);
                    }
                }
                _ => {}
            }
        }
    }

    /// The word before `="` at the end of what was kept.
    fn attribute_name(&self) -> String {
        let mut name: Vec<char> = self
            .kept
            .iter()
            .rev()
            .skip(2)
            .map(|cell| cell.ch)
            .take_while(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | ':'))
            .collect();
        name.reverse();
        name.into_iter().collect()
    }

    fn split_json(&mut self) {
        while let Some(ch) = self.keep() {
            if ch != '"' {
                continue;
            }
            let key = self.keep_string(Some('\\'));
            while self.peek() == Some(' ') {
                self.keep();
            }
            if self.peek() != Some(':') || !BOX_NAMES.contains(&key.as_str()) {
                continue;
            }
            self.keep();
            let mut depth = 0_u32;
            while let Some(ch) = self.peek() {
                match ch {
                    '{' | '[' => depth += 1,
                    ',' | '}' | ']' if depth == 0 => break,
                    '}' | ']' => depth -= 1,
                    _ if is_number_start(ch) => {
                        self.take_number();
                        continue;
                    }
                    _ => {}
                }
                self.keep();
            }
        }
    }
}

fn is_number_start(ch: char) -> bool {
    ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.')
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Rule>();
    assert_send_sync::<Verdict>();
    assert_send_sync::<Difference>();
    assert_send_sync::<ShiftAllowance>();
    assert_send_sync::<RasterOptions>();
    assert_send_sync::<PairedDifference>();
};

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_bitmap_letter(rows: [u8; 7], scale: usize) -> Vec<u8> {
        let width = 5 * scale + 4;
        let height = 7 * scale + 4;
        let mut file = format!("P5\n{width} {height}\n255\n").into_bytes();
        for y in 0..height {
            for x in 0..width {
                let dot = (2..2 + 7 * scale).contains(&y)
                    && (2..2 + 5 * scale).contains(&x)
                    && (rows[(y - 2) / scale] >> (4 - (x - 2) / scale)) & 1 == 1;
                file.push(if dot { 0 } else { 255 });
            }
        }
        file
    }

    #[test]
    fn low_dpi_glyph_confusions_are_caught_at_150_dpi_strict_mode_or_paired_text() {
        const LETTER_T: [u8; 7] = [31, 4, 4, 4, 4, 4, 4];
        const LETTER_I: [u8; 7] = [14, 4, 4, 4, 4, 4, 14];
        const LETTER_E: [u8; 7] = [31, 16, 16, 30, 16, 16, 31];
        const LETTER_S: [u8; 7] = [15, 16, 16, 14, 1, 1, 30];

        // At 1 px per dot (~72 dpi), disconnected 1-2 px differences slip under the 4-px cluster
        // threshold of standard mode, but strict_for_dpi(72) and paired text both catch them.
        let t_1x = draw_bitmap_letter(LETTER_T, 1);
        let i_1x = draw_bitmap_letter(LETTER_I, 1);
        let e_1x = draw_bitmap_letter(LETTER_E, 1);
        let s_1x = draw_bitmap_letter(LETTER_S, 1);

        let strict_72 = RasterOptions::strict_for_dpi(72);
        assert!(compare_raster_with(&t_1x, &i_1x, strict_72).is_err());
        assert!(compare_raster_with(&e_1x, &s_1x, strict_72).is_err());

        // Paired raster + text catches T vs I and E vs S even under standard raster options.
        let paired_ti = compare_paired(&t_1x, &i_1x, b"T", b"I", RasterOptions::default());
        assert!(matches!(paired_ti, Err(PairedDifference::Text(_))));
        let paired_es = compare_paired(&e_1x, &s_1x, b"E", b"S", RasterOptions::default());
        assert!(matches!(paired_es, Err(PairedDifference::Text(_))));

        // At 2 px per dot (~150 dpi), standard mode itself catches both pairs directly.
        let t_2x = draw_bitmap_letter(LETTER_T, 2);
        let i_2x = draw_bitmap_letter(LETTER_I, 2);
        let e_2x = draw_bitmap_letter(LETTER_E, 2);
        let s_2x = draw_bitmap_letter(LETTER_S, 2);
        assert!(compare_raster_with(&t_2x, &i_2x, RasterOptions::default()).is_err());
        assert!(compare_raster_with(&e_2x, &s_2x, RasterOptions::default()).is_err());
        assert!(compare_paired(&t_2x, &t_2x, b"T", b"T", RasterOptions::default()).is_ok());
    }

    #[test]
    fn an_edge_pixel_that_is_slightly_lighter_is_the_same() {
        let a = b"P5\n2 1\n255\n\x10\x20";
        let b = b"P5\n2 1\n255\n\x10\x2a";
        assert!(compare(Rule::Raster, a, b).is_ok());
    }

    #[test]
    fn a_missing_mark_is_a_difference_and_reports_where() {
        let a = b"P5\n8 1\n255\n\xff\xff\xff\xff\xff\xff\xff\xff";
        let b = b"P5\n8 1\n255\n\xff\xff\x00\x00\x00\x00\xff\xff";
        let err = compare(Rule::Raster, a, b).unwrap_err();
        assert_eq!((err.x, err.y, err.pixels, err.max), (2, 0, 4, 255));
        // An extra mark is as bad as a missing one.
        assert!(compare(Rule::Raster, b, a).is_err());
    }

    #[test]
    fn a_mark_shifted_by_one_pixel_is_the_same_but_not_by_three() {
        let a = b"P5\n10 1\n255\n\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff";
        let b = b"P5\n10 1\n255\n\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff";
        assert!(compare(Rule::Raster, a, b).is_ok());
        let far = b"P5\n10 2\n255\n\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff\xff\xff";
        let moved = b"P5\n10 2\n255\n\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x00\x00\x00\x00";
        assert!(compare(Rule::Raster, far, moved).is_err());
    }

    #[test]
    fn a_letter_whose_strokes_are_only_nearby_is_a_difference() {
        // T and I, drawn with dots of 2 by 2 pixels.
        let draw = |rows: [u8; 7]| {
            let mut file = b"P5\n14 18\n255\n".to_vec();
            for y in 0..18_usize {
                for x in 0..14_usize {
                    let dot = (2..16).contains(&y)
                        && (2..12).contains(&x)
                        && (rows[(y - 2) / 2] >> (4 - (x - 2) / 2)) & 1 == 1;
                    file.push(if dot { 0 } else { 255 });
                }
            }
            file
        };
        let t = draw([31, 4, 4, 4, 4, 4, 4]);
        let i = draw([14, 4, 4, 4, 4, 4, 14]);
        assert!(compare(Rule::Raster, &t, &t).is_ok());
        assert!(compare(Rule::Raster, &t, &i).is_err());
        assert!(compare(Rule::Raster, &i, &t).is_err());
    }

    #[test]
    fn missing_pages_and_other_sizes_differ() {
        let one = b"P5 1 1 255\n\x20";
        let two = b"P5 1 1 255\n\x20P5 1 1 255\n\x20";
        assert_eq!(compare(Rule::Raster, one, two).unwrap_err().page, 2);
        assert!(compare(Rule::Raster, b"", one).is_err());
        assert!(compare(Rule::Raster, b"P5 2 1 255\n\x20\x20", one).is_err());
        assert!(compare(Rule::Raster, b"not an image", one).is_err());
    }

    #[test]
    fn text_ignores_runs_of_spaces_but_not_word_order() {
        assert!(compare(Rule::Text, b"a  b\n", b"a b").is_ok());
        assert!(compare(Rule::Text, b"b a", b"a b").is_err());
    }

    #[test]
    fn text_differences_report_page_line_and_column() {
        let err = compare(Rule::Text, b"a\x0cb\ncxd\n", b"a\x0cb\nced\n").unwrap_err();
        assert_eq!((err.page, err.y, err.x, err.pixels), (2, 1, 1, 1));
    }

    #[test]
    fn boxes_may_move_half_a_point_but_text_may_not_change() {
        let xml = |x: &str, text: &str| format!("<char bbox=\"{x} 2 3 4\" c=\"{text}\"/>");
        let same = |a: String, b: String| compare(Rule::Text, a.as_bytes(), b.as_bytes()).is_ok();
        assert!(same(xml("1.0", "5"), xml("1.4", "5")));
        assert!(!same(xml("1.0", "5"), xml("1.6", "5")));
        assert!(!same(xml("1.0", "5.1"), xml("1.0", "5.2")));

        let json =
            |x: &str, text: &str| format!("{{\"bbox\":{{\"x\":{x},\"y\":2}},\"text\":\"{text}\"}}");
        assert!(same(json("1", "x: 5"), json("1.3", "x: 5")));
        assert!(!same(json("1", "x: 5"), json("2", "x: 5")));
        assert!(!same(json("1", "5.1"), json("1", "5.2")));
    }
}
