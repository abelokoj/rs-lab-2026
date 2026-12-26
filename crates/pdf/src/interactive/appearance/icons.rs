//! Icons for notes, attached files, and sounds, all drawn in a square of 20 units.

use rupdf_core::{Matrix, Rect};

use super::Look;
use crate::interactive::annotation::{Annotation, AnnotationKind};
use crate::interactive::canvas::Canvas;
use crate::interactive::style::Color;

names! {
    /// The standard icons of notes.
    TextIcon {
        /// A speech bubble.
        Comment = "Comment",
        /// A question mark.
        Help = "Help",
        /// A triangle where something is to be inserted.
        Insert = "Insert",
        /// A key.
        Key = "Key",
        /// The sign of a new paragraph.
        NewParagraph = "NewParagraph",
        /// A sheet of paper.
        Note = "Note",
        /// The sign of a paragraph.
        Paragraph = "Paragraph",
    }
}

names! {
    /// The standard icons of attached files.
    AttachmentIcon {
        /// A chart.
        Graph = "Graph",
        /// A paper clip.
        Paperclip = "Paperclip",
        /// A pin.
        PushPin = "PushPin",
        /// A label.
        Tag = "Tag",
    }
}

names! {
    /// The standard icons of sounds.
    SoundIcon {
        /// A loudspeaker.
        Speaker = "Speaker",
        /// A microphone.
        Microphone = "Mic",
    }
}

/// The side of the square that icons are drawn in, and of icons without a size.
pub(super) const SIZE: f32 = 20.0;

/// A square with round corners, filled with the color of the annotation.
const TILE: &str = "4 1 m 16 1 l 17.66 1 19 2.34 19 4 c 19 16 l 19 17.66 17.66 19 16 19 c 4 19 l \
    2.34 19 1 17.66 1 16 c 1 4 l 1 2.34 2.34 1 4 1 c b";

const COMMENT: &str = "2 7.5 m 2 16 l 2 17.1 2.9 18 4 18 c 16 18 l 17.1 18 18 17.1 18 16 c 18 7.5 l \
    18 6.4 17.1 5.5 16 5.5 c 9.5 5.5 l 5 1.5 l 5 5.5 l 4 5.5 l 2.9 5.5 2 6.4 2 7.5 c b \
    5.5 13.8 m 14.5 13.8 l 5.5 10 m 11.5 10 l S";

const HELP: &str = "7 12.6 m 7 14.6 8.2 15.8 10 15.8 c 11.8 15.8 13 14.7 13 13.1 c \
    13 10.8 10 10.8 10 8 c 1.8 w S 0 J 9 4.2 2 2 re f";

const INSERT: &str = "10 18 m 18 3 l 2 3 l b";

const KEY: &str = "17.5 13.5 m 17.5 15.99 15.49 18 13 18 c 10.51 18 8.5 15.99 8.5 13.5 c \
    8.5 12.9 8.6 12.3 8.8 11.8 c 2.5 5.5 l 2.5 2.5 l 5.5 2.5 l 5.5 4.5 l 7.5 4.5 l 7.5 6.5 l \
    9.5 6.5 l 11.3 9.3 l 11.8 9.1 12.4 9 13 9 c 15.49 9 17.5 11.01 17.5 13.5 c h \
    15.3 14.6 m 15.3 13.9 14.7 13.3 14 13.3 c 13.3 13.3 12.7 13.9 12.7 14.6 c \
    12.7 15.3 13.3 15.9 14 15.9 c 14.7 15.9 15.3 15.3 15.3 14.6 c b*";

const NEW_PARAGRAPH: &str = "15 15 m 15 8 l 5 8 l 8 11 m 5 8 l 8 5 l 1.6 w S";

const NOTE: &str = "3.5 1.5 m 16.5 1.5 l 16.5 13.5 l 11.5 18.5 l 3.5 18.5 l b \
    11.5 18.5 m 11.5 13.5 l 16.5 13.5 l 6 10.5 m 14 10.5 l 6 7.5 m 14 7.5 l 6 4.5 m 11 4.5 l S";

const PARAGRAPH: &str = "9.5 9.5 m 9 9.5 l 7.07 9.5 5.5 10.95 5.5 12.75 c 5.5 14.55 7.07 16 9 16 c \
    9.5 16 l f 9.5 16 m 9.5 4 l 12.5 4 m 12.5 16 l 9 16 m 14.5 16 l S";

const GRAPH: &str = "2 2 m 18 2 l 2 2 m 2 18 l S 4 2 3 6 re 9 2 3 14 re 14 2 3 10 re B";

const PAPERCLIP: &str = "13.5 14 m 13.5 6 l 13.5 3.8 12 2.2 10 2.2 c 8 2.2 6.5 3.8 6.5 6 c 6.5 14.5 l \
    6.5 16.4 7.6 17.8 9.2 17.8 c 10.8 17.8 11.8 16.4 11.8 14.5 c 11.8 6.8 l \
    11.8 5.6 11 4.9 10.2 4.9 c 9.4 4.9 8.6 5.6 8.6 6.8 c 8.6 13.5 l";

const PUSH_PIN: &str = "7 18 m 13 18 l 13 16.5 l 12 16 l 12 11 l 14.5 9 l 14.5 7.5 l 5.5 7.5 l 5.5 9 l \
    8 11 l 8 16 l 7 16.5 l b 10 7.5 m 10 1.5 l S";

const TAG: &str = "2 17.5 m 2 11 l 11 2 l 18 9 l 9 17.5 l h \
    6.7 14 m 6.7 13.2 6.1 12.6 5.35 12.6 c 4.6 12.6 4 13.2 4 14 c 4 14.8 4.6 15.4 5.35 15.4 c \
    6.1 15.4 6.7 14.8 6.7 14 c b*";

const SPEAKER: &str = "2 7 m 6 7 l 11 2.5 l 11 17.5 l 6 13 l 2 13 l b \
    13.5 7 m 14.8 8.8 14.8 11.2 13.5 13 c 15.8 4.8 m 18.6 7.9 18.6 12.1 15.8 15.2 c S";

const MICROPHONE: &str = "10 7 m 8.3 7 7 8.3 7 10 c 7 15.5 l 7 17.2 8.3 18.5 10 18.5 c \
    11.7 18.5 13 17.2 13 15.5 c 13 10 l 13 8.3 11.7 7 10 7 c b \
    4.5 10.5 m 4.5 7 6.9 4.7 10 4.7 c 13.1 4.7 15.5 7 15.5 10.5 c 10 4.7 m 10 1.5 l 6.5 1.5 m \
    13.5 1.5 l S";

/// Draws the icon of a note, attached file, or sound.
pub(super) fn draw_icon(annotation: &Annotation, kind: AnnotationKind) -> Look {
    let name = annotation.icon().unwrap_or_default();
    let color = annotation.color().unwrap_or(match kind {
        AnnotationKind::Text => Color::Rgb([1.0, 0.92, 0.35]),
        _ => Color::Rgb([0.55, 0.75, 0.95]),
    });
    // What is drawn over a tile, and what stands alone.
    let (tile, drawing) = match kind {
        AnnotationKind::Text => match TextIcon::from_name(&name).unwrap_or(TextIcon::Note) {
            TextIcon::Comment => (None, COMMENT),
            TextIcon::Help => (Some(TILE), HELP),
            TextIcon::Insert => (None, INSERT),
            TextIcon::Key => (None, KEY),
            TextIcon::NewParagraph => (Some(TILE), NEW_PARAGRAPH),
            TextIcon::Note => (None, NOTE),
            TextIcon::Paragraph => (Some(TILE), PARAGRAPH),
        },
        AnnotationKind::Sound => match SoundIcon::from_name(&name).unwrap_or(SoundIcon::Speaker) {
            SoundIcon::Speaker => (None, SPEAKER),
            SoundIcon::Microphone => (None, MICROPHONE),
        },
        _ => match AttachmentIcon::from_name(&name).unwrap_or(AttachmentIcon::PushPin) {
            AttachmentIcon::Graph => (None, GRAPH),
            AttachmentIcon::Paperclip => (None, PAPERCLIP),
            AttachmentIcon::PushPin => (None, PUSH_PIN),
            AttachmentIcon::Tag => (None, TAG),
        },
    };
    let mut rect = annotation.rect();
    if rect.is_empty()
        || annotation
            .flags()
            .contains(crate::interactive::style::AnnotationFlags::NO_ZOOM)
    {
        // The upper left corner stays in place at fixed icon size.
        rect = Rect::new(rect.x0, rect.y1 - SIZE, rect.x0 + SIZE, rect.y1);
    }
    let mut canvas = Canvas::new();
    let scale = Matrix::scale(rect.width() / SIZE, rect.height() / SIZE);
    canvas.concat(scale.concat(Matrix::translate(rect.x0, rect.y0)));
    let is_wire = drawing == PAPERCLIP;
    canvas.raw("1 J 1 j");
    if is_wire {
        // A wire has no inside, so its line has the color, with a dark edge.
        canvas.stroke_color(Color::Gray(0.25));
        canvas.op(&[2.2], "w");
        canvas.raw(drawing);
        canvas.word("S");
        canvas.stroke_color(color);
        canvas.op(&[1.1], "w");
        canvas.raw(drawing);
        canvas.word("S");
        return Look::new(canvas, rect);
    }
    canvas.fill_color(if color.is_transparent() {
        Color::WHITE
    } else {
        color
    });
    canvas.stroke_color(Color::Gray(0.2));
    if let Some(tile) = tile {
        canvas.raw(tile);
        // Signs on a tile are drawn in one dark color.
        canvas.fill_color(Color::Gray(0.2));
    }
    canvas.raw(drawing);
    Look::new(canvas, rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{ContentItem, ContentParser};

    #[test]
    fn icons_are_valid_content() {
        for icon in [
            TILE,
            COMMENT,
            HELP,
            INSERT,
            KEY,
            NEW_PARAGRAPH,
            NOTE,
            PARAGRAPH,
            GRAPH,
            PAPERCLIP,
            PUSH_PIN,
            TAG,
            SPEAKER,
            MICROPHONE,
        ] {
            for item in ContentParser::new(icon.as_bytes(), 4) {
                let ContentItem::Operation { operands, operator } = item else {
                    panic!("only operators");
                };
                let expected = match operator {
                    b"m" | b"l" => 2,
                    b"c" => 6,
                    b"re" => 4,
                    b"w" | b"J" => 1,
                    b"b" | b"b*" | b"B" | b"S" | b"f" | b"h" => 0,
                    other => panic!("unexpected operator {}", String::from_utf8_lossy(other)),
                };
                assert_eq!(operands.len(), expected, "{icon}");
                for value in operands.iter().filter_map(crate::syntax::Object::as_f64) {
                    assert!((0.0..=20.0).contains(&value), "{icon}");
                }
            }
        }
    }
}
