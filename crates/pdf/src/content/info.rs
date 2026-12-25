//! Metadata, and how pages are shown in presentations (ISO 32000-2, 12.4.4 and 14.3).

use rupdf_core::xml::Document;
use rupdf_display::MetadataKey;

use super::read;
use crate::syntax::{Dict, File, Object, Page, PdfDate};

/// How a page appears in a presentation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub struct Presentation {
    /// Seconds before the next page follows by itself.
    pub display_time: Option<f32>,
    /// How the page replaces the one before.
    pub transition: Option<Transition>,
}

/// A change from one page to the next.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Transition {
    /// The kind of movement.
    pub style: TransitionStyle,
    /// Length in seconds.
    pub duration: f32,
    /// Direction of the lines for `Split` and `Blinds`.
    pub axis: TransitionAxis,
    /// Direction of the movement for `Split`, `Box`, and `Fly`.
    pub motion: TransitionMotion,
    /// Direction of the movement in degrees, counterclockwise from left to right. `None` means
    /// that `Fly` only changes its size.
    pub direction: Option<f32>,
    /// Size at which `Fly` starts or ends.
    pub scale: f32,
    /// Whether what `Fly` brings in is a solid rectangle.
    pub is_opaque: bool,
}

/// The kinds of [`Transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransitionStyle {
    /// Two lines sweep across the page.
    Split,
    /// Many lines sweep across the page.
    Blinds,
    /// A box grows or shrinks.
    Box,
    /// One line sweeps across the page.
    Wipe,
    /// The old page dissolves in small pieces.
    Dissolve,
    /// Like `Dissolve`, but moving across the page.
    Glitter,
    /// The new page replaces the old one at once.
    #[default]
    Replace,
    /// Parts of the page fly in or out.
    Fly,
    /// The new page pushes the old one out.
    Push,
    /// The new page slides over the old one.
    Cover,
    /// The old page slides away.
    Uncover,
    /// The new page fades in.
    Fade,
}

/// Directions of lines in a [`Transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransitionAxis {
    /// Lines from left to right.
    #[default]
    Horizontal,
    /// Lines from top to bottom.
    Vertical,
}

/// Directions of movement in a [`Transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransitionMotion {
    /// From the edges to the center.
    #[default]
    Inward,
    /// From the center to the edges.
    Outward,
}

impl Presentation {
    /// Reads how a page is presented.
    #[must_use]
    pub fn read(file: &File, page: &Page) -> Self {
        let transition = file.get(page.dict(), "Trans");
        Self {
            display_time: read::number(file, page.dict(), "Dur").filter(|time| *time > 0.0),
            transition: transition
                .as_dict()
                .map(|transition| Transition::read(file, transition)),
        }
    }
}

impl Transition {
    fn read(file: &File, dict: &Dict) -> Self {
        let name = |key: &str| read::name(file, dict, key);
        let is = |key: &str, value: &str| name(key).is_some_and(|name| name == value);
        let style = match name("S").as_ref().map(|name| name.as_bytes()) {
            Some(b"Split") => TransitionStyle::Split,
            Some(b"Blinds") => TransitionStyle::Blinds,
            Some(b"Box") => TransitionStyle::Box,
            Some(b"Wipe") => TransitionStyle::Wipe,
            Some(b"Dissolve") => TransitionStyle::Dissolve,
            Some(b"Glitter") => TransitionStyle::Glitter,
            Some(b"Fly") => TransitionStyle::Fly,
            Some(b"Push") => TransitionStyle::Push,
            Some(b"Cover") => TransitionStyle::Cover,
            Some(b"Uncover") => TransitionStyle::Uncover,
            Some(b"Fade") => TransitionStyle::Fade,
            _ => TransitionStyle::Replace,
        };
        Self {
            style,
            duration: read::number(file, dict, "D").unwrap_or(1.0).max(0.0),
            axis: if is("Dm", "V") {
                TransitionAxis::Vertical
            } else {
                TransitionAxis::Horizontal
            },
            motion: if is("M", "O") {
                TransitionMotion::Outward
            } else {
                TransitionMotion::Inward
            },
            direction: if is("Di", "None") {
                None
            } else {
                Some(read::number(file, dict, "Di").unwrap_or(0.0))
            },
            scale: read::number(file, dict, "SS").unwrap_or(1.0),
            is_opaque: file.get(dict, "B").as_bool() == Some(true),
        }
    }
}

/// Returns a piece of metadata: from the document information dictionary, or else from XMP.
pub(super) fn metadata(file: &File, key: MetadataKey) -> Option<String> {
    let (info_key, xmp_name) = match key {
        MetadataKey::Format => return Some(format!("PDF {}", file.version())),
        MetadataKey::Encryption => return encryption(file),
        MetadataKey::Language => {
            return read::text(file, &file.root(), "Lang").filter(|language| !language.is_empty());
        }
        MetadataKey::Title => ("Title", "dc:title"),
        MetadataKey::Author => ("Author", "dc:creator"),
        MetadataKey::Subject => ("Subject", "dc:description"),
        MetadataKey::Keywords => ("Keywords", "pdf:Keywords"),
        MetadataKey::Creator => ("Creator", "xmp:CreatorTool"),
        MetadataKey::Producer => ("Producer", "pdf:Producer"),
        MetadataKey::CreationDate => ("CreationDate", "xmp:CreateDate"),
        MetadataKey::ModificationDate => ("ModDate", "xmp:ModifyDate"),
        _ => return None,
    };
    let is_date = matches!(
        key,
        MetadataKey::CreationDate | MetadataKey::ModificationDate
    );
    let info = file.get(file.trailer(), "Info");
    let stated = info
        .as_dict()
        .and_then(|info| read::text(file, info, info_key))
        .filter(|text| !text.trim().is_empty());
    let stated = if is_date {
        stated.and_then(|text| PdfDate::parse(&text)).map(rfc3339)
    } else {
        stated
    };
    stated.or_else(|| {
        let text = xmp_property(file, xmp_name)?;
        if is_date {
            xmp_date(&text).map(rfc3339)
        } else {
            Some(text)
        }
    })
}

/// Finds a property in the XMP packet of the document.
fn xmp_property(file: &File, name: &str) -> Option<String> {
    let Object::Stream(stream) = file.get(&file.root(), "Metadata") else {
        return None;
    };
    let packet = Document::parse_lenient(&file.stream_bytes(&stream).data);
    let root = packet.root()?;
    let text = match root.find(name) {
        Some(property) => {
            // Lists have one item for each author, or for each language, the default one first.
            let mut items = property.find_all("li").map(|item| item.text());
            match name {
                "dc:creator" => {
                    let items: Vec<String> = items.collect();
                    if items.is_empty() {
                        property.text()
                    } else {
                        items.join(", ")
                    }
                }
                _ => items.next().unwrap_or_else(|| property.text()),
            }
        }
        // Simple properties may also be attributes.
        None => root
            .descendants()
            .filter(|node| node.local_name() == "Description")
            .find_map(|node| node.attributes().find(|attribute| attribute.name() == name))?
            .value()
            .to_owned(),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Reads a date like `2026-12-25T09:30:00+01:00`, which may end early.
fn xmp_date(text: &str) -> Option<PdfDate> {
    let text = text.trim();
    let (date, time) = text.split_once('T').unwrap_or((text, ""));
    let zone = time.find(['Z', '+', '-']).unwrap_or(time.len());
    let (time, zone) = time.split_at(zone);
    let time = time.split('.').next().unwrap_or("");
    let digits = |text: &str| -> String { text.chars().filter(char::is_ascii_digit).collect() };
    let zone = zone.replace(':', "'");
    PdfDate::parse(&format!("D:{}{}{zone}", digits(date), digits(time)))
}

fn rfc3339(date: PdfDate) -> String {
    let zone = match date.utc_offset {
        // RFC 3339 writes an unknown offset this way.
        None => "-00:00".to_owned(),
        Some(0) => "Z".to_owned(),
        Some(minutes) => {
            let sign = if minutes < 0 { '-' } else { '+' };
            let minutes = minutes.unsigned_abs();
            format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
        }
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}",
        date.year, date.month, date.day, date.hour, date.minute, date.second
    )
}

/// Describes how the file is encrypted, such as `Standard, AES, 256 bits`.
fn encryption(file: &File) -> Option<String> {
    let encryption = file.get(file.trailer(), "Encrypt");
    let dict = encryption.as_dict()?;
    let handler = read::name(file, dict, "Filter")
        .map_or_else(|| "unknown handler".to_owned(), |name| name.to_string());
    let stated_bits = file.get(dict, "Length").as_int().unwrap_or(40);
    let (cipher, bits) = match file.get(dict, "V").as_int().unwrap_or(0) {
        1 => ("RC4", 40),
        2 | 3 => ("RC4", stated_bits),
        _ => {
            let filters = file.get(dict, "CF");
            let method = read::name(file, dict, "StmF")
                .and_then(|name| filters.as_dict()?.get_bytes(name.as_bytes()).cloned())
                .and_then(|filter| read::name(file, file.resolve(&filter).as_dict()?, "CFM"));
            match method.as_ref().map(|name| name.as_bytes()) {
                Some(b"V2") => ("RC4", 128),
                Some(b"AESV2") => ("AES", 128),
                Some(b"AESV3") => ("AES", 256),
                Some(b"AESV4") => ("AES-GCM", 256),
                _ => return Some(handler),
            }
        }
    };
    Some(format!("{handler}, {cipher}, {bits} bits"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::testing::{file_with, page_file, stream_object};

    #[test]
    fn dates_are_written_as_rfc_3339() {
        let date = |text| PdfDate::parse(text).map(rfc3339);
        assert_eq!(
            date("D:20261225093000+01'30").as_deref(),
            Some("2026-12-25T09:30:00+01:30")
        );
        assert_eq!(date("D:2026").as_deref(), Some("2026-01-01T00:00:00-00:00"));
        let xmp = |text| xmp_date(text).map(rfc3339);
        assert_eq!(
            xmp("2026-12-25T09:30:00.25-05:00").as_deref(),
            Some("2026-12-25T09:30:00-05:00")
        );
        assert_eq!(xmp("2026-12").as_deref(), Some("2026-12-01T00:00:00-00:00"));
        assert_eq!(
            xmp("2026-12-25T09:30Z").as_deref(),
            Some("2026-12-25T09:30:00Z")
        );
        assert_eq!(xmp("soon"), None);
    }

    #[test]
    fn metadata_falls_back_to_xmp() {
        let packet = "<x:xmpmeta xmlns:x='adobe:ns:meta/'>\
            <rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>\
            <rdf:Description xmlns:dc='http://purl.org/dc/elements/1.1/' \
            xmlns:xmp='http://ns.adobe.com/xap/1.0/' xmp:CreatorTool='Pen'>\
            <dc:creator><rdf:Seq><rdf:li>A</rdf:li><rdf:li>B</rdf:li></rdf:Seq></dc:creator>\
            <xmp:CreateDate>2026-12-25</xmp:CreateDate>\
            </rdf:Description></rdf:RDF></x:xmpmeta>";
        let file = file_with(
            "/Metadata 10 0 R /Lang (en-GB)",
            &[(10, &stream_object("", packet))],
        );
        let get = |key| metadata(&file, key);
        assert_eq!(get(MetadataKey::Author).as_deref(), Some("A, B"));
        assert_eq!(get(MetadataKey::Creator).as_deref(), Some("Pen"));
        assert_eq!(
            get(MetadataKey::CreationDate).as_deref(),
            Some("2026-12-25T00:00:00-00:00")
        );
        assert_eq!(get(MetadataKey::Language).as_deref(), Some("en-GB"));
        assert_eq!(get(MetadataKey::Format).as_deref(), Some("PDF 1.7"));
        assert_eq!(get(MetadataKey::Title), None);
        assert_eq!(get(MetadataKey::Encryption), None);
    }

    #[test]
    fn transitions_have_the_defaults_of_the_standard() {
        let file = page_file("", "/Dur 3 /Trans << /S /Blinds /Dm /V >>", &[]);
        let presentation = Presentation::read(&file, &file.page(0).expect("a page"));
        assert_eq!(presentation.display_time, Some(3.0));
        let transition = presentation.transition.expect("a transition");
        assert_eq!(transition.style, TransitionStyle::Blinds);
        assert_eq!(transition.axis, TransitionAxis::Vertical);
        assert_eq!(
            (transition.duration, transition.direction),
            (1.0, Some(0.0))
        );
    }
}
