//! Finds underlines, strikeouts, and highlights.

use rupdf_core::Rect;

use crate::frame::shared;
use crate::lines::body;
use crate::raw::{Panel, RawLine, Rule, Shapes};
use crate::{Style, Tuning};

/// Lines and boxes compared with one line of text.
const MAX_COMPARED: usize = 256;
/// Share of a character's width that a decoration must cover.
const COVERED_SHARE: f32 = 0.5;
/// Channels at least this high look white, so the box is only a background.
const WHITE: u8 = 250;

/// Marks the characters that have lines or colored boxes behind them.
///
/// Only text that runs from left to right or right to left across the page is examined.
pub(crate) fn decorate(lines: &mut [RawLine], shapes: &Shapes, tuning: &Tuning) {
    let mut rules: Vec<&Rule> = shapes
        .rules
        .iter()
        .filter(|rule| rule.is_horizontal)
        .collect();
    rules.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut boxes: Vec<&Panel> = shapes
        .panels
        .iter()
        .filter(|panel| {
            panel
                .fill
                .is_some_and(|c| c.a > 0 && [c.r, c.g, c.b].iter().any(|channel| *channel < WHITE))
        })
        .collect();
    boxes.sort_by(|a, b| a.area.y0.total_cmp(&b.area.y0));
    for line in lines.iter_mut().filter(|line| line.is_level()) {
        let from = line.v - tuning.strikeout_high * line.size;
        let to = line.v + tuning.underline_below * line.size;
        let first = rules.partition_point(|rule| rule.at < from);
        let near = rules
            .iter()
            .skip(first)
            .take_while(|rule| rule.at <= to)
            .take(MAX_COMPARED);
        for rule in near {
            mark_rule(line, rule, tuning);
        }
        let (top, bottom) = body(line);
        let first = boxes
            .partition_point(|panel| panel.area.y0 < top - tuning.highlight_height * line.size);
        let near = boxes
            .iter()
            .skip(first)
            .take_while(|panel| panel.area.y0 < bottom)
            .take(MAX_COMPARED);
        for panel in near {
            mark_box(line, panel, (top, bottom), tuning);
        }
    }
}

fn mark_rule(line: &mut RawLine, rule: &Rule, tuning: &Tuning) {
    let overhang = tuning.decoration_overhang * line.size;
    let is_decoration = rule.thickness <= tuning.decoration_thickness * line.size
        && rule.from >= line.bbox.x0 - overhang
        && rule.to <= line.bbox.x1 + overhang;
    if !is_decoration {
        return;
    }
    // Height of the drawn line above the baseline, in em.
    let height = (line.v - rule.at) / line.size;
    let style = if (tuning.strikeout_low..=tuning.strikeout_high).contains(&height) {
        Style::STRIKEOUT
    } else if (-tuning.underline_below..=tuning.underline_above).contains(&height) {
        Style::UNDERLINE
    } else {
        return;
    };
    mark(line, (rule.from, rule.to), style);
}

fn mark_box(line: &mut RawLine, panel: &Panel, (top, bottom): (f32, f32), tuning: &Tuning) {
    let Rect { x0, y0, x1, y1 } = panel.area;
    // A box painted after the text would hide it, unless it is see-through.
    let is_behind = panel.seq < line.seq || panel.fill.is_some_and(|color| color.a < u8::MAX);
    let covers_height = shared((y0, y1), (top, bottom)) >= 0.7 * (bottom - top);
    if is_behind && covers_height && y1 - y0 <= tuning.highlight_height * line.size {
        mark(line, (x0, x1), Style::HIGHLIGHT);
    }
}

/// Adds a style to the characters within a horizontal range.
fn mark(line: &mut RawLine, range: (f32, f32), style: Style) {
    for raw in &mut line.chars {
        let area = raw.ch.quad.bounds();
        if shared((area.x0, area.x1), range) > COVERED_SHARE * area.width() {
            raw.ch.style |= style;
        }
    }
}
