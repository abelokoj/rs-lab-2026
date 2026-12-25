//! Finding out which fonts, images, and inks a page uses.

use std::collections::BTreeSet;
use std::sync::Arc;

use rupdf_color::{ColorSpace, ColorSpaceKind};
use rupdf_core::CancelToken;
use rupdf_display::{Image, ImageKind};

use super::error::ContentError;
use super::operation::{Operation, PaintTarget};
use super::read;
use super::rewrite::{ContentFilter, FilterContext, ResourceKind, Step, StreamKind, inspect_page};
use super::state::CurrentColor;
use crate::resource::{Loader, PdfFont};
use crate::syntax::{Dict, File, Object, Stream};

/// The names of the process inks.
const PROCESS_INKS: [&str; 4] = ["Cyan", "Magenta", "Yellow", "Black"];

/// A font and the characters shown in it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FontUsage {
    /// The font as the resources list it, usually a reference.
    pub object: Object,
    /// The loaded font, which knows its name.
    pub font: Arc<PdfFont>,
    /// Whether the file contains the glyphs of the font.
    pub is_embedded: bool,
    /// The character codes shown, also in invisible text.
    pub codes: BTreeSet<u32>,
    /// Character codes paired with their encoded byte lengths in the content stream.
    pub(crate) code_lengths: BTreeSet<(u32, u8)>,
    /// Resolved glyph identifiers drawn with this font.
    pub(crate) glyphs: BTreeSet<u32>,
}

/// An image that is drawn.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ImageUsage {
    /// The image as the resources list it, usually a reference. `None` for an inline image.
    pub object: Option<Object>,
    /// The stream with the data of the image.
    pub stream: Arc<Stream>,
    /// The size, color space, and masks.
    pub image: Image,
}

/// What a page and its annotations use. Everything is in the order of first use.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PageUsage {
    /// The fonts that show text.
    pub fonts: Vec<FontUsage>,
    /// The images, without their masks.
    pub images: Vec<ImageUsage>,
    /// The inks that something is painted with: process inks for CMYK and gray, and the names of
    /// spot colors. RGB and other colors that say nothing about inks are left out.
    pub inks: Vec<String>,
}

/// Returns the fonts, images, and inks that a page uses, also inside forms, patterns, glyphs, and
/// annotations. Hidden layers count too.
///
/// # Errors
///
/// Fails if there is no such page, a limit is reached, or `cancel` is cancelled.
pub fn page_usage(
    loader: &Loader,
    page: usize,
    cancel: &CancelToken,
) -> Result<PageUsage, ContentError> {
    let mut usage = PageUsage::default();
    inspect_page(loader, page, &mut usage, cancel)?;
    Ok(usage)
}

impl ContentFilter for PageUsage {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        let state = context.state();
        match operation {
            Operation::PaintPath(painting) => {
                if painting.fill().is_some() {
                    self.add_color(state.color(PaintTarget::Fill), context);
                }
                if painting.strokes() {
                    self.add_color(state.color(PaintTarget::Stroke), context);
                }
            }
            Operation::Shading(name) => {
                if let Some(shading) = context.resource(ResourceKind::Shading, name) {
                    self.add_shading(&shading, context);
                }
            }
            Operation::XObject(name) => {
                let listed = context.resource(ResourceKind::XObject, name);
                let file = context.loader().file();
                if let Some(listed) = listed
                    && let Object::Stream(stream) = file.resolve(&listed)
                    && read::name(file, &stream.dict, "Subtype").is_some_and(|kind| kind == "Image")
                {
                    self.add_image(Some(listed), &stream, context);
                }
            }
            Operation::InlineImage(stream) => self.add_image(None, stream, context),
            _ if operation.shows_text() => self.add_text(operation, context),
            _ => {}
        }
        Ok(Step::Keep)
    }

    fn needs_position(&self) -> bool {
        false
    }
}

impl PageUsage {
    fn add_text(&mut self, operation: &Operation, context: &FilterContext<'_>) {
        let state = context.state();
        let mut text = state.text.clone();
        let Some(font) = text.font.clone() else {
            return;
        };
        let known = self
            .fonts
            .iter()
            .position(|known| known.object == text.font_object);
        let at = known.unwrap_or_else(|| {
            self.fonts.push(FontUsage {
                object: text.font_object.clone(),
                is_embedded: is_embedded(context.loader().file(), &text.font_object),
                font: Arc::clone(&font),
                codes: BTreeSet::new(),
                code_lengths: BTreeSet::new(),
                glyphs: BTreeSet::new(),
            });
            self.fonts.len() - 1
        });
        if let Some(usage) = self.fonts.get_mut(at) {
            text.show(operation, |code, _| {
                usage.codes.insert(code.code);
                if let Ok(len) = u8::try_from(code.len) {
                    usage.code_lengths.insert((code.code, len));
                }
                if let Some(gid) = code.glyph {
                    usage.glyphs.insert(gid.0);
                }
            });
        }
        if text.mode.fills() {
            self.add_color(&state.fill, context);
        }
        if text.mode.strokes() {
            self.add_color(&state.stroke, context);
        }
    }

    fn add_image(
        &mut self,
        object: Option<Object>,
        stream: &Arc<Stream>,
        context: &FilterContext<'_>,
    ) {
        let image = match context.loader().image(stream, &context.resources()) {
            Ok(image) => image,
            Err(error) => {
                let message = format!("image: {error}");
                context.loader().diagnostics().warn(message);
                return;
            }
        };
        match image.kind() {
            ImageKind::Color(space) if context.kind() != StreamKind::SoftMask => {
                self.add_space(space, None);
            }
            ImageKind::Color(_) => {}
            ImageKind::Stencil => self.add_color(&context.state().fill, context),
        }
        let is_known = self
            .images
            .iter()
            .any(|known| object.is_some() && known.object == object);
        if !is_known {
            self.images.push(ImageUsage {
                object,
                stream: Arc::clone(stream),
                image,
            });
        }
    }

    fn add_shading(&mut self, shading: &Object, context: &FilterContext<'_>) {
        if context.kind() == StreamKind::SoftMask {
            return;
        }
        // Drawing warns about shadings that cannot be read.
        if let Ok(shading) = context.loader().shading(shading, &context.resources()) {
            self.add_space(&shading.space, None);
        }
    }

    fn add_color(&mut self, color: &CurrentColor, context: &FilterContext<'_>) {
        if color.is_inherited || context.kind() == StreamKind::SoftMask {
            // The color of the text, which counts where the text is shown, or soft mask coverage.
            return;
        }
        if let Some(pattern) = &color.pattern {
            let pattern = context.loader().file().resolve(&pattern.object);
            // The content of tiling patterns is looked at by itself.
            if let Object::Dict(pattern) = &pattern
                && let Some(shading) = pattern.get("Shading")
            {
                self.add_shading(shading, context);
            }
        } else if let Some(space) = color.color_space() {
            self.add_space(space, Some(&color.components));
        }
    }

    /// Adds the inks of a color, or of all colors of a space.
    fn add_space(&mut self, space: &ColorSpace, components: Option<&[f32]>) {
        let amount = |index: usize| {
            components.map_or(1.0, |components| {
                components.get(index).copied().unwrap_or(0.0)
            })
        };
        match space.kind() {
            ColorSpaceKind::Gray => {
                if components.is_none() || amount(0) < 1.0 {
                    self.add_ink("Black");
                }
            }
            ColorSpaceKind::Separation | ColorSpaceKind::DeviceN => {
                for (index, name) in space.colorants().iter().enumerate() {
                    if amount(index) > 0.0 && name != "None" {
                        self.add_ink(name);
                    }
                }
            }
            ColorSpaceKind::Indexed => {
                if let Some(base) = space.base() {
                    self.add_space(base, None);
                }
            }
            _ if space.is_cmyk() => {
                for (index, name) in PROCESS_INKS.into_iter().enumerate() {
                    if amount(index) > 0.0 {
                        self.add_ink(name);
                    }
                }
            }
            _ => {}
        }
    }

    fn add_ink(&mut self, name: &str) {
        if !self.inks.iter().any(|known| known == name) {
            self.inks.push(name.to_owned());
        }
    }
}

/// Returns whether a font dictionary leads to a font file, or draws the glyphs itself.
fn is_embedded(file: &File, font: &Object) -> bool {
    let font = file.resolve(font);
    let Some(font) = font.as_dict() else {
        return false;
    };
    let has_file = |font: &Dict| {
        let descriptor = file.get(font, "FontDescriptor");
        descriptor.as_dict().is_some_and(|descriptor| {
            ["FontFile", "FontFile2", "FontFile3"]
                .iter()
                .any(|key| file.get(descriptor, key).as_stream().is_some())
        })
    };
    if font.contains_key("CharProcs") || has_file(font) {
        return true;
    }
    let descendants = file.get(font, "DescendantFonts");
    let descendant = descendants.as_array().and_then(|fonts| fonts.first());
    let descendant = descendant.map(|descendant| file.resolve(descendant));
    descendant
        .as_ref()
        .and_then(Object::as_dict)
        .is_some_and(has_file)
}
