//! Spot colors: their list, their channels, and their appearance without ink.

use crate::convert::Converter;
use crate::error::ColorError;
use crate::math::{D50, clean, copy, with_buffer};
use crate::overprint::{ComponentMask, PaintSource, mask_for};
use crate::params::{ColorParams, Overprint};
use crate::space::{ColorSpace, ColorSpaceKind, Marking, Polarity};

/// Spot colors that can have a channel at once, leaving room for process colors in a
/// [`ComponentMask`].
const MAX_SPOT_CHANNELS: usize = 60;

/// Names of the process inks in the order of a CMYK color.
const PROCESS_INKS: [&str; 4] = ["Cyan", "Magenta", "Yellow", "Black"];

/// What happens to a spot color when a page is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SeparationBehavior {
    /// Printed with process colors that look alike.
    #[default]
    Composite,
    /// Kept in a channel of its own.
    Spot,
    /// Left out.
    Disabled,
}

/// One spot color of a page.
#[derive(Debug, Clone)]
pub struct Separation {
    name: String,
    behavior: SeparationBehavior,
    /// A color that looks like the solid ink.
    space: ColorSpace,
    color: Vec<f32>,
}

impl Separation {
    /// The name of the ink.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What happens to the ink.
    #[must_use]
    pub fn behavior(&self) -> SeparationBehavior {
        self.behavior
    }

    /// The color of the solid ink in `space`.
    ///
    /// # Errors
    ///
    /// Returns an error when no converter to `space` can be made.
    pub fn equivalent(&self, space: &ColorSpace) -> Result<Vec<f32>, ColorError> {
        let converter = Converter::new(&self.space, space, ColorParams::default())?;
        let mut out = vec![0.0; space.components()];
        converter.convert(&self.color, &mut out);
        Ok(out)
    }
}

/// The spot colors of a page, in the order they were first used.
#[derive(Debug, Clone, Default)]
pub struct Separations {
    list: Vec<Separation>,
}

impl Separations {
    /// Creates an empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an ink that looks like `color` in `space` when printed solid.
    ///
    /// An ink that is already listed stays as it is.
    pub fn add(
        &mut self,
        name: impl Into<String>,
        behavior: SeparationBehavior,
        space: &ColorSpace,
        color: &[f32],
    ) {
        let name = name.into();
        if self.get(&name).is_some() {
            return;
        }
        self.list.push(Separation {
            name: name.clone(),
            behavior: SeparationBehavior::Composite,
            space: space.clone(),
            color: color.to_vec(),
        });
        self.set_behavior(&name, behavior);
    }

    /// Adds the spot colors a color space uses, also through a color table.
    ///
    /// Process inks and the special names `All` and `None` are not spot colors.
    pub fn add_space(&mut self, space: &ColorSpace, behavior: SeparationBehavior) {
        let space = match (space.kind(), space.base()) {
            (ColorSpaceKind::Indexed, Some(base)) => base,
            _ => space,
        };
        for (index, name) in space.colorants().iter().enumerate() {
            let is_process =
                PROCESS_INKS.contains(&name.as_str()) || process_component(space, name).is_some();
            if is_process || name == "All" || name == "None" {
                continue;
            }
            if let Some(own) = own_space(space, name) {
                self.add(name, behavior, own, &[1.0]);
            } else {
                let mut color = vec![0.0; space.components()];
                color[index] = 1.0;
                self.add(name, behavior, space, &color);
            }
        }
    }

    /// Changes what happens to an ink, and returns what will happen.
    ///
    /// At most 60 inks can have a channel; more stay [`SeparationBehavior::Composite`].
    /// Returns `None` when the ink is not listed.
    pub fn set_behavior(
        &mut self,
        name: &str,
        behavior: SeparationBehavior,
    ) -> Option<SeparationBehavior> {
        let channels = self.spots().filter(|s| s.name != name).count();
        let entry = self.list.iter_mut().find(|s| s.name == name)?;
        let full = behavior == SeparationBehavior::Spot && channels >= MAX_SPOT_CHANNELS;
        entry.behavior = if full {
            SeparationBehavior::Composite
        } else {
            behavior
        };
        Some(entry.behavior)
    }

    /// Finds an ink by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Separation> {
        self.list.iter().find(|s| s.name == name)
    }

    /// All inks.
    pub fn iter(&self) -> impl Iterator<Item = &Separation> {
        self.list.iter()
    }

    /// The number of inks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Whether the page has no spot colors.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The inks with a channel of their own, in channel order.
    pub fn spots(&self) -> impl Iterator<Item = &Separation> {
        self.list
            .iter()
            .filter(|s| s.behavior == SeparationBehavior::Spot)
    }

    fn route(&self, name: &str) -> Option<Route> {
        match self.get(name)?.behavior {
            SeparationBehavior::Composite => None,
            SeparationBehavior::Disabled => Some(Route::Disabled),
            SeparationBehavior::Spot => self
                .spots()
                .position(|spot| spot.name == name)
                .map(Route::Spot),
        }
    }

    /// Makes a converter from `source` to the process components followed by the spots.
    ///
    /// # Errors
    ///
    /// Returns an error when no converter between the two spaces can be made.
    pub fn converter(
        &self,
        source: &ColorSpace,
        process: &ColorSpace,
        params: ColorParams,
    ) -> Result<SeparationConverter, ColorError> {
        let routing = Routing::new(source, process, |name| self.route(name));
        let mut own = Vec::new();
        if let Routing::Mixed(routes) = &routing {
            let inks = ink_space(source);
            for (route, name) in routes.iter().zip(inks.colorants()) {
                own.push(match (route, own_space(inks, name)) {
                    (Route::Fallback, Some(space)) => Some(Converter::new(space, process, params)?),
                    _ => None,
                });
            }
        }
        // Direct and mixed colors start from the inks, so tables are looked up first.
        let whole = match routing {
            Routing::Alternate(_) => ink_space(source),
            _ => source,
        };
        let mut paper = vec![0.0; process.components()];
        match process.polarity() {
            Some(Polarity::Subtractive) => {}
            Some(Polarity::Additive) => paper.fill(1.0),
            None => process.from_xyz(D50, params.intent, &mut paper),
        }
        Ok(SeparationConverter {
            source: source.clone(),
            process: process.clone(),
            routing,
            whole: Converter::new(whole, process, params)?,
            own,
            paper,
            spots: self.spots().count(),
        })
    }

    /// Makes a converter that shows spot channels with process colors.
    ///
    /// # Errors
    ///
    /// Returns [`ColorError::UnsupportedProcessSpace`] when `process` is not gray, RGB
    /// or CMYK.
    pub fn flattener(&self, process: &ColorSpace) -> Result<SpotFlattener, ColorError> {
        let polarity = process
            .polarity()
            .ok_or(ColorError::UnsupportedProcessSpace)?;
        let equivalents = self
            .spots()
            .map(|spot| {
                let mut color = spot.equivalent(process)?;
                if polarity == Polarity::Subtractive {
                    // Keep the share of light that passes, whatever the polarity.
                    color.iter_mut().for_each(|v| *v = 1.0 - *v);
                }
                Ok(color)
            })
            .collect::<Result<Vec<_>, ColorError>>()?;
        Ok(SpotFlattener {
            components: process.components(),
            polarity,
            equivalents,
        })
    }
}

/// Where one colorant of a color goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// A process component.
    Process(usize),
    /// A spot channel.
    Spot(usize),
    /// The name `None`.
    Unpainted,
    /// An ink the user turned off.
    Disabled,
    /// No channel; shown with process colors.
    Fallback,
}

/// Where the parts of a color go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Routing {
    /// Not a named-ink space: all process components.
    Process,
    /// The colorant `All`.
    Registration,
    /// The colorant `None`.
    Nothing,
    /// Every colorant has a channel.
    Direct(Vec<Route>),
    /// Some have a channel, and the others have their own color space.
    Mixed(Vec<Route>),
    /// The tint transform gives the whole color.
    Alternate(Vec<Route>),
}

impl Routing {
    /// `find` knows the spot channels and the disabled inks.
    pub(crate) fn new(
        source: &ColorSpace,
        process: &ColorSpace,
        find: impl Fn(&str) -> Option<Route>,
    ) -> Self {
        let inks = ink_space(source);
        match inks.marking() {
            Marking::Nothing => return Self::Nothing,
            Marking::Registration => return Self::Registration,
            Marking::Normal if inks.colorants().is_empty() => return Self::Process,
            Marking::Normal => {}
        }
        let routes: Vec<Route> = inks
            .colorants()
            .iter()
            .map(|name| {
                if name == "None" {
                    return Route::Unpainted;
                }
                let ink = if process.is_cmyk() {
                    process_component(inks, name)
                } else {
                    None
                };
                find(name)
                    .or(ink.map(Route::Process))
                    .unwrap_or(Route::Fallback)
            })
            .collect();
        if !routes.contains(&Route::Fallback) {
            return Self::Direct(routes);
        }
        // DeviceN is all or nothing; NChannel allows its inks to be handled singly.
        let separable = process.polarity().is_some()
            && inks.attributes().is_some_and(|a| a.n_channel)
            && routes
                .iter()
                .zip(inks.colorants())
                .all(|(route, name)| *route != Route::Fallback || own_space(inks, name).is_some());
        if separable {
            Self::Mixed(routes)
        } else {
            Self::Alternate(routes)
        }
    }
}

/// The space whose components are the inks: the base of a color table, or the space itself.
fn ink_space(space: &ColorSpace) -> &ColorSpace {
    match (space.kind(), space.base()) {
        (ColorSpaceKind::Indexed, Some(base)) => base,
        _ => space,
    }
}

/// The CMYK component a colorant stands for.
fn process_component(space: &ColorSpace, name: &str) -> Option<usize> {
    let declared = space
        .attributes()
        .and_then(|a| a.process.as_ref())
        .filter(|p| p.space.is_cmyk())
        .and_then(|p| p.names.iter().take(4).position(|n| n == name));
    declared.or_else(|| PROCESS_INKS.iter().position(|ink| *ink == name))
}

/// The one-ink space an `NChannel` space gives for a colorant.
fn own_space<'a>(space: &'a ColorSpace, name: &str) -> Option<&'a ColorSpace> {
    let (_, own) = space
        .attributes()?
        .colorants
        .iter()
        .find(|(colorant, _)| colorant == name)?;
    (own.components() == 1).then_some(own)
}

/// Converts colors to process components followed by spot channels.
///
/// Made by [`Separations::converter`].
#[derive(Debug, Clone)]
pub struct SeparationConverter {
    source: ColorSpace,
    process: ColorSpace,
    routing: Routing,
    /// Converts a whole color to process components.
    whole: Converter,
    /// Converters of single inks, for [`Routing::Mixed`].
    own: Vec<Option<Converter>>,
    /// Process components of unprinted paper.
    paper: Vec<f32>,
    spots: usize,
}

impl SeparationConverter {
    /// The number of values [`Self::convert`] writes.
    #[must_use]
    pub fn components(&self) -> usize {
        self.process.components() + self.spots
    }

    /// Converts one color; spot channels hold ink amounts, 0 for none.
    ///
    /// Input is cleaned as in [`Converter::convert`].
    pub fn convert(&self, input: &[f32], output: &mut [f32]) {
        with_buffer(self.components(), |all| {
            let (process, spots) = all.split_at_mut(self.process.components());
            copy(process, &self.paper);
            match &self.routing {
                Routing::Process => self.whole.convert(input, process),
                Routing::Nothing => {}
                Routing::Registration => {
                    self.whole.convert(input, process);
                    self.with_inks(input, |inks| spots.fill(inks[0]));
                }
                Routing::Direct(routes) => {
                    self.with_inks(input, |inks| place(routes, inks, process, spots));
                }
                Routing::Mixed(routes) => self.with_inks(input, |inks| {
                    place(routes, inks, process, spots);
                    for (ink, own) in inks.iter().zip(&self.own) {
                        if let Some(own) = own {
                            self.add_ink(own, *ink, process);
                        }
                    }
                }),
                Routing::Alternate(routes) => self.with_inks(input, |inks| {
                    for (ink, route) in inks.iter_mut().zip(routes) {
                        if *route == Route::Disabled {
                            *ink = 0.0;
                        }
                    }
                    self.whole.convert(inks, process);
                }),
            }
            copy(output, all);
        });
    }

    /// The components that painting `color` writes; see
    /// [`overprint_mask`](crate::overprint_mask).
    ///
    /// A color made only of disabled inks writes nothing.
    #[must_use]
    pub fn mask(&self, color: &[f32], paint: PaintSource, overprint: Overprint) -> ComponentMask {
        let destination = (&self.process, self.spots);
        mask_for(
            &self.routing,
            &self.source,
            color,
            paint,
            destination,
            overprint,
        )
    }

    /// Runs `f` with clean ink amounts, looked up first when the source is a color table.
    fn with_inks(&self, input: &[f32], f: impl FnOnce(&mut [f32])) {
        with_buffer(self.source.components(), |color| {
            self.source.clean_input(input, color);
            let inks = ink_space(&self.source);
            if inks == &self.source {
                f(color);
                return;
            }
            let index = color.first().copied().unwrap_or(0.0);
            with_buffer(inks.components(), |entry| {
                self.source.palette_entry(index, entry);
                f(entry);
            });
        });
    }

    /// Prints one ink over `process`; light must pass both.
    fn add_ink(&self, own: &Converter, amount: f32, process: &mut [f32]) {
        with_buffer(process.len(), |color| {
            own.convert(&[amount], color);
            for (p, c) in process.iter_mut().zip(color) {
                *p = match self.process.polarity() {
                    Some(Polarity::Subtractive) => 1.0 - (1.0 - *p) * (1.0 - *c),
                    _ => *p * *c,
                };
            }
        });
    }
}

/// Writes the inks that have a channel.
fn place(routes: &[Route], inks: &[f32], process: &mut [f32], spots: &mut [f32]) {
    for (route, ink) in routes.iter().zip(inks) {
        let channel = match route {
            Route::Process(index) => process.get_mut(*index),
            Route::Spot(index) => spots.get_mut(*index),
            Route::Unpainted | Route::Disabled | Route::Fallback => None,
        };
        if let Some(channel) = channel {
            *channel = *ink;
        }
    }
}

/// Shows spot channels with process colors, as if the inks were printed on top.
///
/// Made by [`Separations::flattener`].
#[derive(Debug, Clone)]
pub struct SpotFlattener {
    components: usize,
    polarity: Polarity,
    /// For each spot, the share of light its solid ink lets through per component.
    equivalents: Vec<Vec<f32>>,
}

impl SpotFlattener {
    /// Mixes the spot values of one color into its process components.
    pub fn flatten(&self, process: &mut [f32], spots: &[f32]) {
        for (spot, passed) in spots.iter().zip(&self.equivalents) {
            let amount = clean(*spot, 0.0, 1.0);
            for (value, passed) in process.iter_mut().zip(passed) {
                let share = 1.0 - amount * (1.0 - passed);
                *value = match self.polarity {
                    Polarity::Additive => *value * share,
                    Polarity::Subtractive => 1.0 - (1.0 - *value) * share,
                };
            }
        }
    }

    /// Flattens interleaved 8-bit pixels of process components followed by spots.
    ///
    /// Writes process components only, and stops at the end of the shorter slice.
    pub fn flatten_samples_8(&self, input: &[u8], output: &mut [u8]) {
        let width = self.components + self.equivalents.len();
        let pixels = input
            .chunks_exact(width)
            .zip(output.chunks_exact_mut(self.components));
        with_buffer(width, |values| {
            for (from, to) in pixels {
                for (value, sample) in values.iter_mut().zip(from) {
                    *value = f32::from(*sample) / 255.0;
                }
                let (process, spots) = values.split_at_mut(self.components);
                self.flatten(process, spots);
                for (sample, value) in to.iter_mut().zip(process) {
                    *sample = (*value * 255.0 + 0.5) as u8;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::space::{DeviceNAttributes, TintTransform};

    /// Paints every ink as yellow and magenta.
    struct Orange;

    impl TintTransform for Orange {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            let amount: f32 = input.iter().sum::<f32>().min(1.0);
            output.copy_from_slice(&[0.0, amount / 2.0, amount, 0.0]);
        }
    }

    fn inks(names: &[&str]) -> ColorSpace {
        let names = names.iter().map(|n| (*n).to_owned()).collect();
        ColorSpace::separation(names, ColorSpace::device_cmyk(), Arc::new(Orange))
    }

    fn convert(list: &Separations, source: &ColorSpace, color: &[f32]) -> Vec<f32> {
        let process = ColorSpace::device_cmyk();
        let converter = list
            .converter(source, &process, ColorParams::default())
            .expect("simple spaces");
        let mut out = vec![9.0; converter.components()];
        converter.convert(color, &mut out);
        out
    }

    #[test]
    fn collects_only_spot_colors() {
        let mut list = Separations::new();
        let space = inks(&["Cyan", "Orange", "None", "Gold"]);
        list.add_space(&space, SeparationBehavior::Spot);
        list.add_space(&inks(&["All"]), SeparationBehavior::Spot);
        list.add_space(&inks(&["Orange"]), SeparationBehavior::Disabled);
        let names: Vec<&str> = list.iter().map(Separation::name).collect();
        assert_eq!(names, ["Orange", "Gold"]);
        assert_eq!(list.spots().count(), 2);
        let gold = list.get("Gold").expect("just added");
        let color = gold.equivalent(&ColorSpace::device_cmyk());
        assert_eq!(color.expect("simple spaces"), [0.0, 0.5, 1.0, 0.0]);
    }

    #[test]
    fn behavior_decides_the_channel() {
        let source = inks(&["Orange"]);
        let mut list = Separations::new();
        list.add_space(&source, SeparationBehavior::Spot);
        assert_eq!(convert(&list, &source, &[0.4]), [0.0, 0.0, 0.0, 0.0, 0.4]);
        list.set_behavior("Orange", SeparationBehavior::Composite);
        assert_eq!(convert(&list, &source, &[0.4]), [0.0, 0.2, 0.4, 0.0]);
        list.set_behavior("Orange", SeparationBehavior::Disabled);
        assert_eq!(convert(&list, &source, &[0.4]), [0.0; 4]);
        assert_eq!(list.set_behavior("Gold", SeparationBehavior::Spot), None);
    }

    #[test]
    fn registration_marks_every_plate() {
        let mut list = Separations::new();
        list.add_space(&inks(&["Orange"]), SeparationBehavior::Spot);
        assert_eq!(convert(&list, &inks(&["All"]), &[0.7]), [0.7; 5]);
        assert_eq!(convert(&list, &inks(&["None"]), &[0.7]), [0.0; 5]);
    }

    #[test]
    fn color_tables_of_inks_keep_their_channels() {
        let source = inks(&["Orange"]);
        let mut list = Separations::new();
        list.add_space(&source, SeparationBehavior::Spot);
        let table = ColorSpace::indexed(source, 1, vec![0, 255]);
        assert_eq!(convert(&list, &table, &[1.0]), [0.0, 0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn n_channel_inks_are_handled_one_by_one() {
        let names = vec!["Cyan".to_owned(), "Gold".to_owned()];
        let attributes = DeviceNAttributes {
            n_channel: true,
            process: None,
            colorants: vec![("Gold".to_owned(), inks(&["Gold"]))],
        };
        let alternate = ColorSpace::device_cmyk();
        let source = ColorSpace::device_n(names, alternate, Arc::new(Orange), attributes);
        let list = Separations::new();
        let out = convert(&list, &source, &[0.3, 1.0]);
        for (a, b) in out.iter().zip([0.3, 0.5, 1.0, 0.0]) {
            assert!((a - b).abs() < 1e-5, "{out:?}");
        }
    }

    #[test]
    fn flattening_simulates_the_ink() {
        let mut list = Separations::new();
        let cmyk = ColorSpace::device_cmyk();
        list.add(
            "Gold",
            SeparationBehavior::Spot,
            &cmyk,
            &[0.0, 0.5, 1.0, 0.0],
        );
        let flattener = list.flattener(&cmyk).expect("CMYK is a process space");
        let mut out = [0; 8];
        flattener.flatten_samples_8(&[255, 0, 0, 0, 0, 255, 0, 0, 0, 255], &mut out);
        assert_eq!(out, [255, 0, 0, 0, 255, 128, 255, 0]);
        let lab = ColorSpace::lab(
            [0.9642, 1.0, 0.8249],
            [0.0; 3],
            [-100.0, 100.0, -100.0, 100.0],
        );
        assert!(list.flattener(&lab).is_err());
    }
}
