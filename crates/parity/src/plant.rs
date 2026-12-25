//! Checks the comparison itself: 50 planted errors must all be found.
//!
//! The reference results are drawn here, so the check needs no other program and runs before
//! every comparison.

use crate::compare::{Rule, compare};

const WIDTH: usize = 184;
const HEIGHT: usize = 112;
const BLACK: [u8; 3] = [0, 0, 0];
const BLUE: [u8; 3] = [0, 0, 200];
/// Side of the picture on the test page, in pixels.
const PICTURE_SIZE: u8 = 24;
const GLYPH_WIDTH: usize = 5;

#[derive(Debug, Clone, PartialEq)]
enum Item {
    Text {
        text: &'static str,
        x: usize,
        y: usize,
        /// Pixels for each dot of a letter.
        scale: usize,
        color: [u8; 3],
    },
    Box {
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        color: [u8; 3],
    },
    Picture {
        x: usize,
        y: usize,
    },
}

/// One planted error, applied to the item with the given index.
#[derive(Debug, Clone, Copy)]
enum Error {
    Retype(usize, &'static str),
    Move(usize, isize, isize),
    Recolor(usize, [u8; 3]),
    Remove(usize),
}

const TITLE: usize = 0;
const LINE_1: usize = 1;
const LINE_2: usize = 2;
const LINE_3: usize = 3;
const BLUE_LINE: usize = 4;
const RULE_LINE: usize = 5;
const RED_BOX: usize = 6;
const PALE_BOX: usize = 7;
const PICTURE: usize = 8;

fn page() -> Vec<Item> {
    let text = |text, y, scale, color| Item::Text {
        text,
        x: 8,
        y,
        scale,
        color,
    };
    let block = |x, y, width, height, color| Item::Box {
        x,
        y,
        width,
        height,
        color,
    };
    vec![
        text("THE LAST TALE", 6, 2, BLACK),
        text("IT IS ON, THE HILL.", 28, 1, BLACK),
        text("SEA, SALT, TEA, LEAN TOAST.", 38, 1, BLACK),
        text("SHE HAS NO TIN, HE SAITH.", 48, 1, BLACK),
        text("NOTES ALONE LAST.", 58, 1, BLUE),
        block(8, 70, 160, 1, BLACK),
        block(8, 78, 40, 20, [200, 30, 30]),
        block(100, 78, 40, 20, [235; 3]),
        Item::Picture { x: 60, y: 78 },
    ]
}

const PAGE_ERRORS: [(&str, Error); 32] = [
    (
        "comma missing",
        Error::Retype(LINE_1, "IT IS ON  THE HILL."),
    ),
    (
        "period missing",
        Error::Retype(LINE_1, "IT IS ON, THE HILL "),
    ),
    (
        "first comma of a list missing",
        Error::Retype(LINE_2, "SEA  SALT, TEA, LEAN TOAST."),
    ),
    (
        "last comma of a list missing",
        Error::Retype(LINE_2, "SEA, SALT, TEA  LEAN TOAST."),
    ),
    (
        "comma dropped and the line closed up",
        Error::Retype(LINE_3, "SHE HAS NO TIN HE SAITH."),
    ),
    (
        "large letter missing",
        Error::Retype(TITLE, "TH  LAST TALE"),
    ),
    (
        "last large letter missing",
        Error::Retype(TITLE, "THE LAST TAL "),
    ),
    (
        "first small letter missing",
        Error::Retype(LINE_1, " T IS ON, THE HILL."),
    ),
    (
        "small letter missing in a word",
        Error::Retype(LINE_2, "SEA, SA T, TEA, LEAN TOAST."),
    ),
    (
        "last small letter missing",
        Error::Retype(LINE_3, "SHE HAS NO TIN, HE SAIT ."),
    ),
    ("A drawn as H", Error::Retype(TITLE, "THE LHST TALE")),
    ("E drawn as L", Error::Retype(TITLE, "THL LAST TALE")),
    ("T drawn as I", Error::Retype(TITLE, "IHE LAST TALE")),
    ("S drawn as O", Error::Retype(TITLE, "THE LAOT TALE")),
    (
        "extra letter",
        Error::Retype(LINE_1, "IT IS ON, THE HILLS."),
    ),
    ("large words swapped", Error::Retype(TITLE, "THE TALE LAST")),
    (
        "small words swapped",
        Error::Retype(LINE_3, "SHE HAS NO TIN, SAITH HE."),
    ),
    (
        "word missing",
        Error::Retype(LINE_3, "SHE HAS    TIN, HE SAITH."),
    ),
    ("line missing", Error::Remove(LINE_2)),
    ("line two pixels low", Error::Move(LINE_1, 0, 2)),
    ("line two pixels high", Error::Move(LINE_2, 0, -2)),
    ("line two pixels right", Error::Move(LINE_3, 2, 0)),
    ("title three pixels left", Error::Move(TITLE, -3, 0)),
    ("line in the wrong color", Error::Recolor(BLUE_LINE, BLACK)),
    (
        "title in the wrong color",
        Error::Recolor(TITLE, [200, 0, 0]),
    ),
    (
        "box in the wrong color",
        Error::Recolor(RED_BOX, [30, 30, 200]),
    ),
    (
        "box slightly too light",
        Error::Recolor(RED_BOX, [200, 48, 30]),
    ),
    ("pale box missing", Error::Remove(PALE_BOX)),
    ("ruled line missing", Error::Remove(RULE_LINE)),
    ("picture dropped", Error::Remove(PICTURE)),
    ("picture three pixels right", Error::Move(PICTURE, 3, 0)),
    ("box two pixels low", Error::Move(RED_BOX, 0, 2)),
];

const TEXT: &str = "The caf\u{e9} opened at 9:45, not 9:54.\n\
    \"We re\u{fb01}lled every table,\" said Ann\u{2014}twice.\n\
    \n\
    First column, line one.\n\
    First column, line two.\n\
    Second column, line one.\n\
    \u{c}Page two starts here.\n\
    \u{5e9}\u{5dc}\u{5d5}\u{5dd} means peace.\n";

/// What to replace in [`TEXT`], once, and with what.
const TEXT_ERRORS: [(&str, &str, &str); 16] = [
    ("comma missing in text", "9:45, not", "9:45 not"),
    ("period missing in text", "twice.", "twice"),
    ("letter missing in text", "opened", "opned"),
    ("wrong letter in text", "every", "evcry"),
    ("capital lost", "First", "first"),
    ("accent lost", "caf\u{e9}", "cafe"),
    ("digits swapped", "9:45", "9:54"),
    ("ligature split", "\u{fb01}", "fi"),
    ("dash replaced", "\u{2014}", "-"),
    ("space missing between words", "two starts", "twostarts"),
    ("words swapped", "said Ann", "Ann said"),
    (
        "lines swapped",
        "line one.\nFirst column, line two.",
        "line two.\nFirst column, line one.",
    ),
    ("line dropped", "First column, line two.\n", ""),
    (
        "line repeated",
        "Second column, line one.\n",
        "Second column, line one.\nSecond column, line one.\n",
    ),
    (
        "page break moved",
        "\u{c}Page two starts here.\n",
        "Page two starts here.\n\u{c}",
    ),
    (
        "right-to-left word reversed",
        "\u{5e9}\u{5dc}\u{5d5}\u{5dd}",
        "\u{5dd}\u{5d5}\u{5dc}\u{5e9}",
    ),
];

const BOXES: &str = "<page><char bbox=\"10 20 18.5 32\" c=\"A\"/></page>";

/// What to replace in [`BOXES`], and with what.
const BOX_ERRORS: [(&str, &str, &str); 2] = [
    ("text box one point right", "10 20 18.5", "11 20 19.5"),
    ("letter wrong inside its box", "c=\"A\"", "c=\"B\""),
];

/// Plants every error and returns how many there are.
///
/// # Errors
///
/// Names the errors that the comparison did not find.
pub(crate) fn self_test() -> Result<usize, String> {
    let reference = draw(&page());
    let pages = PAGE_ERRORS.iter().map(|(name, error)| {
        let mut items = page();
        plant(&mut items, *error);
        (*name, compare(Rule::Raster, &draw(&items), &reference))
    });
    let replace = |reference: &'static str| {
        move |(name, from, to): &(&'static str, &str, &str)| {
            let damaged = reference.replacen(from, to, 1);
            (
                *name,
                compare(Rule::Text, damaged.as_bytes(), reference.as_bytes()),
            )
        }
    };
    let results: Vec<_> = pages
        .chain(TEXT_ERRORS.iter().map(replace(TEXT)))
        .chain(BOX_ERRORS.iter().map(replace(BOXES)))
        .collect();
    let missed: Vec<&str> = results
        .iter()
        .filter(|(_, result)| result.is_ok())
        .map(|(name, _)| *name)
        .collect();
    if missed.is_empty() {
        Ok(results.len())
    } else {
        Err(format!(
            "the comparison missed planted errors: {}",
            missed.join("; ")
        ))
    }
}

fn plant(items: &mut Vec<Item>, error: Error) {
    match error {
        Error::Remove(index) => {
            items.remove(index);
        }
        Error::Retype(index, new) => {
            if let Item::Text { text, .. } = &mut items[index] {
                *text = new;
            }
        }
        Error::Move(index, dx, dy) => match &mut items[index] {
            Item::Text { x, y, .. } | Item::Box { x, y, .. } | Item::Picture { x, y } => {
                *x = x.saturating_add_signed(dx);
                *y = y.saturating_add_signed(dy);
            }
        },
        Error::Recolor(index, new) => {
            if let Item::Text { color, .. } | Item::Box { color, .. } = &mut items[index] {
                *color = new;
            }
        }
    }
}

/// Draws the items on white and returns a PPM file.
fn draw(items: &[Item]) -> Vec<u8> {
    let mut pixels = vec![[255_u8; 3]; WIDTH * HEIGHT];
    let mut fill = |x: usize, y: usize, width: usize, height: usize, color: [u8; 3]| {
        for row in y..(y + height).min(HEIGHT) {
            for column in x..(x + width).min(WIDTH) {
                pixels[row * WIDTH + column] = color;
            }
        }
    };
    for item in items {
        match *item {
            Item::Text {
                text,
                x,
                y,
                scale,
                color,
            } => {
                for (index, ch) in text.chars().enumerate() {
                    let left = x + index * (GLYPH_WIDTH + 1) * scale;
                    for (row, bits) in glyph(ch).into_iter().enumerate() {
                        for column in 0..GLYPH_WIDTH {
                            if (bits >> (GLYPH_WIDTH - 1 - column)) & 1 == 1 {
                                let (x, y) = (left + column * scale, y + row * scale);
                                fill(x, y, scale, scale, color);
                            }
                        }
                    }
                }
            }
            Item::Box {
                x,
                y,
                width,
                height,
                color,
            } => fill(x, y, width, height, color),
            Item::Picture { x, y } => {
                for row in 0..PICTURE_SIZE {
                    for column in 0..PICTURE_SIZE {
                        let (x, y) = (x + usize::from(column), y + usize::from(row));
                        fill(x, y, 1, 1, [column * 10, row * 10, 128]);
                    }
                }
            }
        }
    }
    let mut file = format!("P6\n{WIDTH} {HEIGHT}\n255\n").into_bytes();
    file.extend(pixels.as_flattened());
    file
}

/// The rows of a letter, 5 dots wide; the highest of the 5 bits is on the left.
fn glyph(ch: char) -> [u8; 7] {
    match ch {
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'I' => [14, 4, 4, 4, 4, 4, 14],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'N' => [17, 25, 21, 19, 17, 17, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        ',' => [0, 0, 0, 0, 6, 6, 12],
        '.' => [0, 0, 0, 0, 0, 12, 12],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_planted_error_is_found() {
        assert_eq!(self_test(), Ok(50));
    }

    #[test]
    fn every_text_error_changes_the_text() {
        for (name, from, _) in TEXT_ERRORS {
            assert!(TEXT.contains(from), "{name}");
        }
        for (name, from, _) in BOX_ERRORS {
            assert!(BOXES.contains(from), "{name}");
        }
    }

    #[test]
    fn a_shift_of_one_pixel_and_a_slight_tint_pass() {
        let reference = draw(&page());
        for error in [
            Error::Move(LINE_1, 1, 0),
            Error::Move(TITLE, 1, 1),
            Error::Recolor(RED_BOX, [200, 40, 30]),
        ] {
            let mut items = page();
            plant(&mut items, error);
            assert_eq!(compare(Rule::Raster, &draw(&items), &reference), Ok(()));
        }
    }
}
