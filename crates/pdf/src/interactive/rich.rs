//! Rich text of annotations and fields: a subset of XHTML and CSS (ISO 32000-2, Annex M).

use std::fmt::Write as _;

use rupdf_core::number::format_real;
use rupdf_core::text::BaseDirection;
use rupdf_core::xml::{Document, Node, NodeKind, escape_attribute, escape_text};
use rupdf_font::FallbackQuery;

use super::fonts::Fonts;
use super::layout::{Paragraph, Span, TextStyle};
use super::style::{Color, TextAlign};

/// Elements nested deeper than this are read as if they were at this level.
const MAX_DEPTH: usize = 64;

/// The size of raised and lowered text, relative to the text around it.
const SCRIPT_SIZE: f32 = 0.66;

/// Text with styles.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RichText {
    /// The paragraphs from top to bottom.
    pub paragraphs: Vec<RichParagraph>,
}

/// A paragraph of rich text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RichParagraph {
    /// The text, in pieces of one style each.
    pub runs: Vec<RichRun>,
    /// The alignment; `None` leaves it to the annotation or field.
    pub align: Option<TextAlign>,
    /// The main direction of the text; `None` finds it from the text.
    pub direction: Option<TextDirection>,
    /// The distance of baselines in points; `None` leaves it to the font.
    pub line_height: Option<f32>,
    /// The space at the left and right, in points.
    pub margins: (f32, f32),
    /// The space above and below, in points.
    pub gaps: (f32, f32),
}

/// The main direction of a paragraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextDirection {
    /// From left to right.
    LeftToRight,
    /// From right to left.
    RightToLeft,
}

/// Text in one style.
#[derive(Debug, Clone, PartialEq)]
pub struct RichRun {
    /// The text. A line feed starts a new line in the same paragraph.
    pub text: String,
    /// Its look.
    pub style: RichStyle,
}

/// How a piece of rich text looks.
#[derive(Debug, Clone, PartialEq)]
pub struct RichStyle {
    /// The name of the font family.
    pub family: String,
    /// The size in points.
    pub size: f32,
    /// The color.
    pub color: Color,
    /// Whether the text is bold.
    pub bold: bool,
    /// Whether the text is italic.
    pub italic: bool,
    /// Whether there is a line below the text.
    pub underline: bool,
    /// Whether there is a line through the text.
    pub strikeout: bool,
    /// How far the text is above its line, in points; negative for below.
    pub rise: f32,
    /// Extra space after each character, in points.
    pub spacing: f32,
}

impl Default for RichStyle {
    fn default() -> Self {
        Self {
            family: "Helvetica".to_owned(),
            size: 12.0,
            color: Color::BLACK,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            rise: 0.0,
            spacing: 0.0,
        }
    }
}

impl RichText {
    /// Creates rich text from plain text, with a paragraph for each line.
    #[must_use]
    pub fn from_plain(text: &str, style: &RichStyle) -> Self {
        let paragraphs = lines(text).map(|line| RichParagraph {
            runs: vec![RichRun {
                text: line.to_owned(),
                style: style.clone(),
            }],
            ..RichParagraph::default()
        });
        Self {
            paragraphs: paragraphs.collect(),
        }
    }

    /// Reads rich text. Unknown elements and properties are skipped; their text is kept.
    ///
    /// `base` is the style of text that states none.
    #[must_use]
    pub fn parse(xhtml: &str, base: &RichStyle) -> Self {
        let document = Document::parse_lenient(xhtml.as_bytes());
        let mut reader = Reader {
            text: Self::default(),
            is_open: false,
        };
        let block = Block::default();
        for node in document.document_node().children() {
            reader.node(node, base, &block, 0);
        }
        reader.text
    }

    /// Writes the text as XHTML, as annotations and fields store it.
    #[must_use]
    pub fn to_xhtml(&self) -> String {
        let mut out = String::from(concat!(
            "<?xml version=\"1.0\"?><body xmlns=\"http://www.w3.org/1999/xhtml\" ",
            "xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\" ",
            "xfa:APIVersion=\"Acrobat:11.0.0\" xfa:spec=\"2.0.2\">",
        ));
        for paragraph in &self.paragraphs {
            out.push_str("<p");
            if let Some(direction) = paragraph.direction {
                out.push_str(match direction {
                    TextDirection::LeftToRight => " dir=\"ltr\"",
                    TextDirection::RightToLeft => " dir=\"rtl\"",
                });
            }
            let style = paragraph.css();
            if !style.is_empty() {
                // Writing to a string cannot fail.
                let _ = write!(out, " style=\"{}\"", escape_attribute(&style));
            }
            out.push('>');
            for run in &paragraph.runs {
                let css = escape_attribute(&run.style.css());
                let _ = write!(out, "<span style=\"{css}\">");
                for (index, line) in run.text.split('\n').enumerate() {
                    if index > 0 {
                        out.push_str("<br/>");
                    }
                    write_spaces(&mut out, line);
                }
                out.push_str("</span>");
            }
            out.push_str("</p>");
        }
        out.push_str("</body>");
        out
    }

    /// Returns the text alone, with a line feed between paragraphs.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut text = String::new();
        for (index, paragraph) in self.paragraphs.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            text.extend(paragraph.runs.iter().map(|run| run.text.as_str()));
        }
        text
    }

    /// Finds the fonts and makes paragraphs that can be laid out.
    ///
    /// `scale` changes all sizes, to fit a box.
    pub(super) fn to_paragraphs(
        &self,
        fonts: &mut Fonts,
        align: TextAlign,
        scale: f32,
    ) -> Vec<Paragraph> {
        let mut found = Vec::new();
        for paragraph in &self.paragraphs {
            let direction = match paragraph.direction {
                Some(TextDirection::LeftToRight) => BaseDirection::LeftToRight,
                Some(TextDirection::RightToLeft) => BaseDirection::RightToLeft,
                None => BaseDirection::Auto,
            };
            let base = paragraph.runs.first().map(|run| run.style.clone());
            let base = base.unwrap_or_default().to_text_style(fonts, scale);
            let start = Paragraph {
                spans: Vec::new(),
                base,
                align: paragraph.align.unwrap_or(align),
                direction,
                line_height: paragraph.line_height.map(|height| height * scale),
                margins: (paragraph.margins.0 * scale, paragraph.margins.1 * scale),
                gaps: (0.0, 0.0),
            };
            let first = found.len();
            found.push(start.clone());
            for run in &paragraph.runs {
                let style = run.style.to_text_style(fonts, scale);
                for (index, line) in run.text.split('\n').enumerate() {
                    if index > 0 {
                        found.push(start.clone());
                    }
                    if let Some(last) = found.last_mut() {
                        last.spans.push(Span {
                            text: line.to_owned(),
                            style: style.clone(),
                        });
                    }
                }
            }
            if let Some(top) = found.get_mut(first) {
                top.gaps.0 = paragraph.gaps.0 * scale;
            }
            if let Some(bottom) = found.last_mut() {
                bottom.gaps.1 = paragraph.gaps.1 * scale;
            }
        }
        found
    }
}

/// Splits text at line ends of any kind.
pub(super) fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let Some(end) = text.find(['\r', '\n']) else {
            rest = None;
            return Some(text);
        };
        let (line, after) = text.split_at(end);
        let end = if after.starts_with("\r\n") { 2 } else { 1 };
        rest = after.get(end..);
        Some(line)
    })
}

/// Writes text so that rows of spaces survive.
fn write_spaces(out: &mut String, text: &str) {
    let mut last = ' ';
    let kept: String = text
        .chars()
        .map(|character| {
            let shown = if character == ' ' && last == ' ' {
                '\u{a0}'
            } else {
                character
            };
            last = shown;
            shown
        })
        .collect();
    out.push_str(&escape_text(&kept));
}

fn points(value: f32) -> String {
    format_real((f64::from(value) * 100.0).round() / 100.0)
}

impl RichParagraph {
    fn css(&self) -> String {
        let mut css = String::new();
        let mut add = |name: &str, value: &str| {
            if !css.is_empty() {
                css.push(';');
            }
            let _ = write!(css, "{name}:{value}");
        };
        if let Some(align) = self.align {
            add(
                "text-align",
                match align {
                    TextAlign::Left => "left",
                    TextAlign::Center => "center",
                    TextAlign::Right => "right",
                    TextAlign::Justify => "justify",
                },
            );
        }
        for (name, value) in [
            ("line-height", self.line_height.unwrap_or(0.0)),
            ("margin-left", self.margins.0),
            ("margin-right", self.margins.1),
            ("margin-top", self.gaps.0),
            ("margin-bottom", self.gaps.1),
        ] {
            if value != 0.0 {
                add(name, &format!("{}pt", points(value)));
            }
        }
        css
    }
}

impl RichStyle {
    pub(super) fn to_text_style(&self, fonts: &mut Fonts, scale: f32) -> TextStyle {
        let lower = self.family.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
        let query = FallbackQuery {
            weight: if self.bold { 700 } else { 400 },
            italic: self.italic,
            serif: has(&["times", "serif", "georgia", "garamond"]) && !lower.contains("sans"),
            monospace: has(&["courier", "mono", "consolas"]),
            ..FallbackQuery::default()
        };
        let face = fonts.find(&self.family, &query);
        TextStyle {
            underline: self.underline,
            strikeout: self.strikeout,
            rise: self.rise * scale,
            spacing: self.spacing * scale,
            ..TextStyle::new(face, self.size * scale, self.color)
        }
    }

    /// Writes the style as CSS, as the `/DS` entry stores it.
    pub(super) fn css(&self) -> String {
        let [r, g, b] = self.color.to_rgb().unwrap_or([0.0; 3]);
        let byte = |part: f32| (part.clamp(0.0, 1.0) * 255.0).round() as u8;
        let family = self.family.replace(['\'', '"', ';'], "");
        let mut css = format!(
            "font-family:'{family}';font-size:{}pt;color:#{:02X}{:02X}{:02X}",
            points(self.size),
            byte(r),
            byte(g),
            byte(b),
        );
        if self.bold {
            css.push_str(";font-weight:bold");
        }
        if self.italic {
            css.push_str(";font-style:italic");
        }
        match (self.underline, self.strikeout) {
            (true, true) => css.push_str(";text-decoration:underline line-through"),
            (true, false) => css.push_str(";text-decoration:underline"),
            (false, true) => css.push_str(";text-decoration:line-through"),
            (false, false) => {}
        }
        if self.rise != 0.0 {
            let _ = write!(css, ";vertical-align:{}pt", points(self.rise));
        }
        if self.spacing != 0.0 {
            let _ = write!(css, ";letter-spacing:{}pt", points(self.spacing));
        }
        css
    }

    /// Applies CSS declarations. Those about paragraphs change `block`.
    pub(super) fn apply(&mut self, css: &str, block: &mut Block) {
        for declaration in css.split(';') {
            let Some((name, value)) = declaration.split_once(':') else {
                continue;
            };
            let name = name.trim().to_ascii_lowercase();
            self.set(&name, value.trim(), block);
        }
    }

    fn set(&mut self, name: &str, value: &str, block: &mut Block) {
        let word = value.to_ascii_lowercase();
        let length = |size: f32| length(&word, size);
        match name {
            "font" => self.set_font(value),
            "font-family" => {
                if let Some(family) = first_family(value) {
                    self.family = family;
                }
            }
            "font-size" => self.size = length(self.size).map_or(self.size, limit_size),
            "font-weight" => {
                self.bold = match word.as_str() {
                    "bold" | "bolder" => true,
                    "normal" | "lighter" => false,
                    _ => word
                        .parse::<f32>()
                        .map_or(self.bold, |weight| weight >= 600.0),
                }
            }
            "font-style" => self.italic = matches!(word.as_str(), "italic" | "oblique"),
            "color" => self.color = css_color(&word).unwrap_or(self.color),
            "text-decoration" | "text-decoration-line" => {
                self.underline = word.contains("underline") || word == "word";
                self.strikeout = word.contains("line-through");
            }
            "vertical-align" => match word.as_str() {
                "super" => self.raise(0.33),
                "sub" => self.raise(-0.16),
                "baseline" => self.rise = 0.0,
                _ => self.rise = length(self.size).unwrap_or(self.rise),
            },
            "letter-spacing" => self.spacing = length(self.size).unwrap_or(0.0),
            "text-align" => {
                block.align = match word.as_str() {
                    "left" => Some(TextAlign::Left),
                    "center" => Some(TextAlign::Center),
                    "right" => Some(TextAlign::Right),
                    "justify" => Some(TextAlign::Justify),
                    _ => block.align,
                }
            }
            "direction" => block.set_direction(&word),
            "line-height" => {
                // A plain number is a factor of the size.
                let factor = word.parse::<f32>().ok().map(|factor| factor * self.size);
                block.line_height = factor
                    .or_else(|| length(self.size))
                    .filter(|height| *height > 0.0 && height.is_finite());
            }
            "margin" => {
                let parts: Vec<f32> = word
                    .split_ascii_whitespace()
                    .filter_map(|part| self::length(part, self.size))
                    .collect();
                let part = |index: usize| parts.get(index).copied();
                let top = part(0).unwrap_or(0.0);
                let right = part(1).unwrap_or(top);
                block.gaps = (top, part(2).unwrap_or(top));
                block.margins = (part(3).unwrap_or(right), right);
            }
            "margin-left" => block.margins.0 = length(self.size).unwrap_or(0.0),
            "margin-right" => block.margins.1 = length(self.size).unwrap_or(0.0),
            "margin-top" => block.gaps.0 = length(self.size).unwrap_or(0.0),
            "margin-bottom" => block.gaps.1 = length(self.size).unwrap_or(0.0),
            _ => {}
        }
    }

    /// Reads the short form: style and weight, size with an optional line height, family.
    fn set_font(&mut self, value: &str) {
        let mut rest = value.trim();
        while let Some(word) = rest.split_ascii_whitespace().next() {
            let lower = word.to_ascii_lowercase();
            let size = lower.split('/').next().unwrap_or_default();
            if let Some(size) = length(size, self.size) {
                self.size = limit_size(size);
                let family = rest.get(word.len()..).unwrap_or_default();
                if let Some(family) = first_family(family) {
                    self.family = family;
                }
                return;
            }
            match lower.as_str() {
                "bold" | "bolder" | "600" | "700" | "800" | "900" => self.bold = true,
                "italic" | "oblique" => self.italic = true,
                "normal" => (self.bold, self.italic) = (false, false),
                // Acrobat writes the family before the size, as in `font: Helvetica 12pt`.
                _ => {
                    let (names, last) = rest.rsplit_once(' ').unwrap_or((rest, ""));
                    let size = length(&last.to_ascii_lowercase(), self.size);
                    if let Some(size) = size {
                        self.size = limit_size(size);
                    }
                    if let Some(family) = first_family(if size.is_some() { names } else { rest }) {
                        self.family = family;
                    }
                    return;
                }
            }
            rest = rest.get(word.len()..).unwrap_or_default().trim_start();
        }
    }

    fn raise(&mut self, by: f32) {
        self.rise += self.size * by;
        self.size *= SCRIPT_SIZE;
    }
}

fn limit_size(size: f32) -> f32 {
    size.clamp(0.1, 10_000.0)
}

fn first_family(value: &str) -> Option<String> {
    let first = value.split(',').next().unwrap_or_default();
    let first = first.trim().trim_matches(['\'', '"']).trim();
    (!first.is_empty()).then(|| first.to_owned())
}

/// Reads a length in points. `size` is that of the text, for relative units.
fn length(value: &str, size: f32) -> Option<f32> {
    let end = value.find(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+'));
    let (number, unit) = value.split_at(end.unwrap_or(value.len()));
    let number: f32 = number.parse().ok()?;
    let factor = match unit.trim() {
        "pt" => 1.0,
        "px" => 0.75,
        "in" => 72.0,
        "cm" => 72.0 / 2.54,
        "mm" => 72.0 / 25.4,
        "pc" => 12.0,
        "em" => size,
        "ex" => size / 2.0,
        "%" => size / 100.0,
        "" if number == 0.0 => 0.0,
        _ => return None,
    };
    Some((number * factor).clamp(-1e5, 1e5))
}

fn css_color(value: &str) -> Option<Color> {
    /// The sixteen colors of HTML 4.
    const NAMES: [(&str, u32); 16] = [
        ("black", 0x00_0000),
        ("silver", 0xc0_c0c0),
        ("gray", 0x80_8080),
        ("white", 0xff_ffff),
        ("maroon", 0x80_0000),
        ("red", 0xff_0000),
        ("purple", 0x80_0080),
        ("fuchsia", 0xff_00ff),
        ("green", 0x00_8000),
        ("lime", 0x00_ff00),
        ("olive", 0x80_8000),
        ("yellow", 0xff_ff00),
        ("navy", 0x00_0080),
        ("blue", 0x00_00ff),
        ("teal", 0x00_8080),
        ("aqua", 0x00_ffff),
    ];
    let from_number = |number: u32| {
        let [_, r, g, b] = number.to_be_bytes();
        Color::from_rgb8(r, g, b)
    };
    if let Some(digits) = value.strip_prefix('#') {
        let number = u32::from_str_radix(digits, 16).ok()?;
        return match digits.len() {
            6 => Some(from_number(number)),
            3 => {
                let digit = |shift: u32| ((number >> shift) & 15) as u8 * 17;
                Some(Color::from_rgb8(digit(8), digit(4), digit(0)))
            }
            _ => None,
        };
    }
    if let Some(parts) = value.strip_prefix("rgb(") {
        let parts: Vec<f32> = parts
            .trim_end_matches(')')
            .split(',')
            .filter_map(|part| match part.trim().strip_suffix('%') {
                Some(percent) => percent.parse::<f32>().ok().map(|part| part / 100.0),
                None => part.trim().parse::<f32>().ok().map(|part| part / 255.0),
            })
            .collect();
        return Color::from_components(&parts).filter(|_| parts.len() == 3);
    }
    let found = NAMES.iter().find(|(name, _)| *name == value)?;
    Some(from_number(found.1))
}

/// What applies to a whole paragraph.
#[derive(Debug, Clone, Default)]
pub(super) struct Block {
    pub(super) align: Option<TextAlign>,
    direction: Option<TextDirection>,
    line_height: Option<f32>,
    margins: (f32, f32),
    gaps: (f32, f32),
}

impl Block {
    fn set_direction(&mut self, value: &str) {
        self.direction = match value {
            "ltr" => Some(TextDirection::LeftToRight),
            "rtl" => Some(TextDirection::RightToLeft),
            _ => self.direction,
        };
    }
}

struct Reader {
    text: RichText,
    /// Whether text goes into the last paragraph.
    is_open: bool,
}

impl Reader {
    fn node(&mut self, node: Node<'_>, style: &RichStyle, block: &Block, depth: usize) {
        match node.kind() {
            NodeKind::Text | NodeKind::CData => {
                self.add_text(node.value().unwrap_or_default(), style, block);
            }
            NodeKind::Element if depth < MAX_DEPTH => self.element(node, style, block, depth),
            NodeKind::Element => self.add_text(&node.text(), style, block),
            _ => {}
        }
    }

    fn element(&mut self, node: Node<'_>, style: &RichStyle, block: &Block, depth: usize) {
        let mut style = style.clone();
        let mut block = block.clone();
        let name = node.local_name().to_ascii_lowercase();
        let mut is_block = false;
        match name.as_str() {
            "br" => {
                self.push("\n", &style, &block);
                return;
            }
            "head" | "style" | "script" | "title" => return,
            "b" | "strong" => style.bold = true,
            "i" | "em" => style.italic = true,
            "u" => style.underline = true,
            "s" | "strike" | "del" => style.strikeout = true,
            "sup" => style.raise(0.33),
            "sub" => style.raise(-0.16),
            "p" | "div" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => is_block = true,
            _ => {}
        }
        if let Some(direction) = node.attr("dir") {
            block.set_direction(direction);
        }
        if let Some(css) = node.attr("style") {
            style.apply(css, &mut block);
        }
        if is_block {
            self.open(&block);
        }
        // Text in elements with this property keeps its spaces; it holds nothing else.
        let is_spaces = node
            .attr("style")
            .is_some_and(|css| css.contains("xfa-spacerun"));
        if is_spaces {
            self.push(&node.text(), &style, &block);
        } else {
            for child in node.children() {
                self.node(child, &style, &block, depth + 1);
            }
        }
        if is_block {
            // An empty paragraph is an empty line.
            if let Some(last) = self.text.paragraphs.last_mut().filter(|_| self.is_open)
                && last.runs.is_empty()
            {
                last.runs.push(RichRun {
                    text: String::new(),
                    style,
                });
            }
            self.is_open = false;
        }
    }

    fn open(&mut self, block: &Block) {
        // A block that starts another one, such as `div` around `p`, has no text of its own.
        let is_unused = self.is_open
            && self
                .text
                .paragraphs
                .last()
                .is_some_and(|last| last.runs.is_empty());
        if is_unused {
            self.text.paragraphs.pop();
        }
        self.text.paragraphs.push(RichParagraph {
            runs: Vec::new(),
            align: block.align,
            direction: block.direction,
            line_height: block.line_height,
            margins: block.margins,
            gaps: block.gaps,
        });
        self.is_open = true;
    }

    /// Adds text with its white space joined, as HTML does.
    fn add_text(&mut self, text: &str, style: &RichStyle, block: &Block) {
        let last_run = self
            .text
            .paragraphs
            .last()
            .filter(|_| self.is_open)
            .and_then(|paragraph| paragraph.runs.last());
        let mut after_space = last_run.is_none_or(|run| run.text.ends_with([' ', '\n']));
        let mut joined = String::with_capacity(text.len());
        for character in text.chars() {
            let is_space = matches!(character, ' ' | '\t' | '\r' | '\n');
            if !is_space {
                joined.push(if character == '\u{a0}' {
                    ' '
                } else {
                    character
                });
            } else if !after_space {
                joined.push(' ');
            }
            after_space = is_space;
        }
        if !joined.is_empty() {
            self.push(&joined, style, block);
        }
    }

    fn push(&mut self, text: &str, style: &RichStyle, block: &Block) {
        if !self.is_open {
            self.open(block);
        }
        let Some(paragraph) = self.text.paragraphs.last_mut() else {
            return;
        };
        match paragraph.runs.last_mut() {
            Some(run) if run.style == *style => run.text.push_str(text),
            _ => paragraph.runs.push(RichRun {
                text: text.to_owned(),
                style: style.clone(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_styles() {
        let text = RichText::parse(
            "<body><p style='text-align:center; margin-left: 1in'>a <b>b</b> \n c</p>\
             <p dir='rtl'><span style='font: italic 18pt/20pt \"Times New Roman\", serif; \
             color:#f00; text-decoration:underline'>d<br/>e</span></p><p/></body>",
            &RichStyle::default(),
        );
        assert_eq!(text.plain_text(), "a b c\nd\ne\n");
        let [first, second, _] = text.paragraphs.as_slice() else {
            panic!("three paragraphs");
        };
        assert_eq!(first.align, Some(TextAlign::Center));
        assert_eq!(first.margins.0, 72.0);
        assert!(first.runs[1].style.bold);
        assert_eq!(second.direction, Some(TextDirection::RightToLeft));
        let style = &second.runs[0].style;
        assert_eq!(
            (style.family.as_str(), style.size),
            ("Times New Roman", 18.0)
        );
        assert!(style.italic && style.underline && !style.strikeout);
        assert_eq!(style.color, Color::Rgb([1.0, 0.0, 0.0]));
    }

    #[test]
    fn a_round_trip_keeps_everything() {
        let style = RichStyle {
            bold: true,
            size: 9.5,
            color: Color::from_rgb8(1, 2, 3),
            rise: 2.0,
            ..RichStyle::default()
        };
        let mut text = RichText::from_plain("a  <b>\r\nc", &style);
        text.paragraphs[0].align = Some(TextAlign::Justify);
        let xhtml = text.to_xhtml();
        assert_eq!(RichText::parse(&xhtml, &RichStyle::default()), text);
    }

    #[test]
    fn short_font_in_acrobat_order() {
        let mut style = RichStyle::default();
        style.apply(
            "font: Courier New,monospace 9.0pt; color:rgb(0,100%,0)",
            &mut Block::default(),
        );
        assert_eq!((style.family.as_str(), style.size), ("Courier New", 9.0));
        assert_eq!(style.color, Color::Rgb([0.0, 1.0, 0.0]));
    }

    #[test]
    fn hostile_nesting_ends() {
        let deep = "<p>".repeat(3000) + "x";
        assert_eq!(
            RichText::parse(&deep, &RichStyle::default()).plain_text(),
            "x"
        );
    }
}
