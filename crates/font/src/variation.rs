//! Variable fonts: axes, named instances, and instances at any location.

use read_fonts::model::attribute::Attributes;
use read_fonts::types::{NameId, Tag};

use crate::Font;
use crate::font::Face;

/// One way a variable font can change, such as its weight.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct VariationAxis {
    /// The tag that names the axis in settings, such as `*b"wght"`.
    pub tag: [u8; 4],
    /// The name to show to people, empty if the font has none.
    pub name: String,
    /// The smallest value.
    pub min: f32,
    /// The value the font has by itself.
    pub default: f32,
    /// The largest value.
    pub max: f32,
    /// Whether the font asks programs not to show this axis.
    pub is_hidden: bool,
}

/// A location in the design space that the font's maker gave a name.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct NamedInstance {
    /// The style name, such as "Bold Condensed", empty if the font has none.
    pub name: String,
    /// The PostScript name of the instance.
    pub postscript_name: Option<String>,
    /// A value for each axis, ready for [`Font::with_variations`].
    pub settings: Vec<([u8; 4], f32)>,
}

impl Font {
    /// Returns the axes of a variable font, or none for a font that cannot vary.
    #[must_use]
    pub fn variation_axes(&self) -> Vec<VariationAxis> {
        let Face::Model(face) = self.face() else {
            return Vec::new();
        };
        let axes = face.font.axes();
        axes.iter()
            .map(|axis| VariationAxis {
                tag: axis.tag().to_be_bytes(),
                name: self.string(axis.name()).unwrap_or_default(),
                min: axis.min_value(),
                default: axis.default_value(),
                max: axis.max_value(),
                is_hidden: axis.is_hidden(),
            })
            .collect()
    }

    /// Returns the named instances of a variable font.
    #[must_use]
    pub fn named_instances(&self) -> Vec<NamedInstance> {
        let Face::Model(face) = self.face() else {
            return Vec::new();
        };
        let instances = face.font.named_instances();
        instances
            .iter()
            .map(|instance| NamedInstance {
                name: self.string(instance.subfamily_name()).unwrap_or_default(),
                postscript_name: instance.postscript_name().and_then(|id| self.string(id)),
                settings: instance
                    .variations()
                    .map(|variation| (variation.tag.to_be_bytes(), variation.value))
                    .collect(),
            })
            .collect()
    }

    /// Returns this font at another location of its design space.
    ///
    /// Axes that are not listed take their default value, values outside an axis are limited to it,
    /// and axes the font does not have are ignored. Artificial styles are kept.
    #[must_use]
    pub fn with_variations(&self, settings: &[([u8; 4], f32)]) -> Self {
        let Face::Model(face) = self.face() else {
            return self.clone();
        };
        if face.font.axes().is_empty() {
            return self.clone();
        }
        let settings = settings
            .iter()
            .filter(|(_, value)| value.is_finite())
            .map(|&(tag, value)| (Tag::from_be_bytes(tag), value));
        let attributes = Attributes::from_variations(&face.font, settings.clone());
        let instance = face.font.instance_builder().variations(settings).build();
        Self::from_model(instance, face.file.clone(), Some(attributes))
            .with_synthetic(self.synthetic())
    }

    fn string(&self, id: NameId) -> Option<String> {
        let Face::Model(face) = self.face() else {
            return None;
        };
        let name = face.font.names().get(id)?.english_or_first()?;
        Some(name.name().to_string())
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::TestFont;

    #[test]
    fn axes_and_instances_are_listed() {
        let mut fvar: Vec<u8> = Vec::new();
        for value in [1_u16, 0, 16, 2, 1, 20, 1, 8] {
            fvar.extend(value.to_be_bytes());
        }
        fvar.extend(b"wght");
        for value in [100_u16, 0, 400, 0, 900, 0, 0, 1] {
            fvar.extend(value.to_be_bytes());
        }
        for value in [1_u16, 0, 700, 0] {
            fvar.extend(value.to_be_bytes());
        }
        let mut variable = TestFont::squares("Weight", "a");
        variable.extra = vec![(*b"fvar", fvar)];
        let font = variable.font();

        let axes = font.variation_axes();
        assert_eq!(axes.len(), 1);
        assert_eq!((axes[0].tag, axes[0].name.as_str()), (*b"wght", "Weight"));
        assert_eq!(
            (axes[0].min, axes[0].default, axes[0].max),
            (100.0, 400.0, 900.0)
        );
        let instances = font.named_instances();
        assert_eq!(instances[0].settings, [(*b"wght", 700.0)]);

        let bold = font.with_variations(&instances[0].settings);
        assert!(bold.is_bold());
        assert_eq!(
            bold.outline(crate::GlyphId(1)),
            font.outline(crate::GlyphId(1))
        );
    }
}
