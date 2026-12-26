//! Files that a document refers to: style sheets, fonts, and images.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use rupdf_core::archive::Archive;
use rupdf_core::{Cache, Diagnostics, Limits, Matrix, Rect};
use rupdf_display::{DisplayList, DisplayListBuilder, Event, FillRule, Group, Interpolation};
use rupdf_font::{FallbackQuery, Font, FontLibrary, SyntheticStyle};

use super::css::sheet::unicode_ranges_contain;
use super::css::{FontFace, FontFamily, FontSource, FontStyle, PIXEL, Style};
use super::dom::{Dom, NodeId};
use crate::OpenOptions;
use crate::fixed::picture::Picture;
pub(crate) use crate::fixed::svg::NaturalSize;
use crate::fixed::svg::{self, SvgOptions};
use crate::fixed::uri;

/// Weights from which text without a bold font is made bolder.
const BOLD: f32 = 600.0;

/// Turns a reference into an address that does not depend on the file it was found in.
///
/// Paths in the archive then start with `/`. Web and `data:` addresses, and references to a place
/// in the same file, stay as they are.
pub(crate) fn resolve_reference(base: &str, reference: &str) -> String {
    let reference = reference.trim();
    if reference.is_empty() || reference.starts_with('#') {
        return reference.to_owned();
    }
    let Some(path) = uri::resolve(base, reference) else {
        return reference.to_owned();
    };
    let mut address = String::with_capacity(path.len() + 1);
    address.push('/');
    for c in path.chars() {
        match c {
            '%' => address.push_str("%25"),
            '#' => address.push_str("%23"),
            '?' => address.push_str("%3F"),
            c => address.push(c),
        }
    }
    if let (_, Some(fragment)) = uri::split_fragment(reference) {
        // Writing to a string cannot fail.
        let _ = write!(address, "#{fragment}");
    }
    address
}

/// An image that can be drawn at any size.
#[derive(Debug, Clone)]
pub(crate) enum Graphic {
    Picture(Picture),
    Drawing(Drawing),
}

/// An SVG image.
#[derive(Debug, Clone)]
pub(crate) struct Drawing {
    list: Arc<DisplayList>,
    /// The size of `list`, whose top left corner is the origin.
    size: (f32, f32),
    natural: NaturalSize,
}

impl Graphic {
    pub(crate) fn natural_size(&self) -> NaturalSize {
        match self {
            Self::Picture(picture) => {
                let (width, height) = picture.size();
                NaturalSize {
                    width: Some(width * PIXEL),
                    height: Some(height * PIXEL),
                    ratio: (width > 0.0 && height > 0.0).then_some(width / height),
                }
            }
            Self::Drawing(drawing) => drawing.natural,
        }
    }

    /// Draws the image into `area`, in coordinates that `transform` maps to the page.
    pub(crate) fn draw(
        &self,
        out: &mut DisplayListBuilder,
        area: Rect,
        transform: Matrix,
        interpolation: Interpolation,
    ) {
        if !(area.width() > 0.0 && area.height() > 0.0) {
            return;
        }
        match self {
            Self::Picture(picture) => {
                out.push(picture.event(area, transform, 1.0, interpolation));
            }
            Self::Drawing(drawing) => {
                let (width, height) = drawing.size;
                if !(width > 0.0 && height > 0.0) {
                    return;
                }
                let place = Matrix::scale(area.width() / width, area.height() / height)
                    .concat(Matrix::translate(area.x0, area.y0))
                    .concat(transform);
                let mut path = rupdf_core::Path::new();
                path.rect(area);
                out.push(Event::ClipPath {
                    path: Arc::new(path),
                    rule: FillRule::NonZero,
                    transform,
                });
                // Blending inside the drawing must not reach the page.
                out.push(Event::BeginGroup(Arc::new(Group {
                    area,
                    transform,
                    space: None,
                    isolated: true,
                    knockout: false,
                    blend_mode: rupdf_display::BlendMode::Normal,
                    alpha: 1.0,
                })));
                for event in drawing.list.events() {
                    out.push(event.transformed(place));
                }
                out.push(Event::EndGroup);
                out.push(Event::PopClip);
            }
        }
    }
}

/// The files of a document, shared by all its chapters and layouts.
#[derive(Debug)]
pub(crate) struct Resources {
    archive: Option<Arc<dyn Archive>>,
    pub(crate) library: Arc<FontLibrary>,
    pub(crate) limits: Limits,
    pub(crate) diagnostics: Diagnostics,
    options: OpenOptions,
    images: Cache<String, Graphic>,
    fonts: Mutex<HashMap<String, Option<Font>>>,
    /// Addresses that led to nothing, which are reported once.
    missing: Mutex<HashSet<String>>,
}

impl Resources {
    pub(crate) fn new(archive: Option<Arc<dyn Archive>>, options: &OpenOptions) -> Self {
        Self {
            archive: archive.or_else(|| options.resources.clone()),
            library: Arc::clone(&options.fonts),
            limits: options.limits,
            diagnostics: options.diagnostics.clone(),
            options: options.clone(),
            images: Cache::new(options.limits.max_cache),
            fonts: Mutex::new(HashMap::new()),
            missing: Mutex::new(HashSet::new()),
        }
    }

    /// Reads a file by an address from [`resolve_reference`]. Files that cannot be read are
    /// reported, except those on the web, which are never loaded.
    pub(crate) fn read(&self, address: &str) -> Option<Vec<u8>> {
        if let Some(data) = uri::data_uri(address) {
            return Some(data);
        }
        let limit = self.limits.max_decoded_stream;
        let data = uri::resolve("", address).and_then(|path| {
            let archive = self.archive.as_ref()?;
            match archive.read(&path, limit) {
                Ok(data) => Some(data),
                Err(error) => error.into_partial().filter(|data| !data.is_empty()),
            }
        });
        if data.is_none() {
            self.report_missing(address);
        }
        data
    }

    fn report_missing(&self, address: &str) {
        let shown: String = address.chars().take(200).collect();
        if self
            .missing
            .lock()
            .expect("lock poisoned")
            .insert(shown.clone())
        {
            self.diagnostics.warn(format!("missing file: {shown}"));
        }
    }

    /// Returns an image, or `None` if it is missing or unreadable.
    pub(crate) fn image(&self, address: &str) -> Option<Arc<Graphic>> {
        let (file, _) = uri::split_fragment(address);
        let file = if uri::data_uri(address).is_some() {
            address
        } else {
            file
        };
        if file.is_empty() {
            return None;
        }
        let key = file.to_owned();
        if let Some(known) = self.images.get(&key) {
            return Some(known);
        }
        if self.missing.lock().expect("lock poisoned").contains(&key) {
            return None;
        }
        let data = self.read(file)?;
        let cost = data.len() + 1024;
        let graphic = if is_svg(&data) {
            self.drawing(&data, file)
        } else {
            Picture::load(Arc::from(data), 0, None, &self.diagnostics)
                .map(Graphic::Picture)
                .ok()
        };
        match graphic {
            Some(graphic) => Some(self.images.insert(key, Arc::new(graphic), cost)),
            None => {
                self.report_missing(file);
                None
            }
        }
    }

    /// Reads an SVG file.
    fn drawing(&self, data: &[u8], address: &str) -> Option<Graphic> {
        let unpacked;
        let data = if crate::fixed::is_gzip(data) {
            unpacked = crate::fixed::gunzip(data, self.limits.max_decoded_stream).ok()?;
            unpacked.as_slice()
        } else {
            data
        };
        let document = rupdf_core::xml::Document::parse_lenient(data);
        let base = uri::resolve("", address).unwrap_or_default();
        Some(self.render_svg(&document, base, [0.0; 3]))
    }

    /// Returns the drawing of an `svg` element inside a document.
    ///
    /// `base` is the path of that document, and `color` the color of the text around the drawing.
    pub(crate) fn inline_drawing(
        &self,
        dom: &Dom,
        node: NodeId,
        base: &str,
        color: [f32; 3],
    ) -> Graphic {
        let text = svg_text(dom, node);
        let document = rupdf_core::xml::Document::parse_lenient(text.as_bytes());
        self.render_svg(&document, base.to_owned(), color)
    }

    fn render_svg(
        &self,
        document: &rupdf_core::xml::Document,
        base: String,
        color: [f32; 3],
    ) -> Graphic {
        let mut options = SvgOptions::from(&self.options);
        options.base = base;
        options.color = color;
        if let Some(archive) = &self.archive {
            options.resources = Some(Arc::clone(archive));
        }
        let list = svg::render(document, &options);
        let bounds = list.bounds();
        Graphic::Drawing(Drawing {
            size: (bounds.width(), bounds.height()),
            list: Arc::new(list),
            natural: svg::natural_size(document),
        })
    }

    /// Loads the font at an address, once.
    fn font_file(&self, address: &str) -> Option<Font> {
        if let Some(known) = self.fonts.lock().expect("lock poisoned").get(address) {
            return known.clone();
        }
        let font = self
            .read(address)
            .and_then(|data| match Font::from_bytes(Arc::from(data), 0) {
                Ok(font) => Some(font),
                Err(error) => {
                    self.diagnostics.warn(format!("unreadable font: {error}"));
                    None
                }
            });
        let mut fonts = self.fonts.lock().expect("lock poisoned");
        // Keep the first copy if another thread was faster, so that equal fonts have equal IDs.
        fonts.entry(address.to_owned()).or_insert(font).clone()
    }
}

fn is_svg(data: &[u8]) -> bool {
    if crate::fixed::is_gzip(data) {
        return true;
    }
    let head = String::from_utf8_lossy(data.get(..2048).unwrap_or(data));
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with('<') && head.contains("<svg") || head.starts_with("<?xml")
}

/// Writes an `svg` element as a document of its own.
fn svg_text(dom: &Dom, top: NodeId) -> String {
    let escape = |text: &str, out: &mut String| {
        for c in text.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                c => out.push(c),
            }
        }
    };
    let mut out = String::new();
    // Elements that are still open.
    let mut open: Vec<NodeId> = Vec::new();
    let mut next = Some(top);
    while let Some(node) = next {
        while let Some(&last) = open.last().filter(|&&last| dom.parent(node) != Some(last)) {
            if let Some(name) = dom.name(last) {
                let _ = write!(out, "</{name}>");
            }
            open.pop();
        }
        if let Some(element) = dom.element(node) {
            let _ = write!(out, "<{}", element.name);
            let mut has_link_prefix = false;
            for (name, value) in &element.attributes {
                if name.starts_with("xmlns") {
                    continue;
                }
                let is_link = name.starts_with("xlink:");
                if is_link && !has_link_prefix {
                    out.push_str(" xmlns:xlink=\"http://www.w3.org/1999/xlink\"");
                    has_link_prefix = true;
                }
                // Other prefixes have no declaration here.
                if !is_link && !name.starts_with("xml:") && name.contains(':') {
                    continue;
                }
                let _ = write!(out, " {name}=\"");
                escape(value, &mut out);
                out.push('"');
            }
            if node == top {
                out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
            }
            out.push('>');
            open.push(node);
        } else if let Some(text) = dom.own_text(node) {
            escape(text, &mut out);
        }
        next = dom.following(node, top);
    }
    for node in open.into_iter().rev() {
        if let Some(name) = dom.name(node) {
            let _ = write!(out, "</{name}>");
        }
    }
    out
}

/// A font selected for a style, paired with any `@font-face` `unicode-range` restriction.
#[derive(Debug, Clone)]
pub(crate) struct ChosenFont {
    pub(crate) font: Font,
    pub(crate) ranges: Arc<[(u32, u32)]>,
}

impl ChosenFont {
    fn unrestricted(font: Font) -> Self {
        Self {
            font,
            ranges: Arc::default(),
        }
    }

    pub(crate) fn covers(&self, c: char) -> bool {
        unicode_ranges_contain(&self.ranges, c) && self.font.glyph_for_char(c).is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FontKey {
    families: Arc<[FontFamily]>,
    weight: u16,
    stretch_tenths: u16,
    is_italic: bool,
}

/// The fonts of one chapter: those of its `@font-face` rules and those of the library.
#[derive(Debug)]
pub(crate) struct Fonts {
    faces: Vec<FontFace>,
    resources: Arc<Resources>,
    chosen: Mutex<HashMap<FontKey, Arc<[ChosenFont]>>>,
}

impl Fonts {
    pub(crate) fn new(faces: Vec<FontFace>, resources: Arc<Resources>) -> Self {
        Self {
            faces,
            resources,
            chosen: Mutex::new(HashMap::new()),
        }
    }

    fn key_for(style: &Style) -> FontKey {
        FontKey {
            families: Arc::clone(&style.font_family),
            weight: style.font_weight.clamp(1.0, 1000.0) as u16,
            stretch_tenths: (style.font_stretch.clamp(1.0, 1000.0) * 10.0).round() as u16,
            is_italic: style.font_style == FontStyle::Italic,
        }
    }

    /// Returns the fonts for a style, the preferred one first. The list is empty only if the
    /// library has no fonts at all.
    pub(crate) fn choose(&self, style: &Style) -> Arc<[ChosenFont]> {
        let key = Self::key_for(style);
        if let Some(known) = self.chosen.lock().expect("lock poisoned").get(&key) {
            return Arc::clone(known);
        }
        let mut fonts: Vec<ChosenFont> = Vec::new();
        for family in key.families.iter().take(32) {
            match family {
                FontFamily::Named(name) => {
                    let embedded = self.embedded(name, &key);
                    if embedded.is_empty() {
                        fonts.extend(
                            self.resources
                                .library
                                .find(name, &query(&key))
                                .map(ChosenFont::unrestricted),
                        );
                    } else {
                        fonts.extend(embedded);
                    }
                }
                family => fonts.extend(self.generic(family, &key).map(ChosenFont::unrestricted)),
            }
        }
        if fonts.is_empty() {
            fonts.extend(
                self.generic(&FontFamily::Serif, &key)
                    .map(ChosenFont::unrestricted),
            );
        }
        if fonts.is_empty() {
            fonts.extend(
                self.resources
                    .library
                    .fallback('a', &query(&key))
                    .map(ChosenFont::unrestricted),
            );
        }
        if fonts.is_empty() {
            self.resources
                .report_missing("fonts; the text is not shown");
        }
        let mut seen = HashSet::new();
        fonts.retain(|cf| seen.insert((cf.font.id(), Arc::clone(&cf.ranges))));
        let fonts: Arc<[ChosenFont]> = fonts
            .into_iter()
            .map(|cf| ChosenFont {
                font: imitated(cf.font, &key),
                ranges: cf.ranges,
            })
            .collect();
        // Another thread may have been faster; use its fonts, because the IDs of ours differ.
        let mut chosen = self.chosen.lock().expect("lock poisoned");
        Arc::clone(chosen.entry(key).or_insert(fonts))
    }

    /// Finds an unrestricted fallback font for characters outside every chosen `@font-face`
    /// `unicode-range`.
    pub(crate) fn fallback_font(&self, style: &Style, text: &str) -> Option<Font> {
        let key = Self::key_for(style);
        let fallback_query = Self::fallback_query(style);
        let found = text
            .chars()
            .find_map(|c| self.resources.library.fallback(c, &fallback_query))
            .or_else(|| self.generic(&FontFamily::Serif, &key))
            .or_else(|| self.resources.library.fallback('a', &fallback_query));
        found.map(|font| imitated(font, &key))
    }

    /// Returns the query for fonts that have characters which the chosen fonts lack.
    pub(crate) fn fallback_query(style: &Style) -> FallbackQuery {
        let generic = style
            .font_family
            .iter()
            .find(|family| !matches!(family, FontFamily::Named(_)));
        FallbackQuery {
            script: None,
            language: style.language.as_deref().map(str::to_owned),
            weight: style.font_weight.clamp(1.0, 1000.0) as u16,
            italic: style.font_style == FontStyle::Italic,
            serif: matches!(generic, None | Some(FontFamily::Serif)),
            monospace: matches!(generic, Some(FontFamily::Monospace)),
        }
    }

    pub(crate) fn library(&self) -> &FontLibrary {
        &self.resources.library
    }

    fn generic(&self, family: &FontFamily, key: &FontKey) -> Option<Font> {
        let is_bold = f32::from(key.weight) >= BOLD;
        let name = match (family, is_bold, key.is_italic) {
            (FontFamily::Monospace, false, false) => "Courier",
            (FontFamily::Monospace, true, false) => "Courier-Bold",
            (FontFamily::Monospace, false, true) => "Courier-Oblique",
            (FontFamily::Monospace, true, true) => "Courier-BoldOblique",
            (FontFamily::SansSerif, false, false) => "Helvetica",
            (FontFamily::SansSerif, true, false) => "Helvetica-Bold",
            (FontFamily::SansSerif, false, true) => "Helvetica-Oblique",
            (FontFamily::SansSerif, true, true) => "Helvetica-BoldOblique",
            (_, false, false) => "Times-Roman",
            (_, true, false) => "Times-Bold",
            (_, false, true) => "Times-Italic",
            (_, true, true) => "Times-BoldItalic",
        };
        self.resources.library.find(name, &query(key))
    }

    /// Returns the fonts of the `@font-face` rules for a family that fit best. There are several
    /// if the family is split by characters.
    fn embedded(&self, name: &str, key: &FontKey) -> Vec<ChosenFont> {
        let weight = f32::from(key.weight);
        let stretch = f32::from(key.stretch_tenths) / 10.0;
        let distance = |face: &FontFace| {
            let (min_s, max_s) = face.stretch;
            let stretch_off = if stretch < min_s {
                (min_s - stretch) + if stretch <= 100.0 { 0.0 } else { 500.0 }
            } else if stretch > max_s {
                (stretch - max_s) + if stretch > 100.0 { 0.0 } else { 500.0 }
            } else {
                0.0
            };
            let (least, most) = face.weight;
            let weight_off = if weight < least {
                // Bold text prefers heavier faces, light text lighter ones.
                (least - weight) + if weight > 500.0 { 0.0 } else { 100.0 }
            } else if weight > most {
                (weight - most) + if weight > 500.0 { 100.0 } else { 0.0 }
            } else {
                0.0
            };
            let italic_off = if face.is_italic == key.is_italic {
                0.0
            } else {
                2000.0
            };
            stretch_off * 100.0 + italic_off + weight_off
        };
        let mut faces: Vec<(f32, &FontFace)> = self
            .faces
            .iter()
            .filter(|face| face.family.eq_ignore_ascii_case(name))
            .map(|face| (distance(face), face))
            .collect();
        // The last rule for the same style wins.
        faces.reverse();
        faces.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        let mut fonts = Vec::new();
        let mut unrestricted_at = f32::INFINITY;
        for (distance, face) in faces.into_iter().take(64) {
            if distance > unrestricted_at {
                break;
            }
            let font = face.sources.iter().find_map(|source| match source {
                FontSource::Url(address) => self.resources.font_file(address),
                FontSource::Local(name) => self.resources.library.find(name, &query(key)),
            });
            if let Some(font) = font {
                if face.unicode_range.is_empty() {
                    unrestricted_at = unrestricted_at.min(distance);
                }
                fonts.push(ChosenFont {
                    font,
                    ranges: Arc::clone(&face.unicode_range),
                });
            }
        }
        fonts
    }
}

fn query(key: &FontKey) -> FallbackQuery {
    FallbackQuery {
        weight: key.weight,
        italic: key.is_italic,
        serif: key.families.last() == Some(&FontFamily::Serif),
        monospace: key.families.last() == Some(&FontFamily::Monospace),
        ..FallbackQuery::default()
    }
}

/// Makes a font bolder or slanted if it lacks the style asked for.
fn imitated(font: Font, key: &FontKey) -> Font {
    let embolden = f32::from(key.weight) >= BOLD && font.weight() < BOLD && !font.is_bold();
    let slant = key.is_italic && !font.is_italic();
    if !embolden && !slant {
        return font;
    }
    font.with_synthetic(SyntheticStyle {
        embolden: if embolden {
            SyntheticStyle::BOLD_STRENGTH
        } else {
            0.0
        },
        slant: if slant {
            SyntheticStyle::ITALIC_SLANT
        } else {
            0.0
        },
    })
}

#[cfg(test)]
mod tests {
    use rupdf_core::archive::MemoryArchive;

    use super::*;

    #[test]
    fn references_become_independent_of_their_file() {
        for (reference, address) in [
            ("a.png", "/text/a.png"),
            ("../img/b%20c.png", "/img/b c.png"),
            ("d%25.svg#x", "/text/d%25.svg#x"),
            ("#x", "#x"),
            ("https://example.org/", "https://example.org/"),
            ("data:,x", "data:,x"),
        ] {
            assert_eq!(resolve_reference("text/one.html", reference), address);
        }
    }

    #[test]
    fn files_are_read_and_missing_ones_reported_once() {
        let mut archive = MemoryArchive::new();
        archive.insert("img/a.txt", Vec::from(*b"hello"));
        let options = OpenOptions::default();
        let resources = Resources::new(Some(Arc::new(archive)), &options);
        assert_eq!(resources.read("/img/a.txt").as_deref(), Some(&b"hello"[..]));
        assert_eq!(resources.read("data:,x").as_deref(), Some(&b"x"[..]));
        assert!(resources.image("/none.png").is_none());
        assert!(resources.image("/none.png").is_none());
        assert_eq!(options.diagnostics.take().len(), 1);
    }

    #[test]
    fn inline_drawings_are_written_as_xml() {
        let dom =
            Dom::parse("<svg viewBox='0 0 1 1'><g><path d='M0 0'/></g><text>a&lt;b</text></svg>");
        let svg = dom.find(dom.root(), "svg", None).expect("it exists");
        let text = svg_text(&dom, svg);
        let document = rupdf_core::xml::Document::parse(text.as_bytes()).expect("well-formed");
        let root = document.root().expect("a root");
        let names: Vec<&str> = root.descendants().map(|node| node.name()).collect();
        assert!(names.contains(&"path"), "{text}");
        assert!(root.text().contains("a<b"));
    }
}
