//! Converting all colors of a page to gray, RGB, or CMYK.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use rupdf_codec::encode_flate;
use rupdf_color::{ColorParams, ColorSpace, Converter, ExtraChannels};
use rupdf_core::{Point, Rect};
use rupdf_display::{
    ColorFunction, Image, ImageKind, ImageRequest, Mesh, MeshPart, MeshVertex, Raster,
    RasterSamples, ShadingKind,
};

use super::error::ContentError;
use super::operation::{Operation, PaintTarget};
use super::read;
use super::rewrite::{ContentFilter, FilterContext, ResourceKind, Step, StreamKind};
use super::state::CurrentColor;
use crate::resource::PaintSpace;
use crate::syntax::{Dict, Name, Object, Stream};

/// Samples of a function with one input.
const CURVE_SAMPLES: usize = 1024;

/// Samples in each direction of a function with two inputs.
const PLANE_SAMPLES: usize = 129;

/// The order in which files store the points of a tensor-product patch, as positions in a grid of
/// 4 rows (ISO 32000-2, 8.7.4.5.8).
const PATCH_ORDER: [usize; 16] = [0, 1, 2, 3, 7, 11, 15, 14, 13, 12, 8, 4, 5, 6, 10, 9];

const FLATE_LEVEL: u8 = 6;

/// The colors that a [`Recolorer`] produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetColors {
    /// `DeviceGray`
    Gray,
    /// `DeviceRGB`
    Rgb,
    /// `DeviceCMYK`
    Cmyk,
}

impl TargetColors {
    fn space(self) -> ColorSpace {
        match self {
            Self::Gray => ColorSpace::device_gray(),
            Self::Rgb => ColorSpace::device_rgb(),
            Self::Cmyk => ColorSpace::device_cmyk(),
        }
    }

    fn name(self) -> Object {
        Object::name(match self {
            Self::Gray => "DeviceGray",
            Self::Rgb => "DeviceRGB",
            Self::Cmyk => "DeviceCMYK",
        })
    }

    const fn components(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }

    fn operation(self, target: PaintTarget, color: &[f32]) -> Operation {
        let part = |index: usize| color.get(index).copied().unwrap_or(0.0);
        match self {
            Self::Gray => Operation::Gray(target, part(0)),
            Self::Rgb => Operation::Rgb(target, [part(0), part(1), part(2)]),
            Self::Cmyk => Operation::Cmyk(target, [part(0), part(1), part(2), part(3)]),
        }
    }
}

/// A [`ContentFilter`] that converts colors, images, shadings, and patterns to one color space.
///
/// Spot colors turn into their alternate color. Soft masks stay as they are, because they only
/// say how opaque something is. Transparency groups blend in the new space, which can change
/// blended colors a little. Images are stored without loss, so photos can take more room.
///
/// See [`rewrite_pages`](super::rewrite_pages) for how to use a filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recolorer {
    target: TargetColors,
}

impl Recolorer {
    /// Creates a filter that converts everything to `target`.
    #[must_use]
    pub const fn new(target: TargetColors) -> Self {
        Self { target }
    }

    /// Returns a converter that takes into account what device colors stand for on the page.
    fn converter(
        self,
        from: &ColorSpace,
        params: ColorParams,
        context: &FilterContext<'_>,
    ) -> Result<Converter, ContentError> {
        let defaults = context.default_color_spaces();
        let from = defaults.resolve(from);
        let to = defaults.resolve(&self.target.space());
        Converter::new(&from, &to, params)
            .map_err(|_| ContentError::Unsupported("a color space that is nested too deeply"))
    }

    fn convert(self, converter: &Converter, color: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0; self.target.components()];
        converter.convert(color, &mut out);
        out
    }

    /// Returns what sets the color that `operation` sets.
    fn color(
        self,
        target: PaintTarget,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        let state = context.state_after(operation);
        let color = state.color(target);
        if paints_nothing(color) {
            return Ok(Step::Keep);
        }
        let params = state.color_params(target);
        let below = match &color.space {
            PaintSpace::Color(space) => {
                let converter = self.converter(space, params, context)?;
                let converted = self.convert(&converter, &color.components);
                return Ok(Step::Replace(vec![
                    self.target.operation(target, &converted),
                ]));
            }
            PaintSpace::Pattern(below) => below,
        };

        // Uncolored patterns get their color in the space below the pattern space.
        let mut components: Arc<[f32]> = Arc::default();
        let space = match below {
            None => Name::new("Pattern"),
            Some(below) => {
                let converter = self.converter(below, params, context)?;
                components = self.convert(&converter, &color.components).into();
                let space = vec![Object::name("Pattern"), self.target.name()];
                context.add_resource(ResourceKind::ColorSpace, space.into())
            }
        };
        let mut out = vec![Operation::ColorSpace(target, space)];
        if let Some(pattern) = &color.pattern {
            let resolved = context.loader().file().resolve(&pattern.object);
            let mut name = pattern.name.clone();
            match &resolved {
                Object::Dict(dict) => {
                    components = Arc::default();
                    if let Some(new) = self.shading_pattern(&pattern.object, dict, context)? {
                        name = context.add_resource(ResourceKind::Pattern, new);
                    }
                }
                Object::Stream(cell) => {
                    let paint_type = context.loader().file().get(&cell.dict, "PaintType");
                    if !matches!(paint_type, Object::Int(2)) {
                        components = Arc::default();
                    }
                }
                _ => {}
            }
            out.push(Operation::Color {
                target,
                components,
                pattern: Some(name),
            });
        }
        Ok(Step::Replace(out))
    }

    fn shading_pattern(
        self,
        listed: &Object,
        pattern: &Arc<Dict>,
        context: &mut FilterContext<'_>,
    ) -> Result<Option<Object>, ContentError> {
        let Some(shading) = pattern.get("Shading") else {
            return Ok(None);
        };
        let variant = variant(context, pattern);
        let made = context.replace_once(listed, variant, |context| {
            let shading = self.shading(shading, context)?;
            let mut pattern = Dict::clone(pattern);
            pattern.set("Shading", shading);
            Ok(pattern.into())
        });
        usable(made, context)
    }

    fn shading(
        self,
        listed: &Object,
        context: &mut FilterContext<'_>,
    ) -> Result<Object, ContentError> {
        let resolved = context.loader().file().resolve(listed);
        let variant = variant(context, resolved.as_dict().unwrap_or(&Dict::new()));
        context.replace_once(listed, variant, |context| {
            self.new_shading(listed, &resolved, context)
        })
    }

    fn new_shading(
        self,
        listed: &Object,
        resolved: &Object,
        context: &mut FilterContext<'_>,
    ) -> Result<Object, ContentError> {
        let shading = context.loader().shading(listed, &context.resources())?;
        let params = context.state().color_params(PaintTarget::Fill);
        let converter = self.converter(&shading.space, params, context)?;
        let mut dict = resolved.as_dict().cloned().unwrap_or_default();
        dict.remove("CS");
        dict.set("ColorSpace", self.target.name());
        if let Some(background) = &shading.background {
            dict.set("Background", reals(&self.convert(&converter, background)));
        }
        let sampler = Sampler {
            recolorer: self,
            converter: &converter,
            inner: shading.space.components(),
        };
        let function = match &shading.kind {
            ShadingKind::Function { domain, color, .. } => sampler.plane(&**color, *domain),
            ShadingKind::Axial { domain, color, .. }
            | ShadingKind::Radial { domain, color, .. } => sampler.curve(&**color, *domain),
            ShadingKind::Mesh(mesh) => {
                let stream = self.mesh(mesh, dict, &converter, &sampler, context);
                return Ok(stream.into());
            }
        };
        let function = context.add_object(function);
        dict.set("Function", function);
        Ok(dict.into())
    }

    /// Writes a mesh as separate triangles (type 4) or tensor-product patches (type 7).
    ///
    /// shortcut: colors between the corners are blended in the new space, not the old one; split
    /// large parts if the difference is ever visible.
    fn mesh(
        self,
        mesh: &Mesh,
        mut dict: Dict,
        converter: &Converter,
        sampler: &Sampler<'_>,
        context: &mut FilterContext<'_>,
    ) -> Stream {
        let area = mesh.bounds();
        let is_valid = area.is_valid();
        let axis = |low: f32, high: f32| {
            if !is_valid {
                [0.0, 1.0]
            } else if high > low {
                [low, high]
            } else {
                [low, low + low.abs().max(1.0)]
            }
        };
        let (x, y) = (axis(area.x0, area.x1), axis(area.y0, area.y1));
        let mut decode = vec![x[0], x[1], y[0], y[1]];
        // With a function, corners have one value; it stays, and the function changes.
        let mut value = None;
        if let Some(color) = &mesh.color {
            let [low, high] = values(mesh);
            let high = if high > low { high } else { low + 1.0 };
            value = Some([low, high]);
            decode.extend([low, high]);
            let function = context.add_object(sampler.curve(&**color, [low, high]));
            dict.set("Function", function);
        } else {
            for _ in 0..self.target.components() {
                decode.extend([0.0, 1.0]);
            }
        }

        let mut data = Vec::new();
        let put_point = |data: &mut Vec<u8>, point: Point| {
            for (at, [low, high]) in [(point.x, x), (point.y, y)] {
                let (low, high) = (f64::from(low), f64::from(high));
                let part = (f64::from(at) - low) / (high - low);
                // Float casts saturate.
                let bits = (part * f64::from(u32::MAX)).round() as u32;
                data.extend_from_slice(&bits.to_be_bytes());
            }
        };
        let put_color = |data: &mut Vec<u8>, color: &[f32]| {
            if let Some([low, high]) = value {
                let at = color.first().copied().unwrap_or(0.0);
                put_part(data, (at - low) / (high - low));
            } else {
                for part in self.convert(converter, color) {
                    put_part(data, part);
                }
            }
        };
        let mut kind = 4;
        for part in mesh.parts.iter() {
            match part {
                MeshPart::Triangle(corners) => {
                    for MeshVertex { point, color } in corners {
                        data.push(0);
                        put_point(&mut data, *point);
                        put_color(&mut data, color);
                    }
                }
                MeshPart::Patch { points, colors } => {
                    // A shading has either triangles or patches.
                    kind = 7;
                    data.push(0);
                    for position in PATCH_ORDER {
                        put_point(&mut data, points[position]);
                    }
                    for color in colors.iter() {
                        put_color(&mut data, color);
                    }
                }
            }
        }
        dict.remove("VerticesPerRow");
        dict.set("ShadingType", kind);
        dict.set("BitsPerFlag", 8);
        dict.set("BitsPerCoordinate", 32);
        dict.set("BitsPerComponent", 16);
        dict.set("Decode", reals(&decode));
        packed(dict, &data)
    }

    fn image(
        self,
        listed: &Object,
        stream: &Arc<Stream>,
        context: &mut FilterContext<'_>,
    ) -> Result<Option<Object>, ContentError> {
        let Some((image, space)) = colored(stream, context)? else {
            return Ok(None);
        };
        let variant = variant(context, &stream.dict);
        let made = context.replace_once(listed, variant, |context| {
            Ok(self.new_image(stream, &image, &space, context)?.into())
        });
        usable(made, context)
    }

    fn inline_image(
        self,
        stream: &Arc<Stream>,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        let made = match colored(stream, context) {
            Ok(None) => return Ok(Step::Keep),
            Ok(Some((image, space))) => self.new_image(stream, &image, &space, context),
            Err(error) => Err(error),
        };
        let Some(new) = usable(made, context)? else {
            return Ok(Step::Keep);
        };
        let operation = if new.dict.contains_key("SMask") {
            // Inline images cannot have a mask.
            let object = context.add_object(new);
            Operation::XObject(context.add_resource(ResourceKind::XObject, object))
        } else {
            Operation::InlineImage(Arc::new(new))
        };
        Ok(Step::Replace(vec![operation]))
    }

    fn new_image(
        self,
        stream: &Stream,
        image: &Image,
        space: &ColorSpace,
        context: &mut FilterContext<'_>,
    ) -> Result<Stream, ContentError> {
        let loader = context.loader();
        let params = context.state().color_params(PaintTarget::Fill);
        let converter = self.converter(space, params, context)?;
        let request = ImageRequest {
            reduce: 0,
            limit: loader.limits().max_bitmap,
        };
        let raster = image.decode(request, context.cancel_token())?;
        let (data, alpha) = self.convert_raster(&converter, &raster, loader.limits().max_bitmap)?;
        let bits = match raster.samples {
            RasterSamples::Eight(_) => 8,
            RasterSamples::Sixteen(_) => 16,
        };

        let mut dict = stream.dict.clone();
        for key in ["Decode", "SMaskInData", "Alternates"] {
            dict.remove(key);
        }
        dict.set("Width", raster.width);
        dict.set("Height", raster.height);
        dict.set("BitsPerComponent", bits);
        dict.set("ColorSpace", self.target.name());
        if let Some(alpha) = alpha {
            // The color key or the image data told what is transparent.
            dict.remove("Mask");
            // This may have been an inline image.
            dict.set("Type", Object::name("XObject"));
            dict.set("Subtype", Object::name("Image"));
            let mut mask = Dict::new();
            mask.set("Type", Object::name("XObject"));
            mask.set("Subtype", Object::name("Image"));
            mask.set("Width", raster.width);
            mask.set("Height", raster.height);
            mask.set("BitsPerComponent", bits);
            mask.set("ColorSpace", Object::name("DeviceGray"));
            let mask = context.add_object(packed(mask, &alpha));
            dict.set("SMask", mask);
        } else if let Some(matte) = image.matte()
            && let Object::Stream(mask) = loader.file().get(&stream.dict, "SMask")
        {
            // shortcut: the image stays blended with its matte color, and both are converted, which
            // is not exact at soft edges; take the matte out first if that ever shows.
            let mut mask = Stream::clone(&mask);
            let matte = reals(&self.convert(&converter, matte));
            mask.dict.set("Matte", matte);
            let mask = context.add_object(mask);
            dict.set("SMask", mask);
        }
        Ok(packed(dict, &data))
    }

    /// Returns the bytes of the converted samples, and of the alpha samples if there are any.
    fn convert_raster(
        self,
        converter: &Converter,
        raster: &Raster,
        limit: usize,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), ContentError> {
        let count = (raster.width as usize)
            .checked_mul(raster.height as usize)
            .and_then(|pixels| pixels.checked_mul(self.target.components()))
            .filter(|count| *count <= limit / 2)
            .ok_or(ContentError::LimitExceeded("size of an image"))?;
        let extra = ExtraChannels {
            source: usize::from(raster.has_alpha),
            destination: 0,
        };
        let channels = usize::from(raster.components) + extra.source;
        Ok(match &raster.samples {
            RasterSamples::Eight(samples) => {
                let mut out = vec![0; count];
                converter.convert_pixels_8(samples, &mut out, extra);
                let alpha = raster
                    .has_alpha
                    .then(|| last_of_each(samples, channels).collect());
                (out, alpha)
            }
            RasterSamples::Sixteen(samples) => {
                let mut out = vec![0; count];
                converter.convert_pixels_16(samples, &mut out, extra);
                let bytes = |samples: &mut dyn Iterator<Item = u16>| -> Vec<u8> {
                    samples.flat_map(u16::to_be_bytes).collect()
                };
                let alpha = raster
                    .has_alpha
                    .then(|| bytes(&mut last_of_each(samples, channels)));
                (bytes(&mut out.into_iter()), alpha)
            }
        })
    }
}

impl ContentFilter for Recolorer {
    fn operation(
        &mut self,
        operation: &Operation,
        context: &mut FilterContext<'_>,
    ) -> Result<Step, ContentError> {
        if context.is_uncolored() {
            return Ok(Step::Keep);
        }
        if let Some(target) = operation.color_target() {
            return self.color(target, operation, context);
        }
        let file = context.loader().file();
        match operation {
            Operation::Shading(name) => {
                let Some(listed) = context.resource(ResourceKind::Shading, name) else {
                    return Ok(Step::Keep);
                };
                let made = self.shading(&listed, context);
                if let Some(new) = usable(made, context)? {
                    let name = context.add_resource(ResourceKind::Shading, new);
                    return Ok(Step::Replace(vec![Operation::Shading(name)]));
                }
            }
            Operation::XObject(name) => {
                let Some(listed) = context.resource(ResourceKind::XObject, name) else {
                    return Ok(Step::Keep);
                };
                if let Object::Stream(stream) = file.resolve(&listed)
                    && read::name(file, &stream.dict, "Subtype").is_some_and(|kind| kind == "Image")
                {
                    let made = self.image(&listed, &stream, context);
                    if let Some(new) = usable(made, context)?.flatten() {
                        let name = context.add_resource(ResourceKind::XObject, new);
                        return Ok(Step::Replace(vec![Operation::XObject(name)]));
                    }
                }
            }
            Operation::InlineImage(image) => return self.inline_image(image, context),
            _ => {}
        }
        Ok(Step::Keep)
    }

    fn enters(&self, kind: StreamKind) -> bool {
        kind != StreamKind::SoftMask
    }

    fn needs_position(&self) -> bool {
        false
    }

    fn dictionary(
        &mut self,
        dict: &mut Dict,
        context: &mut FilterContext<'_>,
    ) -> Result<(), ContentError> {
        if let Object::Dict(group) = context.loader().file().get(dict, "Group")
            && group.contains_key("CS")
        {
            let mut group = Dict::clone(&group);
            group.set("CS", self.target.name());
            dict.set("Group", group);
        }
        Ok(())
    }
}

/// Turns color functions into sampled functions for the new colors.
struct Sampler<'a> {
    recolorer: Recolorer,
    converter: &'a Converter,
    /// Components of the old color space.
    inner: usize,
}

impl Sampler<'_> {
    /// Samples a function with one input.
    ///
    /// shortcut: sharp color changes get as soft as one of 1,024 steps; sample finer around the
    /// bounds of stitched functions if that ever shows.
    fn curve(&self, color: &dyn ColorFunction, [low, high]: [f32; 2]) -> Stream {
        let step = (high - low) / (CURVE_SAMPLES - 1) as f32;
        let inputs = (0..CURVE_SAMPLES).map(|index| [low + step * index as f32, 0.0]);
        self.sample(color, inputs, 1, &[low, high], &[CURVE_SAMPLES])
    }

    /// Samples a function of x and y.
    fn plane(&self, color: &dyn ColorFunction, domain: Rect) -> Stream {
        let steps = (PLANE_SAMPLES - 1) as f32;
        let (x_step, y_step) = (domain.width() / steps, domain.height() / steps);
        // The first input changes fastest.
        let inputs = (0..PLANE_SAMPLES * PLANE_SAMPLES).map(|index| {
            let (row, column) = (index / PLANE_SAMPLES, index % PLANE_SAMPLES);
            [
                domain.x0 + x_step * column as f32,
                domain.y0 + y_step * row as f32,
            ]
        });
        let limits = [domain.x0, domain.x1, domain.y0, domain.y1];
        self.sample(color, inputs, 2, &limits, &[PLANE_SAMPLES; 2])
    }

    fn sample(
        &self,
        color: &dyn ColorFunction,
        inputs: impl Iterator<Item = [f32; 2]>,
        arity: usize,
        domain: &[f32],
        size: &[usize],
    ) -> Stream {
        let mut inner = vec![0.0; self.inner];
        let mut data = Vec::new();
        for input in inputs {
            color.eval(input.get(..arity).unwrap_or(&input), &mut inner);
            for part in self.recolorer.convert(self.converter, &inner) {
                put_part(&mut data, part);
            }
        }
        let mut dict = Dict::new();
        dict.set("FunctionType", 0);
        dict.set("Domain", reals(domain));
        let range = [0.0, 1.0].repeat(self.recolorer.target.components());
        dict.set("Range", reals(&range));
        // Both sizes are small constants.
        let size: Vec<Object> = size.iter().map(|size| Object::from(*size as i64)).collect();
        dict.set("Size", size);
        dict.set("BitsPerSample", 16);
        packed(dict, &data)
    }
}

/// Returns the lowest and highest function input at the corners of a mesh.
fn values(mesh: &Mesh) -> [f32; 2] {
    let corners = mesh.parts.iter().flat_map(|part| match part {
        MeshPart::Triangle(corners) => corners.iter().map(|corner| &corner.color).collect(),
        MeshPart::Patch { colors, .. } => colors.iter().collect::<Vec<_>>(),
    });
    let found = corners
        .filter_map(|color| color.first())
        .fold([f32::INFINITY, f32::NEG_INFINITY], |[low, high], value| {
            [low.min(*value), high.max(*value)]
        });
    if found[0] <= found[1] {
        found
    } else {
        [0.0, 1.0]
    }
}

/// Adds a number from 0 to 1 as 16 bits.
fn put_part(data: &mut Vec<u8>, part: f32) {
    // Float casts saturate.
    let bits = (part * f32::from(u16::MAX)).round() as u16;
    data.extend_from_slice(&bits.to_be_bytes());
}

fn reals(numbers: &[f32]) -> Vec<Object> {
    let real = |number: &f32| Object::from(f64::from(*number));
    numbers.iter().map(real).collect()
}

fn last_of_each<T: Copy>(samples: &[T], channels: usize) -> impl Iterator<Item = T> {
    samples
        .chunks_exact(channels.max(1))
        .filter_map(|pixel| pixel.last().copied())
}

/// Makes a compressed stream. Entries about how old data was stored go away.
fn packed(mut dict: Dict, data: &[u8]) -> Stream {
    for key in [
        "DecodeParms",
        "Length",
        "L",
        "DL",
        "F",
        "FFilter",
        "FDecodeParms",
    ] {
        dict.remove(key);
    }
    dict.set("Filter", Object::name("FlateDecode"));
    Stream::new(dict, encode_flate(data, FLATE_LEVEL))
}

/// Returns whether a color is an ink that never prints.
fn paints_nothing(color: &CurrentColor) -> bool {
    let inks = color.color_space().map_or(&[][..], ColorSpace::colorants);
    !inks.is_empty() && inks.iter().all(|ink| ink == "None")
}

/// Loads an image and returns it with its color space, or `None` if it is a stencil.
fn colored(
    stream: &Arc<Stream>,
    context: &FilterContext<'_>,
) -> Result<Option<(Image, ColorSpace)>, ContentError> {
    let image = context.loader().image(stream, &context.resources())?;
    let space = match image.kind() {
        ImageKind::Color(space) => space.clone(),
        ImageKind::Stencil => return Ok(None),
    };
    Ok(Some((image, space)))
}

/// Tells apart what an object turns into on pages with other meanings of color space names.
fn variant(context: &FilterContext<'_>, dict: &Dict) -> u64 {
    let defaults = context.default_color_spaces();
    let mut hasher = DefaultHasher::new();
    for space in [
        &defaults.gray,
        &defaults.rgb,
        &defaults.cmyk,
        &defaults.output_intent,
    ] {
        space.hash(&mut hasher);
    }
    let file = context.loader().file();
    let shading = file.get(dict, "Shading");
    for dict in [Some(dict), shading.as_dict()].into_iter().flatten() {
        // Such a name is looked up in the resources.
        if let Some(name) = read::name(file, dict, "ColorSpace")
            && let Some(space) = context.resource(ResourceKind::ColorSpace, &name)
        {
            // Direct objects of a file and their addresses last as long as the file.
            match &space {
                Object::Reference(id) => id.hash(&mut hasher),
                _ => (Arc::as_ptr(&context.resources()) as usize).hash(&mut hasher),
            }
        }
    }
    hasher.finish()
}

/// Returns `None` with a warning for a damaged resource, which stays as it is.
fn usable<T>(
    made: Result<T, ContentError>,
    context: &FilterContext<'_>,
) -> Result<Option<T>, ContentError> {
    match made {
        Ok(made) => Ok(Some(made)),
        Err(error @ (ContentError::Resource(_) | ContentError::Image(_))) => {
            let message = format!("colors are not converted: {error}");
            context.loader().diagnostics().warn(message);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
