//! The older form of a Kindle book: one HTML text whose links are positions in it.

use std::collections::{BTreeMap, BTreeSet};

use super::records::{Records, Resources};
use super::tags::{Tag, anchor_place, next_tag};
use super::{Content, Header};
use crate::ReflowError;
use crate::books::markup::{self, Pt, squeeze};
use crate::html::{HtmlSource, TocEntry};

/// The way in which Kindle readers show paragraphs that say nothing about it.
const STYLE: &str = "p { margin: 0; text-indent: 1.5em; text-align: justify }
blockquote { margin: 0 0 0 2em }
h1, h2, h3, h4, h5, h6 { text-indent: 0 }";

/// Most places that links may lead to.
const MAX_TARGETS: usize = 1_000_000;

/// Elements that have no end tag.
const VOID: [&str; 10] = [
    "area",
    "base",
    "br",
    "col",
    "hr",
    "img",
    "input",
    "link",
    "meta",
    "mbp:pagebreak",
];

/// Elements that say nothing about the nesting, because their end tags are often missing or
/// because they surround the whole text.
const LOOSE: [&str; 9] = [
    "html",
    "head",
    "body",
    "guide",
    "p",
    "li",
    "dt",
    "dd",
    "reference",
];

pub(super) fn read(
    records: &Records,
    header: &Header,
    limit: usize,
) -> Result<Content, ReflowError> {
    let text = header.unpack(records, limit)?;
    // Other files in the same container are plain text.
    if !header.is_mobi && next_tag(&text, 0).is_none() {
        let html = crate::books::text::to_html(&header.decode(&text), Default::default());
        return Ok(Content {
            chapters: vec![html],
            ..Content::default()
        });
    }
    let positions = entry_positions(records, header);
    let book = Text::new(&text, positions);
    let toc = header.contents(records, |entry| {
        let position = entry.value(POSITION, 0)?;
        Some(book.link(position))
    });
    let toc = if toc.is_empty() {
        book.guide.clone()
    } else {
        toc
    };
    Ok(Content {
        chapters: book.chapters(header),
        toc,
        flows: Vec::new(),
    })
}

/// Tag of an entry of the contents for its position in the text.
const POSITION: u8 = 1;

/// Returns the positions that the table of contents leads to.
fn entry_positions(records: &Records, header: &Header) -> BTreeSet<usize> {
    let index = header
        .contents
        .and_then(|first| super::index::Index::read(records, first));
    index
        .iter()
        .flat_map(|index| &index.entries)
        .filter_map(|entry| entry.value(POSITION, 0))
        .collect()
}

/// The text with the places where something has to change.
struct Text<'t> {
    text: &'t [u8],
    /// Names of the anchors to add, by the place where they go.
    anchors: BTreeMap<usize, BTreeSet<usize>>,
    /// Where chapters start, in order. The first one starts at 0.
    starts: Vec<usize>,
    /// Places that the header of the text names, such as the table of contents.
    guide: Vec<TocEntry>,
}

impl<'t> Text<'t> {
    fn new(text: &'t [u8], mut positions: BTreeSet<usize>) -> Self {
        let mut starts = vec![0];
        let mut references = Vec::new();
        let mut depth = 0_usize;
        let mut next = next_tag(text, 0);
        while let Some(tag) = next {
            next = next_tag(text, tag.end);
            let name = tag.name();
            if name == "mbp:pagebreak" {
                // Splitting is safe where nothing is open.
                if depth == 0 && !tag.is_closing() {
                    starts.push(tag.start);
                }
                continue;
            }
            if (name == "a" || name == "reference")
                && let Some(position) = position_of(&tag)
            {
                if positions.len() < MAX_TARGETS {
                    positions.insert(position);
                }
                if name == "reference" {
                    references.push((tag, position));
                }
            }
            let is_counted = !name.is_empty()
                && !VOID.contains(&name.as_str())
                && !LOOSE.contains(&name.as_str())
                && !tag.bytes.ends_with(b"/>");
            if is_counted {
                depth = if tag.is_closing() {
                    depth.saturating_sub(1)
                } else {
                    depth + 1
                };
            }
        }
        let mut anchors: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for position in positions {
            anchors
                .entry(anchor_place(text, position))
                .or_default()
                .insert(position);
        }
        let mut found = Self {
            text,
            anchors,
            starts,
            guide: Vec::new(),
        };
        found.guide = references
            .into_iter()
            .filter_map(|(tag, position)| {
                let title = attribute(&tag, "title")?;
                Some(TocEntry::new(squeeze(&title), found.link(position)))
            })
            .collect();
        found
    }

    /// Returns the address of a position in the text.
    fn link(&self, position: usize) -> String {
        let place = anchor_place(self.text, position);
        // The first start is 0, so at least one is not after the place.
        let chapter = self.starts.partition_point(|&start| start <= place) - 1;
        format!("/{}#filepos{position}", chapter_name(chapter))
    }

    fn chapters(&self, header: &Header) -> Vec<HtmlSource> {
        let ends = self.starts.iter().skip(1).copied().chain([self.text.len()]);
        self.starts
            .iter()
            .zip(ends)
            .enumerate()
            .map(|(number, (&start, end))| {
                let html = header.decode(&self.rewrite(start, end));
                let mut source = HtmlSource::new(html, chapter_name(number));
                source.css.push(STYLE.to_owned());
                source.page = header.fixed_page();
                source
            })
            .collect()
    }

    /// Copies a part of the text with working links, images, and anchors.
    fn rewrite(&self, start: usize, end: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(end - start + (end - start) / 8);
        // The end of the text belongs to the last chapter.
        let is_last = end == self.text.len();
        let mut anchors = self
            .anchors
            .range(start..end + usize::from(is_last))
            .peekable();
        let mut at = start;
        loop {
            let tag = next_tag(self.text, at).filter(|tag| tag.start < end);
            let stop = tag.map_or(end, |tag| tag.start);
            // Anchors never lie inside a tag.
            while let Some((&place, names)) = anchors.next_if(|(place, _)| **place <= stop) {
                out.extend_from_slice(&self.text[at..place.max(at)]);
                at = place.max(at);
                for name in names {
                    out.extend(format!("<a id=\"filepos{name}\"></a>").bytes());
                }
            }
            out.extend_from_slice(&self.text[at..stop]);
            let Some(tag) = tag else {
                return out;
            };
            self.rewrite_tag(&tag, tag.start == start, &mut out);
            at = tag.end.min(end);
        }
    }

    fn rewrite_tag(&self, tag: &Tag<'_>, is_first: bool, out: &mut Vec<u8>) {
        let name = tag.name();
        if name == "mbp:pagebreak" {
            // A break at the start of a chapter is one already.
            if !is_first && !tag.is_closing() {
                out.extend(b"<div style=\"break-before:page\"></div>");
            }
            return;
        }
        if name.starts_with("mbp:") || matches!(name.as_str(), "guide" | "reference") {
            return;
        }
        let attributes = tag.attributes();
        let is_block = matches!(
            name.as_str(),
            "p" | "div" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li"
        );
        let is_special = |name: &str| {
            matches!(name, "filepos" | "recindex" | "hirecindex" | "lowrecindex")
                || is_block && matches!(name, "width" | "height")
        };
        if tag.is_closing() || !attributes.iter().any(|(name, _)| is_special(name)) {
            out.extend_from_slice(tag.bytes);
            return;
        }
        out.push(b'<');
        out.extend(name.bytes());
        let mut style = String::new();
        let mut image = None;
        for (key, value) in &attributes {
            let text = String::from_utf8_lossy(value);
            match key.as_str() {
                "filepos" => {
                    if let Ok(position) = text.trim().parse() {
                        out.extend(format!(" href=\"{}\"", self.link(position)).bytes());
                    }
                }
                "recindex" | "hirecindex" | "lowrecindex" => {
                    // The number for normal screens is always there if the others are.
                    if image.is_none() || key == "recindex" {
                        image = text.trim().parse::<usize>().ok().or(image);
                    }
                }
                // For blocks of text these mean the indent and the space above.
                "width" if is_block => push_length(&mut style, "text-indent", &text),
                "height" if is_block => push_length(&mut style, "margin-top", &text),
                "style" => {
                    style.insert(0, ';');
                    style.insert_str(0, &text);
                }
                "src" if name == "img" => {}
                _ => {
                    let quote = if value.contains(&b'"') { b'\'' } else { b'"' };
                    out.push(b' ');
                    out.extend(key.bytes());
                    out.extend([b'=', quote]);
                    out.extend_from_slice(value);
                    out.push(quote);
                }
            }
        }
        if let Some(number) = image {
            out.extend(format!(" src=\"/{}\"", Resources::embed_name(number)).bytes());
        }
        if !style.is_empty() {
            out.extend(format!(" style=\"{}\"", style.replace('"', "'")).bytes());
        }
        if tag.bytes.ends_with(b"/>") {
            out.push(b'/');
        }
        out.push(b'>');
    }
}

fn chapter_name(number: usize) -> String {
    format!("text/{number}.html")
}

fn attribute(tag: &Tag<'_>, name: &str) -> Option<String> {
    let attributes = tag.attributes();
    let (_, value) = attributes.iter().find(|(own, _)| own == name)?;
    Some(String::from_utf8_lossy(value).into_owned())
}

/// Reads the position that a link leads to.
fn position_of(tag: &Tag<'_>) -> Option<usize> {
    attribute(tag, "filepos")?.trim().parse().ok()
}

/// Adds a length that is written as in CSS or in pixels.
fn push_length(style: &mut String, property: &str, value: &str) {
    let value = value.trim();
    let is_relative = ["em", "%"].iter().any(|unit| value.ends_with(unit));
    let value = match (markup::number(value), markup::length(value)) {
        (Some(number), _) if is_relative => {
            let unit = if value.ends_with('%') { "%" } else { "em" };
            format!("{number}{unit}")
        }
        (_, Some(points)) => Pt(points).to_string(),
        _ => return,
    };
    style.push_str(&format!("{property}:{value};"));
}

#[cfg(test)]
mod tests {
    use super::super::testing::{database, header};
    use super::*;

    fn read_text(text: &[u8]) -> Content {
        let file = database(&[header(1, &[], &[]), text.to_vec()]);
        let records = Records::parse(file).expect("a valid file");
        let header = Header::read(&records, 0).expect("a valid header");
        read(&records, &header, 100_000).expect("readable text")
    }

    #[test]
    fn links_lead_to_anchors_across_chapters() {
        let text = b"<html><body><p>One <a filepos=0000000083>go</a></p><mbp:pagebreak/><p>Two</p><b>Three</b></body></html>";
        let target = text
            .windows(3)
            .position(|part| part == b"<b>")
            .expect("it is there");
        assert_eq!(target, 83 - 6);
        let content = read_text(text);
        let html: Vec<&str> = content
            .chapters
            .iter()
            .map(|own| own.html.as_str())
            .collect();
        assert_eq!(html.len(), 2);
        assert!(
            html[0].contains("<a href=\"/text/1.html#filepos83\">go</a>"),
            "{html:?}"
        );
        assert!(
            html[1].contains("<b>Thr<a id=\"filepos83\"></a>ee</b>"),
            "{html:?}"
        );
        assert!(!html[1].contains("pagebreak"));
        assert_eq!(content.chapters[1].base, "text/1.html");
    }

    #[test]
    fn breaks_inside_elements_do_not_split() {
        let content = read_text(b"<div>a<mbp:pagebreak/>b</div>");
        assert_eq!(content.chapters.len(), 1);
        assert_eq!(
            content.chapters[0].html,
            "<div>a<div style=\"break-before:page\"></div>b</div>"
        );
    }

    #[test]
    fn attributes_are_translated() {
        let content = read_text(
            b"<p width=\"0pt\" height=\"1em\" align=\"center\">x<img recindex=\"00012\" alt='a'></p>",
        );
        assert_eq!(
            content.chapters[0].html,
            "<p align=\"center\" style=\"text-indent:0pt;margin-top:1em;\">x\
             <img alt=\"a\" src=\"/embed/12\"></p>"
        );
    }

    #[test]
    fn the_guide_replaces_missing_contents() {
        let content = read_text(
            b"<guide><reference type=\"toc\" title=\"Contents\" filepos=0000000085 /></guide><p>x</p><p>y</p>",
        );
        assert_eq!(
            content.toc,
            [TocEntry::new("Contents", "/text/0.html#filepos85")]
        );
        assert!(content.chapters[0].html.contains("id=\"filepos85\""));
    }
}
