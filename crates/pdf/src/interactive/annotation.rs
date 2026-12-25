//! Reads annotations (ISO 32000-2, 12.5).

use rupdf_core::{Path, Point, Quad, Rect};
use rupdf_display::BlendMode;

use super::error::InteractiveError;
use super::read;
use super::rich::{Block, RichStyle, RichText};
use super::style::{
    AnnotationFlags, Border, BorderStyle, Color, DefaultAppearance, LineEnding, TextAlign,
};
use crate::syntax::{Dict, File, FileSpec, Name, ObjRef, Object, PdfDate};

/// Annotations read from one page.
const MAX_ANNOTATIONS: usize = 100_000;

/// Strokes of one ink annotation, and subpaths of one path.
const MAX_STROKES: usize = 100_000;

names! {
    /// The types of annotations in PDF 2.0.
    AnnotationKind {
        /// A note, shown as an icon.
        Text = "Text",
        /// A link.
        Link = "Link",
        /// Text on the page itself.
        FreeText = "FreeText",
        /// A straight line.
        Line = "Line",
        /// A rectangle.
        Square = "Square",
        /// An ellipse.
        Circle = "Circle",
        /// A closed shape of straight lines.
        Polygon = "Polygon",
        /// Joined straight lines.
        PolyLine = "PolyLine",
        /// Highlighted text.
        Highlight = "Highlight",
        /// Underlined text.
        Underline = "Underline",
        /// Text with a jagged line below.
        Squiggly = "Squiggly",
        /// Text with a line through it.
        StrikeOut = "StrikeOut",
        /// A mark where text is to be added.
        Caret = "Caret",
        /// A rubber stamp.
        Stamp = "Stamp",
        /// Strokes drawn by hand.
        Ink = "Ink",
        /// The window with the text of another annotation.
        Popup = "Popup",
        /// A file.
        FileAttachment = "FileAttachment",
        /// Recorded sound.
        Sound = "Sound",
        /// A movie.
        Movie = "Movie",
        /// A place where media is played.
        Screen = "Screen",
        /// The look of a form field.
        Widget = "Widget",
        /// A mark for the printer, such as a color bar.
        PrinterMark = "PrinterMark",
        /// Overlaps of inks.
        TrapNet = "TrapNet",
        /// Something printed at a fixed place, whatever the size of the page.
        Watermark = "Watermark",
        /// A three-dimensional picture.
        ThreeD = "3D",
        /// Content to be removed.
        Redact = "Redact",
        /// Notes about measurements on the page.
        Projection = "Projection",
        /// Video, sound, or an interactive scene.
        RichMedia = "RichMedia",
    }
}

impl AnnotationKind {
    /// Returns whether this type is a markup annotation, which can have an author and replies.
    #[must_use]
    pub const fn is_markup(self) -> bool {
        matches!(
            self,
            Self::Text
                | Self::FreeText
                | Self::Line
                | Self::Square
                | Self::Circle
                | Self::Polygon
                | Self::PolyLine
                | Self::Highlight
                | Self::Underline
                | Self::Squiggly
                | Self::StrikeOut
                | Self::Caret
                | Self::Stamp
                | Self::Ink
                | Self::FileAttachment
                | Self::Sound
                | Self::Redact
                | Self::Projection
        )
    }

    /// Returns whether this type marks text with quadrilaterals.
    #[must_use]
    pub const fn is_text_markup(self) -> bool {
        matches!(
            self,
            Self::Highlight | Self::Underline | Self::Squiggly | Self::StrikeOut
        )
    }
}

/// How an annotation belongs to the one it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReplyType {
    /// It is an answer.
    Reply,
    /// Both are parts of one annotation, such as a caret with struck-out text.
    Group,
}

names! {
    /// What a reviewer thinks of an annotation.
    ReviewState {
        /// The comment is marked.
        Marked = "Marked",
        /// The comment is not marked.
        Unmarked = "Unmarked",
        /// The reviewer agrees.
        Accepted = "Accepted",
        /// The reviewer disagrees.
        Rejected = "Rejected",
        /// The reviewer took it back.
        Cancelled = "Cancelled",
        /// The change was made.
        Completed = "Completed",
        /// No state.
        None = "None",
    }
}

impl ReviewState {
    /// Returns the name of the state model, `Marked` or `Review`.
    #[must_use]
    pub const fn model(self) -> &'static str {
        match self {
            Self::Marked | Self::Unmarked => "Marked",
            _ => "Review",
        }
    }
}

/// A reviewer's latest state for an annotation.
#[derive(Debug, Clone, PartialEq)]
pub struct Review {
    /// The name of the reviewer.
    pub author: String,
    /// The state.
    pub state: ReviewState,
    /// When it was set.
    pub modified: Option<PdfDate>,
}

/// Where the caption of a line annotation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CaptionPosition {
    /// In a gap of the line.
    #[default]
    Inline,
    /// Above the line.
    Top,
}

/// Extra parts of a line annotation, as on technical drawings.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LineDetails {
    /// The length of the leader lines from the end points to the line; negative for the other side.
    pub leader: f32,
    /// How far the leader lines go on beyond the line.
    pub leader_extension: f32,
    /// The space between the end points and the leader lines.
    pub leader_offset: f32,
    /// Where the contents are shown at the line, if they are.
    pub caption: Option<CaptionPosition>,
    /// How far the caption is moved along the line, and up from it.
    pub caption_offset: (f32, f32),
}

/// The recording of a sound annotation (ISO 32000-2, table 301).
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    /// Samples per second.
    pub rate: f32,
    /// The number of channels.
    pub channels: u32,
    /// Bits per sample of one channel.
    pub bits: u32,
    /// How samples are stored: `Raw`, `Signed`, `muLaw`, or `ALaw`.
    pub encoding: String,
    /// The samples.
    pub data: Vec<u8>,
}

/// An annotation of a page, in one snapshot of the file.
///
/// All coordinates are in the default user space of the page, where y points up. Use
/// [`PageGeometry::to_page`](rupdf_core::page_space::PageGeometry::to_page) to convert them.
#[derive(Debug, Clone)]
pub struct Annotation {
    file: File,
    page: usize,
    index: usize,
    id: Option<ObjRef>,
    dict: Dict,
}

/// Lists the annotations of a page, from back to front.
///
/// # Errors
///
/// Returns an error if there is no such page.
pub fn annotations(file: &File, page: usize) -> Result<Vec<Annotation>, InteractiveError> {
    let list = file.page(page)?;
    let list = file.get(list.dict(), "Annots");
    let items = list.as_array().unwrap_or_default();
    if items.len() > MAX_ANNOTATIONS {
        file.diagnostics()
            .warn(format!("page {} has too many annotations", page + 1));
    }
    let found = items.iter().take(MAX_ANNOTATIONS).enumerate();
    let found = found.filter_map(|(index, item)| {
        Some(Annotation {
            file: file.clone(),
            page,
            index,
            id: item.as_reference(),
            dict: file.resolve(item).as_dict()?.clone(),
        })
    });
    Ok(found.collect())
}

impl Annotation {
    /// Reads the annotation with this object, wherever it is.
    ///
    /// # Errors
    ///
    /// Returns an error if the object is no annotation on any page.
    pub fn find(file: &File, id: ObjRef) -> Result<Self, InteractiveError> {
        let object = file.object(id);
        let dict = object
            .as_dict()
            .filter(|dict| dict.contains_key("Subtype"))
            .ok_or(InteractiveError::NotAnAnnotation)?;
        let position = |page: usize| {
            let page = file.page(page).ok()?;
            let list = file.get(page.dict(), "Annots");
            let mut items = list.as_array()?.iter();
            items.position(|item| item.as_reference() == Some(id))
        };
        // The page that the annotation names is usually right, and quick to check.
        let stated = dict.get("P").and_then(Object::as_reference);
        let stated = stated.and_then(|stated| {
            (0..file.page_count())
                .find(|page| file.page(*page).is_ok_and(|page| page.id() == Some(stated)))
        });
        let (page, index) = stated
            .into_iter()
            .chain(0..file.page_count())
            .find_map(|page| Some((page, position(page)?)))
            .ok_or(InteractiveError::NotAnAnnotation)?;
        Ok(Self {
            file: file.clone(),
            page,
            index,
            id: Some(id),
            dict: dict.clone(),
        })
    }

    /// Wraps a dictionary, for reading its entries only.
    pub(super) fn from_dict(file: &File, id: Option<ObjRef>, dict: Dict) -> Self {
        Self {
            file: file.clone(),
            page: 0,
            index: 0,
            id,
            dict,
        }
    }

    /// Returns the file that this annotation was read from.
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.file
    }

    /// Returns the index of the page.
    #[must_use]
    pub const fn page(&self) -> usize {
        self.page
    }

    /// Returns the position in the list of the page.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Returns the object of the annotation, or `None` if it is stored inside the page.
    ///
    /// [`make_editable`](super::make_editable) gives every annotation an object.
    #[must_use]
    pub const fn id(&self) -> Option<ObjRef> {
        self.id
    }

    /// Returns the dictionary, with everything that has no method here.
    #[must_use]
    pub const fn dict(&self) -> &Dict {
        &self.dict
    }

    /// Returns the type, or `None` if it is not one of PDF 2.0.
    #[must_use]
    pub fn kind(&self) -> Option<AnnotationKind> {
        AnnotationKind::from_name(&self.subtype().to_text())
    }

    /// Returns the name of the type as stored.
    #[must_use]
    pub fn subtype(&self) -> Name {
        read::name(&self.file, &self.dict, "Subtype").unwrap_or_else(|| Name::new(""))
    }

    /// Returns the bounds.
    #[must_use]
    pub fn rect(&self) -> Rect {
        read::rect(&self.file, &self.dict, "Rect").unwrap_or_default()
    }

    /// Returns the bounds without the space that `/RD` reserves for borders and callout lines.
    #[must_use]
    pub fn inner_rect(&self) -> Rect {
        let rect = self.rect();
        let spaces = self.numbers("RD");
        let Some([left, bottom, right, top]) = spaces.first_chunk::<4>().copied() else {
            return rect;
        };
        let inner = Rect {
            x0: rect.x0 + left.max(0.0),
            y0: rect.y0 + bottom.max(0.0),
            x1: rect.x1 - right.max(0.0),
            y1: rect.y1 - top.max(0.0),
        };
        if inner.is_empty() { rect } else { inner }
    }

    fn numbers(&self, key: &str) -> Vec<f32> {
        self.dict
            .get(key)
            .map(|object| read::numbers(&self.file, object))
            .unwrap_or_default()
    }

    fn text(&self, key: &str) -> Option<String> {
        read::text(&self.file, &self.dict, key)
    }

    fn date(&self, key: &str) -> Option<PdfDate> {
        PdfDate::parse(&self.text(key)?)
    }

    /// Returns the text of the annotation, or a description of it.
    #[must_use]
    pub fn contents(&self) -> String {
        self.text("Contents").unwrap_or_default()
    }

    /// Returns the rich text exactly as stored.
    #[must_use]
    pub fn rich_contents(&self) -> Option<String> {
        self.text("RC")
    }

    /// Returns the rich text in the default style of the annotation.
    #[must_use]
    pub fn rich_text(&self) -> Option<RichText> {
        let text = self.rich_contents()?;
        Some(RichText::parse(&text, &self.default_style().0))
    }

    /// Returns the style of text that states none, from `/DA` and `/DS`.
    pub(super) fn default_style(&self) -> (RichStyle, Option<TextAlign>) {
        let appearance = self.default_appearance();
        let mut style = RichStyle {
            family: match appearance.font.as_str() {
                "Helv" | "HeBo" => "Helvetica".to_owned(),
                "TiRo" => "Times".to_owned(),
                "Cour" => "Courier".to_owned(),
                other => other.to_owned(),
            },
            size: if appearance.size > 0.0 {
                appearance.size
            } else {
                12.0
            },
            color: appearance.color,
            ..RichStyle::default()
        };
        let mut block = Block::default();
        if let Some(css) = self.text("DS") {
            style.apply(&css, &mut block);
        }
        (style, block.align)
    }

    /// Returns the flags.
    #[must_use]
    pub fn flags(&self) -> AnnotationFlags {
        AnnotationFlags::read(&self.file.get(&self.dict, "F"))
    }

    /// Returns the main color (`/C`), or `None` if none is stated.
    #[must_use]
    pub fn color(&self) -> Option<Color> {
        Color::read(&self.file, self.dict.get("C")?)
    }

    /// Returns the color inside the shape or line endings (`/IC`).
    #[must_use]
    pub fn interior_color(&self) -> Option<Color> {
        Color::read(&self.file, self.dict.get("IC")?)
    }

    /// Returns the opacity from 0 to 1.
    #[must_use]
    pub fn opacity(&self) -> f32 {
        read::number(&self.file, &self.dict, "CA").map_or(1.0, |opacity| opacity.clamp(0.0, 1.0))
    }

    /// Returns the blend mode, or `None` if none is stated or its name is unknown.
    #[must_use]
    pub fn blend_mode(&self) -> Option<BlendMode> {
        BlendMode::from_name(&read::name_text(&self.file, &self.dict, "BM")?)
    }

    /// Returns the border.
    #[must_use]
    pub fn border(&self) -> Border {
        let mut border = Border::read(&self.file, &self.dict);
        let states_border = self.dict.contains_key("BS") || self.dict.contains_key("Border");
        // Links without a border entry have none in practice, whatever the standard says.
        if !states_border && self.kind() == Some(AnnotationKind::Link) {
            border.width = 0.0;
        }
        if border.style == BorderStyle::Dashed && border.dash.is_empty() {
            border.dash = vec![3.0];
        }
        border
    }

    /// Returns the name that identifies the annotation on its page.
    #[must_use]
    pub fn name(&self) -> Option<String> {
        self.text("NM")
    }

    /// Returns when the annotation was last changed.
    #[must_use]
    pub fn modified(&self) -> Option<PdfDate> {
        self.date("M")
    }

    /// Returns when the annotation was created.
    #[must_use]
    pub fn created(&self) -> Option<PdfDate> {
        self.date("CreationDate")
    }

    /// Returns the author. Widgets use the same entry for the name of the field.
    #[must_use]
    pub fn author(&self) -> Option<String> {
        self.text("T")
    }

    /// Returns the subject.
    #[must_use]
    pub fn subject(&self) -> Option<String> {
        self.text("Subj")
    }

    /// Returns what the annotation is meant for, such as `FreeTextCallout`.
    #[must_use]
    pub fn intent(&self) -> Option<String> {
        read::name_text(&self.file, &self.dict, "IT")
    }

    /// Returns the language of the text, such as `en-US`.
    #[must_use]
    pub fn language(&self) -> Option<String> {
        self.text("Lang")
    }

    /// Returns the end points of a line.
    #[must_use]
    pub fn line(&self) -> Option<(Point, Point)> {
        let points = read::points(&self.numbers("L"));
        Some((*points.first()?, *points.get(1)?))
    }

    /// Returns the ends of a line, polyline, or callout; the start first.
    #[must_use]
    pub fn line_endings(&self) -> (LineEnding, LineEnding) {
        let ending = |object: &Object| {
            let object = self.file.resolve(object);
            LineEnding::from_name(&object.as_name()?.to_text())
        };
        match self.file.get(&self.dict, "LE") {
            Object::Array(ends) => {
                let end = |at: usize| ends.get(at).and_then(ending).unwrap_or(LineEnding::None);
                (end(0), end(1))
            }
            // Callouts have an end at their first point only.
            single => (
                ending(&single).unwrap_or(LineEnding::None),
                LineEnding::None,
            ),
        }
    }

    /// Returns the leader lines and caption of a line.
    #[must_use]
    pub fn line_details(&self) -> LineDetails {
        let number = |key| read::number(&self.file, &self.dict, key).unwrap_or(0.0);
        let has_caption = read::bool(&self.file, &self.dict, "Cap") == Some(true);
        let position = read::name(&self.file, &self.dict, "CP");
        let is_top = position.is_some_and(|position| position == "Top");
        let offset = self.numbers("CO");
        LineDetails {
            leader: number("LL"),
            leader_extension: number("LLE").max(0.0),
            leader_offset: number("LLO").max(0.0),
            caption: has_caption.then_some(if is_top {
                CaptionPosition::Top
            } else {
                CaptionPosition::Inline
            }),
            caption_offset: (
                offset.first().copied().unwrap_or(0.0),
                offset.get(1).copied().unwrap_or(0.0),
            ),
        }
    }

    /// Returns the two or three points of a callout line; the first is what it points at.
    #[must_use]
    pub fn callout(&self) -> Vec<Point> {
        let mut points = read::points(&self.numbers("CL"));
        points.truncate(3);
        if points.len() < 2 { Vec::new() } else { points }
    }

    /// Returns the marked areas of text markup, links, and redactions.
    ///
    /// The upper corners are those at the top of the letters.
    #[must_use]
    pub fn quads(&self) -> Vec<Quad> {
        let numbers = self.numbers("QuadPoints");
        numbers
            .as_chunks::<8>()
            .0
            .iter()
            .copied()
            .map(read_quad)
            .collect()
    }

    /// Returns the strokes of an ink annotation.
    #[must_use]
    pub fn ink(&self) -> Vec<Vec<Point>> {
        let list = self.file.get(&self.dict, "InkList");
        let strokes = list.as_array().unwrap_or_default().iter().take(MAX_STROKES);
        strokes
            .map(|stroke| read::points(&read::numbers(&self.file, stroke)))
            .filter(|stroke| !stroke.is_empty())
            .collect()
    }

    /// Returns the corners of a polygon or polyline.
    #[must_use]
    pub fn vertices(&self) -> Vec<Point> {
        read::points(&self.numbers("Vertices"))
    }

    /// Returns the outline of a PDF 2.0 polygon, polyline, or ink annotation with curves.
    #[must_use]
    pub fn path(&self) -> Option<Path> {
        let list = self.file.get(&self.dict, "Path");
        let mut path = Path::new();
        for (index, part) in list.as_array()?.iter().take(MAX_STROKES).enumerate() {
            let numbers = read::numbers(&self.file, part);
            match *read::points(&numbers).as_slice() {
                [point] if index == 0 => path.move_to(point),
                [point] => path.line_to(point),
                [a, b, end] => path.curve_to(a, b, end),
                _ => return None,
            };
        }
        (!path.is_empty()).then_some(path)
    }

    /// Returns the name of the icon, or of the kind of stamp.
    #[must_use]
    pub fn icon(&self) -> Option<String> {
        read::name_text(&self.file, &self.dict, "Name")
    }

    /// Returns the popup window of the annotation.
    #[must_use]
    pub fn popup(&self) -> Option<ObjRef> {
        read::reference(&self.dict, "Popup")
    }

    /// Returns the annotation that a popup window belongs to.
    #[must_use]
    pub fn parent(&self) -> Option<ObjRef> {
        read::reference(&self.dict, "Parent")
    }

    /// Returns whether a note or popup window is open at first.
    #[must_use]
    pub fn is_open(&self) -> bool {
        read::bool(&self.file, &self.dict, "Open") == Some(true)
    }

    /// Returns the annotation that this one answers, and how.
    #[must_use]
    pub fn reply_to(&self) -> Option<(ObjRef, ReplyType)> {
        let target = read::reference(&self.dict, "IRT")?;
        let kind = read::name(&self.file, &self.dict, "RT");
        let is_group = kind.is_some_and(|kind| kind == "Group");
        Some((
            target,
            if is_group {
                ReplyType::Group
            } else {
                ReplyType::Reply
            },
        ))
    }

    /// Returns the state that a reply sets for the annotation it answers.
    #[must_use]
    pub fn review_state(&self) -> Option<ReviewState> {
        let state = self.text("State")?;
        ReviewState::from_name(&state)
    }

    /// Returns the file of a file attachment, sound, movie, or similar annotation.
    #[must_use]
    pub fn attachment(&self) -> Option<FileSpec> {
        let read = |object: &Object| FileSpec::read(&self.file, object);
        if let Some(spec) = self.dict.get("FS") {
            return read(spec);
        }
        for key in ["Movie", "Sound"] {
            let details = self.file.get(&self.dict, key);
            if let Some(spec) = details.as_dict().and_then(|details| details.get("F")) {
                return read(spec);
            }
        }
        None
    }

    /// Returns the files that a rich media annotation holds, by their names.
    #[must_use]
    pub fn media_assets(&self) -> Vec<(String, FileSpec)> {
        let content = read::dict(&self.file, &self.dict, "RichMediaContent");
        let assets = self.file.get(&content, "Assets");
        let assets = crate::syntax::read_name_tree(&self.file, &assets).into_iter();
        assets
            .filter_map(|(name, spec)| Some((name.to_text(), FileSpec::read(&self.file, &spec)?)))
            .collect()
    }

    /// Returns the recording of a sound annotation.
    #[must_use]
    pub fn sound(&self) -> Option<Sound> {
        let object = self.file.get(&self.dict, "Sound");
        let stream = object.as_stream()?;
        let integer = |key: &str, default: u32| {
            let value = self.file.get(&stream.dict, key).as_int();
            value
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(default)
        };
        Some(Sound {
            rate: read::number(&self.file, &stream.dict, "R")?,
            channels: integer("C", 1),
            bits: integer("B", 8),
            encoding: read::name_text(&self.file, &stream.dict, "E")
                .unwrap_or_else(|| "Raw".to_owned()),
            data: self.file.stream_bytes(stream).data,
        })
    }

    /// Returns how far the content of free text or a stamp is turned counterclockwise, in degrees.
    #[must_use]
    pub fn rotation(&self) -> f32 {
        read::number(&self.file, &self.dict, "Rotate").unwrap_or(0.0) % 360.0
    }

    /// Returns the font, size, and color of free text or the overlay of a redaction.
    #[must_use]
    pub fn default_appearance(&self) -> DefaultAppearance {
        let text = self.file.get(&self.dict, "DA");
        let text = text.as_string();
        text.map_or_else(DefaultAppearance::default, |text| {
            DefaultAppearance::parse(text.as_bytes())
        })
    }

    /// Returns the alignment of free text or the overlay of a redaction.
    #[must_use]
    pub fn align(&self) -> TextAlign {
        TextAlign::from_quadding(&self.file.get(&self.dict, "Q"))
    }

    /// Returns the text shown in place of redacted content.
    #[must_use]
    pub fn overlay_text(&self) -> Option<String> {
        self.text("OverlayText")
    }

    /// Returns whether the overlay text is repeated to fill the area.
    #[must_use]
    pub fn repeats_overlay(&self) -> bool {
        read::bool(&self.file, &self.dict, "Repeat") == Some(true)
    }

    /// Returns the layer that the annotation belongs to.
    #[must_use]
    pub fn layer(&self) -> Option<ObjRef> {
        read::reference(&self.dict, "OC")
    }

    /// Returns the name of the current appearance state, such as `Off`.
    #[must_use]
    pub fn appearance_state(&self) -> Option<String> {
        read::name_text(&self.file, &self.dict, "AS")
    }

    /// Returns whether the file says how the annotation looks.
    #[must_use]
    pub fn has_appearance(&self) -> bool {
        let appearances = read::dict(&self.file, &self.dict, "AP");
        !self.file.get(&appearances, "N").is_null()
    }

    /// Lists the answers to this annotation on its page, without parts of a group or states.
    ///
    /// # Errors
    ///
    /// Returns an error if the page does not exist.
    pub fn replies(&self) -> Result<Vec<Self>, InteractiveError> {
        let mut found = annotations(&self.file, self.page)?;
        found.retain(|other| {
            self.id.is_some()
                && other.reply_to() == self.id.map(|id| (id, ReplyType::Reply))
                && !other.dict.contains_key("State")
        });
        Ok(found)
    }

    /// Lists the latest state that each reviewer set in a state model, `Review` or `Marked`.
    ///
    /// # Errors
    ///
    /// Returns an error if the page does not exist.
    pub fn reviews(&self, model: &str) -> Result<Vec<Review>, InteractiveError> {
        let all = annotations(&self.file, self.page)?;
        // A state either answers the annotation, or the reviewer's state before.
        let mut chain: Vec<ObjRef> = self.id.into_iter().collect();
        let mut found: Vec<Review> = Vec::new();
        for other in &all {
            let Some((target, _)) = other.reply_to() else {
                continue;
            };
            let Some(state) = other.review_state() else {
                continue;
            };
            if !chain.contains(&target) || state.model() != model {
                continue;
            }
            chain.extend(other.id);
            let review = Review {
                author: other.author().unwrap_or_default(),
                state,
                modified: other.modified(),
            };
            match found.iter_mut().find(|old| old.author == review.author) {
                Some(old) => *old = review,
                None => found.push(review),
            }
        }
        Ok(found)
    }
}

/// Finds the corners of a quadrilateral, whichever order the file has them in.
///
/// The standard asks for counterclockwise points, but Acrobat and almost everyone else write the
/// upper pair and then the lower pair.
fn read_quad(numbers: [f32; 8]) -> Quad {
    let [a, b, c, d] = [0, 2, 4, 6].map(|at| Point::new(numbers[at], numbers[at + 1]));
    let turn = |o: Point, p: Point, q: Point| (p.x - o.x) * (q.y - o.y) - (p.y - o.y) * (q.x - o.x);
    let turns = [turn(a, b, c), turn(b, c, d), turn(c, d, a), turn(d, a, b)];
    if turns.iter().all(|turn| *turn > 0.0) {
        Quad {
            ll: a,
            lr: b,
            ur: c,
            ul: d,
        }
    } else if turns.iter().all(|turn| *turn < 0.0) {
        Quad {
            ul: a,
            ur: b,
            lr: c,
            ll: d,
        }
    } else {
        Quad {
            ul: a,
            ur: b,
            ll: c,
            lr: d,
        }
    }
}

/// Writes quadrilaterals in the order that all readers understand.
pub(super) fn quad_array(quads: &[Quad]) -> Object {
    let points = quads
        .iter()
        .flat_map(|quad| [quad.ul, quad.ur, quad.ll, quad.lr]);
    read::point_array(&points.collect::<Vec<_>>())
}

/// Makes the quadrilateral of a rectangle in a space where y points up.
pub(super) fn upright_quad(rect: Rect) -> Quad {
    Quad {
        ul: Point::new(rect.x0, rect.y1),
        ur: Point::new(rect.x1, rect.y1),
        ll: Point::new(rect.x0, rect.y0),
        lr: Point::new(rect.x1, rect.y0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_orders_of_corners_are_understood() {
        let expected = upright_quad(Rect::new(0.0, 0.0, 9.0, 2.0));
        for numbers in [
            [0.0, 2.0, 9.0, 2.0, 0.0, 0.0, 9.0, 0.0],
            [0.0, 0.0, 9.0, 0.0, 9.0, 2.0, 0.0, 2.0],
            [0.0, 2.0, 9.0, 2.0, 9.0, 0.0, 0.0, 0.0],
        ] {
            assert_eq!(read_quad(numbers), expected);
        }
    }

    #[test]
    fn damaged_entries_get_defaults() {
        let mut dict = Dict::new();
        dict.set("Subtype", Object::name("Line"));
        dict.set("Rect", vec![Object::Int(1)]);
        dict.set("L", vec![Object::Int(1), Object::Int(2)]);
        dict.set("CA", 7);
        dict.set("LE", vec![Object::name("Circle")]);
        let annotation = Annotation::from_dict(&File::empty(), None, dict);
        assert_eq!(annotation.kind(), Some(AnnotationKind::Line));
        assert_eq!(annotation.rect(), Rect::default());
        assert_eq!(annotation.line(), None);
        assert_eq!(annotation.opacity(), 1.0);
        assert_eq!(
            annotation.line_endings(),
            (LineEnding::Circle, LineEnding::None)
        );
    }
}
