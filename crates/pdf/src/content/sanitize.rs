//! Cleaning content: what has no effect goes away, and what was left open is closed.

use rupdf_core::Matrix;

use super::error::ContentError;
use super::operation::{Operation, PaintTarget, PathPainting};
use super::rewrite::{ContentFilter, FilterContext, Step};

/// A [`ContentFilter`] that cleans content without changing how it looks.
///
/// It drops unknown operators, settings that are already in force, paths and saved states that
/// draw nothing, and closing operators without an opening one. It adds the closing operators that
/// are missing. Rewriting also drops the resources that nothing uses.
///
/// See [`rewrite_pages`](super::rewrite_pages) for an example.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sanitizer {
    _private: (),
}

impl Sanitizer {
    /// Creates the filter.
    #[must_use]
    pub const fn new() -> Self {
        Self { _private: () }
    }
}

impl ContentFilter for Sanitizer {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        let has_no_effect = match operation {
            Operation::Other { .. }
            | Operation::BeginCompatibility
            | Operation::EndCompatibility => true,
            Operation::Concat(matrix) => *matrix == Matrix::IDENTITY,
            _ => context.is_uncolored() && operation.color_target().is_some(),
        };
        Ok(if has_no_effect {
            Step::Drop
        } else {
            Step::Keep
        })
    }

    fn needs_position(&self) -> bool {
        false
    }

    fn finish(
        &mut self,
        operations: Vec<Operation>,
        _context: &mut FilterContext<'_>,
    ) -> Result<Vec<Operation>, ContentError> {
        let mut cleaner = Cleaner::default();
        for operation in operations {
            cleaner.add(operation);
        }
        Ok(cleaner.finish())
    }
}

/// The settings that a clean stream does not repeat. `None` stands for an unknown value.
#[derive(Debug, Clone, Default)]
struct Settings {
    /// One entry for each operator that sets a single value.
    simple: [Option<Operation>; SIMPLE],
    fill: Color,
    stroke: Color,
}

/// The last operators that set a color.
#[derive(Debug, Clone, Default)]
struct Color {
    space: Option<Operation>,
    /// `None` after the space was set: its initial color.
    value: Option<Operation>,
}

/// Operators that set a single value.
const SIMPLE: usize = 13;
const CHAR_SPACING: usize = 7;
const WORD_SPACING: usize = 8;
const LEADING: usize = 9;

/// Returns the position in [`Settings::simple`] for an operator.
const fn simple_setting(operation: &Operation) -> Option<usize> {
    Some(match operation {
        Operation::LineWidth(_) => 0,
        Operation::LineCap(_) => 1,
        Operation::LineJoin(_) => 2,
        Operation::MiterLimit(_) => 3,
        Operation::Dash { .. } => 4,
        Operation::RenderingIntent(_) => 5,
        Operation::Flatness(_) => 6,
        Operation::CharSpacing(_) => CHAR_SPACING,
        Operation::WordSpacing(_) => WORD_SPACING,
        Operation::Leading(_) => LEADING,
        Operation::HorizontalScale(_) => 10,
        Operation::TextMode(_) => 11,
        Operation::Rise(_) => 12,
        // Fonts are left out, because loading one can fail and leave no font.
        _ => return None,
    })
}

impl Settings {
    /// Notes what an operation sets. Returns `false` if that was in force already.
    fn change(&mut self, operation: &Operation) -> bool {
        if let Some(at) = simple_setting(operation) {
            let Some(known) = self.simple.get_mut(at) else {
                return true;
            };
            if known.as_ref() == Some(operation) {
                return false;
            }
            *known = Some(operation.clone());
            return true;
        }
        if let Some(target) = operation.color_target() {
            let color = match target {
                PaintTarget::Fill => &mut self.fill,
                PaintTarget::Stroke => &mut self.stroke,
            };
            return color.change(operation);
        }
        match operation {
            // It may set anything.
            Operation::ExtGState(_) => *self = Self::default(),
            Operation::MoveTextSetLeading(_) => self.forget(LEADING),
            Operation::NextLineShowSpaced { .. } => {
                self.forget(CHAR_SPACING);
                self.forget(WORD_SPACING);
            }
            _ => {}
        }
        true
    }

    fn forget(&mut self, at: usize) {
        if let Some(known) = self.simple.get_mut(at) {
            *known = None;
        }
    }
}

impl Color {
    fn change(&mut self, operation: &Operation) -> bool {
        if matches!(operation, Operation::ColorSpace(..)) {
            if self.value.is_none() && self.space.as_ref() == Some(operation) {
                return false;
            }
            self.space = Some(operation.clone());
            self.value = None;
            return true;
        }
        if self.value.as_ref() == Some(operation) {
            return false;
        }
        if !matches!(operation, Operation::Color { .. }) {
            self.space = None;
        }
        self.value = Some(operation.clone());
        true
    }
}

/// Something that an operator opened.
#[derive(Debug)]
enum Open {
    Save {
        /// Where `q` is in the output.
        at: usize,
        outer: Box<Settings>,
        /// Whether something after `q` does more than change what `Q` restores.
        matters: bool,
    },
    Marked,
}

#[derive(Debug, Default)]
struct Cleaner {
    out: Vec<Operation>,
    settings: Settings,
    open: Vec<Open>,
    in_text: bool,
    /// Whether text was shown outside of a text object, which some readers accept.
    has_loose_text: bool,
    /// Where the current path begins in the output.
    path: Option<usize>,
    /// Whether anything else came between the operators of the current path.
    is_mixed: bool,
    clips: bool,
}

impl Cleaner {
    fn add(&mut self, operation: Operation) {
        if operation.builds_path() {
            self.path.get_or_insert(self.out.len());
            self.out.push(operation);
            return;
        }
        match operation {
            Operation::Clip(_) => {
                self.clips = true;
                self.out.push(operation);
            }
            Operation::PaintPath(painting) => self.paint_path(painting),
            _ => {
                if self.path.is_some() || self.clips {
                    self.is_mixed = true;
                }
                self.add_other(operation);
            }
        }
    }

    fn paint_path(&mut self, painting: PathPainting) {
        let start = self.path.take();
        let clips = std::mem::take(&mut self.clips);
        let is_mixed = std::mem::take(&mut self.is_mixed);
        let draws = painting != PathPainting::Discard;
        if !is_mixed && (start.is_none() || !(draws || clips)) {
            // There is no path, or it is not used. `W` may stand before or after it.
            let end = start.unwrap_or(self.out.len());
            self.out.truncate(end);
            while matches!(self.out.last(), Some(Operation::Clip(_))) {
                self.out.pop();
            }
            return;
        }
        if draws || is_mixed {
            self.matter();
        }
        self.out.push(Operation::PaintPath(painting));
    }

    /// Notes that the innermost saved state is needed.
    fn matter(&mut self) {
        let innermost = self.open.iter_mut().rev().find_map(|open| match open {
            Open::Save { matters, .. } => Some(matters),
            Open::Marked => None,
        });
        if let Some(matters) = innermost {
            *matters = true;
        }
    }

    fn add_other(&mut self, operation: Operation) {
        if !self.settings.change(&operation) {
            return;
        }
        match operation {
            Operation::Save => {
                self.open.push(Open::Save {
                    at: self.out.len(),
                    outer: Box::new(self.settings.clone()),
                    matters: false,
                });
                self.out.push(operation);
            }
            Operation::Restore => self.restore(),
            Operation::BeginText => {
                self.matter();
                if self.in_text {
                    self.out.push(Operation::EndText);
                }
                self.in_text = true;
                self.out.push(operation);
            }
            Operation::EndText => {
                self.matter();
                if matches!(self.out.last(), Some(Operation::BeginText)) && self.in_text {
                    self.out.pop();
                } else if self.in_text || self.has_loose_text {
                    self.out.push(operation);
                }
                self.in_text = false;
                self.has_loose_text = false;
            }
            Operation::BeginMarked { .. } => {
                self.matter();
                self.open.push(Open::Marked);
                self.out.push(operation);
            }
            Operation::EndMarked => {
                self.matter();
                let marked = self
                    .open
                    .iter()
                    .rposition(|open| matches!(open, Open::Marked));
                if let Some(at) = marked {
                    self.open.remove(at);
                    self.out.push(operation);
                }
            }
            _ => {
                if !only_sets_state(&operation) {
                    self.matter();
                }
                if operation.shows_text() && !self.in_text {
                    self.has_loose_text = true;
                }
                self.out.push(operation);
            }
        }
    }

    fn restore(&mut self) {
        let saved = self
            .open
            .iter()
            .rposition(|open| matches!(open, Open::Save { .. }));
        let Some(position) = saved else {
            return;
        };
        let Open::Save { at, outer, matters } = self.open.remove(position) else {
            return;
        };
        self.settings = *outer;
        // A path goes on after `Q`.
        if matters || self.path.is_some() || self.clips {
            self.matter();
            self.out.push(Operation::Restore);
        } else {
            self.out.truncate(at);
        }
    }

    fn finish(mut self) -> Vec<Operation> {
        if !self.is_mixed
            && let Some(start) = self.path
        {
            // The path is never painted.
            self.out.truncate(start);
        }
        if self.in_text {
            self.out.push(Operation::EndText);
        }
        for open in self.open.into_iter().rev() {
            self.out.push(match open {
                Open::Save { .. } => Operation::Restore,
                Open::Marked => Operation::EndMarked,
            });
        }
        self.out
    }
}

/// Returns whether `Q` undoes everything an operation does.
const fn only_sets_state(operation: &Operation) -> bool {
    operation.color_target().is_some()
        || simple_setting(operation).is_some()
        || matches!(
            operation,
            Operation::Concat(_) | Operation::ExtGState(_) | Operation::Font { .. }
        )
}

#[cfg(test)]
mod tests {
    use super::super::operation::{OperationParser, write_operations};
    use super::Cleaner;

    /// Returns the cleaned operators on one line.
    fn clean(content: &str) -> String {
        let mut cleaner = Cleaner::default();
        for operation in OperationParser::new(content.as_bytes(), 64) {
            cleaner.add(operation);
        }
        let written = write_operations(&cleaner.finish());
        let text = String::from_utf8(written).expect("ASCII");
        text.lines().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn sound_content_stays() {
        for content in [
            "q 1 w 0 0 m 5 5 l S Q",
            "0 0 5 5 re W n 1 0 0 rg 0 0 9 9 re f",
            "BT /F 9 Tf 1 2 Td (a) Tj ET",
            "/P << /MCID 0 >> BDC 0 0 1 1 re f EMC",
        ] {
            assert_eq!(clean(content), content);
        }
    }

    #[test]
    fn what_has_no_effect_goes_away() {
        assert_eq!(clean("q 2 w q 1 g Q Q"), "");
        assert_eq!(clean("q 0 0 5 5 re W n Q"), "");
        assert_eq!(clean("0 0 5 5 re n"), "");
        assert_eq!(clean("n f W n 1 w"), "1 w");
        assert_eq!(clean("0 0 m 1 1 l"), "");
        assert_eq!(clean("BT ET"), "");
        assert_eq!(clean("1 w 1 w 0 g 0 g 1 G"), "1 w 0 g 1 G");
    }

    #[test]
    fn settings_come_back_with_saved_states() {
        let content = "1 w q 2 w 0 0 1 1 re S Q 1 w 0 0 1 1 re S 2 w 0 0 1 1 re S";
        let expected = "1 w q 2 w 0 0 1 1 re S Q 0 0 1 1 re S 2 w 0 0 1 1 re S";
        assert_eq!(clean(content), expected);
        // A graphics state dictionary may set the width.
        assert_eq!(clean("1 w /G gs 1 w"), "1 w /G gs 1 w");
        // Setting a space also sets its first color.
        assert_eq!(
            clean("/C cs 1 scn /C cs /C cs 1 scn"),
            "/C cs 1 scn /C cs 1 scn"
        );
    }

    #[test]
    fn open_ends_are_closed_and_stray_ones_dropped() {
        assert_eq!(clean("Q EMC ET 0 0 1 1 re f"), "0 0 1 1 re f");
        assert_eq!(
            clean("/A BMC q BT (a) Tj BT (b) Tj"),
            "/A BMC q BT (a) Tj ET BT (b) Tj ET Q EMC"
        );
    }

    #[test]
    fn a_path_that_crosses_other_operators_stays() {
        let content = "q 0 0 m 5 5 l Q S";
        assert_eq!(clean(content), content);
    }
}
