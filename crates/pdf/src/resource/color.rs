//! PDF color spaces (ISO 32000-2, 8.6) and output intents (14.11.5).

use std::sync::Arc;

use rupdf_color::{
    ColorSpace, ColorSpaceKind, DefaultColorSpaces, DeviceNAttributes, IccProfile,
    ProcessColorants, TintTransform,
};

use super::ResourceError;
use super::function;
use super::loader::{Cached, Kind, Scope, WRONG_KIND};
use crate::syntax::{Dict, Name, Object};

/// Colorants of a `DeviceN` space; the limit of the PDF standard.
const MAX_COLORANTS: usize = 32;

/// Output intents looked at.
const MAX_INTENTS: usize = 32;

/// The bytes a color space without tables takes, roughly.
const SPACE_COST: usize = 1024;

/// What the current color of a page can be: a plain color, or a pattern.
#[derive(Debug, Clone, PartialEq)]
pub enum PaintSpace {
    /// A plain color space.
    Color(ColorSpace),
    /// The `Pattern` space, with the space in which uncolored tiling patterns get their color.
    Pattern(Option<ColorSpace>),
}

impl PaintSpace {
    /// Returns the color space, or the underlying space of a pattern space.
    ///
    /// # Errors
    ///
    /// Returns [`ResourceError::PatternSpace`] for `Pattern` without an underlying space.
    pub fn into_color(self) -> Result<ColorSpace, ResourceError> {
        match self {
            Self::Color(space) | Self::Pattern(Some(space)) => Ok(space),
            Self::Pattern(None) => Err(ResourceError::PatternSpace),
        }
    }
}

/// Loads a color space. Names are looked up in `resources` before the device spaces.
pub(super) fn load(
    scope: &Scope<'_>,
    object: &Object,
    resources: &Dict,
) -> Result<PaintSpace, ResourceError> {
    let resolved = scope.resolve(object);
    let Some(name) = resolved.as_name() else {
        return load_definition(scope, object, resources);
    };
    match find(scope, name, resources) {
        Some(space) => space,
        None => device_space(name).ok_or_else(|| unknown(name)),
    }
}

/// Loads the color space that another one builds on.
///
/// Device names come first here. Only then can the outer space be shared by pages with other
/// resources.
fn load_base(
    scope: &Scope<'_>,
    object: &Object,
    resources: &Dict,
) -> Result<ColorSpace, ResourceError> {
    let resolved = scope.resolve(object);
    let space = match resolved.as_name() {
        None => load_definition(scope, object, resources),
        Some(name) => match device_space(name) {
            Some(space) => Ok(space),
            None => find(scope, name, resources).unwrap_or_else(|| Err(unknown(name))),
        },
    };
    match space? {
        PaintSpace::Color(space) => Ok(space),
        PaintSpace::Pattern(_) => Err(ResourceError::Invalid("base color space")),
    }
}

/// Looks up a name in the resources. A name found there can only stand for a device space.
fn find(
    scope: &Scope<'_>,
    name: &Name,
    resources: &Dict,
) -> Option<Result<PaintSpace, ResourceError>> {
    let spaces = scope.get(resources, "ColorSpace");
    let value = spaces.as_dict()?.get_bytes(name.as_bytes())?;
    scope.mark_local();
    Some(match scope.resolve(value) {
        Object::Name(alias) => device_space(&alias).ok_or_else(|| unknown(&alias)),
        _ => load_definition(scope, value, resources),
    })
}

fn load_definition(
    scope: &Scope<'_>,
    object: &Object,
    resources: &Dict,
) -> Result<PaintSpace, ResourceError> {
    let loaded = scope.cached(Kind::ColorSpace, object, |scope, resolved| {
        let space = build(scope, resolved, resources)?;
        let table = match &space {
            PaintSpace::Color(space) => space.palette().map_or(0, |(_, table)| table.len()),
            PaintSpace::Pattern(_) => 0,
        };
        Ok((Cached::Space(space), SPACE_COST + table))
    })?;
    as_space(loaded)
}

fn as_space(cached: Cached) -> Result<PaintSpace, ResourceError> {
    match cached {
        Cached::Space(space) => Ok(space),
        _ => Err(WRONG_KIND),
    }
}

fn unknown(name: &Name) -> ResourceError {
    ResourceError::UnknownColorSpace(name.to_text().into_owned())
}

/// Returns the space a name alone stands for. The `Cal` names need parameters, and mean the
/// device spaces without them.
fn device_space(name: &Name) -> Option<PaintSpace> {
    Some(PaintSpace::Color(match name.as_bytes() {
        b"DeviceGray" | b"G" | b"CalGray" => ColorSpace::device_gray(),
        b"DeviceRGB" | b"RGB" | b"CalRGB" => ColorSpace::device_rgb(),
        b"DeviceCMYK" | b"CMYK" | b"CalCMYK" => ColorSpace::device_cmyk(),
        b"Pattern" => return Some(PaintSpace::Pattern(None)),
        _ => return None,
    }))
}

fn build(
    scope: &Scope<'_>,
    object: &Object,
    resources: &Dict,
) -> Result<PaintSpace, ResourceError> {
    let items = match object {
        Object::Array(items) => items,
        // Some files leave out the array around the profile.
        Object::Stream(_) => return Ok(PaintSpace::Color(icc_based(scope, object, resources)?)),
        Object::Null => return Err(ResourceError::Missing("color space")),
        _ => return Err(ResourceError::Invalid("color space")),
    };
    let item = |index: usize| items.get(index).unwrap_or(&Object::Null);
    let family = scope.resolve(item(0));
    let family = family
        .as_name()
        .ok_or(ResourceError::Invalid("color space"))?;
    let parameters = scope.resolve(item(1));
    let space = match (family.as_bytes(), parameters.as_dict()) {
        (b"CalGray", Some(dict)) => ColorSpace::cal_gray(
            white_point(scope, dict),
            black_point(scope, dict),
            scope.number(dict, "Gamma").unwrap_or(1.0),
        ),
        (b"CalRGB", Some(dict)) => ColorSpace::cal_rgb(
            white_point(scope, dict),
            black_point(scope, dict),
            scope.array(dict, "Gamma").unwrap_or([1.0; 3]),
            scope
                .array(dict, "Matrix")
                .unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
        ),
        (b"Lab", Some(dict)) => ColorSpace::lab(
            white_point(scope, dict),
            black_point(scope, dict),
            scope
                .array(dict, "Range")
                .unwrap_or([-100.0, 100.0, -100.0, 100.0]),
        ),
        (b"ICCBased", _) => icc_based(scope, item(1), resources)?,
        (b"Pattern", _) if !parameters.is_null() => {
            let base = load_base(scope, item(1), resources)?;
            return Ok(PaintSpace::Pattern(Some(base)));
        }
        (b"Indexed" | b"I", _) => indexed(scope, items, resources)?,
        (b"Separation", _) => {
            let name = colorant_name(&parameters).ok_or(ResourceError::Missing("colorant"))?;
            let alternate = load_base(scope, item(2), resources)?;
            let tint = tint_transform(scope, item(3), 1, &alternate);
            ColorSpace::separation(vec![name], alternate, tint)
        }
        (b"DeviceN" | b"NChannel", _) => device_n(scope, items, &parameters, resources)?,
        _ => return device_space(family).ok_or_else(|| unknown(family)),
    };
    Ok(PaintSpace::Color(space))
}

/// Returns the white point; the color space replaces an impossible one.
fn white_point(scope: &Scope<'_>, dict: &Dict) -> [f32; 3] {
    scope.array(dict, "WhitePoint").unwrap_or_default()
}

fn black_point(scope: &Scope<'_>, dict: &Dict) -> [f32; 3] {
    scope.array(dict, "BlackPoint").unwrap_or_default()
}

/// Loads an ICC profile stream. A profile that cannot be used is replaced by its alternate space
/// or the device space with as many components.
fn icc_based(
    scope: &Scope<'_>,
    object: &Object,
    resources: &Dict,
) -> Result<ColorSpace, ResourceError> {
    let loaded = scope.cached(Kind::Profile, object, |scope, resolved| {
        let stream = resolved
            .as_stream()
            .ok_or(ResourceError::Missing("ICC profile"))?;
        let data = scope.stream_bytes(stream);
        let count = scope
            .int(&stream.dict, "N")
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| (1..=15).contains(count));
        let count = match count {
            Some(count) => count,
            None => IccProfile::parse(&data)?.components(),
        };
        let space = match ColorSpace::from_icc(&data, count) {
            Ok(space) => {
                let profile = space.icc_profile();
                for warning in profile.iter().flat_map(|profile| profile.warnings()) {
                    scope.warn(format!("ICC profile: {warning}"));
                }
                space
            }
            Err(error) => {
                let alternate = stream.dict.get("Alternate");
                let alternate = alternate
                    .and_then(|alternate| load_base(scope, alternate, resources).ok())
                    .filter(|space| space.components() == count)
                    .or_else(|| device_for(count))
                    .ok_or_else(|| error.clone())?;
                scope.warn(format!("{error}; another color space replaces it"));
                alternate
            }
        };
        // Conversion keeps tables of its own that are larger than the profile.
        let cost = SPACE_COST + data.len().saturating_mul(4);
        Ok((Cached::Space(PaintSpace::Color(space)), cost))
    })?;
    as_space(loaded)?.into_color()
}

/// Returns the device space with `components` components.
pub(super) fn device_for(components: usize) -> Option<ColorSpace> {
    match components {
        1 => Some(ColorSpace::device_gray()),
        3 => Some(ColorSpace::device_rgb()),
        4 => Some(ColorSpace::device_cmyk()),
        _ => None,
    }
}

fn indexed(
    scope: &Scope<'_>,
    items: &[Object],
    resources: &Dict,
) -> Result<ColorSpace, ResourceError> {
    let [_, base, high, table, ..] = items else {
        return Err(ResourceError::Missing("table of an indexed color space"));
    };
    let base = load_base(scope, base, resources)?;
    if base.kind() == ColorSpaceKind::Indexed {
        return Err(ResourceError::Invalid("base color space"));
    }
    let high = scope.resolve(high).as_int().unwrap_or(255).clamp(0, 255) as u8;
    let mut table = match scope.resolve(table) {
        Object::String(table) => table.as_bytes().to_vec(),
        Object::Stream(stream) => scope.stream_bytes(&stream),
        _ => return Err(ResourceError::Missing("table of an indexed color space")),
    };
    let needed = (usize::from(high) + 1) * base.components();
    if table.len() < needed {
        scope.warn("the table of an indexed color space is too short");
    }
    table.truncate(needed);
    Ok(ColorSpace::indexed(base, high, table))
}

fn device_n(
    scope: &Scope<'_>,
    items: &[Object],
    names: &Object,
    resources: &Dict,
) -> Result<ColorSpace, ResourceError> {
    let names = names.as_array().ok_or(ResourceError::Missing("colorant"))?;
    if names.is_empty() {
        return Err(ResourceError::Missing("colorant"));
    }
    if names.len() > MAX_COLORANTS {
        return Err(ResourceError::LimitExceeded("colorants of a color space"));
    }
    // A colorant without a name still takes its place among the components.
    let names: Vec<String> = names
        .iter()
        .map(|name| colorant_name(&scope.resolve(name)).unwrap_or_else(|| "None".to_owned()))
        .collect();
    let alternate = items
        .get(2)
        .ok_or(ResourceError::Missing("alternate color space"))?;
    let alternate = load_base(scope, alternate, resources)?;
    let tint = items.get(3).unwrap_or(&Object::Null);
    let tint = tint_transform(scope, tint, names.len(), &alternate);
    let attributes = items.get(4).map(|attributes| scope.resolve(attributes));
    let attributes = attributes
        .as_ref()
        .and_then(Object::as_dict)
        .map(|dict| device_n_attributes(scope, dict, resources))
        .unwrap_or_default();
    Ok(ColorSpace::device_n(names, alternate, tint, attributes))
}

/// Reads the attributes of a `DeviceN` space, leaving out what is damaged.
fn device_n_attributes(scope: &Scope<'_>, dict: &Dict, resources: &Dict) -> DeviceNAttributes {
    let is_n_channel = scope
        .get(dict, "Subtype")
        .as_name()
        .is_some_and(|name| *name == "NChannel");
    let process = scope.get(dict, "Process");
    let process = process.as_dict().and_then(|process| {
        let space = load_base(scope, process.get("ColorSpace")?, resources).ok()?;
        let names = scope.get(process, "Components");
        let names: Vec<String> = names
            .as_array()?
            .iter()
            .take(MAX_COLORANTS)
            .filter_map(|name| colorant_name(&scope.resolve(name)))
            .collect();
        (names.len() == space.components()).then_some(ProcessColorants { space, names })
    });
    let colorants = scope.get(dict, "Colorants");
    let colorants = colorants
        .as_dict()
        .into_iter()
        .flat_map(Dict::iter)
        .take(MAX_COLORANTS)
        .filter_map(|(name, space)| {
            let space = load_base(scope, space, resources).ok()?;
            Some((name.to_text().into_owned(), space))
        })
        .collect();
    DeviceNAttributes {
        n_channel: is_n_channel,
        process,
        colorants,
    }
}

fn colorant_name(object: &Object) -> Option<String> {
    match object {
        Object::Name(name) => Some(name.to_text().into_owned()),
        Object::String(name) => Some(String::from_utf8_lossy(name.as_bytes()).into_owned()),
        _ => None,
    }
}

/// Loads the function of an ink space, or replaces it by a plain gray scale.
fn tint_transform(
    scope: &Scope<'_>,
    object: &Object,
    inks: usize,
    alternate: &ColorSpace,
) -> Arc<dyn TintTransform> {
    let is_identity = scope
        .resolve(object)
        .as_name()
        .is_some_and(|name| *name == "Identity");
    match function::load(scope, object) {
        Ok(function) if is_identity && inks == alternate.components() => function,
        Ok(function) if !is_identity && function.outputs() >= alternate.components() => function,
        result => {
            let reason = match result {
                Ok(_) => "too few outputs".to_owned(),
                Err(error) => error.to_string(),
            };
            scope.warn(format!("tint transform of a color space: {reason}"));
            Arc::new(InkAsGray {
                alternate: alternate.clone(),
            })
        }
    }
}

/// Stands in for a tint transform that cannot be used: more ink looks darker.
struct InkAsGray {
    alternate: ColorSpace,
}

impl TintTransform for InkAsGray {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let ink = input.iter().copied().fold(0.0, f32::max).min(1.0);
        output.fill(0.0);
        if self.alternate.is_cmyk() {
            if let Some(black) = output.last_mut() {
                *black = ink;
            }
        } else if self.alternate.kind() == ColorSpaceKind::Lab {
            if let Some(lightness) = output.first_mut() {
                *lightness = 100.0 * (1.0 - ink);
            }
        } else {
            output.fill(1.0 - ink);
        }
    }
}

/// Reads the spaces that replace device color, without an output intent.
pub(super) fn defaults(scope: &Scope<'_>, resources: &Dict) -> DefaultColorSpaces {
    let spaces = scope.get(resources, "ColorSpace");
    let Some(spaces) = spaces.as_dict() else {
        return DefaultColorSpaces::default();
    };
    let default = |key: &str, components: usize| {
        let object = spaces.get(key)?;
        match load_base(scope, object, resources) {
            Ok(space)
                if space.components() == components && space.kind() != ColorSpaceKind::Indexed =>
            {
                Some(space)
            }
            Ok(_) => {
                scope.warn(format!("{key} has the wrong number of components"));
                None
            }
            Err(error) => {
                scope.warn(format!("{key}: {error}"));
                None
            }
        }
    };
    DefaultColorSpaces {
        gray: default("DefaultGray", 1),
        rgb: default("DefaultRGB", 3),
        cmyk: default("DefaultCMYK", 4),
        output_intent: None,
    }
}

/// Returns the first usable profile among the output intents of a catalog or page.
pub(super) fn output_intent(scope: &Scope<'_>, dict: &Dict) -> Option<ColorSpace> {
    let intents = scope.get(dict, "OutputIntents");
    intents
        .as_array()?
        .iter()
        .take(MAX_INTENTS)
        .find_map(|intent| {
            let intent = scope.resolve(intent);
            let profile = intent.as_dict()?.get("DestOutputProfile")?;
            match icc_based(scope, profile, &Dict::new()) {
                // Without its profile, an output intent says nothing.
                Ok(space) => (space.kind() == ColorSpaceKind::Icc).then_some(space),
                Err(error) => {
                    scope.warn(format!("output intent: {error}"));
                    None
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use rupdf_color::IccVersion;

    use super::super::loader::testing::{dict, loader, loader_with, object, stream};
    use super::*;

    const TINT: &str = "<< /FunctionType 2 /Domain [0 1] /C0 [0 0 0 0] /C1 [0 1 1 0] /N 1 >>";

    fn space(source: &str) -> Result<ColorSpace, ResourceError> {
        loader().color_space(&object(source), &Dict::new())
    }

    fn kind(source: &str) -> ColorSpaceKind {
        space(source).expect("a color space").kind()
    }

    /// A stream with the profile of a calibrated gray space.
    fn gray_profile(entries: &str) -> Object {
        let profile = ColorSpace::cal_gray([0.0; 3], [0.0; 3], 1.8)
            .to_icc(IccVersion::V4)
            .expect("a profile");
        Object::Stream(stream(entries, &profile))
    }

    #[test]
    fn names_are_looked_up_in_the_resources_first() {
        let resources = dict("<< /ColorSpace << /CS0 /DeviceCMYK /DeviceRGB [/DeviceGray] >> >>");
        let loader = loader();
        let kind = |name: &str| {
            let space = loader.color_space(&Object::name(name), &resources);
            space.map(|space| space.kind())
        };
        assert_eq!(kind("CS0"), Ok(ColorSpaceKind::Cmyk));
        assert_eq!(kind("DeviceRGB"), Ok(ColorSpaceKind::Gray));
        assert_eq!(kind("G"), Ok(ColorSpaceKind::Gray));
        assert_eq!(
            kind("Nope"),
            Err(ResourceError::UnknownColorSpace("Nope".to_owned()))
        );
    }

    #[test]
    fn spaces_with_names_from_resources_are_not_shared() {
        let loader = loader();
        let indexed = object("[/Indexed /CS0 0 <00000000>]");
        let components = |base: &str| {
            let resources = dict(&format!("<< /ColorSpace << /CS0 {base} >> >>"));
            let space = loader.color_space(&indexed, &resources).expect("a space");
            space.base().map(ColorSpace::components)
        };
        assert_eq!(components("/DeviceRGB"), Some(3));
        assert_eq!(components("/DeviceCMYK"), Some(4));
    }

    #[test]
    fn cie_based_spaces() {
        let white = "/WhitePoint [0.95 1 1.09]";
        assert_eq!(
            kind(&format!("[/CalGray << {white} /Gamma 2.2 >>]")),
            ColorSpaceKind::CalGray
        );
        assert_eq!(
            kind(&format!("[/CalRGB << {white} >>]")),
            ColorSpaceKind::CalRgb
        );
        let lab = space(&format!("[/Lab << {white} /Range [-50 60 -70 80] >>]")).expect("Lab");
        assert_eq!(lab.component_range(1), (-50.0, 60.0));
        assert_eq!(lab.component_range(2), (-70.0, 80.0));
        assert_eq!(kind("[/CalCMYK << >>]"), ColorSpaceKind::Cmyk);
    }

    #[test]
    fn icc_profiles_and_their_replacements() {
        let broken = Object::Stream(stream("<< /N 3 /Alternate [/Lab << >>] >>", b"junk"));
        let plain = Object::Stream(stream("<< /N 4 >>", b"junk"));
        let (loader, [good, broken, plain]) =
            loader_with([gray_profile("<< /N 1 >>"), broken, plain]);
        let kind = |id| {
            let array = object(&format!("[/ICCBased {id}]"));
            let space = loader.color_space(&array, &Dict::new()).expect("a space");
            space.kind()
        };
        assert_eq!(kind(good), ColorSpaceKind::Icc);
        assert_eq!(kind(broken), ColorSpaceKind::Lab);
        assert_eq!(kind(plain), ColorSpaceKind::Cmyk);
        assert_eq!(loader.diagnostics().take().len(), 2);
    }

    #[test]
    fn a_profile_without_n_counts_its_own_channels() {
        let space = loader().color_space(&gray_profile("<< >>"), &Dict::new());
        assert_eq!(space.map(|space| space.components()), Ok(1));
    }

    #[test]
    fn color_tables() {
        let table = space("[/Indexed /DeviceRGB 1 <000000 FF0000 99>]").expect("a table");
        assert_eq!(table.palette(), Some((1, &[0, 0, 0, 255, 0, 0][..])));
        assert!(space("[/Indexed [/Indexed /DeviceRGB 0 <000000>] 0 <00>]").is_err());
        assert!(space("[/Indexed /Pattern 0 <00>]").is_err());
        assert!(space("[/Indexed /DeviceRGB 1]").is_err());
    }

    #[test]
    fn inks() {
        let spot = space(&format!("[/Separation /Red /DeviceCMYK {TINT}]")).expect("a spot color");
        assert_eq!(spot.kind(), ColorSpaceKind::Separation);
        assert_eq!(spot.colorants(), ["Red"]);
        let several = space(&format!(
            "[/DeviceN [/Cyan /Red] /DeviceCMYK {TINT} << /Subtype /NChannel \
             /Process << /ColorSpace /DeviceCMYK /Components [/Cyan /Magenta /Yellow /Black] >> \
             /Colorants << /Red [/Separation /Red /DeviceCMYK {TINT}] /Bad 7 >> >>]"
        ))
        .expect("several inks");
        assert_eq!(several.components(), 2);
        let attributes = several.attributes().expect("attributes");
        assert!(attributes.n_channel && attributes.process.is_some());
        assert_eq!(attributes.colorants.len(), 1);
    }

    #[test]
    fn a_broken_tint_transform_becomes_gray() {
        let loader = loader();
        let spot = object("[/Separation /Red /DeviceRGB << /FunctionType 9 >>]");
        assert!(loader.color_space(&spot, &Dict::new()).is_ok());
        assert_eq!(loader.diagnostics().take().len(), 1);
        let gray = InkAsGray {
            alternate: ColorSpace::device_cmyk(),
        };
        let mut out = [9.0; 4];
        gray.eval(&[0.25, 0.5], &mut out);
        assert_eq!(out, [0.0, 0.0, 0.0, 0.5]);
    }

    #[test]
    fn patterns() {
        let loader = loader();
        let paint = |source: &str| loader.paint_space(&object(source), &Dict::new());
        assert_eq!(paint("/Pattern"), Ok(PaintSpace::Pattern(None)));
        assert_eq!(paint("[/Pattern]"), Ok(PaintSpace::Pattern(None)));
        assert_eq!(
            paint("[/Pattern /DeviceRGB]"),
            Ok(PaintSpace::Pattern(Some(ColorSpace::device_rgb())))
        );
        assert_eq!(space("/Pattern"), Err(ResourceError::PatternSpace));
    }

    #[test]
    fn default_spaces_and_output_intents() {
        let (loader, [profile]) = loader_with([gray_profile("<< /N 1 >>")]);
        let resources = dict(
            "<< /ColorSpace << /DefaultRGB [/CalRGB << /WhitePoint [1 1 1] >>] \
             /DefaultGray /DeviceRGB >> >>",
        );
        let page = dict(&format!(
            "<< /OutputIntents [7 << /DestOutputProfile {profile} >>] >>"
        ));
        let defaults = loader.page_color_spaces(&page, &resources);
        let kind = |space: &Option<ColorSpace>| space.as_ref().map(ColorSpace::kind);
        assert_eq!(kind(&defaults.rgb), Some(ColorSpaceKind::CalRgb));
        assert_eq!(kind(&defaults.gray), None);
        assert_eq!(kind(&defaults.output_intent), Some(ColorSpaceKind::Icc));
        assert_eq!(loader.default_color_spaces(&resources).output_intent, None);
    }

    #[test]
    fn a_space_based_on_itself_is_an_error() {
        let resources = dict("<< /ColorSpace << /CS0 [/Indexed /CS0 0 <00>] >> >>");
        let space = loader().color_space(&Object::name("CS0"), &resources);
        assert!(space.is_err());
    }
}
