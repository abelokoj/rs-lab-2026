//! Colors, flags, borders, and other small types that annotations and fields share.

use std::fmt;

use rupdf_core::number::format_real;

use super::canvas::write_object;
use super::read;
use crate::syntax::{ContentItem, ContentParser, Dict, File, Name, Object};

/// Defines a set of independent bits.
macro_rules! flags {
    ($(#[$meta:meta])* $name:ident { $($(#[$flag_meta:meta])* $flag:ident = $bit:literal,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub struct $name(u32);

        impl $name {
            /// No flag.
            pub const NONE: Self = Self(0);
            $($(#[$flag_meta])* pub const $flag: Self = Self(1 << ($bit - 1));)*

            /// Makes the flags from the number that the file stores.
            #[must_use]
            pub const fn from_bits(bits: u32) -> Self {
                Self(bits)
            }

            /// Returns the number that the file stores.
            #[must_use]
            pub const fn bits(self) -> u32 {
                self.0
            }

            /// Returns whether every flag of `other` is set.
            #[must_use]
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }

            /// Returns these flags plus those of `other`.
            #[must_use]
            pub const fn with(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }

            /// Returns these flags minus those of `other`.
            #[must_use]
            pub const fn without(self, other: Self) -> Self {
                Self(self.0 & !other.0)
            }

            #[allow(dead_code)]
            pub(super) fn read(object: &Object) -> Self {
                // Some writers store the unsigned number as a negative one; both have these bits.
                Self(object.as_int().unwrap_or(0) as u32)
            }

            #[allow(dead_code)]
            pub(super) fn write(self) -> Object {
                Object::from(self.0)
            }
        }
    };
}

/// Defines an enum whose variants are names in the file.
macro_rules! names {
    ($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident = $text:literal,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)*
        }

        impl $name {
            /// Every value.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// Returns the name used in files.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            /// Finds a value by the name used in files.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($text => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

flags! {
    /// What an annotation does when shown, printed, or changed (ISO 32000-2, table 167).
    AnnotationFlags {
        /// Hidden if its type is unknown to the reader.
        INVISIBLE = 1,
        /// Neither shown nor printed.
        HIDDEN = 2,
        /// Printed.
        PRINT = 3,
        /// Keeps its size when the page is magnified.
        NO_ZOOM = 4,
        /// Stays upright when the page is rotated.
        NO_ROTATE = 5,
        /// Not shown on the screen.
        NO_VIEW = 6,
        /// Does not react to the user. Fields use [`FieldFlags::READ_ONLY`] instead.
        READ_ONLY = 7,
        /// Cannot be moved, changed, or deleted by the user.
        LOCKED = 8,
        /// Reverses [`Self::NO_VIEW`] while the pointer is over it.
        TOGGLE_NO_VIEW = 9,
        /// Its contents cannot be changed by the user.
        LOCKED_CONTENTS = 10,
    }
}

flags! {
    /// What a form field allows (ISO 32000-2, tables 227, 229, 231, and 233).
    ///
    /// Some bits mean different things in different types of fields.
    FieldFlags {
        /// The user cannot change the value.
        READ_ONLY = 1,
        /// The field needs a value before the form is submitted.
        REQUIRED = 2,
        /// The field is left out when the form is submitted.
        NO_EXPORT = 3,
        /// Text: more than one line.
        MULTILINE = 13,
        /// Text: shows a mark in place of each character.
        PASSWORD = 14,
        /// Radio buttons: one is always on.
        NO_TOGGLE_TO_OFF = 15,
        /// Button: radio buttons in place of a check box.
        RADIO = 16,
        /// Button: a push button, which has no value.
        PUSH_BUTTON = 17,
        /// Choice: a combo box in place of a list box.
        COMBO = 18,
        /// Combo box: the user may type a value that is not listed.
        EDIT = 19,
        /// Choice: the options are sorted.
        SORT = 20,
        /// Text: the value is the path of a file to submit.
        FILE_SELECT = 21,
        /// Choice: more than one option can be selected.
        MULTI_SELECT = 22,
        /// Text and combo box: no spelling check.
        DO_NOT_SPELL_CHECK = 23,
        /// Text: no more text than fits the field.
        DO_NOT_SCROLL = 24,
        /// Text: evenly spaced characters, as many as the maximum length.
        COMB = 25,
        /// Text: the value may be rich text.
        RICH_TEXT = 26,
        /// Radio buttons: those with the same state turn on and off together.
        RADIOS_IN_UNISON = 26,
        /// Choice: a new selection counts at once.
        COMMIT_ON_CHANGE = 27,
    }
}

names! {
    /// The end of a line (ISO 32000-2, table 179).
    LineEnding {
        /// Nothing.
        None = "None",
        /// A square, filled with the interior color.
        Square = "Square",
        /// A circle, filled with the interior color.
        Circle = "Circle",
        /// A diamond, filled with the interior color.
        Diamond = "Diamond",
        /// Two short lines that point outward.
        OpenArrow = "OpenArrow",
        /// A triangle that points outward, filled with the interior color.
        ClosedArrow = "ClosedArrow",
        /// A short line across the end.
        Butt = "Butt",
        /// Two short lines that point inward.
        ReversedOpenArrow = "ROpenArrow",
        /// A triangle that points inward, filled with the interior color.
        ReversedClosedArrow = "RClosedArrow",
        /// A short line across the end, 60 degrees from the main line.
        Slash = "Slash",
    }
}

names! {
    /// The line of a border.
    BorderStyle {
        /// An unbroken line.
        Solid = "S",
        /// Dashes.
        Dashed = "D",
        /// A raised edge.
        Beveled = "B",
        /// A sunken edge.
        Inset = "I",
        /// A line at the bottom only.
        Underline = "U",
    }
}

names! {
    /// How a widget or link reacts to being pressed.
    Highlight {
        /// It does not.
        None = "N",
        /// Its colors are inverted.
        Invert = "I",
        /// Its border is inverted.
        Outline = "O",
        /// It looks pushed down.
        Push = "P",
    }
}

/// How lines of text are aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TextAlign {
    /// At the left edge.
    #[default]
    Left,
    /// In the middle.
    Center,
    /// At the right edge.
    Right,
    /// At both edges, by widening spaces. Only rich text has this.
    Justify,
}

impl TextAlign {
    /// Reads the `/Q` entry of annotations and fields.
    pub(crate) fn from_quadding(object: &Object) -> Self {
        match object.as_int() {
            Some(1) => Self::Center,
            Some(2) => Self::Right,
            _ => Self::Left,
        }
    }

    pub(super) const fn quadding(self) -> i32 {
        match self {
            Self::Left | Self::Justify => 0,
            Self::Center => 1,
            Self::Right => 2,
        }
    }
}

/// A color of an annotation, with components from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Color {
    /// No color: nothing is drawn.
    Transparent,
    /// Gray, from black to white.
    Gray(f32),
    /// Red, green, and blue.
    Rgb([f32; 3]),
    /// Cyan, magenta, yellow, and black ink.
    Cmyk([f32; 4]),
}

impl Color {
    /// Black.
    pub const BLACK: Self = Self::Gray(0.0);
    /// White.
    pub const WHITE: Self = Self::Gray(1.0);

    /// Creates a color from red, green, and blue bytes.
    #[must_use]
    pub fn from_rgb8(red: u8, green: u8, blue: u8) -> Self {
        Self::Rgb([red, green, blue].map(|part| f32::from(part) / 255.0))
    }

    /// Makes a color from 0, 1, 3, or 4 components.
    #[must_use]
    pub fn from_components(components: &[f32]) -> Option<Self> {
        let part = |value: f32| value.clamp(0.0, 1.0);
        Some(match *components {
            [] => Self::Transparent,
            [gray] => Self::Gray(part(gray)),
            [r, g, b] => Self::Rgb([r, g, b].map(part)),
            [c, m, y, k] => Self::Cmyk([c, m, y, k].map(part)),
            _ => return None,
        })
    }

    /// Returns the components, as many as the color space has.
    #[must_use]
    pub fn components(&self) -> &[f32] {
        match self {
            Self::Transparent => &[],
            Self::Gray(gray) => std::slice::from_ref(gray),
            Self::Rgb(parts) => parts,
            Self::Cmyk(parts) => parts,
        }
    }

    /// Returns red, green, and blue, or `None` for no color. Inks are converted without a profile.
    #[must_use]
    pub fn to_rgb(self) -> Option<[f32; 3]> {
        Some(match self {
            Self::Transparent => return None,
            Self::Gray(gray) => [gray; 3],
            Self::Rgb(parts) => parts,
            Self::Cmyk([c, m, y, k]) => [c, m, y].map(|ink| (1.0 - ink) * (1.0 - k)),
        })
    }

    /// Returns whether nothing is drawn.
    #[must_use]
    pub const fn is_transparent(self) -> bool {
        matches!(self, Self::Transparent)
    }

    /// Mixes the color with black (`amount` below 0) or white (above 0).
    pub(super) fn shaded(self, amount: f32) -> Self {
        let Some(rgb) = self.to_rgb() else {
            return self;
        };
        let goal = if amount < 0.0 { 0.0 } else { 1.0 };
        let mix = |part: f32| (part + (goal - part) * amount.abs()).clamp(0.0, 1.0);
        match self {
            Self::Gray(gray) => Self::Gray(mix(gray)),
            _ => Self::Rgb(rgb.map(mix)),
        }
    }

    /// Returns black or white, whichever is easier to read on this color.
    pub(super) fn contrast(self) -> Self {
        let [r, g, b] = self.to_rgb().unwrap_or([1.0; 3]);
        if 0.3 * r + 0.59 * g + 0.11 * b > 0.5 {
            Self::BLACK
        } else {
            Self::WHITE
        }
    }

    pub(super) fn read(file: &File, object: &Object) -> Option<Self> {
        file.resolve(object).as_array()?;
        Self::from_components(&read::numbers(file, object))
    }

    pub(super) fn write(self) -> Object {
        read::array(self.components().iter().copied())
    }
}

/// What goes along the line of a border.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum BorderEffect {
    /// Nothing.
    #[default]
    None,
    /// A row of arcs, like a cloud. Usual intensities go from 0 to 2.
    Cloudy(f32),
}

/// The border of an annotation or field.
#[derive(Debug, Clone, PartialEq)]
pub struct Border {
    /// The width of the line in points; 0 for no border.
    pub width: f32,
    /// The kind of line.
    pub style: BorderStyle,
    /// The lengths of dashes and gaps, for [`BorderStyle::Dashed`].
    pub dash: Vec<f32>,
    /// What goes along the line.
    pub effect: BorderEffect,
}

impl Default for Border {
    fn default() -> Self {
        Self {
            width: 1.0,
            style: BorderStyle::Solid,
            dash: Vec::new(),
            effect: BorderEffect::None,
        }
    }
}

impl Border {
    /// Creates a solid border of this width.
    #[must_use]
    pub fn solid(width: f32) -> Self {
        Self {
            width,
            ..Self::default()
        }
    }

    pub(super) fn read(file: &File, annotation: &Dict) -> Self {
        /// Numbers of a dash pattern that are used.
        const MAX_DASH: usize = 32;
        let mut border = Self::default();
        let details = file.get(annotation, "BS");
        let dash = if let Some(details) = details.as_dict() {
            border.width = read::number(file, details, "W").unwrap_or(1.0);
            border.style = read::name_text(file, details, "S")
                .and_then(|name| BorderStyle::from_name(&name))
                .unwrap_or(BorderStyle::Solid);
            details.get("D").cloned()
        } else if let Some(parts) = file.get(annotation, "Border").as_array() {
            border.width = parts
                .get(2)
                .and_then(|width| read::real(&file.resolve(width)))
                .unwrap_or(1.0);
            let dash = parts.get(3).cloned();
            if dash.is_some() {
                border.style = BorderStyle::Dashed;
            }
            dash
        } else {
            None
        };
        border.width = border.width.max(0.0);
        if border.style == BorderStyle::Dashed {
            let dash = dash
                .map(|dash| read::numbers(file, &dash))
                .unwrap_or_default();
            border.dash = dash
                .into_iter()
                .map(|part| part.max(0.0))
                .take(MAX_DASH)
                .collect();
            if border.dash.iter().sum::<f32>() <= 0.0 {
                border.dash = vec![3.0];
            }
        }
        let effect = file.get(annotation, "BE");
        if let Some(effect) = effect.as_dict()
            && read::name(file, effect, "S").is_some_and(|style| style == "C")
        {
            let intensity = read::number(file, effect, "I").unwrap_or(0.0);
            border.effect = BorderEffect::Cloudy(intensity.clamp(0.0, 10.0));
        }
        border
    }

    /// Returns the values of `/BS` and `/BE`.
    pub(super) fn write(&self) -> (Object, Option<Object>) {
        let mut style = Dict::new();
        style.set("Type", Object::name("Border"));
        style.set("W", read::num(self.width.max(0.0)));
        style.set("S", Object::name(self.style.name()));
        if self.style == BorderStyle::Dashed && !self.dash.is_empty() {
            style.set("D", read::array(self.dash.iter().copied()));
        }
        let effect = match self.effect {
            BorderEffect::None => None,
            BorderEffect::Cloudy(intensity) => {
                let mut effect = Dict::new();
                effect.set("S", Object::name("C"));
                effect.set("I", read::num(intensity));
                Some(effect.into())
            }
        };
        (style.into(), effect)
    }
}

/// The font, size, and color of text in a field or free text annotation (`/DA`).
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultAppearance {
    /// The name of the font: a resource name such as `Helv`, or the name of a font.
    pub font: String,
    /// The size in points; 0 lets the text fit its box.
    pub size: f32,
    /// The color of the text.
    pub color: Color,
}

impl Default for DefaultAppearance {
    fn default() -> Self {
        Self {
            font: "Helv".to_owned(),
            size: 0.0,
            color: Color::BLACK,
        }
    }
}

impl DefaultAppearance {
    /// Reads the operators of a default appearance string. What is missing gets its default.
    #[must_use]
    pub fn parse(text: &[u8]) -> Self {
        let mut found = Self::default();
        for item in ContentParser::new(text, 8) {
            let ContentItem::Operation { operands, operator } = item else {
                continue;
            };
            match operator {
                b"Tf" => {
                    if let [.., Object::Name(font), size] = operands.as_slice() {
                        found.font = font.to_text().into_owned();
                        found.size = read::real(size).unwrap_or(0.0).abs();
                    }
                }
                b"g" | b"rg" | b"k" => {
                    let parts: Vec<f32> = operands.iter().filter_map(read::real).collect();
                    let color = Color::from_components(&parts);
                    if let Some(color) = color.filter(|color| !color.is_transparent()) {
                        found.color = color;
                    }
                }
                _ => {}
            }
        }
        found
    }

    pub(super) fn write(&self) -> Object {
        Object::String(self.to_string().into_bytes().into())
    }
}

impl fmt::Display for DefaultAppearance {
    /// Writes the string that a file stores.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut name = Vec::new();
        let font = Object::Name(Name::new(&self.font));
        write_object(&mut name, &font);
        let short = |value: f32| format_real((f64::from(value) * 1e4).round() / 1e4);
        f.write_str(&String::from_utf8_lossy(&name))?;
        write!(f, " {} Tf", short(self.size))?;
        for part in self.color.components() {
            write!(f, " {}", short(*part))?;
        }
        f.write_str(match self.color {
            Color::Transparent => "",
            Color::Gray(_) => " g",
            Color::Rgb(_) => " rg",
            Color::Cmyk(_) => " k",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_appearance_survives_a_round_trip() {
        let read = DefaultAppearance::parse(b"0.1 0.2 0.3 rg /He#20lv 12.5 Tf");
        assert_eq!(read.font, "He lv");
        assert_eq!(read.size, 12.5);
        assert_eq!(read.color, Color::Rgb([0.1, 0.2, 0.3]));
        let text = read.to_string();
        assert_eq!(text, "/He#20lv 12.5 Tf 0.1 0.2 0.3 rg");
        assert_eq!(DefaultAppearance::parse(text.as_bytes()), read);
        assert_eq!(
            DefaultAppearance::parse(b"garbage ]"),
            DefaultAppearance::default()
        );
    }

    #[test]
    fn flags_combine() {
        let flags = AnnotationFlags::PRINT.with(AnnotationFlags::LOCKED);
        assert_eq!(flags.bits(), 132);
        assert!(flags.contains(AnnotationFlags::PRINT));
        assert!(
            !flags
                .without(AnnotationFlags::PRINT)
                .contains(AnnotationFlags::PRINT)
        );
    }

    #[test]
    fn borders_read_both_forms() {
        let file = File::empty();
        let mut dict = Dict::new();
        let dash: Object = vec![Object::Int(2)].into();
        dict.set(
            "Border",
            vec![Object::Int(0), Object::Int(0), Object::Int(3), dash],
        );
        let old = Border::read(&file, &dict);
        assert_eq!((old.width, old.style), (3.0, BorderStyle::Dashed));
        assert_eq!(old.dash, [2.0]);
        let cloudy = Border {
            effect: BorderEffect::Cloudy(2.0),
            ..Border::solid(4.0)
        };
        let (style, effect) = cloudy.write();
        dict.set("BS", style);
        dict.set("BE", effect.expect("an effect"));
        assert_eq!(Border::read(&file, &dict), cloudy);
    }
}
