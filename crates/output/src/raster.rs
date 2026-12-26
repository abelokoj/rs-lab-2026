//! Draws pages as rows of pixels, for every format that stores pictures of pages.

mod files;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
use rupdf_color::{ColorSpace, SeparationBehavior, Separations};
use rupdf_core::options::Options;
use rupdf_core::{IntRect, Matrix, Rect};
use rupdf_display::{DisplayList, Event};
use rupdf_render::{
    AlphaChannel, AntiAliasing, Background, Bitmap, Depth, Dithering, Halftone, OverprintMode,
    Pixmap, PixmapError, RenderError, RenderOptions, Renderer, Screen, autowarp,
};

use crate::OutputError;
use crate::error::invalid;
use crate::pages::Context;
use crate::params::{take_choice, take_integer};

pub(crate) use files::{Encoding, writer};

/// Pages up to this many bytes are drawn in one piece.
const WHOLE_PAGE: usize = 64 << 20;
/// Bytes to aim for in each band of a larger page.
const BAND: usize = 16 << 20;
/// Smallest band the program picks by itself.
const MIN_BAND: u32 = 16;
/// Largest side of a page in pixels.
const MAX_SIDE: f64 = 16_777_216.0;
const MAX_RESOLUTION: f64 = 100_000.0;
/// Angles of the dot rows for cyan, magenta, yellow, and black.
const INK_ANGLES: [f32; 4] = [15.0, 75.0, 0.0, 45.0];

/// Colors of the pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Colors {
    Gray,
    Rgb,
    Cmyk,
    /// Black and white, one bit per pixel.
    Mono,
    /// CMYK in bytes that are either 0 or 255.
    MonoInks,
}

impl Colors {
    const fn name(self) -> &'static str {
        match self {
            Self::Gray => "gray",
            Self::Rgb => "rgb",
            Self::Cmyk | Self::MonoInks => "cmyk",
            Self::Mono => "mono",
        }
    }

    fn space(self) -> ColorSpace {
        match self {
            Self::Gray | Self::Mono => ColorSpace::device_gray(),
            Self::Rgb => ColorSpace::device_rgb(),
            Self::Cmyk | Self::MonoInks => ColorSpace::device_cmyk(),
        }
    }

    const fn is_bilevel(self) -> bool {
        matches!(self, Self::Mono | Self::MonoInks)
    }
}

/// What a format can store.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Abilities {
    /// Allowed colors. The first is used unless the options say otherwise.
    pub(crate) colors: &'static [Colors],
    pub(crate) alpha: bool,
    /// 16 bits per sample.
    pub(crate) deep: bool,
    /// Channels for spot colors, next to CMYK.
    pub(crate) spots: bool,
    /// Pixels per inch unless the options say otherwise.
    pub(crate) resolution: f32,
}

/// How black and white dots stand in for shades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DotShape {
    Ordered,
    Screen,
    Diffuse,
}

#[derive(Debug, Clone)]
enum Dots {
    Pattern(Halftone),
    Diffuse,
}

impl Dots {
    fn apply(&self, pixmap: &Pixmap) -> Result<Bitmap, PixmapError> {
        match self {
            Self::Pattern(halftone) => pixmap.to_bitmap(halftone),
            Self::Diffuse => pixmap.to_diffused_bitmap(),
        }
    }
}

/// Settings for drawing the pages of a document.
#[derive(Debug)]
pub(crate) struct Drawing {
    base: RenderOptions,
    colors: Colors,
    keep_spots: bool,
    /// Clockwise, in degrees.
    rotation: f32,
    resolution: (f64, f64),
    width: Option<u32>,
    height: Option<u32>,
    dots: DotShape,
    band: Option<u32>,
    /// Exponent `1.0 / gamma` applied to rendered process channels when `gamma != 1.0`.
    gamma_power: Option<f32>,
    /// Detects and perspective-rectifies a photographed page before encoding.
    autowarp: bool,
    /// Turns wide pages, for printers that feed paper by its short edge.
    is_upright: bool,
    /// Glyphs and images stay cached while pages are drawn the same way.
    last: Option<(Placement, Vec<String>, Renderer, Dots)>,
}

/// Where a page lies on the pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    transform: Matrix,
    width: u32,
    height: u32,
    resolution: (f32, f32),
}

impl Drawing {
    /// Reads the options that all raster formats share.
    pub(crate) fn take(
        options: &mut Options,
        context: &Context,
        abilities: Abilities,
    ) -> Result<Self, OutputError> {
        let colors = take_colors(options, abilities.colors)?;
        let mut base = context.render_options();
        base.space = colors.space();
        let expected = "yes or no; this format has no alpha";
        if options.take_bool("alpha")? == Some(true) {
            if !abilities.alpha || colors.is_bilevel() {
                return Err(invalid("alpha", "yes", expected));
            }
            base.alpha = AlphaChannel::Premultiplied;
            base.background = Background::Transparent;
        }
        let depths = [("8", Depth::Eight), ("16", Depth::Sixteen)];
        if let Some(depth) = take_choice(options, "depth", &depths, "8 or 16")? {
            if depth == Depth::Sixteen && (!abilities.deep || colors.is_bilevel()) {
                return Err(invalid("depth", "16", "8, the only depth of this format"));
            }
            base.depth = depth;
        }
        if let Some(edges) = take_edges(options, "graphics")? {
            base.anti_aliasing = edges;
            base.text_anti_aliasing = edges;
        }
        if let Some(edges) = take_edges(options, "text")? {
            base.text_anti_aliasing = edges;
        }
        if options.take_bool("dither")? == Some(true) {
            base.dithering = Dithering::On;
        }
        if let Some(overprint) = take_overprint(options)? {
            base.overprint = overprint;
        }
        let gamma_power = take_gamma_power(options)?;
        let autowarp = options.take_bool("autowarp")?.unwrap_or(false);
        let shapes = [
            ("ordered", DotShape::Ordered),
            ("screen", DotShape::Screen),
            ("diffuse", DotShape::Diffuse),
        ];
        let dots = take_choice(options, "halftone", &shapes, "ordered, screen, or diffuse")?;
        let keep_spots = options.take_bool("spots")?.unwrap_or(false);
        if keep_spots && !(abilities.spots && colors == Colors::Cmyk) {
            let expected = "no, unless colorspace=cmyk and the format is PAM, PSD, or TIFF";
            return Err(invalid("spots", "yes", expected));
        }
        let both = take_resolution(options, "resolution")?;
        let both = both.unwrap_or(f64::from(abilities.resolution));
        let across = take_resolution(options, "x-resolution")?.unwrap_or(both);
        let down = take_resolution(options, "y-resolution")?.unwrap_or(both);
        let side = "a number of pixels from 1 to 16777216";
        let rotation = options.take_number("rotate")?.unwrap_or(0.0);
        Ok(Self {
            base,
            colors,
            keep_spots,
            rotation: rotation.rem_euclid(360.0) as f32,
            resolution: (across, down),
            width: take_integer(options, "width", 1..=MAX_SIDE as u32, side)?,
            height: take_integer(options, "height", 1..=MAX_SIDE as u32, side)?,
            dots: dots.unwrap_or(DotShape::Ordered),
            band: take_integer(options, "band-height", 1..=u32::MAX, "a number of rows")?,
            gamma_power,
            autowarp,
            is_upright: false,
            last: None,
        })
    }

    /// Turns pages that are wider than high by 90 degrees.
    pub(crate) const fn set_upright(&mut self) {
        self.is_upright = true;
    }

    pub(crate) const fn colors(&self) -> Colors {
        self.colors
    }

    /// Works out the size of a page and prepares to draw it.
    pub(crate) fn prepare(&mut self, page: &DisplayList) -> Result<Job, OutputError> {
        let placement = self.place(page.bounds())?;
        let separations = if self.keep_spots {
            spots_of(page)
        } else {
            Separations::new()
        };
        let names: Vec<String> = separations.spots().map(|s| s.name().to_owned()).collect();
        let count = self.base.space.components() + names.len();
        let model = match self.colors {
            _ if !names.is_empty() => SampleModel::Other(count as u8),
            Colors::Gray | Colors::Mono => SampleModel::Gray,
            Colors::Rgb => SampleModel::Rgb,
            Colors::Cmyk | Colors::MonoInks => SampleModel::Cmyk,
        };
        let (renderer, dots) = match &self.last {
            Some((old, old_names, renderer, dots)) if *old == placement && *old_names == names => {
                (renderer.clone(), dots.clone())
            }
            _ => {
                let mut options = self.base.clone();
                options.transform = placement.transform;
                options.area = Some(IntRect::new(
                    0,
                    0,
                    placement.width as i32,
                    placement.height as i32,
                ));
                options.resolution = placement.resolution;
                options.separations = separations;
                let made = (Renderer::new(options), self.dots(placement.resolution.0));
                self.last = Some((placement, names, made.0.clone(), made.1.clone()));
                made
            }
        };
        let mut header = ImageData {
            width: placement.width,
            height: placement.height,
            bits_per_component: match (self.colors, self.base.depth) {
                (Colors::Mono, _) => 1,
                (_, Depth::Eight) => 8,
                (_, Depth::Sixteen) => 16,
            },
            model,
            alpha: match self.base.alpha {
                AlphaChannel::None => AlphaMode::None,
                AlphaChannel::Premultiplied => AlphaMode::Premultiplied,
            },
            stride: 0,
            data: Vec::new(),
            icc: None,
            dpi: Some(placement.resolution),
            orientation: 1,
        };
        header.stride = header.row_bytes();
        let prerendered = if self.autowarp {
            let mut pixmap = renderer.render(page)?;
            if let Some(warped) = autowarp(&pixmap).map_err(RenderError::from)? {
                pixmap = warped;
            }
            if let Some(power) = self.gamma_power {
                pixmap.gamma(power);
            }
            header.width = pixmap.width();
            header.height = pixmap.height();
            header.stride = header.row_bytes();
            Some(pixmap)
        } else {
            None
        };
        // One-bit pictures are drawn with one byte per sample first.
        let drawn = header.stride.max(header.width as usize);
        let whole = drawn.saturating_mul(header.height as usize);
        let band = match self.band {
            _ if prerendered.is_some() => header.height,
            _ if self.colors.is_bilevel() && self.dots == DotShape::Diffuse => header.height,
            Some(rows) => rows,
            None if whole <= WHOLE_PAGE => header.height,
            None => u32::try_from(BAND / drawn)
                .unwrap_or(u32::MAX)
                .max(MIN_BAND),
        };
        Ok(Job {
            header,
            renderer,
            dots,
            colors: self.colors,
            band,
            gamma_power: self.gamma_power,
            prerendered,
        })
    }

    fn place(&self, bounds: Rect) -> Result<Placement, OutputError> {
        if bounds.is_empty() || bounds.is_infinite() {
            return Err(OutputError::Unsupported("a page without a size"));
        }
        // Page space has y pointing down, so a positive angle turns clockwise.
        let mut turn = Matrix::rotate(self.rotation);
        let mut turned = turn.transform_rect(bounds);
        if self.is_upright && turned.width() > turned.height() {
            turn = Matrix::rotate(self.rotation - 90.0);
            turned = turn.transform_rect(bounds);
        }
        let (wide, high) = (f64::from(turned.width()), f64::from(turned.height()));
        let (mut across, mut down) = self.resolution;
        let mut size = (wide * across / 72.0, high * down / 72.0);
        let fit = match (self.width, self.height) {
            (None, None) => None,
            (Some(width), None) => Some(f64::from(width) / size.0),
            (None, Some(height)) => Some(f64::from(height) / size.1),
            (Some(width), Some(height)) => {
                Some((f64::from(width) / size.0).min(f64::from(height) / size.1))
            }
        };
        if let Some(scale) = fit {
            across *= scale;
            down *= scale;
            size = (size.0 * scale, size.1 * scale);
        }
        // Rounding errors must not add a pixel.
        let side = |length: f64| (length - 0.01).ceil().max(1.0);
        let (width, height) = (side(size.0), side(size.1));
        if !(width <= MAX_SIDE && height <= MAX_SIDE) {
            return Err(OutputError::LimitExceeded("page size in pixels"));
        }
        let transform = turn
            .concat(Matrix::translate(-turned.x0, -turned.y0))
            .concat(Matrix::scale((across / 72.0) as f32, (down / 72.0) as f32));
        Ok(Placement {
            transform,
            width: width as u32,
            height: height as u32,
            resolution: (across as f32, down as f32),
        })
    }

    fn dots(&self, resolution: f32) -> Dots {
        match self.dots {
            DotShape::Ordered => Dots::Pattern(Halftone::ordered()),
            DotShape::Diffuse => Dots::Diffuse,
            DotShape::Screen => {
                // About 50 rows of dots per inch at 300 pixels per inch, and 100 at 600.
                let lines_per_inch = (resolution / 6.0).clamp(20.0, 150.0);
                let screen = |angle| Screen {
                    lines_per_inch,
                    angle,
                };
                let screens = match self.colors {
                    Colors::MonoInks => INK_ANGLES.map(screen).to_vec(),
                    _ => vec![screen(45.0)],
                };
                Dots::Pattern(Halftone::screens(resolution, &screens))
            }
        }
    }
}

/// A page that is ready to be drawn.
pub(crate) struct Job {
    /// Describes the picture. It holds no samples.
    pub(crate) header: ImageData,
    renderer: Renderer,
    dots: Dots,
    colors: Colors,
    band: u32,
    gamma_power: Option<f32>,
    prerendered: Option<Pixmap>,
}

impl Job {
    /// Draws the page from top to bottom and passes on whole rows without gaps, in the layout of
    /// [`ImageData`].
    pub(crate) fn run(
        &self,
        page: &DisplayList,
        mut receive: impl FnMut(&[u8]) -> Result<(), OutputError>,
    ) -> Result<(), OutputError> {
        let mut rows = Vec::new();
        if let Some(pixmap) = &self.prerendered {
            self.pack(pixmap, &mut rows)?;
            return receive(&rows);
        }
        let mut failure = None;
        let result = self.renderer.render_bands(page, self.band, |mut pixmap| {
            if let Some(power) = self.gamma_power {
                pixmap.gamma(power);
            }
            rows.clear();
            self.pack(&pixmap, &mut rows)?;
            receive(&rows).map_err(|error| {
                failure = Some(error);
                RenderError::Cancelled
            })
        });
        match failure {
            Some(error) => Err(error),
            None => Ok(result?),
        }
    }

    /// Draws the whole page into memory.
    pub(crate) fn image(self, page: &DisplayList) -> Result<ImageData, OutputError> {
        let limit = self.renderer.options().limits.max_bitmap;
        let size = self
            .header
            .stride
            .checked_mul(self.header.height as usize)
            .filter(|size| *size <= limit)
            .ok_or(OutputError::LimitExceeded("picture in memory"))?;
        let mut data = Vec::with_capacity(size);
        self.run(page, |rows| {
            data.extend_from_slice(rows);
            Ok(())
        })?;
        Ok(ImageData {
            data,
            ..self.header
        })
    }

    fn pack(&self, pixmap: &Pixmap, rows: &mut Vec<u8>) -> Result<(), RenderError> {
        if self.colors.is_bilevel() {
            let bitmap = self.dots.apply(pixmap)?;
            if self.colors == Colors::Mono {
                rows.extend_from_slice(bitmap.data());
                return Ok(());
            }
            let samples = bitmap.width() as usize * bitmap.colorants();
            for row in bitmap.data().chunks_exact(bitmap.stride()) {
                let bits = row
                    .iter()
                    .flat_map(|byte| (0..8_u32).map(move |i| byte << i));
                rows.extend(
                    bits.take(samples)
                        .map(|bit| if bit >= 0x80 { 255 } else { 0 }),
                );
            }
            return Ok(());
        }
        let area = pixmap.area();
        for y in area.y0..area.y1 {
            if let Some(row) = pixmap.row_8(y) {
                rows.extend_from_slice(row);
            } else if let Some(row) = pixmap.row_16(y) {
                rows.extend(row.iter().flat_map(|sample| sample.to_be_bytes()));
            }
        }
        Ok(())
    }
}

/// Lists every spot color that a page paints with, so that each gets a channel.
fn spots_of(page: &DisplayList) -> Separations {
    let mut spots = Separations::new();
    let mut add = |space: &ColorSpace| spots.add_space(space, SeparationBehavior::Spot);
    for event in page.events() {
        match event {
            Event::FillPath { paint, .. }
            | Event::StrokePath { paint, .. }
            | Event::FillText { paint, .. }
            | Event::StrokeText { paint, .. }
            | Event::FillStencil { paint, .. } => add(&paint.space),
            Event::FillShading { shading, .. } => add(&shading.space),
            Event::FillImage { image, .. } => {
                if let Some(space) = image.color_space() {
                    add(space);
                }
            }
            _ => {}
        }
    }
    spots
}

fn take_colors(options: &mut Options, allowed: &'static [Colors]) -> Result<Colors, OutputError> {
    let Some(name) = options.take_string("colorspace") else {
        return Ok(allowed.first().copied().unwrap_or(Colors::Rgb));
    };
    let found = allowed.iter().find(|colors| colors.name() == name);
    found.copied().ok_or_else(|| {
        invalid(
            "colorspace",
            name,
            "gray, rgb, cmyk, or mono, as far as the format can hold it",
        )
    })
}

fn take_resolution(options: &mut Options, name: &str) -> Result<Option<f64>, OutputError> {
    match options.take_number(name)? {
        Some(value) if !(1.0..=MAX_RESOLUTION).contains(&value) => Err(invalid(
            name,
            value.to_string(),
            "a number of pixels per inch from 1 to 100000",
        )),
        value => Ok(value),
    }
}

fn take_edges(options: &mut Options, name: &str) -> Result<Option<AntiAliasing>, OutputError> {
    let Some(value) = options.take_string(name) else {
        return Ok(None);
    };
    let bits = value.strip_prefix("aa").and_then(|bits| bits.parse().ok());
    match (value.as_str(), bits) {
        ("cop", _) => Ok(Some(AntiAliasing::CenterOfPixel)),
        ("app", _) => Ok(Some(AntiAliasing::AnyPartOfPixel)),
        (_, Some(0)) => Ok(Some(AntiAliasing::Off)),
        (_, Some(8)) => Ok(Some(AntiAliasing::Full)),
        (_, Some(bits @ 1..=7)) => Ok(Some(AntiAliasing::Bits(bits))),
        _ => Err(invalid(name, value, "aa0 to aa8, cop, or app")),
    }
}

fn take_gamma_power(options: &mut Options) -> Result<Option<f32>, OutputError> {
    let Some(value) = options.take_number("gamma")? else {
        return Ok(None);
    };
    let gamma = value as f32;
    if !(value > 0.0 && gamma.is_finite() && gamma > 0.0) {
        return Err(invalid(
            "gamma",
            value.to_string(),
            "a positive finite number",
        ));
    }
    Ok(((gamma - 1.0).abs() > 1e-4).then_some(1.0 / gamma))
}

fn take_overprint(options: &mut Options) -> Result<Option<OverprintMode>, OutputError> {
    let Some(value) = options.take_string("overprint") else {
        return Ok(None);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "2" | "yes" | "true" | "on" | "enable" | "simulate" | "sim" => {
            Ok(Some(OverprintMode::Follow))
        }
        "0" | "no" | "false" | "off" | "disable" => Ok(Some(OverprintMode::Ignore)),
        _ => Err(invalid("overprint", value, "yes, no, on, off, or simulate")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use rupdf_core::Path;
    use rupdf_display::{FillRule, Paint};

    use super::*;
    use crate::WriterOptions;

    pub(crate) const ALL: Abilities = Abilities {
        colors: &[Colors::Rgb, Colors::Gray, Colors::Cmyk, Colors::Mono],
        alpha: true,
        deep: true,
        spots: true,
        resolution: 72.0,
    };

    /// A page with a black left half.
    pub(crate) fn half_black(width: f32, height: f32) -> DisplayList {
        let mut page = DisplayList::builder(Rect::new(0.0, 0.0, width, height));
        let mut path = Path::new();
        path.rect(Rect::new(0.0, 0.0, width / 2.0, height));
        page.push(Event::FillPath {
            path: Arc::new(path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        page.finish()
    }

    pub(crate) fn context() -> Context {
        let options = WriterOptions::default();
        Context {
            limits: options.limits,
            cancel: options.cancel,
            diagnostics: options.diagnostics,
            svg_glyphs: None,
            page_map: None,
        }
    }

    fn draw(options: &str, page: &DisplayList) -> Result<ImageData, OutputError> {
        let mut options = Options::parse(options)?;
        let mut drawing = Drawing::take(&mut options, &context(), ALL)?;
        assert_eq!(options.finish(), Vec::<String>::new());
        drawing.prepare(page)?.image(page)
    }

    #[test]
    fn sizes_follow_the_options() {
        let page = half_black(100.0, 50.0);
        for (options, size) in [
            ("", (100, 50)),
            ("resolution=144", (200, 100)),
            ("x-resolution=144", (200, 50)),
            ("width=300", (300, 150)),
            ("height=100", (200, 100)),
            ("width=300,height=100", (200, 100)),
            ("rotate=90", (50, 100)),
            ("rotate=-90,width=77", (77, 154)),
        ] {
            let image = draw(options, &page).expect(options);
            assert_eq!((image.width, image.height), size, "{options}");
        }
    }

    #[test]
    fn rotation_is_clockwise() {
        let page = half_black(4.0, 2.0);
        // 90 deg clockwise moves the black left half to the top.
        let rot90 = draw("rotate=90,colorspace=gray", &page).expect("90");
        assert_eq!((rot90.width, rot90.height), (2, 4));
        assert_eq!(rot90.data, [0, 0, 0, 0, 255, 255, 255, 255]);

        // 180 deg clockwise moves the black left half to the right.
        let rot180 = draw("rotate=180,colorspace=gray", &page).expect("180");
        assert_eq!((rot180.width, rot180.height), (4, 2));
        assert_eq!(rot180.data, [255, 255, 0, 0, 255, 255, 0, 0]);

        // 270 deg clockwise moves the black left half to the bottom.
        let rot270 = draw("rotate=270,colorspace=gray", &page).expect("270");
        assert_eq!((rot270.width, rot270.height), (2, 4));
        assert_eq!(rot270.data, [255, 255, 255, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn colors_have_their_layouts() {
        let page = half_black(4.0, 1.0);
        for (options, want) in [
            ("colorspace=mono", vec![0b0011_0000]),
            ("colorspace=gray", vec![0, 0, 255, 255]),
            (
                "colorspace=gray,depth=16",
                vec![0, 0, 0, 0, 255, 255, 255, 255],
            ),
            ("colorspace=gray,alpha", vec![0, 255, 0, 255, 0, 0, 0, 0]),
        ] {
            let image = draw(options, &page).expect(options);
            assert_eq!(image.data, want, "{options}");
        }
    }

    #[test]
    fn bands_join_to_the_whole() {
        let page = half_black(33.0, 20.0);
        for options in ["colorspace=rgb", "colorspace=mono,halftone=screen"] {
            let whole = draw(options, &page).expect("page");
            let parts = draw(&format!("{options},band-height=7"), &page).expect("page");
            assert_eq!(whole, parts, "{options}");
        }
    }

    #[test]
    fn wrong_options_are_refused() {
        let page = half_black(4.0, 2.0);
        for options in [
            "resolution=0",
            "width=0",
            "colorspace=lab",
            "graphics=aa9",
            "spots",
            "colorspace=mono,alpha",
        ] {
            let result = draw(options, &page);
            assert!(matches!(result, Err(OutputError::Option(_))), "{options}");
        }
        let empty = DisplayList::builder(Rect::new(0.0, 0.0, 0.0, 0.0)).finish();
        assert!(draw("", &empty).is_err());
    }

    #[test]
    fn gamma_overprint_and_autowarp_options_work_end_to_end() {
        use rupdf_color::Overprint;
        use rupdf_core::Point;

        // 1) Gamma: mid-gray 0.25 -> linear ~64; with gamma=2.0 (power 0.5), sqrt(0.25) = 0.5 -> ~128.
        let mut mid_page = DisplayList::builder(Rect::new(0.0, 0.0, 4.0, 4.0));
        let mut rect = Path::new();
        rect.rect(Rect::new(0.0, 0.0, 4.0, 4.0));
        mid_page.push(Event::FillPath {
            path: Arc::new(rect),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.25),
        });
        let mid_page = mid_page.finish();
        let plain = draw("colorspace=gray", &mid_page).expect("plain gray");
        let brightened = draw("colorspace=gray,gamma=2.0", &mid_page).expect("gamma=2.0");
        assert!(
            brightened.data[0] > plain.data[0] + 40,
            "expected gamma=2.0 ({}) to brighten mid-gray ({})",
            brightened.data[0],
            plain.data[0]
        );
        assert!(matches!(
            draw("gamma=0", &mid_page),
            Err(OutputError::Option(_))
        ));

        // 2) Overprint: cyan fill followed by magenta fill with OPM=1 (`OnPreserveZero`).
        let mut op_page = DisplayList::builder(Rect::new(0.0, 0.0, 2.0, 2.0));
        let mut box_path = Path::new();
        box_path.rect(Rect::new(0.0, 0.0, 2.0, 2.0));
        let box_path = Arc::new(box_path);
        op_page.push(Event::FillPath {
            path: Arc::clone(&box_path),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::cmyk(1.0, 0.0, 0.0, 0.0),
        });
        let mut magenta_op = Paint::cmyk(0.0, 1.0, 0.0, 0.0);
        magenta_op.params.overprint = Overprint::OnPreserveZero;
        op_page.push(Event::FillPath {
            path: box_path,
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: magenta_op,
        });
        let op_page = op_page.finish();

        let followed =
            draw("colorspace=cmyk,overprint=simulate", &op_page).expect("overprint=simulate");
        assert_eq!(&followed.data[..4], &[255, 255, 0, 0]);

        let ignored = draw("colorspace=cmyk,overprint=off", &op_page).expect("overprint=off");
        assert_eq!(&ignored.data[..4], &[0, 255, 0, 0]);
        assert!(matches!(
            draw("overprint=bogus", &op_page),
            Err(OutputError::Option(_))
        ));

        // 3) Autowarp: dark photo backdrop containing a tilted bright document sheet.
        let mut photo = DisplayList::builder(Rect::new(0.0, 0.0, 200.0, 150.0));
        let mut backdrop = Path::new();
        backdrop.rect(Rect::new(0.0, 0.0, 200.0, 150.0));
        photo.push(Event::FillPath {
            path: Arc::new(backdrop),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.15),
        });
        let mut sheet = Path::new();
        sheet.move_to(Point::new(35.0, 20.0));
        sheet.line_to(Point::new(165.0, 26.0));
        sheet.line_to(Point::new(159.0, 130.0));
        sheet.line_to(Point::new(30.0, 124.0));
        sheet.close();
        photo.push(Event::FillPath {
            path: Arc::new(sheet),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.95),
        });
        let photo = photo.finish();

        let unwarped = draw("colorspace=gray", &photo).expect("unwarped photo");
        assert_eq!((unwarped.width, unwarped.height), (200, 150));
        assert!(unwarped.data[0] < 60);

        let warped = draw("colorspace=gray,autowarp=yes", &photo).expect("autowarped photo");
        assert!(
            warped.width < 160 && warped.height < 130 && warped.width > 100 && warped.height > 80,
            "expected cropped/rectified sheet dimensions, got {}x{}",
            warped.width,
            warped.height
        );
        let center_sample =
            warped.data[(warped.height as usize / 2) * warped.stride + (warped.width as usize / 2)];
        assert!(center_sample > 220);
    }
}
