//! Finds the reading order of characters whose places on the line are known.
//!
//! This is the bidirectional algorithm backward: pages show the visual order, and the levels have
//! to be guessed from the characters.

use crate::letters::{is_digit, is_rtl};

/// What a character tells about direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Left,
    Right,
    Number,
    Neutral,
}

/// Levels of the characters of one line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Levels {
    pub(crate) levels: Vec<u8>,
    /// Whether the line as a whole reads from right to left.
    pub(crate) is_rtl: bool,
}

/// Guesses the levels of characters given in visual order, from left to right.
///
/// Returns `None` when everything reads from left to right.
pub(crate) fn levels(visual: &[char]) -> Option<Levels> {
    let mut directions: Vec<Direction> = visual.iter().map(|c| direction(*c)).collect();
    let right = directions
        .iter()
        .filter(|d| **d == Direction::Right)
        .count();
    if right == 0 {
        return None;
    }
    let left = directions.iter().filter(|d| **d == Direction::Left).count();
    let is_rtl = right >= left;
    // A single separator inside a number is a part of it.
    for index in 1..directions.len().saturating_sub(1) {
        let is_separator = matches!(
            visual.get(index),
            Some('.' | ',' | ':' | '/' | '-' | '\u{66B}' | '\u{66C}')
        );
        if is_separator
            && directions.get(index - 1) == Some(&Direction::Number)
            && directions.get(index + 1) == Some(&Direction::Number)
            && let Some(place) = directions.get_mut(index)
        {
            *place = Direction::Number;
        }
    }
    let levels = if is_rtl {
        in_rtl_line(&directions)
    } else {
        in_ltr_line(&directions)
    };
    Some(Levels { levels, is_rtl })
}

fn direction(c: char) -> Direction {
    if is_digit(c) {
        Direction::Number
    } else if is_rtl(c) {
        Direction::Right
    } else if c.is_alphabetic() {
        Direction::Left
    } else {
        Direction::Neutral
    }
}

/// Numbers and left-to-right words are islands. What separates two words is part of their island,
/// and so is what separates a word from a number after it.
fn in_rtl_line(directions: &[Direction]) -> Vec<u8> {
    let around = neighbors(directions, |d| (d != Direction::Neutral).then_some(d));
    directions
        .iter()
        .zip(around)
        .map(|(direction, sides)| match (direction, sides) {
            (Direction::Left | Direction::Number, _)
            | (
                Direction::Neutral,
                (Some(Direction::Left), Some(Direction::Left | Direction::Number)),
            ) => 2,
            (Direction::Right | Direction::Neutral, _) => 1,
        })
        .collect()
}

/// Right-to-left words are islands; numbers between two of them are islands inside.
fn in_ltr_line(directions: &[Direction]) -> Vec<u8> {
    let around = neighbors(directions, |d| match d {
        Direction::Right => Some(true),
        Direction::Left => Some(false),
        Direction::Number | Direction::Neutral => None,
    });
    directions
        .iter()
        .zip(around)
        .map(|(direction, (before, after))| {
            let is_inside = before == Some(true) && after == Some(true);
            match direction {
                Direction::Right => 1,
                Direction::Number if is_inside => 2,
                Direction::Neutral if is_inside => 1,
                Direction::Left | Direction::Number | Direction::Neutral => 0,
            }
        })
        .collect()
}

/// For each place, returns what `classify` says about the closest place before it and after it
/// that it says something about.
fn neighbors<T: Copy>(
    directions: &[Direction],
    classify: impl Fn(Direction) -> Option<T>,
) -> Vec<(Option<T>, Option<T>)> {
    let mut last = None;
    let mut around: Vec<(Option<T>, Option<T>)> = directions
        .iter()
        .map(|direction| {
            let before = last;
            last = classify(*direction).or(last);
            (before, None)
        })
        .collect();
    last = None;
    for (place, direction) in around.iter_mut().zip(directions).rev() {
        place.1 = last;
        last = classify(*direction).or(last);
    }
    around
}

#[cfg(test)]
mod tests {
    use rupdf_core::text::visual_order;

    use super::*;

    /// Reads text whose characters are given from left to right.
    fn read(visual: &str) -> String {
        let chars: Vec<char> = visual.chars().collect();
        let Some(found) = levels(&chars) else {
            return visual.to_owned();
        };
        visual_order(&found.levels)
            .into_iter()
            .map(|index| chars[index])
            .collect()
    }

    #[test]
    fn left_to_right_text_needs_no_levels() {
        assert_eq!(levels(&['a', ' ', '1']), None);
    }

    #[test]
    fn right_to_left_lines_keep_numbers_and_foreign_words() {
        // Written: "\u{5D0}\u{5D1} 12.5 \u{5D2}".
        assert_eq!(
            read("\u{5D2} 12.5 \u{5D1}\u{5D0}"),
            "\u{5D0}\u{5D1} 12.5 \u{5D2}"
        );
        // Written: "\u{5D0}\u{5D1}\u{5D2}\u{5D3}\u{5D4}\u{5D5} the cat \u{5D6}".
        assert_eq!(
            read("\u{5D6} the cat \u{5D5}\u{5D4}\u{5D3}\u{5D2}\u{5D1}\u{5D0}"),
            "\u{5D0}\u{5D1}\u{5D2}\u{5D3}\u{5D4}\u{5D5} the cat \u{5D6}"
        );
    }

    #[test]
    fn left_to_right_lines_hold_right_to_left_words() {
        assert_eq!(
            read("the word \u{5D2}\u{5D1}\u{5D0} means it"),
            "the word \u{5D0}\u{5D1}\u{5D2} means it"
        );
    }
}
